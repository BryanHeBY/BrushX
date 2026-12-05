//! Signal processing utilities

use crate::{error, sys, traps};

/// A stub enum representing system signals on unsupported platforms.
#[allow(unnameable_types)]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Signal {}

impl Signal {
    /// Returns an iterator over all possible signals.
    pub fn iterator() -> impl Iterator<Item = Self> {
        std::iter::empty()
    }

    /// Converts the signal into its corresponding name as a `&'static str`.
    pub const fn as_str(self) -> &'static str {
        ""
    }

    /// Creates a `Signal` from a string representation.
    #[allow(
        clippy::should_implement_trait,
        reason = "preserves the platform signal API"
    )]
    pub fn from_str(s: &str) -> Result<Self, error::Error> {
        Err(error::ErrorKind::InvalidSignal(s.into()).into())
    }
}

impl TryFrom<i32> for Signal {
    type Error = error::Error;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        Err(error::ErrorKind::InvalidSignal(std::format!("{value}")).into())
    }
}

pub(crate) fn continue_process(_pid: sys::process::ProcessId) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("continuing process").into())
}

pub(crate) fn continue_process_group(_pgid: sys::process::ProcessId) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("continuing process group").into())
}

/// Checks whether a specific process exists and can be signaled.
///
/// This is a stub implementation that returns an error.
pub fn check_signalable(_pid: sys::process::ProcessId) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("checking process").into())
}

/// Sends a signal to a specific process.
///
/// This is a stub implementation that returns an error.
pub fn kill_process(
    _pid: sys::process::ProcessId,
    _signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("killing process").into())
}

pub(crate) fn check_process_group_signalable(
    _pgid: sys::process::ProcessId,
) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("checking process group").into())
}

pub(crate) fn kill_process_group(
    _pgid: sys::process::ProcessId,
    _signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("killing process group").into())
}

pub(crate) const fn continue_stopped_on(_signal: traps::TrapSignal) -> bool {
    false
}

pub(crate) const fn kills_stopped(_signal: traps::TrapSignal) -> bool {
    false
}

pub(crate) fn lead_new_process_group() -> Result<(), error::Error> {
    Ok(())
}

pub(crate) struct ChildStateListener;

impl ChildStateListener {
    pub async fn recv(&self) -> std::io::Result<()> {
        futures::future::pending().await
    }
}

pub(crate) fn child_state_listener() -> std::io::Result<ChildStateListener> {
    Ok(ChildStateListener)
}

pub(crate) struct WaitSignals(bool);

pub(crate) async fn poll_trap_signal(_enabled: bool, _check: impl FnMut() -> Option<i32>) -> i32 {
    std::future::pending().await
}

impl WaitSignals {
    #[allow(clippy::unnecessary_wraps, reason = "same interface as Unix")]
    pub(crate) fn new(enabled: bool, _trapped: &[i32]) -> std::io::Result<Self> {
        Ok(Self(enabled))
    }

    pub(crate) async fn recv(&mut self) -> i32 {
        #[cfg(windows)]
        if self.0 {
            let _ = tokio::signal::ctrl_c().await;
            return 2;
        }
        let _ = self.0;
        std::future::pending().await
    }

    pub(crate) fn pending_trap(&mut self) -> Option<i32> {
        None
    }
}

pub(crate) const fn interrupt_trap() -> Option<crate::traps::TrapSignal> {
    None
}

pub(crate) struct ForegroundInterrupt;

pub(crate) struct ForegroundHangup;

impl ForegroundHangup {
    #[allow(clippy::unnecessary_wraps, reason = "shares the Unix signature")]
    pub(crate) const fn watch(_ignore: bool) -> std::io::Result<Option<Self>> {
        Ok(None)
    }

    #[allow(clippy::unused_self, reason = "shares the Unix signature")]
    pub(crate) const fn take(&mut self) -> Option<crate::traps::TrapSignal> {
        None
    }
}

impl ForegroundInterrupt {
    pub(crate) const fn suppress_async_listener() -> bool {
        false
    }

    #[allow(clippy::unnecessary_wraps, reason = "shares the Unix signature")]
    pub(crate) const fn watch() -> std::io::Result<Option<Self>> {
        Ok(None)
    }

    #[allow(clippy::unused_self, reason = "shares the Unix signature")]
    pub(crate) const fn take(&self) -> bool {
        false
    }

    #[allow(clippy::unused_self, reason = "shares the Unix signature")]
    pub(crate) const fn pending(&self) -> bool {
        false
    }
}

/// Waits for Ctrl-C; on this platform, it never arrives.
pub async fn await_ctrl_c() -> std::io::Result<()> {
    futures::future::pending().await
}

pub(crate) fn mask_sigttou() -> Result<(), error::Error> {
    Ok(())
}

pub(crate) fn poll_for_stopped_children(
    _pid: sys::process::ProcessId,
) -> Result<Option<i32>, error::Error> {
    Ok(None)
}

pub(crate) fn poll_for_stopped_child(
    _pid: sys::process::ProcessId,
) -> Result<Option<i32>, error::Error> {
    Ok(None)
}

/// Finishes a standalone session after a hangup.
#[doc(hidden)]
pub fn terminate_by_hangup() -> ! {
    std::process::exit(129);
}
