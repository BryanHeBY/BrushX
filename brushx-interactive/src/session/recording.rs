//! Sequenced notifications and bounded replay for a shell session.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::{collections::VecDeque, num::NonZeroUsize};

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

/// The requested event cursor cannot be replayed from the retained records.
#[derive(Debug, thiserror::Error)]
#[error("requested event cursor is outside the replay window ({first_available} through {latest})")]
pub struct RecordingGap {
    /// First retained event, or one past `latest` if none are retained.
    pub first_available: u64,
    /// Most recent published event.
    pub latest: u64,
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
    replay_capacity: usize,
    replay: VecDeque<RecordedSessionEvent>,
}

struct RecordingSender {
    sender: mpsc::Sender<RecordedSessionEvent>,
    dropped: Arc<AtomicU64>,
}

impl EventObservers {
    pub(super) fn set_replay_capacity(&mut self, capacity: NonZeroUsize) {
        self.replay_capacity = capacity.get();
        self.trim_replay();
    }

    fn trim_replay(&mut self) {
        self.replay
            .drain(..self.replay.len().saturating_sub(self.replay_capacity));
    }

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
        self.recording_subscription(capacity.get(), self.sequence, 0)
    }

    pub(super) fn resume_recording(
        &mut self,
        after: u64,
        capacity: NonZeroUsize,
    ) -> Result<SessionEventSubscription, RecordingGap> {
        let first_available = self
            .replay
            .front()
            .map_or(self.sequence + 1, |record| record.sequence);
        if after > self.sequence || after < first_available - 1 {
            return Err(RecordingGap {
                first_available,
                latest: self.sequence,
            });
        }
        let replay_count = self
            .replay
            .iter()
            .rev()
            .take_while(|record| record.sequence > after)
            .count();
        Ok(self.recording_subscription(capacity.get(), after, replay_count))
    }

    fn recording_subscription(
        &mut self,
        capacity: usize,
        after: u64,
        replay_count: usize,
    ) -> SessionEventSubscription {
        let (sender, receiver) = mpsc::channel(capacity.max(replay_count));
        for record in self.replay.iter().skip(self.replay.len() - replay_count) {
            let _ = sender.try_send(record.clone());
        }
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
            first_sequence: after + 1,
        }
    }

    pub(super) fn emit(&mut self, event: SessionEvent) {
        if self.ended {
            return;
        }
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
        if self.replay_capacity != 0 {
            self.replay.push_back(record.clone());
            self.trim_replay();
        }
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
    fn replay_window_then_live_and_after_end() -> Result<(), Box<dyn std::error::Error>> {
        let extensions = SessionExtensions::new();
        extensions.set_recording_replay_capacity(NonZeroUsize::try_from(2)?);
        let snapshot = SessionSnapshot {
            session: extensions.id(),
            working_dir: std::path::PathBuf::new(),
            last_exit_status: 0,
            original_prompt: None,
            at_windows_virtual_root: false,
        };
        extensions.emit(SessionEvent::Started(snapshot.clone()));
        extensions.emit(SessionEvent::Reading(snapshot.clone()));
        extensions.emit(SessionEvent::Reading(snapshot.clone()));
        assert!(matches!(
            extensions.resume_recording(0, NonZeroUsize::MIN),
            Err(RecordingGap {
                first_available: 2,
                latest: 3
            })
        ));

        let mut stream = extensions.resume_recording(1, NonZeroUsize::MIN)?;
        assert_eq!(stream.try_recv()?.sequence, 2);
        assert_eq!(stream.try_recv()?.sequence, 3);
        extensions.emit(SessionEvent::Ended(snapshot));
        assert_eq!(stream.try_recv()?.sequence, 4);
        assert!(matches!(
            stream.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));

        let mut final_event = extensions.resume_recording(3, NonZeroUsize::MIN)?;
        assert!(matches!(
            final_event.try_recv()?.event.as_ref(),
            SessionEvent::Ended(_)
        ));
        assert!(matches!(
            final_event.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        Ok(())
    }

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
