//! Signal processing utilities

use crate::{error, sys, traps};

pub(crate) use nix::sys::signal::Signal;

mod foreground;
pub(crate) use foreground::{ForegroundInterrupt, interrupt_trap};

pub(crate) fn continue_process(pid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::SIGCONT)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;
    Ok(())
}

/// Continues every process in a process group.
///
/// # Arguments
/// * `pgid` - The process group's ID.
pub(crate) fn continue_process_group(pgid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), nix::sys::signal::SIGCONT)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;
    Ok(())
}

/// Sends a signal to a specific process.
///
/// # Arguments
/// * `pid` - The process ID to send the signal to
/// * `signal` - The signal to send (must be a real signal, not a trap signal)
pub fn kill_process(
    pid: sys::process::ProcessId,
    signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), real_signal(signal)?)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;

    Ok(())
}

/// Sends a signal to every process in a process group.
///
/// # Arguments
/// * `pgid` - The process group's ID.
/// * `signal` - The signal to send (must be a real signal, not a trap signal)
pub(crate) fn kill_process_group(
    pgid: sys::process::ProcessId,
    signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), real_signal(signal)?)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;

    Ok(())
}

/// Returns whether a stopped process sent the given signal must be continued for it to act on
/// it, as bash continues a stopped job sent SIGTERM or SIGHUP: some systems leave those pending
/// until then.
pub(crate) const fn continue_stopped_on(signal: traps::TrapSignal) -> bool {
    matches!(
        signal,
        traps::TrapSignal::Signal(Signal::SIGTERM | Signal::SIGHUP)
    )
}

/// Whether a signal releases even a stopped process by forcing its exit.
pub(crate) const fn kills_stopped(signal: traps::TrapSignal) -> bool {
    matches!(signal, traps::TrapSignal::Signal(Signal::SIGKILL))
}

fn real_signal(signal: traps::TrapSignal) -> Result<Signal, error::Error> {
    match signal {
        traps::TrapSignal::Signal(signal) => Ok(signal),
        traps::TrapSignal::Debug
        | traps::TrapSignal::Err
        | traps::TrapSignal::Exit
        | traps::TrapSignal::Return => {
            Err(error::ErrorKind::InvalidSignal(signal.to_string()).into())
        }
    }
}

/// Checks whether a specific process exists and can be signaled.
///
/// # Arguments
/// * `pid` - The process ID to signal-zero check.
pub fn check_signalable(pid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).map_err(signal_error)?;
    Ok(())
}

/// Checks whether a process group exists and can be signaled.
///
/// # Arguments
/// * `pgid` - The process group's ID.
pub(crate) fn check_process_group_signalable(
    pgid: sys::process::ProcessId,
) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None).map_err(signal_error)?;
    Ok(())
}

const fn signal_error(errno: nix::errno::Errno) -> error::ErrorKind {
    match errno {
        nix::errno::Errno::ESRCH => error::ErrorKind::NoSuchProcess,
        nix::errno::Errno::EPERM => error::ErrorKind::PermissionDenied,
        _ => error::ErrorKind::FailedToSendSignal,
    }
}

pub(crate) fn lead_new_process_group() -> Result<(), error::Error> {
    nix::unistd::setpgid(nix::unistd::Pid::from_raw(0), nix::unistd::Pid::from_raw(0))?;
    Ok(())
}

pub(crate) struct ChildStateListener {
    reader: tokio::net::unix::pipe::Receiver,
    chld: signal_hook::SigId,
    tstp: signal_hook::SigId,
}

impl ChildStateListener {
    pub(crate) async fn recv(&mut self) -> std::io::Result<()> {
        use tokio::io::AsyncReadExt as _;
        let mut bytes = [0; 64];
        if self.reader.read(&mut bytes).await? == 0 {
            return Err(std::io::Error::other(
                "child status notification pipe closed",
            ));
        }
        Ok(())
    }
}

impl Drop for ChildStateListener {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.chld);
        signal_hook::low_level::unregister(self.tstp);
    }
}

pub(crate) fn child_state_listener() -> std::io::Result<ChildStateListener> {
    let (reader, writer) = std::io::pipe()?;
    let reader = tokio::net::unix::pipe::Receiver::from_file(std::fs::File::from(
        std::os::fd::OwnedFd::from(reader),
    ))?;
    // Use an anonymous pipe, whose signal wakeup works with write(2) even
    // when socket sends are unavailable. The registry cooperates with
    // Tokio's SIGCHLD handler for process exit.
    let chld = signal_hook::low_level::pipe::register(nix::libc::SIGCHLD, writer.try_clone()?)?;
    match signal_hook::low_level::pipe::register(nix::libc::SIGTSTP, writer) {
        Ok(tstp) => Ok(ChildStateListener { reader, chld, tstp }),
        Err(error) => {
            signal_hook::low_level::unregister(chld);
            Err(error)
        }
    }
}

pub use tokio::signal::ctrl_c as await_ctrl_c;

mod wait;
pub(crate) use wait::ForegroundHangup;
pub(crate) use wait::{WaitSignals, poll_trap_signal};

/// Installs the default Bash-compatible SIGTERM behavior for a standalone interactive shell.
#[doc(hidden)]
pub fn initialize_interactive_sigterm() -> Result<(), error::Error> {
    ignore_signal_in_standalone_shell(Signal::SIGTERM)
}

/// Installs the default Bash-compatible SIGQUIT behavior for a standalone shell.
#[doc(hidden)]
pub fn initialize_sigquit() -> Result<(), error::Error> {
    ignore_signal_in_standalone_shell(Signal::SIGQUIT)
}

// A caught disposition resets to SIG_DFL across exec. Keep inherited SIG_IGN so
// programs see the disposition that the shell inherited from its parent.
fn ignore_signal_in_standalone_shell(signal: Signal) -> Result<(), error::Error> {
    const extern "C" fn ignore_for_shell(_signal: nix::libc::c_int) {}

    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, sigaction};

    let action = SigAction::new(
        SigHandler::Handler(ignore_for_shell),
        SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: the handler does no work and touches no state. The standalone CLI
    // calls this before starting its runtime or spawning any children.
    let inherited = unsafe { sigaction(signal, &action) }?;
    if matches!(inherited.handler(), SigHandler::SigIgn) {
        // SAFETY: this reinstalls the kernel-provided, previously active disposition.
        unsafe { sigaction(signal, &inherited) }?;
    }
    Ok(())
}

pub(crate) fn mask_sigttou() -> Result<(), error::Error> {
    let ignore = nix::sys::signal::SigAction::new(
        nix::sys::signal::SigHandler::SigIgn,
        nix::sys::signal::SaFlags::empty(),
        nix::sys::signal::SigSet::empty(),
    );

    // SAFETY:
    // Setting the signal action should be safe here. The unsafe concerns
    // for calling `sigaction` are primarily around ensuring that any provided
    // signal handler functions are only performing operations that are
    // safe to do in a signal handler context. Here we are not providing
    // a custom handler, just asking the OS to ignore the signal.
    unsafe { nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGTTOU, &ignore) }?;

    Ok(())
}

/// Returns whether the given child process has stopped, consuming its stop status, and leaving
/// other children's stops to whoever waits on them. On NetBSD and OpenBSD, where one child
/// can't be looked at (see `waitid_one`), any child's stop counts, as before.
///
/// # Arguments
///
/// * `pid` - The child's process ID.
pub(crate) fn poll_for_stopped_children(
    pid: sys::process::ProcessId,
) -> Result<Option<i32>, error::Error> {
    stopped_signal(waitid_for(pid, stop_flags()))
}

/// Checks this child's pending stop status without reaping an exit.
pub(crate) fn poll_for_stopped_child(
    pid: sys::process::ProcessId,
) -> Result<Option<i32>, error::Error> {
    stopped_signal(waitid_one(pid, stop_flags()))
}

fn stop_flags() -> nix::sys::wait::WaitPidFlag {
    nix::sys::wait::WaitPidFlag::WUNTRACED | nix::sys::wait::WaitPidFlag::WNOHANG
}

fn stopped_signal(
    status: Result<nix::sys::wait::WaitStatus, nix::errno::Errno>,
) -> Result<Option<i32>, error::Error> {
    match status {
        Ok(nix::sys::wait::WaitStatus::Stopped(_, signal)) => Ok(Some(signal as i32)),
        Ok(_) | Err(nix::errno::Errno::ECHILD) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(any(target_os = "netbsd", target_os = "openbsd")))]
fn waitid_for(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    waitid_one(pid, flags)
}

// There's no looking at one child on NetBSD/OpenBSD (see `waitid_one`), so look at any
// child, as before.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
fn waitid_for(
    _pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    waitid_all(flags)
}

#[cfg(not(any(target_os = "macos", target_os = "netbsd", target_os = "openbsd")))]
fn waitid_one(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    nix::sys::wait::waitid(
        nix::sys::wait::Id::Pid(nix::unistd::Pid::from_raw(pid)),
        flags,
    )
}

// nix does not expose `waitid` on NetBSD/OpenBSD, and `waitpid` would reap a child
// that has exited, so don't look.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
#[allow(clippy::unnecessary_wraps, reason = "matches other platforms")]
const fn waitid_one(
    _pid: sys::process::ProcessId,
    _flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    Ok(nix::sys::wait::WaitStatus::StillAlive)
}

// nix does not expose `waitid` on NetBSD/OpenBSD; `waitpid` for any child is
// equivalent for the flags used here.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
fn waitid_all(
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    nix::sys::wait::waitpid(None, Some(flags))
}

//
// N.B. These functions were mostly copied from nix::sys::wait (https://github.com/nix-rust/nix, MIT license)
// to enable use of the `waitid` call on macOS. Ideally nix would expose it on macOS and we would
// remove this code.
//

#[cfg(target_os = "macos")]
fn waitid_one(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    #[expect(clippy::cast_sign_loss, reason = "process IDs are positive")]
    waitid_macos(nix::libc::P_PID, pid as nix::libc::id_t, flags)
}

#[cfg(target_os = "macos")]
fn waitid_macos(
    idtype: nix::libc::idtype_t,
    id: nix::libc::id_t,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    // The siginfo structure is valid when filled with zeroes. Memory is zeroed
    // rather than uninitialized, as not all platforms initialize the memory in
    // the StillAlive case.
    let mut siginfo: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };

    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    nix::errno::Errno::result(unsafe {
        nix::libc::waitid(idtype, id, &raw mut siginfo, flags.bits())
    })?;

    siginfo_to_wait_status(siginfo)
}

#[cfg(target_os = "macos")]
fn siginfo_to_wait_status(
    siginfo: nix::libc::siginfo_t,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    let si_pid = unsafe { siginfo.si_pid() };
    if si_pid == 0 {
        return Ok(nix::sys::wait::WaitStatus::StillAlive);
    }

    let pid = nix::unistd::Pid::from_raw(si_pid);

    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    let si_status = unsafe { siginfo.si_status() };

    let status = match siginfo.si_code {
        nix::libc::CLD_EXITED => nix::sys::wait::WaitStatus::Exited(pid, si_status),
        nix::libc::CLD_KILLED | nix::libc::CLD_DUMPED => nix::sys::wait::WaitStatus::Signaled(
            pid,
            nix::sys::signal::Signal::try_from(si_status)?,
            siginfo.si_code == nix::libc::CLD_DUMPED,
        ),
        nix::libc::CLD_STOPPED => {
            nix::sys::wait::WaitStatus::Stopped(pid, nix::sys::signal::Signal::try_from(si_status)?)
        }
        nix::libc::CLD_CONTINUED => nix::sys::wait::WaitStatus::Continued(pid),
        _ => return Err(nix::errno::Errno::EINVAL),
    };

    Ok(status)
}

/// Finishes a standalone session with the kernel's default SIGHUP disposition.
#[doc(hidden)]
pub fn terminate_by_hangup() -> ! {
    use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, sigaction};

    let action = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
    // SAFETY: the standalone shell has finished saving history and owns its process.
    if unsafe { sigaction(Signal::SIGHUP, &action) }.is_ok() {
        let _ = nix::sys::signal::raise(Signal::SIGHUP);
    }
    std::process::exit(129);
}
