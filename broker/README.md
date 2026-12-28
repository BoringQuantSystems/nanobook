# nanobook-broker

Broker-abstraction layer for nanobook, with IBKR (Interactive Brokers
TWS API) and Binance (spot REST) adapters behind feature flags.

## Features

| Feature | Gated adapter / behaviour |
|---------|---------------------------|
| `ibkr` | IBKR via ibapi's blocking client |
| `binance` | Binance spot REST via reqwest::blocking |
| `rustls` (default) | rustls TLS backend for the Binance HTTP client |
| `native-tls` | Opt-in system-OpenSSL TLS backend |
| `strict-market-reject` | Reject all market orders (IBKR only) |

## Order handling

A call that **sends** an order ends in one of three ways:

- `Ok`: the broker confirmed the state that you get.
- An error for which `BrokerError::order_may_be_live()` is false: the broker refused
  the order, or it was not sent.
- `OrderUnconfirmed` or `ConnectionLost`: the order **may be live or filled**. Do not
  send it again. Look it up with `find_order` and its client order id first.

This is about sending only. A failed `cancel_order` or `order_status` says nothing about
the order that exists already: it can still be live, whatever `order_may_be_live()` says.

`IbkrClient::execute_limit_order` waits until an order is over. After the timeout it
cancels the rest and waits for the confirmation of that cancel. Fills count from the
execution reports, each one once.

Limits of the adapters:

- IBKR: US stocks in US dollars, whole shares. `open_orders` shows the orders of your
  own client id; `IbkrClient::all_open_orders` shows those of the whole account.
  `positions` leaves out options, other currencies and symbols of more than 8
  bytes; `IbkrClient::all_positions` names them. A fraction of a share is cut off,
  with a warning in the log.
- The price of an IBKR quote without a live bid or ask is that of the last trade, and
  its `timestamp` is the time of that trade. Check `Quote::is_stale` before you use it.
  `mid_price` and `prices` also use the last trade when there is neither a bid nor an
  ask, and return no time. Do not use them for an order.
- Binance: spot market and limit orders. An order quantity is a whole number of coins,
  while a position is in units of 0.00000001 coin. Prices have two decimals. Equity
  counts the quote asset only, not the coins that you hold. No stop orders. When
  you hold an asset with a name of more than 8 bytes, `positions` is an error.
- Binance: `submit_order_with_sequence` refuses a used sequence number only with an audit
  log. A number whose order has no known end stays taken, also when the order was perhaps
  never sent: look the order up first. Version 0.10.1 and older ignore such orders in the
  log, so settle all of them with Binance before you go back to an older version.
  Programs that share one audit log must have it on a local disk: a network disk can mix
  up the order of the lines. It must also keep a new log after a power cut, and nothing can
  check that. When the disk refuses to store the name of a new log, this call sends no
  order; on Windows not even that is checked. `submit_order`, and a call without a sequence
  number, do not use the log.
- The Binance websocket client is a small building block, not a complete order feed:
  it reads one message for each call and does not log in to the account.

## What is not fully tested

**This version was never run against a real broker account, live or paper. Every
test uses a simulated broker.** Do not use it for live orders before you have tested it
yourself with a paper account.

- The IBKR adapter is tested against a simulated gateway: a local program that speaks
  the message format of the gateway. The adapter was not run against TWS or IB Gateway.
- The Binance adapter is tested against simulated answers built from the public
  documentation of the exchange. It was not run against Binance, and not against its
  test network.
- Not covered at all: real network failures, the daily restart of the gateway, limits
  on market data, the prices during a trading halt, order types that a venue refuses, and the behaviour of
  one account that several programs use at the same time.

Tests with random events cover the order messages of IBKR, the lookup of an order, and
limit orders of Binance to buy. They do not cover:

- Binance: sells, market orders, balances, quotes and the websocket. The websocket has fixed
  tests only, in `src/binance/websocket.rs` and `tests/binance_websocket.rs`;
- IBKR: connecting and reconnecting, account values, positions and quotes. Reconnecting has
  two fixed tests in `tests/ibkr_gateway.rs`: one that works and one that fails. The tests in
  `tests/ibkr_reconnect.rs` and `tests/ibkr_f6_reconnect_drill.rs` do not reconnect the
  adapter: they check its states and errors, and a stand-in for the gateway;
- the Python bindings.

## Credential handling

`BinanceBroker` and its internal `BinanceClient` hold API keys and
secrets as `String` fields. Both derive
[`zeroize::ZeroizeOnDrop`](https://docs.rs/zeroize/latest/zeroize/trait.ZeroizeOnDrop.html),
which writes zeros over the heap allocations backing those strings
before the allocator reclaims them. This closes the
allocator-reuse / core-dump window for post-drop credential
inspection.

### What zeroization does NOT protect against

1. **Runtime memory reads.** An attacker with read access to the
   live process can snoop the key while it is in use (during
   request signing, inside reqwest's internal buffers, etc.).
   Zeroization only applies when the owning struct drops.
2. **Copies made elsewhere.** HMAC signing (`auth::sign`) reads
   `secret_key` and produces a signature — intermediate buffers
   inside the crypto library are out of scope for broker-side
   zeroization.
3. **PyO3 `&str` originals.** When a Python caller does
   `BinanceBroker("key", "secret")`, those strings live in a
   `PyString` owned by the Python interpreter. PyO3 hands Rust a
   `&str` that borrows from `PyString` storage. The Rust side
   zeroizes *its copy* on drop; the original `PyString` bytes
   remain in Python's heap until the interpreter reclaims them,
   which (for interned or short-lived strings) can be arbitrarily
   far in the future.

### Recommendation: pass credentials via environment variables

Read credentials directly from the process environment on the Rust
side, not through a Python-string argument:

```rust
use std::env;

let api_key = env::var("BINANCE_API_KEY").expect("BINANCE_API_KEY");
let secret_key = env::var("BINANCE_SECRET_KEY").expect("BINANCE_SECRET_KEY");
let broker = BinanceBroker::new(&api_key, &secret_key, false);
// `api_key` and `secret_key` get zeroized when they drop at end of scope.
```

Or, from Python, expose a factory that reads `os.environ` and
forwards nothing sensitive through the binding's argument list —
the raw bytes then never transit a `PyString`.

## IBKR authentication (no credentials in memory)

`IbkrClient` does not hold any credentials: TWS authentication
happens at the socket layer via `(host, port, client_id)`. There is
nothing the broker layer can scrub, so no `ZeroizeOnDrop` derive is
present. If you add a field that stores a secret (OAuth token, API
cookie, etc.) in a future refactor, re-evaluate — ibapi's own
`Client` type does not implement `Zeroize` and would need
`#[zeroize(skip)]` on any outer derive.

## TLS backend selection

Default builds link rustls — pure Rust, no transitive OpenSSL.
`--features native-tls` (with `--no-default-features`) opts into
system-OpenSSL for environments that rely on `OPENSSL_CONF` / custom
CA bundles. See `CHANGELOG.md` (S1) for the upstream reasoning.

## Disclaimer

This software is provided "as is", without warranty of any kind. To the extent
permitted by law, the authors and contributors are not liable for any damage, loss
or claim arising from its use or misuse. You are responsible for how you use it and
for following the laws and rules that apply to you. The full terms are in
[LICENSE](LICENSE).

nanobook is not financial advice and is not a broker. Trading can lose money,
including more than you put in, and backtests do not predict future results. The
broker adapters and the rebalancer send real orders: test them with a paper account
first and use them at your own risk. nanobook is not affiliated with or endorsed by
Interactive Brokers or Binance; their names are trademarks of their owners.
