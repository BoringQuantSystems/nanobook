//! Audit log integration for Binance idempotency tracking.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use nanobook::Symbol;
use serde::Serialize;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::types::OrderId;

/// Audit log event types.
#[derive(Debug, Serialize)]
#[serde(tag = "event_type")]
enum AuditEvent {
    #[serde(rename = "order_submitted")]
    OrderSubmitted {
        #[serde(with = "time::serde::rfc3339")]
        timestamp: OffsetDateTime,
        order_id: u64,
        symbol: String,
        sequence: u64,
        client_order_id: String,
    },
    /// Written before the order is sent.
    #[serde(rename = "order_intent")]
    OrderIntent {
        #[serde(with = "time::serde::rfc3339")]
        timestamp: OffsetDateTime,
        symbol: String,
        sequence: u64,
        client_order_id: String,
        /// Two attempts can share the sequence number and the client order id.
        attempt: String,
    },
    /// The order was refused or never sent, so this attempt no longer needs its
    /// sequence number.
    #[serde(rename = "order_failed")]
    OrderFailed {
        #[serde(with = "time::serde::rfc3339")]
        timestamp: OffsetDateTime,
        sequence: u64,
        client_order_id: String,
        attempt: String,
        reason: String,
    },
    #[serde(rename = "order_filled")]
    OrderFilled {
        #[serde(with = "time::serde::rfc3339")]
        timestamp: OffsetDateTime,
        order_id: u64,
        sequence: u64,
    },
    #[serde(rename = "idempotency_rejection")]
    IdempotencyRejection {
        #[serde(with = "time::serde::rfc3339")]
        timestamp: OffsetDateTime,
        symbol: String,
        sequence: u64,
        client_order_id: String,
        reason: String,
    },
}

/// Take a sequence number for an order that is about to be sent.
///
/// Returns the id of this attempt, or `None` when an order or another attempt
/// has the number. That can be an attempt of another thread, broker or program
/// that writes to the same file: each one writes its intent and then reads the
/// file, and the first open intent in the file has the number. The file must be
/// on a local disk, because a network disk can lose the order of the lines.
///
/// A crash after this call leaves the sequence number taken, so the order cannot
/// be sent twice.
///
/// # Errors
///
/// Returns an error when the file cannot be read or the line is not on disk. Do
/// not send the order then.
pub(crate) fn take_sequence(
    path: &Path,
    symbol: Symbol,
    sequence: u64,
    client_order_id: &str,
) -> std::io::Result<Option<String>> {
    if holder_of(path, sequence)?.is_some() {
        return Ok(None);
    }
    let attempt = Uuid::new_v4().simple().to_string();
    append_event(
        path,
        &AuditEvent::OrderIntent {
            timestamp: OffsetDateTime::now_utc(),
            symbol: symbol.as_str().to_string(),
            sequence,
            client_order_id: client_order_id.to_string(),
            attempt: attempt.clone(),
        },
    )?;
    let holder = holder_of(path, sequence);
    if matches!(&holder, Ok(Some(Holder::Attempt(first))) if *first == attempt) {
        return Ok(Some(attempt));
    }
    let reason = "another attempt has the sequence number";
    free_sequence(path, sequence, client_order_id, &attempt, reason);
    holder.map(|_| None)
}

/// Log that the order of an attempt was refused or never sent.
pub(crate) fn free_sequence(
    path: &Path,
    sequence: u64,
    client_order_id: &str,
    attempt: &str,
    reason: &str,
) {
    let event = AuditEvent::OrderFailed {
        timestamp: OffsetDateTime::now_utc(),
        sequence,
        client_order_id: client_order_id.to_string(),
        attempt: attempt.to_string(),
        reason: reason.to_string(),
    };

    write_audit_event(path, &event);
}

/// Log an order submission event to the audit log.
pub fn log_order_submitted(
    path: &Path,
    order_id: OrderId,
    symbol: Symbol,
    sequence: u64,
    client_order_id: &str,
) {
    let event = AuditEvent::OrderSubmitted {
        timestamp: OffsetDateTime::now_utc(),
        order_id: order_id.0,
        symbol: symbol.as_str().to_string(),
        sequence,
        client_order_id: client_order_id.to_string(),
    };

    write_audit_event(path, &event);
}

/// Log an order fill event to the audit log.
pub fn log_order_filled(path: &Path, order_id: OrderId, sequence: u64) {
    let event = AuditEvent::OrderFilled {
        timestamp: OffsetDateTime::now_utc(),
        order_id: order_id.0,
        sequence,
    };

    write_audit_event(path, &event);
}

/// Log an idempotency rejection event to the audit log.
pub fn log_idempotency_rejection(
    path: &Path,
    symbol: Symbol,
    sequence: u64,
    client_order_id: &str,
    reason: &str,
) {
    let event = AuditEvent::IdempotencyRejection {
        timestamp: OffsetDateTime::now_utc(),
        symbol: symbol.as_str().to_string(),
        sequence,
        client_order_id: client_order_id.to_string(),
        reason: reason.to_string(),
    };

    write_audit_event(path, &event);
}

/// Write an audit event to the log file (JSONL format). A failure is only logged.
fn write_audit_event(path: &Path, event: &AuditEvent) {
    if let Err(e) = append_event(path, event) {
        log::warn!("Failed to write audit log entry to {path:?}: {e}");
    }
}

/// The directory that has the name of an existing file. `path` can be a link to it.
fn directory_of(path: &Path) -> std::io::Result<PathBuf> {
    let mut file = path.canonicalize()?;
    file.pop();
    Ok(file)
}

/// Bring the name of an existing file in its directory to the disk, which a sync of
/// the file itself does not do. Without it, a power cut can take a new log away, and
/// with it the order that is about to be sent. Windows has no such call.
fn sync_directory_of(path: &Path) -> std::io::Result<()> {
    if !cfg!(unix) {
        return Ok(());
    }
    let sync = || std::fs::File::open(directory_of(path)?)?.sync_all();
    sync().map_err(|error| {
        let text = format!(
            "the directory of {} cannot be brought to the disk: {error}. Make it readable for \
             this user, or use a log on a local disk",
            path.display()
        );
        std::io::Error::new(error.kind(), text)
    })
}

fn append_event(path: &Path, event: &AuditEvent) -> std::io::Result<()> {
    let mut line = serde_json::to_string(event)?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    // A write that failed halfway leaves a line without an end. Close it, or
    // this record joins it and nobody can read either.
    if file.metadata()?.len() == 0 {
        // The name of a new file. Before the first line, so a file with text always
        // has its name on the disk.
        sync_directory_of(path)?;
    } else {
        let mut last = [0];
        file.seek(SeekFrom::End(-1))?;
        file.read_exact(&mut last)?;
        if last != *b"\n" {
            line.insert(0, '\n');
        }
    }
    file.write_all(line.as_bytes())?;
    file.sync_data()
}

/// Check if a sequence number is already used in the audit log.
///
/// A number is used by an order that was submitted, and by an order whose
/// outcome is not known: an `order_intent` without an `order_failed` of the same
/// attempt. Handles file not found as false (no audit log = no duplicate).
///
/// # Errors
///
/// Returns an error when the file cannot be read. Do not send the order then.
pub fn check_audit_log_for_sequence(path: &Path, sequence: u64) -> Result<bool, std::io::Error> {
    Ok(holder_of(path, sequence)?.is_some())
}

/// Who has a sequence number.
enum Holder {
    /// An order that was submitted.
    Order,
    /// The first attempt whose outcome is not known.
    Attempt(String),
}

fn holder_of(path: &Path, sequence: u64) -> std::io::Result<Option<Holder>> {
    // A crash can cut a line off in the middle of a character. That line counts
    // as torn. It must not make the other lines unreadable.
    let content = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut open_attempts = Vec::new();
    for line in content.lines() {
        // A torn line is an intent that never got as far as the send.
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("sequence").and_then(|v| v.as_u64()) != Some(sequence) {
            continue;
        }
        let text_of = |name| value.get(name).and_then(|v| v.as_str()).unwrap_or_default();
        let attempt = text_of("attempt");
        match text_of("event_type") {
            "order_submitted" => return Ok(Some(Holder::Order)),
            "order_intent" => open_attempts.push(attempt.to_string()),
            "order_failed" => open_attempts.retain(|open| open != attempt),
            _ => {}
        }
    }

    Ok(open_attempts.into_iter().next().map(Holder::Attempt))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn take(path: &Path, sequence: u64, client_order_id: &str) -> String {
        take_sequence(path, Symbol::new("BTC"), sequence, client_order_id)
            .unwrap()
            .expect("the number is free")
    }

    #[test]
    fn a_record_after_a_torn_line_can_be_read() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, r#"{"event_type"#).unwrap();

        take(&path, 7, "cid-7");
        take(&path, 8, "cid-8");

        assert!(check_audit_log_for_sequence(&path, 7).unwrap());
        assert!(check_audit_log_for_sequence(&path, 8).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);
    }

    /// This file has no name in any directory, so none can be brought to the disk.
    #[test]
    #[cfg(target_os = "linux")]
    fn no_number_is_taken_in_a_new_log_that_a_power_cut_can_take_away() {
        use std::os::fd::AsRawFd;

        let file = tempfile::tempfile().unwrap();
        let path = format!("/proc/self/fd/{}", file.as_raw_fd());
        let taken = take_sequence(Path::new(&path), Symbol::new("BTC"), 7, "cid-7");
        let error = taken.unwrap_err().to_string();
        assert!(error.contains("cannot be brought to the disk"), "{error}");
        assert!(error.contains(&path), "{error}");
        assert_eq!(file.metadata().unwrap().len(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn the_directory_of_a_log_behind_a_link_is_the_one_that_has_the_file() {
        let (links, logs) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let (link, log) = (links.path().join("log"), logs.path().join("audit.jsonl"));
        std::os::unix::fs::symlink(&log, &link).unwrap();
        take(&link, 7, "cid-7");
        assert!(check_audit_log_for_sequence(&log, 7).unwrap());
        let real = logs.path().canonicalize().unwrap();
        assert_eq!(directory_of(&link).unwrap(), real);
        // The file name alone is a path too.
        sync_directory_of(Path::new("Cargo.toml")).unwrap();
    }

    #[test]
    fn a_line_cut_off_inside_a_character_hides_nothing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        take(&path, 7, "cid-7");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"client_order_id\":\"\xc3");
        std::fs::write(&path, bytes).unwrap();

        assert!(check_audit_log_for_sequence(&path, 7).unwrap());
        assert!(!check_audit_log_for_sequence(&path, 8).unwrap());
        take(&path, 8, "cid-8");
        assert!(check_audit_log_for_sequence(&path, 8).unwrap());
    }

    #[test]
    fn test_check_audit_log_for_sequence() {
        let temp_dir = TempDir::new().unwrap();
        let log_path = temp_dir.path().join("audit.log");

        // Initially, no sequence exists
        assert!(!check_audit_log_for_sequence(&log_path, 1).unwrap());

        // Log an order with sequence 1
        log_order_submitted(&log_path, OrderId(100), Symbol::new("BTC"), 1, "test-cid-1");

        // Now sequence 1 should be found
        assert!(check_audit_log_for_sequence(&log_path, 1).unwrap());

        // Sequence 2 should not be found
        assert!(!check_audit_log_for_sequence(&log_path, 2).unwrap());

        // Log another order with sequence 2
        log_order_submitted(&log_path, OrderId(101), Symbol::new("ETH"), 2, "test-cid-2");

        // Both sequences should be found
        assert!(check_audit_log_for_sequence(&log_path, 1).unwrap());
        assert!(check_audit_log_for_sequence(&log_path, 2).unwrap());
    }

    #[test]
    fn an_intent_takes_the_sequence_until_the_order_failed() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("audit.log");
        let attempt = take(&path, 4, "cid");
        assert!(check_audit_log_for_sequence(&path, 4).unwrap());
        assert!(!check_audit_log_for_sequence(&path, 5).unwrap());

        free_sequence(&path, 4, "cid", &attempt, "refused");
        assert!(!check_audit_log_for_sequence(&path, 4).unwrap());

        // A later try that was sent keeps the number.
        take(&path, 4, "cid-2");
        assert!(check_audit_log_for_sequence(&path, 4).unwrap());
    }

    /// Two brokers that passed the first check at the same time.
    #[test]
    fn a_refused_attempt_does_not_free_the_number_of_another_one() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        // Also when both use the same client order id.
        for (sequence, second) in [(1, "cid-b"), (2, "cid-a")] {
            let unclear = take(&path, sequence, "cid-a");
            let late = AuditEvent::OrderIntent {
                timestamp: OffsetDateTime::now_utc(),
                symbol: "BTC".into(),
                sequence,
                client_order_id: second.into(),
                attempt: "late".into(),
            };
            append_event(&path, &late).unwrap();
            free_sequence(&path, sequence, second, "late", "refused");
            assert!(check_audit_log_for_sequence(&path, sequence).unwrap());

            free_sequence(&path, sequence, "cid-a", &unclear, "refused");
            assert!(!check_audit_log_for_sequence(&path, sequence).unwrap());
        }
    }

    #[test]
    fn one_of_many_attempts_at_the_same_time_gets_the_number() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        for sequence in 0..40 {
            let start = std::sync::Barrier::new(4);
            let try_once = || {
                start.wait();
                take_sequence(&path, Symbol::new("BTC"), sequence, "cid").unwrap()
            };
            let taken = std::thread::scope(|scope| {
                let tries: Vec<_> = (0..4).map(|_| scope.spawn(try_once)).collect();
                let results = tries.into_iter().map(|attempt| attempt.join().unwrap());
                results.flatten().count()
            });
            assert_eq!(taken, 1, "sequence {sequence}");
            assert!(check_audit_log_for_sequence(&path, sequence).unwrap());
        }
    }

    #[test]
    fn an_unreadable_audit_log_is_an_error() {
        let dir = TempDir::new().unwrap();
        // A directory exists but cannot be read as a file.
        assert!(check_audit_log_for_sequence(dir.path(), 1).is_err());
        assert!(take_sequence(dir.path(), Symbol::new("BTC"), 1, "cid").is_err());
    }

    #[test]
    fn test_audit_log_not_found_returns_false() {
        let temp_dir = TempDir::new().unwrap();
        let log_path = temp_dir.path().join("nonexistent.log");

        // Non-existent file should return false, not error
        assert!(!check_audit_log_for_sequence(&log_path, 1).unwrap());
    }

    #[test]
    fn test_audit_log_order_submitted() {
        let temp_dir = TempDir::new().unwrap();
        let log_path = temp_dir.path().join("audit.log");

        log_order_submitted(&log_path, OrderId(100), Symbol::new("BTC"), 1, "test-cid");

        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("order_submitted"));
        assert!(content.contains("100"));
        assert!(content.contains("BTC"));
        assert!(content.contains("1"));
        assert!(content.contains("test-cid"));
    }

    #[test]
    fn test_audit_log_order_filled() {
        let temp_dir = TempDir::new().unwrap();
        let log_path = temp_dir.path().join("audit.log");

        log_order_filled(&log_path, OrderId(100), 3);

        let content = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(content.lines().count(), 1);
        let event: serde_json::Value =
            serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(event["event_type"], "order_filled");
        assert_eq!(event["order_id"], 100);
        assert_eq!(event["sequence"], 3);
    }

    #[test]
    fn test_audit_log_idempotency_rejection() {
        let temp_dir = TempDir::new().unwrap();
        let log_path = temp_dir.path().join("audit.log");

        log_idempotency_rejection(
            &log_path,
            Symbol::new("BTC"),
            1,
            "test-cid",
            "duplicate sequence",
        );

        let content = std::fs::read_to_string(&log_path).unwrap();
        assert!(content.contains("idempotency_rejection"));
        assert!(content.contains("BTC"));
        assert!(content.contains("1"));
        assert!(content.contains("test-cid"));
        assert!(content.contains("duplicate sequence"));
    }
}
