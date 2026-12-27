//! nanobook-rebalancer: Portfolio rebalancer bridging nanobook to Interactive Brokers.
//!
//! Reads target weights from a JSON file, connects to IBKR for live positions
//! and prices, computes the diff, and executes limit orders with risk checks
//! and an audit trail.

#![forbid(unsafe_code)]

pub mod audit;
pub mod broker;
pub mod clock_skew;
pub mod config;
pub mod diff;
pub mod error;
pub mod execution;
pub mod kill;
pub mod observability;
pub mod pid_file;
mod process;
#[cfg(test)]
mod random_orders;
#[cfg(test)]
#[path = "../../broker/src/random_tape.rs"]
mod random_tape;
pub mod reconcile;
pub mod recovery;
pub mod risk;
pub mod target;
#[cfg(test)]
#[path = "../../broker/src/test_port.rs"]
mod test_port;
mod timestamp;
pub mod validator;
