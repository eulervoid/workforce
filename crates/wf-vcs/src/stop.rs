//! Stopping a git that one thread waits for from another.

use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, MutexGuard};

/// Kills the git started with its [`Stoppable`], and what that git runs, once it is dropped. A
/// thread that waits for git cannot be interrupted, and a runtime that shuts down waits for its
/// blocking threads, so a git that never ends would keep the whole process from ending.
#[derive(Debug)]
pub struct StopOnDrop(Stoppable);

/// What a git is started with so that it can be stopped. The default one never is.
#[derive(Clone, Debug, Default)]
pub struct Stoppable(Arc<Mutex<Progress>>);

#[derive(Debug, Default)]
enum Progress {
    #[default]
    NotStarted,
    /// Git leads a process group of its own, which has its process id.
    Running {
        group: libc::pid_t,
    },
    Ended,
    /// Stopped, perhaps before it started: it does not start any more.
    Stopped,
}

impl StopOnDrop {
    /// The two sides: dropping the first stops the git started with the second.
    pub fn new() -> (Self, Stoppable) {
        let stoppable = Stoppable::default();
        (Self(stoppable.clone()), stoppable)
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let mut progress = self.0.lock();
        if let Progress::Running { group } = *progress {
            // SAFETY: only sends a signal, to the group of a child that was not noted as ended.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        *progress = Progress::Stopped;
    }
}

impl Stoppable {
    /// Starts `command` in a process group of its own, unless it was stopped already.
    pub(crate) fn start(&self, command: &mut Command) -> std::io::Result<Child> {
        let mut progress = self.lock();
        if let Progress::Stopped = *progress {
            return Err(std::io::Error::other("stopped before it started"));
        }
        let child = command.process_group(0).spawn()?;
        *progress = Progress::Running {
            group: child.id() as libc::pid_t,
        };
        Ok(child)
    }

    /// Notes that git was waited for, so that its process id, which another process may get, is
    /// not signalled any more.
    pub fn ended(&self) {
        *self.lock() = Progress::Ended;
    }

    fn lock(&self) -> MutexGuard<'_, Progress> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
