//! Semantic spans, optional parser results, and partial style overrides for a frame.

use std::{ops::Range, sync::Arc};

pub use brushx_parser::ast;

use super::{PresentationInput, RefreshReason};
#[cfg(all(feature = "hosted-session", reedline_backend))]
use crate::highlighting::RoundSyntax;
use crate::{
    highlighting::{HighlightSpan, SyntaxSource, highlight_from},
    session::{HostError, SessionSnapshot},
    theme::StylePatch,
};

/// The parse result of the exact text supplied to a presentation callback.
#[derive(Debug)]
#[non_exhaustive]
pub enum SyntaxAnalysis {
    /// The text parsed as a complete program.
    Complete(brushx_parser::ast::Program),
    /// The current text can be completed by adding more input.
    Incomplete,
    /// The parser rejected the input.
    Invalid(String),
}

impl SyntaxAnalysis {
    fn from_parse(
        result: Option<Result<brushx_parser::ast::Program, brushx_parser::ParseError>>,
    ) -> Self {
        match result {
            Some(Ok(program)) => Self::Complete(program),
            Some(Err(error)) => Self::Invalid(error.to_string()),
            None => Self::Incomplete,
        }
    }
}

/// Semantic spans and an optional parse result for a single source string.
pub struct HighlightAnalysis {
    /// The exact analyzed text, before terminal formatting.
    pub text: String,
    /// Semantic spans in the analyzed text.
    pub spans: Vec<HighlightSpan>,
    /// Parse status and AST, when requested.
    pub syntax: Option<SyntaxAnalysis>,
}

/// Default semantic information for the draft and its prospective completion.
pub struct FrameAnalysis {
    /// Information for the actual draft.
    pub draft: HighlightAnalysis,
    /// Information for the full draft after applying the inline suggestion.
    pub preview: Option<HighlightAnalysis>,
}

impl FrameAnalysis {
    /// Analyzes the actual and prospective draft with the shell's parser options.
    /// `highlight_with_preview` preserves the editor's classification of a typed
    /// command prefix using the visible completion.
    pub fn analyze(
        shell: &brushx_core::Shell<impl brushx_core::ShellExtensions>,
        input: &PresentationInput,
        highlight_with_preview: bool,
        with_ast: bool,
    ) -> Self {
        Self::analyze_from(
            shell,
            |text| shell.parse_input_unit(text),
            input,
            highlight_with_preview,
            with_ast,
        )
    }

    #[cfg(all(feature = "hosted-session", reedline_backend))]
    pub(crate) fn analyze_round(
        shell: &RoundSyntax,
        input: &PresentationInput,
        highlight_with_preview: bool,
        with_ast: bool,
    ) -> Self {
        Self::analyze_from(
            shell,
            |text| shell.parse_input_unit(text),
            input,
            highlight_with_preview,
            with_ast,
        )
    }

    fn analyze_from(
        shell: &impl SyntaxSource,
        parse: impl Fn(&str) -> Option<Result<brushx_parser::ast::Program, brushx_parser::ParseError>>,
        input: &PresentationInput,
        highlight_with_preview: bool,
        with_ast: bool,
    ) -> Self {
        let preview = input.preview.as_ref().and_then(|edit| {
            let text = edit.apply(&input.text)?;
            let cursor = input.cursor.min(edit.replacement.start);
            Some(HighlightAnalysis {
                spans: highlight_from(shell, &text, cursor).spans().to_vec(),
                syntax: with_ast.then(|| SyntaxAnalysis::from_parse(parse(&text))),
                text,
            })
        });
        let spans = if let (true, Some(preview)) = (highlight_with_preview, &preview) {
            preview
                .spans
                .iter()
                .take_while(|span| span.range.start < input.text.len())
                .map(|span| {
                    HighlightSpan::new(
                        span.range.start..span.range.end.min(input.text.len()),
                        span.kind,
                    )
                })
                .collect()
        } else {
            highlight_from(shell, &input.text, input.cursor)
                .spans()
                .to_vec()
        };
        Self {
            draft: HighlightAnalysis {
                text: input.text.clone(),
                spans,
                syntax: with_ast.then(|| SyntaxAnalysis::from_parse(parse(&input.text))),
            },
            preview,
        }
    }
}

/// Context passed to a highlighter before painting editor cells.
pub struct HighlightContext<'a> {
    /// Shell facts for the current read.
    pub session: &'a SessionSnapshot,
    /// Draft, cursor, and visible suggestion.
    pub input: &'a PresentationInput,
    /// Default semantic classification and optional parser result.
    pub analysis: &'a FrameAnalysis,
    /// Changes seen for this frame.
    pub reasons: &'a [RefreshReason],
}

/// A partial style applied to a half-open UTF-8 byte range.
#[derive(Clone, Debug)]
pub struct HighlightPatch {
    /// Target range in the draft or prospective draft, depending on the list.
    pub range: Range<usize>,
    /// Fields to apply over the existing style.
    pub style: StylePatch,
}

/// An overlay for the actual draft and for the visible portion of a suggestion.
#[derive(Default)]
pub struct HighlightOverride {
    /// Styles in actual draft coordinates.
    pub draft: Vec<HighlightPatch>,
    /// Styles in prospective draft coordinates. The renderer projects these to the inserted text.
    pub preview: Vec<HighlightPatch>,
}

/// A synchronous function computing highlighter overlays.
pub type HighlightCallback =
    Arc<dyn Fn(&HighlightContext<'_>) -> Result<HighlightOverride, HostError> + Send + Sync>;

/// A highlighter and its per-frame analysis and refresh options.
#[derive(Clone)]
pub struct HighlightPresentation {
    /// The callback.
    pub callback: HighlightCallback,
    /// Extra changes in addition to input start, text, cursor, and preview changes.
    pub triggers: Vec<RefreshReason>,
    /// Include parse results for the draft and preview.
    pub with_ast: bool,
}

impl HighlightPresentation {
    #[cfg(reedline_backend)]
    pub(crate) fn should_refresh(&self, reasons: &[RefreshReason]) -> bool {
        use RefreshReason::{CursorMoved, InputChanged, InputStarted, PreviewChanged};
        reasons.iter().any(|reason| {
            matches!(
                reason,
                InputStarted | InputChanged | CursorMoved | PreviewChanged
            ) || self.triggers.contains(reason)
        })
    }

    #[cfg(reedline_backend)]
    pub(crate) fn evaluate(&self, context: &HighlightContext<'_>) -> HighlightOverride {
        match (self.callback)(context) {
            Ok(overlay)
                if valid(&context.analysis.draft.text, &overlay.draft)
                    && (overlay.preview.is_empty()
                        || context
                            .analysis
                            .preview
                            .as_ref()
                            .is_some_and(|preview| valid(&preview.text, &overlay.preview))) =>
            {
                overlay
            }
            Ok(_) => {
                tracing::debug!("interactive highlight presentation supplied invalid ranges");
                HighlightOverride::default()
            }
            Err(error) => {
                tracing::debug!("interactive highlight presentation failed: {error}");
                HighlightOverride::default()
            }
        }
    }
}

#[cfg(reedline_backend)]
fn valid(text: &str, patches: &[HighlightPatch]) -> bool {
    patches
        .iter()
        .all(|patch| !patch.range.is_empty() && text.get(patch.range.clone()).is_some())
}
