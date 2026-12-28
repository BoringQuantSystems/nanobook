//! CLI entry point for the nanobook rebalancer.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process;

use clap::{Parser, Subcommand};

use nanobook_broker::Broker;
use nanobook_broker::ibkr::IbkrBroker;
use nanobook_rebalancer::config::{Config, redacted_id};
use nanobook_rebalancer::error::Error;
use nanobook_rebalancer::execution::{self, RunOptions};
use nanobook_rebalancer::kill::DanglingOrder;
use nanobook_rebalancer::pid_file::{DEFAULT_PID_FILE, PidFileGuard};
use nanobook_rebalancer::recovery;
use nanobook_rebalancer::settle;
use nanobook_rebalancer::target::TargetSpec;
use nanobook_rebalancer::validator;

#[derive(Parser)]
#[command(name = "rebalancer")]
#[command(about = "Portfolio rebalancer: nanobook → Interactive Brokers")]
#[command(version)]
#[command(after_help = "Exit codes: 0 success. 1 general error. 2 risk check failed. 3 aborted.")]
struct Cli {
    /// Path to config.toml
    #[arg(long, default_value = "config.toml")]
    config: PathBuf,

    /// Skip startup validation checks. Intended for tests and emergency diagnostics, not production.
    #[arg(long)]
    skip_validation: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Compute diff, confirm, and execute rebalance orders
    Run {
        /// Path to target.json
        target: PathBuf,

        /// Show plan without executing
        #[arg(long)]
        dry_run: bool,

        /// Skip confirmation prompt (for automation/cron)
        #[arg(long)]
        force: bool,

        /// Enable cron mode with idempotency checks (for automation)
        ///
        /// In cron mode, the rebalancer writes a sequence number to the audit log
        /// for each rebalance window. If the same window is already complete,
        /// subsequent runs are rejected to prevent double-firing. This is designed
        /// for automated cron jobs that may run multiple times for the same target.
        #[arg(long)]
        cron_mode: bool,
    },

    /// Show current IBKR positions
    Positions,

    /// Check IBKR connection
    Status,

    /// Compare actual positions vs target
    Reconcile {
        /// Path to target.json
        target: PathBuf,
    },

    /// Send SIGTERM to running runner and verify no dangling orders
    Kill {
        /// Override kill phase-1 timeout in seconds
        #[arg(long)]
        timeout_secs: Option<u64>,
    },

    /// Recover from a crash using audit log
    Recover {
        /// Path to target.json (required for resume)
        target: PathBuf,

        /// Show recovery plan without executing
        #[arg(long)]
        dry_run: bool,
    },

    /// Declare that orders without a known end are over
    ///
    /// Use it when `recover` cannot tell how an order ended. First look in the
    /// broker's own interface: an order that is live there, or that can still
    /// arrive, is not over. The command asks about each order and logs the answer.
    Settle,
}

fn main() {
    if let Err(e) = nanobook_rebalancer::observability::init_tracing("logs") {
        eprintln!("Error initializing tracing: {e}");
        process::exit(1);
    }

    let cli = Cli::parse();

    let config = match Config::load(&cli.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error loading config: {e}");
            process::exit(1);
        }
    };

    if validator::should_run_startup_validation(cli.skip_validation) {
        let validation_result = std::fs::read_to_string(&cli.config)
            .map(|contents| {
                let issues =
                    validator::validate_static_with_source(&config, &cli.config, &contents);
                if issues.is_empty() {
                    Ok(())
                } else {
                    Err(Error::Config(validator::format_validation_issues(&issues)))
                }
            })
            .unwrap_or_else(|_| validator::validate_static_or_error(&config));
        if let Err(e) = validation_result {
            eprintln!("{e}");
            process::exit(1);
        }
    }

    let result = match cli.command {
        Command::Run {
            target,
            dry_run,
            force,
            cron_mode,
        } => {
            let spec = match TargetSpec::load(&target) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Error loading target: {e}");
                    process::exit(1);
                }
            };
            let opts = RunOptions {
                dry_run,
                force,
                target_file: target.display().to_string(),
                cron_mode,
            };
            execution::run(&config, &spec, &opts)
        }
        Command::Positions => execution::show_positions(&config),
        Command::Status => execution::check_status(&config),
        Command::Reconcile { target } => {
            let spec = match TargetSpec::load(&target) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Error loading target: {e}");
                    process::exit(1);
                }
            };
            execution::run_reconcile(&config, &spec)
        }
        Command::Kill { timeout_secs } => {
            nanobook_rebalancer::kill::run_kill_with_timeout(&config, timeout_secs)
        }
        Command::Recover { target, dry_run } => {
            let spec = match TargetSpec::load(&target) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Error loading target: {e}");
                    process::exit(1);
                }
            };

            // A live rebalancer still changes the state, and the gateway
            // refuses a second connection with its client id.
            let _guard = only_program(&config);

            // Try to connect to broker for state comparison
            let mut broker = IbkrBroker::new(
                &config.connection.host,
                config.connection.port,
                config.connection.client_id,
            )
            .restricted_to(&config.account.id);
            let broker_ref = match broker.connect() {
                Ok(()) => {
                    println!("Connected to IBKR for broker state comparison.");
                    Some(&broker as &dyn Broker)
                }
                Err(e) => {
                    eprintln!("Warning: Failed to connect to IBKR: {e}");
                    eprintln!("Proceeding with recovery without broker state comparison.");
                    None
                }
            };

            recovery::run_recover(&config, &spec, dry_run, broker_ref)
        }
        Command::Settle => {
            // A live rebalancer adds orders to the log.
            let _guard = only_program(&config);
            println!(
                "Look in the broker's own interface first. An order is over when it is filled, \
                 cancelled or refused there, or when it is not there and can no longer arrive."
            );
            let ask = &mut |order: &DanglingOrder| {
                dialoguer::Confirm::new()
                    .with_prompt(format!(
                        "Account {}: {order}. Is this order over?",
                        redacted_id(&config.account)
                    ))
                    .default(false)
                    .interact()
                    .map_err(|e| Error::Aborted(format!("confirmation prompt failed: {e}")))
            };
            std::env::current_dir()
                .map_err(Error::from)
                .and_then(|workdir| settle::settle_orders(&config, &workdir, ask))
        }
    };

    if let Err(e) = result {
        match &e {
            Error::RiskFailed(msg) => {
                eprintln!("\nAborted: {msg}");
            }
            Error::Aborted(msg) => {
                eprintln!("{msg}");
            }
            _ => {
                eprintln!("Error: {e}");
            }
        }
        process::exit(nanobook_rebalancer::error::exit_code(&e));
    }
}

/// Hold the PID file, or end the program when another rebalancer holds it.
fn only_program(config: &Config) -> PidFileGuard {
    PidFileGuard::create_for(DEFAULT_PID_FILE.into(), config).unwrap_or_else(|e| {
        eprintln!("Error: {e}");
        process::exit(nanobook_rebalancer::error::exit_code(&e));
    })
}
