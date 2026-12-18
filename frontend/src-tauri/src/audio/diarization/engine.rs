//! Runs sherpa-onnx speaker diarization over the saved system track.
//! Everything here is blocking: call it from `spawn_blocking`.

use super::assign::{DiarizationResult, Turn};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The track and both models are 16 kHz mono.
pub const SAMPLE_RATE: u32 = 16_000;
const WAV_HEADER_LEN: usize = 44;

/// Turns shorter than this give unreliable voice embeddings for the centroids.
const MIN_CENTROID_TURN_SECS: f64 = 1.0;
/// Enough speech per speaker for a stable centroid without embedding a whole hour.
const MAX_CENTROID_TURNS: usize = 20;
/// Cosine-distance threshold of sherpa's agglomerative clustering. Larger joins more
/// voices into one speaker; checked against synthetic voices (task 11 report).
const CLUSTER_THRESHOLD: f32 = 0.5;

pub struct ModelPaths {
    pub segmentation: PathBuf,
    pub embedding: PathBuf,
}

/// Reads a track written by `recording_saver` (16 kHz, 16-bit PCM, mono). The data size is
/// taken from the file length, so a track whose header lags behind (crash) reads whole.
/// Converted while reading: an hour is 115 MB on disk and 230 MB as f32.
pub fn read_track(path: &Path) -> Result<Vec<f32>, String> {
    let io = |e: std::io::Error| format!("No se pudo leer el audio del sistema: {}", e.kind());
    let file = std::fs::File::open(path).map_err(io)?;
    let capacity = file.metadata().map(|m| m.len() as usize / 2).unwrap_or(0);
    let mut reader = std::io::BufReader::new(file);
    let mut header = [0u8; WAV_HEADER_LEN];
    reader.read_exact(&mut header).map_err(|_| invalid_track())?;
    check_header(&header)?;
    let mut samples = Vec::with_capacity(capacity);
    let mut buffer = vec![0u8; 1 << 16];
    let mut carry: Option<u8> = None;
    loop {
        let n = reader.read(&mut buffer).map_err(io)?;
        if n == 0 {
            break;
        }
        let mut bytes = &buffer[..n];
        if let Some(low) = carry.take() {
            samples.push(to_f32([low, bytes[0]]));
            bytes = &bytes[1..];
        }
        let mut pairs = bytes.chunks_exact(2);
        samples.extend(pairs.by_ref().map(|s| to_f32([s[0], s[1]])));
        carry = pairs.remainder().first().copied();
    }
    Ok(samples)
}

fn to_f32(sample: [u8; 2]) -> f32 {
    f32::from(i16::from_le_bytes(sample)) / 32768.0
}

fn invalid_track() -> String {
    "El audio del sistema no tiene el formato esperado".to_string()
}

fn check_header(h: &[u8; WAV_HEADER_LEN]) -> Result<(), String> {
    let u16_at = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]);
    let ok = &h[0..4] == b"RIFF"
        && &h[8..12] == b"WAVE"
        && &h[12..16] == b"fmt "
        && u16_at(20) == 1 // PCM
        && u16_at(22) == 1 // mono
        && u32_at(24) == SAMPLE_RATE
        && u16_at(34) == 16
        && &h[36..40] == b"data";
    ok.then_some(()).ok_or_else(invalid_track)
}

#[cfg(test)]
fn parse_track(bytes: &[u8]) -> Result<Vec<f32>, String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("track.wav");
    std::fs::write(&path, bytes).unwrap();
    read_track(&path)
}

/// Scales `v` to unit length (left as is when it is all zeros).
pub fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > f32::EPSILON {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    v
}

/// Mean of the normalized embeddings, normalized again. None without embeddings.
pub fn centroid(embeddings: &[Vec<f32>]) -> Option<Vec<f32>> {
    let dim = embeddings.first()?.len();
    let mut sum = vec![0.0f32; dim];
    for e in embeddings.iter().filter(|e| e.len() == dim) {
        for (s, x) in sum.iter_mut().zip(l2_normalize(e.clone())) {
            *s += x;
        }
    }
    Some(l2_normalize(sum))
}

/// The longest turns of each speaker worth embedding for its centroid.
fn centroid_turns(turns: &[Turn]) -> HashMap<u32, Vec<&Turn>> {
    let mut by_speaker: HashMap<u32, Vec<&Turn>> = HashMap::new();
    for turn in turns.iter().filter(|t| t.end - t.start >= MIN_CENTROID_TURN_SECS) {
        by_speaker.entry(turn.speaker).or_default().push(turn);
    }
    for list in by_speaker.values_mut() {
        list.sort_by(|a, b| (b.end - b.start).total_cmp(&(a.end - a.start)));
        list.truncate(MAX_CENTROID_TURNS);
    }
    by_speaker
}

fn slice_secs(samples: &[f32], start: f64, end: f64) -> &[f32] {
    let at = |t: f64| ((t.max(0.0) * f64::from(SAMPLE_RATE)) as usize).min(samples.len());
    &samples[at(start)..at(end).max(at(start))]
}

fn threads() -> i32 {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 4) as i32)
        .unwrap_or(1)
}

/// Diarizes `samples` (16 kHz mono). `progress` gets 0.0..=1.0.
#[cfg(target_os = "macos")]
pub fn diarize(
    samples: &[f32],
    models: &ModelPaths,
    mut progress: impl FnMut(f32),
) -> Result<DiarizationResult, String> {
    use sherpa_onnx::{
        OfflineSpeakerDiarization, OfflineSpeakerDiarizationConfig, SpeakerEmbeddingExtractor,
        SpeakerEmbeddingExtractorConfig,
    };

    let path = |p: &Path| p.to_str().map(str::to_string).ok_or("Ruta de modelo no válida".to_string());
    let embedding = SpeakerEmbeddingExtractorConfig {
        model: Some(path(&models.embedding)?),
        num_threads: threads(),
        ..Default::default()
    };
    let mut config = OfflineSpeakerDiarizationConfig::default();
    config.segmentation.pyannote.model = Some(path(&models.segmentation)?);
    config.segmentation.num_threads = threads();
    config.embedding = embedding.clone();
    config.clustering.threshold = CLUSTER_THRESHOLD;

    let diarizer = OfflineSpeakerDiarization::create(&config)
        .ok_or("No se pudieron cargar los modelos de hablantes")?;
    // Embedding the turns comes after; give it the last 10 %.
    let result = diarizer
        .process_with_callback(samples, |done, total| {
            if total > 0 {
                progress(0.9 * done as f32 / total as f32);
            }
        })
        .ok_or("La identificación de hablantes falló")?;
    let turns: Vec<Turn> = result
        .sort_by_start_time()
        .into_iter()
        .filter(|s| s.speaker >= 0 && s.end > s.start)
        .map(|s| Turn { start: f64::from(s.start), end: f64::from(s.end), speaker: s.speaker as u32 })
        .collect();
    drop(result);
    drop(diarizer);

    let extractor = SpeakerEmbeddingExtractor::create(&embedding)
        .ok_or("No se pudo cargar el modelo de voces")?;
    let mut centroids = HashMap::new();
    for (speaker, list) in centroid_turns(&turns) {
        let mut embeddings = Vec::new();
        for turn in list {
            let Some(stream) = extractor.create_stream() else { continue };
            stream.accept_waveform(SAMPLE_RATE as i32, slice_secs(samples, turn.start, turn.end));
            stream.input_finished();
            if extractor.is_ready(&stream) {
                embeddings.extend(extractor.compute(&stream));
            }
        }
        if let Some(c) = centroid(&embeddings) {
            centroids.insert(speaker, c);
        }
    }
    progress(1.0);
    Ok(DiarizationResult { turns, centroids })
}

#[cfg(not(target_os = "macos"))]
pub fn diarize(
    _samples: &[f32],
    _models: &ModelPaths,
    _progress: impl FnMut(f32),
) -> Result<DiarizationResult, String> {
    Err("La identificación de hablantes solo está disponible en macOS".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(samples: &[i16], rate: u32, channels: u16) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend(b"RIFF");
        out.extend((36 + data_len).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend(1u16.to_le_bytes());
        out.extend(channels.to_le_bytes());
        out.extend(rate.to_le_bytes());
        out.extend((rate * 2 * u32::from(channels)).to_le_bytes());
        out.extend((2 * channels).to_le_bytes());
        out.extend(16u16.to_le_bytes());
        out.extend(b"data");
        out.extend(data_len.to_le_bytes());
        samples.iter().for_each(|s| out.extend(s.to_le_bytes()));
        out
    }

    #[test]
    fn reads_track_samples() {
        let got = parse_track(&wav(&[0, 16384, -32768], 16_000, 1)).unwrap();
        assert_eq!(got, vec![0.0, 0.5, -1.0]);
    }

    #[test]
    fn reads_past_a_lagging_header() {
        // A crash leaves the header counting fewer samples than reached the disk.
        let mut bytes = wav(&[100], 16_000, 1);
        bytes.extend(200i16.to_le_bytes());
        bytes.push(7); // half a sample
        assert_eq!(parse_track(&bytes).unwrap().len(), 2);
    }

    #[test]
    fn reads_long_tracks_whole() {
        let samples: Vec<i16> = (0..100_001).map(|i| (i % 65_536 - 32_768) as i16).collect();
        let got = parse_track(&wav(&samples, 16_000, 1)).unwrap();
        assert_eq!(got.len(), samples.len());
        assert!(got.iter().zip(&samples).all(|(g, s)| *g == f32::from(*s) / 32768.0));
    }

    #[test]
    fn rejects_other_formats() {
        assert!(parse_track(&wav(&[0], 48_000, 1)).is_err());
        assert!(parse_track(&wav(&[0, 0], 16_000, 2)).is_err());
        assert!(parse_track(b"fake").is_err());
    }

    #[test]
    fn centroid_is_normalized_mean() {
        let c = centroid(&[vec![2.0, 0.0], vec![0.0, 5.0]]).unwrap();
        let expected = std::f32::consts::FRAC_1_SQRT_2;
        assert!((c[0] - expected).abs() < 1e-6 && (c[1] - expected).abs() < 1e-6);
        assert!(centroid(&[]).is_none());
        assert_eq!(l2_normalize(vec![0.0, 0.0]), vec![0.0, 0.0]);
    }

    #[test]
    fn centroid_uses_longest_turns_only() {
        let mut turns = vec![Turn { start: 0.0, end: 0.5, speaker: 1 }];
        for i in 0..30 {
            let start = f64::from(i) * 10.0 + 1.0;
            turns.push(Turn { start, end: start + 1.0 + f64::from(i) * 0.1, speaker: 1 });
        }
        let picked = &centroid_turns(&turns)[&1];
        assert_eq!(picked.len(), MAX_CENTROID_TURNS);
        assert!(picked.iter().all(|t| t.end - t.start >= 2.0 - 1e-9));
    }

    /// Manual end-to-end check with the real models and synthetic voices (task 11 report).
    /// MEETILY_DIARIZATION_MODELS: folder with the downloaded models.
    /// MEETILY_DIARIZATION_E2E: folder with system_16k.wav and truth.csv (start,end,speaker).
    #[test]
    #[ignore]
    #[cfg(target_os = "macos")]
    fn real_models_on_synthetic_voices() {
        use crate::audio::diarization::{assign::assign_speakers, models::model_paths};
        let models = std::env::var("MEETILY_DIARIZATION_MODELS").expect("models dir");
        let e2e = PathBuf::from(std::env::var("MEETILY_DIARIZATION_E2E").expect("e2e dir"));
        let samples = read_track(&e2e.join("system_16k.wav")).unwrap();
        // Parakeet's statically linked ONNX Runtime must keep working beside sherpa's dylib.
        let ort_session = ort::session::Session::builder()
            .unwrap()
            .commit_from_file(Path::new(&models).join("pyannote-segmentation-3-0.onnx"))
            .unwrap();
        let started = std::time::Instant::now();
        let result = diarize(&samples, &model_paths(Path::new(&models)), |_| {}).unwrap();
        println!("audio {:.1}s, took {:.2}s", samples.len() as f32 / 16_000.0, started.elapsed().as_secs_f32());
        assert!(!ort_session.inputs.is_empty());
        drop(ort_session);
        for t in &result.turns {
            println!("turn {:.2}-{:.2} speaker {}", t.start, t.end, t.speaker);
        }
        for (speaker, c) in &result.centroids {
            println!("centroid {} dim {} norm {:.3}", speaker, c.len(), c.iter().map(|x| x * x).sum::<f32>().sqrt());
        }
        let truth: Vec<(String, f64, f64)> = std::fs::read_to_string(e2e.join("truth.csv"))
            .unwrap()
            .lines()
            .map(|l| {
                let f: Vec<&str> = l.split(',').collect();
                (format!("{}", f[2]), f[0].parse().unwrap(), f[1].parse().unwrap())
            })
            .collect();
        let segments: Vec<(String, f64, f64)> =
            truth.iter().enumerate().map(|(i, (_, s, e))| (i.to_string(), *s, *e)).collect();
        for (id, label) in assign_speakers(&segments, &result.turns) {
            println!("segment {} truth {} -> {}", id, truth[id.parse::<usize>().unwrap()].0, label);
        }
    }

    #[test]
    fn slices_by_seconds_within_bounds() {
        let samples = vec![0.0; 32_000];
        assert_eq!(slice_secs(&samples, 0.5, 1.0).len(), 8_000);
        assert_eq!(slice_secs(&samples, 1.5, 9.0).len(), 8_000);
        assert!(slice_secs(&samples, 3.0, 4.0).is_empty());
    }
}
