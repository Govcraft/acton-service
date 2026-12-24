//! JSONL archival for audit events before retention purge
//!
//! Archives events as one-JSON-per-line files before they are permanently
//! deleted by the retention cleanup process.

use std::io;
use std::path::{Path, PathBuf};

use chrono::Utc;
use tokio::fs::{self, File};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};

use super::event::AuditEvent;
use super::AuditEventId;
use crate::error::Error;

/// Write newline-delimited JSON to a new, uniquely named archive.
///
/// A complete, synced file is published by renaming a temporary file
/// within the archive directory. An interrupted write may leave a hidden
/// `.partial` file, which is never used as evidence of archival.
pub async fn archive_events(events: &[AuditEvent], archive_dir: &Path) -> Result<PathBuf, Error> {
    let timestamp = Utc::now().format("%Y%m%d_%H%M%S");
    let name = format!("audit_archive_{timestamp}_{}.jsonl", AuditEventId::new());
    publish(events, archive_dir, &name).await
}

/// A failed purge can leave the very same batch in storage. Use the ordered
/// fixed-width event IDs to locate its archive and verify the bytes before
/// allowing a retry. A changed set of IDs constitutes a different batch.
pub(super) async fn archive_retention_batch(
    events: &[AuditEvent],
    archive_dir: &Path,
) -> Result<PathBuf, Error> {
    let mut batch = blake3::Hasher::new();
    for event in events {
        batch.update(event.id.as_uuid().as_bytes());
    }
    let name = format!("audit_archive_batch_{}.jsonl", batch.finalize().to_hex());
    publish(events, archive_dir, &name).await
}

async fn publish(events: &[AuditEvent], dir: &Path, name: &str) -> Result<PathBuf, Error> {
    if events.is_empty() {
        return Err(Error::Internal("No events to archive".into()));
    }
    let path = dir.join(name);
    let failed = |error| {
        Error::Internal(format!(
            "Failed to archive events in {}: {error}",
            path.display()
        ))
    };
    fs::create_dir_all(dir).await.map_err(failed)?;
    match File::open(&path).await {
        Ok(file) => verify_archive(file, events).await.map_err(failed)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let temp = dir.join(format!(".audit_{}.partial", AuditEventId::new()));
            let file = File::create_new(&temp).await.map_err(failed)?;
            if let Err(error) = write_archive(file, events, &temp, &path).await {
                let _ = fs::remove_file(&temp).await;
                return Err(failed(error));
            }
        }
        Err(error) => return Err(failed(error)),
    }
    #[cfg(unix)]
    File::open(dir)
        .await
        .map_err(failed)?
        .sync_all()
        .await
        .map_err(failed)?;

    tracing::info!(events = events.len(), path = %path.display(), "Audit archive ready");
    Ok(path)
}

fn json_line(event: &AuditEvent) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');
    Ok(line)
}

async fn write_archive(
    file: File,
    events: &[AuditEvent],
    temp: &Path,
    path: &Path,
) -> io::Result<()> {
    let mut writer = BufWriter::new(file);
    for event in events {
        writer.write_all(&json_line(event)?).await?;
    }
    writer.flush().await?;
    writer.get_ref().sync_all().await?;
    drop(writer);
    fs::rename(temp, path).await
}

async fn verify_archive(file: File, events: &[AuditEvent]) -> io::Result<()> {
    let mismatch = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "existing archive differs from batch",
        )
    };
    let mut reader = BufReader::new(file);
    let mut actual = Vec::new();
    for event in events {
        let expected = json_line(event)?;
        actual.resize(expected.len(), 0);
        reader.read_exact(&mut actual).await?;
        if actual != expected {
            return Err(mismatch());
        }
    }
    if !reader.fill_buf().await?.is_empty() {
        return Err(mismatch());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::event::{AuditEventKind, AuditSeverity};

    fn make_test_event(seq: u64) -> AuditEvent {
        let mut event = AuditEvent::new(
            AuditEventKind::HttpRequest,
            AuditSeverity::Informational,
            "test-service".to_string(),
        );
        event.sequence = seq;
        event.hash = Some(format!("hash_{}", seq));
        event
    }

    #[tokio::test]
    async fn test_archive_events_creates_file() {
        let dir = tempfile::tempdir().unwrap();
        let events = vec![make_test_event(1), make_test_event(2), make_test_event(3)];

        let path = archive_events(&events, dir.path()).await.unwrap();
        assert!(path.exists());
        assert!(path.extension().unwrap() == "jsonl");

        let contents = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 3);

        // Each line should be valid JSON
        for line in &lines {
            let event: AuditEvent = serde_json::from_str(line).unwrap();
            assert_eq!(event.service_name, "test-service");
        }
    }

    #[tokio::test]
    async fn test_archive_events_creates_directory() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b").join("c");
        let events = vec![make_test_event(1)];

        let path = archive_events(&events, &nested).await.unwrap();
        assert!(path.exists());
        assert!(nested.exists());
    }

    #[tokio::test]
    async fn simultaneous_archives_do_not_replace_one_another() {
        let dir = tempfile::tempdir().unwrap();
        let first = [make_test_event(11)];
        let second = [make_test_event(12)];
        let (one, two) = tokio::try_join!(
            archive_events(&first, dir.path()),
            archive_events(&second, dir.path())
        )
        .unwrap();
        assert_ne!(one, two);
        for (path, sequence) in [(one, 11), (two, 12)] {
            let data = tokio::fs::read(path).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<AuditEvent>(&data)
                    .unwrap()
                    .sequence,
                sequence
            );
        }
    }

    #[tokio::test]
    async fn test_archive_events_empty_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let result = archive_events(&[], dir.path()).await;
        assert!(result.is_err());
    }
}
