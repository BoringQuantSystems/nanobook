//! PID file management for the kill switch.
//!
//! The PID file stores the process ID of a running rebalancer instance.
//! This allows the --kill subcommand to locate and signal the running process.
//!
//! # PID File Format
//!
//! The PID file is a plain text file containing a single integer: the process ID
//! of the running rebalancer. For example:
//!
//! ```text
//! 12345
//! ```
//!
//! `<pid file>.scope` is next to it. It says which account, gateway, client id
//! and audit log that rebalancer uses:
//!
//! ```text
//! {"account":"DU1234567","host":"127.0.0.1","port":4002,"client_id":100,"audit_log":"/work/logs/audit.jsonl"}
//! ```
//!
//! `--kill` has a configuration of its own. It compares the two, because it
//! looks for orders only where its own configuration points.
//!
//! # Life of the two files
//!
//! - Start: refuse when a program that crashed left files that do not have the
//!   scope of this program. Else write the scope to the disk, then the PID.
//! - End: remove the PID, then the scope. The scope stays while the audit log has
//!   an order without a known end, or cannot be read.
//! - A crash at any step leaves nothing, the scope, or both files. Each file that
//!   is left says that the orders of that program need a look.
//! - A `--kill` that has checked those orders at the broker removes the PID, and the
//!   scope under the same condition.
//!
//! # Default Location
//!
//! By default, the PID file is located at `rebalancer.pid` in the working directory.
//! This can be customized by changing the `DEFAULT_PID_FILE` constant.
//!
//! # Lifecycle
//!
//! The PID file should be:
//! 1. Written when the rebalancer starts (before any orders are submitted)
//! 2. Removed when the rebalancer exits cleanly (after all orders are filled/cancelled)
//! 3. Used by the --kill subcommand to locate and signal the running process
//!
//! # Cleanup
//!
//! The guard holds an exclusive lock on `<pid file>.lock` for its lifetime.
//! A second start that uses the same path fails while the lock is held. A
//! crash releases the lock. The next start then replaces the stale PID file.
//!
//! A start takes the lock and names itself in the PID file under a second lock,
//! `<pid file>.start.lock`. `--kill` looks at both under that same lock. So it
//! never takes the name that a crash left behind for the name of a new runner.
//!
//! `--kill` takes the lock of the rebalancer that is gone and holds it until it
//! is done. `<pid file>.kill.lock` lets one `--kill` work at a time.

use crate::config::{Config, shortened};
use crate::error::{Error, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Longest wait for the lock of a start.
const START_WAIT: Duration = Duration::from_secs(5);

/// Default PID file path.
pub const DEFAULT_PID_FILE: &str = "rebalancer.pid";

/// Where a program looks for orders: the parts of its configuration that a kill
/// must share with the rebalancer that it stops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Scope {
    account: String,
    host: String,
    port: u16,
    client_id: i32,
    audit_log: String,
}

impl Scope {
    /// The scope of `config` for a program that uses the PID file `pid_path`.
    /// A relative audit log is in the directory of that file.
    pub(crate) fn new(config: &Config, pid_path: &Path) -> Result<Self> {
        let workdir = std::path::absolute(pid_path).map_err(Error::Audit)?;
        let workdir = workdir.parent().unwrap_or(&workdir);
        let audit_log = crate::execution::resolve_audit_path(config, workdir)?;
        // Two paths must never have the same text here.
        let audit_log = audit_log.into_os_string().into_string().map_err(|path| {
            Error::Config(format!(
                "the path of the audit log, {}, must be valid UTF-8. Use another directory",
                path.display()
            ))
        })?;
        Ok(Self {
            account: config.account.id.clone(),
            host: config.connection.host.clone(),
            port: config.connection.port,
            client_id: config.connection.client_id,
            audit_log,
        })
    }

    pub(crate) fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|error| Error::Audit(error.into()))
    }
}

impl Scope {
    /// The scope in words, for a reader who works with `own`. Two accounts can
    /// end in the same characters, and no more of them is shown.
    pub(crate) fn told_apart_from(&self, own: &Self) -> String {
        let text = self.to_string();
        if self != own && text == own.to_string() {
            format!("{text}, where the account is another one that ends in the same characters")
        } else {
            text
        }
    }
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "account {}, client id {} at {}:{}, audit log {}",
            shortened(&self.account),
            self.client_id,
            self.host,
            self.port,
            self.audit_log
        )
    }
}

pub(crate) fn scope_path(pid_path: &Path) -> PathBuf {
    with_suffix(pid_path, ".scope")
}

/// Say which scope the program in the PID file has. The text is on the disk before
/// the file has its name, so a power cut leaves no empty file.
///
/// The caller holds the run lock and [`lock_start`], or no other program runs.
pub(crate) fn write_scope(pid_path: &Path, scope: &Scope) -> Result<()> {
    use std::io::Write;

    let path = scope_path(pid_path);
    let tmp = with_suffix(&path, ".tmp");
    let text = scope.to_json()?;
    let write = || {
        // An old file keeps its permissions, so it goes first.
        remove_if_there(&tmp)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        // The account number is in here, as in the audit log.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)?;
        // Without this, a power cut can take the new name of the file away.
        crate::audit::sync_directory_of(&path)
    };
    write().map_err(|error| {
        let _ = fs::remove_file(&tmp);
        Error::Audit(error)
    })
}

/// What must come before a person removes the files. They hold back a start that
/// does not know the log of the earlier run.
pub(crate) const LOOK_FIRST: &str = "Start nothing yet. In the broker's own interface, cancel \
    what is open, and make sure that each order of the earlier rebalancer is over. One that was \
    sent just before its end can still arrive";

/// Refuse a start while the files that a program left say another scope, or none
/// that can be read. Its orders can be live, and nothing else names it.
///
/// `scope` is the one of the program that starts. `Ok(true)`: that program itself
/// left them.
fn refuse_foreign_leftovers(pid_path: &Path, scope: Option<&Scope>) -> Result<bool> {
    let had = match (scope, read_scope(pid_path)) {
        (Some(own), Some(left)) if left == *own => return Ok(true),
        (Some(own), Some(left)) => left.told_apart_from(own),
        (None, Some(left)) => left.to_string(),
        // A program without a scope takes over the PID file of another one.
        (None, None) if !scope_path(pid_path).exists() => return Ok(false),
        (_, None) if !has_leftovers(pid_path) => return Ok(false),
        (_, None) => {
            // No configuration can match, so only a look at the broker helps.
            let pid = pid_path.display();
            return Err(Error::Aborted(format!(
                "An earlier rebalancer left {pid} or {pid}.scope in this directory, but \
                 {pid}.scope is missing or cannot be read. So its account and its audit log are \
                 not known, and its orders can still be open. {LOOK_FIRST}, then remove {pid} and \
                 {pid}.scope"
            )));
        }
    };
    let pid = pid_path.display();
    Err(Error::Aborted(format!(
        "The last rebalancer in this directory crashed, was stopped by force, or ended with an \
         order that has no known end. It had {had}. That is not the configuration of this \
         command, and its orders can still be open. Run `rebalancer recover` or `rebalancer settle` with the configuration file of that \
         rebalancer. Without that file: {LOOK_FIRST}, then remove {pid} and {pid}.scope"
    )))
}

/// The scope of the program in the PID file. `None`: that program did not say it.
pub(crate) fn read_scope(pid_path: &Path) -> Option<Scope> {
    let text = fs::read_to_string(scope_path(pid_path)).ok()?;
    serde_json::from_str(&text).ok()
}

/// True when a rebalancer that ended left its PID or its scope: it crashed or
/// was stopped by force.
pub(crate) fn has_leftovers(pid_path: &Path) -> bool {
    pid_path.exists() || scope_path(pid_path).exists()
}

/// Remove what a rebalancer left when it crashed or was stopped by force. The
/// caller holds the run lock.
#[cfg_attr(not(feature = "guaranteed_kill_switch"), allow(dead_code))]
pub(crate) fn remove_leftovers(pid_path: &Path, _nobody_runs: &HeldLock) -> std::io::Result<()> {
    remove_files(pid_path, read_scope(pid_path).as_ref())
}

/// Remove the PID, then the scope. The scope stays while the log that it names has
/// an order without a known end, or cannot be read.
fn remove_files(pid_path: &Path, scope: Option<&Scope>) -> std::io::Result<()> {
    let has_open_end = scope.is_some_and(|scope| {
        crate::settle::orders_without_an_end(Path::new(&scope.audit_log), &scope.account)
            .map_or(true, |orders| !orders.is_empty())
    });
    // The PID goes first: a kill that still finds it can read the scope too.
    remove_if_there(pid_path)?;
    if has_open_end {
        return Ok(());
    }
    remove_if_there(&scope_path(pid_path))
}

fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Write the current process ID to a PID file.
///
/// The PID goes to `<path>.tmp` first and is renamed over `path`, so a reader
/// (`--kill`, which does not take the lock) never sees an empty or partial file.
///
/// On Windows, a file that is replaced can be missing for a moment. An existing
/// file is therefore written over in place there, with one write.
///
/// # Errors
///
/// Returns an error if the file cannot be written or if the PID cannot be obtained.
pub fn write_pid_file(path: &Path) -> Result<()> {
    let pid = std::process::id();
    #[cfg(windows)]
    if path.exists() {
        return retry_while_replaced(false, || overwrite_in_place(path, pid)).map_err(Error::Audit);
    }
    let tmp = with_suffix(path, ".tmp");
    fs::write(&tmp, format!("{pid:<10}")).map_err(Error::Audit)?;
    if let Err(error) = retry_while_replaced(false, || fs::rename(&tmp, path)) {
        let _ = fs::remove_file(&tmp);
        return Err(Error::Audit(error));
    }
    Ok(())
}

/// Write `pid` over the content of an existing file.
///
/// The file is never empty or missing. The text has the same length for every
/// PID, so one write replaces the whole of it.
#[cfg_attr(not(windows), allow(dead_code))]
fn overwrite_in_place(path: &Path, pid: u32) -> std::io::Result<()> {
    use std::io::Write;

    let text = format!("{pid:<10}");
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.set_len(text.len() as u64)
}

/// Run `action`, and repeat it for a short time while Windows replaces the file.
///
/// At the moment another process replaces a file, Windows denies access to it
/// or says that it does not exist. `may_be_missing` is for readers: they also
/// repeat a missing file, but for less time, because it can really be missing.
/// Other systems replace a file in one step, so there the first answer counts.
fn retry_while_replaced<T>(
    may_be_missing: bool,
    mut action: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    const DENIED_TRIES: u32 = 100;
    const MISSING_TRIES: u32 = 40;
    const PAUSE: Duration = Duration::from_millis(5);
    let (mut denied, mut missing) = (1, 1);
    loop {
        match action() {
            Err(error)
                if cfg!(windows)
                    && error.kind() == std::io::ErrorKind::PermissionDenied
                    && denied < DENIED_TRIES =>
            {
                denied += 1;
            }
            Err(error)
                if cfg!(windows)
                    && may_be_missing
                    && error.kind() == std::io::ErrorKind::NotFound
                    && missing < MISSING_TRIES =>
            {
                missing += 1;
            }
            result => return result,
        }
        std::thread::sleep(PAUSE);
    }
}

/// Read the PID from a PID file.
///
/// # Errors
///
/// Returns an error if the file does not exist, cannot be read, or does not contain a valid PID.
pub fn read_pid_file(path: &Path) -> Result<u32> {
    let contents = retry_while_replaced(true, || fs::read_to_string(path)).map_err(Error::Audit)?;
    let pid: u32 = contents
        .trim()
        .parse()
        .map_err(|_| Error::Aborted(format!("Invalid PID in file: {}", contents)))?;
    // Signals read 0 and negative numbers as a group of processes.
    if pid == 0 || i32::try_from(pid).is_err() {
        return Err(Error::Aborted(format!("Invalid PID in file: {contents}")));
    }
    Ok(pid)
}

/// Check if a PID file exists.
pub fn pid_file_exists(path: &Path) -> bool {
    path.exists()
}

/// Remove the PID file.
///
/// # Errors
///
/// Returns an error if the file cannot be removed.
pub fn remove_pid_file(path: &Path) -> Result<()> {
    fs::remove_file(path).map_err(Error::Audit)?;
    Ok(())
}

/// The lock file that guards `pid_path`: the same path with `.lock` appended.
///
/// The lock sits on a separate file because a Windows lock also blocks reads,
/// and `--kill` must read the PID file while the rebalancer runs.
pub fn lock_path(pid_path: &Path) -> PathBuf {
    with_suffix(pid_path, ".lock")
}

fn kill_lock_path(pid_path: &Path) -> PathBuf {
    with_suffix(pid_path, ".kill.lock")
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Wait for the lock that makes a start one step for `--kill`.
///
/// Its owner holds it for a moment only: to take the run lock and write the PID
/// file, or to look at both. An owner that hangs must not stop `--kill` for
/// ever, so the wait ends with an error.
fn lock_start(path: &Path) -> Result<HeldLock> {
    let lock_path = with_suffix(path, ".start.lock");
    let lock = open_to_lock(&lock_path)?;
    let started = Instant::now();
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return Ok(HeldLock { lock }),
            Err(error) if !is_contended(&error) => return Err(Error::Audit(error)),
            Err(_) if started.elapsed() >= START_WAIT => {
                return Err(Error::Aborted(format!(
                    "Another rebalancer or kill command holds {} for more than {} s. It hangs \
                     while it starts. Find that process and stop it by hand",
                    lock_path.display(),
                    START_WAIT.as_secs()
                )));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Take the lock that lets one `--kill` at a time work on the rebalancer of `path`.
///
/// A kill takes the lock of the rebalancer that it stopped, so that no other
/// one starts. It does not name itself in the PID file. Without this lock, a
/// second kill would take the name in there, which can be from before a crash,
/// for the name of a live rebalancer.
pub(crate) fn lock_kill(path: &Path) -> Result<HeldLock> {
    let lock = open_to_lock(&kill_lock_path(path))?;
    match lock.try_lock_exclusive() {
        Ok(()) => Ok(HeldLock { lock }),
        Err(error) if is_contended(&error) => Err(Error::Aborted(
            "Another kill command works in this directory. This one did nothing. Wait for the \
             result of the other one, or stop it and run the kill again"
                .into(),
        )),
        Err(error) => Err(Error::Audit(error)),
    }
}

/// Write a PID file, hold the lock on its `.lock` file, and remove the PID file on drop.
#[derive(Debug)]
pub struct PidFileGuard {
    path: PathBuf,
    lock: Option<File>,
    scope: Option<Scope>,
}

impl PidFileGuard {
    /// Lock `<path>.lock`, then write `path` with the current process id. For
    /// `--kill`, both are one step.
    ///
    /// The lock stays held until drop. A second guard for the same path
    /// fails. Drop removes the PID file before it releases the lock. The
    /// empty lock file stays on disk.
    ///
    /// Nothing says which account this program uses. So a `--kill` that stops it
    /// cannot report success, and `create` fails when `<path>.scope` is there. A program that sends orders uses
    /// [`PidFileGuard::create_for`].
    pub fn create(path: PathBuf) -> Result<Self> {
        Self::create_with(path, None)
    }

    /// As [`PidFileGuard::create`], for a program that works with `config`.
    ///
    /// `<path>.scope` then says which account, gateway, client id and audit log
    /// the program uses. A `--kill` with another configuration stops it, and
    /// reports that it did not check the orders of this program.
    ///
    /// Drop removes that file too. It stays while the audit log has an order
    /// without a known end.
    ///
    /// # Errors
    ///
    /// Also when a program with another configuration left its files here, or when
    /// they do not say its configuration.
    pub fn create_for(path: PathBuf, config: &Config) -> Result<Self> {
        let scope = Scope::new(config, &path)?;
        Self::create_with(path, Some(&scope))
    }

    fn create_with(path: PathBuf, scope: Option<&Scope>) -> Result<Self> {
        let _start = lock_start(&path)?;
        // A kill must not need a new file: the disk can be full by then.
        drop(open_to_lock(&kill_lock_path(&path))?);
        let lock = open_to_lock(&lock_path(&path))?;
        if let Err(error) = lock.try_lock_exclusive() {
            return Err(lock_error(error, &path));
        }
        let crashed = refuse_foreign_leftovers(&path, scope)?;
        let written = scope.map_or(Ok(()), |scope| write_scope(&path, scope));
        if let Err(error) = written.and_then(|()| write_pid_file(&path)) {
            // Nothing was sent. Only the scope of a crash has to stay.
            if scope.is_some() && !crashed {
                let _ = fs::remove_file(scope_path(&path));
            }
            return Err(error);
        }
        Ok(Self {
            path,
            lock: Some(lock),
            scope: scope.cloned(),
        })
    }
}

/// A lock on a lock file, until drop.
///
/// While the one on `<pid file>.lock` exists, no rebalancer can start in this
/// directory.
#[derive(Debug)]
pub(crate) struct HeldLock {
    lock: File,
}

/// Who has the lock on `<path>.lock`.
#[derive(Debug)]
pub(crate) enum RunState {
    /// No rebalancer runs. While the lock exists, none can start.
    Free(HeldLock),
    /// A live rebalancer has the lock. It cannot be another `--kill`: the
    /// caller holds the lock of [`lock_kill`].
    Held {
        /// The process that the rebalancer named in the PID file. An error when
        /// it cannot be read: the rebalancer removes the file just before it
        /// releases the lock.
        pid: Result<u32>,
    },
}

/// Take the run lock, or read which rebalancer has it. Call [`lock_kill`] first.
///
/// The operating system releases the lock when its process ends, also after a
/// crash. The lock therefore tells whether the process in the PID file is still
/// a rebalancer. The PID alone does not: the system can reuse it.
pub(crate) fn run_state(path: &Path) -> Result<RunState> {
    let _start = lock_start(path)?;
    let lock = open_to_lock(&lock_path(path))?;
    match lock.try_lock_exclusive() {
        Ok(()) => Ok(RunState::Free(HeldLock { lock })),
        Err(error) if is_contended(&error) => Ok(RunState::Held {
            pid: read_pid_file(path),
        }),
        Err(error) => Err(Error::Audit(error)),
    }
}

fn open_to_lock(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(Error::Audit)
}

/// Unix reports a held lock as WouldBlock; Windows as ERROR_LOCK_VIOLATION (33).
fn is_contended(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// The error `PidFileGuard::create` returns when locking `<path>.lock` fails:
/// a held lock is `Aborted`, any other failure is `Audit`.
fn lock_error(error: std::io::Error, path: &Path) -> Error {
    if is_contended(&error) {
        Error::Aborted(format!(
            "PID file {} is in use by another rebalancer",
            path.display()
        ))
    } else {
        Error::Audit(error)
    }
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        if self.lock.is_none() {
            return;
        }
        if let Err(error) = remove_files(&self.path, self.scope.as_ref()) {
            tracing::warn!(
                path = %self.path.display(),
                error = %error,
                "failed to remove PID file"
            );
        }
        if let Some(lock) = self.lock.take() {
            release(&lock);
        }
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        release(&self.lock);
    }
}

/// Release the lock now. Closing the file is not enough while a child process
/// that is just starting holds a copy of it.
fn release(lock: &File) {
    if let Err(error) = FileExt::unlock(lock) {
        tracing::warn!(%error, "failed to release the lock file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    /// A child process that starts at the same moment can hold a copy of the lock
    /// file for a short time. `try_clone` makes the same kind of copy.
    #[test]
    #[cfg(unix)]
    fn a_dropped_lock_is_free_although_a_copy_of_its_file_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");

        let guard = PidFileGuard::create(path.clone()).unwrap();
        let _copy = guard.lock.as_ref().unwrap().try_clone().unwrap();
        drop(guard);
        let RunState::Free(lock) = run_state(&path).unwrap() else {
            panic!("the lock is free");
        };

        let _copy = lock.lock.try_clone().unwrap();
        drop(lock);
        assert!(matches!(run_state(&path).unwrap(), RunState::Free(_)));
    }

    /// After a crash the PID file names a process that ended, and its id can
    /// belong to another program. A new rebalancer has the lock a moment before
    /// it writes its own name. Nobody may read the old name in between.
    #[test]
    fn a_start_and_a_look_at_the_runner_do_not_overlap() {
        const OLD: &str = "2147483647";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        fs::write(&path, OLD).unwrap();

        // The start is halfway: it has the lock, and the old name is there.
        let start = lock_start(&path).unwrap();
        let run = open_to_lock(&lock_path(&path)).unwrap();
        run.try_lock_exclusive().unwrap();
        let look = {
            let path = path.clone();
            std::thread::spawn(move || run_state(&path).unwrap())
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!look.is_finished(), "a look waits for the start");
        write_pid_file(&path).unwrap();
        drop(start);
        let RunState::Held { pid } = look.join().unwrap() else {
            panic!("the lock is held");
        };
        assert_eq!(pid.unwrap(), std::process::id());
        release(&run);

        // A start waits for a look.
        fs::write(&path, OLD).unwrap();
        let look = lock_start(&path).unwrap();
        let start = {
            let path = path.clone();
            std::thread::spawn(move || PidFileGuard::create(path).unwrap())
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!start.is_finished(), "a start waits for the look");
        assert_eq!(fs::read_to_string(&path).unwrap(), OLD);
        drop(look);
        let _runner = start.join().unwrap();
        let state = run_state(&path).unwrap();
        assert!(matches!(state, RunState::Held { pid: Ok(pid) } if pid == std::process::id()));
    }

    /// A process that is frozen in its start must not block a kill for ever, and
    /// the old PID must not be used.
    #[test]
    fn a_start_that_hangs_is_an_error_after_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        fs::write(&path, "2147483647").unwrap();
        let _hangs = lock_start(&path).unwrap();
        let started = Instant::now();
        for error in [
            run_state(&path).unwrap_err(),
            PidFileGuard::create(path.clone()).unwrap_err(),
        ] {
            assert!(matches!(error, Error::Aborted(_)), "{error:?}");
            assert!(
                error.to_string().contains("hangs while it starts"),
                "{error}"
            );
        }
        assert!(started.elapsed() >= 2 * START_WAIT);
        assert!(started.elapsed() < 4 * START_WAIT);
    }

    #[test]
    fn test_write_and_read_pid_file() {
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path();

        write_pid_file(path).unwrap();
        assert!(pid_file_exists(path));

        let pid = read_pid_file(path).unwrap();
        assert_eq!(pid, std::process::id());
    }

    #[test]
    fn a_guard_with_a_configuration_names_its_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example");
        let config = Config::load(&example).unwrap();
        let guard = PidFileGuard::create_for(path.clone(), &config).unwrap();
        assert_eq!(read_pid_file(&path).unwrap(), std::process::id());
        let named = read_scope(&path).unwrap();
        assert_eq!(named, Scope::new(&config, &path).unwrap());
        let workdir = dir.path().canonicalize().unwrap();
        assert!(Path::new(&named.audit_log).starts_with(workdir));
        // The log of the run is made after this. Its scope stays the same.
        fs::create_dir_all(Path::new(&named.audit_log).parent().unwrap()).unwrap();
        fs::write(&named.audit_log, "").unwrap();
        assert_eq!(named, Scope::new(&config, &path).unwrap());
        assert!(!named.to_string().contains(&config.account.id));
        drop(guard);
        assert_eq!(read_scope(&path), None);

        // A start that cannot say its scope is no start. It leaves no file.
        let blocked = with_suffix(&scope_path(&path), ".tmp");
        fs::create_dir(&blocked).unwrap();
        assert!(PidFileGuard::create_for(path.clone(), &config).is_err());
        assert!(!has_leftovers(&path));
        fs::remove_dir(&blocked).unwrap();
        // The same for one that cannot write its PID.
        fs::create_dir(with_suffix(&path, ".tmp")).unwrap();
        assert!(PidFileGuard::create_for(path.clone(), &config).is_err());
        assert!(!has_leftovers(&path));
        // After a crash of this program, its scope stays.
        write_scope(&path, &named).unwrap();
        assert!(PidFileGuard::create_for(path.clone(), &config).is_err());
        assert_eq!(read_scope(&path), Some(named));
    }

    /// Nothing else says that the orders of a crashed program need a look.
    #[test]
    fn a_start_never_takes_over_the_files_of_another_crashed_program() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example");
        let config = Config::load(&example).unwrap();
        let own = Scope::new(&config, &path).unwrap();
        let mut other = config.clone();
        other.connection.client_id += 1;
        let of_other = Scope::new(&other, &path).unwrap();
        let whole = serde_json::to_string(&own).unwrap();
        let half = &whole[..whole.len() / 2];
        let left_by_other = serde_json::to_string(&of_other).unwrap();
        // The text of the scope file. `None`: no such file.
        for (text, said) in [
            (Some(left_by_other.as_str()), of_other.to_string()),
            (Some(""), "cannot be read".into()),
            (Some(half), "cannot be read".into()),
            (None, "cannot be read".into()),
        ] {
            for has_pid in [true, false] {
                if text.is_none() && !has_pid {
                    continue;
                }
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(scope_path(&path));
                if has_pid {
                    fs::write(&path, "2147483647").unwrap();
                }
                if let Some(text) = text {
                    fs::write(scope_path(&path), text).unwrap();
                }
                let error = PidFileGuard::create_for(path.clone(), &config).unwrap_err();
                assert!(error.to_string().contains(&said), "{error}");
                // The advice can work: no configuration matches an unknown one.
                let known = text == Some(left_by_other.as_str());
                assert_eq!(error.to_string().contains("rebalancer recover"), known);
                assert!(error.to_string().contains("then remove"), "{error}");
                assert_eq!(path.exists(), has_pid);
                let left = fs::read_to_string(scope_path(&path)).ok();
                assert_eq!(left.as_deref(), text);
                // A program that names no scope refuses the one of another.
                if text.is_some() {
                    assert!(PidFileGuard::create(path.clone()).is_err());
                    assert_eq!(fs::read_to_string(scope_path(&path)).ok().as_deref(), text);
                }
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn only_the_owner_reads_the_scope() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example");
        let config = Config::load(&example).unwrap();
        // A crash left the temporary file, and another program opened it up.
        let old = with_suffix(&scope_path(&path), ".tmp");
        fs::write(&old, "old").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o666)).unwrap();
        let _guard = PidFileGuard::create_for(path.clone(), &config).unwrap();
        let mode = fs::metadata(scope_path(&path))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(read_scope(&path).is_some());
    }

    /// The scope is written before the directories of the log are made.
    #[test]
    fn the_scope_is_the_same_before_and_after_the_log_is_made() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example");
        let mut config = Config::load(&example).unwrap();
        for logs in ["logs", "new/logs", "new/../logs", "./new/../new/./logs"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("rebalancer.pid");
            config.logging.dir = logs.into();
            let before = Scope::new(&config, &path).unwrap();
            let log = crate::execution::resolve_audit_path(&config, dir.path()).unwrap();
            drop(crate::audit::AuditLog::open_in(&log, dir.path()).unwrap());
            assert_eq!(Scope::new(&config, &path).unwrap(), before, "{logs}");
            assert!(Path::new(&before.audit_log).exists(), "{logs}");
        }
    }

    /// Lossy text would give both directories one name.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_path_that_is_no_text_is_refused() {
        use std::os::unix::ffi::OsStrExt;

        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example");
        let config = Config::load(&example).unwrap();
        let dir = tempfile::tempdir().unwrap();
        for name in [b"run-\xfe", b"run-\xff"] {
            let workdir = dir.path().join(std::ffi::OsStr::from_bytes(name));
            fs::create_dir(&workdir).unwrap();
            let error = PidFileGuard::create_for(workdir.join("rebalancer.pid"), &config);
            assert!(error.unwrap_err().to_string().contains("UTF-8"));
            assert!(!has_leftovers(&workdir.join("rebalancer.pid")));
        }
    }

    /// A program can end, or start again after a crash and end, without a look at
    /// its orders.
    #[test]
    fn the_scope_stays_until_the_log_has_each_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example");
        let config = Config::load(&example).unwrap();
        let own = Scope::new(&config, &path).unwrap();
        let log = Path::new(&own.audit_log);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let sent = format!(
            r#"{{"ts":"2026-12-28T10:00:00Z","event":"order_sending","account":"{}","symbol":"AAPL","client_order_id":"nb-1","action":"BUY","shares":5,"limit":10.0}}"#,
            config.account.id
        ) + "\n";
        for text in [sent.as_str(), "this line cannot be read\n"] {
            fs::write(log, text).unwrap();
            drop(PidFileGuard::create_for(path.clone(), &config).unwrap());
            assert!(!path.exists());
            assert_eq!(read_scope(&path).as_ref(), Some(&own), "{text}");
            let mut other = config.clone();
            other.connection.client_id += 1;
            assert!(PidFileGuard::create_for(path.clone(), &other).is_err());
        }
        fs::write(log, "").unwrap();
        drop(PidFileGuard::create_for(path.clone(), &config).unwrap());
        assert!(!has_leftovers(&path));
    }

    #[test]
    fn two_accounts_with_the_same_end_are_told_apart() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.toml.example");
        let mut config = Config::load(&example).unwrap();
        let path = std::env::temp_dir().join("rebalancer.pid");
        config.account.id = "DU1114567".into();
        let one = Scope::new(&config, &path).unwrap();
        config.account.id = "DU2224567".into();
        let two = Scope::new(&config, &path).unwrap();
        let text = one.told_apart_from(&two);
        assert!(text.contains("another one that ends in the same"), "{text}");
        assert!(!text.contains("DU1114567"), "{text}");
        assert_eq!(one.told_apart_from(&one), one.to_string());
    }

    #[test]
    fn test_pid_file_exists() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("test.pid");

        assert!(!pid_file_exists(&path));
        write_pid_file(&path).unwrap();
        assert!(pid_file_exists(&path));
    }

    #[test]
    fn test_remove_pid_file() {
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path();

        write_pid_file(path).unwrap();
        assert!(pid_file_exists(path));

        remove_pid_file(path).unwrap();
        assert!(!pid_file_exists(path));
    }

    #[test]
    fn test_read_invalid_pid_file() {
        let temp_file = NamedTempFile::new().unwrap();
        let path = temp_file.path();

        fs::write(path, "not-a-number").unwrap();
        let result = read_pid_file(path);
        assert!(result.is_err());
    }

    #[test]
    fn a_pid_that_addresses_a_group_of_processes_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("test.pid");
        for pid in ["0", "-1", "2147483648", "4294967295"] {
            fs::write(&pid_path, pid).unwrap();
            assert!(
                matches!(read_pid_file(&pid_path), Err(Error::Aborted(_))),
                "{pid}"
            );
        }
        fs::write(&pid_path, "2147483647").unwrap();
        assert_eq!(read_pid_file(&pid_path).unwrap(), 2_147_483_647);
    }

    #[test]
    fn an_old_pid_is_written_over_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        for old in ["", "7", "12345", "2147483647", "2147483647 and more"] {
            fs::write(&path, old).unwrap();
            overwrite_in_place(&path, 42).unwrap();
            assert_eq!(read_pid_file(&path).unwrap(), 42, "{old}");
        }
        fs::remove_file(&path).unwrap();
        assert!(overwrite_in_place(&path, 42).is_err());
    }

    #[test]
    fn a_reader_never_sees_an_empty_pid_file_while_it_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        write_pid_file(&path).unwrap();

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut reads = 0_u32;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    // Every read must hold the whole PID.
                    assert_eq!(read_pid_file(&path).unwrap(), std::process::id());
                    reads += 1;
                }
                reads
            })
        };
        for _ in 0..100_000 {
            write_pid_file(&path).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
        assert!(!path.with_extension("pid.tmp").exists());
    }

    #[test]
    fn a_file_that_is_missing_for_a_moment_is_read_again_on_windows() {
        use std::io::ErrorKind::{NotFound, PermissionDenied};
        let run = |may_be_missing, failures: &[std::io::ErrorKind]| {
            let mut answers = failures.iter();
            retry_while_replaced(may_be_missing, || {
                answers.next().map_or(Ok(7), |kind| Err((*kind).into()))
            })
        };
        assert_eq!(run(true, &[]).unwrap(), 7);
        let replaced = run(true, &[PermissionDenied, NotFound, PermissionDenied]);
        if cfg!(windows) {
            assert_eq!(replaced.unwrap(), 7);
        } else {
            assert_eq!(replaced.unwrap_err().kind(), PermissionDenied);
        }
        // A writer never waits for a missing file, and a reader not for long.
        assert_eq!(run(false, &[NotFound]).unwrap_err().kind(), NotFound);
        assert_eq!(run(true, &[NotFound; 50]).unwrap_err().kind(), NotFound);
    }

    /// Kills and reaps the holder process even when an assertion fails.
    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_second_guard_cannot_replace_a_live_pid_file() {
        if std::env::var_os("NANOBOOK_PID_HOLDER").is_some() {
            let path = PathBuf::from(std::env::var("NANOBOOK_PID_PATH").unwrap());
            let guard = PidFileGuard::create(path.clone()).unwrap();
            fs::write(path.with_extension("ready"), b"1").unwrap();
            std::thread::sleep(Duration::from_secs(30));
            drop(guard);
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rebalancer.pid");
        let child = KillOnDrop(
            std::process::Command::new(std::env::current_exe().unwrap())
                .arg("pid_file::tests::a_second_guard_cannot_replace_a_live_pid_file")
                .arg("--exact")
                .env("NANOBOOK_PID_HOLDER", "1")
                .env("NANOBOOK_PID_PATH", &path)
                .spawn()
                .unwrap(),
        );
        let ready = path.with_extension("ready");
        let started = Instant::now();
        while !ready.exists() {
            if started.elapsed() > Duration::from_secs(10) {
                panic!("holder did not lock the PID file");
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // --kill reads the PID file while the holder runs.
        assert_eq!(read_pid_file(&path).unwrap(), child.0.id());
        let error = PidFileGuard::create(path.clone()).unwrap_err();
        assert!(
            error.to_string().contains("in use by another rebalancer"),
            "{error}"
        );
        // Kill and reap the holder; a failed assertion above does the same on drop.
        drop(child);
        // Windows may release a killed process's lock a moment after the process exits.
        let started = Instant::now();
        let guard = loop {
            match PidFileGuard::create(path.clone()) {
                Ok(guard) => break guard,
                Err(_) if started.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(error) => panic!("lock not released after the holder exited: {error}"),
            }
        };
        assert_eq!(read_pid_file(&path).unwrap(), std::process::id());
        drop(guard);
        assert!(!pid_file_exists(&path));
    }

    #[test]
    fn lock_error_maps_a_held_lock_to_aborted_and_any_other_failure_to_audit() {
        use std::io::{Error as IoError, ErrorKind};

        let path = Path::new("run/rebalancer.pid");

        // A held lock: the kind alone, and the platform's own contention error.
        for held in [
            IoError::from(ErrorKind::WouldBlock),
            fs2::lock_contended_error(),
        ] {
            match lock_error(held, path) {
                Error::Aborted(message) => assert_eq!(
                    message,
                    "PID file run/rebalancer.pid is in use by another rebalancer"
                ),
                other => panic!("expected Aborted, got {other:?}"),
            }
        }

        // Any other failure keeps its io error.
        for kind in [ErrorKind::PermissionDenied, ErrorKind::Other] {
            match lock_error(IoError::from(kind), path) {
                Error::Audit(error) => assert_eq!(error.kind(), kind),
                other => panic!("expected Audit({kind:?}), got {other:?}"),
            }
        }
    }
}
