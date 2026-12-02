#[cfg(reedline_backend)]
use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::oneshot;

use super::{CompletionCandidate, ConfigVersion, EditSnapshot, InputVersion, UpdateStatus};

/// Extra information about a backend's most recent submission.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct SubmissionMetadata {
    /// Source of the submission.
    pub source: super::InputSource,
    /// Version at the time of submission.
    pub version: InputVersion,
    /// Cursor's UTF-8 byte offset when submitted.
    pub cursor: usize,
}

impl SubmissionMetadata {
    /// Makes metadata for a backend that records its submission state.
    pub const fn new(source: super::InputSource, version: InputVersion, cursor: usize) -> Self {
        Self {
            source,
            version,
            cursor,
        }
    }
}

/// Identifies an entry within one completion list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CandidateId(pub(crate) u64);

/// A set of completions currently offered by the editor.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CompletionSnapshot {
    /// Configuration generation used to compute these candidates.
    pub configuration: ConfigVersion,
    /// Edit generation used to compute these candidates.
    pub input: InputVersion,
    /// Available candidates in display order.
    pub candidates: Vec<(CandidateId, CompletionCandidate)>,
}

/// A versioned operation submitted to the editing thread.
#[derive(Debug)]
#[non_exhaustive]
pub enum EditAction {
    /// Replace the draft with owned text, at a UTF-8 boundary.
    Replace {
        /// New input text.
        text: String,
        /// Cursor byte offset in the new text.
        cursor: usize,
    },
    /// Publish replacements from an asynchronous host completion source.
    /// The editor validates the byte ranges before offering them to the host.
    OfferCompletions(Vec<CompletionCandidate>),
    /// Apply the identified candidate from the active list.
    SelectCompletion(CandidateId),
    /// Submit the current draft without the shell multiline validator.
    SubmitRaw,
}

/// A request either scheduled to run in the editor or rejected immediately.
pub enum EditRequest {
    /// Wait for the editor's disposition. The sender is dropped if editing aborts.
    Queued(oneshot::Receiver<UpdateStatus>),
    /// The request could not be queued.
    Rejected(UpdateStatus),
}

#[cfg(reedline_backend)]
pub(crate) struct PendingAction {
    pub(crate) configuration: ConfigVersion,
    pub(crate) input: InputVersion,
    pub(crate) action: EditAction,
    pub(crate) response: oneshot::Sender<UpdateStatus>,
}

#[derive(Default)]
pub(crate) struct EditorState {
    pub(crate) snapshot: Option<EditSnapshot>,
    #[cfg(reedline_backend)]
    pub(crate) version: InputVersion,
    pub(crate) wake: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(reedline_backend)]
    pub(crate) pending: VecDeque<PendingAction>,
    pub(crate) completions: Option<CompletionSnapshot>,
    #[cfg(reedline_backend)]
    pub(crate) next_candidate: u64,
}

#[cfg(reedline_backend)]
impl EditorState {
    pub(crate) fn offer_completions(
        &mut self,
        configuration: ConfigVersion,
        candidates: impl IntoIterator<Item = CompletionCandidate>,
    ) {
        let candidates = candidates
            .into_iter()
            .map(|candidate| {
                self.next_candidate += 1;
                (CandidateId(self.next_candidate), candidate)
            })
            .collect();
        self.completions = Some(CompletionSnapshot {
            configuration,
            input: self.version,
            candidates,
        });
    }

    pub(crate) fn end_read(&mut self) {
        self.wake = None;
        self.snapshot = None;
        self.completions = None;
        for pending in self.pending.drain(..) {
            let _ = pending.response.send(UpdateStatus::Stale);
        }
    }
}
