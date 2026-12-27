//! Binance REST API client.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::debug;
use reqwest::Method;
use reqwest::blocking::Client;

use super::auth;
use super::types::{AccountInfo, BookTicker, OrderInfo, OrderResponse};
use crate::error::BrokerError;

/// True for a status that Binance never changes again.
pub(super) fn is_final(status: &str) -> bool {
    matches!(
        status,
        "FILLED" | "CANCELED" | "REJECTED" | "EXPIRED" | "EXPIRED_IN_MATCH"
    )
}

/// Validate that a parameter value is safe for URL query strings.
///
/// Rejects any value containing characters that could inject additional
/// query parameters (e.g., `&`, `=`, `?`, `#`, space).
fn validate_query_param(value: &str, name: &str) -> Result<(), BrokerError> {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-')
    {
        Ok(())
    } else {
        Err(BrokerError::Order(format!(
            "invalid characters in {name}: {value:?}"
        )))
    }
}

/// Validate multiple query parameters at once.
fn validate_query_params(params: &[(&str, &str)]) -> Result<(), BrokerError> {
    for &(value, name) in params {
        validate_query_param(value, name)?;
    }
    Ok(())
}

/// Check an HTTP response status and return a formatted error on failure.
fn check_response(
    resp: reqwest::blocking::Response,
    context: &str,
    error_kind: fn(String) -> BrokerError,
) -> Result<reqwest::blocking::Response, BrokerError> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    Err(error_kind(format!("{context} returned {status}: {body}")))
}

/// Longest wait for an answer. A signed request expires at Binance after 5 s
/// (the default `recvWindow`).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// "Order does not exist."
const NO_SUCH_ORDER: i64 = -2013;
/// "Unknown order sent.": the order to cancel is not open.
const CANCEL_REJECTED: i64 = -2011;

/// Error body of the Binance API.
#[derive(serde::Deserialize)]
struct ApiError {
    code: i64,
    #[serde(default)]
    msg: String,
}

/// True for the codes that say "the request may have been executed": -1000
/// unknown, -1001 internal disconnect, -1006 unexpected response, -1007 timeout.
fn outcome_is_unknown(code: i64) -> bool {
    matches!(code, -1000 | -1001 | -1006 | -1007)
}

/// The answer of the order endpoints.
enum Answer {
    Ok(String),
    /// Refused with an error code. Nothing was executed.
    Refused(ApiError),
    /// Nothing is known: the request may have been executed.
    Unknown(String),
}

/// Blocking Binance REST client.
///
/// `api_key` and `secret_key` are scrubbed in memory when this
/// struct drops via the [`ZeroizeOnDrop`](zeroize::ZeroizeOnDrop)
/// derive. `client` (reqwest handle) and `base_url` are marked
/// `#[zeroize(skip)]` — the reqwest handle has no `Zeroize` impl
/// and holds no secrets; the URL is public.
#[derive(zeroize::ZeroizeOnDrop)]
pub struct BinanceClient {
    #[zeroize(skip)]
    client: Client,
    api_key: String,
    secret_key: String,
    #[zeroize(skip)]
    base_url: String,
}

impl BinanceClient {
    /// Create a new Binance client.
    ///
    /// # Errors
    ///
    /// [`BrokerError::Connection`] when encryption cannot be set up.
    pub fn new(api_key: &str, secret_key: &str, testnet: bool) -> Result<Self, BrokerError> {
        let base_url = if testnet {
            "https://testnet.binance.vision"
        } else {
            "https://api.binance.com"
        };

        Ok(Self {
            // The key and the signature never leave without encryption.
            client: http_client(Client::builder().https_only(true))?,
            api_key: api_key.to_string(),
            secret_key: secret_key.to_string(),
            base_url: base_url.to_string(),
        })
    }

    /// Test-only constructor: points the client at `base_url` (a loopback
    /// test server) and bypasses any proxy set in the environment. The secret
    /// key is a throwaway value.
    #[cfg(test)]
    pub(super) fn with_base_url(base_url: &str) -> Self {
        // Reading the root certificates takes far longer than a request here.
        static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
        Self {
            client: CLIENT
                .get_or_init(|| http_client(Client::builder().no_proxy()).unwrap())
                .clone(),
            api_key: "key".to_string(),
            secret_key: throwaway_key(),
            base_url: base_url.to_string(),
        }
    }

    /// Test connectivity (GET /api/v3/ping).
    pub fn ping(&self) -> Result<(), BrokerError> {
        let url = format!("{}/api/v3/ping", self.base_url);
        let resp =
            self.client.get(&url).send().map_err(|e| {
                BrokerError::Connection(format!("ping failed: {}", e.without_url()))
            })?;

        check_response(resp, "ping", BrokerError::Connection)?;
        Ok(())
    }

    /// Time of the exchange in milliseconds (GET /api/v3/time).
    ///
    /// Orders carry times of this clock. The clock of this computer can differ,
    /// so only this one tells if an order is older than a moment.
    pub(super) fn server_time_ms(&self) -> Result<u64, BrokerError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ServerTime {
            server_time: u64,
        }

        let url = format!("{}/api/v3/time", self.base_url);
        let resp =
            self.client.get(&url).send().map_err(|e| {
                BrokerError::Connection(format!("time failed: {}", e.without_url()))
            })?;
        // 418: banned for the request rate.
        if matches!(resp.status().as_u16(), 418 | 429) {
            return Err(BrokerError::RateLimit);
        }
        check_response(resp, "time", BrokerError::Connection)?
            .json::<ServerTime>()
            .map(|time| time.server_time)
            .map_err(|e| BrokerError::Connection(format!("failed to parse time: {e}")))
    }

    /// Get account information (GET /api/v3/account).
    pub fn account_info(&self) -> Result<AccountInfo, BrokerError> {
        let timestamp = current_timestamp_ms()?;
        let query = format!("timestamp={timestamp}");
        let signature = auth::sign(&query, &self.secret_key)?;
        let url = format!(
            "{}/api/v3/account?{query}&signature={signature}",
            self.base_url
        );

        let resp = self
            .client
            .get(&url)
            .header("X-MBX-APIKEY", &self.api_key)
            .send()
            .map_err(|e| {
                BrokerError::Connection(format!("account request failed: {}", e.without_url()))
            })?;

        let resp = check_response(resp, "account", BrokerError::Connection)?;
        resp.json::<AccountInfo>()
            .map_err(|e| BrokerError::Connection(format!("failed to parse account: {e}")))
    }

    /// Get every open order of the account (GET /api/v3/openOrders).
    ///
    /// `GET /api/v3/account` does not list open orders; this endpoint does.
    pub fn open_orders(&self) -> Result<Vec<OrderInfo>, BrokerError> {
        let timestamp = current_timestamp_ms()?;
        let query = format!("timestamp={timestamp}");
        let signature = auth::sign(&query, &self.secret_key)?;
        let url = format!(
            "{}/api/v3/openOrders?{query}&signature={signature}",
            self.base_url
        );

        let resp = self
            .client
            .get(&url)
            .header("X-MBX-APIKEY", &self.api_key)
            .send()
            .map_err(|e| {
                BrokerError::Connection(format!("open orders request failed: {}", e.without_url()))
            })?;

        let resp = check_response(resp, "open orders", BrokerError::Connection)?;
        resp.json::<Vec<OrderInfo>>()
            .map_err(|e| BrokerError::Connection(format!("failed to parse open orders: {e}")))
    }

    /// Submit a new order (POST /api/v3/order).
    ///
    /// # Errors
    ///
    /// - [`BrokerError::OrderUnconfirmed`]: no clear answer. **The order may be
    ///   live.** Look it up with
    ///   [`order_by_client_id`](Self::order_by_client_id); do not send it again.
    /// - [`BrokerError::DuplicateOrder`]: an open order has the same client id.
    /// - [`BrokerError::OrderRejected`]: refused, not live.
    /// - Any other error: the order was not sent.
    #[allow(clippy::too_many_arguments)]
    pub fn submit_order(
        &self,
        symbol: &str,
        side: &str,
        order_type: &str,
        quantity: &str,
        price: Option<&str>,
        time_in_force: Option<&str>,
        client_order_id: Option<&str>,
    ) -> Result<OrderResponse, BrokerError> {
        validate_query_params(&[
            (symbol, "symbol"),
            (side, "side"),
            (order_type, "order_type"),
            (quantity, "quantity"),
        ])?;
        let mut query =
            format!("symbol={symbol}&side={side}&type={order_type}&quantity={quantity}");
        if let Some(p) = price {
            validate_query_param(p, "price")?;
            query.push_str(&format!("&price={p}"));
        }
        if let Some(tif) = time_in_force {
            validate_query_param(tif, "timeInForce")?;
            query.push_str(&format!("&timeInForce={tif}"));
        }
        if let Some(cid) = client_order_id {
            validate_query_param(cid, "newClientOrderId")?;
            query.push_str(&format!("&newClientOrderId={cid}"));
        }

        debug!("Submitting Binance order: {symbol} {side} qty={quantity}");

        let unconfirmed = |reason: String| BrokerError::OrderUnconfirmed {
            order_id: None,
            filled_quantity: 0,
            reason,
        };
        match self.order_request(Method::POST, &query)? {
            Answer::Ok(body) => serde_json::from_str(&body)
                .map_err(|e| unconfirmed(format!("the order response cannot be read: {e}"))),
            Answer::Refused(e) if e.msg.contains("Duplicate order") => {
                Err(BrokerError::DuplicateOrder {
                    client_order_id: client_order_id.unwrap_or_default().to_string(),
                })
            }
            Answer::Refused(e) => Err(BrokerError::OrderRejected {
                order_id: None,
                reason: format!("[{}] {}", e.code, e.msg),
            }),
            Answer::Unknown(reason) => Err(unconfirmed(reason)),
        }
    }

    /// Get order status (GET /api/v3/order).
    pub fn order_status(&self, symbol: &str, order_id: u64) -> Result<OrderResponse, BrokerError> {
        self.find(symbol, &format!("orderId={order_id}"))?
            .ok_or_else(|| BrokerError::Order(format!("order {order_id} does not exist")))
    }

    /// Look up an order by the client order id that was sent with it
    /// (GET /api/v3/order). `Ok(None)`: Binance has no such order.
    pub fn order_by_client_id(
        &self,
        symbol: &str,
        client_order_id: &str,
    ) -> Result<Option<OrderResponse>, BrokerError> {
        validate_query_param(client_order_id, "origClientOrderId")?;
        self.find(symbol, &format!("origClientOrderId={client_order_id}"))
    }

    fn find(&self, symbol: &str, key: &str) -> Result<Option<OrderResponse>, BrokerError> {
        validate_query_param(symbol, "symbol")?;
        match self.order_request(Method::GET, &format!("symbol={symbol}&{key}"))? {
            Answer::Ok(body) => serde_json::from_str(&body)
                .map(Some)
                .map_err(|e| BrokerError::Order(format!("failed to parse order status: {e}"))),
            Answer::Refused(e) if e.code == NO_SUCH_ORDER => Ok(None),
            Answer::Refused(e) => Err(BrokerError::Order(format!(
                "order status refused: [{}] {}",
                e.code, e.msg
            ))),
            Answer::Unknown(reason) => Err(BrokerError::Connection(reason)),
        }
    }

    /// Cancel an order (DELETE /api/v3/order).
    ///
    /// `Ok` means that the order is no longer live: it was cancelled, or Binance
    /// reports a final state for it.
    ///
    /// # Errors
    ///
    /// [`BrokerError::OrderUnconfirmed`] when the order is or may still be live.
    pub fn cancel_order(&self, symbol: &str, order_id: u64) -> Result<(), BrokerError> {
        validate_query_param(symbol, "symbol")?;
        let query = format!("symbol={symbol}&orderId={order_id}");
        let reason = match self.order_request(Method::DELETE, &query)? {
            Answer::Ok(_) => return Ok(()),
            // Often the order filled before the cancel request came.
            Answer::Refused(e) if e.code == CANCEL_REJECTED => e.msg,
            Answer::Refused(e) => format!("cancel refused: [{}] {}", e.code, e.msg),
            Answer::Unknown(reason) => reason,
        };
        match self.order_status(symbol, order_id) {
            Ok(order) if is_final(&order.status) => Ok(()),
            Ok(order) => {
                let filled = super::whole_quantities("0", &order.executed_qty);
                let unread = filled.as_ref().err().map(|e| format!("; its fills: {e}"));
                Err(BrokerError::OrderUnconfirmed {
                    order_id: Some(order_id),
                    // Whole units, rounded down.
                    filled_quantity: filled.map_or(0, |(executed, _)| executed),
                    reason: format!(
                        "{reason}; the order is still {}{}",
                        order.status,
                        unread.unwrap_or_default()
                    ),
                })
            }
            Err(e) => Err(BrokerError::OrderUnconfirmed {
                order_id: Some(order_id),
                filled_quantity: 0,
                reason: format!("{reason}; its state is unknown: {e}"),
            }),
        }
    }

    /// Send a signed request to `/api/v3/order`.
    ///
    /// # Errors
    ///
    /// Only for a request that did not reach Binance or that was turned away for
    /// its rate.
    fn order_request(&self, method: Method, query: &str) -> Result<Answer, BrokerError> {
        let query = format!("{query}&timestamp={}", current_timestamp_ms()?);
        let signature = auth::sign(&query, &self.secret_key)?;
        let signed = format!("{query}&signature={signature}");
        let url = format!("{}/api/v3/order", self.base_url);
        let request = if method == Method::POST {
            self.client
                .post(url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(signed)
        } else {
            self.client.request(method, format!("{url}?{signed}"))
        };

        let response = match request.header("X-MBX-APIKEY", &self.api_key).send() {
            Ok(response) => response,
            // No connection was made, so nothing was sent.
            Err(e) if e.is_connect() || e.is_builder() => {
                return Err(BrokerError::Connection(format!(
                    "order request failed: {}",
                    e.without_url()
                )));
            }
            // The URL holds the signature: keep it out of logs.
            Err(e) => {
                return Ok(Answer::Unknown(format!(
                    "no answer to the order request: {}",
                    e.without_url()
                )));
            }
        };
        let status = response.status();
        let body = match response.text() {
            Ok(body) => body,
            Err(e) => {
                return Ok(Answer::Unknown(format!(
                    "the answer broke off ({status}): {}",
                    e.without_url()
                )));
            }
        };
        if status.is_success() {
            return Ok(Answer::Ok(body));
        }
        // 418: banned for the request rate.
        if matches!(status.as_u16(), 418 | 429) {
            return Err(BrokerError::RateLimit);
        }
        // Binance: "HTTP 5XX: the execution status is unknown".
        match serde_json::from_str::<ApiError>(&body) {
            Ok(e) if status.is_client_error() && !outcome_is_unknown(e.code) => {
                Ok(Answer::Refused(e))
            }
            _ => Ok(Answer::Unknown(format!(
                "the order request returned {status}: {body}"
            ))),
        }
    }

    /// Get book ticker (best bid/ask) for a symbol (GET /api/v3/ticker/bookTicker).
    pub fn book_ticker(&self, symbol: &str) -> Result<BookTicker, BrokerError> {
        validate_query_param(symbol, "symbol")?;
        let url = format!("{}/api/v3/ticker/bookTicker?symbol={symbol}", self.base_url);

        let resp = self.client.get(&url).send().map_err(|e| {
            BrokerError::Connection(format!("ticker request failed: {}", e.without_url()))
        })?;

        let resp = check_response(resp, "ticker", BrokerError::Connection)?;
        resp.json::<BookTicker>()
            .map_err(|e| BrokerError::Connection(format!("failed to parse ticker: {e}")))
    }
}

/// Redirects are off: a signed order must go to the configured host only.
fn http_client(builder: reqwest::blocking::ClientBuilder) -> Result<Client, BrokerError> {
    builder
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| BrokerError::Connection(format!("cannot set up the HTTP client: {e}")))
}

/// Current timestamp in milliseconds.
///
/// Returns an error if the system clock is unavailable or has gone backwards.
/// For a trading system, clock failures should be surfaced rather than silently
/// using epoch zero, as timestamps are critical for request authentication
/// and order sequencing.
pub(super) fn current_timestamp_ms() -> Result<u64, BrokerError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(|e| BrokerError::Connection(format!("system clock error: {e}")))
}

/// A secret key for tests that is different each time.
#[cfg(test)]
fn throwaway_key() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_port::RefusedPort;

    fn invalid_chars_error(result: Result<(), BrokerError>, name: &str) {
        match result {
            Err(BrokerError::Order(message)) => {
                assert!(
                    message.contains(&format!("invalid characters in {name}")),
                    "got {message}"
                );
            }
            other => panic!("expected Order error, got {other:?}"),
        }
    }

    #[test]
    fn validate_query_param_accepts_safe_values() {
        for value in ["BTCUSDT", "cid-1_a.b", "a_b", "a.b", "a-b", "0.001", ""] {
            assert!(
                validate_query_param(value, "symbol").is_ok(),
                "{value:?} must be accepted"
            );
        }
    }

    #[test]
    fn validate_query_param_rejects_injection_characters() {
        for value in ["BTC&side=SELL", "a b", "a=b", "a?b", "a#b", "a/b", "a%b"] {
            invalid_chars_error(validate_query_param(value, "symbol"), "symbol");
        }
    }

    #[test]
    fn validate_query_params_names_the_failing_parameter() {
        assert!(validate_query_params(&[("ok", "a"), ("fine-1", "b")]).is_ok());

        invalid_chars_error(validate_query_params(&[("ok", "a"), ("bad&", "b")]), "b");
    }

    #[test]
    fn current_timestamp_is_the_wall_clock_in_milliseconds() {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let stamp = current_timestamp_ms().unwrap();

        assert!(
            stamp.abs_diff(now_ms) < 5_000,
            "stamp {stamp} vs clock {now_ms}"
        );
    }

    #[test]
    fn an_address_without_encryption_gets_no_request() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        server.set_nonblocking(true).unwrap();
        let mut client = BinanceClient::new("key", &throwaway_key(), true).unwrap();
        client.base_url = format!("http://{}", server.local_addr().unwrap());

        assert!(matches!(
            client.account_info(),
            Err(BrokerError::Connection(_))
        ));
        assert!(matches!(
            client.order_request(Method::POST, "symbol=BTCUSDT"),
            Err(BrokerError::Connection(_))
        ));
        assert_eq!(
            server.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn cancel_order_validates_the_symbol_before_any_request() {
        // The server is never reached: validation fails first.
        let port = RefusedPort::new();
        let client = BinanceClient::with_base_url(&format!("http://{}", port.addr()));

        invalid_chars_error(client.cancel_order("A&B", 1), "symbol");
    }

    #[test]
    fn ping_reports_a_connection_error_when_the_server_is_unreachable() {
        let port = RefusedPort::new();
        let client = BinanceClient::with_base_url(&format!("http://{}", port.addr()));

        assert!(matches!(client.ping(), Err(BrokerError::Connection(_))));
    }
}
