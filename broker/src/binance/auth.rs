//! HMAC-SHA256 signature generation for Binance API requests.

// `new_from_slice` lives on `KeyInit` as of hmac 0.13 (the digest 0.11
// generation); it used to be reachable through `Mac` alone.
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

use crate::error::BrokerError;

type HmacSha256 = Hmac<Sha256>;

/// Sign a query string with HMAC-SHA256.
///
/// Returns the hex-encoded signature to append as `&signature=<sig>`.
///
/// # Errors
///
/// Returns `BrokerError::Auth` if the secret key length is invalid for HMAC-SHA256.
/// In practice, HMAC-SHA256 accepts any key length, so this error is unlikely
/// but kept for robustness against future crate changes.
pub fn sign(query_string: &str, secret_key: &str) -> Result<String, BrokerError> {
    let mut mac = HmacSha256::new_from_slice(secret_key.as_bytes())
        .map_err(|e| BrokerError::Auth(format!("invalid HMAC key: {e}")))?;
    mac.update(query_string.as_bytes());
    let result = mac.finalize();
    Ok(hex::encode(result.into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_signature() {
        // The public example of the Binance API documentation: query, key and
        // signature, one per line.
        let example = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/data/binance_docs_example.txt"
        ))
        .unwrap();
        let [query, key, signature] = example.lines().collect::<Vec<_>>()[..] else {
            panic!("the example has three lines");
        };
        assert_eq!(sign(query, key).unwrap(), signature);
    }
}
