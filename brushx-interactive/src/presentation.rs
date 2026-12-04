//! Describes the inputs and style overrides of interactive presentation callbacks.

use std::{ops::Range, sync::Arc};

use crate::{
    InteractivePrompt,
    session::{HostError, PromptOverride, SessionSnapshot},
};

/// A change that can refresh a presentation provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefreshReason {
    /// The editor opened a new round.
    InputStarted,
    /// The draft text changed.
    InputChanged,
    /// The insertion point moved.
    CursorMoved,
    /// The visible inline suggestion changed.
    PreviewChanged,
    /// The selected range changed.
    SelectionChanged,
    /// The host requested a refresh for the active input round.
    HostRequested,
}

/// An inline completion replacing a range of the draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlinePreview {
    /// Half-open UTF-8 byte range in the draft.
    pub replacement: Range<usize>,
    /// Raw insertion text, without terminal formatting.
    pub text: String,
}

impl InlinePreview {
    /// Builds the prospective draft in source coordinates.
    #[must_use]
    pub fn apply(&self, draft: &str) -> Option<String> {
        draft.get(self.replacement.clone())?;
        let mut text = draft.to_owned();
        text.replace_range(self.replacement.clone(), &self.text);
        Some(text)
    }
}

/// A stable copy of the editor input for one frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentationInput {
    /// Actual draft text.
    pub text: String,
    /// UTF-8 byte offset of the cursor in the actual draft.
    pub cursor: usize,
    /// Half-open byte range in the actual draft.
    pub selection: Option<Range<usize>>,
    /// Suggested edit, if visible.
    pub preview: Option<InlinePreview>,
}

impl PresentationInput {
    /// Returns the changes from a previous frame, coalesced in a stable order.
    #[must_use]
    pub fn changes_since(&self, previous: Option<&Self>) -> Vec<RefreshReason> {
        use RefreshReason::{
            CursorMoved, InputChanged, InputStarted, PreviewChanged, SelectionChanged,
        };
        let Some(previous) = previous else {
            return vec![InputStarted];
        };
        [
            (self.text != previous.text, InputChanged),
            (self.cursor != previous.cursor, CursorMoved),
            (self.preview != previous.preview, PreviewChanged),
            (self.selection != previous.selection, SelectionChanged),
        ]
        .into_iter()
        .filter_map(|(changed, reason)| changed.then_some(reason))
        .collect()
    }
}

/// Original prompt components prepared by the shell.
#[derive(Clone, Copy, Debug)]
pub struct PromptDefaults<'a> {
    /// Primary prompt before terminal integration markers.
    pub left: &'a str,
    /// Right prompt.
    pub right: &'a str,
    /// Already expanded continuation prompt, when available.
    pub continuation: Option<&'a str>,
}

impl<'a> PromptDefaults<'a> {
    pub(crate) fn new(
        session: &'a SessionSnapshot,
        prompt: &'a InteractivePrompt,
        continuation: Option<&'a str>,
    ) -> Self {
        Self {
            left: session.original_prompt.as_deref().unwrap_or(&prompt.prompt),
            right: &prompt.alt_side_prompt,
            continuation,
        }
    }
}

/// Input to a prompt presentation callback.
pub struct PromptContext<'a> {
    /// Shell facts for this read.
    pub session: &'a SessionSnapshot,
    /// Native prompt components at the read boundary.
    pub default: PromptDefaults<'a>,
    /// Current draft when the backend has an editor frame.
    pub input: Option<&'a PresentationInput>,
    /// Changes seen for this frame.
    pub reasons: &'a [RefreshReason],
}

/// A synchronous function computing a partial prompt override.
pub type PromptCallback =
    Arc<dyn Fn(&PromptContext<'_>) -> Result<PromptOverride, HostError> + Send + Sync>;

/// A prompt callback with optional extra triggers.
#[derive(Clone)]
pub struct PromptPresentation {
    /// The callback.
    pub callback: PromptCallback,
    /// Extra changes to observe in addition to input start.
    pub triggers: Vec<RefreshReason>,
}

impl PromptPresentation {
    #[cfg(reedline_backend)]
    pub(crate) fn should_refresh(&self, reasons: &[RefreshReason]) -> bool {
        reasons
            .iter()
            .any(|reason| *reason == RefreshReason::InputStarted || self.triggers.contains(reason))
    }

    pub(crate) fn evaluate(&self, context: &PromptContext<'_>) -> PromptOverride {
        match (self.callback)(context) {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!("interactive prompt presentation failed: {error}");
                PromptOverride::default()
            }
        }
    }
}

#[cfg(feature = "highlighting")]
mod syntax;
#[cfg(feature = "highlighting")]
pub use syntax::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_the_suggestion_does_not_change_the_draft() {
        let mut input = PresentationInput {
            text: "ec".to_owned(),
            cursor: 2,
            selection: None,
            preview: None,
        };
        assert_eq!(input.changes_since(None), [RefreshReason::InputStarted]);
        let previous = input.clone();
        input.preview = Some(InlinePreview {
            replacement: 2..2,
            text: "ho saved".to_owned(),
        });
        assert_eq!(
            input.changes_since(Some(&previous)),
            [RefreshReason::PreviewChanged]
        );
        assert_eq!(input.changes_since(Some(&input)), []);
        assert_eq!(
            input
                .preview
                .as_ref()
                .and_then(|preview| preview.apply(&input.text))
                .as_deref(),
            Some("echo saved")
        );
    }
}
