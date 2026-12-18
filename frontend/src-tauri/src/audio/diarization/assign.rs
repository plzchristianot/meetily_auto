//! Matches diarization turns to transcript segments of the system channel.

use std::collections::HashMap;

/// Label that transcription gives to everything heard through system audio.
pub const SYSTEM_LABEL: &str = "Otros";
const SPEAKER_PREFIX: &str = "Hablante ";

/// One stretch of the system track spoken by one (engine-numbered) speaker. Seconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub start: f64,
    pub end: f64,
    pub speaker: u32,
}

/// What the engine found in a track.
#[derive(Debug, Clone, Default)]
pub struct DiarizationResult {
    pub turns: Vec<Turn>,
    /// Mean L2-normalized voice embedding of each engine speaker, normalized again.
    pub centroids: HashMap<u32, Vec<f32>>,
}

/// `"Hablante N"`, N from 1.
pub fn speaker_label(n: usize) -> String {
    format!("{SPEAKER_PREFIX}{n}")
}

/// True for labels this module writes, so a second run can relabel them.
pub fn is_speaker_label(label: &str) -> bool {
    label
        .strip_prefix(SPEAKER_PREFIX)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The engine speaker that talks most during `start..end`, if anyone does.
fn best_speaker(start: f64, end: f64, turns: &[Turn]) -> Option<u32> {
    let mut overlap: Vec<(u32, f64)> = Vec::new();
    for turn in turns {
        let shared = end.min(turn.end) - start.max(turn.start);
        if shared <= 0.0 {
            continue;
        }
        match overlap.iter_mut().find(|(speaker, _)| *speaker == turn.speaker) {
            Some((_, total)) => *total += shared,
            None => overlap.push((turn.speaker, shared)),
        }
    }
    // First listed wins a tie, so the result does not depend on hash order.
    overlap
        .into_iter()
        .fold(None, |best: Option<(u32, f64)>, (speaker, total)| match best {
            Some((_, most)) if most >= total => best,
            _ => Some((speaker, total)),
        })
        .map(|(speaker, _)| speaker)
}

/// Like [`assign_speakers`], also returning which label each engine speaker got.
pub fn assign_with_labels(
    segments: &[(String, f64, f64)],
    turns: &[Turn],
) -> (Vec<(String, String)>, HashMap<u32, String>) {
    let mut order: Vec<&(String, f64, f64)> = segments.iter().collect();
    order.sort_by(|a, b| a.1.total_cmp(&b.1));

    let mut labels: HashMap<u32, String> = HashMap::new();
    let mut assigned = Vec::new();
    for (id, start, end) in order {
        let Some(speaker) = best_speaker(*start, *end, turns) else {
            continue;
        };
        let next = labels.len() + 1;
        let label = labels.entry(speaker).or_insert_with(|| speaker_label(next));
        assigned.push((id.clone(), label.clone()));
    }
    (assigned, labels)
}

/// Gives each system segment the speaker that overlaps it most, numbered by first
/// appearance from 1. Segments that no turn overlaps are left out (they stay "Otros").
pub fn assign_speakers(segments: &[(String, f64, f64)], turns: &[Turn]) -> Vec<(String, String)> {
    assign_with_labels(segments, turns).0
}

/// A saved transcript row: id, speaker label, audio start and end in seconds.
pub type Row = (String, Option<String>, Option<f64>, Option<f64>);

/// The rows that came from system audio: "Otros", or a "Hablante N" from an earlier run.
/// Microphone rows and names the user chose are never touched.
pub fn system_segments(rows: &[Row]) -> Vec<(String, f64, f64)> {
    rows.iter()
        .filter_map(|(id, speaker, start, end)| {
            let speaker = speaker.as_deref()?;
            if speaker != SYSTEM_LABEL && !is_speaker_label(speaker) {
                return None;
            }
            Some((id.clone(), (*start)?, (*end)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(id: &str, start: f64, end: f64) -> (String, f64, f64) {
        (id.to_string(), start, end)
    }

    fn turn(start: f64, end: f64, speaker: u32) -> Turn {
        Turn { start, end, speaker }
    }

    fn row(id: &str, speaker: &str, start: f64, end: f64) -> Row {
        (id.to_string(), Some(speaker.to_string()), Some(start), Some(end))
    }

    #[test]
    fn assigns_max_overlap() {
        // 1 s of speaker 0, 3 s of speaker 1.
        let turns = [turn(0.0, 3.0, 0), turn(3.0, 10.0, 1)];
        let got = assign_speakers(&[seg("a", 2.0, 6.0)], &turns);
        assert_eq!(got, vec![("a".to_string(), "Hablante 1".to_string())]);

        let (_, labels) = assign_with_labels(&[seg("a", 2.0, 6.0)], &turns);
        assert_eq!(labels.get(&1).map(String::as_str), Some("Hablante 1"));
        assert!(!labels.contains_key(&0));
    }

    #[test]
    fn overlap_adds_up_across_turns_of_one_speaker() {
        let turns = [turn(0.0, 1.5, 4), turn(1.5, 3.5, 9), turn(3.5, 5.0, 4)];
        let got = assign_speakers(&[seg("a", 0.0, 5.0)], &turns);
        assert_eq!(got[0].1, "Hablante 1");
        let (_, labels) = assign_with_labels(&[seg("a", 0.0, 5.0)], &turns);
        assert!(labels.contains_key(&4));
    }

    #[test]
    fn renumbers_by_first_appearance() {
        let turns = [turn(0.0, 5.0, 7), turn(5.0, 10.0, 2), turn(10.0, 15.0, 7)];
        // Given out of order: numbering follows time, not input order or engine id.
        let segments = [seg("b", 6.0, 9.0), seg("c", 11.0, 14.0), seg("a", 1.0, 4.0)];
        let mut got = assign_speakers(&segments, &turns);
        got.sort();
        assert_eq!(
            got,
            vec![
                ("a".to_string(), "Hablante 1".to_string()),
                ("b".to_string(), "Hablante 2".to_string()),
                ("c".to_string(), "Hablante 1".to_string()),
            ]
        );
    }

    #[test]
    fn no_overlap_keeps_otros() {
        let turns = [turn(0.0, 2.0, 0)];
        let got = assign_speakers(&[seg("a", 3.0, 5.0), seg("b", 2.0, 2.5)], &turns);
        assert!(got.is_empty());
        // Touching at an edge is not overlapping.
        assert!(assign_speakers(&[seg("c", 2.0, 4.0)], &turns).is_empty());
    }

    #[test]
    fn yo_segments_untouched() {
        let rows = vec![
            row("mic", "Yo", 0.0, 4.0),
            row("named", "Christian", 0.0, 4.0),
            row("sys", "Otros", 0.0, 4.0),
            row("again", "Hablante 3", 5.0, 6.0),
            row("renamed", "Ana", 5.0, 6.0),
            ("untimed".to_string(), Some("Otros".to_string()), None, Some(1.0)),
            ("unlabeled".to_string(), None, Some(0.0), Some(1.0)),
        ];
        let segments = system_segments(&rows);
        let ids: Vec<&str> = segments.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(ids, vec!["sys", "again"]);

        let got = assign_speakers(&segments, &[turn(0.0, 10.0, 0)]);
        let ids: Vec<&str> = got.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(ids, vec!["sys", "again"]);
    }

    #[test]
    fn speaker_labels_are_recognized() {
        assert!(is_speaker_label("Hablante 1"));
        assert!(is_speaker_label("Hablante 12"));
        assert!(!is_speaker_label("Hablante "));
        assert!(!is_speaker_label("Hablante X"));
        assert!(!is_speaker_label("Otros"));
    }
}
