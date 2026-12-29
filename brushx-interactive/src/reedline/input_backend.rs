//! Drives the Reedline editor and bridges its events to the interactive session.

use nu_ansi_term::Style;
use reedline::MenuBuilder;

use super::{completer, edit_mode, highlighter, history, readline, validator};
use crate::session::{
    ConfigVersion, EditAction, EditSnapshot, HostKeySequenceMatch, InputRoundId, InputSource,
    KeyDecision, KeyHandler, PromptOverride, RestartDraft, SessionExtensions, SessionSnapshot,
    SubmissionMetadata, UpdateStatus,
};
use crate::{
    EditorReadOptions, EditorReadResult, InputBackend, ReadResult, ShellError,
    input_backend::InteractivePrompt, refs,
};

/// Represents an interactive shell capable of taking commands from standard input
/// and reporting results to standard output and standard error streams.
pub struct ReedlineInputBackend {
    reedline: Option<reedline::Reedline>,
    readline_session: readline::Session,
    keymaps: std::sync::Arc<tokio::sync::Mutex<edit_mode::BindingMaps>>,
    allow_bracketed_paste: bool,
    allow_color: bool,
    fill_submitted_input_background: bool,
    syntax_enabled: bool,
    hint_style: Style,
    extensions: Option<SessionExtensions>,
    submission: Option<SubmissionMetadata>,
    #[cfg(feature = "hosted-session")]
    transient_prompt: Option<String>,
    active_extensions: ActiveExtensions,
    frame_styles: highlighter::FrameStyles,
    terminal_input: std::sync::Arc<std::sync::Mutex<super::terminal_input::TerminalInput>>,
    hosted: bool,
}

pub(super) type ActiveExtensions = std::sync::Arc<std::sync::Mutex<Option<SessionExtensions>>>;

pub(super) const COMPLETION_MENU_NAME: &str = "completion_menu";
pub(super) const RELOAD_INPUTRC: &str = "\0brushx:reload-inputrc";

fn completion_menu_text_style() -> Style {
    Style::new()
}

fn completion_menu_selected_text_style() -> Style {
    Style::new().bold().reverse()
}

fn completion_menu_match_text_style() -> Style {
    Style::new().underline()
}

fn completion_menu_selected_match_text_style() -> Style {
    completion_menu_selected_text_style().underline()
}

fn history_hint_style(italics: bool) -> Style {
    crate::styles::with_optional_italics(Style::new().dimmed(), italics)
}

struct TerminalModes(Vec<u8>);

impl TerminalModes {
    fn enter(options: &brushx_core::ReadlineOptions) -> std::io::Result<Self> {
        use std::io::Write as _;
        let (enter, leave) = brushx_core::sys::input::readline_terminal_modes(
            options.enable_keypad,
            options.enable_meta_key,
        );
        let guard = Self(leave);
        let mut terminal = std::io::stderr().lock();
        terminal.write_all(&enter)?;
        terminal.flush()?;
        Ok(guard)
    }
}

impl Drop for TerminalModes {
    fn drop(&mut self) {
        use std::io::Write as _;
        let mut terminal = std::io::stderr().lock();
        let _ = terminal.write_all(&self.0).and_then(|()| terminal.flush());
    }
}

fn active_region_color(setting: Option<&str>, default: &str) -> String {
    use brushx_parser::readline_binding::{KeySequenceItem, parse_key_sequence};

    setting
        .and_then(|value| parse_key_sequence(value).ok())
        .map(|seq| {
            seq.0
                .into_iter()
                .filter_map(|item| match item {
                    KeySequenceItem::Byte(byte) => Some(byte),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .unwrap_or_else(|| default.to_owned())
}

impl ReedlineInputBackend {
    /// Returns a new interactive shell instance, created with the provided options.
    ///
    /// # Arguments
    ///
    /// * `options` - Options for creating the input backend.
    /// * `shell_ref` - Shell that the backend will be used with.
    pub fn new(
        options: &crate::UIOptions,
        shell_ref: &refs::ShellRef<impl brushx_core::ShellExtensions>,
    ) -> Result<Self, ShellError> {
        // Set up key bindings.
        let key_bindings =
            compose_key_bindings(COMPLETION_MENU_NAME, options.history_suggestion_navigation);

        // Set up mutable edit mode.
        let navigation = history::Navigation::default();
        let readline_session = readline::Session::new(
            options.history_suggestion_navigation,
            options.history_navigation_dedup,
            navigation.clone(),
        );
        let mutable_edit_mode =
            edit_mode::MutableEditMode::new(key_bindings, readline_session.clone());
        let updatable_bindings = mutable_edit_mode.bindings();

        // Create helper objects that implement reedline traits; each will
        // hold a reference to the shell.
        let active_extensions = std::sync::Arc::new(std::sync::Mutex::new(None));
        let frame_styles = highlighter::FrameStyles::default();
        let completer = completer::ReedlineCompleter {
            shell: shell_ref.clone(),
            extensions: active_extensions.clone(),
            frame_styles: frame_styles.clone(),
        };
        let validator = validator::ReedlineValidator {
            shell: shell_ref.clone(),
        };
        let syntax_highlighter = highlighter::ReedlineHighlighter {
            shell: shell_ref.clone(),
            italics: options.italics,
            enabled: !options.disable_highlighting,
            frame_styles: frame_styles.clone(),
        };
        let history = history::ReedlineHistory {
            shell: shell_ref.clone(),
            navigation,
            dedup: options.history_navigation_dedup,
        };

        // Set up completion menu. Set an empty marker to avoid the
        // line's text horizontally shifting around during/after completion.
        // We set a max column count of 10 to ensure it's larger than the
        // hard-coded default (4 last we checked); if there's not enough
        // horizontal space in the terminal to fit that many columns, given
        // the actual text to be displayed, it will get effectively dereased
        // anyhow.
        let completion_menu = Box::new(
            reedline::ColumnarMenu::default()
                .with_name(COMPLETION_MENU_NAME)
                .with_marker("")
                .with_columns(10)
                // Like readline, hand completion the whole line, not just the text before
                // the cursor: completion functions see the words after the cursor (e.g. in
                // COMP_WORDS), and candidates completed mid-line don't get a trailing space.
                .with_input_mode(reedline::InputMode::FullBuffer)
                .with_text_style(completion_menu_text_style())
                .with_match_text_style(completion_menu_match_text_style())
                .with_selected_text_style(completion_menu_selected_text_style())
                .with_selected_match_text_style(completion_menu_selected_match_text_style()),
        );

        let hinter = readline::HistoryHinter::new(
            readline_session.clone(),
            history_hint_style(options.italics),
            frame_styles.clone(),
        );

        // Instantiate reedline with some defaults and hand it ownership of
        // the helpers.
        let mut reedline = reedline::Reedline::create()
            .with_ansi_colors(!options.disable_color)
            .use_bracketed_paste(!options.disable_bracketed_paste)
            .with_completer(Box::new(completer))
            .with_quick_completions(true)
            .with_partial_completions(true)
            .with_validator(Box::new(validator))
            .with_hinter(Box::new(hinter))
            .with_menu(reedline::ReedlineMenu::EngineCompleter(completion_menu))
            .with_edit_mode(Box::new(mutable_edit_mode))
            .with_ordered_input(true)
            .with_break_signal(crate::hangup::signal())
            .with_history(Box::new(history));

        // Override Reedline's default example highlighter, which hard-codes white as the
        // neutral input color. When syntax highlighting is disabled we still install a plain
        // highlighter so typed text follows the terminal's default foreground color.
        if !options.disable_color {
            reedline = reedline.with_highlighter(Box::new(syntax_highlighter));
        }

        reedline = readline::install(
            reedline,
            shell_ref,
            &readline_session,
            !options.disable_color,
            &active_extensions,
        );

        let mut shell = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(shell_ref.lock())
        });

        shell.set_key_bindings(Some(updatable_bindings.clone()));
        drop(shell);

        Ok(Self {
            reedline: Some(reedline),
            readline_session,
            active_extensions,
            frame_styles,
            extensions: None,
            submission: None,
            #[cfg(feature = "hosted-session")]
            transient_prompt: None,
            keymaps: updatable_bindings,
            allow_bracketed_paste: !options.disable_bracketed_paste,
            allow_color: !options.disable_color,
            fill_submitted_input_background: options.fill_submitted_input_background,
            syntax_enabled: !options.disable_highlighting,
            hint_style: history_hint_style(options.italics),
            terminal_input: std::sync::Arc::new(std::sync::Mutex::new(
                super::terminal_input::TerminalInput::new(std::time::Duration::from_millis(500)),
            )),
            hosted: false,
        })
    }

    /// Uses a host event source instead of reading physical terminal input. Use
    /// `SessionExtensions::watch_editor_frames` to receive display updates.
    #[must_use]
    pub fn with_host_input(
        mut self,
        size: (u16, u16),
        input: impl FnMut(std::time::Duration) -> std::io::Result<Option<crossterm::event::Event>>
        + Send
        + 'static,
    ) -> Self {
        self.hosted = true;
        if let Some(reedline) = &mut self.reedline {
            let active = self.active_extensions.clone();
            reedline.set_host_display(size, input, move |display| {
                let extensions = crate::session::lock(&active).clone();
                if let Some(extensions) = extensions {
                    extensions.publish_editor_frame(display);
                }
            });
        }
        self
    }
}

impl Drop for ReedlineInputBackend {
    fn drop(&mut self) {
        // It's unpleasant to need to do so, but if we detect a panic in the process of being
        // unwound, then we arrange for our reedline::Reedline instance to *not* get dropped.
        // Without this, then there's a chance that our panic handler emitted important
        // diagnostics to stdout but dropping the Reedline object will end up erasing it
        // when the latter object's internal Painter gets dropped and, in turn, may flush
        // some not-yet-flushed terminal control sequences. This isn't theoretical; we've
        // actively seen this in various cases where a panic occurs with Reedline::read_line()
        // on the stack.
        if std::thread::panicking() {
            let reedline = std::mem::take(&mut self.reedline);
            std::mem::forget(reedline);
        }
    }
}

impl InputBackend for ReedlineInputBackend {
    fn set_session_extensions(&mut self, extensions: Option<SessionExtensions>) {
        if let Some(previous) = &self.extensions {
            previous.set_key_sequence_query(None);
        }
        // Reedline can apply a common prefix and complete again before the
        // session publishes the new draft version. Keep host candidates tied
        // to the draft that their provider saw.
        self.reedline = self
            .reedline
            .take()
            .map(|reedline| reedline.with_partial_completions(extensions.is_none()));
        crate::session::lock(&self.active_extensions).clone_from(&extensions);
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(self.keymaps.lock())
                .set_session_extensions(extensions.clone());
        });
        if let Some(extensions) = &extensions {
            let keymaps = std::sync::Arc::downgrade(&self.keymaps);
            extensions.set_key_sequence_query(Some(std::sync::Arc::new(move |mode, sequence| {
                use brushx_core::interfaces::ReadlineKeymap::{Emacs, ViCommand, ViInsert};
                if !matches!(mode, Emacs | ViInsert | ViCommand) {
                    return None;
                }
                let keymaps = keymaps.upgrade()?;
                Some(keymaps.try_lock().ok()?.key_sequence_status(mode, sequence))
            })));
        }
        if extensions.is_none() {
            *crate::session::lock(&self.frame_styles) = std::sync::Arc::default();
        }
        self.extensions = extensions;
    }

    fn extension_capabilities(&self) -> crate::InputCapabilities {
        crate::InputCapabilities {
            right_prompt: true,
            live_display: true,
            editing: true,
            raw_submission: true,
            restore_draft: true,
            highlight_styles: self.allow_color,
            completion: true,
            host_keys: true,
            host_key_sequences: true,
            restart_input: true,
            input_presentation: true,
        }
    }

    fn expands_continuation_prompt_lazily(&self) -> bool {
        true
    }

    /// Reads a line of input, using the given prompt.
    ///
    /// # Arguments
    ///
    /// * `prompt` - The prompt to display to the user.
    async fn read_line(
        &mut self,
        shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
    ) -> Result<ReadResult, ShellError> {
        self.read_line_with_continuation(shell, prompt, false).await
    }

    async fn read_line_with_continuation(
        &mut self,
        shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
        lazy_continuation: bool,
    ) -> Result<ReadResult, ShellError> {
        let mut options = EditorReadOptions::new(lazy_continuation);
        finished_read(
            self.read_with_host(shell, prompt, &mut options, None, false)
                .await?,
        )
    }

    async fn read_line_in_session(
        &mut self,
        shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
        lazy_continuation: bool,
        snapshot: &SessionSnapshot,
        provided: PromptOverride,
    ) -> Result<ReadResult, ShellError> {
        let mut options = EditorReadOptions::new(lazy_continuation);
        finished_read(
            self.read_with_host(
                shell,
                prompt,
                &mut options,
                Some((snapshot, provided)),
                false,
            )
            .await?,
        )
    }

    async fn read_editor_round(
        &mut self,
        shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
        options: &mut EditorReadOptions,
        snapshot: &SessionSnapshot,
        provided: PromptOverride,
    ) -> Result<EditorReadResult, ShellError> {
        #[cfg(feature = "hosted-session")]
        if let Some(reedline) = &mut self.reedline {
            reedline.defer_submission_prompt(self.fill_submitted_input_background);
        }
        let result = self
            .read_with_host(shell, prompt, options, Some((snapshot, provided)), true)
            .await;
        #[cfg(feature = "hosted-session")]
        if let Some(reedline) = &mut self.reedline {
            reedline.defer_submission_prompt(false);
        }
        result
    }

    #[cfg(feature = "hosted-session")]
    fn take_transient_prompt(&mut self) -> Option<String> {
        self.transient_prompt.take()
    }

    #[cfg(feature = "hosted-session")]
    fn resolve_submission_prompt(&mut self, accepted: bool) -> std::io::Result<()> {
        self.reedline
            .as_mut()
            .map_or(Ok(()), |editor| editor.resolve_submission_prompt(accepted))
    }

    fn take_submission_metadata(&mut self) -> Option<SubmissionMetadata> {
        self.submission.take()
    }

    fn get_read_buffer(&self) -> Option<(String, usize)> {
        self.reedline.as_ref().map(reedline::Reedline::host_buffer)
    }

    fn set_read_buffer(&mut self, buffer: String, cursor: usize) {
        if let Some(reedline) = &mut self.reedline {
            reedline.set_host_buffer(buffer, cursor);
        }
    }
}

fn finished_read(result: EditorReadResult) -> Result<ReadResult, ShellError> {
    match result {
        EditorReadResult::Finished(read) => Ok(read),
        EditorReadResult::Restart => Err(ShellError::UnexpectedInputFailure),
    }
}

impl ReedlineInputBackend {
    async fn read_with_host(
        &mut self,
        shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
        editor_read: &mut EditorReadOptions,
        host_prompt: Option<(&SessionSnapshot, PromptOverride)>,
        allow_restart: bool,
    ) -> Result<EditorReadResult, ShellError> {
        self.submission = None;
        if crate::hangup::requested() {
            return Ok(EditorReadResult::Finished(ReadResult::Eof));
        }

        let (options, raw_input) =
            prepare_read_options(shell, &self.keymaps, &self.readline_session).await;
        let _terminal_modes = self.prepare_terminal_read(&options, raw_input)?;
        let Some(reedline) = &mut self.reedline else {
            return Ok(EditorReadResult::Finished(ReadResult::Eof));
        };
        let theme = self
            .extensions
            .as_ref()
            .map_or_else(std::sync::Arc::default, SessionExtensions::active_theme);
        configure_theme(reedline, &self.frame_styles, &theme);
        let lazy_continuation = editor_read.lazy_continuation;
        let expand_continuation = || {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(prompt.continuation(
                    shell,
                    lazy_continuation,
                    None,
                ))
            })
        };
        let session_snapshot = host_prompt.as_ref().map(|(snapshot, _)| *snapshot);
        let host =
            self.extensions
                .as_ref()
                .zip(host_prompt)
                .map(|(extensions, (snapshot, provided))| {
                    let provided = std::sync::Arc::new(std::sync::Mutex::new(provided));
                    let submitted_raw = install_host_hook(
                        reedline,
                        &self.keymaps,
                        &self.readline_session,
                        options.byte_oriented,
                        (extensions, snapshot, allow_restart),
                        &provided,
                    );
                    (provided, extensions, submitted_raw)
                });
        #[cfg(feature = "hosted-session")]
        let round = host
            .as_ref()
            .and_then(|(_, extensions, _)| extensions.round_snapshot());
        #[cfg(feature = "hosted-session")]
        let round_syntax = round.as_ref().and_then(|round| round.syntax.as_ref());
        let analyze = editor_frame_analyzer(
            shell,
            #[cfg(feature = "hosted-session")]
            round_syntax.map(std::sync::Arc::as_ref),
        );
        let prompt = super::prompt::ReadlinePrompt {
            prompt: &prompt,
            options: &options,
            keymaps: &self.keymaps,
            expand_continuation: &expand_continuation,
            continuation: std::cell::RefCell::new(editor_read.continuation.take().map(Ok)),
            lazy_continuation,
            host_prompt: host
                .as_ref()
                .map(|(provided, extensions, _)| (provided.as_ref(), *extensions)),
            frame_styles: &self.frame_styles,
            session_snapshot,
            analyze: &analyze,
            presentation: std::cell::RefCell::default(),
            syntax_enabled: self.syntax_enabled,
            hint_style: self.hint_style,
            display: std::cell::RefCell::default(),
            theme,
            style_prompt: reedline.effective_ansi_coloring(),
            fill_submitted_input_background: self.fill_submitted_input_background,
            #[cfg(feature = "hosted-session")]
            round_syntax,
        };
        let signal = read_editor(
            reedline,
            &prompt,
            #[cfg(feature = "hosted-session")]
            round.as_ref(),
        );
        #[cfg(feature = "hosted-session")]
        {
            self.transient_prompt = prompt.transient_prompt(&signal);
        }
        let bound_command = matches!(signal, Ok(reedline::Signal::HostCommand(_)));
        let outcome = if matches!(signal, Ok(reedline::Signal::RestartInput)) {
            editor_read.continuation = prompt.continuation.into_inner().and_then(Result::ok);
            Ok(EditorReadResult::Restart)
        } else {
            map_editor_signal(signal, prompt).map(EditorReadResult::Finished)
        };
        let raw = host
            .as_ref()
            .is_some_and(|(_, _, flag)| flag.load(std::sync::atomic::Ordering::Relaxed));
        self.finish_editor_read(bound_command, host.is_some(), raw);
        outcome
    }

    fn finish_editor_read(&mut self, bound_command: bool, had_host: bool, raw: bool) {
        if !bound_command {
            // A shell key binding can inspect the buffer mid-search. A text
            // change from a binding is detected by the editor's text revision.
            self.readline_session.lock().end_history_search();
        }
        if self.hosted {
            if let Some(extensions) = &self.extensions {
                extensions.clear_editor_frame();
            }
        } else {
            super::terminal_input::pause_crossterm_reader();
        }
        self.submission = self
            .extensions
            .as_ref()
            .zip(self.reedline.as_mut())
            .and_then(|(extensions, reedline)| finish_host_read(reedline, extensions, raw));
        if had_host {
            // The last frame and any unhandled key belong to the read that just ended.
            let styles = std::mem::take(&mut *crate::session::lock(&self.frame_styles));
            let key = take_host_key(&self.keymaps);
            let sequence = with_keymaps(&self.keymaps, edit_mode::BindingMaps::take_host_sequence);
            drop((styles, key, sequence));
        }
    }

    fn prepare_terminal_read(
        &mut self,
        options: &brushx_core::ReadlineOptions,
        raw_input: bool,
    ) -> Result<Option<TerminalModes>, ShellError> {
        if let Some(enabled) = options.enable_bracketed_paste {
            self.reedline = self.reedline.take().map(|reedline| {
                reedline.use_bracketed_paste(enabled && self.allow_bracketed_paste)
            });
        }
        let Some(reedline) = &mut self.reedline else {
            return Ok(None);
        };
        configure_editor(
            reedline,
            &self.terminal_input,
            options,
            raw_input,
            self.hosted,
        );
        (!self.hosted)
            .then(|| TerminalModes::enter(options))
            .transpose()
            .map_err(ShellError::InputError)
    }
}

fn read_editor(
    reedline: &mut reedline::Reedline,
    prompt: &dyn reedline::Prompt,
    #[cfg(feature = "hosted-session")] round: Option<
        &std::sync::Arc<crate::session::InputRoundSnapshot>,
    >,
) -> std::io::Result<reedline::Signal> {
    #[cfg(feature = "hosted-session")]
    if let Some(round) = round {
        let validator =
            reedline.replace_validator(Some(Box::new(validator::RoundValidator(round.clone()))));
        let signal = reedline.read_line(prompt);
        reedline.replace_validator(validator);
        return signal;
    }
    reedline.read_line(prompt)
}

#[cfg_attr(
    not(feature = "hosted-session"),
    allow(
        clippy::elidable_lifetime_names,
        reason = "ties both inputs together with hosted sessions"
    )
)]
fn editor_frame_analyzer<'a, SE: brushx_core::ShellExtensions>(
    shell: &'a crate::ShellRef<SE>,
    #[cfg(feature = "hosted-session")] syntax: Option<&'a crate::highlighting::RoundSyntax>,
) -> impl Fn(&crate::presentation::PresentationInput, bool, bool) -> crate::presentation::FrameAnalysis
+ Sync
+ 'a {
    move |input, preview, ast| {
        #[cfg(feature = "hosted-session")]
        if let Some(syntax) = syntax {
            return crate::presentation::FrameAnalysis::analyze_round(syntax, input, preview, ast);
        }
        tokio::task::block_in_place(|| {
            let shell = tokio::runtime::Handle::current().block_on(shell.lock());
            crate::presentation::FrameAnalysis::analyze(shell.as_ref(), input, preview, ast)
        })
    }
}

fn configure_theme(
    reedline: &mut reedline::Reedline,
    frame_styles: &highlighter::FrameStyles,
    theme: &std::sync::Arc<crate::theme::UiTheme>,
) {
    // Even direct backend reads share a single theme across all renderers.
    let previous = std::mem::replace(
        &mut *crate::session::lock(frame_styles),
        std::sync::Arc::new(highlighter::Styles {
            theme: theme.clone(),
            ..highlighter::Styles::default()
        }),
    );
    drop(previous);
    let resolver: Option<reedline::MenuStyleResolver> = [
        "completion.match",
        "completion.selected",
        "completion.selected_match",
    ]
    .iter()
    .any(|role| theme.overrides(role) != crate::theme::StylePatch::default())
    .then(|| {
        let theme = theme.clone();
        let resolver: reedline::MenuStyleResolver =
            std::sync::Arc::new(move |style, selected, matched| {
                theme.completion_style(style, selected, matched)
            });
        resolver
    });
    reedline.set_menu_text_styles(
        COMPLETION_MENU_NAME,
        reedline::MenuTextStyle {
            text_style: theme
                .overrides("completion.item")
                .apply(completion_menu_text_style()),
            description_style: theme
                .overrides("completion.description")
                .apply(Style::new().fg(nu_ansi_term::Color::Yellow)),
            match_style: completion_menu_match_text_style(),
            selected_text_style: completion_menu_selected_text_style(),
            selected_match_style: completion_menu_selected_match_text_style(),
        },
        resolver,
    );
    let search = theme.overrides("history.search_match");
    reedline.set_host_selection_styles(
        theme
            .overrides("input.selection")
            .apply(Style::new().on(nu_ansi_term::Color::LightGray)),
        (search != crate::theme::StylePatch::default())
            .then(|| search.apply(Style::new().reverse())),
    );
}

fn finish_host_read(
    reedline: &mut reedline::Reedline,
    extensions: &SessionExtensions,
    raw: bool,
) -> Option<SubmissionMetadata> {
    reedline.set_host_edit_hook(None);
    reedline.capture_submit_cursor(false);
    let mut state = extensions.editor();
    let submission = reedline.take_submit_cursor().map(|cursor| {
        let source = if raw {
            InputSource::Raw
        } else {
            InputSource::Enter
        };
        SubmissionMetadata::new(source, state.version, cursor)
    });
    state.end_read();
    drop(state);
    submission
}

fn map_editor_signal(
    signal: std::io::Result<reedline::Signal>,
    prompt: super::prompt::ReadlinePrompt<'_>,
) -> Result<ReadResult, ShellError> {
    match signal {
        Ok(reedline::Signal::Success(s)) => Ok(ReadResult::Input(s)),
        Ok(reedline::Signal::CtrlC(_)) => Ok(ReadResult::Interrupted),
        Ok(reedline::Signal::CtrlD) => Ok(ReadResult::Eof),
        Ok(reedline::Signal::ContinuationAborted) => Err(prompt.continuation_error()),
        Ok(reedline::Signal::HostCommand(cmd)) if cmd == RELOAD_INPUTRC => {
            let command = prompt
                .options
                .init_file
                .as_ref()
                .and_then(|path| path.to_str())
                .map_or_else(String::new, |path| {
                    format!(
                        "builtin bind -f {}",
                        brushx_core::escape::single_quote(path)
                    )
                });
            Ok(ReadResult::BoundCommand(command))
        }
        Ok(reedline::Signal::ExternalBreak(_)) => Ok(ReadResult::Eof),
        Ok(reedline::Signal::HostCommand(cmd)) => Ok(ReadResult::BoundCommand(cmd)),
        Ok(_) => Err(ShellError::UnexpectedInputFailure),
        Err(err) => Err(ShellError::InputError(err)),
    }
}

async fn prepare_read_options(
    shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
    keymaps: &tokio::sync::Mutex<edit_mode::BindingMaps>,
    readline_session: &readline::Session,
) -> (brushx_core::ReadlineOptions, bool) {
    let shell = shell.lock().await;
    let options = shell.readline_options().clone();
    let raw_input = {
        let mut keymaps = keymaps.lock().await;
        keymaps.sync_shell_mode(shell.options().vi_mode);
        keymaps.set_chord_timeout(options.keyseq_timeout);
        keymaps.set_terminal_options(&options)
    };
    let utf8_locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .find_map(|name| shell.env_str(name).filter(|value| !value.is_empty()))
        .is_none_or(|locale| {
            let locale = locale.to_ascii_lowercase();
            locale.contains("utf-8") || locale.contains("utf8")
        });
    readline_session.lock().begin(options.clone(), utf8_locale);
    drop(shell);
    (options, raw_input)
}

fn configure_editor(
    reedline: &mut reedline::Reedline,
    terminal_input: &std::sync::Arc<std::sync::Mutex<super::terminal_input::TerminalInput>>,
    options: &brushx_core::ReadlineOptions,
    raw_input: bool,
    hosted: bool,
) {
    let interrupt_byte = if hosted {
        None
    } else {
        brushx_core::sys::input::readline_terminal_keys()
            .into_iter()
            .find_map(|(byte, function)| function.is_none().then_some(byte))
    };
    if !hosted {
        super::terminal_input::attach(
            reedline,
            terminal_input,
            raw_input,
            std::time::Duration::from_millis(options.keyseq_timeout),
        );
    }
    reedline.set_editable_history(true);
    reedline.set_byte_oriented(options.byte_oriented);
    reedline.set_line_display(reedline::LineDisplay {
        horizontal_scroll: options.horizontal_scroll_mode,
        echo_interrupt: options
            .echo_control_characters
            .then(|| char::from(interrupt_byte.unwrap_or(3) ^ 0x40)),
        blink_matching_bracket: options.blink_matching_paren,
        active_region: options.enable_active_region.unwrap_or(true).then(|| {
            let (start, end) = brushx_core::sys::input::readline_terminal_standout();
            (
                active_region_color(options.active_region_start_color.as_deref(), &start),
                active_region_color(options.active_region_end_color.as_deref(), &end),
            )
        }),
        mark_modified_history: options.mark_modified_lines,
        accept_history_search: true,
        revert_history_on_submit: options.revert_all_at_newline,
    });
}

fn install_host_hook(
    reedline: &mut reedline::Reedline,
    keymaps: &std::sync::Arc<tokio::sync::Mutex<edit_mode::BindingMaps>>,
    readline_session: &readline::Session,
    byte_oriented: bool,
    session: (&SessionExtensions, &SessionSnapshot, bool),
    provided: &std::sync::Arc<std::sync::Mutex<PromptOverride>>,
) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let submitted_raw = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (extensions, snapshot, allow_restart) = session;
        let repaint = reedline.repaint_signal();
        let mut state = extensions.editor();
        let wake = repaint.clone();
        state.wake = Some(std::sync::Arc::new(move || wake.request_repaint()));
        if allow_restart {
            state.next_round += 1;
            state.round = Some(InputRoundId(extensions.id(), state.next_round));
        }
        publish_edit(&mut state, reedline, byte_oriented);
        drop(state);

        reedline.capture_submit_cursor(true);
        let extensions = extensions.clone();
        let snapshot = snapshot.clone();
        let provided = provided.clone();
        let keymaps = keymaps.clone();
        let readline_session = readline_session.clone();
        let submitted_raw = submitted_raw.clone();
        reedline.set_host_edit_action_hook(Some(Box::new(move |reedline| {
            let version = crate::session::lock(&provided).version;
            if version != extensions.active_config_version() {
                let mut new_prompt = extensions.prompt(&snapshot);
                let mut provided = crate::session::lock(&provided);
                new_prompt.decoration.clone_from(&provided.decoration);
                *provided = new_prompt;
                drop(provided);
                reedline.dismiss_host_completions();
                readline_session.lock().invalidate_completion();
                repaint.request_repaint();
            }
            let mut raw = process_host_actions(&extensions, reedline, byte_oriented);
            if !raw && let Some(submit) = dispatch_host_sequence(&extensions, &keymaps) {
                raw = process_host_actions(&extensions, reedline, byte_oriented) || submit;
            }
            if !raw && let Some(submit) = dispatch_host_key(&extensions, &keymaps) {
                // A key callback can enqueue an edit. Apply it before accepting another key.
                raw = submit || process_host_actions(&extensions, reedline, byte_oriented);
            }
            submitted_raw.store(raw, std::sync::atomic::Ordering::Relaxed);
            if raw {
                reedline::HostEditAction::SubmitRaw
            } else {
                take_input_restart(&extensions, reedline, || {
                    with_keymaps(&keymaps, |maps| {
                        reedline::EditMode::reset_input(maps, false);
                    });
                })
            }
        })));
    }
    submitted_raw
}

fn take_input_restart(
    extensions: &SessionExtensions,
    reedline: &mut reedline::Reedline,
    discard_pending_keys: impl FnOnce(),
) -> reedline::HostEditAction {
    let mut state = extensions.editor();
    let Some(request) = state.restart.take() else {
        return reedline::HostEditAction::Continue;
    };
    if state.round != Some(request.round)
        || request.input.is_some_and(|input| input != state.version)
    {
        drop(state);
        let _ = request.response.send(UpdateStatus::Stale);
        return reedline::HostEditAction::Continue;
    }
    state.end_read();
    drop(state);
    if !matches!(&request.draft, RestartDraft::Keep) {
        discard_pending_keys();
    }
    // The old round is closed. Install a replacement on the editing thread
    // before Reedline clears its transient state and opens the next round.
    let keep_draft = match request.draft {
        RestartDraft::Keep => true,
        RestartDraft::Clear => false,
        RestartDraft::MoveCursor { cursor } => {
            move_host_cursor(reedline, cursor);
            true
        }
        RestartDraft::Replace { text, cursor } => {
            reedline.set_host_buffer(text, cursor);
            true
        }
    };
    let _ = request.response.send(UpdateStatus::Applied);
    reedline::HostEditAction::Restart { keep_draft }
}

fn take_host_key(
    keymaps: &tokio::sync::Mutex<edit_mode::BindingMaps>,
) -> Option<(ConfigVersion, KeyHandler)> {
    with_keymaps(keymaps, edit_mode::BindingMaps::take_host_handler)
}

fn with_keymaps<T>(
    keymaps: &tokio::sync::Mutex<edit_mode::BindingMaps>,
    f: impl FnOnce(&mut edit_mode::BindingMaps) -> T,
) -> T {
    tokio::task::block_in_place(|| {
        let mut keymaps = tokio::runtime::Handle::current().block_on(keymaps.lock());
        f(&mut keymaps)
    })
}

fn dispatch_host_sequence(
    extensions: &SessionExtensions,
    keymaps: &tokio::sync::Mutex<edit_mode::BindingMaps>,
) -> Option<bool> {
    let (version, handler, sequence, mode) =
        with_keymaps(keymaps, edit_mode::BindingMaps::take_host_sequence)?;
    if version != extensions.active_config_version() {
        return None;
    }
    let edit = extensions.edit_snapshot()?;
    Some(
        match handler(&HostKeySequenceMatch {
            sequence,
            mode,
            edit,
        }) {
            Ok(KeyDecision::SubmitRaw) => version == extensions.active_config_version(),
            Ok(KeyDecision::Resume) => false,
            Err(error) => {
                tracing::debug!("interactive key sequence handler failed: {error}");
                false
            }
        },
    )
}

fn dispatch_host_key(
    extensions: &SessionExtensions,
    keymaps: &tokio::sync::Mutex<edit_mode::BindingMaps>,
) -> Option<bool> {
    let (version, handler) = take_host_key(keymaps)?;
    if version != extensions.active_config_version() {
        return None;
    }
    let edit = extensions.edit_snapshot()?;
    Some(match handler(&edit) {
        Ok(KeyDecision::SubmitRaw) => version == extensions.active_config_version(),
        Ok(KeyDecision::Resume) => false,
        Err(error) => {
            tracing::debug!("interactive key handler failed: {error}");
            false
        }
    })
}

fn move_host_cursor(reedline: &mut reedline::Reedline, cursor: usize) {
    reedline.dismiss_host_completions();
    reedline.run_edit_commands(&[reedline::EditCommand::MoveToPosition {
        position: cursor,
        select: false,
    }]);
}

fn process_host_actions(
    extensions: &SessionExtensions,
    reedline: &mut reedline::Reedline,
    byte_oriented: bool,
) -> bool {
    let configurations = extensions.configuration();
    let version = configurations.active().version;
    let mut state = extensions.editor();
    publish_edit(&mut state, reedline, byte_oriented);
    while let Some(request) = state.pending.pop_front() {
        if request.configuration != version || request.input != state.version {
            let _ = request.response.send(UpdateStatus::Stale);
            continue;
        }
        let applied = match request.action {
            EditAction::MoveCursor { cursor } => state.snapshot.as_ref().is_some_and(|snapshot| {
                let valid = snapshot.text.is_char_boundary(cursor);
                if valid {
                    move_host_cursor(reedline, cursor);
                }
                valid
            }),
            EditAction::Replace { text, cursor } if text.is_char_boundary(cursor) => {
                reedline.dismiss_host_completions();
                reedline.set_host_buffer(text, cursor);
                true
            }
            EditAction::Replace { .. } => false,
            EditAction::OfferCompletions(candidates) => {
                let valid = state.snapshot.as_ref().is_some_and(|edit| {
                    candidates
                        .iter()
                        .all(|candidate| edit.text.get(candidate.replacement.clone()).is_some())
                });
                if valid {
                    state.offer_completions(version, candidates);
                }
                valid
            }
            EditAction::SelectCompletion(id) => {
                let Some(candidate) = state
                    .completions
                    .as_ref()
                    .filter(|list| list.configuration == version && list.input == state.version)
                    .and_then(|list| {
                        list.candidates
                            .iter()
                            .find_map(|(key, value)| (*key == id).then_some(value))
                    })
                else {
                    let _ = request.response.send(UpdateStatus::Stale);
                    continue;
                };
                reedline.insert_host_completion(candidate.replacement.clone(), &candidate.text)
            }
            EditAction::SubmitRaw => {
                let _ = request.response.send(UpdateStatus::Applied);
                return true;
            }
        };
        if applied {
            publish_edit(&mut state, reedline, byte_oriented);
            if let Some(repaint) = &state.wake {
                repaint();
            }
        }
        let _ = request.response.send(if applied {
            UpdateStatus::Applied
        } else {
            UpdateStatus::Failed
        });
    }
    drop(state);
    drop(configurations);
    false
}

fn publish_edit(
    state: &mut crate::session::EditorState,
    reedline: &reedline::Reedline,
    byte_oriented: bool,
) {
    let (text, cursor) = reedline.host_buffer();
    state.publish_snapshot(EditSnapshot {
        text,
        cursor,
        mode: reedline.prompt_edit_mode().to_string(),
        // In byte-oriented mode the internal selection refers to Reedline's
        // encoded buffer, not to the decoded text returned to the host.
        selection: (!byte_oriented)
            .then(|| reedline.current_selection().map(|(start, end)| start..end))
            .flatten(),
        version: state.version,
    });
}

fn compose_key_bindings(
    completion_menu_name: &str,
    history_suggestion_navigation: bool,
) -> reedline::Keybindings {
    let mut key_bindings = reedline::default_emacs_keybindings();

    // Wire up tab to completion.
    key_bindings.add_binding(
        reedline::KeyModifiers::NONE,
        reedline::KeyCode::Tab,
        reedline::ReedlineEvent::UntilFound(vec![
            reedline::ReedlineEvent::Menu(completion_menu_name.to_string()),
            reedline::ReedlineEvent::MenuNext,
            reedline::ReedlineEvent::Edit(vec![reedline::EditCommand::Complete]),
        ]),
    );
    // Wire up shift-tab for completion.
    key_bindings.add_binding(
        reedline::KeyModifiers::SHIFT,
        reedline::KeyCode::BackTab,
        reedline::ReedlineEvent::MenuPrevious,
    );
    if history_suggestion_navigation {
        key_bindings.add_binding(
            reedline::KeyModifiers::CONTROL,
            reedline::KeyCode::Right,
            reedline::ReedlineEvent::UntilFound(vec![
                reedline::ReedlineEvent::HistoryHintWordComplete,
                reedline::ReedlineEvent::Edit(vec![reedline::EditCommand::MoveWordRightStart {
                    select: false,
                }]),
            ]),
        );
    }

    // Add undo.
    key_bindings.add_binding(
        reedline::KeyModifiers::CONTROL,
        reedline::KeyCode::Char('_'),
        reedline::ReedlineEvent::Edit(vec![reedline::EditCommand::Undo]),
    );

    // Capitalize.
    key_bindings.add_binding(
        reedline::KeyModifiers::ALT,
        reedline::KeyCode::Char('c'),
        reedline::ReedlineEvent::Edit(vec![
            reedline::EditCommand::CapitalizeChar,
            reedline::EditCommand::MoveWordRight { select: false },
        ]),
    );

    // Add comment.
    key_bindings.add_binding(
        reedline::KeyModifiers::ALT,
        reedline::KeyCode::Char('#'),
        reedline::ReedlineEvent::Multiple(vec![
            reedline::ReedlineEvent::Edit(vec![
                reedline::EditCommand::MoveToStart { select: false },
                reedline::EditCommand::InsertChar('#'),
            ]),
            reedline::ReedlineEvent::Enter,
        ]),
    );

    key_bindings
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use crate::session::{CompletionCandidate, EditRequest, SessionContributions};

    #[cfg(feature = "hosted-session")]
    #[tokio::test(flavor = "multi_thread")]
    #[allow(
        clippy::panic_in_result_fn,
        reason = "assertions in a hosted editor test"
    )]
    async fn compact_prompt_is_published_only_for_accepted_submissions() -> Result<(), ShellError> {
        use crate::session::{
            DisplaySettings, InputRoundVariables, SessionEvent, SubmissionDecision,
        };

        let shell = Arc::new(tokio::sync::Mutex::new(
            brushx_core::Shell::builder()
                .interactive(true)
                .profile(brushx_core::ProfileLoadBehavior::Skip)
                .rc(brushx_core::RcLoadBehavior::Skip)
                .build()
                .await?,
        ));
        let extensions = SessionExtensions::with_input_round_snapshots(InputRoundVariables::None);
        let handler_shell = shell.clone();
        let display_handle = extensions.clone();
        extensions.set_input_round_handler(Some(Arc::new(move |_| {
            assert!(handler_shell.try_lock().is_ok());
            let mut display = DisplaySettings::default();
            display.prompt.left = Some("editing> ".to_owned());
            display.prompt.transient = Some("accepted> ".to_owned());
            display_handle.set_next_input_display(display);
        })));
        extensions
            .register(
                extensions.config_version(),
                SessionContributions {
                    submission: Some(Arc::new(|submission| {
                        Ok(if submission.text == "draft" {
                            SubmissionDecision::KeepEditing
                        } else {
                            SubmissionDecision::Consumed
                        })
                    })),
                    ..SessionContributions::default()
                },
            )
            .map_err(std::io::Error::other)?;
        let mut events = extensions.subscribe(std::num::NonZeroUsize::new(32).unwrap());
        let frames = extensions.watch_editor_frames();
        let mut keys = [
            (KeyCode::Enter, KeyModifiers::NONE),
            (KeyCode::Char('!'), KeyModifiers::NONE),
            (KeyCode::Enter, KeyModifiers::NONE),
            (KeyCode::Char('d'), KeyModifiers::CONTROL),
        ]
        .into_iter()
        .enumerate();
        let mut input = ReedlineInputBackend::new(&crate::UIOptions::default(), &shell)?
            .with_host_input((80, 24), move |_| {
                let (step, (key, mods)) = keys
                    .next()
                    .ok_or_else(|| std::io::Error::other("too many reads"))?;
                let frame = frames.borrow().clone().unwrap();
                assert_eq!(frame.display.prompt, "editing> ");
                if step == 1 {
                    assert_eq!(frame.edit.text, "draft");
                    assert_eq!(frame.edit.cursor, 4);
                }
                Ok(Some(Event::Key(KeyEvent::new(key, mods))))
            });
        input.set_read_buffer("draft".to_owned(), 4);
        crate::InteractiveShell::new_hosted(
            &shell,
            &mut input,
            &crate::InteractiveOptions::default(),
        )?
        .with_extensions(extensions.clone())
        .run_interactively()
        .await?;
        extensions.set_input_round_handler(None);

        let mut submissions = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let SessionEvent::SubmissionResolved(submission) = event.as_ref() {
                submissions.push(submission.clone());
            }
        }
        assert_eq!(submissions.len(), 2);
        assert!(matches!(
            submissions[0].decision,
            SubmissionDecision::KeepEditing
        ));
        assert!(submissions[0].command.is_none());
        assert!(submissions[0].transient_prompt.is_none());
        assert_eq!(submissions[1].submission.text, "draf!t");
        assert!(submissions[1].command.is_some());
        assert_eq!(
            submissions[1].transient_prompt.as_deref(),
            Some("accepted> ")
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    #[allow(
        clippy::panic_in_result_fn,
        reason = "assertions in a hosted editor test"
    )]
    async fn hosted_editor_publishes_draft_and_accepts_versioned_completion()
    -> Result<(), Box<dyn std::error::Error>> {
        let shell = brushx_core::Shell::builder()
            .interactive(true)
            .profile(brushx_core::ProfileLoadBehavior::Skip)
            .rc(brushx_core::RcLoadBehavior::Skip)
            .build()
            .await?;
        let shell = Arc::new(tokio::sync::Mutex::new(shell));
        let extensions = SessionExtensions::with_input_config_snapshots();
        extensions
            .register(
                extensions.config_version(),
                SessionContributions {
                    completions: vec![Arc::new(|draft, _| {
                        Ok(vec![
                            CompletionCandidate::new(
                                0..draft.text.len(),
                                "hosted=selected".to_owned(),
                            ),
                            CompletionCandidate::new(
                                0..draft.text.len(),
                                "hosted=alternate".to_owned(),
                            ),
                        ])
                    })],
                    ..SessionContributions::default()
                },
            )
            .map_err(std::io::Error::other)?;
        let frames = extensions.watch_editor_frames();
        let actions = extensions.clone();
        let mut phase = 0;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut input = ReedlineInputBackend::new(&crate::UIOptions::default(), &shell)?
            .with_host_input((80, 24), move |_| {
                if std::time::Instant::now() > deadline {
                    return Err(std::io::Error::other("hosted editor test timed out"));
                }
                let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
                let frame = frames.borrow().clone();
                match phase {
                    0 => {
                        phase = 1;
                        Ok(Some(key(KeyCode::Char('h'))))
                    }
                    1 => {
                        assert_eq!(
                            frame.as_ref().map(|frame| frame.edit.text.as_str()),
                            Some("h")
                        );
                        phase = 2;
                        Ok(Some(key(KeyCode::Tab)))
                    }
                    2 => {
                        let Some(list) =
                            frame.as_ref().and_then(|frame| frame.completions.as_ref())
                        else {
                            std::thread::yield_now();
                            return Ok(None);
                        };
                        let Some((candidate, _)) = list.candidates.first() else {
                            return Err(std::io::Error::other("missing completion"));
                        };
                        assert!(matches!(
                            actions.request_edit(
                                list.configuration,
                                list.input,
                                EditAction::SelectCompletion(*candidate)
                            ),
                            EditRequest::Queued(_)
                        ));
                        phase = 3;
                        Ok(None)
                    }
                    3 => {
                        assert_eq!(
                            frame.as_ref().map(|frame| frame.edit.text.as_str()),
                            Some("hosted=selected")
                        );
                        phase = 4;
                        Ok(Some(key(KeyCode::Enter)))
                    }
                    _ => Ok(Some(Event::Key(KeyEvent::new(
                        KeyCode::Char('d'),
                        KeyModifiers::CONTROL,
                    )))),
                }
            });
        let options = crate::InteractiveOptions::default();
        let mut interactive = crate::InteractiveShell::new_hosted(&shell, &mut input, &options)?
            .with_extensions(extensions);
        interactive.run_interactively().await?;
        assert_eq!(
            shell.lock().await.env_str("hosted").as_deref(),
            Some("selected")
        );
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn restart_validates_the_round_and_the_target_draft() -> Result<(), crate::session::HostError> {
        use crate::session::HostError;

        let extensions = SessionExtensions::with_input_config_snapshots();
        let mut reedline = reedline::Reedline::create();
        let round = InputRoundId(extensions.id(), 1);
        {
            let mut editor = extensions.editor();
            editor.round = Some(round);
            editor.wake = Some(std::sync::Arc::new(|| {}));
            publish_edit(&mut editor, &reedline, false);
            drop(editor);
        }
        let EditRequest::Queued(mut clear) =
            extensions.request_input_restart(round, RestartDraft::Clear)
        else {
            return Err(HostError("clear request was not queued".to_owned()));
        };
        reedline.set_host_buffer("new text".to_owned(), 3);
        publish_edit(&mut extensions.editor(), &reedline, false);
        assert_eq!(
            take_input_restart(&extensions, &mut reedline, || {}),
            reedline::HostEditAction::Continue
        );
        assert_eq!(clear.try_recv().ok(), Some(UpdateStatus::Stale));
        assert_eq!(reedline.host_buffer(), ("new text".to_owned(), 3));

        let EditRequest::Queued(mut keep) =
            extensions.request_input_restart(round, RestartDraft::Keep)
        else {
            return Err(HostError("keep request was not queued".to_owned()));
        };
        assert_eq!(
            take_input_restart(&extensions, &mut reedline, || {}),
            reedline::HostEditAction::Restart { keep_draft: true }
        );
        assert_eq!(keep.try_recv().ok(), Some(UpdateStatus::Applied));
        assert!(matches!(
            extensions.request_input_restart(round, RestartDraft::Keep),
            EditRequest::Rejected(UpdateStatus::Stale)
        ));

        let next = InputRoundId(extensions.id(), 2);
        {
            let mut editor = extensions.editor();
            editor.round = Some(next);
            editor.wake = Some(std::sync::Arc::new(|| {}));
        }
        let EditRequest::Queued(mut pending) = extensions.request_input_restart(
            next,
            RestartDraft::Replace {
                text: "replacement".to_owned(),
                cursor: 0,
            },
        ) else {
            return Err(HostError("replacement was not queued".to_owned()));
        };
        // A normal submission ends the round before the host request is consumed.
        extensions.editor().end_read();
        assert_eq!(pending.try_recv().ok(), Some(UpdateStatus::Stale));
        assert_eq!(
            take_input_restart(&extensions, &mut reedline, || {}),
            reedline::HostEditAction::Continue
        );
        assert_eq!(reedline.host_buffer(), ("new text".to_owned(), 3));
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn restart_replacement_checks_the_cursor_and_draft_revision()
    -> Result<(), crate::session::HostError> {
        use crate::session::{EditRequest, HostError};

        let extensions = SessionExtensions::with_input_config_snapshots();
        let mut reedline = reedline::Reedline::create();
        let round = InputRoundId(extensions.id(), 1);
        reedline.set_host_buffer("new text".to_owned(), 3);
        {
            let mut editor = extensions.editor();
            editor.round = Some(round);
            editor.wake = Some(std::sync::Arc::new(|| {}));
            publish_edit(&mut editor, &reedline, false);
            drop(editor);
        }
        let replacement = RestartDraft::Replace {
            text: "猫X".to_owned(),
            cursor: "猫".len(),
        };
        let invalid = RestartDraft::Replace {
            text: "猫X".to_owned(),
            cursor: 1,
        };
        assert!(matches!(
            extensions.request_input_restart(round, invalid),
            EditRequest::Rejected(UpdateStatus::Failed)
        ));
        let EditRequest::Queued(mut stale) =
            extensions.request_input_restart(round, replacement.clone())
        else {
            return Err(HostError("replacement was not queued".to_owned()));
        };
        reedline.set_host_buffer("new text".to_owned(), 4);
        publish_edit(&mut extensions.editor(), &reedline, false);
        assert_eq!(
            take_input_restart(&extensions, &mut reedline, || {}),
            reedline::HostEditAction::Continue
        );
        assert_eq!(stale.try_recv().ok(), Some(UpdateStatus::Stale));
        assert_eq!(reedline.host_buffer(), ("new text".to_owned(), 4));

        let EditRequest::Queued(mut applied) = extensions.request_input_restart(round, replacement)
        else {
            return Err(HostError("replacement was not queued".to_owned()));
        };
        assert_eq!(
            take_input_restart(&extensions, &mut reedline, || {}),
            reedline::HostEditAction::Restart { keep_draft: true }
        );
        assert_eq!(applied.try_recv().ok(), Some(UpdateStatus::Applied));
        assert_eq!(reedline.host_buffer(), ("猫X".to_owned(), "猫".len()));
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn revision_guard_applies_to_restarts_that_keep_the_draft()
    -> Result<(), crate::session::HostError> {
        use crate::session::{EditRequest, HostError};

        let extensions = SessionExtensions::with_input_config_snapshots();
        let mut reedline = reedline::Reedline::create();
        let round = InputRoundId(extensions.id(), 1);
        {
            let mut editor = extensions.editor();
            editor.round = Some(round);
            editor.wake = Some(std::sync::Arc::new(|| {}));
            publish_edit(&mut editor, &reedline, false);
            drop(editor);
        }
        let (active, before) = extensions
            .input_round_snapshot()
            .ok_or_else(|| HostError("missing input round snapshot".to_owned()))?;
        let EditRequest::Queued(mut pending) =
            extensions.request_input_restart_at(active, before.version, RestartDraft::Keep)
        else {
            return Err(HostError("restart was not queued".to_owned()));
        };
        reedline.set_host_buffer("new text".to_owned(), 3);
        publish_edit(&mut extensions.editor(), &reedline, false);
        assert_eq!(
            take_input_restart(&extensions, &mut reedline, || {}),
            reedline::HostEditAction::Continue
        );
        assert_eq!(pending.try_recv().ok(), Some(UpdateStatus::Stale));
        assert!(matches!(
            extensions.request_input_restart_at(active, before.version, RestartDraft::Keep),
            EditRequest::Rejected(UpdateStatus::Stale)
        ));
        let (round, current) = extensions
            .input_round_snapshot()
            .ok_or_else(|| HostError("missing current input round snapshot".to_owned()))?;
        let EditRequest::Queued(mut moved) = extensions.request_input_restart_at(
            round,
            current.version,
            RestartDraft::MoveCursor { cursor: 0 },
        ) else {
            return Err(HostError("cursor move was not queued".to_owned()));
        };
        assert_eq!(
            take_input_restart(&extensions, &mut reedline, || {}),
            reedline::HostEditAction::Restart { keep_draft: true }
        );
        assert_eq!(moved.try_recv().ok(), Some(UpdateStatus::Applied));
        assert_eq!(reedline.host_buffer(), ("new text".to_owned(), 0));
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn completion_selection_rejects_cursor_and_configuration_changes()
    -> Result<(), crate::session::HostError> {
        use crate::session::{CompletionCandidate, EditRequest, SessionContributions};

        let extensions = SessionExtensions::new();
        let active = std::sync::Arc::new(std::sync::Mutex::new(Some(extensions.clone())));
        let mut reedline = reedline::Reedline::create();
        reedline.set_host_buffer("echo x".to_owned(), 6);
        {
            let mut state = extensions.editor();
            state.wake = Some(std::sync::Arc::new(|| {}));
            publish_edit(&mut state, &reedline, false);
            drop(state);
        }

        let capture = || {
            completer::CompletionRequest::capture(&active, "echo x", 6)
                .ok_or_else(|| crate::session::HostError("missing completion request".to_owned()))
        };
        let list = || vec![CompletionCandidate::new(5..6, "expanded ".to_owned())];
        let command = |list: &crate::session::CompletionSnapshot| {
            list.candidates
                .first()
                .map(|(id, _)| EditAction::SelectCompletion(*id))
                .ok_or_else(|| crate::session::HostError("missing candidate id".to_owned()))
        };
        let latest = || {
            extensions
                .completions()
                .ok_or_else(|| crate::session::HostError("missing completions".to_owned()))
        };

        let _ = capture()?.finish(list());
        let snapshot = latest()?;
        let EditRequest::Queued(mut result) =
            extensions.request_edit(snapshot.configuration, snapshot.input, command(&snapshot)?)
        else {
            return Err(crate::session::HostError(
                "selection was not queued".to_owned(),
            ));
        };
        reedline.set_host_buffer("echo x".to_owned(), 5);
        process_host_actions(&extensions, &mut reedline, false);
        assert_eq!(result.try_recv().ok(), Some(UpdateStatus::Stale));
        assert_eq!(reedline.host_buffer(), ("echo x".to_owned(), 5));

        reedline.set_host_buffer("echo x".to_owned(), 6);
        process_host_actions(&extensions, &mut reedline, false);
        let old = capture()?;
        let _owner = extensions
            .register(extensions.config_version(), SessionContributions::default())
            .map_err(|error| crate::session::HostError(error.to_string()))?;
        assert!(old.finish(list()).is_none());
        assert!(extensions.completions().is_none());

        let _ = capture()?.finish(list());
        let snapshot = latest()?;
        let EditRequest::Queued(mut result) =
            extensions.request_edit(snapshot.configuration, snapshot.input, command(&snapshot)?)
        else {
            return Err(crate::session::HostError(
                "selection was not queued".to_owned(),
            ));
        };
        process_host_actions(&extensions, &mut reedline, false);
        assert_eq!(result.try_recv().ok(), Some(UpdateStatus::Applied));
        assert_eq!(reedline.host_buffer(), ("echo expanded ".to_owned(), 14));
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn pending_configuration_keeps_completions_valid_until_the_read_ends()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::session::{CompletionCandidate, EditRequest, SessionContributions};

        let extensions = SessionExtensions::with_input_config_snapshots();
        let input = extensions.begin_input_config()?;
        let active = std::sync::Arc::new(std::sync::Mutex::new(Some(extensions.clone())));
        let mut reedline = reedline::Reedline::create();
        reedline.set_host_buffer("echo x".to_owned(), 6);
        {
            let mut state = extensions.editor();
            state.wake = Some(std::sync::Arc::new(|| {}));
            publish_edit(&mut state, &reedline, false);
            drop(state);
        }

        let request = completer::CompletionRequest::capture(&active, "echo x", 6)
            .ok_or_else(|| std::io::Error::other("missing completion request"))?;
        let _ =
            extensions.register(extensions.config_version(), SessionContributions::default())?;
        let candidate = CompletionCandidate::new(5..6, "expanded ".to_owned());
        assert!(request.finish(vec![candidate]).is_some());

        let list = extensions
            .completions()
            .ok_or_else(|| std::io::Error::other("missing completion list"))?;
        let select = || EditAction::SelectCompletion(list.candidates[0].0);
        let EditRequest::Queued(mut result) =
            extensions.request_edit(list.configuration, list.input, select())
        else {
            return Err(std::io::Error::other("selection was not queued").into());
        };
        process_host_actions(&extensions, &mut reedline, false);
        assert_eq!(result.try_recv().ok(), Some(UpdateStatus::Applied));
        assert_eq!(reedline.host_buffer(), ("echo expanded ".to_owned(), 14));

        extensions.editor().end_read();
        drop(input);
        assert!(matches!(
            extensions.request_edit(list.configuration, list.input, select()),
            EditRequest::Rejected(UpdateStatus::Stale)
        ));
        Ok(())
    }

    #[test]
    fn history_hint_style_is_theme_adaptive() {
        for italics in [false, true] {
            let style = history_hint_style(italics);
            assert_eq!(style.foreground, None);
            assert_eq!(style.background, None);
            assert_eq!(style.is_italic, italics);
            assert!(style.is_dimmed);
        }
    }

    #[test]
    fn completion_menu_styles_are_theme_adaptive() {
        let text_style = completion_menu_text_style();
        let match_style = completion_menu_match_text_style();
        let selected_text_style = completion_menu_selected_text_style();
        let selected_match_text_style = completion_menu_selected_match_text_style();

        assert_eq!(text_style.foreground, None);
        assert_eq!(text_style.background, None);

        assert_eq!(match_style.foreground, None);
        assert_eq!(match_style.background, None);
        assert!(match_style.is_underline);

        assert_eq!(selected_text_style.foreground, None);
        assert_eq!(selected_text_style.background, None);
        assert!(selected_text_style.is_bold);
        assert!(selected_text_style.is_reverse);

        assert_eq!(selected_match_text_style.foreground, None);
        assert_eq!(selected_match_text_style.background, None);
        assert!(selected_match_text_style.is_bold);
        assert!(selected_match_text_style.is_reverse);
        assert!(selected_match_text_style.is_underline);
    }
}
