//! Lookups while the orders move at the gateway.
//!
//! [`World`] knows the truth about a few orders: ours and those of another
//! account, another API client and an option, with order numbers and references
//! that repeat. Between two requests an order can arrive, fill, wait or end. Its
//! completed record comes late, and so does the report of a corrected fill. Every
//! answer of the client must have been true at some moment of the lookup.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use nanobook_broker::ibkr::client::IbkrClient;
use nanobook_broker::types::{BrokerOrderStatus, OrderState};

use super::random_tape::{Tape, play_all};
use super::{
    ALL_OPEN_ORDERS, CANCEL, CLIENT_ID, COMPLETED_ORDER, COMPLETED_ORDERS, EXECUTIONS, Gateway,
    OPEN_ORDER, aapl, connect,
};

const TOTAL: u32 = 100;
const REFERENCES: [&str; 2] = ["first", "second"];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Life {
    /// On its way to IBKR.
    Sent,
    Working,
    Held,
    Filled,
    Cancelled,
    Refused,
}

#[derive(Debug, Clone, Copy)]
struct Fill {
    shares: u32,
    /// The list of executions shows this number until the correction arrives.
    reported: u32,
    revision: u32,
}

/// The state of an order at one moment.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Moment {
    life: Life,
    filled: u32,
    /// The shares in the list of executions.
    reported: u32,
    is_recorded: bool,
}

#[derive(Debug)]
struct TrueOrder {
    perm: i32,
    client: i32,
    id: i32,
    account: &'static str,
    kind: &'static str,
    symbol: &'static str,
    reference: &'static str,
    life: Life,
    /// Its states since the lookup began.
    recent: Vec<Moment>,
    fills: Vec<Fill>,
    /// The list of completed orders shows it.
    is_recorded: bool,
}

impl TrueOrder {
    fn filled(&self) -> u32 {
        self.fills.iter().map(|fill| fill.shares).sum()
    }

    fn moment(&self) -> Moment {
        Moment {
            life: self.life,
            filled: self.filled(),
            reported: self.fills.iter().map(|fill| fill.reported).sum(),
            is_recorded: self.is_recorded,
        }
    }

    /// It moved during the lookup, or a correction is still on its way.
    fn is_unsettled(&self) -> bool {
        let now = self.moment();
        self.recent.len() > 1 || now.filled != now.reported
    }

    fn is_open(&self) -> bool {
        matches!(self.life, Life::Working | Life::Held)
    }

    /// Our account, and a US stock. The reference decides the rest.
    fn is_ours(&self) -> bool {
        self.account == "DU1" && self.kind == "STK"
    }

    fn is_own(&self) -> bool {
        self.account == "DU1" && self.client == CLIENT_ID
    }

    /// True when some list of the gateway shows it.
    fn is_visible(&self) -> bool {
        self.is_open() || self.is_recorded || !self.fills.is_empty()
    }
}

#[derive(Default)]
struct World {
    tape: Tape,
    orders: Vec<TrueOrder>,
    /// The first request of a lookup sees the orders as the test does.
    is_first_request: bool,
    moves: usize,
    cancels: Vec<i32>,
    story: String,
}

impl World {
    /// Order numbers are new in each sequence, because the client remembers them.
    fn new(mut tape: Tape, first_id: i32) -> Self {
        let mut orders: Vec<TrueOrder> = Vec::new();
        for n in 0..1 + tape.below(4) as i32 {
            let client = CLIENT_ID + i32::from(tape.one_in(4));
            // Two clients can use the same number.
            let free = |id| !orders.iter().any(|o| (o.client, o.id) == (client, id));
            let id = (first_id..).find(|id| free(*id)).unwrap();
            // The first order is one that a lookup can find.
            let mut pick = |usual, other| {
                if tape.one_in(4) && n > 0 {
                    other
                } else {
                    usual
                }
            };
            orders.push(TrueOrder {
                perm: first_id + n,
                client,
                id,
                account: pick("DU1", "DU2"),
                kind: pick("STK", "OPT"),
                symbol: pick("AAPL", "MSFT"),
                reference: REFERENCES[tape.below(2)],
                life: Life::Sent,
                recent: Vec::new(),
                fills: Vec::new(),
                is_recorded: false,
            });
        }
        let mut world = Self {
            tape,
            orders,
            ..Self::default()
        };
        for _ in 0..world.tape.below(24) {
            world.step();
        }
        world
    }

    fn tell(&mut self, text: &str) {
        let _ = writeln!(self.story, "  {text}");
    }

    /// One order takes one step.
    fn step(&mut self) {
        // The first order has the longest story.
        let index = match self.tape.one_in(2) {
            true => self.tape.below(self.orders.len()),
            false => 0,
        };
        let choice = self.tape.below(8);
        // Small fills too, so that an order has several of them.
        let most = [TOTAL, 20, 40, 60][self.tape.below(4)];
        let shares = 1 + self.tape.below(most as usize) as u32;
        // With an old number, the executions can seem to fill the whole order.
        let is_full = self.tape.one_in(2);
        let order = &mut self.orders[index];
        let now = order.moment();
        let shares = if is_full && now.filled < now.reported && now.reported < TOTAL {
            TOTAL - now.reported
        } else {
            shares
        };
        match (order.life, choice) {
            (Life::Sent, 0) => order.life = Life::Refused,
            (Life::Sent, _) => order.life = Life::Working,
            (Life::Working | Life::Held, 0) => order.life = Life::Cancelled,
            (Life::Working, 1) => order.life = Life::Held,
            (Life::Held, 1) => order.life = Life::Working,
            (Life::Held, 2) => order.life = Life::Refused,
            // IBKR corrects the last fill. The new report comes later.
            (Life::Working | Life::Held, 3) if !order.fills.is_empty() => {
                let free = TOTAL - order.filled();
                let fill = order.fills.last_mut().unwrap();
                // One share stays open, so the correction does not end the order.
                fill.shares = shares.min(fill.shares + free - 1);
            }
            (_, 4) if order.moment().filled != order.moment().reported => {
                for fill in &mut order.fills {
                    if fill.reported != fill.shares {
                        fill.reported = fill.shares;
                        fill.revision += 1;
                    }
                }
            }
            (Life::Working | Life::Held, _) => {
                order.life = Life::Working;
                let shares = shares.min(TOTAL - order.filled());
                order.fills.push(Fill {
                    shares,
                    reported: shares,
                    revision: 1,
                });
                if order.filled() == TOTAL {
                    order.life = Life::Filled;
                }
            }
            _ if order.is_recorded => return,
            _ => order.is_recorded = true,
        }
        order.recent.push(order.moment());
        self.moves += 1;
        let text = format!("{:?}", self.orders[index]);
        self.tell(&text);
    }

    fn move_on(&mut self) {
        // The client looks up to five times. The world is calm after a while.
        let is_first = std::mem::take(&mut self.is_first_request);
        if !is_first && self.moves < 12 && self.tape.one_in(3) {
            for _ in 0..1 + self.tape.below(3) {
                self.step();
            }
        }
    }

    fn answer(&mut self, gateway: &mut Gateway, request: &[String]) {
        self.move_on();
        self.tell(&format!("request {}", request[0]));
        match request[0].as_str() {
            ALL_OPEN_ORDERS => {
                for order in self.orders.iter().filter(|o| o.is_open()) {
                    send_open(gateway, order);
                }
                gateway.send("53|1|");
            }
            EXECUTIONS => {
                for order in &self.orders {
                    for (n, fill) in order.fills.iter().enumerate() {
                        send_fill(gateway, order, n, *fill);
                    }
                }
                gateway.send(&format!("55|1|{}|", request[2]));
            }
            COMPLETED_ORDERS => {
                for order in self.orders.iter().filter(|o| o.is_recorded) {
                    send_record(gateway, order);
                }
                gateway.send("102|");
            }
            CANCEL => {
                let id: i32 = request[2].parse().unwrap();
                self.cancels.push(id);
                let mut own = self.orders.iter_mut();
                let open = own.find(|o| o.client == CLIENT_ID && o.id == id && o.is_open());
                if let Some(order) = open {
                    order.life = Life::Cancelled;
                    let filled = order.filled();
                    gateway.status(id, "Cancelled", filled, TOTAL - filled);
                } else {
                    gateway.error(id, 10147, "OrderId that needs to be cancelled is not found");
                }
            }
            _ => {}
        }
    }
}

fn send_open(gateway: &mut Gateway, order: &TrueOrder) {
    let status = match order.life {
        Life::Held => "Inactive",
        _ => "Submitted",
    };
    let mut fields: Vec<String> = OPEN_ORDER.split('|').map(str::to_string).collect();
    fields[1] = order.id.to_string();
    (fields[3], fields[4]) = (order.symbol.into(), order.kind.into());
    fields[20] = order.account.into();
    fields[23] = order.reference.into();
    fields[24] = order.client.to_string();
    fields[25] = order.perm.to_string();
    fields[94] = status.into();
    gateway.send(&fields.join("|"));
    let (id, perm, client, filled) = (order.id, order.perm, order.client, order.filled());
    let price = if filled > 0 { "50.5" } else { "0" };
    gateway.send(&format!(
        "3|{id}|{status}|{filled}|{}|{price}|{perm}|0|{price}|{client}||0|",
        TOTAL - filled
    ));
}

fn send_fill(gateway: &mut Gateway, order: &TrueOrder, n: usize, fill: Fill) {
    let TrueOrder {
        perm,
        client,
        id,
        account,
        kind,
        symbol,
        reference,
        ..
    } = order;
    let (shares, revision) = (fill.reported, fill.revision);
    gateway.send(&format!(
        "11|-1|{id}|1|{symbol}|{kind}||0.0|||ISLAND|USD|{symbol}|NMS|p{perm}f{n}.1.{revision:02}|\
         20260102  12:04:56|{account}|ISLAND|BOT|{shares}|50.5|{perm}|{client}|0|{shares}|50.5|\
         {reference}||||2|"
    ));
}

fn send_record(gateway: &mut Gateway, order: &TrueOrder) {
    let mut fields: Vec<String> = COMPLETED_ORDER.split('|').map(str::to_string).collect();
    (fields[2], fields[3]) = (order.symbol.into(), order.kind.into());
    fields[19] = order.account.into();
    fields[22] = order.reference.into();
    fields[23] = order.perm.to_string();
    fields[77] = match order.life {
        Life::Filled => "Filled",
        Life::Refused => "Inactive",
        _ => "Cancelled",
    }
    .into();
    fields[87] = order.filled().to_string();
    gateway.send(&fields.join("|"));
}

/// An order that the lookup is about, as it was before the lookup.
struct Seen {
    perm: i32,
    was_visible: bool,
}

fn check_lookup(
    world: &World,
    before: &[Seen],
    found: &Result<Option<BrokerOrderStatus>, String>,
) -> Result<(), &'static str> {
    let now = |seen: &Seen| world.orders.iter().find(|o| o.perm == seen.perm).unwrap();
    match found {
        Ok(None) if before.iter().any(|seen| seen.was_visible) => {
            Err("an order that some list shows is found")
        }
        Ok(None) => Ok(()),
        Ok(Some(found)) => {
            if before.iter().filter(|seen| seen.was_visible).count() > 1 {
                return Err("one answer never describes two orders");
            }
            let filled = found.filled_quantity;
            let is_price_right = [0, 5_050].contains(&found.avg_fill_price_cents)
                && (filled > 0 || found.avg_fill_price_cents == 0);
            // The order of another client is no answer. IBKR does not name the client
            // in a completed record, so only one without a fill can look like ours.
            let can_be_ours = |seen: &&Seen| {
                let order = now(seen);
                order.client == CLIENT_ID || (order.is_recorded && order.fills.is_empty())
            };
            let fits = |seen: &&Seen| {
                let moments = &now(seen).recent;
                // Until the correction arrives, IBKR shows the old number of a
                // fill. The record of a finished order has the right one.
                let is_uncorrected = |other: &Moment| {
                    !other.is_recorded
                        && other.reported != other.filled
                        && filled == u64::from(other.reported)
                };
                moments.iter().enumerate().any(|(index, moment)| {
                    let is_life_right = match found.status {
                        OrderState::Filled => moment.life == Life::Filled,
                        OrderState::Held => moment.life == Life::Held,
                        OrderState::Submitted => moment.life == Life::Working && filled == 0,
                        OrderState::PartiallyFilled => moment.life == Life::Working && filled > 0,
                        // Its size is not known without a record.
                        OrderState::Cancelled => {
                            matches!(moment.life, Life::Filled | Life::Cancelled | Life::Refused)
                        }
                        OrderState::Rejected => moment.life == Life::Refused,
                        OrderState::Pending => false,
                    };
                    // The client reads the executions before the last list of
                    // open orders. So only for an open order, an old number can
                    // be from an earlier moment. It counts when it is higher.
                    let is_old_number_right = if found.is_live() {
                        filled < u64::from(TOTAL)
                            && filled >= u64::from(moment.filled)
                            && moments[..=index].iter().any(is_uncorrected)
                    } else {
                        found.status == OrderState::Cancelled && is_uncorrected(moment)
                    };
                    is_life_right && (filled == u64::from(moment.filled) || is_old_number_right)
                })
            };
            if !is_price_right {
                return Err("the answer has the price of the fills");
            }
            if before.iter().filter(can_be_ours).filter(fits).count() == 0 {
                return Err("the answer fits an order");
            }
            Ok(())
        }
        Err(error) if error.contains("orders in AAPL") => {
            // Before, now, or at any moment of the lookup.
            let is_visible = |seen: &&Seen| {
                let order = now(seen);
                let was_open = |m: &Moment| matches!(m.life, Life::Held | Life::Working);
                seen.was_visible || order.is_visible() || order.recent.iter().any(was_open)
            };
            if before.iter().filter(is_visible).count() < 2 {
                return Err("one order alone is never ambiguous");
            }
            Ok(())
        }
        Err(error) if error.contains("not by client") => {
            let was_seen = |seen: &Seen| {
                let order = now(seen);
                let was_open = |m: &Moment| matches!(m.life, Life::Held | Life::Working);
                order.client != CLIENT_ID
                    && (!order.fills.is_empty() || order.recent.iter().any(was_open))
            };
            match before.iter().any(was_seen) {
                true => Ok(()),
                false => Err("only the order of another client is refused for its client"),
            }
        }
        Err(error)
            if error.contains("no settled record")
                && before.iter().any(|seen| now(seen).is_unsettled()) =>
        {
            Ok(())
        }
        Err(_) => Err("a lookup of a quiet order has an answer, and no other error exists"),
    }
}

fn play(client: &IbkrClient, shared: &Mutex<World>) -> Result<(), String> {
    let (reference, before) = {
        let mut world = shared.lock().unwrap();
        world.tell("lookup");
        world.is_first_request = true;
        world.moves = 0;
        let reference = match world.tape.one_in(4) {
            true => REFERENCES[world.tape.below(2)],
            false => world.orders[0].reference,
        };
        let wanted = |o: &&TrueOrder| o.is_ours() && o.symbol == "AAPL" && o.reference == reference;
        for order in &mut world.orders {
            order.recent = vec![order.moment()];
        }
        let before: Vec<Seen> = world
            .orders
            .iter()
            .filter(wanted)
            .map(|o| Seen {
                perm: o.perm,
                was_visible: o.is_visible(),
            })
            .collect();
        (reference, before)
    };
    let found = client
        .find_order(&aapl(), reference)
        .map_err(|error| error.to_string());
    let mut world = shared.lock().unwrap();
    let text = format!("{reference}: {found:?}");
    world.tell(&text);
    let rule = check_lookup(&world, &before, &found);
    let story = world.story.clone();
    drop(world);
    rule.map_err(|rule| format!("{rule}\n{story}"))?;

    // The list of our open orders, and then a cancel of any number.
    let was_open = |shared: &Mutex<World>| -> Vec<i32> {
        let world = shared.lock().unwrap();
        let own = world.orders.iter().filter(|o| o.is_own() && o.is_open());
        own.map(|o| o.id).collect()
    };
    let first = was_open(shared);
    let listed = client.open_orders().map_err(|e| e.to_string())?;
    let listed: Vec<i32> = listed.iter().map(|order| order.id.0 as i32).collect();
    let last = was_open(shared);
    let mut world = shared.lock().unwrap();
    let text = format!("open before {first:?}, listed {listed:?}, open after {last:?}");
    world.tell(&text);
    let is_own = |id: &i32| world.orders.iter().any(|o| o.is_own() && o.id == *id);
    if first
        .iter()
        .any(|id| last.contains(id) && !listed.contains(id))
        || !listed.iter().all(is_own)
    {
        return Err(format!(
            "the list has every open order of this client\n{}",
            world.story
        ));
    }
    let count = world.orders.len();
    let pick = world.tape.below(count);
    let id = world.orders[pick].id;
    drop(world);
    let result = client.cancel_order(id).map_err(|error| error.to_string());
    let mut world = shared.lock().unwrap();
    let text = format!("cancel {id}: {result:?}");
    world.tell(&text);
    let own = world.orders.iter().find(|o| o.is_own() && o.id == id);
    let is_live = own.is_some_and(TrueOrder::is_open);
    if own.is_none() && !world.cancels.is_empty() {
        return Err(format!("only an own order is cancelled\n{}", world.story));
    }
    if result.is_ok() && (is_live || own.is_none()) {
        return Err(format!(
            "a confirmed cancel ends the order\n{}",
            world.story
        ));
    }
    Ok(())
}

/// Every request waits for the gateway, so many clients play side by side.
const WORKERS: u8 = 32;

#[test]
fn a_lookup_agrees_with_the_truth_while_the_orders_move() {
    std::thread::scope(|scope| {
        for worker in 0..WORKERS {
            scope.spawn(move || play_as(worker));
        }
    });
}

fn play_as(worker: u8) {
    let shared: Arc<Mutex<World>> = Arc::default();
    let server = Arc::clone(&shared);
    let (client, _) = connect(move |gateway, request| {
        server.lock().unwrap().answer(gateway, request);
    });
    let client = client.restricted_to("DU1");
    let next_id = AtomicI32::new(1_000);
    play_all(worker, 4, 250, |tape| {
        let first_id = next_id.fetch_add(10, Ordering::Relaxed);
        *shared.lock().unwrap() = World::new(std::mem::take(tape), first_id);
        play(&client, &shared)
    });
}
