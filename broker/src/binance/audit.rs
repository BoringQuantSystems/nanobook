//! Audit log integration for Binance idempotency tracking.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use nanobook::Symbol;
use serde::Serialize;
use time::OffsetDateTime;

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
    },
    /// The order was refused or never sent, so its sequence number is free again.
    #[serde(rename = "order_failed")]
    OrderFailed {
        #[serde(with = "time::serde::rfc3339")]
        timestamp: OffsetDateTime,
        sequence: u64,
        client_order_id: String,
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

/// Log that an order is about to be sent.
///
/// A crash after this line leaves the sequence number taken, so the order cannot
/// be sent twice.
///
/// # Errors
///
/// Returns an error when the line is not on disk. Do not send the order then.
pub fn log_order_intent(
    path: &Path,
    symbol: Symbol,
    sequence: u64,
    client_order_id: &str,
) -> std::io::Result<()> {
    append_event(
        path,
        &AuditEvent::OrderIntent {
            timestamp: OffsetDateTime::now_utc(),
            symbol: symbol.as_str().to_string(),
            sequence,
            client_order_id: client_order_id.to_string(),
        },
    )
}

/// Log that an order was refused or never sent.
pub fn log_order_failed(path: &Path, sequence: u64, client_order_id: &str, reason: &str) {
    let event = AuditEvent::OrderFailed {
        timestamp: OffsetDateTime::now_utc(),
        sequence,
        client_order_id: client_order_id.to_string(),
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
    if file.metadata()?.len() > 0 {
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
/// outcome is not known: an `order_intent` without a later `order_failed`.
/// Handles file not found as false (no audit log = no duplicate).
///
/// # Errors
///
/// Returns an error when the file cannot be read. Do not send the order then.
pub fn check_audit_log_for_sequence(path: &Path, sequence: u64) -> Result<bool, std::io::Error> {
    // A crash can cut a line off in the middle of a character. That line counts
    // as torn. It must not make the other lines unreadable.
    let content = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut intent_open = false;
    for line in content.lines() {
        // A torn line is an intent that never got as far as the send.
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("sequence").and_then(|v| v.as_u64()) != Some(sequence) {
            continue;
        }
        match value.get("event_type").and_then(|v| v.as_str()) {
            Some("order_submitted") => return Ok(true),
            Some("order_intent") => intent_open = true,
            Some("order_failed") => intent_open = false,
            _ => {}
        }
    }

    Ok(intent_open)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn a_record_after_a_torn_line_can_be_read() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        std::fs::write(&path, r#"{"event_type"#).unwrap();

        log_order_intent(&path, Symbol::new("BTC"), 7, "cid-7").unwrap();
        log_order_intent(&path, Symbol::new("BTC"), 8, "cid-8").unwrap();

        assert!(check_audit_log_for_sequence(&path, 7).unwrap());
        assert!(check_audit_log_for_sequence(&path, 8).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);
    }

    #[test]
    fn a_line_cut_off_inside_a_character_hides_nothing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("audit.jsonl");
        log_order_intent(&path, Symbol::new("BTC"), 7, "cid-7").unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(b"{\"client_order_id\":\"\xc3");
        std::fs::write(&path, bytes).unwrap();

        assert!(check_audit_log_for_sequence(&path, 7).unwrap());
        assert!(!check_audit_log_for_sequence(&path, 8).unwrap());
        log_order_intent(&path, Symbol::new("BTC"), 8, "cid-8").unwrap();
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
        log_order_intent(&path, Symbol::new("BTC"), 4, "cid").unwrap();
        assert!(check_audit_log_for_sequence(&path, 4).unwrap());
        assert!(!check_audit_log_for_sequence(&path, 5).unwrap());

        log_order_failed(&path, 4, "cid", "refused");
        assert!(!check_audit_log_for_sequence(&path, 4).unwrap());

        // A later try that was sent keeps the number.
        log_order_intent(&path, Symbol::new("BTC"), 4, "cid-2").unwrap();
        assert!(check_audit_log_for_sequence(&path, 4).unwrap());
    }

    #[test]
    fn an_unreadable_audit_log_is_an_error() {
        let dir = TempDir::new().unwrap();
        // A directory exists but cannot be read as a file.
        assert!(check_audit_log_for_sequence(dir.path(), 1).is_err());
        assert!(log_order_intent(dir.path(), Symbol::new("BTC"), 1, "cid").is_err());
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
