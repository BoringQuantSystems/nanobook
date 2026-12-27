//! Target portfolio specification (target.json) loading and validation.

use std::path::Path;

use serde::Deserialize;
use time::OffsetDateTime;

use crate::error::{Error, Result};

/// A target portfolio specification from the optimizer/bot.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetSpec {
    #[serde(deserialize_with = "crate::timestamp::deserialize")]
    pub timestamp: OffsetDateTime,
    #[serde(default)]
    pub metadata: TargetMetadata,
    pub targets: Vec<TargetPosition>,
    #[serde(default)]
    pub constraints: Option<Constraints>,
}

/// User-supplied target-schedule metadata.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetMetadata {
    #[serde(default)]
    pub id: String,
}

/// A single target position: symbol + weight.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetPosition {
    pub symbol: String,
    pub weight: f64,
}

/// Optional per-run constraint overrides.
///
/// A value replaces the value of `config.toml` for this run, also when it is
/// less strict. Whoever writes the target file can therefore raise these limits.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Constraints {
    pub max_position_pct: Option<f64>,
    pub max_leverage: Option<f64>,
    pub min_trade_usd: Option<f64>,
}

impl Constraints {
    /// The same ranges as the `[risk]` section of `config.toml`.
    fn validate(&self) -> Result<()> {
        if self
            .max_position_pct
            .is_some_and(|value| !(value > 0.0 && value <= 1.0))
        {
            return Err(Error::Target(
                "constraints.max_position_pct must be in (0.0, 1.0]".into(),
            ));
        }
        if self
            .max_leverage
            .is_some_and(|value| !(value >= 1.0 && value.is_finite()))
        {
            return Err(Error::Target(
                "constraints.max_leverage must be >= 1.0".into(),
            ));
        }
        if self
            .min_trade_usd
            .is_some_and(|value| !(value >= 0.0 && value.is_finite()))
        {
            return Err(Error::Target(
                "constraints.min_trade_usd must be >= 0".into(),
            ));
        }
        Ok(())
    }
}

impl TargetSpec {
    /// Load and validate a target.json file.
    pub fn load(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path).map_err(|e| Error::TargetRead {
            path: path.to_path_buf(),
            source: e,
        })?;
        let spec: TargetSpec = serde_json::from_str(&contents)?;
        spec.validate()?;
        Ok(spec)
    }

    /// Parse from a JSON string (useful for testing).
    pub fn from_json(json: &str) -> Result<Self> {
        let spec: TargetSpec = serde_json::from_str(json)?;
        spec.validate()?;
        Ok(spec)
    }

    /// Validate the target specification.
    fn validate(&self) -> Result<()> {
        if self.targets.is_empty() {
            return Err(Error::Target("targets list is empty".into()));
        }

        // "aapl" and "AAPL" would be two targets, and the broker knows only one.
        // The run would sell the position in AAPL.
        for t in &self.targets {
            let is_clean = |c: char| !c.is_lowercase() && !c.is_control();
            if t.symbol.trim() != t.symbol || !t.symbol.chars().all(is_clean) {
                return Err(Error::Target(format!(
                    "symbol {:?} must be in capital letters, without spaces around it",
                    t.symbol
                )));
            }
        }

        // Check for duplicate symbols
        let mut seen = std::collections::HashSet::new();
        for t in &self.targets {
            if !seen.insert(&t.symbol) {
                return Err(Error::Target(format!("duplicate symbol: {}", t.symbol)));
            }
        }

        // Validate each symbol fits in nanobook's Symbol (max 8 bytes)
        for t in &self.targets {
            if t.symbol.is_empty() {
                return Err(Error::Target("empty symbol".into()));
            }
            if t.symbol.len() > 8 {
                return Err(Error::Target(format!(
                    "symbol '{}' exceeds 8 bytes",
                    t.symbol
                )));
            }
        }

        // Validate weight magnitudes
        for t in &self.targets {
            if t.weight.abs() > 1.0 {
                return Err(Error::Target(format!(
                    "weight for {} ({}) has magnitude > 1.0",
                    t.symbol, t.weight
                )));
            }
            if t.weight == 0.0 {
                return Err(Error::Target(format!(
                    "weight for {} is zero — omit instead",
                    t.symbol
                )));
            }
        }

        if let Some(constraints) = &self.constraints {
            constraints.validate()?;
        }

        // Sum of absolute weights should be reasonable (allow up to max_leverage)
        let long_sum: f64 = self
            .targets
            .iter()
            .filter(|t| t.weight > 0.0)
            .map(|t| t.weight)
            .sum();
        if long_sum > 1.0 {
            return Err(Error::Target(format!(
                "long weights sum to {long_sum:.4} (> 1.0)"
            )));
        }

        Ok(())
    }

    /// Get the list of symbols as nanobook `Symbol` values.
    pub fn symbols(&self) -> Vec<nanobook::Symbol> {
        self.targets
            .iter()
            .map(|t| nanobook::Symbol::new(&t.symbol))
            .collect()
    }

    /// Get (Symbol, weight) pairs for the diff engine.
    pub fn as_target_pairs(&self) -> Vec<(nanobook::Symbol, f64)> {
        self.targets
            .iter()
            .map(|t| (nanobook::Symbol::new(&t.symbol), t.weight))
            .collect()
    }

    /// Stable idempotency scope for broker-side client order ids.
    pub fn idempotency_scope(&self) -> String {
        if self.metadata.id.trim().is_empty() {
            crate::timestamp::to_rfc3339(self.timestamp)
        } else {
            self.metadata.id.clone()
        }
    }

    /// Derive window_id from target spec for cron mode idempotency.
    ///
    /// The window_id is a stable hash derived from the target specification,
    /// used to identify unique rebalance windows in the audit log. Two targets
    /// with the same idempotency scope and target positions will produce the
    /// same window_id, while different targets will produce different window_ids.
    ///
    /// # Format
    ///
    /// The window_id is the first 16 hexadecimal characters of a SHA-256 hash
    /// of the target specification. It is the same in every build: the audit
    /// log of an older build must still show which windows are done.
    ///
    /// # Derivation
    ///
    /// The hash includes:
    /// - The idempotency scope (metadata.id or timestamp)
    /// - All target symbols and their weights
    ///
    /// This ensures that changes to the target portfolio result in a new
    /// window_id, allowing independent execution of different rebalance windows.
    ///
    /// Versions before 0.11 used another hash. [`Self::legacy_window_id`] gives it.
    pub fn window_id(&self) -> String {
        use sha2::{Digest, Sha256};

        let mut hasher = Sha256::new();
        hasher.update(self.idempotency_scope());
        for target in &self.targets {
            hasher.update(b"\0");
            hasher.update(&target.symbol);
            hasher.update(b"\0");
            hasher.update(target.weight.to_bits().to_le_bytes());
        }
        hasher
            .finalize()
            .iter()
            .take(8)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// The window id that versions before 0.11 wrote to the audit log.
    ///
    /// A window that such a version completed must not run a second time after an
    /// upgrade, nor the other way round after a return to such a version. So a
    /// completed window goes to the log under both ids.
    pub fn legacy_window_id(&self) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};

        let mut hasher = DefaultHasher::new();
        self.idempotency_scope().hash(&mut hasher);
        for target in &self.targets {
            target.symbol.hash(&mut hasher);
            target.weight.to_bits().hash(&mut hasher);
        }
        format!("{:x}", hasher.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_json() -> &'static str {
        r#"{
            "timestamp": "2026-02-08T15:30:00Z",
            "metadata": { "id": "sched-2026-02-08" },
            "targets": [
                { "symbol": "AAPL", "weight": 0.40 },
                { "symbol": "MSFT", "weight": 0.30 },
                { "symbol": "SPY",  "weight": -0.10 },
                { "symbol": "QQQ",  "weight": 0.20 }
            ]
        }"#
    }

    /// The logs of earlier versions hold ids like this one. If a new Rust
    /// version changes the hash, a completed window would run a second time.
    #[test]
    fn the_window_id_of_older_versions_stays_the_same() {
        let spec = TargetSpec::from_json(valid_json()).unwrap();
        assert_eq!(spec.legacy_window_id(), "cdf9202bde9dfca7");
    }

    #[test]
    fn parse_valid_target() {
        let spec = TargetSpec::from_json(valid_json()).unwrap();
        assert_eq!(spec.targets.len(), 4);
        assert_eq!(spec.targets[0].symbol, "AAPL");
        assert_eq!(spec.targets[0].weight, 0.40);
        assert_eq!(spec.targets[2].weight, -0.10); // short
        assert_eq!(spec.metadata.id, "sched-2026-02-08");
    }

    #[test]
    fn symbols_conversion() {
        let spec = TargetSpec::from_json(valid_json()).unwrap();
        let syms = spec.symbols();
        assert_eq!(syms.len(), 4);
        assert_eq!(syms[0].as_str(), "AAPL");
    }

    #[test]
    fn as_target_pairs() {
        let spec = TargetSpec::from_json(valid_json()).unwrap();
        let pairs = spec.as_target_pairs();
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[0].1, 0.40);
    }

    #[test]
    fn reject_empty_targets() {
        let json = r#"{"timestamp":"2026-01-01T00:00:00Z","targets":[]}"#;
        assert!(TargetSpec::from_json(json).is_err());
    }

    #[test]
    fn reject_duplicate_symbols() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.5 },
                { "symbol": "AAPL", "weight": 0.3 }
            ]
        }"#;
        assert!(TargetSpec::from_json(json).is_err());
    }

    #[test]
    fn reject_a_symbol_that_the_broker_spells_differently() {
        for symbols in [["AAPL", "aapl"], ["AAPL ", "MSFT"], ["Aapl", "MSFT"]] {
            let targets = symbols.map(|s| serde_json::json!({"symbol": s, "weight": 0.1}));
            let json = serde_json::json!({"timestamp": "2026-02-08T15:30:00Z", "targets": targets});
            let error = TargetSpec::from_json(&json.to_string()).unwrap_err();
            assert!(error.to_string().contains("capital letters"), "{error}");
        }
        let json =
            r#"{"timestamp":"2026-02-08T15:30:00Z","targets":[{"symbol":"BRK B","weight":0.1}]}"#;
        assert!(TargetSpec::from_json(json).is_ok());
    }

    #[test]
    fn reject_long_symbol() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "TOOLONGNAME", "weight": 0.5 }
            ]
        }"#;
        assert!(TargetSpec::from_json(json).is_err());
    }

    #[test]
    fn reject_weight_over_one() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 1.5 }
            ]
        }"#;
        assert!(TargetSpec::from_json(json).is_err());
    }

    #[test]
    fn reject_zero_weight() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.0 }
            ]
        }"#;
        assert!(TargetSpec::from_json(json).is_err());
    }

    #[test]
    fn reject_long_sum_over_one() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.6 },
                { "symbol": "MSFT", "weight": 0.5 }
            ]
        }"#;
        assert!(TargetSpec::from_json(json).is_err());
    }

    #[test]
    fn accept_with_constraints() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.5 }
            ],
            "constraints": {
                "max_position_pct": 0.5,
                "max_leverage": 2.0,
                "min_trade_usd": 50.0
            }
        }"#;
        let spec = TargetSpec::from_json(json).unwrap();
        let c = spec.constraints.unwrap();
        assert_eq!(c.max_position_pct, Some(0.5));
        assert_eq!(c.max_leverage, Some(2.0));
    }

    #[test]
    fn constraints_have_the_ranges_of_the_config() {
        let parse = |field: &str, value: &str| {
            TargetSpec::from_json(&format!(
                r#"{{"timestamp": "2026-02-08T15:30:00Z",
                     "targets": [{{"symbol": "AAPL", "weight": 0.5}}],
                     "constraints": {{"{field}": {value}}}}}"#
            ))
        };
        for (field, value) in [
            ("max_position_pct", "0"),
            ("max_position_pct", "1.01"),
            ("max_leverage", "0.99"),
            ("max_leverage", "-2"),
            ("min_trade_usd", "-1"),
        ] {
            let error = parse(field, value).unwrap_err().to_string();
            assert!(error.contains(field), "{field} = {value}: {error}");
        }
        for (field, value) in [
            ("max_position_pct", "1.0"),
            ("max_leverage", "1.0"),
            ("min_trade_usd", "0"),
        ] {
            parse(field, value).unwrap();
        }
    }

    #[test]
    fn accept_short_positions() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.60 },
                { "symbol": "SPY",  "weight": -0.20 }
            ]
        }"#;
        let spec = TargetSpec::from_json(json).unwrap();
        assert_eq!(spec.targets[1].weight, -0.20);
    }

    #[test]
    fn missing_metadata_uses_timestamp_as_idempotency_scope() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.50 }
            ]
        }"#;
        let spec = TargetSpec::from_json(json).unwrap();
        assert_eq!(spec.idempotency_scope(), "2026-01-01T00:00:00+00:00");
    }

    #[test]
    fn window_id_is_stable_for_same_target() {
        let json = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "metadata": { "id": "test-123" },
            "targets": [
                { "symbol": "AAPL", "weight": 0.50 },
                { "symbol": "MSFT", "weight": 0.50 }
            ]
        }"#;
        let spec = TargetSpec::from_json(json).unwrap();
        let window_id1 = spec.window_id();
        let window_id2 = spec.window_id();
        assert_eq!(window_id1, window_id2);
        assert_eq!(window_id1.len(), 16); // hex hash
    }

    /// A new value here lets every cron window of an existing log run again.
    #[test]
    fn window_id_does_not_change_between_builds() {
        let spec = TargetSpec::from_json(valid_json()).unwrap();
        assert_eq!(spec.window_id(), "7a65fd7faa673cad");
    }

    #[test]
    fn window_id_differs_for_different_targets() {
        let json1 = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "metadata": { "id": "test-123" },
            "targets": [
                { "symbol": "AAPL", "weight": 0.50 }
            ]
        }"#;
        let json2 = r#"{
            "timestamp": "2026-01-01T00:00:00Z",
            "metadata": { "id": "test-456" },
            "targets": [
                { "symbol": "AAPL", "weight": 0.50 }
            ]
        }"#;
        let spec1 = TargetSpec::from_json(json1).unwrap();
        let spec2 = TargetSpec::from_json(json2).unwrap();
        assert_ne!(spec1.window_id(), spec2.window_id());
    }

    #[test]
    fn eight_byte_symbol_is_valid() {
        let json = r#"{
            "timestamp": "2026-02-08T15:30:00Z",
            "targets": [
                { "symbol": "ABCDEFGH", "weight": 0.5 }
            ]
        }"#;
        assert!(TargetSpec::from_json(json).is_ok());
    }

    #[test]
    fn weight_magnitude_boundaries() {
        let too_short = r#"{
            "timestamp": "2026-02-08T15:30:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": -1.5 }
            ]
        }"#;
        assert!(TargetSpec::from_json(too_short).is_err());
        let long_one = r#"{
            "timestamp": "2026-02-08T15:30:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 1.0 }
            ]
        }"#;
        assert!(TargetSpec::from_json(long_one).is_ok());
        let short_one = r#"{
            "timestamp": "2026-02-08T15:30:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": -1.0 }
            ]
        }"#;
        assert!(TargetSpec::from_json(short_one).is_ok());
    }

    #[test]
    fn long_weights_sum_to_one() {
        let json = r#"{
            "timestamp": "2026-02-08T15:30:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.5 },
                { "symbol": "MSFT", "weight": 0.5 }
            ]
        }"#;
        assert!(TargetSpec::from_json(json).is_ok());
        let over = r#"{
            "timestamp": "2026-02-08T15:30:00Z",
            "targets": [
                { "symbol": "AAPL", "weight": 0.6 },
                { "symbol": "MSFT", "weight": 0.5 }
            ]
        }"#;
        assert!(TargetSpec::from_json(over).is_err());
    }
}
