use crate::api::{TranscriptSearchResult, TranscriptSegment};
use chrono::Utc;
use sqlx::{Connection, Error as SqlxError, SqlitePool};
use log::{error, info};
use uuid::Uuid;

pub struct TranscriptsRepository;

impl TranscriptsRepository {
    /// Saves a new meeting and its associated transcript segments.
    /// This function uses a transaction to ensure that either both the meeting
    /// and all its transcripts are saved, or none of them are.
    pub async fn save_transcript(
        pool: &SqlitePool,
        meeting_title: &str,
        transcripts: &[TranscriptSegment],
        folder_path: Option<String>,
    ) -> Result<String, SqlxError> {
        let meeting_id = format!("meeting-{}", Uuid::new_v4());

        let mut conn = pool.acquire().await?;
        let mut transaction = conn.begin().await?;

        let now = Utc::now();

        // 1. Create the new meeting
        let result = sqlx::query(
            "INSERT INTO meetings (id, title, created_at, updated_at, folder_path) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&meeting_id)
        .bind(meeting_title)
        .bind(now)
        .bind(now)
        .bind(&folder_path)
        .execute(&mut *transaction)
        .await;

        if let Err(e) = result {
            error!("Failed to create meeting with id: {}", meeting_id);
            transaction.rollback().await?;
            return Err(e);
        }

        info!("Successfully created meeting with id: {}", meeting_id);

        // 2. Save each transcript segment with audio timing fields
        for segment in transcripts {
            let transcript_id = format!("transcript-{}", Uuid::new_v4());
            let result = sqlx::query(
                "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, duration, speaker)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)"
            )
            .bind(&transcript_id)
            .bind(&meeting_id)
            .bind(&segment.text)
            .bind(&segment.timestamp)
            .bind(segment.audio_start_time)
            .bind(segment.audio_end_time)
            .bind(segment.duration)
            .bind(&segment.speaker)
            .execute(&mut *transaction)
            .await;

            if let Err(e) = result {
                error!("Failed to save transcript segment for meeting {}", meeting_id);
                transaction.rollback().await?;
                return Err(e);
            }
        }

        info!(
            "Successfully saved {} transcript segments for meeting {}",
            transcripts.len(),
            meeting_id
        );

        // Commit the transaction
        transaction.commit().await?;

        Ok(meeting_id)
    }

    /// Searches for a query string within the transcripts.
    /// It returns a list of matching transcripts with context.
    pub async fn search_transcripts(
        pool: &SqlitePool,
        query: &str,
    ) -> Result<Vec<TranscriptSearchResult>, SqlxError> {
        if query.trim().is_empty() {
            return Ok(Vec::new());
        }

        let search_query = format!("%{}%", query.to_lowercase());

        let rows = sqlx::query_as::<_, (String, String, String, String)>(
            "SELECT m.id, m.title, t.transcript, t.timestamp
             FROM meetings m
             JOIN transcripts t ON m.id = t.meeting_id
             WHERE LOWER(t.transcript) LIKE ?",
        )
        .bind(&search_query)
        .fetch_all(pool)
        .await?;

        let results = rows
            .into_iter()
            .map(|(id, title, transcript, timestamp)| {
                let match_context = Self::get_match_context(&transcript, query);
                TranscriptSearchResult {
                    id,
                    title,
                    match_context,
                    timestamp,
                }
            })
            .collect();

        Ok(results)
    }

    /// Id, speaker and audio times of every segment of a meeting (no text).
    pub async fn speaker_rows(
        pool: &SqlitePool,
        meeting_id: &str,
    ) -> Result<Vec<(String, Option<String>, Option<f64>, Option<f64>)>, SqlxError> {
        sqlx::query_as(
            "SELECT id, speaker, audio_start_time, audio_end_time FROM transcripts WHERE meeting_id = ?",
        )
        .bind(meeting_id)
        .fetch_all(pool)
        .await
    }

    /// Sets each `(id, old, new)` speaker in one transaction. A row whose label is no longer
    /// `old` (renamed meanwhile) is left alone. Returns how many rows changed.
    pub async fn apply_speaker_labels(
        pool: &SqlitePool,
        meeting_id: &str,
        changes: &[(String, String, String)],
    ) -> Result<u64, SqlxError> {
        let mut transaction = pool.begin().await?;
        let mut changed = 0;
        for (id, old, new) in changes {
            changed += sqlx::query(
                "UPDATE transcripts SET speaker = ? WHERE id = ? AND meeting_id = ? AND speaker = ?",
            )
            .bind(new)
            .bind(id)
            .bind(meeting_id)
            .bind(old)
            .execute(&mut *transaction)
            .await?
            .rows_affected();
        }
        transaction.commit().await?;
        Ok(changed)
    }

    /// Helper function to extract a snippet of text around the first match of a query.
    fn get_match_context(transcript: &str, query: &str) -> String {
        let transcript_lower = transcript.to_lowercase();
        let query_lower = query.to_lowercase();

        match transcript_lower.find(&query_lower) {
            Some(match_index) => {
                let start_index = match_index.saturating_sub(100);
                let end_index = (match_index + query.len() + 100).min(transcript.len());

                let mut context = String::new();
                if start_index > 0 {
                    context.push_str("...");
                }
                context.push_str(&transcript[start_index..end_index]);
                if end_index < transcript.len() {
                    context.push_str("...");
                }
                context
            }
            None => transcript.chars().take(200).collect(), // Fallback to the start of the transcript
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::repositories::meeting::MeetingsRepository;
    use sqlx::sqlite::SqlitePoolOptions;

    #[tokio::test]
    async fn saves_and_reads_speaker() {
        // A single connection, so every query sees the same in-memory database
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let segments = vec![
            TranscriptSegment {
                id: "s-1".to_string(),
                text: "first".to_string(),
                timestamp: "10:00:00".to_string(),
                audio_start_time: Some(0.0),
                audio_end_time: Some(1.0),
                duration: Some(1.0),
                speaker: Some("Yo".to_string()),
            },
            // Payload from before the field existed
            serde_json::from_value(serde_json::json!({
                "id": "s-2",
                "text": "second",
                "timestamp": "10:00:01",
                "audio_start_time": 2.0
            }))
            .unwrap(),
        ];

        let meeting_id = TranscriptsRepository::save_transcript(&pool, "Synthetic", &segments, None)
            .await
            .unwrap();

        let (page, _) =
            MeetingsRepository::get_meeting_transcripts_paginated(&pool, &meeting_id, 10, 0)
                .await
                .unwrap();
        let speakers: Vec<_> = page.iter().map(|t| t.speaker.as_deref()).collect();
        assert_eq!(speakers, vec![Some("Yo"), None]);

        let details = MeetingsRepository::get_meeting(&pool, &meeting_id)
            .await
            .unwrap()
            .unwrap();
        assert!(details
            .transcripts
            .iter()
            .any(|t| t.text == "first" && t.speaker.as_deref() == Some("Yo")));
    }

    #[tokio::test]
    async fn applies_speaker_labels_only_where_unchanged() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let segment = |text: &str, start: f64, speaker: &str| TranscriptSegment {
            id: text.to_string(),
            text: text.to_string(),
            timestamp: "10:00:00".to_string(),
            audio_start_time: Some(start),
            audio_end_time: Some(start + 1.0),
            duration: Some(1.0),
            speaker: Some(speaker.to_string()),
        };
        let mine = TranscriptsRepository::save_transcript(
            &pool,
            "Synthetic",
            &[segment("a", 0.0, "Otros"), segment("b", 2.0, "Yo"), segment("c", 4.0, "Otros")],
            None,
        )
        .await
        .unwrap();
        let other = TranscriptsRepository::save_transcript(&pool, "Other", &[segment("d", 0.0, "Otros")], None)
            .await
            .unwrap();

        let rows = TranscriptsRepository::speaker_rows(&pool, &mine).await.unwrap();
        assert_eq!(rows.len(), 3);
        let id_at = |start: f64| rows.iter().find(|r| r.2 == Some(start)).unwrap().0.clone();
        let other_id = TranscriptsRepository::speaker_rows(&pool, &other).await.unwrap()[0].0.clone();

        let changes = vec![
            (id_at(0.0), "Otros".to_string(), "Hablante 1".to_string()),
            // Renamed by the user since it was read.
            (id_at(4.0), "Hablante 9".to_string(), "Hablante 2".to_string()),
            // Belongs to another meeting.
            (other_id, "Otros".to_string(), "Hablante 1".to_string()),
        ];
        let changed = TranscriptsRepository::apply_speaker_labels(&pool, &mine, &changes).await.unwrap();
        assert_eq!(changed, 1);

        let speakers = |rows: Vec<(String, Option<String>, Option<f64>, Option<f64>)>| {
            let mut v: Vec<_> = rows.into_iter().map(|r| (r.2.unwrap() as i32, r.1.unwrap())).collect();
            v.sort();
            v
        };
        assert_eq!(
            speakers(TranscriptsRepository::speaker_rows(&pool, &mine).await.unwrap()),
            vec![(0, "Hablante 1".into()), (2, "Yo".into()), (4, "Otros".into())]
        );
        assert_eq!(
            TranscriptsRepository::speaker_rows(&pool, &other).await.unwrap()[0].1.as_deref(),
            Some("Otros")
        );
    }
}
