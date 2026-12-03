use std::num::NonZeroUsize;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use tokio::sync::mpsc;

use super::SessionEvent;

/// A recorded event and its publication order within the session.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RecordedSessionEvent {
    /// Sequence number, starting at one. A gap indicates dropped events.
    pub sequence: u64,
    /// The shell event.
    pub event: Arc<SessionEvent>,
}

/// Bounded subscription with an independent count of missed events.
///
/// Drain the queue until it closes, then check [`Self::dropped_events`] for a
/// loss at the end. A successful `exec` replaces the shell process, so a
/// recorder using a separate process should also observe its lifetime.
pub struct SessionEventSubscription {
    receiver: mpsc::Receiver<RecordedSessionEvent>,
    dropped: Arc<AtomicU64>,
    first_sequence: u64,
}

impl SessionEventSubscription {
    /// The sequence expected for the first event after subscribing.
    pub const fn first_sequence(&self) -> u64 {
        self.first_sequence
    }

    /// Number of events dropped for this subscriber since it subscribed.
    /// This remains readable after the queue closes.
    pub fn dropped_events(&self) -> u64 {
        self.dropped.load(Ordering::Acquire)
    }

    /// Receives the next retained event, or `None` after the subscription closes.
    pub async fn recv(&mut self) -> Option<RecordedSessionEvent> {
        self.receiver.recv().await
    }

    /// Receives one retained event without waiting.
    pub fn try_recv(&mut self) -> Result<RecordedSessionEvent, mpsc::error::TryRecvError> {
        self.receiver.try_recv()
    }
}

#[derive(Default)]
pub(super) struct EventObservers {
    sequence: u64,
    legacy: Vec<mpsc::Sender<Arc<SessionEvent>>>,
    recordings: Vec<RecordingSender>,
    ended: bool,
}

struct RecordingSender {
    sender: mpsc::Sender<RecordedSessionEvent>,
    dropped: Arc<AtomicU64>,
}

impl EventObservers {
    pub(super) fn subscribe(
        &mut self,
        capacity: NonZeroUsize,
    ) -> mpsc::Receiver<Arc<SessionEvent>> {
        let (sender, receiver) = mpsc::channel(capacity.get());
        self.legacy.push(sender);
        receiver
    }

    pub(super) fn subscribe_recording(
        &mut self,
        capacity: NonZeroUsize,
    ) -> SessionEventSubscription {
        let (sender, receiver) = mpsc::channel(capacity.get());
        let dropped = Arc::new(AtomicU64::new(0));
        if !self.ended {
            self.recordings.push(RecordingSender {
                sender,
                dropped: dropped.clone(),
            });
        }
        SessionEventSubscription {
            receiver,
            dropped,
            first_sequence: self.sequence + 1,
        }
    }

    pub(super) fn emit(&mut self, event: SessionEvent) {
        self.sequence += 1;
        let ended = matches!(event, SessionEvent::Ended(_));
        let event = Arc::new(event);
        self.legacy.retain(|sender| {
            !matches!(
                sender.try_send(event.clone()),
                Err(mpsc::error::TrySendError::Closed(_))
            )
        });

        let record = RecordedSessionEvent {
            sequence: self.sequence,
            event,
        };
        self.recordings.retain(
            |recording| match recording.sender.try_send(record.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    recording.dropped.fetch_add(1, Ordering::Release);
                    true
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            },
        );
        if ended {
            self.ended = true;
            self.recordings.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SessionExtensions, SessionSnapshot};

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn records_sequence_gaps_and_tail_loss_per_subscriber() -> Result<(), mpsc::error::TryRecvError>
    {
        let extensions = SessionExtensions::new();
        let snapshot = SessionSnapshot {
            session: extensions.id(),
            working_dir: std::path::PathBuf::new(),
            last_exit_status: 0,
            original_prompt: None,
            at_windows_virtual_root: false,
        };
        let mut slow = extensions.subscribe_recording(NonZeroUsize::MIN);
        extensions.emit(SessionEvent::Started(snapshot.clone()));

        let mut fast = extensions.subscribe_recording(NonZeroUsize::MIN);
        extensions.emit(SessionEvent::Reading(snapshot.clone()));
        assert_eq!(slow.first_sequence(), 1);
        assert_eq!(fast.first_sequence(), 2);
        assert_eq!(slow.try_recv()?.sequence, 1);
        assert_eq!(fast.try_recv()?.sequence, 2);

        extensions.emit(SessionEvent::Reading(snapshot.clone()));
        assert_eq!(fast.try_recv()?.sequence, 3);
        extensions.emit(SessionEvent::Ended(snapshot));
        let end = fast.try_recv()?;
        assert_eq!(end.sequence, 4);
        assert!(matches!(end.event.as_ref(), SessionEvent::Ended(_)));
        assert_eq!(fast.dropped_events(), 0);

        assert_eq!(slow.try_recv()?.sequence, 3);
        assert_eq!(slow.dropped_events(), 2);
        assert_eq!(
            slow.try_recv().err(),
            Some(mpsc::error::TryRecvError::Disconnected)
        );
        Ok(())
    }
}
