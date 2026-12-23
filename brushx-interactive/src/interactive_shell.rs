//! Runs the interactive read, submission, and command-execution loop.

use std::io::IsTerminal as _;
use std::io::Write as _;
use std::ops::ControlFlow;
use std::time::Instant;

use brushx_core::ExecutionParameters;

#[cfg(feature = "hosted-session")]
use crate::session::InputRoundSnapshot;
use crate::session::{
    CommandId, CommandIo, CommandStart, InputConfigScope, InputSource, ResolvedSubmission,
    SessionEvent, SessionExtensions, SessionSnapshot, Submission, SubmissionDecision,
};

use crate::InteractivePrompt;
use crate::ReadResult;
use crate::ShellError;
use crate::presentation::{PromptContext, PromptDefaults, RefreshReason};
use crate::{EditorReadOptions, EditorReadResult, InputBackend};

type CommandIoFuture =
    std::pin::Pin<Box<dyn Future<Output = std::io::Result<Option<CommandIo>>> + Send>>;
type CommandIoProvider = Box<dyn Fn(CommandStart) -> CommandIoFuture + Send + Sync>;

/// Result of an interactive execution.
pub enum InteractiveExecutionResult {
    /// The command was executed and returned the given result.
    Executed(brushx_core::ExecutionResult),
    /// The command failed to execute.
    Failed(brushx_core::Error),
    /// End of input was reached.
    Eof,
}

impl From<&InteractiveExecutionResult> for i32 {
    /// Converts an `InteractiveExecutionResult` into a signed, 32-bit exit code.
    fn from(value: &InteractiveExecutionResult) -> Self {
        match value {
            InteractiveExecutionResult::Executed(result) => u8::from(result.exit_code).into(),
            InteractiveExecutionResult::Failed(_) => 1,
            InteractiveExecutionResult::Eof => 0,
        }
    }
}

/// Options for interactive shells.
#[derive(Clone, Default)]
pub struct InteractiveOptions {
    /// Whether terminal shell integration is enabled.
    pub terminal_shell_integration: bool,
    /// Whether to run zsh-style `precmd_functions`/`preexec_functions` hooks. Inert on its
    /// own: the embedder must also call [`init_zsh_style_hooks`](crate::init_zsh_style_hooks)
    /// before the shell loads its profile and rc files.
    pub zsh_style_hooks: bool,
    /// Whether to append each command to the history file as soon as it finishes.
    pub history_append_immediately: bool,
    /// Whether to import new history file entries and append this session's commands as they
    /// finish.
    pub history_share: bool,
    /// How history file writes handle concurrency and replacement.
    pub history_write_mode: brushx_core::history::HistoryWriteMode,
}

/// Reads `PROMPT_COMMAND` as bash does: a string is a single command, an indexed array is one
/// command per element, and any other type runs nothing at all. Deliberately *not* read as a
/// word list the way the hook registries are: bash gives `PROMPT_COMMAND` its own handling
/// rather than expanding it as `"${PROMPT_COMMAND[@]}"`.
fn read_prompt_commands<SE: brushx_core::ShellExtensions>(
    shell: &brushx_core::Shell<SE>,
) -> Vec<String> {
    match shell.env_var("PROMPT_COMMAND").map(|var| var.value()) {
        Some(brushx_core::ShellValue::String(cmd)) => vec![cmd.to_owned()],
        Some(brushx_core::ShellValue::IndexedArray(cmds)) => cmds.values().cloned().collect(),
        _ => vec![],
    }
}

/// Represents an interactive shell that displays prompts, interactively reads user input, etc.
pub struct InteractiveShell<'a, IB: InputBackend, SE: brushx_core::ShellExtensions> {
    /// The underlying shell instance.
    shell: crate::ShellRef<SE>,
    /// The input backend to use.
    input: &'a mut IB,
    /// Terminal integration utility; inert if integration is off or unsupported.
    terminal_integration: crate::term_integration::TerminalIntegration,
    /// Terminal-control guard, held for the lifetime of the interactive shell.
    terminal_control: Option<brushx_core::terminal::TerminalControl>,
    terminated_by_hangup: bool,
    /// Options.
    options: InteractiveOptions,
    extensions: Option<SessionExtensions>,
    command_number: u64,
    host_owns_terminal: bool,
    command_io: Option<CommandIoProvider>,
    session_io: Option<CommandIo>,
}

impl<'a, IB: InputBackend, SE: brushx_core::ShellExtensions> InteractiveShell<'a, IB, SE> {
    /// Creates a new `InteractiveShell` wrapping the given shell instance.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell instance to wrap.
    /// * `input` - The input backend to use.
    /// * `options` - The user interface options to use.
    pub fn new(
        shell: &crate::ShellRef<SE>,
        input: &'a mut IB,
        options: &InteractiveOptions,
    ) -> Result<Self, ShellError> {
        Self::create(shell, input, options, false)
    }

    /// Constructs a session whose host owns the physical terminal and terminal input.
    /// Use an input backend that reads and renders through the host.
    pub fn new_hosted(
        shell: &crate::ShellRef<SE>,
        input: &'a mut IB,
        options: &InteractiveOptions,
    ) -> Result<Self, ShellError> {
        Ok(Self::create(shell, input, options, true)?.with_extensions(SessionExtensions::new()))
    }

    fn create(
        shell: &crate::ShellRef<SE>,
        input: &'a mut IB,
        options: &InteractiveOptions,
        host_owns_terminal: bool,
    ) -> Result<Self, ShellError> {
        let stdin_is_terminal = !host_owns_terminal && std::io::stdin().is_terminal();

        if let Ok(mut shell) = shell.try_lock() {
            shell.set_history_write_mode(options.history_write_mode);
        }

        // Acquire terminal control if stdin is a terminal.
        let terminal_control = if stdin_is_terminal {
            Some(brushx_core::terminal::TerminalControl::acquire()?)
        } else {
            None
        };

        // Set up terminal integration if enabled *and* if stdin is a terminal. Otherwise a
        // switched-off one, which every call site below can report events to unconditionally.
        let terminal_integration = if options.terminal_shell_integration && stdin_is_terminal {
            let terminfo = crate::term_detection::get_terminal_info(&HostEnvironment);
            crate::term_integration::TerminalIntegration::init(terminfo)?
        } else {
            crate::term_integration::TerminalIntegration::disabled()
        };

        Ok(Self {
            shell: shell.clone(),
            input,
            terminal_integration,
            terminal_control,
            terminated_by_hangup: false,
            options: options.clone(),
            extensions: None,
            command_number: 0,
            host_owns_terminal,
            command_io: None,
            session_io: None,
        })
    }

    /// Routes inherited streams for session hooks and diagnostics, and for
    /// commands that have no separate streams supplied by the host.
    #[must_use]
    pub fn with_session_io(mut self, io: CommandIo) -> Self {
        self.session_io = Some(io);
        self
    }

    /// Prepares inherited streams after pre-execution hooks and before a command runs.
    /// The provider can await a host service without holding the shell lock.
    /// `None` keeps the shell's inherited streams. An error aborts the command.
    #[must_use]
    pub fn with_command_io<F, Fut>(mut self, provider: F) -> Self
    where
        F: Fn(CommandStart) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = std::io::Result<Option<CommandIo>>> + Send + 'static,
    {
        self.command_io = Some(Box::new(move |start| Box::pin(provider(start))));
        self.extensions.get_or_insert_with(SessionExtensions::new);
        self
    }

    /// Enables host integration on this interactive session. Backends may
    /// advertise additional capabilities via [`InputBackend`].
    #[must_use]
    pub fn with_extensions(mut self, extensions: SessionExtensions) -> Self {
        self.extensions = Some(extensions);
        self
    }

    /// Returns whether the native session ended through the default SIGHUP action.
    #[doc(hidden)]
    pub const fn terminated_by_hangup(&self) -> bool {
        self.terminated_by_hangup
    }

    /// Runs the interactive shell loop, reading commands from standard input and writing
    /// results to standard output and standard error. Continues until the shell
    /// normally exits or until a fatal error occurs.
    pub async fn run_interactively(&mut self) -> Result<(), ShellError> {
        let mut shell = self.shell.lock().await;

        let mut announce_exit = shell.options().interactive;
        self.terminated_by_hangup = false;

        crate::hangup::reset();
        let hangup = crate::hangup::watch(
            announce_exit && self.terminal_control.is_some(),
            shell.traps_mut(),
        )?;
        let previous_check = hangup.as_ref().map(|watch| {
            shell.traps_mut().set_foreground_hangup_checker(Some((
                watch.signal,
                crate::hangup::take_foreground_request,
            )))
        });

        shell.start_interactive_session()?;
        let previous_stdio = self.session_io.as_ref().map(|io| {
            shell.set_inherited_stdio(Some([
                io.stdin.clone(),
                io.stdout.clone(),
                io.stderr.clone(),
            ]))
        });
        let native_terminal = self
            .host_owns_terminal
            .then(|| shell.set_host_terminal(true));
        let extensions = self
            .extensions
            .clone()
            .filter(|_| shell.options().interactive);
        if let Some(extensions) = &extensions {
            extensions.emit(SessionEvent::Started(extensions.snapshot(&shell)));
        }
        drop(shell);

        if let Some(extensions) = &extensions {
            self.input.set_session_extensions(Some(extensions.clone()));
        }
        let configured = std::mem::replace(&mut self.extensions, extensions);

        let mut trapped_disconnect = false;
        let looped = self
            .run_input_loop(&mut announce_exit, &mut trapped_disconnect, hangup.as_ref())
            .await;
        let interrupted =
            matches!(&looped, Err(ShellError::ShellError(err)) if err.is_interrupted());

        let mut shell = self.shell.lock().await;
        if let Some(previous_check) = previous_check {
            shell
                .traps_mut()
                .set_foreground_hangup_checker(previous_check);
        }

        // End the session whether or not the loop failed. Each step gets a chance to run even
        // when an earlier one failed, and the loop's error is the one reported.
        let ended = shell.end_interactive_session();

        if announce_exit
            && !self.host_owns_terminal
            && !crate::hangup::requested()
            && !trapped_disconnect
        {
            let message = if shell.options().login_shell {
                "logout"
            } else {
                "exit"
            };
            let _ = writeln!(shell.stderr(), "{message}");
        }

        let default_hangup = crate::hangup::requested() && !trapped_disconnect;
        let exited = Self::save_history_on_exit(&mut shell, default_hangup).await;

        // A shell that was hung up exits with 128 + SIGHUP once its history is safe.
        if default_hangup {
            shell.set_last_exit_status(129);
            self.terminated_by_hangup = true;
        } else if interrupted {
            shell.set_last_exit_status(brushx_core::ExecutionExitCode::Interrupted.into());
        }

        if let Some(extensions) = &self.extensions {
            extensions.emit(SessionEvent::Ended(extensions.snapshot(&shell)));
        }
        if let Some(previous) = native_terminal {
            shell.set_host_terminal(previous);
        }
        if let Some(previous) = previous_stdio {
            shell.set_inherited_stdio(previous);
        }
        drop(shell);
        if self.extensions.is_some() {
            self.input.set_session_extensions(None);
        }
        self.extensions = configured;

        Self::finish_run(
            looped,
            ended,
            exited,
            default_hangup || trapped_disconnect,
            interrupted,
        )
    }

    fn finish_run(
        looped: Result<(), ShellError>,
        ended: Result<(), brushx_core::Error>,
        exited: Result<(), brushx_core::Error>,
        hung_up: bool,
        interrupted: bool,
    ) -> Result<(), ShellError> {
        if hung_up {
            // A revoked terminal can fail several cleanup steps. History
            // has already been saved, so retain the recorded exit status.
            for error in [
                looped,
                ended.map_err(ShellError::from),
                exited.map_err(ShellError::from),
            ]
            .into_iter()
            .filter_map(Result::err)
            {
                tracing::debug!(%error, "interactive cleanup after hangup");
            }
        } else {
            if !interrupted {
                looped?;
            }
            ended?;
            exited?;
        }

        Ok(())
    }

    async fn save_history_on_exit(
        shell: &mut brushx_core::Shell<SE>,
        default_hangup: bool,
    ) -> Result<(), brushx_core::Error> {
        // On the default HUP path Bash saves history before the EXIT trap.
        // Keep the existing on-exit order for normal BrushX exits.
        let exited = if default_hangup {
            None
        } else {
            Some(shell.on_exit().await)
        };

        if let Err(e) = shell.save_history() {
            // N.B. This seems like the sort of thing that's worth being noisy about,
            // but bash doesn't do that -- and probably for a reason.
            tracing::debug!("couldn't save history: {e}");
        }
        match exited {
            Some(exited) => exited,
            None => shell.on_exit().await,
        }
    }

    async fn run_input_loop(
        &mut self,
        announce_exit: &mut bool,
        trapped_disconnect: &mut bool,
        hangup: Option<&crate::hangup::Watch>,
    ) -> Result<(), ShellError> {
        loop {
            // Share mode: bring in what other sessions have appended before drawing a prompt.
            if self.options.history_share {
                let mut shell = self.shell.lock().await;
                if let Err(e) = shell.read_new_history() {
                    tracing::debug!("couldn't read new history: {e}");
                }
            }

            let mut outcome = self.run_cycle_with_hangup_watch(hangup).await;
            if crate::hangup::requested() || crate::hangup::disconnected() {
                let Some(watch) = hangup else { break Ok(()) };
                let mut shell = self.shell.lock().await;
                if crate::hangup::requested() && !shell.traps().handles(watch.signal) {
                    for job in &mut shell.jobs_mut().jobs {
                        if !matches!(job.state, brushx_core::jobs::JobState::Done) {
                            let _ = job.kill(watch.signal);
                        }
                    }
                    break Ok(());
                }

                if crate::hangup::take_foreground_request() {
                    let params = shell.default_exec_params();
                    let result = shell.invoke_trap_handler(watch.signal, &params).await?;
                    if result.is_exit() {
                        shell.set_last_exit_status(result.exit_code.into());
                        *trapped_disconnect = crate::hangup::disconnected();
                        break Ok(());
                    }
                }
                drop(shell);
                if crate::hangup::disconnected() {
                    // The trap was either dispatched at a command/wait boundary
                    // or above while idle. Terminal EOF still ends the session.
                    *trapped_disconnect = true;
                    if matches!(outcome, Ok(Some(InteractiveExecutionResult::Executed(result))) if result.is_exit())
                    {
                        break Ok(());
                    }
                    outcome = Ok(Some(InteractiveExecutionResult::Eof));
                } else {
                    if matches!(outcome, Ok(Some(InteractiveExecutionResult::Eof)) | Err(_)) {
                        continue;
                    }
                }
            }
            let result = match outcome {
                Ok(Some(result)) => result,
                Ok(None) => continue,
                Err(err) => break Err(err),
            };
            match result {
                InteractiveExecutionResult::Executed(result) if result.is_exit() => {
                    break Ok(());
                }
                InteractiveExecutionResult::Executed(brushx_core::ExecutionResult {
                    next_control_flow:
                        brushx_core::results::ExecutionControlFlow::ReturnFromFunctionOrScript,
                    ..
                }) => {
                    tracing::error!("return from non-function/script");
                }
                InteractiveExecutionResult::Executed(_) => {}
                InteractiveExecutionResult::Failed(err) if err.is_interrupted() => {
                    return Err(err.into());
                }
                InteractiveExecutionResult::Failed(err) => {
                    // Report the error, but continue to execute.
                    let shell = self.shell.lock().await;
                    let _ = shell.display_error_with_params(&ExecutionParameters::default(), &err);

                    drop(shell);
                }
                InteractiveExecutionResult::Eof => {
                    let mut shell = self.shell.lock().await;
                    if shell.options().interactive
                        && (*trapped_disconnect || !crate::hangup::requested())
                    {
                        let status = shell.last_exit_status();
                        let status = shell.run_login_logout(status).await;
                        shell.set_last_exit_status(status);
                    }
                    drop(shell);
                    break Ok(());
                }
            }

            // With the zsh-style opt-in, persist what this command added before waiting for the
            // next one. A failure leaves the items unsaved for the next attempt.
            if self.options.history_append_immediately || self.options.history_share {
                let mut shell = self.shell.lock().await;
                let result = if self.options.history_share {
                    shell.share_history()
                } else {
                    shell.append_history()
                };
                if let Err(e) = result {
                    tracing::debug!("couldn't append history: {e}");
                }
            }

            if self.shell.lock().await.options().exit_after_one_command {
                *announce_exit = false;
                break Ok(());
            }
        }
    }

    async fn run_cycle_with_hangup_watch(
        &mut self,
        hangup: Option<&crate::hangup::Watch>,
    ) -> Result<Option<InteractiveExecutionResult>, ShellError> {
        let Some(watch) = hangup else {
            return self.run_interactively_once().await;
        };
        let outcome = tokio::select! {
            biased;
            () = watch.shutdown.notified() => Ok(Some(InteractiveExecutionResult::Eof)),
            outcome = self.run_interactively_once() => outcome,
        };
        if matches!(outcome, Err(_) | Ok(Some(InteractiveExecutionResult::Eof)))
            && !crate::hangup::disconnected()
        {
            crate::hangup::check_disconnect_after_read_error();
            if crate::hangup::disconnected() {
                crate::hangup::request();
            }
        }
        outcome
    }

    /// Runs the interactive shell loop once, reading a single command from standard input.
    async fn run_interactively_once(
        &mut self,
    ) -> Result<Option<InteractiveExecutionResult>, ShellError> {
        let mut shell = self.shell.lock().await;

        #[cfg(feature = "hosted-session")]
        if let Some(mode) = self
            .extensions
            .as_ref()
            .and_then(SessionExtensions::take_next_history_write_mode)
        {
            shell.set_history_write_mode(mode);
        }

        // Check for any completed jobs.
        shell.check_for_completed_jobs()?;

        // Everything between here and reading input is prompt work, and a shell that displays
        // no prompt does none of it: `script | brushx -s` reads commands through this loop but
        // isn't interactive in the `$-` sense, so bash runs no PROMPT_COMMAND and expands no
        // PS1 there.
        let lazy_continuation =
            shell.options().interactive && self.input.expands_continuation_prompt_lazily();
        let (prompt, original_prompt) = if shell.options().interactive {
            // Run any pre-prompt actions.
            if let ControlFlow::Break(exit) =
                Self::run_pre_prompt_actions(&mut shell, &self.options).await?
            {
                return Ok(Some(InteractiveExecutionResult::Executed(exit)));
            }

            // Compose the prompt.
            let (primary, styled_default) = match shell.compose_primary_prompt_for_display().await {
                Ok(prompt) => prompt,
                Err(err) => {
                    if let Some(result) = err.expansion_control_flow() {
                        shell.set_last_exit_status(result.exit_code.into());
                        return Ok(Some(InteractiveExecutionResult::Executed(result)));
                    }
                    return Err(err.into());
                }
            };
            let original = self.extensions.as_ref().map(|_| {
                if styled_default {
                    strip_ansi_escapes::strip_str(&primary)
                } else {
                    primary.clone()
                }
            });
            let displayed = Self::compose_prompt(
                &mut shell,
                &self.terminal_integration,
                primary,
                lazy_continuation,
            )
            .await?;
            (displayed, original)
        } else {
            (InteractivePrompt::default(), None)
        };

        let snapshot = self.extensions.as_ref().map(|extensions| {
            let mut snapshot = extensions.snapshot(&shell);
            snapshot.original_prompt = original_prompt;
            snapshot
        });
        #[cfg(feature = "hosted-session")]
        let round = self
            .extensions
            .as_ref()
            .zip(snapshot.as_ref())
            .and_then(|(extensions, snapshot)| extensions.prepare_input_round(&shell, snapshot));
        drop(shell);

        let read = self
            .read_prepared_input(
                prompt,
                lazy_continuation,
                snapshot.as_ref(),
                #[cfg(feature = "hosted-session")]
                round,
            )
            .await;
        let original_prompt = snapshot.and_then(|snapshot| snapshot.original_prompt);
        self.handle_read_result(read, original_prompt).await
    }

    async fn handle_read_result(
        &mut self,
        read: Result<(ReadResult, Option<InputConfigScope>), ShellError>,
        original_prompt: Option<String>,
    ) -> Result<Option<InteractiveExecutionResult>, ShellError> {
        let (read_result, input_config) = match read {
            Err(ShellError::ShellError(err)) => {
                if let Some(result) = err.expansion_control_flow() {
                    self.shell
                        .lock()
                        .await
                        .set_last_exit_status(result.exit_code.into());
                    return Ok(Some(InteractiveExecutionResult::Executed(result)));
                }
                return Err(err.into());
            }
            other => other?,
        };
        match read_result {
            ReadResult::Input(read_result) => {
                self.submit_line(read_result, input_config, original_prompt)
                    .await
            }
            ReadResult::BoundCommand(read_result) => {
                drop(input_config);
                // We got a line that was bound to keybindings; execute it.
                self.execute_line(read_result, None, None, false)
                    .await
                    .map(Some)
            }
            ReadResult::Eof => {
                // We're done!
                Ok(Some(InteractiveExecutionResult::Eof))
            }
            ReadResult::Interrupted => {
                // We were interrupted; report that appropriately.
                let result: brushx_core::ExecutionResult =
                    brushx_core::ExecutionExitCode::Interrupted.into();
                self.shell
                    .lock()
                    .await
                    .set_last_exit_status(result.exit_code.into());
                Ok(Some(InteractiveExecutionResult::Executed(result)))
            }
        }
    }

    async fn read_prepared_input(
        &mut self,
        prompt: InteractivePrompt,
        lazy_continuation: bool,
        snapshot: Option<&SessionSnapshot>,
        #[cfg(feature = "hosted-session")] round: Option<InputRoundSnapshot>,
    ) -> Result<(ReadResult, Option<InputConfigScope>), ShellError> {
        let Some((extensions, snapshot)) = self.extensions.as_ref().zip(snapshot) else {
            return self
                .input
                .read_line_with_continuation(&self.shell, prompt, lazy_continuation)
                .await
                .map(|read| (read, None));
        };
        let prefix = self.terminal_integration.pre_prompt();
        let decoration = (!prefix.is_empty()).then(|| {
            (
                format!(
                    "{prefix}{}",
                    self.terminal_integration.report_cwd(&snapshot.working_dir)
                ),
                self.terminal_integration.post_prompt().into_owned(),
            )
        });
        let mut options = EditorReadOptions::new(lazy_continuation);
        let mut first_read = true;
        #[cfg(feature = "hosted-session")]
        let mut round = round.map(std::sync::Arc::new);
        loop {
            #[cfg(feature = "hosted-session")]
            if let Some(round) = &round {
                extensions.publish_input_round(round);
            }
            #[cfg(feature = "hosted-session")]
            if let Some(mode) = extensions.take_next_history_write_mode() {
                // A host callback can stage a history policy before the round is frozen.
                self.shell.lock().await.set_history_write_mode(mode);
            }
            // The guard also covers the final submission decision.
            let input_config = extensions.begin_input_config()?;
            let mut provided = extensions.prompt(snapshot);
            if !self.input.extension_capabilities().input_presentation {
                let context = PromptContext {
                    session: snapshot,
                    default: PromptDefaults::new(
                        snapshot,
                        &prompt,
                        (!lazy_continuation).then_some(prompt.continuation_prompt.as_str()),
                    ),
                    input: None,
                    reasons: &[RefreshReason::InputStarted],
                };
                let (_, contributions) = extensions.contributions();
                for provider in contributions
                    .iter()
                    .flat_map(|bundle| &bundle.prompt_presentations)
                {
                    provided.overlay(provider.evaluate(&context));
                }
            }
            provided.decoration.clone_from(&decoration);
            if std::mem::take(&mut first_read) {
                extensions.emit(SessionEvent::Reading(snapshot.clone()));
            }
            let result = self
                .input
                .read_editor_round(
                    &self.shell,
                    prompt.clone(),
                    &mut options,
                    snapshot,
                    provided,
                )
                .await?;
            match result {
                EditorReadResult::Finished(read) => return Ok((read, input_config)),
                EditorReadResult::Restart => {
                    drop(input_config);
                    #[cfg(feature = "hosted-session")]
                    if let Some(snapshot) = &round {
                        round = Some(std::sync::Arc::new(snapshot.next()));
                    }
                    extensions.emit(SessionEvent::InputRestarted(snapshot.clone()));
                }
            }
        }
    }

    async fn compose_prompt(
        shell: &mut brushx_core::Shell<SE>,
        terminal_integration: &crate::term_integration::TerminalIntegration,
        primary: String,
        lazy_continuation: bool,
    ) -> Result<InteractivePrompt, ShellError> {
        // Now that we've done that, compose the prompt.
        let mut prompt = InteractivePrompt {
            prompt: primary,
            alt_side_prompt: shell.compose_alt_side_prompt().await?,
            continuation_prompt: if lazy_continuation {
                String::new()
            } else {
                shell.compose_continuation_prompt().await?
            },
        };

        prompt.prompt = terminal_integration.decorate_prompt(prompt.prompt, shell.working_dir());
        terminal_integration.on_pre_prompt(shell.working_dir())?;

        Ok(prompt)
    }

    async fn submit_line(
        &mut self,
        text: String,
        input_config: Option<InputConfigScope>,
        original_prompt: Option<String>,
    ) -> Result<Option<InteractiveExecutionResult>, ShellError> {
        let submission = self.input.take_submission_metadata();
        #[cfg(feature = "hosted-session")]
        let transient_prompt = self.input.take_transient_prompt();
        let source = submission.map_or(InputSource::Enter, |metadata| metadata.source);
        let (text, decision, command) = if let Some(extensions) = &self.extensions {
            let mut snapshot = Self::submission_snapshot(&self.shell, extensions).await;
            snapshot.original_prompt = original_prompt;
            let input = Submission {
                session: snapshot,
                source,
                text,
                input_version: submission.map(|metadata| metadata.version),
            };
            let decision =
                extensions
                    .submission_handler()
                    .map_or(SubmissionDecision::Bash, |handler| {
                        handler(&input).unwrap_or_else(|error| {
                            tracing::debug!("interactive submission handler failed: {error}");
                            SubmissionDecision::Bash
                        })
                    });
            let command = (!matches!(decision, SubmissionDecision::KeepEditing)).then(|| {
                self.command_number += 1;
                CommandId(self.command_number)
            });
            let text = input.text.clone();
            extensions.emit(SessionEvent::SubmissionResolved(ResolvedSubmission {
                submission: input,
                decision,
                command,
                #[cfg(feature = "hosted-session")]
                transient_prompt: command.and(transient_prompt),
            }));
            (text, decision, command)
        } else {
            (text, SubmissionDecision::Bash, None)
        };
        #[cfg(feature = "hosted-session")]
        if let Err(error) = self
            .input
            .resolve_submission_prompt(!matches!(decision, SubmissionDecision::KeepEditing))
        {
            tracing::debug!("couldn't finish the submission prompt: {error}");
        }
        {
            let shell = self.shell.lock().await;
            let _ = shell.echo_shell_input(&text, &shell.default_exec_params());
        }
        // Execution can outlive the editor by an arbitrary amount of time.
        drop(input_config);
        match decision {
            SubmissionDecision::Bash | SubmissionDecision::BashAsync => self
                .execute_line(
                    text,
                    Some(source),
                    command,
                    matches!(decision, SubmissionDecision::BashAsync),
                )
                .await
                .map(Some),
            SubmissionDecision::Consumed => {
                self.input.set_read_buffer(String::new(), 0);
                Ok(None)
            }
            SubmissionDecision::KeepEditing => {
                let cursor = submission.map_or(text.len(), |metadata| metadata.cursor);
                self.input.set_read_buffer(text, cursor);
                Ok(None)
            }
        }
    }

    async fn submission_snapshot(
        shell: &crate::ShellRef<SE>,
        extensions: &SessionExtensions,
    ) -> SessionSnapshot {
        #[cfg(feature = "hosted-session")]
        if let Some(round) = extensions.round_snapshot() {
            return round.session.clone();
        }
        extensions.snapshot(&*shell.lock().await)
    }

    /// Executes the given line of input.
    ///
    /// # Arguments
    ///
    /// * `read_result` - The line of input to execute.
    /// * `source` - Origin for a direct submission. Bound shell commands have no submission source.
    async fn execute_line(
        &mut self,
        read_result: String,
        source: Option<InputSource>,
        command: Option<CommandId>,
        background: bool,
    ) -> Result<InteractiveExecutionResult, ShellError> {
        let mut shell = self.shell.lock().await;

        // See if the the user interface has a non-empty read buffer.
        let buffer_info = self.input.get_read_buffer();

        // If the user interface has a read buffer -- even an empty one -- reflect it to the
        // shell so that bound commands see READLINE_LINE/READLINE_POINT, as they do in bash.
        let had_buffer = if let Some((buffer, cursor)) = buffer_info {
            shell.set_edit_buffer(buffer, cursor)?;
            true
        } else {
            false
        };

        // If the line came from direct user input (as opposed to a key binding, say), then we
        // need to do a few more things before executing it. A hook that exited the shell
        // stands in for the command: the line never runs, and neither does the bookkeeping
        // below, which only matters to a shell that goes on to read another line.
        if source.is_some() {
            let pre_exec =
                Self::run_pre_exec_actions(&mut shell, read_result.as_str(), &self.options).await;
            if !matches!(pre_exec, Ok(ControlFlow::Continue(())))
                && let Some((extensions, command)) = self.extensions.as_ref().zip(command)
            {
                extensions.emit(SessionEvent::CommandSkipped(extensions.id(), command));
            }
            if let ControlFlow::Break(exit) = pre_exec? {
                return Ok(InteractiveExecutionResult::Executed(exit));
            }
        }

        // Count the command's lines.
        let line_count = read_result.lines().count().max(1);

        // Terminal integration brackets the command with a matched pair of markers, so both
        // are emitted here, around the one call that runs it: no failure between them can
        // leave a started command unclosed, and nothing below this writes to the terminal.
        self.terminal_integration
            .on_pre_exec_command(&read_result)?;

        // Execute the command.
        let params = shell.default_exec_params();
        let (mut params, process_observer) = if command.is_some() {
            let (params, observer) = params.observe_foreground();
            (params, Some(observer))
        } else {
            (params, None)
        };
        let source_info = brushx_core::SourceInfo::from("main");
        let observation = self.extensions.as_ref().zip(source.zip(command)).map(
            |(extensions, (source, command))| {
                let start = extensions.record_command_start(&shell, command, source, &read_result);
                (extensions, start, Instant::now())
            },
        );
        let mut prepared = Ok(None);
        if let Some((extensions, start, _)) = &observation {
            params = params.with_execution_id(brushx_core::processes::ExecutionId {
                session: extensions.id().get(),
                command: start.command.get(),
            });
            let job_events = (*extensions).clone();
            params = params
                .with_job_observer(move |event| job_events.emit(SessionEvent::JobChanged(event)));
            if let Some(provider) = &self.command_io {
                drop(shell);
                prepared = provider(start.clone()).await;
                shell = self.shell.lock().await;
            }
        }
        let execution = match prepared {
            Err(error) => Err(error.into()),
            Ok(io) => {
                if let Some(io) = io {
                    params = params.with_inherited_stdio(io.stdin, io.stdout, io.stderr);
                }
                if background {
                    shell
                        .run_async_string(read_result, &source_info, &params)
                        .await
                } else {
                    shell.run_string(read_result, &source_info, &params).await
                }
            }
        };
        let execution = execution.or_else(|err| finish_interactive_interrupt(err, &mut *shell));
        if let Some(((extensions, start, began), process_observer)) =
            observation.zip(process_observer)
        {
            extensions.record_command_return(
                &shell,
                start.command,
                began.elapsed(),
                &execution,
                process_observer.snapshot(),
            );
        }
        let result = match execution {
            Ok(result) => InteractiveExecutionResult::Executed(result),
            Err(error) => InteractiveExecutionResult::Failed(error),
        };

        self.terminal_integration
            .on_post_exec_command(i32::from(&result))?;

        // Update cumulative line counter based on actual lines in the command.
        shell.increment_interactive_line_offset(line_count);

        // See if the shell has input buffer state that we need to reflect back to
        // the user interface. It may be state that originally came from the user
        // interface, or it may be state that was programmatically generated by
        // the command we just executed.
        let mut buffer_and_cursor = shell.pop_edit_buffer()?;

        drop(shell);

        if buffer_and_cursor.is_none() && had_buffer {
            buffer_and_cursor = Some((String::new(), 0));
        }

        if let Some((updated_buffer, updated_cursor)) = buffer_and_cursor {
            self.input.set_read_buffer(updated_buffer, updated_cursor);
        }

        Ok(result)
    }

    /// Runs pre-prompt actions. Breaks with the result of one that exited the shell.
    async fn run_pre_prompt_actions(
        shell: &mut brushx_core::Shell<SE>,
        options: &InteractiveOptions,
    ) -> Result<ControlFlow<brushx_core::ExecutionResult>, ShellError> {
        // precmd hooks first: bash-preexec prepends its dispatcher to PROMPT_COMMAND.
        if let ControlFlow::Break(exit) = crate::zsh_hooks::run_precmd(shell, options).await? {
            return Ok(ControlFlow::Break(exit));
        }

        // Next, if there's a variable called PROMPT_COMMAND, then run it.
        for prompt_cmd in read_prompt_commands(shell) {
            if let ControlFlow::Break(exit) =
                Self::run_pre_prompt_command(shell, prompt_cmd).await?
            {
                return Ok(ControlFlow::Break(exit));
            }
        }

        Ok(ControlFlow::Continue(()))
    }

    /// Runs pre-exec actions. Breaks with the result of a hook that exited the shell.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell to run the actions in.
    /// * `command_line` - The line as entered by the user.
    /// * `options` - The options the interactive loop is running with.
    async fn run_pre_exec_actions(
        shell: &mut brushx_core::Shell<SE>,
        command_line: &str,
        options: &InteractiveOptions,
    ) -> Result<ControlFlow<brushx_core::ExecutionResult>, ShellError> {
        // Display the pre-command prompt on stderr (if there is one). Like the other prompts,
        // this is expanded only by a shell that's interactive in the `$-` sense.
        if shell.options().interactive {
            let precmd_prompt = match shell.compose_precmd_prompt().await {
                Ok(prompt) => prompt,
                Err(err) => {
                    if let Some(result) = err.expansion_control_flow() {
                        shell.set_last_exit_status(result.exit_code.into());
                        return Ok(ControlFlow::Break(result));
                    }
                    return Err(err.into());
                }
            };
            if !precmd_prompt.is_empty() {
                if shell.default_exec_params().host_owns_terminal() {
                    let mut stderr = shell.stderr();
                    write!(stderr, "{precmd_prompt}")?;
                    stderr.flush()?;
                } else {
                    eprint!("{precmd_prompt}");
                    std::io::stderr().flush()?;
                }
            }
        }

        // Update history (if applicable).
        shell.add_to_history(command_line.trim_end_matches('\n'))?;

        // preexec hooks get the line as entered; they are the last thing before it runs, so
        // their break is this function's.
        crate::zsh_hooks::run_preexec(shell, options, command_line).await
    }

    /// Runs one `PROMPT_COMMAND` entry. Breaks with its result if it exited the shell.
    async fn run_pre_prompt_command(
        shell: &mut brushx_core::Shell<SE>,
        prompt_cmd: String,
    ) -> Result<ControlFlow<brushx_core::ExecutionResult>, ShellError> {
        let saved_status = shell.save_command_status();

        // Run the command.
        let mut params = shell.default_exec_params();
        if shell.at_windows_virtual_root() {
            params = params.for_prompt_hook();
        }
        let source_info = brushx_core::SourceInfo::from("PROMPT_COMMAND");
        let result = shell.run_string(prompt_cmd, &source_info, &params).await?;
        if result.is_exit() {
            return Ok(ControlFlow::Break(result));
        }

        shell.restore_command_status(saved_status);

        Ok(ControlFlow::Continue(()))
    }
}

/// Represents the host environment; used for terminal detection in conjunction
/// with the `TerminalEnvironment` trait.
struct HostEnvironment;

fn finish_interactive_interrupt(
    error: brushx_core::Error,
    shell: &mut brushx_core::Shell<impl brushx_core::ShellExtensions>,
) -> Result<brushx_core::ExecutionResult, brushx_core::Error> {
    if error.is_input_aborted_by_interrupt()
        || (shell.options().interactive && error.is_interrupted())
    {
        let status = brushx_core::ExecutionExitCode::Interrupted;
        shell.set_last_exit_status(status.into());
        Ok(status.into())
    } else {
        Err(error)
    }
}

impl crate::term_detection::TerminalEnvironment for HostEnvironment {
    /// Gets the value of the given environment variable from the host process's
    /// OS environment variables. Returns `None` if the variable is not set.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the environment variable to get.
    fn get_env_var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
mod tests {
    use super::*;
    use crate::session::CommandResult;

    /// An input backend whose every read fails.
    struct FailingInput;

    impl InputBackend for FailingInput {
        #[allow(clippy::unused_async_trait_impl, reason = "a test double")]
        async fn read_line(
            &mut self,
            _shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
            _prompt: InteractivePrompt,
        ) -> Result<ReadResult, ShellError> {
            Err(std::io::Error::other("input failed").into())
        }
    }

    /// An interactive session ends even when the loop fails, so the shell isn't left in it.
    #[tokio::test]
    async fn failed_interactive_loop_ends_its_session() -> Result<(), ShellError> {
        let shell = brushx_core::Shell::builder()
            .profile(brushx_core::ProfileLoadBehavior::Skip)
            .rc(brushx_core::RcLoadBehavior::Skip)
            .build()
            .await?;
        let shell = std::sync::Arc::new(tokio::sync::Mutex::new(shell));
        let mut input = FailingInput;
        let mut interactive =
            InteractiveShell::new(&shell, &mut input, &InteractiveOptions::default())?;

        assert!(interactive.run_interactively().await.is_err());
        assert!(shell.lock().await.call_stack().is_empty());

        Ok(())
    }
    struct SubmittedInput(Option<String>);

    impl InputBackend for SubmittedInput {
        #[allow(clippy::unused_async_trait_impl, reason = "a test double")]
        async fn read_line(
            &mut self,
            _shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
            _prompt: InteractivePrompt,
        ) -> Result<ReadResult, ShellError> {
            Ok(self.0.take().map_or(ReadResult::Eof, ReadResult::Input))
        }
    }

    #[tokio::test]
    async fn hosted_io_runs_outside_shell_lock_and_matches_command() -> Result<(), ShellError> {
        let shell = brushx_core::Shell::builder()
            .interactive(true)
            .profile(brushx_core::ProfileLoadBehavior::Skip)
            .rc(brushx_core::RcLoadBehavior::Skip)
            .build()
            .await?;
        let shell = std::sync::Arc::new(tokio::sync::Mutex::new(shell));
        let provider_shell = shell.clone();
        let mut input = SubmittedInput(Some("hosted_value=executed".to_owned()));
        let extensions = SessionExtensions::new();
        let mut events = extensions.subscribe(8_usize.try_into().map_err(std::io::Error::other)?);
        InteractiveShell::new_hosted(&shell, &mut input, &InteractiveOptions::default())?
            .with_extensions(extensions.clone())
            .with_command_io(move |start| {
                assert!(provider_shell.try_lock().is_ok());
                assert_eq!(start.command.get(), 1);
                std::future::ready(Ok(None))
            })
            .run_interactively()
            .await?;
        assert_eq!(
            shell.lock().await.env_str("hosted_value").as_deref(),
            Some("executed")
        );
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(&*event, SessionEvent::CommandReturned(returned) if returned.command.get() == 1)
        }));
        Ok(())
    }

    #[tokio::test]
    async fn session_reports_failure_and_survives_closed_observer() -> Result<(), ShellError> {
        let shell = brushx_core::Shell::builder()
            .interactive(true)
            .profile(brushx_core::ProfileLoadBehavior::Skip)
            .rc(brushx_core::RcLoadBehavior::Skip)
            .build()
            .await?;
        let shell = std::sync::Arc::new(tokio::sync::Mutex::new(shell));
        let mut input = SubmittedInput(Some("bad syntax )".to_owned()));
        let extensions = SessionExtensions::new();
        let mut events = extensions
            .subscribe(std::num::NonZeroUsize::new(8).ok_or(ShellError::UnexpectedInputFailure)?);
        drop(extensions.subscribe(std::num::NonZeroUsize::MIN));
        InteractiveShell::new(&shell, &mut input, &InteractiveOptions::default())?
            .with_extensions(extensions)
            .run_interactively()
            .await?;

        let mut observed = Vec::new();
        while let Ok(event) = events.try_recv() {
            observed.push(event);
        }
        assert!(
            matches!(
                observed.iter().map(AsRef::as_ref).collect::<Vec<_>>().as_slice(),
                [
                    SessionEvent::Started(_),
                    SessionEvent::Reading(_),
                    SessionEvent::SubmissionResolved(_),
                    SessionEvent::CommandStarted(start),
                    SessionEvent::CommandReturned(end),
                    SessionEvent::Reading(_),
                    SessionEvent::Ended(_),
                ] if start.command == end.command && start.text == "bad syntax )"
                    && matches!(end.result, CommandResult::Returned { exit_code: 2, .. })
            ),
            "{observed:?}"
        );
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "the fixture replaces contributions during input"
    )]
    async fn submission_uses_the_configuration_that_opened_the_read()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::session::{ContributionId, PromptOverride, SessionContributions};
        use std::sync::{Arc, Weak};

        struct ReplacingInput {
            extensions: SessionExtensions,
            registration: Option<ContributionId>,
            old_runtime: Weak<()>,
            submissions: std::collections::VecDeque<&'static str>,
        }

        impl InputBackend for ReplacingInput {
            #[allow(clippy::unused_async_trait_impl, reason = "a test double")]
            async fn read_line(
                &mut self,
                _shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
                prompt: InteractivePrompt,
            ) -> Result<ReadResult, ShellError> {
                if let Some(id) = self.registration.take() {
                    assert_eq!(prompt.prompt, "old prompt");
                    let current = self.extensions.active_config_version();
                    let next = self
                        .extensions
                        .replace(
                            self.extensions.config_version(),
                            id,
                            SessionContributions {
                                prompts: vec![Arc::new(|snapshot| {
                                    assert!(matches!(
                                        snapshot.original_prompt.as_deref(),
                                        Some("native 2> " | "native 3> ")
                                    ));
                                    Ok(PromptOverride {
                                        left: Some("new prompt".to_owned()),
                                        ..PromptOverride::default()
                                    })
                                })],
                                submission: Some(Arc::new(|submission| {
                                    assert_eq!(submission.text, "NEW_ROUND=1");
                                    assert_eq!(
                                        submission.session.original_prompt.as_deref(),
                                        Some("native 2> ")
                                    );
                                    Ok(SubmissionDecision::Bash)
                                })),
                                ..SessionContributions::default()
                            },
                        )
                        .map_err(std::io::Error::other)?;
                    assert_ne!(current, next);
                    assert_eq!(current, self.extensions.active_config_version());
                    assert!(self.old_runtime.upgrade().is_some());
                } else {
                    assert_eq!(prompt.prompt, "new prompt");
                    assert_eq!(
                        self.extensions.config_version(),
                        self.extensions.active_config_version()
                    );
                    assert!(self.old_runtime.upgrade().is_none());
                }
                Ok(self
                    .submissions
                    .pop_front()
                    .map_or(ReadResult::Eof, |text| ReadResult::Input(text.to_owned())))
            }
        }

        let shell = brushx_core::Shell::builder()
            .interactive(true)
            .var(
                "PS1",
                brushx_core::ShellVariable::new("native $PROMPT_ROUND> "),
            )
            .var(
                "PROMPT_COMMAND",
                brushx_core::ShellVariable::new("PROMPT_ROUND=$((PROMPT_ROUND + 1))"),
            )
            .profile(brushx_core::ProfileLoadBehavior::Skip)
            .rc(brushx_core::RcLoadBehavior::Skip)
            .build()
            .await?;
        let shell = Arc::new(tokio::sync::Mutex::new(shell));
        let extensions = SessionExtensions::with_input_config_snapshots();
        let runtime = Arc::new(());
        let old_runtime = Arc::downgrade(&runtime);
        let registration = extensions.register(
            extensions.config_version(),
            SessionContributions {
                prompts: vec![Arc::new(|snapshot| {
                    assert_eq!(snapshot.original_prompt.as_deref(), Some("native 1> "));
                    Ok(PromptOverride {
                        left: Some("old prompt".to_owned()),
                        ..PromptOverride::default()
                    })
                })],
                submission: Some(Arc::new(move |submission| {
                    assert_eq!(submission.text, "OLD_ROUND=1");
                    assert_eq!(
                        submission.session.original_prompt.as_deref(),
                        Some("native 1> ")
                    );
                    assert_eq!(Arc::strong_count(&runtime), 1);
                    Ok(SubmissionDecision::Consumed)
                })),
                ..SessionContributions::default()
            },
        )?;
        let mut input = ReplacingInput {
            registration: Some(registration),
            extensions: extensions.clone(),
            old_runtime,
            submissions: ["OLD_ROUND=1", "NEW_ROUND=1"].into(),
        };
        InteractiveShell::new(&shell, &mut input, &InteractiveOptions::default())?
            .with_extensions(extensions.clone())
            .run_interactively()
            .await?;

        let shell = shell.lock().await;
        assert!(shell.env_str("OLD_ROUND").is_none());
        assert_eq!(shell.env_str("NEW_ROUND").as_deref(), Some("1"));
        assert!(extensions.begin_input_config().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn host_consumption_and_errors_respect_shell_execution_boundaries()
    -> Result<(), ShellError> {
        use crate::session::{HostError, SessionContributions};

        struct Inputs(std::collections::VecDeque<ReadResult>);

        impl InputBackend for Inputs {
            #[allow(clippy::unused_async_trait_impl, reason = "a test double")]
            async fn read_line(
                &mut self,
                _shell: &crate::ShellRef<impl brushx_core::ShellExtensions>,
                _prompt: InteractivePrompt,
            ) -> Result<ReadResult, ShellError> {
                Ok(self.0.pop_front().unwrap_or(ReadResult::Eof))
            }
        }

        let shell = brushx_core::Shell::builder()
            .interactive(true)
            .profile(brushx_core::ProfileLoadBehavior::Skip)
            .rc(brushx_core::RcLoadBehavior::Skip)
            .build()
            .await?;
        let shell = std::sync::Arc::new(tokio::sync::Mutex::new(shell));
        let mut input = Inputs(
            [
                ReadResult::Input("HOST_ONLY=1".to_owned()),
                ReadResult::BoundCommand("BOUND=1".to_owned()),
                ReadResult::Input("BASH_FALLBACK=1".to_owned()),
            ]
            .into(),
        );
        let extensions = SessionExtensions::new();
        let bundle = SessionContributions {
            submission: Some(std::sync::Arc::new(|submission| {
                match submission.text.as_str() {
                    "HOST_ONLY=1" => Ok(SubmissionDecision::Consumed),
                    "BASH_FALLBACK=1" => Err(HostError("fall back to Bash".to_owned())),
                    _ => Ok(SubmissionDecision::KeepEditing),
                }
            })),
            ..SessionContributions::default()
        };
        assert!(
            extensions
                .register(extensions.config_version(), bundle)
                .is_ok()
        );
        InteractiveShell::new(&shell, &mut input, &InteractiveOptions::default())?
            .with_extensions(extensions)
            .run_interactively()
            .await?;

        let shell = shell.lock().await;
        assert!(shell.env_str("HOST_ONLY").is_none());
        assert_eq!(shell.env_str("BOUND").as_deref(), Some("1"));
        assert_eq!(shell.env_str("BASH_FALLBACK").as_deref(), Some("1"));
        Ok(())
    }
}
