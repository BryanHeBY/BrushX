use std::{ops::Range, sync::Arc};

use brushx_core::interfaces::KeyStroke;

use super::{
    ConfigVersion, EditSnapshot, HostError, InputSource, InputVersion, PromptProvider, SessionId,
    SessionSnapshot,
};

/// An interactive submission before history and execution hooks.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Submission {
    /// Last captured session facts.
    pub session: SessionSnapshot,
    /// The unparsed input.
    pub text: String,
    /// How input was submitted.
    pub source: InputSource,
    /// Editor generation if supplied by the backend.
    pub input_version: Option<InputVersion>,
}

/// The destination of an interactive submission.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub enum SubmissionDecision {
    /// Execute as shell code.
    #[default]
    Bash,
    /// Run the submission as an asynchronous Bash job. The shell's return
    /// status acknowledges submission and the job reports completion separately.
    BashAsync,
    /// The host handled the submission. Start the next prompt with an empty draft.
    Consumed,
    /// Put the draft back for further editing.
    KeepEditing,
}

/// The sole dispatcher for a session. Errors fall back to Bash.
pub type SubmissionHandler =
    Arc<dyn Fn(&Submission) -> Result<SubmissionDecision, HostError> + Send + Sync>;

/// A final, already escaped replacement for part of the editor buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompletionCandidate {
    /// Byte range in the edit snapshot to replace.
    pub replacement: Range<usize>,
    /// Text to insert, including any intended delimiter or trailing space.
    pub text: String,
}

impl CompletionCandidate {
    /// Creates a candidate with insertion text for the given UTF-8 byte range.
    pub const fn new(replacement: Range<usize>, text: String) -> Self {
        Self { replacement, text }
    }
}

/// A synchronous transform after BrushX computes its default candidates. Return
/// those candidates in the desired order, omit some, or add already escaped
/// replacements. Invalid ranges reject the transform.
pub type CompletionProvider = Arc<
    dyn Fn(&EditSnapshot, &[CompletionCandidate]) -> Result<Vec<CompletionCandidate>, HostError>
        + Send
        + Sync,
>;

/// A provider's style over a UTF-8 byte range of displayed input. Later spans
/// overlay earlier spans; text outside them keeps the usual BrushX palette.
#[cfg(feature = "highlighting")]
#[derive(Clone, Debug)]
pub struct StyledHighlight {
    /// Byte range in the displayed input.
    pub range: Range<usize>,
    /// Style applied to this range.
    pub style: nu_ansi_term::Style,
}

/// A synchronous style provider over the default semantic spans.
#[cfg(feature = "highlighting")]
pub type HighlightProvider = Arc<
    dyn Fn(&str, &[crate::highlighting::HighlightSpan]) -> Result<Vec<StyledHighlight>, HostError>
        + Send
        + Sync,
>;

/// A key's host callback, invoked without the shell or keymap lock.
pub type KeyHandler = Arc<dyn Fn(&EditSnapshot) -> Result<KeyDecision, HostError> + Send + Sync>;

/// What to do after a host key action.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub enum KeyDecision {
    /// Leave the current edit state alone.
    #[default]
    Resume,
    /// Submit the original input before multiline validation.
    SubmitRaw,
}

/// A fallback host binding for a single key stroke. Terminal control keys and
/// explicit user bindings, macros and chords take precedence over this binding.
#[derive(Clone)]
pub struct HostKeyBinding {
    /// Key to handle when a user binding did not handle it.
    pub key: KeyStroke,
    /// Host callback for the key.
    pub handler: KeyHandler,
}

/// An atomically replaceable bundle of one plugin's contributions.
#[derive(Default)]
#[non_exhaustive]
pub struct SessionContributions {
    /// Prompt providers in overlay order.
    pub prompts: Vec<PromptProvider>,
    /// Prompt providers which can observe changes within a round.
    pub prompt_presentations: Vec<crate::presentation::PromptPresentation>,
    /// Optional submission decision. Only one plugin can own it.
    pub submission: Option<SubmissionHandler>,
    /// Syntax styles in overlay order.
    #[cfg(feature = "highlighting")]
    pub highlights: Vec<HighlightProvider>,
    /// Highlight providers using editor and preview context.
    #[cfg(feature = "highlighting")]
    pub highlight_presentations: Vec<crate::presentation::HighlightPresentation>,
    /// Completion transforms in sequence.
    pub completions: Vec<CompletionProvider>,
    /// Fallback key actions.
    pub keys: Vec<HostKeyBinding>,
}

/// Identity of a registered bundle. Possessing the ID allows replacing or
/// revoking the bundle. Re-registering after revocation gives a new identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContributionId(pub(crate) SessionId, pub(crate) ConfigVersion);

/// Why an atomic bundle change was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RegistrationError {
    /// The expected configuration revision is obsolete.
    #[error("obsolete configuration revision")]
    Stale,
    /// The bundle does not exist in this session.
    #[error("unknown contribution registration")]
    Unknown,
    /// A submission dispatcher was already registered.
    #[error("the session already has a submission dispatcher")]
    SubmissionConflict,
    /// A stroke was registered more than once.
    #[error("a host key was registered more than once")]
    KeyConflict,
}

pub(super) fn validate<'a>(
    current: impl Iterator<Item = &'a SessionContributions>,
    proposed: &SessionContributions,
) -> Result<(), RegistrationError> {
    let mut keys = std::collections::HashSet::new();
    for key in &proposed.keys {
        if !keys.insert(&key.key) {
            return Err(RegistrationError::KeyConflict);
        }
    }
    for existing in current {
        if existing.submission.is_some() && proposed.submission.is_some() {
            return Err(RegistrationError::SubmissionConflict);
        }
        if existing.keys.iter().any(|key| keys.contains(&key.key)) {
            return Err(RegistrationError::KeyConflict);
        }
    }
    Ok(())
}
