//! Downloads the diarization models from the official sherpa-onnx releases.
//!
//! Each file goes to a `.part` file first (resumed with a Range request after an
//! interruption), is checked against its size and SHA-256, and only then takes
//! its final name. A failed check deletes the partial file.

use super::engine::ModelPaths;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Artifact {
    pub url: &'static str,
    pub download_name: &'static str,
    pub download_size: u64,
    pub download_sha256: &'static str,
    /// File inside a `.tar.bz2` download; None when the download is the model itself.
    pub member: Option<&'static str>,
    pub file_name: &'static str,
    pub size: u64,
}

const SEGMENTATION_FILE: &str = "pyannote-segmentation-3-0.onnx";
const EMBEDDING_FILE: &str = "3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx";

/// pyannote segmentation 3.0 and the 3D-Speaker CAM++ VoxCeleb embedding model
/// (trained on many languages, unlike the zh-cn variants).
pub const ARTIFACTS: [Artifact; 2] = [
    Artifact {
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2",
        download_name: "sherpa-onnx-pyannote-segmentation-3-0.tar.bz2",
        download_size: 6_958_444,
        download_sha256: "24615ee884c897d9d2ba09bb4d30da6bb1b15e685065962db5b02e76e4996488",
        member: Some("sherpa-onnx-pyannote-segmentation-3-0/model.onnx"),
        file_name: SEGMENTATION_FILE,
        size: 5_992_913,
    },
    Artifact {
        url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
        download_name: EMBEDDING_FILE,
        download_size: 29_596_979,
        download_sha256: "98daf9bcf1c8abf3db374fec4c27a5eda7c58705bb3f180d057b085a72a88bb5",
        member: None,
        file_name: EMBEDDING_FILE,
        size: 29_596_979,
    },
];

/// Total bytes to download for all models.
pub fn download_total(artifacts: &[Artifact]) -> u64 {
    artifacts.iter().map(|a| a.download_size).sum()
}

pub fn model_paths(dir: &Path) -> ModelPaths {
    ModelPaths { segmentation: dir.join(SEGMENTATION_FILE), embedding: dir.join(EMBEDDING_FILE) }
}

fn installed(dir: &Path, artifact: &Artifact) -> bool {
    std::fs::metadata(dir.join(artifact.file_name)).is_ok_and(|m| m.is_file() && m.len() == artifact.size)
}

pub fn models_ready_in(dir: &Path, artifacts: &[Artifact]) -> bool {
    artifacts.iter().all(|a| installed(dir, a))
}

pub fn models_ready(dir: &Path) -> bool {
    models_ready_in(dir, &ARTIFACTS)
}

/// HTTPS only, also across redirects (GitHub sends downloads to its CDN).
pub fn https_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("No se pudo preparar la descarga: {e}"))
}

const STALL_TIMEOUT: Duration = Duration::from_secs(60);

fn net_error(_e: reqwest::Error) -> String {
    "No se pudo descargar los modelos. Revisa tu conexión e inténtalo de nuevo.".to_string()
}

fn io_error(e: std::io::Error) -> String {
    format!("No se pudieron guardar los modelos: {}", e.kind())
}

/// Downloads whatever is missing. `progress(downloaded, total)` covers all artifacts.
pub async fn download_models(
    client: &reqwest::Client,
    dir: &Path,
    artifacts: &[Artifact],
    progress: &(dyn Fn(u64, u64) + Send + Sync),
) -> Result<(), String> {
    tokio::fs::create_dir_all(dir).await.map_err(io_error)?;
    let total = download_total(artifacts);
    let mut done = 0;
    for artifact in artifacts {
        if !installed(dir, artifact) {
            let base = done;
            fetch(client, dir, artifact, &|bytes| progress(base + bytes, total)).await?;
            install(dir, artifact).await?;
        }
        done += artifact.download_size;
        progress(done, total);
    }
    Ok(())
}

fn part_path(dir: &Path, artifact: &Artifact) -> PathBuf {
    dir.join(format!("{}.part", artifact.download_name))
}

/// Brings `<download>.part` to its full, verified content.
async fn fetch(
    client: &reqwest::Client,
    dir: &Path,
    artifact: &Artifact,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<(), String> {
    let part = part_path(dir, artifact);
    let mut offset = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    if offset > artifact.download_size {
        let _ = tokio::fs::remove_file(&part).await;
        offset = 0;
    }
    if offset < artifact.download_size {
        let mut request = client.get(artifact.url);
        if offset > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
        }
        let response = request.send().await.map_err(net_error)?;
        let append = match response.status() {
            reqwest::StatusCode::PARTIAL_CONTENT if offset > 0 => true,
            reqwest::StatusCode::OK => false,
            reqwest::StatusCode::RANGE_NOT_SATISFIABLE => {
                // The partial file is not a prefix of the real one.
                let _ = tokio::fs::remove_file(&part).await;
                return Err("La descarga se interrumpió. Inténtalo de nuevo.".to_string());
            }
            status => {
                log::warn!("Diarization model download failed with HTTP {}", status.as_u16());
                return Err(format!("No se pudo descargar los modelos (HTTP {}).", status.as_u16()));
            }
        };
        if !append {
            offset = 0;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(&part)
            .map_err(io_error)?;
        let mut stream = response.bytes_stream();
        progress(offset);
        loop {
            let chunk = match tokio::time::timeout(STALL_TIMEOUT, stream.next()).await {
                Ok(Some(chunk)) => chunk.map_err(net_error)?,
                Ok(None) => break,
                Err(_) => return Err("La descarga se detuvo. Inténtalo de nuevo.".to_string()),
            };
            offset += chunk.len() as u64;
            if offset > artifact.download_size {
                drop(file);
                let _ = tokio::fs::remove_file(&part).await;
                return Err("La descarga de los modelos está dañada. Inténtalo de nuevo.".to_string());
            }
            file.write_all(&chunk).map_err(io_error)?;
            progress(offset);
        }
        file.flush().map_err(io_error)?;
        if offset < artifact.download_size {
            // Kept for the next attempt to resume.
            return Err("La descarga se interrumpió. Inténtalo de nuevo.".to_string());
        }
    }

    let path = part.clone();
    let digest = tokio::task::spawn_blocking(move || sha256_file(&path))
        .await
        .map_err(|_| "No se pudo comprobar la descarga".to_string())?
        .map_err(io_error)?;
    if digest != artifact.download_sha256 {
        let _ = tokio::fs::remove_file(&part).await;
        log::warn!("Diarization model download failed its checksum; partial file removed");
        return Err("La descarga de los modelos está dañada. Inténtalo de nuevo.".to_string());
    }
    Ok(())
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Moves a verified download into place, unpacking the model when it is an archive.
async fn install(dir: &Path, artifact: &Artifact) -> Result<(), String> {
    let part = part_path(dir, artifact);
    let target = dir.join(artifact.file_name);
    let Some(member) = artifact.member else {
        return tokio::fs::rename(&part, &target).await.map_err(io_error);
    };
    let staging = dir.join(format!("{}.tmp", artifact.file_name));
    let (from, to) = (part.clone(), staging.clone());
    let unpacked = tokio::task::spawn_blocking(move || extract_member(&from, member, &to))
        .await
        .map_err(|_| "No se pudo descomprimir el modelo".to_string())?;
    let size = tokio::fs::metadata(&staging).await.map(|m| m.len()).ok();
    if unpacked.is_err() || size != Some(artifact.size) {
        let _ = tokio::fs::remove_file(&staging).await;
        let _ = tokio::fs::remove_file(&part).await;
        return Err("No se pudo descomprimir el modelo. Inténtalo de nuevo.".to_string());
    }
    tokio::fs::rename(&staging, &target).await.map_err(io_error)?;
    let _ = tokio::fs::remove_file(&part).await;
    Ok(())
}

fn extract_member(archive: &Path, member: &str, out: &Path) -> std::io::Result<()> {
    let mut tar = tar::Archive::new(bzip2::read::BzDecoder::new(std::fs::File::open(archive)?));
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.path()?.as_ref() == Path::new(member) {
            let mut file = std::fs::File::create(out)?;
            std::io::copy(&mut entry, &mut file)?;
            return file.sync_all();
        }
    }
    Err(std::io::ErrorKind::NotFound.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sha(bytes: &[u8]) -> String {
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    fn tar_bz2(name: &str, content: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in [("pkg/README.md", &b"synthetic"[..]), (name, content)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, data).unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut out = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        out.write_all(&tar).unwrap();
        out.finish().unwrap()
    }

    /// Serves `files` by path, honouring `Range: bytes=N-`. Records each request's range.
    async fn serve(files: Vec<(&'static str, Vec<u8>)>) -> (String, Arc<Mutex<Vec<Option<u64>>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("").to_string();
                let range = request
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("range: bytes=").map(str::to_string))
                    .and_then(|r| r.trim_end_matches('-').trim().parse::<u64>().ok());
                log.lock().unwrap().push(range);
                let Some((_, body)) = files.iter().find(|(p, _)| *p == path) else {
                    let _ = socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
                    continue;
                };
                let (status, slice) = match range {
                    Some(start) => ("206 Partial Content", &body[start as usize..]),
                    None => ("200 OK", &body[..]),
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", slice.len());
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(slice).await;
            }
        });
        (base, seen)
    }

    fn plain(base: &str, name: &'static str, body: &[u8]) -> Artifact {
        Artifact {
            url: leak(format!("{base}/{name}")),
            download_name: name,
            download_size: body.len() as u64,
            download_sha256: leak(sha(body)),
            member: None,
            file_name: name,
            size: body.len() as u64,
        }
    }

    #[tokio::test]
    async fn downloads_verifies_and_installs() {
        let model = b"synthetic segmentation model".repeat(50);
        let archive = tar_bz2("pkg/model.onnx", &model);
        let embedding = b"synthetic embedding model".repeat(80);
        let (base, _) = serve(vec![("/seg.tar.bz2", archive.clone()), ("/emb.onnx", embedding.clone())]).await;
        let artifacts: &'static [Artifact] = Box::leak(Box::new([
            Artifact {
                url: leak(format!("{base}/seg.tar.bz2")),
                download_name: "seg.tar.bz2",
                download_size: archive.len() as u64,
                download_sha256: leak(sha(&archive)),
                member: Some("pkg/model.onnx"),
                file_name: "seg.onnx",
                size: model.len() as u64,
            },
            plain(&base, "emb.onnx", &embedding),
        ]));
        let dir = tempfile::tempdir().unwrap();
        let last = Arc::new(Mutex::new((0, 0)));
        let seen = last.clone();
        assert!(!models_ready_in(dir.path(), artifacts));

        download_models(&reqwest::Client::new(), dir.path(), artifacts, &move |d, t| {
            *seen.lock().unwrap() = (d, t)
        })
        .await
        .unwrap();

        assert!(models_ready_in(dir.path(), artifacts));
        assert_eq!(std::fs::read(dir.path().join("seg.onnx")).unwrap(), model);
        assert_eq!(std::fs::read(dir.path().join("emb.onnx")).unwrap(), embedding);
        let total = download_total(artifacts);
        assert_eq!(*last.lock().unwrap(), (total, total));
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 2, "no partial or archive files left: {names:?}");
    }

    #[tokio::test]
    async fn resumes_partial_download() {
        let body: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let (base, ranges) = serve(vec![("/emb.onnx", body.clone())]).await;
        let artifacts: &'static [Artifact] = Box::leak(Box::new([plain(&base, "emb.onnx", &body)]));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("emb.onnx.part"), &body[..4_000]).unwrap();

        download_models(&reqwest::Client::new(), dir.path(), artifacts, &|_, _| {}).await.unwrap();

        assert_eq!(*ranges.lock().unwrap(), vec![Some(4_000)]);
        assert_eq!(std::fs::read(dir.path().join("emb.onnx")).unwrap(), body);
    }

    #[tokio::test]
    async fn bad_checksum_removes_partial() {
        let body = b"tampered".repeat(100);
        let (base, _) = serve(vec![("/emb.onnx", body.clone())]).await;
        let mut artifact = plain(&base, "emb.onnx", &body);
        artifact.download_sha256 = leak(sha(b"something else"));
        let artifacts: &'static [Artifact] = Box::leak(Box::new([artifact]));
        let dir = tempfile::tempdir().unwrap();

        let err = download_models(&reqwest::Client::new(), dir.path(), artifacts, &|_, _| {}).await;

        assert!(err.unwrap_err().contains("dañada"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn http_error_is_reported() {
        let (base, _) = serve(vec![]).await;
        let artifacts: &'static [Artifact] = Box::leak(Box::new([plain(&base, "emb.onnx", b"x")]));
        let dir = tempfile::tempdir().unwrap();
        let err = download_models(&reqwest::Client::new(), dir.path(), artifacts, &|_, _| {}).await;
        assert!(err.unwrap_err().contains("404"));
    }

    #[test]
    fn official_urls_are_https_github_releases() {
        for a in &ARTIFACTS {
            assert!(a.url.starts_with("https://github.com/k2-fsa/sherpa-onnx/releases/download/"));
            assert_eq!(a.download_sha256.len(), 64);
        }
        assert!(https_client().is_ok());
    }
}
