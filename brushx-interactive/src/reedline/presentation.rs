//! Caches presentation provider results within a single Reedline input round.

use std::sync::Arc;

use crate::{
    presentation::{
        FrameAnalysis, HighlightContext, HighlightOverride, InlinePreview, PresentationInput,
        PromptContext, PromptDefaults,
    },
    session::{ConfigVersion, PromptOverride, SessionContributions, SessionSnapshot},
};

pub(super) type AnalyzeFrame<'a> =
    dyn Fn(&PresentationInput, bool, bool) -> FrameAnalysis + Sync + 'a;

#[derive(Default)]
pub(super) struct FramePresentation {
    configuration: Option<ConfigVersion>,
    previous: Option<PresentationInput>,
    prompts: Vec<PromptOverride>,
    highlights: Vec<HighlightOverride>,
    highlighting: bool,
    highlight_with_preview: bool,
    host_requested: bool,
}

impl FramePresentation {
    pub(super) const fn request_refresh(&mut self) {
        self.host_requested = true;
    }

    pub(super) fn update(
        &mut self,
        frame: reedline::PromptInput<'_>,
        session: &SessionSnapshot,
        defaults: PromptDefaults<'_>,
        contributions: (ConfigVersion, Vec<Arc<SessionContributions>>),
        analyze: &AnalyzeFrame<'_>,
        highlighting: bool,
    ) {
        let (configuration, bundles) = contributions;
        let input = PresentationInput {
            text: frame.text.to_owned(),
            cursor: frame.cursor,
            selection: frame.selection,
            preview: frame.preview.map(|preview| InlinePreview {
                replacement: preview.replacement,
                text: preview.text.to_owned(),
            }),
        };
        let host_requested = std::mem::take(&mut self.host_requested);
        if self.configuration != Some(configuration) {
            *self = Self {
                configuration: Some(configuration),
                ..Self::default()
            };
        }
        let mut reasons = input.changes_since(self.previous.as_ref());
        if host_requested {
            reasons.push(crate::presentation::RefreshReason::HostRequested);
        }
        if self.previous.is_some()
            && self.highlight_with_preview != frame.highlight_with_preview
            && !reasons.contains(&crate::presentation::RefreshReason::PreviewChanged)
        {
            reasons.push(crate::presentation::RefreshReason::PreviewChanged);
        }
        self.highlight_with_preview = frame.highlight_with_preview;
        let context = PromptContext {
            session,
            default: defaults,
            input: Some(&input),
            reasons: &reasons,
        };
        for (index, provider) in bundles
            .iter()
            .flat_map(|bundle| &bundle.prompt_presentations)
            .enumerate()
        {
            if index == self.prompts.len() {
                self.prompts.push(provider.evaluate(&context));
            } else if provider.should_refresh(&reasons) {
                self.prompts[index] = provider.evaluate(&context);
            }
        }

        if highlighting && frame.use_ansi_coloring {
            let providers = || {
                bundles
                    .iter()
                    .flat_map(|bundle| &bundle.highlight_presentations)
            };
            let refresh = |provider: &crate::presentation::HighlightPresentation| {
                !self.highlighting || provider.should_refresh(&reasons)
            };
            if providers().any(refresh) {
                let ast = providers()
                    .filter(|provider| refresh(provider))
                    .any(|provider| provider.with_ast);
                let analysis = analyze(&input, frame.highlight_with_preview, ast);
                let context = HighlightContext {
                    session,
                    input: &input,
                    analysis: &analysis,
                    reasons: &reasons,
                };
                for (index, provider) in providers().enumerate() {
                    if index == self.highlights.len() {
                        self.highlights.push(provider.evaluate(&context));
                    } else if refresh(provider) {
                        self.highlights[index] = provider.evaluate(&context);
                    }
                }
            }
            self.highlighting = true;
        } else {
            self.highlighting = false;
            self.highlights.clear();
        }
        self.previous = Some(input);
    }

    pub(super) fn apply_prompt(&self, display: &mut PromptOverride) {
        for provided in &self.prompts {
            display.overlay(provided.clone());
        }
    }

    pub(super) fn apply_draft(&self, styled: &mut reedline::StyledText) {
        for patch in self.highlights.iter().flat_map(|result| &result.draft) {
            styled.map_style_range(patch.range.start, patch.range.end, |style| {
                patch.style.apply(style)
            });
        }
    }

    pub(super) fn style_preview(&self, base: nu_ansi_term::Style) -> Option<reedline::StyledText> {
        let preview = self.previous.as_ref()?.preview.as_ref()?;
        let inserted = preview.replacement.start..preview.replacement.start + preview.text.len();
        let patches = self
            .highlights
            .iter()
            .flat_map(|result| &result.preview)
            .filter_map(|patch| {
                let from = patch.range.start.max(inserted.start);
                let to = patch.range.end.min(inserted.end);
                (from < to).then_some((from, to, patch.style))
            });
        let mut patches = patches.peekable();
        patches.peek()?;
        let mut styled = reedline::StyledText::new();
        styled.push((base, preview.text.clone()));
        for (from, to, patch) in patches {
            styled.map_style_range(from - inserted.start, to - inserted.start, |style| {
                patch.apply(style)
            });
        }
        Some(styled)
    }
}
