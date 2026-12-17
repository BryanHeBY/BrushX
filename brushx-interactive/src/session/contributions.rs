use std::{ops::Range, sync::Arc};

use brushx_core::interfaces::{InputFunction, KeySequence, KeyStroke, ReadlineKeymap};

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

/// A host sequence matched by the editor.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct HostKeySequenceMatch {
    /// The registered sequence that matched the input.
    pub sequence: KeySequence,
    /// The actual editing mode at the match.
    pub mode: ReadlineKeymap,
    /// The current draft, before invoking the callback.
    pub edit: EditSnapshot,
}

/// A synchronous callback on the editing thread. Shell, editor state, and
/// keymap locks are released before the call. Queued edits are applied before
/// the next key is processed.
pub type HostKeySequenceHandler =
    Arc<dyn Fn(&HostKeySequenceMatch) -> Result<KeyDecision, HostError> + Send + Sync>;

/// The action for a host key sequence.
#[derive(Clone)]
#[non_exhaustive]
pub enum HostKeyAction {
    /// Invoke a synchronous host callback.
    Callback(HostKeySequenceHandler),
    /// Run the editor's native input functions in order. If a function ends
    /// the read, subsequent functions are not run.
    Edit(Vec<InputFunction>),
}

/// A host binding below explicit Readline configuration and above editor defaults.
#[derive(Clone)]
pub struct HostKeySequenceBinding {
    /// A nonempty sequence in key strokes or terminal bytes.
    pub sequence: KeySequence,
    /// `None` selects all modes. A specific mode must be Emacs, Vi insertion,
    /// or Vi command mode.
    pub mode: Option<ReadlineKeymap>,
    /// The operation to perform at a match.
    pub action: HostKeyAction,
}

/// A source of bindings in the editing session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum KeyBindingSource {
    /// A terminal control key, such as the interrupt key.
    TerminalControl,
    /// Readline configuration, including keyboard macros and explicit unbindings.
    Readline,
    /// A host sequence binding.
    Host,
    /// A fallback registered through [`HostKeyBinding`].
    HostFallback,
    /// The editor's built-in bindings.
    EditorDefault,
}

/// A binding that shares a prefix with the queried sequence.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct KeySequenceConflict {
    /// The other sequence.
    pub sequence: KeySequence,
    /// The layer that supplied it.
    pub source: KeyBindingSource,
}

/// Resolution of a key sequence in one editing mode.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct KeySequenceStatus {
    /// The winning exact binding, if any. An explicit Readline unbinding
    /// also takes precedence over host bindings at that sequence.
    pub source: Option<KeyBindingSource>,
    /// A shorter terminal control or explicit Readline binding that prevents
    /// waiting for this sequence.
    pub blocking_prefix: Option<KeySequenceConflict>,
    /// Other bindings in this mode that share a prefix with the sequence.
    pub shared_prefixes: Vec<KeySequenceConflict>,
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
    /// Host key sequences, where supported by the input backend.
    pub key_sequences: Vec<HostKeySequenceBinding>,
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
    /// The host sequence is empty or cannot be encoded for the input backend.
    #[error("invalid host key sequence")]
    InvalidKeySequence,
    /// The binding refers to a prefix keymap instead of an editing mode.
    #[error("unsupported editing mode for a host key sequence")]
    InvalidKeyMode,
    /// The action list is empty or includes a function unsupported for host bindings.
    #[error("unsupported input function in a host key action")]
    UnsupportedKeyAction,
}

/// Whether a native Readline function can be used as part of a host key action.
pub const fn supports_host_key_action(function: &InputFunction) -> bool {
    matches!(
        function,
        InputFunction::AcceptLine
            | InputFunction::BackwardChar
            | InputFunction::BackwardWord
            | InputFunction::BeginningOfHistory
            | InputFunction::BeginningOfLine
            | InputFunction::BrushXAcceptHint
            | InputFunction::BrushXAcceptHintWord
            | InputFunction::Complete
            | InputFunction::EndOfHistory
            | InputFunction::EndOfLine
            | InputFunction::ForwardChar
            | InputFunction::ForwardWord
            | InputFunction::MenuComplete
            | InputFunction::MenuCompleteBackward
            | InputFunction::NextHistory
            | InputFunction::PreviousHistory
            | InputFunction::ReverseSearchHistory
            | InputFunction::Undo
    )
}

fn same_sequence(left: &KeySequence, right: &KeySequence) -> bool {
    #[cfg(reedline_backend)]
    {
        crate::reedline::equivalent_host_sequences(left, right)
    }
    #[cfg(not(reedline_backend))]
    {
        left == right
    }
}

fn key_sequence_conflicts(left: &HostKeySequenceBinding, right: &HostKeySequenceBinding) -> bool {
    (left.mode.is_none() || right.mode.is_none() || left.mode == right.mode)
        && same_sequence(&left.sequence, &right.sequence)
}

fn validate_key_sequences(proposed: &[HostKeySequenceBinding]) -> Result<(), RegistrationError> {
    for (index, binding) in proposed.iter().enumerate() {
        let empty = match &binding.sequence {
            KeySequence::Strokes(strokes) => strokes.is_empty(),
            KeySequence::Bytes(bytes) => bytes.iter().all(Vec::is_empty),
        };
        if empty {
            return Err(RegistrationError::InvalidKeySequence);
        }
        #[cfg(reedline_backend)]
        if crate::reedline::normalize_host_sequence(&binding.sequence).is_none() {
            return Err(RegistrationError::InvalidKeySequence);
        }
        if matches!(
            binding.mode,
            Some(ReadlineKeymap::EmacsMeta | ReadlineKeymap::EmacsCtlx)
        ) {
            return Err(RegistrationError::InvalidKeyMode);
        }
        if let HostKeyAction::Edit(actions) = &binding.action
            && (actions.is_empty() || !actions.iter().all(supports_host_key_action))
        {
            return Err(RegistrationError::UnsupportedKeyAction);
        }
        if proposed[..index]
            .iter()
            .any(|other| key_sequence_conflicts(binding, other))
        {
            return Err(RegistrationError::KeyConflict);
        }
    }
    Ok(())
}

pub(super) fn validate<'a>(
    current: impl Iterator<Item = &'a SessionContributions>,
    proposed: &SessionContributions,
) -> Result<(), RegistrationError> {
    validate_key_sequences(&proposed.key_sequences)?;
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
        if proposed.key_sequences.iter().any(|binding| {
            existing
                .key_sequences
                .iter()
                .any(|other| key_sequence_conflicts(binding, other))
        }) {
            return Err(RegistrationError::KeyConflict);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use brushx_core::interfaces::Key;

    use super::*;
    use crate::session::SessionExtensions;

    fn tab_binding(
        mode: Option<ReadlineKeymap>,
        action: Vec<InputFunction>,
    ) -> SessionContributions {
        let mut bundle = SessionContributions::default();
        bundle.key_sequences.push(HostKeySequenceBinding {
            sequence: KeyStroke::from(Key::Tab).into(),
            mode,
            action: HostKeyAction::Edit(action),
        });
        bundle
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn registration_checks_scope_and_keeps_atomic_ownership() -> Result<(), RegistrationError> {
        let session = SessionExtensions::new();
        let emacs = session.register(
            session.config_version(),
            tab_binding(Some(ReadlineKeymap::Emacs), vec![InputFunction::Complete]),
        )?;
        let vi = session.register(
            session.config_version(),
            tab_binding(Some(ReadlineKeymap::ViInsert), vec![InputFunction::Undo]),
        )?;
        let current = session.config_version();
        assert_eq!(
            session.replace(
                current,
                emacs,
                tab_binding(None, vec![InputFunction::Complete])
            ),
            Err(RegistrationError::KeyConflict)
        );
        assert_eq!(session.config_version(), current);
        let current = session.unregister(current, vi)?;
        session.replace(
            current,
            emacs,
            tab_binding(None, vec![InputFunction::Complete]),
        )?;
        assert_eq!(
            session.register(
                session.config_version(),
                tab_binding(Some(ReadlineKeymap::ViCommand), vec![InputFunction::Undo]),
            ),
            Err(RegistrationError::KeyConflict)
        );
        Ok(())
    }

    #[test]
    fn registration_rejects_invalid_host_sequences() {
        let session = SessionExtensions::new();
        for (bundle, expected) in [
            (
                tab_binding(None, vec![InputFunction::QuotedInsert]),
                RegistrationError::UnsupportedKeyAction,
            ),
            (
                tab_binding(None, vec![]),
                RegistrationError::UnsupportedKeyAction,
            ),
            (
                tab_binding(Some(ReadlineKeymap::EmacsMeta), vec![InputFunction::Undo]),
                RegistrationError::InvalidKeyMode,
            ),
        ] {
            assert_eq!(
                session.register(session.config_version(), bundle),
                Err(expected)
            );
        }
        let mut bundle = tab_binding(None, vec![InputFunction::Undo]);
        bundle.key_sequences[0].sequence = KeySequence::Strokes(vec![]);
        assert_eq!(
            session.register(session.config_version(), bundle),
            Err(RegistrationError::InvalidKeySequence)
        );
    }

    #[cfg(reedline_backend)]
    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn equivalent_terminal_keys_conflict_in_the_same_mode() -> Result<(), RegistrationError> {
        let session = SessionExtensions::new();
        let mut control_i = tab_binding(None, vec![InputFunction::Complete]);
        control_i.key_sequences[0].sequence = KeyStroke {
            control: true,
            ..KeyStroke::from(Key::Character('i'))
        }
        .into();
        session.register(session.config_version(), control_i)?;
        assert_eq!(
            session.register(
                session.config_version(),
                tab_binding(None, vec![InputFunction::Complete])
            ),
            Err(RegistrationError::KeyConflict)
        );
        Ok(())
    }
}
