//! Translates semantic shell highlighting and host styles into Reedline segments.

use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
};

use crate::{highlighting, refs};
use nu_ansi_term::Style;

pub(crate) struct ReedlineHighlighter<SE: brushx_core::ShellExtensions> {
    pub shell: refs::ShellRef<SE>,
    pub italics: bool,
    pub enabled: bool,
    pub frame_styles: FrameStyles,
}

#[derive(Default)]
pub(super) struct Styles {
    pub(super) syntax_highlighting: Option<bool>,
    pub(super) providers: Vec<crate::session::HighlightProvider>,
    pub(super) theme: Arc<crate::theme::UiTheme>,
    #[cfg(feature = "hosted-session")]
    pub(super) syntax: Option<Arc<highlighting::RoundSyntax>>,
}

pub(super) type FrameStyles = Arc<Mutex<Arc<Styles>>>;

pub(crate) struct PlainTextHighlighter;

impl reedline::Highlighter for PlainTextHighlighter {
    fn highlight(&self, line: &str, _cursor: usize) -> reedline::StyledText {
        let mut styled = reedline::StyledText::new();
        styled.push((Style::new(), line.to_owned()));
        styled
    }
}

impl<SE: brushx_core::ShellExtensions> reedline::Highlighter for ReedlineHighlighter<SE> {
    fn highlight(&self, line: &str, cursor: usize) -> reedline::StyledText {
        self.highlight_with_hint(line, cursor, None)
    }

    fn highlight_with_hint(
        &self,
        line: &str,
        cursor: usize,
        hint: Option<&str>,
    ) -> reedline::StyledText {
        let styles = crate::session::lock(&self.frame_styles).clone();
        if !styles.syntax_highlighting.unwrap_or(self.enabled) {
            return reedline::Highlighter::highlight(&PlainTextHighlighter, line, cursor);
        }
        let context = hint.map_or(Cow::Borrowed(line), |hint| {
            Cow::Owned(line.to_owned() + hint)
        });
        let highlight_live = || {
            let shell = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(self.shell.lock())
            });
            highlighting::highlight_command(shell.as_ref(), &context, cursor)
        };
        #[cfg(feature = "hosted-session")]
        let highlighted = styles
            .syntax
            .as_deref()
            .map_or_else(highlight_live, |syntax| {
                highlighting::highlight_from(syntax, &context, cursor)
            });
        #[cfg(not(feature = "hosted-session"))]
        let highlighted = highlight_live();

        let spans = highlighted
            .spans()
            .iter()
            .take_while(|span| span.range.start < line.len())
            .map(|span| {
                highlighting::HighlightSpan::new(
                    span.range.start..span.range.end.min(line.len()),
                    span.kind,
                )
            })
            .collect::<Vec<_>>();
        let mut overlays = Vec::new();
        for provider in &styles.providers {
            match provider(line, &spans) {
                Ok(styles)
                    if styles
                        .iter()
                        .all(|span| line.get(span.range.clone()).is_some()) =>
                {
                    overlays.extend(styles);
                }
                Ok(_) => tracing::debug!("interactive highlighter supplied invalid byte ranges"),
                Err(error) => tracing::debug!("interactive highlight provider failed: {error}"),
            }
        }

        let mut styled = reedline::StyledText::new();
        if overlays.is_empty() {
            for span in spans {
                if let Some(text) = line.get(span.range) {
                    styled.push((
                        styles.theme.syntax_style(span.kind, self.italics),
                        text.to_owned(),
                    ));
                }
            }
            return styled;
        }
        let mut boundaries = vec![0, line.len()];
        boundaries.extend(
            spans
                .iter()
                .flat_map(|span| [span.range.start, span.range.end]),
        );
        boundaries.extend(
            overlays
                .iter()
                .flat_map(|span| [span.range.start, span.range.end]),
        );
        boundaries.sort_unstable();
        boundaries.dedup();
        for (start, end) in boundaries
            .iter()
            .copied()
            .zip(boundaries.iter().copied().skip(1))
        {
            if let Some(text) = line.get(start..end) {
                let style = overlays
                    .iter()
                    .rev()
                    .find(|span| span.range.contains(&start))
                    .map_or_else(
                        || {
                            let kind = spans
                                .iter()
                                .find(|span| span.range.contains(&start))
                                .map_or(highlighting::HighlightKind::Default, |span| span.kind);
                            styles.theme.syntax_style(kind, self.italics)
                        },
                        |span| span.style,
                    );
                styled.push((style, text.to_owned()));
            }
        }
        styled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reedline::Highlighter;

    #[test]
    fn plain_text_highlighter_uses_terminal_default_colors() {
        let styled = PlainTextHighlighter.highlight("echo hello", 0);

        assert_eq!(styled.buffer.len(), 1);
        assert_eq!(styled.buffer[0].0.foreground, None);
        assert_eq!(styled.buffer[0].0.background, None);
        assert_eq!(styled.buffer[0].1, "echo hello");
    }
}
