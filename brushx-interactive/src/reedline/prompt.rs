//! Renders the prepared shell prompt and host display for each Reedline frame.

use crate::input_backend::InteractivePrompt;

impl reedline::Prompt for InteractivePrompt {
    fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
        // [Workaround: see https://github.com/nushell/reedline/issues/707]
        // If the prompt starts with a newline character, then there's a chance
        // that it won't be rendered correctly. For this specific case, insert
        // an extra space character before the newline.
        if self.prompt.starts_with('\n') {
            std::format!(" {}", self.prompt).into()
        } else {
            self.prompt.as_str().into()
        }
    }

    fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
        self.alt_side_prompt.as_str().into()
    }

    // N.B. For now, we don't support prompt indicators.
    fn render_prompt_indicator(
        &self,
        _prompt_mode: reedline::PromptEditMode,
    ) -> std::borrow::Cow<'_, str> {
        "".into()
    }

    fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
        self.continuation_prompt.as_str().into()
    }

    fn render_prompt_history_search_indicator(
        &self,
        history_search: reedline::PromptHistorySearch,
    ) -> std::borrow::Cow<'_, str> {
        match history_search.status {
            reedline::PromptHistorySearchStatus::Passing => {
                if history_search.term.is_empty() {
                    "(rev search) ".into()
                } else {
                    std::format!("(rev search: {}) ", history_search.term).into()
                }
            }
            reedline::PromptHistorySearchStatus::Failing => {
                std::format!("(failing rev search: {}) ", history_search.term).into()
            }
        }
    }

    fn get_prompt_color(&self) -> reedline::Color {
        reedline::Color::Default
    }

    fn get_prompt_multiline_color(&self) -> nu_ansi_term::Color {
        nu_ansi_term::Color::LightBlue
    }

    fn get_indicator_color(&self) -> reedline::Color {
        reedline::Color::Cyan
    }

    fn get_prompt_right_color(&self) -> reedline::Color {
        reedline::Color::Fixed(5)
    }

    fn right_prompt_on_last_line(&self) -> bool {
        false
    }
}

/// Adds the configured Readline mode indicator to the beginning of the prompt.
pub(super) struct ReadlinePrompt<'a> {
    pub prompt: &'a InteractivePrompt,
    pub options: &'a brushx_core::ReadlineOptions,
    pub keymaps: &'a tokio::sync::Mutex<super::edit_mode::BindingMaps>,
    pub expand_continuation: &'a (dyn Fn() -> Result<String, crate::ShellError> + Sync),
    pub continuation: std::cell::RefCell<Option<Result<String, crate::ShellError>>>,
    pub lazy_continuation: bool,
    pub host_prompt: Option<(
        &'a std::sync::Mutex<crate::session::PromptOverride>,
        &'a crate::session::SessionExtensions,
    )>,
    pub frame_styles: &'a super::highlighter::FrameStyles,
    pub session_snapshot: Option<&'a crate::session::SessionSnapshot>,
    pub analyze: &'a super::presentation::AnalyzeFrame<'a>,
    pub presentation: std::cell::RefCell<super::presentation::FramePresentation>,
    pub syntax_enabled: bool,
    pub hint_style: nu_ansi_term::Style,
    pub display: std::cell::RefCell<crate::session::PromptOverride>,
    pub theme: std::sync::Arc<crate::theme::UiTheme>,
    pub style_prompt: bool,
    pub fill_submitted_input_background: bool,
    #[cfg(feature = "hosted-session")]
    pub round_syntax: Option<&'a std::sync::Arc<crate::highlighting::RoundSyntax>>,
}

impl ReadlinePrompt<'_> {
    fn styled<'a>(
        &self,
        role: &str,
        base: nu_ansi_term::Style,
        text: std::borrow::Cow<'a, str>,
    ) -> std::borrow::Cow<'a, str> {
        let patch = self.theme.overrides(role);
        if self.style_prompt && patch != crate::theme::StylePatch::default() && !text.is_empty() {
            patch.apply(base).paint(text).to_string().into()
        } else {
            text
        }
    }

    #[cfg(feature = "hosted-session")]
    pub(super) fn transient_prompt(
        &self,
        signal: &std::io::Result<reedline::Signal>,
    ) -> Option<String> {
        match signal {
            Ok(reedline::Signal::Success(_)) => self.display.borrow().transient.clone(),
            _ => None,
        }
    }

    pub fn continuation_error(self) -> crate::ShellError {
        match self.continuation.into_inner() {
            Some(Err(error)) => error,
            _ => crate::ShellError::UnexpectedInputFailure,
        }
    }
}

fn mode_text(text: &str) -> String {
    use brushx_parser::readline_binding::{KeySequenceItem, parse_key_sequence};

    let Ok(sequence) = parse_key_sequence(text) else {
        return text.to_owned();
    };
    let bytes: Vec<_> = sequence
        .0
        .into_iter()
        .filter_map(|item| match item {
            KeySequenceItem::Byte(byte) if !matches!(byte, 1 | 2) => Some(byte),
            _ => None,
        })
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

impl reedline::Prompt for ReadlinePrompt<'_> {
    #[cfg(feature = "hosted-session")]
    fn terminal_resized(&self) {
        if self.host_prompt.is_some() {
            self.presentation.borrow_mut().request_refresh();
        }
    }

    #[cfg(feature = "hosted-session")]
    fn render_prompt_after_submit(&self) -> Option<String> {
        let display = self.display.borrow();
        display
            .transient
            .clone()
            .map(|left| display.render_left(left))
    }

    fn observes_input_frames(&self) -> bool {
        self.host_prompt.is_some_and(|(_, extensions)| {
            let config = extensions.configuration();
            let enabled = config.active().contributions.iter().any(|(_, bundle)| {
                !bundle.prompt_presentations.is_empty()
                    || !bundle.highlight_presentations.is_empty()
            });
            drop(config);
            enabled
        })
    }

    fn prepare_input_frame(
        &self,
        frame: reedline::PromptInput<'_>,
    ) -> Option<reedline::StyledText> {
        let (_, extensions) = self.host_prompt?;
        let snapshot = self.session_snapshot?;
        let continuation = self
            .continuation
            .borrow()
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .cloned();
        let continuation = if self.lazy_continuation {
            continuation.as_deref()
        } else {
            Some(self.prompt.continuation_prompt.as_str())
        };
        let enabled = crate::session::lock(self.frame_styles)
            .syntax_highlighting
            .unwrap_or(self.syntax_enabled);
        let mut presentation = self.presentation.borrow_mut();
        if std::mem::take(&mut extensions.editor().refresh_presentation) {
            presentation.request_refresh();
        }
        presentation.update(
            frame,
            snapshot,
            crate::presentation::PromptDefaults::new(snapshot, self.prompt, continuation),
            extensions.contributions(),
            self.analyze,
            enabled,
        );
        let display_override = extensions.configuration().active().display.prompt.clone();
        let mut display = self.display.borrow_mut();
        presentation.apply_prompt(&mut display);
        display.overlay(display_override);
        let mut base = self.hint_style;
        base.background = self.input_background();
        presentation.style_preview(self.theme.overrides("history.suggestion").apply(base))
    }

    fn style_input_frame(&self, draft: &mut reedline::StyledText) {
        self.presentation.borrow().apply_draft(draft);
    }

    fn input_background(&self) -> Option<nu_ansi_term::Color> {
        self.theme.overrides("input.background").bg
    }

    fn fill_submitted_input_background(&self) -> bool {
        self.fill_submitted_input_background
    }

    fn prepare_render(&self) {
        if let Some((provided, extensions)) = self.host_prompt {
            let mut display = crate::session::lock(provided).clone();
            let configurations = extensions.configuration();
            let config = configurations.active();
            if display.version != config.version {
                // The editing thread will compute the new provider output before
                // its next draw. Meanwhile use the shell's prepared prompt.
                display.left = None;
                display.right = None;
                display.continuation = None;
                #[cfg(feature = "hosted-session")]
                {
                    display.transient = None;
                }
            }
            display.overlay(config.display.prompt.clone());
            let styles = super::highlighter::Styles {
                syntax_highlighting: config.display.syntax_highlighting,
                theme: self.theme.clone(),
                #[cfg(feature = "hosted-session")]
                syntax: self.round_syntax.cloned(),
                providers: config
                    .contributions
                    .iter()
                    .flat_map(|(_, bundle)| bundle.highlights.iter().cloned())
                    .collect(),
            };
            drop(configurations);
            let previous = std::mem::replace(
                &mut *crate::session::lock(self.frame_styles),
                std::sync::Arc::new(styles),
            );
            drop(previous);
            self.display.replace(display);
        }
    }

    fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
        use reedline::{EditMode as _, PromptEditMode, PromptViMode};
        let display = self.display.borrow();
        let replacement = display.left.clone().map(|left| display.render_left(left));
        drop(display);
        let prompt = match replacement {
            Some(value) if value.starts_with('\n') => format!(" {value}").into(),
            Some(value) => value.into(),
            None => self.prompt.render_prompt_left(),
        };
        let prompt = self.styled("prompt.left", nu_ansi_term::Color::Default.normal(), prompt);
        if !self.options.show_mode_in_prompt {
            return prompt;
        }
        let mode = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(self.keymaps.lock())
                .edit_mode()
        });
        let indicator = match mode {
            PromptEditMode::Vi(PromptViMode::Insert) => &self.options.vi_ins_mode_string,
            PromptEditMode::Vi(_) => &self.options.vi_cmd_mode_string,
            _ => &self.options.emacs_mode_string,
        };
        let indicator = self.styled(
            "prompt.indicator",
            nu_ansi_term::Color::Cyan.normal(),
            mode_text(indicator).into(),
        );
        format!("{indicator}{prompt}").into()
    }

    fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
        let text = self.display.borrow().right.clone().map_or_else(
            || self.prompt.render_prompt_right(),
            std::borrow::Cow::Owned,
        );
        self.styled("prompt.right", nu_ansi_term::Color::Fixed(5).normal(), text)
    }

    fn render_prompt_indicator(&self, mode: reedline::PromptEditMode) -> std::borrow::Cow<'_, str> {
        self.prompt.render_prompt_indicator(mode)
    }

    fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
        let text = if let Some(value) = self.display.borrow().continuation.clone() {
            value.into()
        } else if !self.lazy_continuation {
            self.prompt.render_prompt_multiline_indicator()
        } else {
            self.continuation
                .borrow()
                .as_ref()
                .and_then(|result| result.as_ref().ok())
                .map_or_else(|| "> ".into(), |value| value.clone().into())
        };
        self.styled(
            "prompt.continuation",
            nu_ansi_term::Color::LightBlue.normal(),
            text,
        )
    }

    fn on_incomplete_submit(&self) -> bool {
        if !self.lazy_continuation {
            return true;
        }
        let result = (self.expand_continuation)();
        let keep_reading = result.is_ok();
        self.continuation.replace(Some(result));
        keep_reading
    }

    fn render_prompt_history_search_indicator(
        &self,
        search: reedline::PromptHistorySearch,
    ) -> std::borrow::Cow<'_, str> {
        self.prompt.render_prompt_history_search_indicator(search)
    }

    fn get_prompt_color(&self) -> reedline::Color {
        self.prompt.get_prompt_color()
    }

    fn get_prompt_multiline_color(&self) -> nu_ansi_term::Color {
        self.prompt.get_prompt_multiline_color()
    }

    fn get_indicator_color(&self) -> reedline::Color {
        self.prompt.get_indicator_color()
    }

    fn get_prompt_right_color(&self) -> reedline::Color {
        self.prompt.get_prompt_right_color()
    }

    fn right_prompt_on_last_line(&self) -> bool {
        self.prompt.right_prompt_on_last_line()
    }
}
