//! Tracks live drafts, versioned edit requests, and editor restart requests.

#[cfg(reedline_backend)]
use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::oneshot;

use super::{
    CompletionCandidate, ConfigVersion, EditSnapshot, InputVersion, SessionId, UpdateStatus,
};

/// Identifies an editing round, independent of changes to its draft and configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct InputRoundId(pub(crate) SessionId, pub(crate) u64);

/// How to begin the new round after reopening the editor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RestartDraft {
    /// Retain the latest draft and cursor.
    #[default]
    Keep,
    /// Clear the draft if it still matches the revision at request time.
    Clear,
    /// Keep the draft text and move the cursor if the revision still matches.
    MoveCursor {
        /// Cursor byte offset at a UTF-8 boundary in the current text.
        cursor: usize,
    },
    /// Replace the draft if it still matches the revision at request time.
    Replace {
        /// Text to open in the new round.
        text: String,
        /// Cursor byte offset at a UTF-8 boundary in the new text.
        cursor: usize,
    },
}

#[cfg(reedline_backend)]
pub(crate) struct PendingRestart {
    pub(crate) round: InputRoundId,
    pub(crate) draft: RestartDraft,
    pub(crate) input: Option<InputVersion>,
    pub(crate) response: oneshot::Sender<UpdateStatus>,
}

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

/// Coherent edit and display state for a host-rendered Reedline input round.
#[cfg(reedline_backend)]
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct HostedEditorFrame {
    /// Monotonic display revision independent of the edit revision.
    pub revision: u64,
    /// Active input round, if tracked by the backend.
    pub round: Option<InputRoundId>,
    /// Active contribution generation.
    pub configuration: ConfigVersion,
    /// Draft and revision used by versioned editor actions.
    pub edit: EditSnapshot,
    /// Current terminal-independent display fragments.
    pub display: reedline::HostDisplayFrame,
    /// Candidates matching this draft and configuration.
    pub completions: Option<CompletionSnapshot>,
}

/// A versioned operation submitted to the editing thread.
#[derive(Debug)]
#[non_exhaustive]
pub enum EditAction {
    /// Move the cursor without replacing the draft text.
    MoveCursor {
        /// Cursor byte offset at a UTF-8 boundary in the current text.
        cursor: usize,
    },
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
    pub(crate) round: Option<InputRoundId>,
    #[cfg(reedline_backend)]
    pub(crate) next_round: u64,
    #[cfg(reedline_backend)]
    pub(crate) restart: Option<PendingRestart>,
    pub(crate) snapshot: Option<EditSnapshot>,
    #[cfg(reedline_backend)]
    pub(crate) version: InputVersion,
    #[cfg(reedline_backend)]
    pub(crate) display_revision: u64,
    #[cfg(reedline_backend)]
    pub(crate) refresh_presentation: bool,
    pub(crate) wake: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(reedline_backend)]
    pub(crate) pending: VecDeque<PendingAction>,
    pub(crate) completions: Option<CompletionSnapshot>,
    #[cfg(reedline_backend)]
    pub(crate) next_candidate: u64,
}

#[cfg(reedline_backend)]
impl EditorState {
    pub(crate) fn publish_snapshot(&mut self, snapshot: EditSnapshot) {
        if self.snapshot.as_ref() != Some(&snapshot) {
            self.version.0 += 1;
            self.snapshot = Some(EditSnapshot {
                version: self.version,
                ..snapshot
            });
            self.completions = None;
        }
    }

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
        self.round = None;
        self.refresh_presentation = false;
        self.wake = None;
        self.snapshot = None;
        self.completions = None;
        if let Some(restart) = self.restart.take() {
            let _ = restart.response.send(UpdateStatus::Stale);
        }
        for pending in self.pending.drain(..) {
            let _ = pending.response.send(UpdateStatus::Stale);
        }
    }
}
