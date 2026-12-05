//! Tracks a hangup requested for the current interactive session.
//!
//! The signal handler itself only records the request; the input backends poll it and return
//! control to the interactive loop, which saves history and runs the normal end-of-session
//! path. That keeps signal-context work to a single atomic store.

use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicBool, Ordering},
};

use brushx_core::traps::{TrapHandlerConfig, TrapSignal};

static HANGUP: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));
static DISCONNECTED: AtomicBool = AtomicBool::new(false);
/// Reedline consumes (swaps back to false) the flag it is given; keep a separate record so the
/// interactive loop still knows the session was hung up.
#[cfg(any(unix, reedline_backend))]
static BREAK: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(false)));

/// Returns a handle that a line editor can poll for a hangup.
#[cfg(reedline_backend)]
pub(crate) fn signal() -> Arc<AtomicBool> {
    BREAK.clone()
}

/// Clears a previously recorded hangup. Called when an interactive session starts.
pub(crate) fn reset() {
    DISCONNECTED.store(false, Ordering::Release);
    clear_request();
}

fn clear_request() {
    HANGUP.store(false, Ordering::SeqCst);
    #[cfg(any(unix, reedline_backend))]
    BREAK.store(false, Ordering::SeqCst);
}

/// Returns whether a hangup was requested for this session.
pub(crate) fn requested() -> bool {
    HANGUP.load(Ordering::SeqCst)
}

pub(crate) fn take_foreground_request() -> bool {
    if !HANGUP.swap(false, Ordering::AcqRel) {
        return false;
    }
    check_disconnect_after_read_error();
    #[cfg(any(unix, reedline_backend))]
    BREAK.store(false, Ordering::Release);
    true
}

pub(crate) fn disconnected() -> bool {
    DISCONNECTED.load(Ordering::Acquire)
}

/// Records that a hangup was requested.
pub(crate) fn request() {
    HANGUP.store(true, Ordering::SeqCst);
    #[cfg(any(unix, reedline_backend))]
    BREAK.store(true, Ordering::SeqCst);
}

pub(crate) fn check_disconnect_after_read_error() {
    if !brushx_core::sys::terminal::stdin_terminal_is_connected() {
        DISCONNECTED.store(true, Ordering::Release);
    }
}

pub(crate) struct Watch {
    pub(crate) signal: TrapSignal,
    pub(crate) shutdown: Arc<tokio::sync::Notify>,
    #[cfg(unix)]
    _wake_read: ReadWake,
    #[cfg(unix)]
    handle: signal_hook::iterator::Handle,
    #[cfg(unix)]
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
struct ReadWake(signal_hook::SigId);

#[cfg(unix)]
impl Drop for ReadWake {
    fn drop(&mut self) {
        signal_hook::low_level::unregister(self.0);
    }
}

#[cfg(unix)]
pub(crate) fn watch(
    enabled: bool,
    traps: &mut TrapHandlerConfig,
) -> std::io::Result<Option<Watch>> {
    enabled.then(|| Watch::install(traps)).transpose()
}

#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps, reason = "shares the Unix interface")]
pub(crate) const fn watch(
    _enabled: bool,
    _traps: &mut TrapHandlerConfig,
) -> std::io::Result<Option<Watch>> {
    Ok(None)
}

#[cfg(unix)]
impl Watch {
    fn install(traps: &mut TrapHandlerConfig) -> std::io::Result<Self> {
        use signal_hook::{consts::SIGHUP, iterator::Signals};

        let signal = "HUP".parse().map_err(std::io::Error::other)?;
        let handled = traps.observe_handler(signal);
        // A closed terminal can fail a read before the worker is scheduled. Set the
        // flag synchronously, using only the atomics that reset() already initialized.
        let pending = HANGUP.clone();
        let interrupt_editor = BREAK.clone();
        // SAFETY: the callback only stores into initialized atomics.
        let wake_read = ReadWake(unsafe {
            signal_hook::low_level::register(SIGHUP, move || {
                pending.store(true, Ordering::Release);
                interrupt_editor.store(true, Ordering::Release);
            })
        }?);
        let mut signals = Signals::new([SIGHUP])?;
        let handle = signals.handle();
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let wake = shutdown.clone();
        let worker = std::thread::Builder::new()
            .name("brushx-hangup".into())
            .spawn(move || {
                for _ in signals.forever() {
                    // The default action must interrupt foreground waits, even when the
                    // child ignores HUP. A registered trap waits for the child to return.
                    if requested() && !handled() {
                        signal_foreground_job(signal);
                        wake.notify_one();
                    }
                }
            })?;
        Ok(Self {
            signal,
            shutdown,
            _wake_read: wake_read,
            handle,
            worker: Some(worker),
        })
    }
}

#[cfg(unix)]
fn signal_foreground_job(signal: TrapSignal) {
    use brushx_core::sys::{signal::kill_process, terminal};

    if let (Some(foreground), Some(shell_group)) = (
        terminal::get_foreground_pid()
            .filter(|&group| group > 0)
            .or_else(brushx_core::terminal::foreground_job_group),
        terminal::get_process_group_id(),
    ) && foreground != shell_group
    {
        // Negative PIDs address process groups. Never signal the shell's group here.
        let _ = kill_process(-foreground, signal);
    }
}

#[cfg(unix)]
impl Drop for Watch {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
