//! Interrupt delivery while the shell is in the wait builtin.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use tokio::signal::unix::{SignalKind, signal};

// Standard signals have small positive numbers. Keep the handler to one
// lock-free operation. Registration and restoration happen outside it.
static DELIVERIES: [AtomicUsize; 128] = [const { AtomicUsize::new(0) }; 128];
static CONSUMED_HUP: AtomicUsize = AtomicUsize::new(0);
static REGISTRATIONS: std::sync::LazyLock<Mutex<HashMap<Signal, (usize, SigAction)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

extern "C" fn record_delivery(number: nix::libc::c_int) {
    if let Some(counter) = usize::try_from(number)
        .ok()
        .and_then(|index| DELIVERIES.get(index))
    {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

struct Registration {
    signal: Signal,
    counter: &'static AtomicUsize,
    seen: usize,
}

impl Registration {
    fn new(signal: Signal) -> std::io::Result<Option<Self>> {
        Self::with_disposition(signal, false)
    }

    fn with_disposition(signal: Signal, ignore: bool) -> std::io::Result<Option<Self>> {
        let Some(counter) = usize::try_from(signal as i32)
            .ok()
            .and_then(|index| DELIVERIES.get(index))
        else {
            return Ok(None);
        };
        let seen = counter.load(Ordering::Relaxed);
        let mut registrations = REGISTRATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((count, _)) = registrations.get_mut(&signal) {
            *count += 1;
        } else {
            let action = SigAction::new(
                if ignore {
                    SigHandler::SigIgn
                } else {
                    SigHandler::Handler(record_delivery)
                },
                SaFlags::SA_RESTART,
                SigSet::empty(),
            );
            // SAFETY: the handler only updates an atomic counter and is valid
            // for the lifetime of the process.
            let previous = unsafe { sigaction(signal, &action) }?;
            if matches!(previous.handler(), SigHandler::SigIgn) {
                // SAFETY: restore the kernel-provided disposition.
                unsafe { sigaction(signal, &previous) }?;
                return Ok(None);
            }
            registrations.insert(signal, (1, previous));
        }
        drop(registrations);
        Ok(Some(Self {
            signal,
            counter,
            seen,
        }))
    }

    fn received(&mut self) -> Option<i32> {
        let count = self.counter.load(Ordering::Relaxed);
        if std::mem::replace(&mut self.seen, count) == count {
            return None;
        }
        if self.signal == Signal::SIGHUP && CONSUMED_HUP.swap(count, Ordering::AcqRel) == count {
            // A wait or an inner pipeline in the same shell already handled HUP.
            return None;
        }
        Some(self.signal as i32)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut registrations = REGISTRATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((count, previous)) = registrations.get_mut(&self.signal) {
            *count -= 1;
            if *count == 0 {
                // SAFETY: restore the disposition saved when the first wait installed ours.
                let _ = unsafe { sigaction(self.signal, previous) };
                registrations.remove(&self.signal);
            }
        }
    }
}

pub(crate) struct ForegroundHangup(Registration);

impl ForegroundHangup {
    pub(crate) fn watch(ignore: bool) -> std::io::Result<Option<Self>> {
        Ok(Registration::with_disposition(Signal::SIGHUP, ignore)?.map(Self))
    }

    pub(crate) fn take(&mut self) -> Option<crate::traps::TrapSignal> {
        self.0.received().and_then(|signal| signal.try_into().ok())
    }
}

pub(crate) struct WaitSignals {
    interrupt: Option<tokio::signal::unix::Signal>,
    synchronous_interrupt: bool,
    trapped: Vec<Registration>,
}

impl WaitSignals {
    pub(crate) fn new(enabled: bool, trapped: &[i32]) -> std::io::Result<Self> {
        let interrupt = (enabled && !super::ForegroundInterrupt::suppress_async_listener())
            .then(|| signal(SignalKind::interrupt()))
            .transpose()?;
        let mut registrations = Vec::new();
        if enabled {
            for sig in trapped
                .iter()
                .filter_map(|&number| Signal::try_from(number).ok())
            {
                // CHLD wakes the child wait itself. INT shares Tokio's terminal signal source.
                if !matches!(
                    sig,
                    Signal::SIGINT | Signal::SIGCHLD | Signal::SIGKILL | Signal::SIGSTOP
                ) && let Some(registration) = Registration::new(sig)?
                {
                    registrations.push(registration);
                }
            }
        }
        Ok(Self {
            interrupt,
            synchronous_interrupt: enabled && super::ForegroundInterrupt::is_watching(),
            trapped: registrations,
        })
    }

    pub(crate) async fn recv(&mut self) -> i32 {
        let synchronous_interrupt = self.synchronous_interrupt;
        let trapped = &mut self.trapped;
        tokio::select! {
            biased;
            signal = async {
                if let Some(signal) = &mut self.interrupt {
                    signal.recv().await;
                    Signal::SIGINT as i32
                } else {
                    std::future::pending().await
                }
            } => signal,
            signal = poll_trap_signal(!trapped.is_empty() || synchronous_interrupt,
                || pending_interrupt(synchronous_interrupt, trapped)) => signal,
        }
    }

    pub(crate) fn pending_trap(&mut self) -> Option<i32> {
        pending_interrupt(self.synchronous_interrupt, &mut self.trapped)
    }
}

pub(crate) async fn poll_trap_signal(enabled: bool, mut check: impl FnMut() -> Option<i32>) -> i32 {
    if !enabled {
        return std::future::pending().await;
    }
    loop {
        if let Some(signal) = check() {
            return signal;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn pending_interrupt(synchronous_interrupt: bool, trapped: &mut [Registration]) -> Option<i32> {
    if synchronous_interrupt && super::ForegroundInterrupt::take_for_wait() {
        Some(Signal::SIGINT as i32)
    } else {
        trapped.iter_mut().find_map(Registration::received)
    }
}
