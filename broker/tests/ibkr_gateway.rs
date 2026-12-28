//! The real IBKR client against a loopback server that speaks the TWS protocol.
//!
//! The server runs on 127.0.0.1 inside the test. No TWS, no IB Gateway and no
//! account is involved. The messages have the layout of server version 164,
//! copied from the unit tests of `ibapi`. This proves how the client reacts to
//! the reports, not that a live gateway sends them in this form.
#![cfg(feature = "ibkr")]

#[path = "ibkr_gateway/random_calls.rs"]
mod random_calls;
#[path = "ibkr_gateway/random_lookup.rs"]
mod random_lookup;
#[path = "../src/random_tape.rs"]
mod random_tape;
#[path = "ibkr_gateway/random_waiting.rs"]
mod random_waiting;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use nanobook::Symbol;
use nanobook_broker::Broker;
use nanobook_broker::error::BrokerError;
use nanobook_broker::ibkr::IbkrBroker;
use nanobook_broker::ibkr::client::IbkrClient;
use nanobook_broker::ibkr::orders::OrderOutcome;
use nanobook_broker::types::{
    BrokerOrder, BrokerOrderStatus, BrokerOrderType, BrokerSide, ClientOrderId, OrderState,
};

const CLIENT_ID: i32 = 7;
const FIRST_ID: i32 = 101;

const OPEN_ORDER: &str = "5|13|76792991|TSLA|STK||0|?||SMART|USD|TSLA|NMS|BUY|100|MKT|0.0|0.0|DAY||DU1234567||0||100|1376327563|0|0|0||1376327563.0/DU1234567/100||||||||||0||-1|0||||||2147483647|0|0|0||3|0|0||0|0||0|None||0||||?|0|0||0|0||||||0|0|0|2147483647|2147483647|||0||IB|0|0||0|0|PreSubmitted|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308||||||0|0|0|None|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|1.7976931348623157E308|0||||0|1|0|0|0|||0||";
const COMPLETED_ORDER: &str = "101|265598|AAPL|STK||0|||SMART|USD|AAPL|NMS|BUY|100|MKT|0.0|0.0|DAY||DU1234567||0||1377295418|0|0|0|||||||||||0||-1||||||2147483647|0|0||3|0||0|None||0|0|0||0|0||||0|0|0|2147483647|2147483647||||IB|0|0||0|Filled|100|0|0|150.25|1.7976931348623157E308|0|1|0||0|2147483647|0|Not an insider or substantial shareholder|0|0|9223372036854775807|20231122 10:30:00 America/Los_Angeles|Filled||||||";

/// The server side of the connection.
struct Gateway {
    socket: TcpStream,
}

impl Gateway {
    /// Send one message. `|` separates the fields.
    fn send(&mut self, message: &str) {
        let body = message.replace('|', "\0");
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(body.as_bytes());
        // The client may have left already.
        let _ = self.socket.write_all(&frame);
    }

    fn read(&mut self) -> Option<Vec<String>> {
        let mut size = [0_u8; 4];
        self.socket.read_exact(&mut size).ok()?;
        let mut body = vec![0_u8; u32::from_be_bytes(size) as usize];
        self.socket.read_exact(&mut body).ok()?;
        let text = String::from_utf8(body).unwrap();
        Some(text.split('\0').map(str::to_string).collect())
    }

    fn status(&mut self, id: i32, status: &str, filled: u32, remaining: u32) {
        self.status_of(CLIENT_ID, id, status, filled, remaining);
    }

    fn status_of(&mut self, client: i32, id: i32, status: &str, filled: u32, remaining: u32) {
        let price = if filled > 0 { "50.5" } else { "0" };
        let perm = perm_id(client, id);
        self.send(&format!(
            "3|{id}|{status}|{filled}|{remaining}|{price}|{perm}|0|{price}|{client}||0|"
        ));
    }

    fn execution(&mut self, client: i32, id: i32, execution: &str, shares: u32, reference: &str) {
        self.execution_in("DU1", client, id, execution, shares, reference);
    }

    fn execution_in(
        &mut self,
        account: &str,
        client: i32,
        id: i32,
        execution: &str,
        shares: u32,
        reference: &str,
    ) {
        let perm = perm_id(client, id);
        self.send(&format!(
            "11|-1|{id}|1|AAPL|STK||0.0|||ISLAND|USD|AAPL|NMS|{execution}|20260102  12:04:56|{account}|\
             ISLAND|BOT|{shares}|50.5|{perm}|{client}|0|{shares}|50.5|{reference}||||2|"
        ));
    }

    fn commission(&mut self, execution: &str, amount: &str) {
        self.send(&format!("59|1|{execution}|{amount}|USD||||"));
    }

    fn error(&mut self, id: i32, code: i32, text: &str) {
        self.send(&format!("4|2|{id}|{code}|{text}||"));
    }

    fn open_order(&mut self, client: i32, id: i32, account: &str, reference: &str, status: &str) {
        let perm = perm_id(client, id).to_string();
        self.open_order_with(client, id, account, reference, status, &perm);
    }

    fn open_order_with(
        &mut self,
        client: i32,
        id: i32,
        account: &str,
        reference: &str,
        status: &str,
        perm: &str,
    ) {
        let mut fields: Vec<String> = OPEN_ORDER.split('|').map(str::to_string).collect();
        fields[1] = id.to_string();
        fields[3] = "AAPL".into();
        fields[20] = account.into();
        fields[23] = reference.into();
        fields[24] = client.to_string();
        fields[25] = perm.into();
        fields[94] = status.into();
        self.send(&fields.join("|"));
    }

    fn completed_order(&mut self, id: i32, reference: &str, status: &str, filled: u32) {
        let perm = perm_id(CLIENT_ID, id).to_string();
        self.completed_order_with(reference, status, filled, &perm);
    }

    fn completed_order_with(&mut self, reference: &str, status: &str, filled: u32, perm: &str) {
        let mut fields: Vec<String> = COMPLETED_ORDER.split('|').map(str::to_string).collect();
        fields[22] = reference.into();
        fields[23] = perm.into();
        fields[77] = status.into();
        fields[87] = filled.to_string();
        self.send(&fields.join("|"));
    }

    fn close(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

fn perm_id(client: i32, id: i32) -> i32 {
    client * 100_000 + id
}

type Log = Arc<Mutex<Vec<Vec<String>>>>;

/// Start a server that calls `answer` for each request. Returns the client and
/// the log of the requests.
fn connect(answer: impl FnMut(&mut Gateway, &[String]) + Send + 'static) -> (IbkrClient, Log) {
    let (client, log, _) = connect_times(1, answer);
    (client, log)
}

/// Like `connect`, for a server that takes `connections` clients, one after the
/// other: like a gateway, it does not serve a client id that is still in use.
fn connect_times(
    connections: usize,
    answer: impl FnMut(&mut Gateway, &[String]) + Send + 'static,
) -> (IbkrClient, Log, u16) {
    connect_login("DU1", connections, answer)
}

/// Like `connect_times`, for a login with these accounts, separated by commas.
fn connect_login(
    accounts: &'static str,
    connections: usize,
    mut answer: impl FnMut(&mut Gateway, &[String]) + Send + 'static,
) -> (IbkrClient, Log, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let server_log = Arc::clone(&log);
    std::thread::spawn(move || {
        let mut listener = Some(listener);
        for left in (0..connections).rev() {
            let socket = listener.as_ref().unwrap().accept().unwrap().0;
            if left == 0 {
                // From here on, the port refuses every connection.
                listener = None;
            }
            serve(socket, accounts, &server_log, &mut answer);
        }
    });
    let client = IbkrClient::connect("127.0.0.1", port, CLIENT_ID).unwrap();
    (client, log, port)
}

fn serve(
    mut socket: TcpStream,
    accounts: &str,
    log: &Log,
    answer: &mut impl FnMut(&mut Gateway, &[String]),
) {
    let mut magic = [0_u8; 4];
    socket.read_exact(&mut magic).unwrap();
    let mut gateway = Gateway { socket };
    gateway.read().unwrap(); // the version range
    gateway.send("164|20260102 12:00:00 EST|");
    let mut is_connected = false;
    while let Some(request) = gateway.read() {
        if request[0] == "71" {
            gateway.send(&format!("9|1|{FIRST_ID}|"));
            gateway.send(&format!("15|1|{accounts}|"));
        } else if request[0] == MANAGED_ACCOUNTS {
            // The client asks once when it connects, and later only for a test.
            if is_connected {
                answer(&mut gateway, &request);
            }
            is_connected = true;
            gateway.send(&format!("15|1|{accounts}|"));
        } else {
            log.lock().unwrap().push(request.clone());
            answer(&mut gateway, &request);
        }
    }
}

fn aapl() -> Symbol {
    Symbol::try_new("AAPL").unwrap()
}

fn buy_100(
    client: &IbkrClient,
    timeout: Duration,
) -> Result<nanobook_broker::ibkr::orders::OrderResult, BrokerError> {
    buy_100_until(client, timeout, &|| false)
}

fn buy_100_until(
    client: &IbkrClient,
    timeout: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<nanobook_broker::ibkr::orders::OrderResult, BrokerError> {
    client.execute_limit_order(
        aapl(),
        BrokerSide::Buy,
        100,
        5_050,
        Some(&ClientOrderId::new("run-1").unwrap()),
        timeout,
        stop,
    )
}

fn count(log: &Log, kind: &str) -> usize {
    log.lock().unwrap().iter().filter(|r| r[0] == kind).count()
}

const LONG: Duration = Duration::from_secs(30);
const PLACE: &str = "3";
const MANAGED_ACCOUNTS: &str = "17";
const CANCEL: &str = "4";
const ALL_OPEN_ORDERS: &str = "16";
const EXECUTIONS: &str = "7";
const POSITIONS: &str = "61";
const ACCOUNT_SUMMARY: &str = "62";
const COMPLETED_ORDERS: &str = "99";
const MARKET_DATA: &str = "1";

#[test]
fn an_order_needs_an_account_when_the_login_has_several() {
    let fills = |gw: &mut Gateway, req: &[String]| {
        if req[0] == PLACE {
            let id = req[1].parse().unwrap();
            // Without a chosen account, IBKR takes the only one of the login.
            let account = if req[23].is_empty() { "DU1" } else { &req[23] };
            gw.execution_in(account, CLIENT_ID, id, "e1.01.01", 100, "run-1");
            gw.commission("e1.01.01", "1.0");
            gw.status(id, "Filled", 100, 0);
        }
    };
    // Some gateways end the list with a comma. An empty list proves nothing.
    for (login, is_sent) in [
        ("DU1,DU2", false),
        ("DU1,DU2,", false),
        ("", false),
        ("DU1,", true),
    ] {
        let (client, log, _) = connect_login(login, 1, fills);
        let submitted = client.submit_order(&limit_order("run-1"));
        let executed = buy_100(&client, LONG);
        assert_eq!(submitted.is_ok(), is_sent, "{login}: {submitted:?}");
        assert_eq!(executed.is_ok(), is_sent, "{login}: {executed:?}");
        if !is_sent {
            assert!(matches!(submitted, Err(BrokerError::Other(_))), "{login}");
            assert!(matches!(executed, Err(BrokerError::Other(_))), "{login}");
        }
        assert_eq!(count(&log, PLACE), if is_sent { 2 } else { 0 }, "{login}");
        assert!(client.is_reliable(), "{login}");
        if !is_sent {
            assert!(client.positions().is_err(), "{login}");
            assert!(client.account_summary().is_err(), "{login}");
        }
    }

    let (client, log, _) = connect_login("DU1,DU2", 1, fills);
    let client = client.restricted_to("DU2");
    buy_100(&client, LONG).unwrap();
    assert_eq!(log.lock().unwrap()[0][23], "DU2");
}

#[test]
fn a_filled_order_reports_price_and_commission() {
    let (client, log) = connect(|gw, req| {
        if req[0] == PLACE {
            let id = req[1].parse().unwrap();
            gw.status(id, "Submitted", 0, 100);
            gw.execution(CLIENT_ID, id, "e1.01.01", 60, "run-1");
            gw.commission("e1.01.01", "0.6");
            gw.execution(CLIENT_ID, id, "e2.01.01", 40, "run-1");
            gw.status(id, "Filled", 100, 0);
            gw.commission("e2.01.01", "0.4");
        }
    });
    let result = buy_100(&client.restricted_to("DU1"), LONG).unwrap();
    assert_eq!(result.status, OrderOutcome::Filled);
    assert_eq!(result.order_id, FIRST_ID);
    assert_eq!(result.filled_shares, 100);
    assert!((result.avg_fill_price - 50.5).abs() < 1e-9);
    assert!((result.commission - 1.0).abs() < 1e-9);

    let log = log.lock().unwrap();
    let order = &log[0];
    assert_eq!(order[16..20], ["BUY", "100", "LMT", "50.5"]);
    assert_eq!(order[23], "DU1", "the order names the account");
    assert_eq!(order[26], "run-1", "the order carries the client order id");
}

#[test]
fn a_refused_order_is_an_error() {
    let (client, _) = connect(|gw, req| {
        if req[0] == PLACE {
            let id = req[1].parse().unwrap();
            gw.error(id, 201, "Order rejected - reason: no funds in U1234567");
            gw.status(id, "Inactive", 0, 100);
        }
    });
    match buy_100(&client, LONG) {
        // The text goes to the log, so it must not show the account number.
        Err(BrokerError::OrderRejected { reason, .. }) => {
            assert_eq!(reason, "Order rejected - reason: no funds in <account>");
        }
        other => panic!("{other:?}"),
    }
    assert!(client.is_reliable(), "a refusal is not a connection fault");
}

#[test]
fn a_quiet_order_is_cancelled_and_keeps_its_partial_fill() {
    let (client, log) = connect(|gw, req| match req[0].as_str() {
        PLACE => gw.status(req[1].parse().unwrap(), "Submitted", 0, 100),
        CANCEL => {
            let id = req[2].parse().unwrap();
            // A fill passes the cancel request on its way.
            gw.execution(CLIENT_ID, id, "e1.01.01", 30, "run-1");
            gw.commission("e1.01.01", "0.3");
            gw.status(id, "Cancelled", 30, 70);
            gw.error(id, 202, "Order Canceled - reason:");
        }
        _ => {}
    });
    let result = buy_100(&client, Duration::from_millis(300)).unwrap();
    assert_eq!(result.status, OrderOutcome::PartialFill);
    assert_eq!(result.filled_shares, 30);
    assert_eq!(count(&log, CANCEL), 1);
}

#[test]
fn a_stop_request_cancels_the_order() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        PLACE => gw.status(req[1].parse().unwrap(), "Submitted", 0, 100),
        CANCEL => gw.status(req[2].parse().unwrap(), "Cancelled", 0, 100),
        _ => {}
    });
    let started = Instant::now();
    let stop = || started.elapsed() > Duration::from_millis(300);
    let result = client
        .execute_limit_order(aapl(), BrokerSide::Sell, 100, 5_050, None, LONG, &stop)
        .unwrap();
    assert_eq!(result.status, OrderOutcome::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// The request can come while the call waits for the connection.
#[test]
fn an_order_is_not_sent_after_a_stop_request() {
    let (client, log) = connect(|_, _| {});
    let error = client
        .execute_limit_order(aapl(), BrokerSide::Sell, 100, 5_050, None, LONG, &|| true)
        .unwrap_err();
    assert!(matches!(error, BrokerError::Stopped), "{error:?}");
    assert!(!error.order_may_be_live());
    assert_eq!(count(&log, PLACE), 0);
}

/// The connection knows the orders of the earlier account.
#[test]
fn another_account_needs_a_new_connection_after_an_order() {
    let order = |client: &IbkrClient| {
        client.submit_order(&BrokerOrder {
            symbol: aapl(),
            side: BrokerSide::Buy,
            quantity: 100,
            order_type: BrokerOrderType::Limit(nanobook::Price(5_050)),
            client_order_id: None,
        })
    };
    let (client, log) = connect(|_, _| {});
    let client = client.restricted_to("DU2").restricted_to("DU1");
    order(&client).unwrap();
    let client = client.restricted_to("DU1");
    assert!(client.is_reliable(), "the account did not change");

    let client = client.restricted_to("DU2");
    assert!(!client.is_reliable());
    assert!(client.order_status(FIRST_ID).is_err());
    assert!(client.cancel_order(FIRST_ID).is_err());
    assert!(order(&client).is_err());
    assert_eq!(count(&log, CANCEL), 0);
}

#[test]
fn a_cancel_without_an_answer_is_unconfirmed() {
    let (client, log) = connect(|gw, req| {
        if req[0] == PLACE {
            gw.status(req[1].parse().unwrap(), "Submitted", 0, 100);
        }
    });
    let error = buy_100(&client, Duration::from_millis(200)).unwrap_err();
    assert!(
        matches!(error, BrokerError::OrderUnconfirmed { .. }),
        "{error:?}"
    );
    assert!(error.order_may_be_live());
    assert!(count(&log, CANCEL) > 1, "the cancel request is repeated");
}

#[test]
fn a_dropped_connection_is_reported_and_blocks_new_orders() {
    let (client, log) = connect(|gw, req| {
        if req[0] == PLACE {
            let id = req[1].parse().unwrap();
            gw.execution(CLIENT_ID, id, "e1.01.01", 25, "run-1");
            gw.close();
        }
    });
    match buy_100(&client, LONG) {
        Err(BrokerError::ConnectionLost {
            order_id,
            filled_quantity,
        }) => {
            assert_eq!(order_id, FIRST_ID);
            assert_eq!(filled_quantity, 25, "the fill before the break counts");
        }
        other => panic!("{other:?}"),
    }
    let error = buy_100(&client, LONG).unwrap_err();
    assert!(matches!(error, BrokerError::Connection(_)), "{error:?}");
    assert!(!error.order_may_be_live());
    assert_eq!(count(&log, PLACE), 1, "the second order was never sent");
}

#[test]
fn a_lost_link_behind_the_gateway_blocks_new_orders() {
    // The socket stays open, but the gateway has lost IBKR.
    let (client, log) = connect(|gw, req| {
        if req[0] == PLACE {
            gw.status(req[1].parse().unwrap(), "Submitted", 0, 100);
            gw.error(-1, 1100, "Connectivity between IBKR and TWS has been lost");
        }
    });
    let error = buy_100(&client, LONG).unwrap_err();
    assert!(
        matches!(error, BrokerError::ConnectionLost { .. }),
        "{error:?}"
    );
    assert!(buy_100(&client, LONG).is_err());
    assert!(client.open_orders().is_err());
    assert_eq!(count(&log, PLACE), 1);
}

#[test]
fn an_order_of_another_client_with_the_same_id_is_ignored() {
    let (client, _) = connect(|gw, req| {
        if req[0] == PLACE {
            let id = req[1].parse().unwrap();
            gw.status_of(3, id, "Filled", 100, 0);
            gw.execution(3, id, "x1.01.01", 100, "other");
            gw.status(id, "Cancelled", 0, 100);
        }
    });
    let result = buy_100(&client, LONG).unwrap();
    assert_eq!(result.status, OrderOutcome::Cancelled);
    assert_eq!(result.filled_shares, 0);
}

fn limit_order(reference: &str) -> BrokerOrder {
    BrokerOrder {
        symbol: aapl(),
        side: BrokerSide::Buy,
        quantity: 100,
        order_type: BrokerOrderType::Limit(nanobook::Price(5_050)),
        client_order_id: Some(ClientOrderId::new(reference).unwrap()),
    }
}

#[test]
fn a_submitted_order_is_followed_until_its_end() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        PLACE => gw.status(req[1].parse().unwrap(), "Submitted", 0, 100),
        ALL_OPEN_ORDERS => {
            gw.open_order(CLIENT_ID, FIRST_ID, "DU1", "run-1", "Submitted");
            gw.status(FIRST_ID, "Submitted", 10, 90);
            gw.send("53|1|");
        }
        CANCEL => gw.status(req[2].parse().unwrap(), "Cancelled", 10, 90),
        _ => {}
    });
    let id = client.submit_order(&limit_order("run-1")).unwrap();

    // ibapi hides an order with its own stream from the open-order answer.
    let open = client.open_orders().unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].id, id);
    assert_eq!(open[0].filled_quantity, 10);
    assert_eq!(open[0].client_order_id.as_deref(), Some("run-1"));

    let status = client.order_status(FIRST_ID).unwrap();
    assert_eq!(status.status, OrderState::PartiallyFilled);
    assert_eq!(
        (status.filled_quantity, status.remaining_quantity),
        (10, 90)
    );

    client.cancel_order(FIRST_ID).unwrap();
    let status = client.order_status(FIRST_ID).unwrap();
    assert_eq!(status.status, OrderState::Cancelled);
    assert_eq!(status.filled_quantity, 10);
}

/// A refusal of a held order can miss a fill, so the order counts as open until a
/// status follows. A cancel asks IBKR for that status.
#[test]
fn a_cancel_of_an_order_that_shows_as_held_needs_an_answer() {
    for answers in [true, false] {
        let (client, requests) = connect(move |gw, req| match req[0].as_str() {
            PLACE => {
                gw.status(FIRST_ID, "Inactive", 0, 100);
                gw.error(FIRST_ID, 201, "Order rejected");
            }
            CANCEL if answers => gw.status(FIRST_ID, "Cancelled", 40, 60),
            _ => {}
        });
        client.submit_order(&limit_order("run-1")).unwrap();
        client.inner().unwrap().managed_accounts().unwrap();
        let state = client.order_status(FIRST_ID).unwrap().status;
        assert_eq!(state, OrderState::Held);

        let result = client.cancel_order(FIRST_ID);
        let status = client.order_status(FIRST_ID).unwrap();
        if answers {
            result.unwrap();
            assert_eq!(status.status, OrderState::Rejected);
            assert_eq!(status.filled_quantity, 40);
        } else {
            let error = result.unwrap_err();
            assert!(
                matches!(error, BrokerError::OrderUnconfirmed { .. }),
                "{error}"
            );
            assert_eq!(status.status, OrderState::Held);
        }
        assert_eq!(count(&requests, CANCEL), 1);
    }
}

/// The executions hold the full size, but a status names less: a correction is on its
/// way, and the rest of the order can still be live.
#[test]
fn a_cancel_of_an_order_that_only_looks_full_is_sent() {
    let (client, requests) = connect(|gw, req| match req[0].as_str() {
        PLACE => {
            gw.execution(CLIENT_ID, FIRST_ID, "e1.01.01", 100, "run-1");
            gw.commission("e1.01.01", "1.0");
            gw.status(FIRST_ID, "Submitted", 60, 40);
        }
        CANCEL => {
            gw.execution(CLIENT_ID, FIRST_ID, "e1.01.02", 60, "run-1");
            gw.commission("e1.01.02", "0.6");
            gw.error(FIRST_ID, 202, "Order cancelled");
            gw.status(FIRST_ID, "Cancelled", 60, 40);
        }
        _ => {}
    });
    client.submit_order(&limit_order("run-1")).unwrap();
    client.inner().unwrap().managed_accounts().unwrap();
    assert!(client.order_status(FIRST_ID).unwrap().is_live());

    client.cancel_order(FIRST_ID).unwrap();
    assert_eq!(count(&requests, CANCEL), 1);
    let status = client.order_status(FIRST_ID).unwrap();
    assert_eq!(
        (status.status, status.filled_quantity),
        (OrderState::Cancelled, 60)
    );
}

/// After a lost link, a refusal without a status is no proof of the end.
#[test]
fn a_cancel_after_a_lost_link_needs_a_status() {
    let (client, requests) = connect(|gw, req| {
        if req[0] == PLACE {
            gw.error(FIRST_ID, 110, "The price does not conform");
            gw.error(-1, 1100, "Connectivity between IB and TWS has been lost");
        }
    });
    client.submit_order(&limit_order("run-1")).unwrap();
    client.inner().unwrap().managed_accounts().unwrap();
    assert!(client.order_status(FIRST_ID).is_err());
    assert!(client.cancel_order(FIRST_ID).is_err());
    assert_eq!(count(&requests, CANCEL), 1);
}

/// A live status can follow a first refusal. The client must still see the notices
/// that come after it.
#[test]
fn a_question_after_a_first_refusal_does_not_lose_the_next_one() {
    let mut looks = 0;
    let (client, _) = connect(move |gw, req| {
        if req[0] != MANAGED_ACCOUNTS {
            return;
        }
        looks += 1;
        match looks {
            1 => gw.error(FIRST_ID, 110, "The price does not conform"),
            2 => gw.status(FIRST_ID, "Submitted", 0, 100),
            _ => {
                gw.error(FIRST_ID, 201, "Order rejected");
                gw.status(FIRST_ID, "Inactive", 0, 100);
            }
        }
    });
    client.submit_order(&limit_order("run-1")).unwrap();
    for state in [
        OrderState::Rejected,
        OrderState::Submitted,
        OrderState::Rejected,
    ] {
        client.inner().unwrap().managed_accounts().unwrap();
        assert_eq!(client.order_status(FIRST_ID).unwrap().status, state);
    }
}

#[test]
fn a_submitted_order_shows_a_later_refusal() {
    let (client, _) = connect(|gw, req| {
        if req[0] == PLACE {
            gw.error(req[1].parse().unwrap(), 201, "Order rejected");
        }
    });
    client.submit_order(&limit_order("run-1")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while client.order_status(FIRST_ID).unwrap().status != OrderState::Rejected {
        assert!(Instant::now() < deadline, "the refusal never showed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The program asks only after all reports are there. An `Inactive` from before
/// the refusal can miss a fill, so that order still counts as open.
#[test]
fn a_refused_order_is_rejected_when_the_question_comes_late() {
    for refusal_first in [true, false] {
        let (client, _) = connect(move |gw, req| {
            if req[0] == PLACE {
                let id = req[1].parse().unwrap();
                if refusal_first {
                    gw.error(id, 201, "Order rejected");
                }
                gw.status(id, "Inactive", 0, 100);
                if !refusal_first {
                    gw.error(id, 201, "Order rejected");
                }
            }
        });
        client.submit_order(&limit_order("run-1")).unwrap();
        // One connection keeps the order of the answers. After this one, both
        // reports wait together.
        client.inner().unwrap().managed_accounts().unwrap();
        let state = client.order_status(FIRST_ID).unwrap().status;
        let expected = if refusal_first {
            OrderState::Rejected
        } else {
            OrderState::Held
        };
        assert_eq!(state, expected, "refusal first: {refusal_first}");
    }
}

#[test]
fn a_submitted_order_has_no_known_state_after_a_lost_link() {
    // The last two look like an end, but do not say how many shares filled.
    for last in ["Submitted", "202", "Filled"] {
        let (client, _) = connect(move |gw, req| match req[0].as_str() {
            PLACE => {
                let id = req[1].parse().unwrap();
                gw.status(id, "Submitted", 40, 60);
                match last {
                    "202" => gw.error(id, 202, "Order Canceled"),
                    other => gw.status(id, other, 40, 60),
                }
            }
            ALL_OPEN_ORDERS => gw.error(-1, 1100, "Connectivity has been lost"),
            _ => {}
        });
        client.submit_order(&limit_order("run-1")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.order_status(FIRST_ID).unwrap().filled_quantity != 40 {
            assert!(Instant::now() < deadline, "the status never showed");
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = client.order_status(FIRST_ID).unwrap().status;
        assert_eq!(status, OrderState::PartiallyFilled, "{last}");

        assert!(client.all_open_orders().is_err());
        let error = client.order_status(FIRST_ID).unwrap_err();
        assert!(
            matches!(&error, BrokerError::Connection(text) if text.contains("interrupted")),
            "{last}: {error:?}"
        );
    }
}

#[test]
fn cancel_of_an_order_from_an_earlier_connection_needs_a_confirmation() {
    let (client, _) = connect(|gw, req| {
        if req[0] == CANCEL {
            match req[2].as_str() {
                "50" => gw.status(50, "Cancelled", 0, 100),
                id => gw.error(id.parse().unwrap(), 10147, "OrderId is not found"),
            }
        }
    });
    client.cancel_order(50).unwrap();
    let error = client.cancel_order(51).unwrap_err();
    assert!(
        matches!(error, BrokerError::CancelReject { order_id: 51, .. }),
        "{error:?}"
    );
}

#[test]
fn open_orders_separate_the_clients_and_drop_finished_ones() {
    let (client, _) = connect(|gw, req| {
        if req[0] == ALL_OPEN_ORDERS {
            gw.open_order(CLIENT_ID, 50, "DU1", "mine", "Submitted");
            gw.open_order(3, 50, "DU1", "other", "PreSubmitted");
            gw.open_order(CLIENT_ID, 51, "DU2", "other-account", "Submitted");
            gw.open_order(CLIENT_ID, 52, "DU1", "done", "Submitted");
            gw.status(52, "Filled", 100, 0);
            gw.open_order(CLIENT_ID, 53, "DU1", "parked", "Inactive");
            gw.send("53|1|");
        }
    });
    let client = client.restricted_to("DU1");
    let all = client.all_open_orders().unwrap();
    let seen: Vec<_> = all.iter().map(|o| (o.client_id, o.status.id.0)).collect();
    assert_eq!(seen, [(3, 50), (CLIENT_ID, 50), (CLIENT_ID, 53)]);
    assert!(all.iter().all(|order| order.is_usd_stock));

    let own: Vec<_> = client.open_orders().unwrap();
    let own: Vec<_> = own.iter().map(|o| o.client_order_id.as_deref()).collect();
    assert_eq!(own, [Some("mine"), Some("parked")]);
}

/// The generic adapter must tell the two lists apart in the same way.
#[test]
fn the_broker_adapter_lists_the_orders_of_other_clients_separately() {
    let (client, _, port) = connect_times(2, |gw, req| {
        if req[0] == ALL_OPEN_ORDERS {
            gw.open_order(CLIENT_ID, 50, "DU1", "mine", "Submitted");
            gw.open_order(3, 51, "DU1", "other", "Inactive");
            // Entered in TWS, as client 0 sees it: its own client id, no order id.
            gw.open_order(CLIENT_ID, 0, "DU1", "by-hand", "Submitted");
            gw.send("53|1|");
        }
    });
    drop(client);
    let mut broker = IbkrBroker::new("127.0.0.1", port, CLIENT_ID).restricted_to("DU1");
    broker.connect().unwrap();
    let ids = |orders: Vec<BrokerOrderStatus>| -> Vec<Option<String>> {
        orders.into_iter().map(|o| o.client_order_id).collect()
    };
    let own = Broker::open_orders(&broker).unwrap();
    assert_eq!(ids(own), [Some("mine".to_string())]);
    let mut others = ids(broker.open_orders_of_others().unwrap());
    others.sort();
    let by_hand = Some("by-hand".to_string());
    assert_eq!(others, [by_hand.clone(), Some("other".to_string())]);
    let mut all = ids(broker.all_open_orders().unwrap());
    all.sort();
    let (mine, other) = (Some("mine".to_string()), Some("other".to_string()));
    assert_eq!(all, [by_hand, mine, other]);
}

#[test]
fn an_incomplete_open_order_answer_is_an_error() {
    // The connection drops before the end marker.
    let (client, _) = connect(|gw, req| {
        if req[0] == ALL_OPEN_ORDERS {
            gw.open_order(CLIENT_ID, 50, "DU1", "mine", "Submitted");
            gw.close();
        }
    });
    assert!(client.open_orders().is_err());

    // One of the orders cannot be read.
    let (client, _) = connect(|gw, req| {
        if req[0] == ALL_OPEN_ORDERS {
            gw.open_order_with(CLIENT_ID, 50, "DU1", "mine", "Submitted", "not-a-number");
            gw.send("53|1|");
        }
    });
    assert!(client.open_orders().is_err());
}

#[test]
fn an_order_is_found_by_its_client_order_id() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            gw.open_order(CLIENT_ID, 50, "DU1", "open", "Submitted");
            gw.send("53|1|");
        }
        EXECUTIONS => {
            let request = req[2].clone();
            gw.execution(CLIENT_ID, 51, "e1.01.01", 40, "part");
            gw.execution(CLIENT_ID, 52, "e2.01.01", 100, "full");
            gw.execution(CLIENT_ID, 53, "e3.01.01", 100, "no-record");
            gw.send(&format!("55|1|{request}|"));
        }
        COMPLETED_ORDERS => {
            gw.completed_order(51, "part", "Cancelled", 40);
            gw.completed_order(52, "full", "Filled", 100);
            gw.completed_order(54, "untouched", "Cancelled", 0);
            gw.send("102|");
        }
        _ => {}
    });
    let find = |reference: &str| client.find_order(&aapl(), reference).unwrap();

    assert_eq!(find("open").unwrap().status, OrderState::Submitted);

    let part = find("part").unwrap();
    assert_eq!(part.status, OrderState::Cancelled);
    assert_eq!((part.filled_quantity, part.remaining_quantity), (40, 60));
    assert_eq!(part.avg_fill_price_cents, 5_050);

    let full = find("full").unwrap();
    assert_eq!(full.status, OrderState::Filled);
    assert_eq!(full.filled_quantity, 100);

    assert_eq!(find("untouched").unwrap().filled_quantity, 0);
    assert_eq!(find("no-record").unwrap().filled_quantity, 100);
    assert!(find("unknown").is_none());
}

#[test]
fn a_lookup_leaves_out_the_fills_of_other_accounts() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => gw.send("53|1|"),
        EXECUTIONS => {
            // Another account of the login, with the same client order id.
            gw.execution_in("DU2", 3, 60, "f.1.01", 70, "both");
            gw.execution_in("DU2", 3, 61, "g.1.01", 70, "theirs");
            gw.execution_in("DU1", CLIENT_ID, 51, "e.1.01", 40, "both");
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => gw.send("102|"),
        _ => {}
    });
    let client = client.restricted_to("DU1");
    assert!(client.find_order(&aapl(), "theirs").unwrap().is_none());
    let both = client.find_order(&aapl(), "both").unwrap().unwrap();
    assert_eq!(both.filled_quantity, 40);
}

/// The number of an order that this connection did not send can mean an order
/// of the same client id in another account.
#[test]
fn a_cancel_does_not_reach_an_order_of_another_account() {
    let (client, log) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            gw.open_order(CLIENT_ID, 50, "DU1", "mine", "Submitted");
            gw.open_order(CLIENT_ID, 51, "DU2", "theirs", "Submitted");
            gw.open_order(3, 52, "DU1", "other-client", "Submitted");
            gw.send("53|1|");
        }
        CANCEL => gw.status(req[2].parse().unwrap(), "Cancelled", 0, 100),
        _ => {}
    });
    let client = client.restricted_to("DU1");
    for foreign in [51, 52, 53] {
        let error = client.cancel_order(foreign).unwrap_err();
        assert!(
            matches!(error, BrokerError::CancelReject { order_id, .. } if order_id == foreign),
            "{error:?}"
        );
    }
    assert_eq!(count(&log, CANCEL), 0);
    client.cancel_order(50).unwrap();
    assert_eq!(count(&log, CANCEL), 1);
}

/// IBKR says `Inactive` for an order that it holds. It can still fill.
#[test]
fn a_held_order_is_live_until_it_is_over() {
    let mut looks = 0;
    let (client, _) = connect(move |gw, req| match req[0].as_str() {
        PLACE => gw.status(req[1].parse().unwrap(), "Inactive", 0, 100),
        ALL_OPEN_ORDERS => {
            looks += 1;
            // Two requests make one look at the list, and a lookup looks twice.
            if looks <= 4 {
                gw.open_order(CLIENT_ID, 90, "DU1", "parked", "Inactive");
            }
            gw.send("53|1|");
        }
        EXECUTIONS => gw.send(&format!("55|1|{}|", req[2])),
        COMPLETED_ORDERS => {
            gw.completed_order(90, "parked", "Inactive", 0);
            gw.send("102|");
        }
        _ => {}
    });
    let find = || client.find_order(&aapl(), "parked").unwrap().unwrap();
    let held = find();
    assert_eq!((held.status, held.is_live()), (OrderState::Held, true));
    let refused = find();
    assert_eq!(
        (refused.status, refused.is_live()),
        (OrderState::Rejected, false)
    );

    client.submit_order(&limit_order("run-1")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while client.order_status(FIRST_ID).unwrap().status != OrderState::Held {
        assert!(Instant::now() < deadline, "the status never showed");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A completed order of another account, or in another symbol, with our reference.
fn completed_elsewhere(gw: &mut Gateway, symbol: &str, account: &str) {
    let mut fields: Vec<String> = COMPLETED_ORDER.split('|').map(str::to_string).collect();
    fields[2] = symbol.into();
    fields[19] = account.into();
    fields[22] = "cid".into();
    gw.send(&fields.join("|"));
}

#[test]
fn find_order_leaves_out_other_accounts_and_symbols() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            // The fixture is an AAPL order.
            gw.open_order(CLIENT_ID, 101, "DU1", "msft-in-aapl", "Submitted");
            gw.send("53|1|");
        }
        EXECUTIONS => {
            gw.execution(CLIENT_ID, 90, "e.1.01", 40, "msft-in-aapl");
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => {
            completed_elsewhere(gw, "AAPL", "DU2");
            completed_elsewhere(gw, "MSFT", "DU1");
            gw.send("102|");
        }
        _ => {}
    });
    let client = client.restricted_to("DU1");
    let msft = Symbol::try_new("MSFT").unwrap();

    assert!(client.find_order(&aapl(), "cid").unwrap().is_none());
    assert!(client.find_order(&msft, "msft-in-aapl").unwrap().is_none());
    assert_eq!(
        client.find_order(&msft, "cid").unwrap().unwrap().symbol,
        Some(msft)
    );
}

#[test]
fn an_order_that_arrives_during_the_lookup_is_found_live() {
    let mut arrived = false;
    let (client, _) = connect(move |gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            if arrived {
                gw.open_order(CLIENT_ID, 90, "DU1", "late", "Submitted");
                gw.status(90, "Submitted", 40, 60);
            }
            gw.send("53|1|");
        }
        EXECUTIONS => {
            arrived = true;
            gw.execution(CLIENT_ID, 90, "e.1.01", 40, "late");
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => gw.send("102|"),
        _ => {}
    });
    let found = client.find_order(&aapl(), "late").unwrap().unwrap();
    assert!(found.is_live());
    assert_eq!((found.id.0, found.filled_quantity), (90, 40));
}

#[test]
fn an_order_status_that_cannot_be_read_is_an_error() {
    let (client, _) = connect(|gw, req| {
        if req[0] == ALL_OPEN_ORDERS {
            gw.open_order(CLIENT_ID, 90, "DU1", "", "Inactive");
            let perm = perm_id(CLIENT_ID, 90);
            gw.send(&format!(
                "3|90|Submitted|NaN|100|0|{perm}|0|0|{CLIENT_ID}||0|"
            ));
            gw.send("53|1|");
        }
    });
    assert!(client.all_open_orders().is_err());
}

#[test]
fn a_new_order_id_is_above_every_id_in_the_reports() {
    let (client, log) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            gw.open_order(CLIENT_ID + 1, 200, "DU1", "", "Submitted");
            gw.send("53|1|");
        }
        PLACE => gw.status(req[1].parse().unwrap(), "Filled", 100, 0),
        _ => {}
    });
    client.all_open_orders().unwrap();
    for expected in [201, 202] {
        let result = buy_100(&client, LONG).unwrap();
        assert_eq!(result.order_id, expected);
    }
    assert_eq!(count(&log, PLACE), 2);
}

fn summary(gw: &mut Gateway, request: &str, account: &str, tags: &[(&str, &str, &str)]) {
    for (tag, value, currency) in tags {
        gw.send(&format!(
            "63|1|{request}|{account}|{tag}|{value}|{currency}|"
        ));
    }
}

const RICH: [(&str, &str, &str); 3] = [
    ("NetLiquidation", "1000.5", "USD"),
    ("TotalCashValue", "400", "USD"),
    ("BuyingPower", "800", "USD"),
];

#[test]
fn account_values_come_from_the_chosen_account_only() {
    let server = |gw: &mut Gateway, req: &[String]| {
        if req[0] == ACCOUNT_SUMMARY {
            summary(gw, &req[2], "DU1", &RICH);
            summary(gw, &req[2], "DU2", &[("NetLiquidation", "9", "USD")]);
            gw.send(&format!("64|1|{}|", req[2]));
        }
    };
    let (client, _) = connect(server);
    assert!(client.account_summary().is_err(), "two accounts, none set");
    let client = client.restricted_to("DU1");
    let account = client.account_summary().unwrap();
    assert_eq!(account.equity_cents, 100_050);
    assert_eq!(account.cash_cents, 40_000);
    assert_eq!(account.buying_power_cents, 80_000);
    // DU2 lacks two values, DU3 does not exist.
    assert!(client.restricted_to("DU2").account_summary().is_err());
    let (client, _) = connect(server);
    assert!(client.restricted_to("DU3").account_summary().is_err());
}

#[test]
fn an_account_in_another_currency_is_refused() {
    let (client, _) = connect(|gw, req| {
        if req[0] == ACCOUNT_SUMMARY {
            let tags = RICH.map(|(tag, value, _)| (tag, value, "CHF"));
            summary(gw, &req[2], "DU1", &tags);
            gw.send(&format!("64|1|{}|", req[2]));
        }
    });
    let error = client.account_summary().unwrap_err().to_string();
    assert!(error.contains("CHF"), "{error}");
}

fn position(gw: &mut Gateway, account: &str, kind: &str, symbol: &str, currency: &str, qty: i32) {
    gw.send(&format!(
        "61|3|{account}|1|{symbol}|{kind}||0.0||||{currency}|{symbol}|NMS|{qty}|10.0|"
    ));
}

#[test]
fn positions_are_complete_stocks_of_one_account() {
    let server = |gw: &mut Gateway, req: &[String]| {
        if req[0] == POSITIONS {
            position(gw, "DU1", "STK", "AAPL", "USD", 5);
            position(gw, "DU1", "OPT", "AAPL", "USD", 3);
            position(gw, "DU1", "STK", "SAP", "EUR", 4);
            position(gw, "DU2", "STK", "AAPL", "USD", 70);
            position(gw, "DU1", "STK", "AAPL", "USD", 6);
            gw.send("62|1|");
        }
    };
    let (client, _) = connect(server);
    assert!(client.positions().is_err(), "two accounts, none set");
    let positions = client.restricted_to("DU1").positions().unwrap();
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].symbol, aapl());
    assert_eq!(
        positions[0].quantity, 6,
        "the later report replaces the first"
    );

    let (client, _) = connect(|gw, req| {
        if req[0] == POSITIONS {
            position(gw, "DU1", "STK", "AAPL", "USD", 5);
            gw.close();
        }
    });
    assert!(client.positions().is_err(), "the answer has no end");
}

#[test]
fn a_client_with_a_dead_connection_closes_at_once() {
    let (client, _) = connect(|gw, _| gw.close());
    assert!(client.open_orders().is_err());
    let started = Instant::now();
    drop(client);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_reconnect_frees_the_client_id_and_allows_orders_again() {
    let (mut client, log, port) = connect_times(2, |gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            // The gateway keeps the socket, but lost IBKR for a moment.
            gw.error(-1, 1102, "Connectivity has been restored - data maintained");
            gw.send("53|1|");
        }
        POSITIONS => gw.send("62|1|"),
        PLACE => gw.status(req[1].parse().unwrap(), "Filled", 100, 0),
        _ => {}
    });
    assert!(client.open_orders().is_err());
    assert!(buy_100(&client, LONG).is_err());
    client.reconnect("127.0.0.1", port, CLIENT_ID).unwrap();
    assert!(client.is_reliable());
    assert_eq!(buy_100(&client, LONG).unwrap().status, OrderOutcome::Filled);
    assert_eq!(count(&log, PLACE), 1);
}

#[test]
fn old_end_markers_do_not_hide_a_live_order() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        POSITIONS => {
            // Two markers that nobody asked for wait in the channel.
            gw.send("53|1|");
            gw.send("53|1|");
            gw.send("62|1|");
        }
        ALL_OPEN_ORDERS => {
            std::thread::sleep(Duration::from_millis(100));
            gw.open_order(CLIENT_ID, 50, "DU1", "live", "Submitted");
            gw.send("53|1|");
        }
        _ => {}
    });
    client.positions().unwrap();
    for _ in 0..3 {
        assert_eq!(client.all_open_orders().unwrap().len(), 1);
    }
}

#[test]
fn an_old_position_update_is_not_part_of_the_next_answer() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ACCOUNT_SUMMARY => {
            // From an earlier request that still sends updates.
            position(gw, "DU1", "STK", "MSFT", "USD", 5);
            summary(gw, &req[2], "DU1", &RICH);
            gw.send(&format!("64|1|{}|", req[2]));
        }
        POSITIONS => {
            position(gw, "DU1", "STK", "AAPL", "USD", 6);
            gw.send("62|1|");
        }
        _ => {}
    });
    client.account_summary().unwrap();
    let positions = client.positions().unwrap();
    let held: Vec<_> = positions.iter().map(|p| (p.symbol, p.quantity)).collect();
    assert_eq!(held, [(aapl(), 6)], "MSFT was sold since");
}

#[test]
fn positions_that_do_not_fit_are_named() {
    let (client, _) = connect(|gw, req| {
        if req[0] == POSITIONS {
            position(gw, "DU1", "STK", "AAPL", "USD", 5);
            position(gw, "DU1", "STK", "SAP", "EUR", 4);
            position(gw, "DU1", "STK", "VERYLONGNAME", "USD", 1);
            position(gw, "DU1", "OPT", "MSFT", "USD", 2);
            // The option is closed before the answer ends.
            position(gw, "DU1", "OPT", "MSFT", "USD", 0);
            gw.send("62|1|");
        }
    });
    let answer = client.all_positions().unwrap();
    assert_eq!(answer.positions.len(), 1);
    assert_eq!(
        answer.left_out,
        ["SAP (STK in EUR)", "VERYLONGNAME (STK in USD)"]
    );
}

/// TWS answers from its memory while its own link to IBKR is down.
#[test]
fn an_answer_with_a_lost_link_is_an_error() {
    let server = |gw: &mut Gateway, req: &[String]| {
        gw.error(-1, 1100, "Connectivity between IBKR and TWS has been lost");
        match req[0].as_str() {
            POSITIONS => {
                position(gw, "DU1", "STK", "AAPL", "USD", 5);
                gw.send("62|1|");
            }
            ACCOUNT_SUMMARY => {
                summary(gw, &req[2], "DU1", &RICH);
                gw.send(&format!("64|1|{}|", req[2]));
            }
            MARKET_DATA => {
                gw.send(&format!("1|6|{}|1|10.0|1|0|", req[2]));
                gw.send(&format!("57|1|{}|", req[2]));
            }
            _ => {}
        }
    };
    assert!(connect(server).0.positions().is_err());
    assert!(connect(server).0.account_summary().is_err());
    assert!(connect(server).0.quote(&aapl()).is_err());
}

/// Send the ticks of one snapshot: "price type value", "string ..." and so on.
fn quote_for(ticks: &'static [&'static str]) -> Result<nanobook_broker::Quote, BrokerError> {
    let (client, _) = connect(move |gw, req| {
        if req[0] == MARKET_DATA {
            for tick in ticks {
                gw.send(&tick.replace("ID", &req[2]));
            }
            gw.send(&format!("57|1|{}|", req[2]));
        }
    });
    client.quote(&aapl())
}

#[test]
fn a_quote_without_a_bid_and_an_ask_is_as_old_as_the_last_trade() {
    // Market closed: only the last price, from 2023.
    let quote = quote_for(&["1|6|ID|4|185.0|100|0|", "46|6|ID|45|1700000000|"]).unwrap();
    assert_eq!(quote.last_cents, 18_500);
    let traded = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    assert_eq!(quote.timestamp, traded);
    assert!(quote.is_stale(3600));

    // The time of the last trade is unknown.
    let quote = quote_for(&["1|6|ID|4|185.0|100|0|"]).unwrap();
    assert!(quote.is_stale(3600));

    // A live bid and ask.
    let quote = quote_for(&[
        "1|6|ID|1|184.9|1|0|",
        "1|6|ID|2|185.1|1|0|",
        "46|6|ID|45|1700000000|",
        "45|6|ID|49|0|",
    ]);
    assert!(!quote.unwrap().is_stale(30));
}

#[test]
fn a_halted_symbol_has_no_quote() {
    let error = quote_for(&["1|6|ID|1|184.9|1|0|", "45|6|ID|49|1|"]).unwrap_err();
    assert!(error.to_string().contains("AAPL is halted"), "{error}");
}

#[test]
fn a_lookup_does_not_mix_finished_orders() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => gw.send("53|1|"),
        EXECUTIONS => {
            gw.execution(CLIENT_ID, 51, "e1.01.01", 100, "twice");
            gw.execution(CLIENT_ID, 52, "e2.01.01", 100, "late-fill");
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => {
            gw.completed_order_with("twice", "Filled", 100, "1");
            gw.completed_order_with("twice", "Cancelled", 0, "2");
            gw.completed_order(52, "late-fill", "Cancelled", 0);
            gw.send("102|");
        }
        _ => {}
    });
    // One was filled, one was cancelled: no single answer is right.
    assert!(client.find_order(&aapl(), "twice").is_err());

    let found = client.find_order(&aapl(), "late-fill").unwrap().unwrap();
    assert_eq!(found.status, OrderState::Filled);
    assert_eq!((found.filled_quantity, found.remaining_quantity), (100, 0));
}

/// IBKR's own number tells two orders with one client order id apart.
#[test]
fn a_lookup_refuses_orders_that_share_a_client_order_id() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            gw.open_order(CLIENT_ID, 61, "DU1", "open", "Submitted");
            gw.open_order(CLIENT_ID + 1, 61, "DU1", "open", "Submitted");
            gw.send("53|1|");
        }
        EXECUTIONS => {
            gw.execution(CLIENT_ID, 62, "f1.01.01", 100, "fills");
            gw.execution(CLIENT_ID, 63, "f2.01.01", 100, "fills");
            gw.execution(CLIENT_ID, 64, "f3.01.01", 100, "fill-and-end");
            gw.execution(CLIENT_ID, 66, "f4.01.01", 40, "one");
            gw.execution(CLIENT_ID, 66, "f5.01.01", 60, "one");
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => {
            gw.completed_order(65, "fill-and-end", "Cancelled", 0);
            gw.send("102|");
        }
        _ => {}
    });
    for shared in ["open", "fills", "fill-and-end"] {
        let error = client.find_order(&aapl(), shared).unwrap_err();
        assert!(error.to_string().contains("2 orders in AAPL"), "{error}");
    }
    let one = client.find_order(&aapl(), "one").unwrap().unwrap();
    assert_eq!(one.filled_quantity, 100);
}

/// The orders of another client prove nothing about ours with the same id, which can
/// still be on its way.
#[test]
fn a_lookup_never_takes_the_order_of_another_client() {
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            gw.open_order(CLIENT_ID + 1, 7, "DU1", "open-elsewhere", "Submitted");
            gw.send("53|1|");
        }
        EXECUTIONS => {
            gw.execution(CLIENT_ID + 1, 8, "E8", 100, "filled-elsewhere");
            gw.execution(CLIENT_ID, 9, "E9", 100, "ours");
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => {
            let perm = perm_id(CLIENT_ID + 1, 8).to_string();
            gw.completed_order_with("filled-elsewhere", "Filled", 100, &perm);
            gw.completed_order(9, "ours", "Filled", 100);
            gw.send("102|");
        }
        _ => {}
    });
    for id in ["open-elsewhere", "filled-elsewhere"] {
        let error = client.find_order(&aapl(), id).unwrap_err().to_string();
        assert!(error.contains("not by client"), "{error}");
    }
    let ours = client.find_order(&aapl(), "ours").unwrap().unwrap();
    assert_eq!(ours.filled_quantity, 100);
}

/// The answer for the client order id "late". The server shows `opened` only
/// after it was asked for the completed orders.
fn find_late(
    executed: fn(&mut Gateway),
    completed: fn(&mut Gateway),
    opened: fn(&mut Gateway),
) -> Result<Option<BrokerOrderStatus>, BrokerError> {
    let mut is_open = false;
    let (client, _) = connect(move |gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            if is_open {
                opened(gw);
            }
            gw.send("53|1|");
        }
        EXECUTIONS => {
            executed(gw);
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => {
            completed(gw);
            gw.send("102|");
            is_open = true;
        }
        _ => {}
    });
    client.find_order(&aapl(), "late")
}

/// An order can reach IBKR after the first look at the open orders.
#[test]
fn a_lookup_sees_an_order_that_opens_in_between() {
    let submitted = |gw: &mut Gateway| gw.open_order(CLIENT_ID, 71, "DU1", "late", "Submitted");
    let found = find_late(|_| {}, |_| {}, submitted).unwrap().unwrap();
    assert_eq!(found.status, OrderState::Submitted);

    // An inactive order is over only when it is not open.
    let inactive = |gw: &mut Gateway| gw.completed_order(71, "late", "Inactive", 0);
    let held = |gw: &mut Gateway| gw.open_order(CLIENT_ID, 71, "DU1", "late", "Inactive");
    let found = find_late(|_| {}, inactive, held).unwrap().unwrap();
    assert_eq!(found.status, OrderState::Held);
    let found = find_late(|_| {}, inactive, |_| {}).unwrap().unwrap();
    assert_eq!(found.status, OrderState::Rejected);

    let own_fill = |gw: &mut Gateway| gw.execution(CLIENT_ID, 71, "f1.01.01", 40, "late");
    let found = find_late(own_fill, |_| {}, submitted).unwrap().unwrap();
    assert_eq!(found.status, OrderState::PartiallyFilled);
    assert_eq!((found.filled_quantity, found.remaining_quantity), (40, 60));
    assert_eq!(found.avg_fill_price_cents, 5_050);
    // IBKR holds an order that filled in part.
    let found = find_late(own_fill, |_| {}, held).unwrap().unwrap();
    assert_eq!(
        (found.status, found.filled_quantity),
        (OrderState::Held, 40)
    );
    // The fill of an earlier order says nothing about the open one.
    let old_fill = |gw: &mut Gateway| gw.execution(CLIENT_ID, 70, "f1.01.01", 40, "late");
    let error = find_late(old_fill, |_| {}, submitted).unwrap_err();
    assert!(error.to_string().contains("2 orders in AAPL"), "{error}");
    // The record of an earlier order does not hide the new one.
    let old_end = |gw: &mut Gateway| gw.completed_order(70, "late", "Cancelled", 0);
    let error = find_late(|_| {}, old_end, submitted).unwrap_err();
    assert!(error.to_string().contains("2 orders in AAPL"), "{error}");
    // Without IBKR's number, a record can belong to any order.
    let unnamed = |gw: &mut Gateway| gw.completed_order_with("late", "Cancelled", 0, "0");
    let error = find_late(old_fill, unnamed, |_| {}).unwrap_err();
    assert!(error.to_string().contains("2 orders in AAPL"), "{error}");
}

/// The answers to a lookup of the order "moving", by the number of the round.
/// The list of open orders is read twice in a round, each time with two requests.
fn find_moving(
    open: fn(&mut Gateway, usize),
    executed: fn(&mut Gateway, usize),
    completed: fn(&mut Gateway, usize),
) -> Result<Option<BrokerOrderStatus>, BrokerError> {
    let (mut lists, mut rounds) = (0, 0);
    let (client, _) = connect(move |gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            open(gw, lists / 2);
            lists += 1;
            gw.send("53|1|");
        }
        EXECUTIONS => {
            executed(gw, rounds);
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => {
            completed(gw, rounds);
            rounds += 1;
            gw.send("102|");
        }
        _ => {}
    });
    client.find_order(&aapl(), "moving")
}

/// IBKR has corrected the fill of 60 to 50, but the report of it comes later.
/// Until then, the executions seem to fill the whole order.
#[test]
fn a_lookup_waits_for_a_correction_that_the_order_shows_already() {
    let uncorrected = |gw: &mut Gateway, _: usize| {
        gw.execution(CLIENT_ID, 71, "f1.01.01", 60, "moving");
        gw.execution(CLIENT_ID, 71, "f2.01.01", 40, "moving");
    };
    let corrected = |gw: &mut Gateway, round: usize| {
        gw.execution(CLIENT_ID, 71, "f1.01.01", 60, "moving");
        gw.execution(CLIENT_ID, 71, "f2.01.01", 40, "moving");
        if round > 0 {
            gw.execution(CLIENT_ID, 71, "f1.01.02", 50, "moving");
        }
    };
    let open = |gw: &mut Gateway, _: usize| {
        gw.open_order(CLIENT_ID, 71, "DU1", "moving", "Submitted");
        gw.status(71, "Submitted", 90, 10);
    };
    let ended = |gw: &mut Gateway, _: usize| gw.completed_order(71, "moving", "Cancelled", 90);

    let found = find_moving(open, corrected, |_, _| {}).unwrap().unwrap();
    assert_eq!(found.status, OrderState::PartiallyFilled);
    assert_eq!((found.filled_quantity, found.remaining_quantity), (90, 10));
    let found = find_moving(|_, _| {}, corrected, ended).unwrap().unwrap();
    assert_eq!(found.status, OrderState::Cancelled);
    assert_eq!((found.filled_quantity, found.remaining_quantity), (90, 10));

    // The correction does not come, so nobody knows the state.
    for (open, ended) in [
        (
            open as fn(&mut Gateway, usize),
            (|_, _| {}) as fn(&mut Gateway, usize),
        ),
        (|_, _| {}, ended),
    ] {
        let error = find_moving(open, uncorrected, ended).unwrap_err();
        assert!(error.to_string().contains("no settled record"), "{error}");
    }
}

/// One read each of the open orders, the executions and the completed orders
/// can miss an order that moves from one to the other.
#[test]
fn a_lookup_follows_an_order_that_moves_while_it_reads() {
    // It ends after the executions were read. The record names all its shares.
    let open_once = |gw: &mut Gateway, look: usize| {
        if look == 0 {
            gw.open_order(CLIENT_ID, 71, "DU1", "moving", "Submitted");
        }
    };
    let fills = |gw: &mut Gateway, round: usize| {
        gw.execution(CLIENT_ID, 71, "f1.01.01", 40, "moving");
        if round > 0 {
            gw.execution(CLIENT_ID, 71, "f2.01.01", 60, "moving");
        }
    };
    let filled = |gw: &mut Gateway, _| gw.completed_order(71, "moving", "Filled", 100);
    for open in [open_once, |_: &mut Gateway, _: usize| {}] {
        let found = find_moving(open, fills, filled).unwrap().unwrap();
        assert_eq!(found.status, OrderState::Filled);
        assert_eq!(found.filled_quantity, 100);
        assert_eq!(found.avg_fill_price_cents, 5_050);
    }
    // Without a record, the last fill still counts.
    let found = find_moving(open_once, fills, |_, _| {}).unwrap().unwrap();
    assert_eq!(found.filled_quantity, 100);
    let found = find_moving(|_, _| {}, fills, |_, _| {}).unwrap().unwrap();
    assert_eq!(found.filled_quantity, 100);

    // The executions never show all the shares, so the price is not known.
    let first = |gw: &mut Gateway, _| gw.execution(CLIENT_ID, 71, "f1.01.01", 40, "moving");
    let found = find_moving(|_, _| {}, first, filled).unwrap().unwrap();
    assert_eq!(
        (found.filled_quantity, found.avg_fill_price_cents),
        (100, 0)
    );

    // It was open, and then no list has it. That is not "no such order".
    let error = find_moving(open_once, |_, _| {}, |_, _| {}).unwrap_err();
    assert!(error.to_string().contains("no settled record"), "{error}");
    assert!(
        find_moving(|_, _| {}, |_, _| {}, |_, _| {})
            .unwrap()
            .is_none()
    );
}

/// An order that was open at the first look ends without a fill and has no
/// record yet. The other order with the same reference is not the answer.
#[test]
fn a_lookup_remembers_an_order_that_is_in_no_list_any_more() {
    let open_once = |gw: &mut Gateway, look: usize| {
        if look == 0 {
            gw.open_order(CLIENT_ID, 72, "DU1", "moving", "Submitted");
        }
    };
    let fills = |gw: &mut Gateway, round: usize| {
        if round > 0 {
            gw.execution(CLIENT_ID, 71, "f1.01.01", 100, "moving");
        }
    };
    let error = find_moving(open_once, fills, |_, _| {}).unwrap_err();
    assert!(error.to_string().contains("2 orders in AAPL"), "{error}");
}

/// Another program can send an option order with the same reference.
#[test]
fn a_lookup_leaves_out_other_kinds_of_contract() {
    fn altered(kind: &str, currency: &str, mut send: impl FnMut(&str, &str)) {
        send(kind, "USD");
        send("STK", currency);
    }
    let (client, _) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            altered("OPT", "EUR", |kind, currency| {
                let mut fields: Vec<String> = OPEN_ORDER.split('|').map(str::to_string).collect();
                (fields[3], fields[4]) = ("AAPL".into(), kind.into());
                fields[10] = currency.into();
                fields[23] = "open".into();
                gw.send(&fields.join("|"));
            });
            gw.send("53|1|");
        }
        EXECUTIONS => {
            altered("OPT", "EUR", |kind, currency| {
                gw.send(&format!(
                    "11|-1|51|1|AAPL|{kind}||0.0|||ISLAND|{currency}|AAPL|NMS|e{kind}.1.01|\
                     20260102  12:04:56|DU1|ISLAND|BOT|40|50.5|9|{CLIENT_ID}|0|40|50.5|fill||||2|"
                ));
            });
            gw.send(&format!("55|1|{}|", req[2]));
        }
        COMPLETED_ORDERS => {
            altered("OPT", "EUR", |kind, currency| {
                let mut fields: Vec<String> =
                    COMPLETED_ORDER.split('|').map(str::to_string).collect();
                fields[3] = kind.into();
                fields[9] = currency.into();
                fields[22] = "end".into();
                gw.send(&fields.join("|"));
            });
            gw.send("102|");
        }
        _ => {}
    });
    for reference in ["open", "fill", "end"] {
        let found = client.find_order(&aapl(), reference).unwrap();
        assert!(found.is_none(), "{reference}: {found:?}");
    }
}

/// A kill reads the list once and then cancels every order in it.
#[test]
fn a_listed_order_is_cancelled_without_a_new_list() {
    let (client, log) = connect(|gw, req| match req[0].as_str() {
        ALL_OPEN_ORDERS => {
            for id in [50, 51, 52] {
                gw.open_order(CLIENT_ID, id, "DU1", "", "Submitted");
            }
            gw.open_order(CLIENT_ID, 60, "DU2", "", "Submitted");
            gw.open_order(CLIENT_ID + 1, 61, "DU1", "", "Submitted");
            gw.send("53|1|");
        }
        CANCEL => gw.status(req[2].parse().unwrap(), "Cancelled", 0, 100),
        _ => {}
    });
    let client = client.restricted_to("DU1");
    for order in client.open_orders().unwrap() {
        client.cancel_order(order.id.0 as i32).unwrap();
    }
    assert_eq!((count(&log, CANCEL), count(&log, ALL_OPEN_ORDERS)), (3, 2));
    for foreign in [60, 61] {
        assert!(client.cancel_order(foreign).is_err());
    }
    // The list of one account says nothing about another one.
    let client = client.restricted_to("DU2");
    assert!(client.cancel_order(50).is_err());
    assert_eq!(count(&log, CANCEL), 3);
}

#[test]
fn an_order_without_a_quantity_or_a_price_is_not_sent() {
    let (client, log) = connect(|_, _| {});
    let mut order = limit_order("empty");
    order.quantity = 0;
    assert!(matches!(
        client.submit_order(&order),
        Err(BrokerError::Order(_))
    ));
    for order_type in [
        BrokerOrderType::Limit(nanobook::Price(0)),
        BrokerOrderType::Stop(nanobook::Price(-1)),
        BrokerOrderType::StopLimit {
            stop: nanobook::Price(100),
            limit: nanobook::Price(0),
        },
    ] {
        let mut order = limit_order("free");
        order.order_type = order_type;
        assert!(matches!(
            client.submit_order(&order),
            Err(BrokerError::Order(_))
        ));
    }
    assert_eq!(count(&log, PLACE), 0);
}

#[test]
fn an_error_of_the_library_does_not_show_the_account() {
    let (client, _) = connect(|gw, req| {
        if req[0] == ALL_OPEN_ORDERS {
            gw.open_order_with(CLIENT_ID, 50, "DU1", "mine", "Submitted", "DU1234567");
            gw.send("53|1|");
        }
    });
    let error = client.all_open_orders().unwrap_err().to_string();
    assert!(error.contains("<account>"), "{error}");
    assert!(!error.contains("DU1234567"), "{error}");
}

#[test]
fn a_failed_reconnect_is_a_lost_connection() {
    let (client, _, port) = connect_times(2, |_, _| {});
    drop(client);
    let mut broker = IbkrBroker::new("127.0.0.1", port, CLIENT_ID);
    broker.connect().unwrap();
    assert!(broker.is_connected());
    // The server takes no third connection.
    assert!(broker.reconnect().is_err());
    assert!(!broker.is_connected());
}
