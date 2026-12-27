//! A running process that can be signalled without hitting another one.

use crate::error::{Error, Result};

/// One running process.
///
/// A process id is no identity: when a process ends, the system can give its id
/// to another program. On Linux this holds a handle that stays with the process,
/// so a signal reaches that process or nobody. Other systems, and Linux before
/// 5.3 or in a sandbox that forbids it, have no such handle. There [`is_pinned`](Self::is_pinned) is false, and
/// the caller must check right before a signal that the id still names the same
/// process.
#[derive(Debug)]
pub(crate) struct Process {
    pid: u32,
    #[cfg(target_os = "linux")]
    handle: Option<std::os::fd::OwnedFd>,
}

fn does_not_exist(pid: u32) -> Error {
    Error::Aborted(format!("Process {pid} does not exist"))
}

/// True when this system has no handles at all: a kernel before 5.3, or a
/// sandbox that refuses the call. Any other failure, such as too many open
/// files, is one of this moment. It must not give up the handle in silence.
#[cfg(target_os = "linux")]
fn has_no_handles(error: rustix::io::Errno) -> bool {
    use rustix::io::Errno;

    matches!(error, Errno::NOSYS | Errno::PERM)
}

impl Process {
    /// Find the process that has the id `pid` now.
    ///
    /// # Errors
    ///
    /// Returns an error when no process has this id, and when the system has
    /// handles but cannot give one now.
    #[cfg(target_os = "linux")]
    pub(crate) fn open(pid: u32) -> Result<Self> {
        use rustix::io::Errno;
        use rustix::process::{Pid, PidfdFlags, pidfd_open};

        let raw = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| does_not_exist(pid))?;
        match pidfd_open(raw, PidfdFlags::empty()) {
            Ok(handle) => Ok(Self {
                pid,
                handle: Some(handle),
            }),
            Err(Errno::SRCH) => Err(does_not_exist(pid)),
            Err(error) if has_no_handles(error) => Self::unpinned(pid),
            Err(error) => Err(Error::Aborted(format!(
                "Cannot open process {pid} to signal it safely: {error}. \
                 Nothing was sent to it. Try again, or stop it by hand"
            ))),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn open(pid: u32) -> Result<Self> {
        Self::unpinned(pid)
    }

    /// Name a process by its id only.
    #[cfg(unix)]
    pub(crate) fn unpinned(pid: u32) -> Result<Self> {
        use nix::{errno::Errno, sys::signal, unistd::Pid};

        if signal::kill(Pid::from_raw(pid as i32), None) == Err(Errno::ESRCH) {
            return Err(does_not_exist(pid));
        }
        Ok(Self {
            pid,
            #[cfg(target_os = "linux")]
            handle: None,
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn unpinned(pid: u32) -> Result<Self> {
        Ok(Self { pid })
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// True when a signal cannot reach another process.
    pub(crate) fn is_pinned(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.handle.is_some();
        #[cfg(not(target_os = "linux"))]
        return false;
    }

    /// Ask the process to end (SIGTERM).
    ///
    /// # Errors
    ///
    /// Returns an error when the process is gone, when this user may not signal
    /// it, and always on Windows.
    #[cfg(unix)]
    pub(crate) fn terminate(&self) -> Result<()> {
        use nix::{errno::Errno, sys::signal::Signal};

        tracing::info!("Sending SIGTERM to process {}", self.pid);
        self.signal(Signal::SIGTERM).map_err(|error| match error {
            Errno::ESRCH => does_not_exist(self.pid),
            Errno::EPERM => Error::Aborted(format!(
                "Permission denied to send signal to process {}",
                self.pid
            )),
            _ => Error::Aborted(format!(
                "Failed to send SIGTERM to process {}: {error}",
                self.pid
            )),
        })
    }

    /// Windows has no SIGTERM. A console event or TerminateProcess would be the
    /// way, but neither is implemented. Half of an emergency stop is worse than
    /// none, so this says what to do by hand. See docs/operations/kill-switch.md.
    #[cfg(not(unix))]
    pub(crate) fn terminate(&self) -> Result<()> {
        let pid = self.pid;
        Err(Error::Aborted(format!(
            "Kill switch is not supported on Windows: the rebalancer stops the \
             runner with SIGTERM, which Windows has no equivalent for. Stop \
             process {pid} manually (`taskkill /PID {pid} /F`) and then cancel \
             any open orders in your broker's interface — this command has \
             cancelled nothing."
        )))
    }

    /// End the process by force (SIGKILL). A process that is gone is no error.
    #[cfg(all(unix, feature = "guaranteed_kill_switch"))]
    pub(crate) fn kill(&self) -> Result<()> {
        use nix::{errno::Errno, sys::signal::Signal};

        match self.signal(Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => Err(Error::Aborted(format!(
                "Failed to force process {} to stop: {error}",
                self.pid
            ))),
        }
    }

    #[cfg(all(not(unix), feature = "guaranteed_kill_switch"))]
    pub(crate) fn kill(&self) -> Result<()> {
        Err(Error::Aborted(format!(
            "Kill switch is not supported on Windows: stop process {} by hand",
            self.pid
        )))
    }

    #[cfg(unix)]
    fn signal(&self, signal: nix::sys::signal::Signal) -> nix::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(handle) = &self.handle {
            let named = rustix::process::Signal::from_named_raw(signal as i32)
                .ok_or(nix::errno::Errno::EINVAL)?;
            return rustix::process::pidfd_send_signal(handle, named)
                .map_err(|error| nix::errno::Errno::from_raw(error.raw_os_error()));
        }
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(self.pid as i32), signal)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// Some systems have no handles. The test below covers them.
    #[test]
    fn a_handle_stays_with_a_process_that_ended() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let process = Process::open(child.id()).unwrap();
        let has_handles = process.is_pinned();
        child.kill().unwrap();
        child.wait().unwrap();
        if !has_handles {
            println!("skipped: this system has no process handles");
            return;
        }

        // Whoever has the id now, the handle still means the child.
        let other = Process {
            pid: std::process::id(),
            handle: process.handle,
        };
        let error = other.terminate().unwrap_err();
        assert!(error.to_string().contains("does not exist"), "{error}");
        #[cfg(feature = "guaranteed_kill_switch")]
        other.kill().unwrap();
    }

    #[test]
    fn only_a_system_without_handles_goes_by_the_id() {
        use rustix::io::Errno;

        assert!(has_no_handles(Errno::NOSYS));
        assert!(has_no_handles(Errno::PERM));
        for error in [Errno::MFILE, Errno::NFILE, Errno::NOMEM, Errno::NODEV] {
            assert!(!has_no_handles(error), "{error}");
        }
    }

    #[test]
    fn a_process_without_a_handle_gets_the_signal_by_its_id() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let process = Process::unpinned(child.id()).unwrap();
        assert!(!process.is_pinned());
        process.terminate().unwrap();
        assert!(!child.wait().unwrap().success());
        assert!(Process::unpinned(999_999_999).is_err());
        assert!(Process::open(0).is_err());
    }
}
