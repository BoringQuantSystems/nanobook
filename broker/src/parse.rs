//! Shared parse helper for broker REST responses.
//!
//! Broker APIs send numbers as decimal strings ("185.50", "0.00012345"). A
//! value that cannot be read is an error: a silent zero would look like an
//! empty balance, a finished order or a free asset.
//!
//! The chain is:
//!
//! 1. `parse_f64(raw, field)` rejects text that is not a number.
//! 2. `f64_cents_checked(value, field)` rejects NaN, infinities and overflow.

use crate::error::BrokerError;

/// Parse `raw` as `f64`. `field` names the value in the error text.
pub(crate) fn parse_f64(raw: &str, field: &'static str) -> Result<f64, BrokerError> {
    raw.parse()
        .map_err(|_| BrokerError::Other(format!("{field} is not a number: {raw:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(raw: &str) -> f64 {
        parse_f64(raw, "test").unwrap()
    }

    #[test]
    fn parses_valid_decimal() {
        assert_eq!(value("185.50"), 185.50);
    }

    #[test]
    fn parses_zero() {
        assert_eq!(value("0"), 0.0);
        assert_eq!(value("0.0"), 0.0);
    }

    #[test]
    fn parses_negative() {
        assert_eq!(value("-42.99"), -42.99);
    }

    #[test]
    fn unparseable_is_an_error_that_names_the_field() {
        for raw in ["not-a-number", "", "   "] {
            let error = parse_f64(raw, "binance balance.free").unwrap_err();
            assert!(error.to_string().contains("binance balance.free"));
        }
    }

    #[test]
    fn handles_scientific_notation() {
        assert_eq!(value("1e3"), 1000.0);
        assert_eq!(value("1.5e-2"), 0.015);
    }

    /// Valid `f64::INFINITY` strings parse successfully; downstream
    /// `f64_cents_checked` is the layer that rejects them.
    #[test]
    fn parses_infinity_strings() {
        assert!(value("inf").is_infinite());
        assert!(value("-inf").is_infinite());
    }
}
