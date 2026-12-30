use crate::api::TranscriptSegment;
use chrono::Utc;
use sqlx::{Connection, Error as SqlxError, SqlitePool};
use tracing::{error, info};
use uuid::Uuid;

pub struct TranscriptsRepository;

/// When the recording began, from the meeting folder's metadata.json (saved at recording start).
/// Meetings are dated by their start, not by when the transcript was saved at the end of the call.
pub(crate) fn started_at(folder_path: Option<&str>) -> Option<chrono::DateTime<Utc>> {
    let text = std::fs::read_to_string(std::path::Path::new(folder_path?).join("metadata.json")).ok()?;
    let metadata: serde_json::Value = serde_json::from_str(&text).ok()?;
    chrono::DateTime::parse_from_rfc3339(metadata["created_at"].as_str()?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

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
        let created_at = started_at(folder_path.as_deref()).unwrap_or(now);

        // 1. Create the new meeting
        let result = sqlx::query(
            "INSERT INTO meetings (id, title, created_at, updated_at, folder_path) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&meeting_id)
        .bind(meeting_title)
        .bind(created_at)
        .bind(now)
        .bind(&folder_path)
        .execute(&mut *transaction)
        .await;

        if let Err(e) = result {
            error!("Failed to create meeting '{}': {}", meeting_title, e);
            transaction.rollback().await?;
            return Err(e);
        }

        info!("Successfully created meeting with id: {}", meeting_id);

        // 2. Save each transcript segment with audio timing fields
        for segment in transcripts {
            let transcript_id = format!("transcript-{}", Uuid::new_v4());
            let result = sqlx::query(
                "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, audio_start_time, audio_end_time, duration)
                 VALUES (?, ?, ?, ?, ?, ?, ?)"
            )
            .bind(&transcript_id)
            .bind(&meeting_id)
            .bind(&segment.text)
            .bind(&segment.timestamp)
            .bind(segment.audio_start_time)
            .bind(segment.audio_end_time)
            .bind(segment.duration)
            .execute(&mut *transaction)
            .await;

            if let Err(e) = result {
                error!(
                    "Failed to save transcript segment for meeting {}: {}",
                    meeting_id, e
                );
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

    /// Trascrivi: writes speaker labels onto the transcripts of the meeting recorded in
    /// `folder_path`, matching segments by `audio_start_time`. Returns rows updated (0 when the
    /// frontend has not saved the meeting yet).
    pub async fn set_speakers_for_folder(
        pool: &SqlitePool,
        folder_path: &str,
        speakers: &[(f64, String)],
    ) -> Result<u64, SqlxError> {
        let mut tx = pool.begin().await?;
        let mut updated = 0;
        for (start, name) in speakers {
            updated += sqlx::query(
                "UPDATE transcripts SET speaker = ?
                 WHERE meeting_id IN (SELECT id FROM meetings WHERE folder_path = ?)
                   AND ABS(audio_start_time - ?) < 0.01",
            )
            .bind(name)
            .bind(folder_path)
            .bind(start)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        tx.commit().await?;
        Ok(updated)
    }

    /// Trascrivi: manual rename of one speaker label within a meeting.
    pub async fn rename_speaker(pool: &SqlitePool, meeting_id: &str, from: &str, to: &str) -> Result<u64, SqlxError> {
        Ok(sqlx::query("UPDATE transcripts SET speaker = ? WHERE meeting_id = ? AND speaker = ?")
            .bind(to)
            .bind(meeting_id)
            .bind(from)
            .execute(pool)
            .await?
            .rows_affected())
    }

    pub async fn meeting_for_folder(pool: &SqlitePool, folder_path: &str) -> Result<Option<String>, SqlxError> {
        sqlx::query_scalar("SELECT id FROM meetings WHERE folder_path = ?").bind(folder_path).fetch_optional(pool).await
    }

    pub async fn folder_for_meeting(pool: &SqlitePool, meeting_id: &str) -> Result<Option<String>, SqlxError> {
        let folder: Option<Option<String>> = sqlx::query_scalar("SELECT folder_path FROM meetings WHERE id = ?")
            .bind(meeting_id)
            .fetch_optional(pool)
            .await?;
        Ok(folder.flatten())
    }
}
