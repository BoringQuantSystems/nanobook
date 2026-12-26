//! Error types for the rebalancer.

use std::path::PathBuf;

/// All errors that can occur during rebalancer operation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config error: {0}")]
    Config(String),

    #[error("failed to read config file {path}: {source}")]
    ConfigRead {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse config: {0}")]
    ConfigParse(#[from] toml::de::Error),

    #[error("target file error: {0}")]
    Target(String),

    #[error("failed to read target file {path}: {source}")]
    TargetRead {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("failed to parse target JSON: {0}")]
    TargetParse(#[from] serde_json::Error),

    #[error("risk check failed: {0}")]
    RiskFailed(String),

    #[error("stale quote detected for {symbol}: age {age_sec}s exceeds threshold {threshold_sec}s")]
    StaleQuote {
        symbol: String,
        age_sec: u64,
        threshold_sec: u64,
    },

    #[error("IBKR connection error: {0}")]
    Connection(String),

    #[error("IBKR order error: {0}")]
    Order(String),

    /// A sent order has no confirmed end. It may be live or filled, so the run
    /// stops and sends nothing more.
    #[error("order state unknown: {0}")]
    OrderUnconfirmed(String),

    #[error("execution aborted: {0}")]
    Aborted(String),

    #[error("reconciliation error: {0}")]
    Reconcile(String),

    #[error("audit log error: {0}")]
    Audit(#[from] std::io::Error),

    #[error("audit log validation error: {0}")]
    AuditValidation(String),

    /// The canonicalized audit path does not sit under the allowed
    /// working directory. Raised to stop a misconfigured or
    /// malicious `logging.dir` from redirecting audit data through
    /// symlinks to arbitrary filesystem locations.
    #[error(
        "audit path {path} resolves outside the working directory — \
         update `logging.dir` to a a directory under CWD"
    )]
    AuditPathOutsideWorkdir { path: PathBuf },

    /// The rebalance window was already completed in cron mode.
    #[error(
        "rebalance window {window_id} already completed with sequence number {sequence_number} — refusing to run"
    )]
    IdempotencyRejection {
        window_id: String,
        sequence_number: u64,
    },

    #[error("recovery error: {0}")]
    Recovery(String),
}

/// Return the process exit code for this error.
pub fn exit_code(error: &Error) -> i32 {
    match error {
        Error::RiskFailed(_) => 2,
        Error::Aborted(_) => 3,
        _ => 1,
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_maps_risk_failed_to_2() {
        assert_eq!(exit_code(&Error::RiskFailed("x".into())), 2);
    }

    #[test]
    fn exit_code_maps_config_to_1() {
        assert_eq!(exit_code(&Error::Config("x".into())), 1);
    }

    #[test]
    fn exit_code_maps_aborted_to_3() {
        assert_eq!(exit_code(&Error::Aborted("x".into())), 3);
    }
}
