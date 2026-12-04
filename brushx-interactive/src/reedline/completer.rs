//! Adapts shell and host completion candidates for Reedline.

use std::borrow::BorrowMut;

use crate::session::{
    CompletionCandidate, ConfigVersion, EditSnapshot, SessionContributions, SessionExtensions,
};
use crate::{completion, refs};

pub(crate) struct ReedlineCompleter<SE: brushx_core::ShellExtensions> {
    pub shell: refs::ShellRef<SE>,
    pub extensions: super::input_backend::ActiveExtensions,
    pub(super) frame_styles: super::highlighter::FrameStyles,
}

impl<SE: brushx_core::ShellExtensions> reedline::Completer for ReedlineCompleter<SE> {
    fn complete(&mut self, line: &str, pos: usize) -> reedline::CompletionResult {
        let suggestions = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(self.complete_async(line, pos))
        });
        reedline::CompletionResult::fresh(suggestions)
    }
}

impl<SE: brushx_core::ShellExtensions> ReedlineCompleter<SE> {
    async fn complete_async(&self, line: &str, pos: usize) -> Vec<reedline::Suggestion> {
        let request = CompletionRequest::capture(&self.extensions, line, pos);
        let mut shell_guard = self.shell.lock().await;
        let shell = shell_guard.borrow_mut().as_mut();
        let completions = completion::complete_async(shell, line, pos).await;

        // We're done with the shell, so drop it eagerly.
        drop(shell_guard);

        let insertion_index = completions.insertion_index;
        let delete_count = completions.delete_count;
        let options = completions.options;
        let theme = crate::session::lock(&self.frame_styles).theme.clone();

        let mut suggestions: Vec<_> = completions
            .candidates
            .into_iter()
            .map(|candidate| {
                Self::to_suggestion(
                    line,
                    candidate,
                    insertion_index,
                    delete_count,
                    &options,
                    &theme,
                )
            })
            .collect();
        if let Some(request) = request {
            let original = suggestions
                .iter()
                .map(|value| {
                    let mut text = value.value.clone();
                    if value.append_whitespace {
                        text.push(' ');
                    }
                    CompletionCandidate::new(value.span.start..value.span.end, text)
                })
                .collect::<Vec<_>>();
            let Some(candidates) = request.finish(original.clone()) else {
                return Vec::new();
            };
            suggestions = candidates
                .into_iter()
                .map(|candidate| {
                    if let Some(index) = original.iter().position(|item| *item == candidate)
                        && let Some(suggestion) = suggestions.get(index)
                    {
                        return suggestion.clone();
                    }
                    reedline::Suggestion {
                        value: candidate.text,
                        span: reedline::Span {
                            start: candidate.replacement.start,
                            end: candidate.replacement.end,
                        },
                        ..reedline::Suggestion::default()
                    }
                })
                .collect();
        }
        suggestions
    }

    #[allow(
        clippy::string_slice,
        reason = "all indices + counts are expected to be at char boundaries"
    )]
    fn to_suggestion(
        line: &str,
        mut candidate: String,
        mut insertion_index: usize,
        mut delete_count: usize,
        options: &brushx_core::completion::ProcessingOptions,
        theme: &crate::theme::UiTheme,
    ) -> reedline::Suggestion {
        let mut style = None;

        // Special handling for filename completions.
        if options.treat_as_filenames {
            if brushx_core::sys::fs::ends_with_path_separator(&candidate) {
                style = Some(theme.directory_style());
            }

            if insertion_index + delete_count <= line.len() {
                let removed = &line[insertion_index..insertion_index + delete_count];
                if let Some(last_sep_index) = brushx_core::sys::fs::rfind_path_separator(removed) {
                    if candidate.starts_with(removed) {
                        candidate = candidate.split_off(last_sep_index + 1);
                        insertion_index += last_sep_index + 1;
                        delete_count -= last_sep_index + 1;
                    }
                }
            }
        }

        // See if there's whitespace at the end.
        let append_whitespace = candidate.ends_with(' ');
        if append_whitespace {
            candidate.pop();
        }

        reedline::Suggestion {
            value: candidate,
            description: None,
            style,
            extra: None,
            span: reedline::Span {
                start: insertion_index,
                end: insertion_index + delete_count,
            },
            match_indices: None,
            display_override: None,
            append_whitespace,
        }
    }
}

pub(super) struct CompletionRequest {
    extensions: SessionExtensions,
    configuration: ConfigVersion,
    edit: EditSnapshot,
    bundles: Vec<std::sync::Arc<SessionContributions>>,
}

impl CompletionRequest {
    pub(super) fn capture(
        active: &super::input_backend::ActiveExtensions,
        text: &str,
        cursor: usize,
    ) -> Option<Self> {
        let extensions = crate::session::lock(active).clone()?;
        let edit = extensions.edit_snapshot()?;
        if edit.text != text || edit.cursor != cursor {
            return None;
        }
        let (configuration, bundles) = extensions.contributions();
        Some(Self {
            extensions,
            configuration,
            edit,
            bundles,
        })
    }

    pub(super) fn finish(
        self,
        mut candidates: Vec<CompletionCandidate>,
    ) -> Option<Vec<CompletionCandidate>> {
        for provider in self.bundles.iter().flat_map(|bundle| &bundle.completions) {
            match provider(&self.edit, &candidates) {
                Ok(replacement)
                    if replacement.iter().all(|candidate| {
                        self.edit.text.get(candidate.replacement.clone()).is_some()
                    }) =>
                {
                    candidates = replacement;
                }
                Ok(_) => {
                    tracing::debug!("interactive completion provider supplied invalid byte ranges");
                }
                Err(error) => tracing::debug!("interactive completion provider failed: {error}"),
            }
        }
        let configuration = self.extensions.configuration();
        let mut editor = self.extensions.editor();
        if configuration.active().version != self.configuration
            || editor
                .snapshot
                .as_ref()
                .is_none_or(|edit| edit.version != self.edit.version)
        {
            return None;
        }
        editor.offer_completions(self.configuration, candidates.iter().cloned());
        drop(editor);
        drop(configuration);
        Some(candidates)
    }
}
