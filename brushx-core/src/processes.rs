//! Process management

use std::{
    path::PathBuf,
    sync::{Arc, PoisonError},
};

use futures::FutureExt;

use crate::{ExecutionResult, error, openfiles::OpenFiles, sys};

/// Controls a process group whose terminal and children belong to a host supervisor.
pub trait ManagedJobControl: Send + Sync {
    /// Grants or relinquishes the job's foreground access to its terminal.
    fn set_foreground(&self, foreground: bool) -> std::io::Result<()>;

    /// Continues the job after a stop.
    fn resume(&self) -> std::io::Result<()>;

    /// Sends a signal to the job's process group.
    fn signal(&self, signal: crate::traps::TrapSignal) -> std::io::Result<()>;

    /// Checks whether the host can still signal the job.
    fn check_signalable(&self) -> std::io::Result<()> {
        Ok(())
    }
}

struct ManagedProcess {
    stops: tokio::sync::mpsc::UnboundedReceiver<i32>,
    job: Arc<dyn ManagedJobControl>,
}

/// A waitable future that will yield the results of a child process's execution.
type WaitableChildProcess = std::pin::Pin<
    Box<
        dyn futures::Future<Output = Result<(ExecutionResult, Option<i32>), std::io::Error>> + Send,
    >,
>;

/// Tracks a child process being awaited.
pub struct ChildProcess {
    /// A waitable future that will yield the results of a child process's execution.
    /// It's only ever reached through `&mut self` (with `get_mut`, which never locks); the
    /// mutex just makes this `Sync` without the future having to be.
    exec_future: std::sync::Mutex<WaitableChildProcess>,
    /// The process ID of the child, if it's a native process of the shell's.
    pid: Option<sys::process::ProcessId>,
    /// If available, the process group ID of the child.
    pgid: Option<sys::process::ProcessId>,
    managed: Option<ManagedProcess>,
}

impl ChildProcess {
    /// Wraps a process owned by a supervisor, with independent stop and exit notifications.
    /// A stop does not resolve `exit`; the same child can continue and exit later.
    /// IDs, when supplied, are actual process and process group IDs in this host's namespace.
    pub fn from_managed(
        exit: impl Future<Output = Result<(ExecutionResult, Option<i32>), std::io::Error>>
        + Send
        + 'static,
        stops: tokio::sync::mpsc::UnboundedReceiver<i32>,
        job: Arc<dyn ManagedJobControl>,
        pid: Option<i32>,
        pgid: Option<i32>,
    ) -> Self {
        let mut child = Self::with_completion(exit, pid, pgid);
        child.managed = Some(ManagedProcess { stops, job });
        child
    }

    /// Wraps a future that yields the result of a process, for a
    /// [`ProcessLauncher`](crate::extensions::ProcessLauncher) to return.
    ///
    /// # Arguments
    ///
    /// * `future` - The future that will yield the process's result.
    pub fn from_future(
        future: impl futures::Future<Output = Result<ExecutionResult, std::io::Error>> + Send + 'static,
    ) -> Self {
        Self::with_completion(
            future.map(|result| result.map(|value| (value, None))),
            None,
            None,
        )
    }

    pub(crate) fn with_completion(
        future: impl futures::Future<Output = Result<(ExecutionResult, Option<i32>), std::io::Error>>
        + Send
        + 'static,
        pid: Option<sys::process::ProcessId>,
        pgid: Option<sys::process::ProcessId>,
    ) -> Self {
        Self {
            exec_future: std::sync::Mutex::new(Box::pin(future)),
            pid,
            pgid,
            managed: None,
        }
    }

    pub(crate) fn managed_job(&self) -> Option<&Arc<dyn ManagedJobControl>> {
        self.managed.as_ref().map(|managed| &managed.job)
    }

    /// Returns the process's ID, if it's a native process of the shell's.
    pub const fn pid(&self) -> Option<sys::process::ProcessId> {
        self.pid
    }

    /// Returns the process's group ID.
    pub const fn pgid(&self) -> Option<sys::process::ProcessId> {
        self.pgid
    }

    /// Waits for the process to exit.
    pub async fn wait(&mut self) -> Result<ProcessWaitResult, error::Error> {
        Ok(match self.wait_with_signal().await? {
            ChildWait::Completed(result, _) => ProcessWaitResult::Completed(result),
            ChildWait::Stopped(_) => ProcessWaitResult::Stopped,
        })
    }

    pub(crate) async fn wait_with_signal(&mut self) -> Result<ChildWait, error::Error> {
        if let Some(managed) = &mut self.managed {
            let flight = self
                .exec_future
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            let (result, signal) = tokio::select! {
                biased;
                output = flight.as_mut() => output?,
                stopped = managed.stops.recv() => {
                    if let Some(signal) = stopped { return Ok(ChildWait::Stopped(signal)); }
                    flight.await?
                },
            };
            return Ok(ChildWait::Completed(result, signal));
        }
        #[allow(unused_mut, reason = "the stub listener has no state")]
        let mut child_state = sys::signal::child_state_listener()?;

        // Install the listener before the initial check so a stop can be
        // observed whether it happened before or after registration.
        if let Some(pid) = self.pid
            && let Some(signal) = sys::signal::poll_for_stopped_child(pid)?
        {
            return Ok(ChildWait::Stopped(signal));
        }

        loop {
            tokio::select! {
                output = self.exec_future.get_mut().unwrap_or_else(PoisonError::into_inner) => {
                    let (result, signal) = output?;
                    return Ok(ChildWait::Completed(result, signal));
                },
                wake = child_state.recv() => {
                    wake?;
                    if let Some(pid) = self.pid
                        && let Some(signal) = sys::signal::poll_for_stopped_children(pid)?
                    {
                        return Ok(ChildWait::Stopped(signal));
                    }
                },
                _ = sys::signal::await_ctrl_c(), if !sys::signal::ForegroundInterrupt::suppress_async_listener() => {
                    // The foreground process receives SIGINT from the terminal.
                    // Its eventual status tells us whether it handled the signal.
                },
            }
        }
    }

    /// Waits for the final exit, even when the process has stopped.
    pub(crate) async fn wait_for_exit(
        &mut self,
    ) -> Result<(ExecutionResult, Option<i32>), error::Error> {
        self.exec_future
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .await
            .map_err(Into::into)
    }

    pub(crate) fn poll(&mut self) -> Option<Result<ExecutionResult, error::Error>> {
        let checkable_future = self
            .exec_future
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        checkable_future
            .now_or_never()
            .map(|result| result.map(|(value, _)| value).map_err(Into::into))
    }
}

pub(crate) enum ChildWait {
    Completed(ExecutionResult, Option<i32>),
    Stopped(i32),
}

/// Represents the result of waiting for an executing process.
pub enum ProcessWaitResult {
    /// The process completed.
    Completed(ExecutionResult),
    /// The process stopped and has not yet completed.
    Stopped,
}

/// A process for the shell to launch: a program the shell has already resolved
/// (builtins, functions, and the like never get this far), with everything it
/// should start with.
#[non_exhaustive]
pub struct LaunchRequest {
    /// Path to the executable, as resolved by the shell; relative to
    /// [`Self::working_dir`], if it's relative.
    pub program: PathBuf,
    /// The value the process should observe as `argv[0]`.
    pub argv0: String,
    /// Arguments to the process, not including `argv[0]`.
    pub args: Vec<String>,
    /// The complete environment for the process.
    pub env: Vec<(String, String)>,
    /// The working directory the process should start in.
    pub working_dir: PathBuf,
    /// The process's file descriptors. A standard stream (0, 1, or 2) that isn't
    /// among them is closed; a launcher that can't start a process with one closed
    /// gives it the null device, as the default launcher does, never one of the
    /// shell's own. The shell's own standard streams
    /// ([`OpenFile::Stdin`](crate::openfiles::OpenFile::Stdin), and so on) are
    /// shared with the process, under whichever descriptors hold them.
    pub open_files: OpenFiles,
    /// The process group the process should run in.
    pub process_group: ProcessGroup,
    /// Real signals whose ignored disposition the child inherits from the shell.
    pub ignored_signals: Vec<crate::traps::TrapSignal>,
    /// Whether to kill the process if the shell drops the [`ChildProcess`] for it
    /// before it exits.
    pub kill_on_drop: bool,
    /// Host record covering this execution, if one was set on its parameters.
    pub execution_id: Option<ExecutionId>,
    /// The host is responsible for physical terminal foreground transitions.
    pub host_owns_terminal: bool,
    /// Whether this process is part of a shell asynchronous list or submission.
    pub in_background: bool,
}

/// Identifies one execution across the shell and the process launcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ExecutionId {
    /// Session namespace assigned by the caller.
    pub session: u64,
    /// Command number within that session.
    pub command: u64,
}

/// The process group a process should run in. Platforms and
/// [`ProcessLauncher`](crate::extensions::ProcessLauncher)s without process
/// groups ignore this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProcessGroup {
    /// The shell's process group.
    Inherit,
    /// An existing process group, with the given ID.
    Join(sys::process::ProcessId),
    /// A new process group, led by the process.
    New {
        /// Whether the new group should become the terminal's foreground group.
        take_foreground: bool,
    },
    /// A new session, led by the process, with the terminal as its controlling
    /// terminal.
    NewSession,
}
