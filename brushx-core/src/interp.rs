use brushx_parser::ast::{self, CommandPrefixOrSuffixItem};
use itertools::Itertools;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::Write;
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::arithmetic::{self, ExpandAndEvaluate};
use crate::commands::{self, CommandArg};
use crate::env::{EnvironmentLookup, EnvironmentScope, valid_variable_name};
use crate::extensions::ProcessLauncher as _;
use crate::extensions::TaskSpawner as _;
use crate::openfiles::{OpenFile, OpenFiles};
use crate::results::{
    ExecutionControlFlow, ExecutionExitCode, ExecutionResult, ExecutionSpawnResult,
    ExecutionWaitResult,
};
use crate::shell::Shell;
use crate::variables::{
    ArrayLiteral, ShellValue, ShellValueLiteral, ShellValueUnsetType, ShellVariable,
};
use crate::{
    ShellFd, builtins, error, expansion, extendedtests, extensions, ioutils, jobs, openfiles, sys,
    tasks, timing,
};

/// Encapsulates the context of execution in a command pipeline.
struct PipelineExecutionContext<'a, SE: extensions::ShellExtensions> {
    /// The shell in which the command should be executed.
    shell: commands::ShellForCommand<'a, SE>,
    /// Process group ID for spawned processes.
    process_group_id: Option<i32>,
}

/// Parameters for execution.
#[derive(Clone, Default)]
pub struct ExecutionParameters {
    /// The open files tracked by the current context.
    open_files: openfiles::OpenFiles,
    /// Policy for how to manage spawned external processes. Use
    /// [`Self::with_process_group_policy`] to pin the policy across monitor changes.
    pub process_group_policy: ProcessGroupPolicy,
    default_process_group_policy: Option<ProcessGroupPolicy>,
    /// Whether `errexit` (exit on error) behavior should be
    /// suppressed in this execution context. Defaults to `false`.
    pub suppress_errexit: bool,
    in_background: bool,
    reporting: Option<Arc<ExecutionReporting>>,
}

#[derive(Clone, Default)]
struct ExecutionReporting {
    /// Treat an unavailable external process as an ordinary failure in a
    /// prompt hook, without reporting it on every synthetic-root redraw.
    prompt_blocked_external: Option<Arc<AtomicBool>>,
    foreground: Option<crate::results::ForegroundObservation>,
    jobs: Option<Arc<dyn Fn(jobs::ObservedJobEvent) + Send + Sync>>,
    inherited_stdio: Option<openfiles::OpenFiles>,
    execution_id: Option<crate::processes::ExecutionId>,
    host_owns_terminal: bool,
    /// Latest redirection substitution and the preceding visible $! value.
    redirection_wait: Option<(u64, Option<u64>)>,
}

impl ExecutionParameters {
    /// Uses the given process-group policy even when the shell changes its monitor option.
    #[must_use]
    pub const fn with_process_group_policy(mut self, policy: ProcessGroupPolicy) -> Self {
        self.set_process_group_policy(policy);
        self
    }

    pub(crate) const fn set_process_group_policy(&mut self, policy: ProcessGroupPolicy) {
        self.process_group_policy = policy;
        self.default_process_group_policy = None;
    }

    pub(crate) const fn set_default_process_group_policy(&mut self, monitor: bool) {
        let policy = if monitor {
            ProcessGroupPolicy::NewProcessGroup
        } else {
            ProcessGroupPolicy::SameProcessGroup
        };
        self.process_group_policy = policy;
        self.default_process_group_policy = Some(policy);
    }

    fn refresh_process_group_policy(&mut self, monitor: bool) {
        // Default parameters follow `set -m` and `set +m` within a script or
        // submission. An assignment to the public field can override them.
        if self.default_process_group_policy == Some(self.process_group_policy) {
            self.set_default_process_group_policy(monitor);
        }
    }

    pub(crate) fn redirection_wait(&self) -> Option<(u64, Option<u64>)> {
        self.reporting.as_ref()?.redirection_wait
    }

    fn clear_redirection_wait(&mut self) {
        if self.redirection_wait().is_some() {
            self.reporting_mut().redirection_wait = None;
        }
    }

    pub(crate) const fn in_background(&self) -> bool {
        self.in_background
    }

    /// Reports lifecycle transitions for jobs originating from this execution.
    #[must_use]
    pub fn with_job_observer(
        mut self,
        observer: impl Fn(jobs::ObservedJobEvent) + Send + Sync + 'static,
    ) -> Self {
        self.reporting_mut().jobs = Some(Arc::new(observer));
        self
    }

    fn observe_job(&self, job: &mut jobs::Job) {
        if let Some(observer) = self
            .reporting
            .as_ref()
            .and_then(|reporting| reporting.jobs.as_ref())
        {
            job.observe(self.execution_id(), observer.clone());
        }
    }

    /// Substitutes the three inherited process streams for this execution only.
    /// Shell redirections, including closed descriptors, retain precedence.
    #[must_use]
    pub fn with_inherited_stdio(
        mut self,
        stdin: OpenFile,
        stdout: OpenFile,
        stderr: OpenFile,
    ) -> Self {
        self.reporting_mut().inherited_stdio = Some(openfiles::OpenFiles::from(
            [(0, stdin), (1, stdout), (2, stderr)].into_iter(),
        ));
        self
    }

    /// Associates all external processes spawned in this execution with a host record.
    #[must_use]
    pub fn with_execution_id(mut self, id: crate::processes::ExecutionId) -> Self {
        self.reporting_mut().execution_id = Some(id);
        self
    }

    /// The host, rather than BrushX, controls foreground access to the physical terminal.
    #[must_use]
    pub fn with_host_terminal(mut self) -> Self {
        self.reporting_mut().host_owns_terminal = true;
        self
    }

    pub(crate) fn execution_id(&self) -> Option<crate::processes::ExecutionId> {
        self.reporting.as_ref()?.execution_id
    }

    /// Whether foreground transitions on the physical terminal belong to the host.
    pub fn host_owns_terminal(&self) -> bool {
        self.reporting
            .as_ref()
            .is_some_and(|options| options.host_owns_terminal)
    }

    /// Returns the physical terminal to BrushX for native execution.
    pub fn restore_terminal_foreground(&self) -> std::io::Result<()> {
        if self.host_owns_terminal() {
            Ok(())
        } else {
            sys::terminal::move_self_to_foreground()
        }
    }

    fn resolve_inherited_file(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
        file: &OpenFile,
    ) -> OpenFile {
        let (fd, session) = match file {
            OpenFile::Stdin(_) => (
                openfiles::OpenFiles::STDIN_FD,
                shell.inherited_stdio.as_ref().map(|[stdin, _, _]| stdin),
            ),
            OpenFile::Stdout(_) => (
                openfiles::OpenFiles::STDOUT_FD,
                shell.inherited_stdio.as_ref().map(|[_, stdout, _]| stdout),
            ),
            OpenFile::Stderr(_) => (
                openfiles::OpenFiles::STDERR_FD,
                shell.inherited_stdio.as_ref().map(|[_, _, stderr]| stderr),
            ),
            _ => return file.clone(),
        };
        self.reporting
            .as_ref()
            .and_then(|options| options.inherited_stdio.as_ref())
            .and_then(|stdio| stdio.try_fd(fd))
            .or(session)
            .unwrap_or(file)
            .clone()
    }

    fn reporting_mut(&mut self) -> &mut ExecutionReporting {
        Arc::make_mut(self.reporting.get_or_insert_with(Arc::default))
    }

    /// Collects actual foreground process wait outcomes during one execution.
    /// Use the returned handle to read the facts once execution returns.
    pub fn observe_foreground(mut self) -> (Self, crate::results::ForegroundObservation) {
        let observation = crate::results::ForegroundObservation::default();
        self.reporting_mut().foreground = Some(observation.clone());
        (self, observation)
    }

    fn foreground_observation(&self) -> Option<&crate::results::ForegroundObservation> {
        self.reporting.as_ref()?.foreground.as_ref()
    }

    pub(crate) fn note_signal(&self, signal: Option<i32>) {
        if let Some((observation, signal)) = self.foreground_observation().zip(signal) {
            observation.lock().terminating_signals.push(signal);
        }
    }

    pub(crate) fn note_stopped_job(&self, id: usize) {
        if let Some(observation) = self.foreground_observation() {
            observation.lock().stopped_jobs.push(id);
        }
    }

    /// Mark an automatic prompt or hook evaluation, not a typed command.
    #[must_use]
    pub fn for_prompt_hook(mut self) -> Self {
        if self.prompt_blocked_external().is_none() {
            self.reporting_mut().prompt_blocked_external = Some(Arc::default());
        }
        self
    }

    fn prompt_blocked_external(&self) -> Option<&AtomicBool> {
        self.reporting.as_ref()?.prompt_blocked_external.as_deref()
    }

    pub(crate) fn note_blocked_prompt_command(&self) -> bool {
        self.prompt_blocked_external().is_some_and(|blocked| {
            blocked.store(true, Ordering::Relaxed);
            true
        })
    }

    pub(crate) fn prompt_command_was_blocked(&self) -> bool {
        self.prompt_blocked_external()
            .is_some_and(|blocked| blocked.load(Ordering::Relaxed))
    }

    /// Returns the standard input file; usable with `write!` et al.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn stdin(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl std::io::Read + 'static {
        self.try_stdin(shell).unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard input not available").into()
        })
    }

    /// Tries to retrieve the standard input file. Returns `None` if not set.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn try_stdin(&self, shell: &Shell<impl extensions::ShellExtensions>) -> Option<OpenFile> {
        self.try_fd(shell, openfiles::OpenFiles::STDIN_FD)
    }

    /// Returns the standard output file; usable with `write!` et al. In the event that
    /// no such file is available, returns a valid implementation of `std::io::Write`
    /// that fails all I/O requests.
    ///
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn stdout(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl std::io::Write + 'static {
        self.try_stdout(shell).unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard output not available").into()
        })
    }

    /// Tries to retrieve the standard output file. Returns `None` if not set.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn try_stdout(&self, shell: &Shell<impl extensions::ShellExtensions>) -> Option<OpenFile> {
        self.try_fd(shell, openfiles::OpenFiles::STDOUT_FD)
    }

    /// Returns the standard error file; usable with `write!` et al. In the event that
    /// no such file is available, returns a valid implementation of `std::io::Write`
    /// that fails all I/O requests.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn stderr(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl std::io::Write + 'static {
        self.try_stderr(shell).unwrap_or_else(|| {
            ioutils::FailingReaderWriter::new("standard error not available").into()
        })
    }

    /// Tries to retrieve the standard error file. Returns `None` if not set.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn try_stderr(&self, shell: &Shell<impl extensions::ShellExtensions>) -> Option<OpenFile> {
        self.try_fd(shell, openfiles::OpenFiles::STDERR_FD)
    }

    /// Returns the file descriptor with the given number. Returns `None`
    /// if the file descriptor is not open.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    /// * `fd` - The file descriptor number to retrieve.
    pub fn try_fd(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
        fd: ShellFd,
    ) -> Option<openfiles::OpenFile> {
        match self.open_files.fd_entry(fd) {
            openfiles::OpenFileEntry::Open(f) => Some(f.clone()),
            openfiles::OpenFileEntry::NotPresent => None,
            openfiles::OpenFileEntry::NotSpecified => {
                // We didn't have this fd specified one way or the other; we fallback
                // to what's represented in the shell's open files.
                shell
                    .persistent_open_files()
                    .try_fd(fd)
                    .map(|file| self.resolve_inherited_file(shell, file))
            }
        }
    }

    /// Sets the given file descriptor to the provided open file.
    ///
    /// # Arguments
    ///
    /// * `fd` - The file descriptor number to set.
    /// * `file` - The open file to set.
    pub fn set_fd(&mut self, fd: ShellFd, file: openfiles::OpenFile) {
        self.open_files.set_fd(fd, file);
    }

    /// Iterates over all open file descriptors in this context.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell context.
    pub fn iter_fds(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> impl Iterator<Item = (ShellFd, openfiles::OpenFile)> {
        self.collect_fds(shell, true).into_iter()
    }

    /// Descriptor table to persist for an argument-less `exec`. The temporary
    /// host streams stay inherited unless a redirection explicitly duplicated one.
    pub(crate) fn persistent_fds(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> Vec<(ShellFd, OpenFile)> {
        self.collect_fds(shell, false)
    }

    fn collect_fds(
        &self,
        shell: &Shell<impl extensions::ShellExtensions>,
        resolve_stdio: bool,
    ) -> Vec<(ShellFd, OpenFile)> {
        let our_fds = self.open_files.iter_fds();
        let shell_fds = shell
            .persistent_open_files()
            .iter_fds()
            .filter(|(fd, _)| !self.open_files.contains_fd(*fd))
            .map(|(fd, file)| {
                (
                    fd,
                    if resolve_stdio {
                        self.resolve_inherited_file(shell, file)
                    } else {
                        file.clone()
                    },
                )
            });
        our_fds
            .map(|(fd, file)| (fd, file.clone()))
            .chain(shell_fds)
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
/// Policy for how to manage spawned external processes.
pub enum ProcessGroupPolicy {
    /// Place the process in a new process group.
    #[default]
    NewProcessGroup,
    /// Place the process in the same process group as its parent.
    SameProcessGroup,
}

#[async_trait::async_trait]
pub trait Execute {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error>;
}

#[async_trait::async_trait]
trait ExecuteInPipeline<SE: extensions::ShellExtensions> {
    async fn execute_in_pipeline(
        &self,
        context: PipelineExecutionContext<'_, SE>,
        params: ExecutionParameters,
    ) -> Result<ExecutionSpawnResult, error::Error>;
}

#[async_trait::async_trait]
impl Execute for ast::Program {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();

        for command in &self.complete_commands {
            // Execute the command and handle any errors without immediately propagating them.
            // This allows interactive shells to continue executing subsequent commands even after
            // errors.
            match command.execute(shell, params).await {
                Ok(exec_result) => result = exec_result,
                Err(err) if err.is_interrupted() => return Err(err),
                Err(err) => {
                    // Display the error and convert to an execution result.
                    let _ = shell.display_error(&mut params.stderr(shell), &err);
                    result = err.into_result(shell);
                }
            }

            // Update status
            shell.set_last_exit_status(result.exit_code.into());

            // Check if we should stop executing subsequent commands
            if !result.is_normal_flow() {
                break;
            }
        }

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::CompoundList {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();

        for ast::CompoundListItem(ao_list, sep) in &self.0 {
            let run_async = matches!(sep, ast::SeparatorOperator::Async);

            if run_async {
                let job = Box::pin(spawn_async_ao_list(ao_list, shell, params)).await;
                let job_formatted = job.to_pid_style_string();

                if shell.options().interactive && !shell.is_subshell() {
                    writeln!(params.stderr(shell), "{job_formatted}")?;
                }

                result = ExecutionResult::success();
                shell.set_last_exit_status(0);
            } else {
                result = match ao_list.execute(shell, params).await {
                    Ok(outcome) => outcome,
                    Err(err) => err.expansion_control_flow().ok_or(err)?,
                };

                // Update status
                shell.set_last_exit_status(result.exit_code.into());
            }

            if !result.is_normal_flow() {
                break;
            }
        }

        Ok(result)
    }
}

/// Starts running a compound command in a subshell of its own.
///
/// Borrowing `shell` for its task spawner inside an `async fn` makes the
/// compiler keep the whole `Shell` in that function's future across the next
/// `.await`, even after the task has taken it. Doing it here, in a function
/// that isn't `async`, keeps `Command::execute_in_pipeline`'s future small.
fn spawn_compound_in_subshell<SE: extensions::ShellExtensions>(
    mut shell: Shell<SE>,
    compound: ast::CompoundCommand,
    params: ExecutionParameters,
) -> impl Future<Output = tasks::TaskHandle<Result<ExecutionResult, error::Error>>> + use<SE> {
    let spawner = shell.task_spawner().clone();
    spawner.spawn_blocking(async move {
        let result = compound.execute(&mut shell, &params).await;
        Ok(shell.end_subshell(result, || params.try_stderr(&shell)))
    })
}

async fn spawn_async_ao_list<'a, SE: extensions::ShellExtensions>(
    ao_list: &ast::AndOrList,
    shell: &'a mut Shell<SE>,
    params: &ExecutionParameters,
) -> &'a jobs::Job {
    let pipeline = &ao_list.first;
    if ao_list.additional.is_empty()
        && !pipeline.bang
        && pipeline.timed.is_none()
        && !params.host_owns_terminal()
        && !shell.options().kill_external_commands_on_drop
        && !shell.options().do_not_execute_commands
        && pipeline
            .seq
            .iter()
            .all(|command| launches_directly(command, shell))
    {
        // An external pipeline already has native children, so keep them in
        // the parent's job table. In-process shell code still runs in a task.
        let (mut child, child_params) = background_context(shell, params);
        let pipefail = child.options().return_last_failure_from_pipeline;
        let stages = match spawn_pipeline_processes(pipeline, &mut child, &child_params).await {
            Ok(stages) => stages,
            Err(error) => [child
                .end_subshell(Err(error), || child_params.try_stderr(&child))
                .into()]
            .into(),
        };
        let mut job = jobs::Job::from_pipeline(stages, pipefail);
        job.command_line = ao_list.to_string();
        params.observe_job(&mut job);
        return shell.add_background_job(job);
    }
    spawn_async_command(ao_list.clone(), ao_list.to_string(), shell, params)
}

fn launches_directly(
    command: &ast::Command,
    shell: &Shell<impl extensions::ShellExtensions>,
) -> bool {
    use brushx_parser::word::WordPiece;

    let ast::Command::Simple(command) = command else {
        return false;
    };
    let Some(name) = &command.word_or_name else {
        return false;
    };
    // A foreground launch must not evaluate shell code or block opening a
    // redirect such as a FIFO before the rest of the asynchronous list runs.
    command.prefix.is_none()
        && name
            .value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
        && shell.funcs().get(&name.value).is_none()
        && !shell.aliases().contains_key(&name.value)
        && !shell
            .builtins()
            .get(&name.value)
            .is_some_and(|builtin| builtin.is_enabled())
        && command
            .suffix
            .iter()
            .flat_map(|suffix| &suffix.0)
            .all(|item| {
                let CommandPrefixOrSuffixItem::Word(word) = item else {
                    return false;
                };
                let Ok(pieces) = brushx_parser::word::parse(&word.value, &shell.parser_options())
                else {
                    return false;
                };
                pieces.iter().all(|piece| match &piece.piece {
                    WordPiece::Text(_)
                    | WordPiece::SingleQuotedText(_)
                    | WordPiece::AnsiCQuotedText(_)
                    | WordPiece::EscapeSequence(_) => true,
                    WordPiece::DoubleQuotedSequence(pieces) => pieces.iter().all(|piece| {
                        matches!(
                            piece.piece,
                            WordPiece::Text(_) | WordPiece::EscapeSequence(_)
                        )
                    }),
                    _ => false,
                })
            })
}

fn background_context<SE: extensions::ShellExtensions>(
    shell: &Shell<SE>,
    params: &ExecutionParameters,
) -> (Shell<SE>, ExecutionParameters) {
    let mut cloned_shell = shell.clone();
    let mut cloned_params = params.clone();
    cloned_params.in_background = true;
    if cloned_params.reporting.is_some() {
        let reporting = cloned_params.reporting_mut();
        reporting.foreground = None;
        reporting.jobs = None;
    }

    // Mark the child shell as not interactive; we don't want it messing with the terminal too much.
    cloned_shell.options_mut().interactive = false;

    // In the absence of job control, asynchronous commands inherit /dev/null
    // unless an explicit command redirection replaces it.
    if shell.options().enable_job_control {
        cloned_params.set_process_group_policy(ProcessGroupPolicy::NewProcessGroup);
    } else {
        cloned_params.set_process_group_policy(ProcessGroupPolicy::SameProcessGroup);
        if let Ok(null) = openfiles::null() {
            cloned_params.set_fd(openfiles::OpenFiles::STDIN_FD, null);
        }
    }
    (cloned_shell, cloned_params)
}

pub(crate) fn spawn_async_command<'a, SE: extensions::ShellExtensions>(
    command: impl Execute + Send + Sync + 'static,
    text: String,
    shell: &'a mut Shell<SE>,
    params: &ExecutionParameters,
) -> &'a jobs::Job {
    let (mut cloned_shell, cloned_params) = background_context(shell, params);

    // The job runs in a shell of its own, so only its status leaves it.
    let join_handle = shell.task_spawner().spawn(async move {
        let result = command.execute(&mut cloned_shell, &cloned_params).await;
        Ok(cloned_shell.end_subshell(result, || cloned_params.try_stderr(&cloned_shell)))
    });

    let mut job = jobs::Job::new(
        [jobs::JobTask::Internal(join_handle)],
        text,
        jobs::JobState::Running,
    );
    params.observe_job(&mut job);
    shell.add_background_job(job)
}

#[async_trait::async_trait]
impl Execute for ast::AndOrList {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let has_operators = !self.additional.is_empty();

        // For the first command, suppress errexit if there are more commands after it
        let mut first_params = params.clone();
        if has_operators {
            first_params.suppress_errexit = true;
        }

        let mut result = self.first.execute(shell, &first_params).await?;

        for (index, next_ao) in self.additional.iter().enumerate() {
            // Check for non-normal control flow.
            if !result.is_normal_flow() {
                break;
            }

            let (is_and, pipeline) = match next_ao {
                ast::AndOr::And(p) => (true, p),
                ast::AndOr::Or(p) => (false, p),
            };

            // If we short-circuit, then we don't break out of the whole loop
            // but we skip evaluating the current pipeline. We'll then continue
            // on and possibly evaluate a subsequent one (depending on the
            // operator before it).
            if is_and {
                if !result.is_success() {
                    continue;
                }
            } else if result.is_success() {
                continue;
            }

            // For the last command in the chain, use original params (errexit not suppressed)
            // For earlier commands, suppress errexit
            let mut params = params.clone();

            let is_last = index == self.additional.len() - 1;
            if !is_last {
                params.suppress_errexit = true;
            }

            result = pipeline.execute(shell, &params).await?;
        }

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::Pipeline {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // Capture current timing if so requested.
        let stopwatch = self
            .timed
            .is_some()
            .then(timing::start_timing)
            .transpose()?;

        let mut params = params.clone();

        // If this pipeline is negated, suppress errexit for commands within it
        if self.bang {
            params.suppress_errexit = true;
        }

        let observe_int = sys::signal::interrupt_trap().is_some_and(|signal| {
            !shell.is_subshell()
                && shell.traps().handles(signal)
                && !params.host_owns_terminal()
                && !params.in_background()
        });
        // A child may signal the shell and exit before its wait future is polled.
        let interrupt = if observe_int {
            sys::signal::ForegroundInterrupt::watch()?
        } else {
            None
        };
        // Without job control the INT trap can run before Bash publishes the
        // completed pipeline's individual statuses.
        let previous_statuses = (interrupt.is_some() && !shell.options().enable_job_control)
            .then(|| shell.last_pipeline_statuses().to_vec());
        let mut hangup = if !shell.is_subshell()
            && !params.host_owns_terminal()
            && !params.in_background()
            && shell.traps().foreground_hangup_checker().is_none()
            && let Ok(signal) = "HUP".parse()
            && let Some(handler) = shell.traps().get_handler(signal)
        {
            sys::signal::ForegroundHangup::watch(handler.command.is_empty())?
        } else {
            None
        };

        // Spawn all the processes required for the pipeline, connecting outputs/inputs with pipes
        // as needed.
        let pipefail = shell.options().return_last_failure_from_pipeline;
        let spawn_results = spawn_pipeline_processes(self, shell, &params).await?;

        // Wait for the processes. This also has a side effect of updating pipeline status.
        let mut result = wait_for_pipeline_processes_and_update_status(
            self,
            spawn_results,
            shell,
            &params,
            pipefail,
            interrupt.as_ref(),
        )
        .await?;

        // Negation tests a completed pipeline's status. It cannot cancel an
        // exit from the shell, including one caused by a foreground signal.
        if self.bang && result.is_normal_flow() {
            result.exit_code = ExecutionExitCode::from(if result.is_success() { 1 } else { 0 });
        }

        if let Some(trap) = dispatch_foreground_traps(
            shell,
            &params,
            &result,
            interrupt.as_ref(),
            previous_statuses,
            hangup.as_mut(),
        )
        .await?
        {
            return Ok(trap);
        }

        // Update exit status.
        shell.set_last_exit_status(result.exit_code.into());

        // Fire the ERR trap if the pipeline failed in a non-conditional context.
        // We reuse `suppress_errexit` here because bash suppresses the ERR trap in
        // exactly the same contexts it suppresses errexit (conditionals, `!`-prefixed
        // pipelines, etc.). A pipeline that leaves this shell through `exit` or `return`
        // hasn't failed; its status is the one it leaves with. Only a stage run in this
        // shell can leave it: a stage in a shell of its own ended as a subshell, so
        // `: | exit 3` comes back here as a plain failed status.
        if !result.is_success() && result.is_normal_flow() && !params.suppress_errexit && !self.bang
        {
            if shell.traps().handles(crate::traps::TrapSignal::Err) {
                let trap_result = shell
                    .invoke_trap_handler(crate::traps::TrapSignal::Err, &params)
                    .await?;

                // An `exit` or `return` in the handler takes effect here, with its own status.
                //
                // TODO(traps): so should a `break` or `continue`, keeping the failed pipeline's
                // status, but the ERR trap also fires for the compound command around the
                // pipeline, where it would break again. Tracked by the compat case "trap ERR -
                // break in the handler ends the loop".
                if trap_result.is_return_or_exit() {
                    result = trap_result;
                    shell.set_last_exit_status(result.exit_code.into());
                }
            }
        }

        // Apply errexit if not suppressed (and not negated)
        if !params.suppress_errexit && !self.bang {
            shell.apply_errexit_if_enabled(&mut result);
        }

        // If requested, report timing.
        if let (Some(timed), Some(stopwatch)) = (&self.timed, &stopwatch)
            && let Some(mut stderr) = params.try_fd(shell, openfiles::OpenFiles::STDERR_FD)
        {
            let timing = stopwatch.stop()?;
            if timed.is_posix_output() {
                std::write!(
                    stderr,
                    "real {}\nuser {}\nsys {}\n",
                    timing::format_duration_posixly(&timing.wall),
                    timing::format_duration_posixly(&timing.user),
                    timing::format_duration_posixly(&timing.system),
                )?;
            } else {
                std::write!(
                    stderr,
                    "\nreal\t{}\nuser\t{}\nsys\t{}\n",
                    timing::format_duration_non_posixly(&timing.wall),
                    timing::format_duration_non_posixly(&timing.user),
                    timing::format_duration_non_posixly(&timing.system),
                )?;
            }
        }

        Ok(result)
    }
}

/// Runs deferred signal actions before a conditional or the next command can
/// observe the completed pipeline's status.
async fn dispatch_foreground_traps(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    result: &ExecutionResult,
    interrupt: Option<&sys::signal::ForegroundInterrupt>,
    previous_statuses: Option<Vec<u8>>,
    hangup: Option<&mut sys::signal::ForegroundHangup>,
) -> Result<Option<ExecutionResult>, error::Error> {
    if !result.is_normal_flow() {
        return Ok(None);
    }

    if interrupt.is_some_and(sys::signal::ForegroundInterrupt::take)
        && let Some(signal) = sys::signal::interrupt_trap()
    {
        let status = interrupt_trap_status(shell, result.exit_code);
        shell.set_last_exit_status(status);
        // Keep the trap's saved state off the common pipeline future. This
        // allocation only happens when a signal is pending.
        let trap = Box::pin(run_foreground_trap(
            shell,
            signal,
            params,
            previous_statuses,
        ))
        .await?;
        if !trap.is_normal_flow() {
            return Ok(Some(trap));
        }
    }
    if let Some(signal) = shell
        .traps()
        .take_foreground_hangup()
        .or_else(|| hangup.and_then(sys::signal::ForegroundHangup::take))
    {
        shell.set_last_exit_status(result.exit_code.into());
        let trap = Box::pin(run_foreground_trap(shell, signal, params, None)).await?;
        if !trap.is_normal_flow() {
            return Ok(Some(trap));
        }
    }
    Ok(None)
}

async fn run_foreground_trap(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    signal: crate::traps::TrapSignal,
    params: &ExecutionParameters,
    previous_statuses: Option<Vec<u8>>,
) -> Result<ExecutionResult, error::Error> {
    let statuses = if let Some(previous) = previous_statuses {
        std::mem::replace(shell.last_pipeline_statuses_mut(), previous)
    } else {
        shell.last_pipeline_statuses().to_vec()
    };
    let trap = shell.invoke_trap_handler(signal, params).await;
    *shell.last_pipeline_statuses_mut() = statuses;
    trap
}

/// Without job control Bash gives the INT trap the first stage's status.
fn interrupt_trap_status(
    shell: &Shell<impl extensions::ShellExtensions>,
    pipeline_status: ExecutionExitCode,
) -> u8 {
    if shell.options().enable_job_control {
        pipeline_status.into()
    } else {
        shell
            .last_pipeline_statuses()
            .first()
            .copied()
            .unwrap_or_else(|| pipeline_status.into())
    }
}

async fn spawn_pipeline_processes(
    pipeline: &ast::Pipeline,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
) -> Result<VecDeque<ExecutionSpawnResult>, error::Error> {
    let pipeline_len = pipeline.seq.len();
    let mut pipe_readers = vec![];
    let mut pipe_writers = vec![];
    let mut spawn_results = VecDeque::new();
    let mut process_group_id: Option<i32> = None;

    // Create pipes to use between commands, but only bother doing so if there's more than one
    // command.
    if pipeline_len > 1 {
        pipe_readers.reserve_exact(pipeline_len - 1);
        pipe_writers.reserve_exact(pipeline_len - 1);

        for _ in 0..(pipeline_len - 1) {
            let (reader, writer) = sys::pipes::pipe()?;
            pipe_readers.push(Some(reader.into()));
            pipe_writers.push(Some(writer.into()));
        }
        // Push `None` to the readers; it will be popped off by the *first* command, which will
        // mean that command gets its stdin from the execution parameters' current stdin.
        pipe_readers.push(None);
    }

    for (current_pipeline_index, command) in pipeline.seq.iter().enumerate() {
        //
        // We run a command directly in the current shell if either of the following is true:
        //     * There's only one command in the pipeline.
        //     * This is the *last* command in the pipeline, the lastpipe option is enabled, and job
        //       monitoring is disabled.
        // Otherwise, we spawn a separate subshell for each command in the pipeline.
        //

        let run_in_current_shell = pipeline_len == 1
            || (current_pipeline_index == pipeline_len - 1
                && shell.options().run_last_pipeline_cmd_in_current_shell
                && !shell.options().enable_job_control);

        // Set up parameters appropriate for this command.
        let mut cmd_params = params.clone();
        cmd_params.refresh_process_group_policy(shell.options().enable_job_control);

        // Install pipes.
        if let Some(Some(reader)) = pipe_readers.pop() {
            cmd_params.open_files.set_fd(OpenFiles::STDIN_FD, reader);
        }
        if let Some(Some(writer)) = pipe_writers.pop() {
            cmd_params.open_files.set_fd(OpenFiles::STDOUT_FD, writer);
        }

        // A stage in a shell of its own is a subshell: an error ends the stage
        // alone, reported on the stage's standard error.
        let stage_stderr = if run_in_current_shell {
            None
        } else {
            cmd_params.try_stderr(shell)
        };

        let pipeline_context = if !run_in_current_shell {
            // The first external process leads the group, even after a builtin.
            if process_group_id.is_some() {
                cmd_params.set_process_group_policy(ProcessGroupPolicy::SameProcessGroup);
            }

            PipelineExecutionContext {
                shell: commands::ShellForCommand::OwnedShell {
                    target: Box::new(shell.clone()),
                    parent: shell,
                },
                process_group_id,
            }
        } else {
            PipelineExecutionContext {
                shell: commands::ShellForCommand::ParentShell(shell),
                process_group_id,
            }
        };

        let spawn_result = match command
            .execute_in_pipeline(pipeline_context, cmd_params)
            .await
        {
            // A stage in a shell of its own that's done already ends here.
            Ok(ExecutionSpawnResult::Completed(result)) if !run_in_current_shell => {
                shell.end_subshell(Ok(result), || stage_stderr).into()
            }
            Ok(spawn_result) => spawn_result,
            Err(error) if !run_in_current_shell => {
                shell.end_subshell(Err(error), || stage_stderr).into()
            }
            Err(error) => return Err(error),
        };

        // Update the process group ID if something was spawned.
        if let ExecutionSpawnResult::StartedProcess(child) = &spawn_result {
            if process_group_id.is_none() {
                process_group_id = child.pgid();
            }
        }

        spawn_results.push_back(spawn_result);
    }

    Ok(spawn_results)
}

async fn wait_for_pipeline_processes_and_update_status(
    pipeline: &ast::Pipeline,
    process_spawn_results: VecDeque<ExecutionSpawnResult>,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    pipefail: bool,
    interrupt: Option<&sys::signal::ForegroundInterrupt>,
) -> Result<ExecutionResult, error::Error> {
    // Most single-stage builtins return immediately. Keep the larger wait state
    // off the pipeline's future, and allocate it only when execution can suspend.
    let mut job = jobs::Job::from_pipeline(process_spawn_results, pipefail);
    if !job.has_pending_stages() {
        if shell.options().interactive {
            params.restore_terminal_foreground()?;
        }
        return job.take_result(Some(shell.last_pipeline_statuses_mut()));
    }
    Box::pin(wait_for_pending_pipeline(
        pipeline, job, shell, params, interrupt,
    ))
    .await
}

async fn wait_for_pending_pipeline(
    pipeline: &ast::Pipeline,
    mut job: jobs::Job,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    interrupt: Option<&sys::signal::ForegroundInterrupt>,
) -> Result<ExecutionResult, error::Error> {
    params.observe_job(&mut job);
    let managed = job.managed_control();
    // Waiting replaces finished stages with their statuses, so capture terminal
    // ownership while the native child and its process group are still present.
    let owns_foreground = shell.options().interactive
        || (job.process_group_id().is_some() && !shell.is_subshell() && !params.in_background());
    let _foreground = if owns_foreground && managed.is_none() && !shell.is_subshell() {
        crate::terminal::ForegroundJob::track(job.process_group_id(), params)
    } else {
        None
    };
    let handles_interrupt =
        managed.is_none() && !params.host_owns_terminal() && !params.in_background();
    let monitored = shell.options().enable_job_control && job.own_process_group().is_some();
    let mut shell_received_int = false;
    let waited = if params.in_background() && managed.is_some() {
        job.wait_stages_until_exit().await.map(|()| None)
    } else if handles_interrupt && interrupt.is_none() {
        let mut interruption = sys::signal::WaitSignals::new(true, &[])?;
        let wait = job.wait_stages(Some(params));
        tokio::pin!(wait);
        // Observe the shell's SIGINT but wait for the foreground job to settle before
        // deciding whether it was also an interrupt for the shell.
        tokio::select! {
            biased;
            _ = interruption.recv() => {
                shell_received_int = true;
                wait.await
            }
            result = &mut wait => result,
        }
    } else {
        job.wait_stages(Some(params)).await
    };
    let restored = if owns_foreground {
        managed.map_or_else(
            || params.restore_terminal_foreground(),
            |managed| managed.set_foreground(false),
        )
    } else {
        Ok(())
    };
    let stopped = waited?;
    restored?;

    if let Some(signal) = stopped {
        job.command_line = pipeline.to_string();
        let mut stderr = params.stderr(shell);
        let job = shell.jobs_mut().add_as_current(job);
        params.note_stopped_job(job.id);

        // The carriage return overwrites the terminal's ^Z echo.
        writeln!(stderr, "\r{job}")?;
        Ok(ExecutionResult::from_stop_signal(signal))
    } else if handles_interrupt {
        finish_foreground_pipeline(
            &mut job,
            shell,
            params,
            monitored,
            shell_received_int || interrupt.is_some_and(sys::signal::ForegroundInterrupt::pending),
        )
    } else {
        job.take_result(Some(shell.last_pipeline_statuses_mut()))
    }
}

fn finish_foreground_pipeline(
    job: &mut jobs::Job,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    monitored: bool,
    shell_received_int: bool,
) -> Result<ExecutionResult, error::Error> {
    use crate::traps::TrapSignal;
    let Ok(int @ TrapSignal::Signal(signal)) = TrapSignal::try_from("INT") else {
        return job.take_result(Some(shell.last_pipeline_statuses_mut()));
    };
    let signal = signal as i32;
    let any_stage_interrupted = job.any_stage_terminated_by(signal);
    let last_stage_interrupted = job.last_stage_terminated_by(signal);
    let result = job.take_result(Some(shell.last_pipeline_statuses_mut()))?;
    let interactive = shell.options().interactive;

    let trapped = shell.traps().handles(int);
    if monitored && !interactive && any_stage_interrupted && !shell_received_int {
        let invoked_with_command = shell.options().command_string_mode
            || shell
                .call_stack()
                .iter()
                .any(|frame| frame.frame_type.is_command_string());
        // The signal only reached the job. With an INT handler a script or
        // redirected stdin resumes at the next input unit, while -c exits 1.
        return match (trapped, invoked_with_command) {
            (true, false) => Err(error::ErrorKind::InputAbortedByInterrupt.into()),
            (true, true) => Ok(ExecutionResult {
                next_control_flow: ExecutionControlFlow::ExitShell,
                exit_code: ExecutionExitCode::GeneralError,
            }),
            (false, _) => Ok(ExecutionResult {
                next_control_flow: ExecutionControlFlow::ExitShell,
                exit_code: ExecutionExitCode::Interrupted,
            }),
        };
    }

    if !trapped
        && ((monitored && any_stage_interrupted) || (shell_received_int && last_stage_interrupted))
    {
        if interactive {
            shell.set_last_exit_status(ExecutionExitCode::Interrupted.into());
            writeln!(params.stderr(shell))?;
        }
        return Err(error::ErrorKind::Interrupted.into());
    }

    Ok(result)
}

#[async_trait::async_trait]
impl<SE: extensions::ShellExtensions> ExecuteInPipeline<SE> for ast::Command {
    async fn execute_in_pipeline(
        &self,
        mut pipeline_context: PipelineExecutionContext<'_, SE>,
        mut params: ExecutionParameters,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        if pipeline_context.shell.options().do_not_execute_commands {
            return Ok(ExecutionSpawnResult::Completed(ExecutionResult::success()));
        }

        // Updates the shell with information about the currently executing command.
        pipeline_context.shell.set_current_cmd(self);

        match self {
            Self::Simple(simple) => simple.execute_in_pipeline(pipeline_context, params).await,
            Self::Compound(compound, redirects) => {
                // Set up any additional redirects.
                if let Some(redirects) = redirects {
                    for redirect in &redirects.0 {
                        setup_redirect(&mut pipeline_context.shell, &mut params, redirect).await?;
                    }
                }

                match pipeline_context.shell {
                    // An owned shell is a discarded clone, so this stage can run asynchronously.
                    // That lets the pipeline start readers before writers fill the pipe.
                    commands::ShellForCommand::OwnedShell { target, .. } => {
                        let task = spawn_compound_in_subshell(*target, compound.clone(), params);
                        Ok(ExecutionSpawnResult::StartedTask(task.await))
                    }
                    commands::ShellForCommand::ParentShell(shell) => {
                        Ok(compound.execute(shell, &params).await?.into())
                    }
                }
            }
            Self::Function(func) => Ok(func
                .execute(&mut pipeline_context.shell, &params)
                .await?
                .into()),
        }
    }
}

enum WhileOrUntil {
    While,
    Until,
}

#[async_trait::async_trait]
impl Execute for ast::CompoundCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        match self {
            Self::BraceGroup(ast::BraceGroupCommand { list, .. }) => {
                list.execute(shell, params).await
            }
            Self::Subshell(ast::SubshellCommand { list, .. }) => {
                // Clone off a new subshell, and run the body of the subshell there.
                // TODO(source-info): Do we need to reset the line number?
                let mut subshell = shell.clone();

                // Handle errors within the subshell context to prevent fatal errors
                // from propagating to the parent shell.
                let result = list.execute(&mut subshell, params).await;
                Ok(shell.end_subshell(result, || Some(params.stderr(shell))))
            }
            Self::ForClause(f) => f.execute(shell, params).await,
            Self::CaseClause(c) => c.execute(shell, params).await,
            Self::IfClause(i) => i.execute(shell, params).await,
            Self::WhileClause(w) => (WhileOrUntil::While, w).execute(shell, params).await,
            Self::UntilClause(u) => (WhileOrUntil::Until, u).execute(shell, params).await,
            Self::Arithmetic(a) => a.execute(shell, params).await,
            Self::ArithmeticForClause(a) => a.execute(shell, params).await,
            Self::Coprocess(c) => c.execute(shell, params).await,
            Self::ExtendedTest(e) => {
                let result =
                    if extendedtests::eval_extended_test_expr(&e.expr, shell, params).await? {
                        0
                    } else {
                        1
                    };
                Ok(ExecutionResult::new(result))
            }
        }
    }
}

#[async_trait::async_trait]
impl Execute for ast::CoprocessCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        if shell.options().do_not_execute_commands {
            return Ok(ExecutionResult::success());
        }

        // Resolve the name of the variable that will receive the coprocess's file descriptors.
        let name = self
            .name
            .as_ref()
            .map_or(Cow::Borrowed("COPROC"), |w| Cow::Owned(w.to_string()));

        if !valid_variable_name(&name) {
            writeln!(
                params.stderr(shell),
                "coproc {name}: not a valid identifier"
            )?;
            return Ok(ExecutionExitCode::GeneralError.into());
        }

        // Set up the pipes that we'll use to communicate with the coprocess.
        let (stdin_reader, stdin_writer) = sys::pipes::pipe()?;
        let (stdout_reader, stdout_writer) = sys::pipes::pipe()?;

        // Allocate new fds in the (parent) shell for the read end of the coprocess's stdout
        // and the write end of the coprocess's stdin.
        let stdout_fd = shell.open_files_mut().add(stdout_reader.into())?;
        let stdin_fd = shell.open_files_mut().add(stdin_writer.into())?;

        // Crete a subshell that the coprocess will own and run in.
        let mut child_shell = shell.clone();
        child_shell.options_mut().interactive = false;

        // Setup redirection for the coprocess's shell's stdin/stdout.
        let mut child_params = params.clone();
        child_params
            .open_files
            .set_fd(OpenFiles::STDIN_FD, stdin_reader.into());
        child_params
            .open_files
            .set_fd(OpenFiles::STDOUT_FD, stdout_writer.into());

        let body = self.body.clone();
        let join_handle =
            shell.task_spawner().spawn(async move {
                let pipeline_context = PipelineExecutionContext {
                    shell: commands::ShellForCommand::ParentShell(&mut child_shell),
                    process_group_id: None,
                };
                let spawn_result = body
                    .execute_in_pipeline(pipeline_context, child_params)
                    .await?;
                let (outcome, signal) = spawn_result.wait_with_signal().await?;
                match outcome {
                    ExecutionWaitResult::Completed(result) => Ok(result),
                    ExecutionWaitResult::Stopped(_) => Ok(signal
                        .map_or_else(ExecutionResult::stopped, ExecutionResult::from_stop_signal)),
                }
            });

        let job = shell.add_background_job(jobs::Job::new(
            [jobs::JobTask::Internal(join_handle)],
            format!("coproc {name}"),
            jobs::JobState::Running,
        ));
        let job_id = job.wait_id();

        // Fill out the fd variable.
        let arr_value = ShellValue::from(vec![stdout_fd.to_string(), stdin_fd.to_string()]);
        shell
            .env_mut()
            .set_global(name.clone(), ShellVariable::new(arr_value))?;

        // Set the job ID for the coprocess in a separate variable with the _PID suffix.
        let pid_name = format!("{name}_PID");
        shell
            .env_mut()
            .set_global(pid_name, ShellVariable::new(job_id.to_string()))?;

        Ok(ExecutionResult::success())
    }
}

#[async_trait::async_trait]
impl Execute for ast::ForClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();

        // If we were given explicit words to iterate over, then expand them all, with splitting
        // enabled.
        let expanded_values = if let Some(unexpanded_values) = &self.values {
            expand_words(shell, params, unexpanded_values).await?
        } else {
            // Otherwise, we use the current positional parameters.
            shell.current_shell_args().to_vec()
        };

        for value in expanded_values {
            if shell.options().print_commands_and_arguments {
                if let Some(unexpanded_values) = &self.values {
                    shell
                        .trace_command(
                            params,
                            std::format!(
                                "for {} in {}",
                                self.variable_name,
                                unexpanded_values.iter().join(" ")
                            ),
                        )
                        .await;
                } else {
                    shell
                        .trace_command(params, std::format!("for {}", self.variable_name))
                        .await;
                }
            }

            // Update the variable.
            shell.env_mut().update_or_add(
                &self.variable_name,
                ShellValueLiteral::Scalar(value),
                |_| Ok(()),
                EnvironmentLookup::Anywhere,
                EnvironmentScope::Global,
            )?;

            result = self.body.list.execute(shell, params).await?;
            if result.is_return_or_exit() {
                break;
            }

            let is_break = result.is_break();

            result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();

            if is_break || result.is_continue() {
                break;
            }
        }

        shell.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::CaseClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // N.B. One would think it makes sense to trace the expanded value being switched
        // on, but that's not it.
        if shell.options().print_commands_and_arguments {
            shell
                .trace_command(params, std::format!("case {} in", self.value))
                .await;
        }

        let expanded_value = expansion::basic_expand_word(shell, params, &self.value).await?;
        let mut result: ExecutionResult = ExecutionResult::success();
        let mut force_execute_next_case = false;

        for case in &self.cases {
            if force_execute_next_case {
                force_execute_next_case = false;
            } else {
                let mut matches = false;
                for pattern in &case.patterns {
                    let expanded_pattern = expansion::basic_expand_pattern(shell, params, pattern)
                        .await?
                        .set_extended_globbing(shell.options().extended_globbing)
                        .set_case_insensitive(shell.options().case_insensitive_conditionals);

                    if expanded_pattern.exactly_matches(expanded_value.as_str())? {
                        matches = true;
                        break;
                    }
                }

                if !matches {
                    continue;
                }
            }

            result = if let Some(case_cmd) = &case.cmd {
                case_cmd.execute(shell, params).await?
            } else {
                ExecutionResult::success()
            };

            // Check for early return (return/exit) or loop control flow (break/continue)
            if !result.is_normal_flow() {
                break;
            }

            match case.post_action {
                ast::CaseItemPostAction::ExitCase => break,
                ast::CaseItemPostAction::UnconditionallyExecuteNextCaseItem => {
                    force_execute_next_case = true;
                }
                ast::CaseItemPostAction::ContinueEvaluatingCases => (),
            }
        }

        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::IfClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // Execute condition with errexit suppressed
        let mut condition_params = params.clone();
        condition_params.suppress_errexit = true;
        let condition = self.condition.execute(shell, &condition_params).await?;

        // Check if the condition itself resulted in non-normal control flow.
        if !condition.is_normal_flow() {
            return Ok(condition);
        }

        if condition.is_success() {
            return self.then.execute(shell, params).await;
        }

        if let Some(elses) = &self.elses {
            for else_clause in elses {
                match &else_clause.condition {
                    Some(else_condition) => {
                        let else_condition_result =
                            else_condition.execute(shell, &condition_params).await?;

                        // Check if the elif condition caused non-normal control flow.
                        if !else_condition_result.is_normal_flow() {
                            return Ok(else_condition_result);
                        }

                        if else_condition_result.is_success() {
                            return else_clause.body.execute(shell, params).await;
                        }
                    }
                    None => {
                        return else_clause.body.execute(shell, params).await;
                    }
                }
            }
        }

        // If we got down here, then no branch was taken; we make sure to
        // reset the last exit status to success and then return success.
        let result = ExecutionResult::success();
        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for (WhileOrUntil, &ast::WhileOrUntilClauseCommand) {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let is_while = match self.0 {
            WhileOrUntil::While => true,
            WhileOrUntil::Until => false,
        };
        let test_condition = &self.1.0;
        let body = &self.1.1;

        let mut result = ExecutionResult::success();

        // Execute loop condition with errexit suppressed
        let mut condition_params = params.clone();
        condition_params.suppress_errexit = true;

        loop {
            let condition_result = test_condition.execute(shell, &condition_params).await?;

            // Update status for condition
            shell.set_last_exit_status(condition_result.exit_code.into());

            if !condition_result.is_normal_flow() {
                result = condition_result;

                // If the condition has break/continue, the while/until loop itself
                // consumes one level. We need to decrement the level before returning.
                result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();
                break;
            }

            if condition_result.is_success() != is_while {
                break;
            }

            result = body.list.execute(shell, params).await?;
            if result.is_return_or_exit() {
                break;
            }

            let is_break = result.is_break();

            result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();

            if is_break || result.is_continue() {
                break;
            }
        }

        shell.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::ArithmeticCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let value = self.expr.eval(shell, params, true).await?;
        let result = if value != 0 {
            ExecutionResult::success()
        } else {
            ExecutionResult::general_error()
        };

        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::ArithmeticForClauseCommand {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();
        if let Some(initializer) = &self.initializer {
            initializer.eval(shell, params, true).await?;
        }

        loop {
            if let Some(condition) = &self.condition {
                // An empty condition (e.g., `for (( ; ; ))`) means "always true".
                if !condition.value.is_empty() && condition.eval(shell, params, true).await? == 0 {
                    break;
                }
            }

            result = self.body.list.execute(shell, params).await?;
            if result.is_return_or_exit() {
                break;
            }

            let is_break = result.is_break();

            result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();

            if is_break || result.is_continue() {
                break;
            }

            if let Some(updater) = &self.updater {
                updater.eval(shell, params, true).await?;
            }
        }

        shell.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }
}

#[async_trait::async_trait]
impl Execute for ast::FunctionDefinition {
    async fn execute(
        &self,
        shell: &mut Shell<impl extensions::ShellExtensions>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let func_name = self.fname.value.clone();

        if shell
            .funcs()
            .get(&func_name)
            .is_some_and(crate::functions::Registration::is_readonly)
        {
            writeln!(params.stderr(shell), "{func_name}: readonly function")?;
            let result = ExecutionResult::general_error();
            shell.set_last_exit_status(result.exit_code.into());
            return Ok(result);
        }

        // In POSIX mode, function names can't shadow special builtins.
        if shell.options().posix_mode
            && shell
                .builtins()
                .get(&func_name)
                .is_some_and(|r| r.is_special())
        {
            return Err(
                error::Error::from(error::ErrorKind::FunctionNameShadowsSpecialBuiltin {
                    name: func_name,
                })
                .into_fatal(),
            );
        }

        // The function definition's source context should be the same as the current frame
        // so we directly pass that through.
        let source_info = shell
            .call_stack()
            .current_frame()
            .map_or_else(crate::SourceInfo::default, |frame| {
                frame.adjusted_source_info()
            });
        shell.define_func(func_name, self.clone(), &source_info);

        let result = ExecutionResult::success();
        shell.set_last_exit_status(result.exit_code.into());

        Ok(result)
    }
}

#[async_trait::async_trait]
#[allow(clippy::too_many_lines)]
impl<SE: extensions::ShellExtensions> ExecuteInPipeline<SE> for ast::SimpleCommand {
    async fn execute_in_pipeline(
        &self,
        mut context: PipelineExecutionContext<'_, SE>,
        mut params: ExecutionParameters,
    ) -> Result<ExecutionSpawnResult, error::Error> {
        params.clear_redirection_wait();
        let prefix_iter = self.prefix.as_ref().map(|s| s.0.iter()).unwrap_or_default();
        let suffix_iter = self.suffix.as_ref().map(|s| s.0.iter()).unwrap_or_default();
        let cmd_name_items = self
            .word_or_name
            .as_ref()
            .map(|won| CommandPrefixOrSuffixItem::Word(won.clone()));

        let mut assignments = vec![];
        let mut args: Vec<CommandArg> = vec![];
        let mut command_takes_assignments = false;

        // Capture the status change count before expansion, so we can detect
        // if expansion (e.g., command substitution) set an exit status.
        let status_change_count_before_expansion = context.shell.last_exit_status_change_count();

        for item in prefix_iter.chain(cmd_name_items.iter()).chain(suffix_iter) {
            match item {
                CommandPrefixOrSuffixItem::IoRedirect(redirect) => {
                    if let Err(e) = setup_redirect(&mut context.shell, &mut params, redirect).await
                    {
                        writeln!(params.stderr(&context.shell), "error: {e}")?;
                        return Ok(ExecutionResult::general_error().into());
                    }
                }
                CommandPrefixOrSuffixItem::ProcessSubstitution(kind, subshell_command) => {
                    let (installed_fd_num, substitution_file) = setup_process_substitution(
                        &mut context.shell,
                        &params,
                        kind,
                        subshell_command,
                    )?;
                    params.clear_redirection_wait();

                    params
                        .open_files
                        .set_fd(installed_fd_num, substitution_file);

                    args.push(CommandArg::String(std::format!(
                        "/dev/fd/{installed_fd_num}"
                    )));
                }
                CommandPrefixOrSuffixItem::AssignmentWord(assignment, word) => {
                    if args.is_empty() {
                        // If we haven't yet seen any arguments, then this must be a proper
                        // scoped assignment. Add it to the list we're accumulating.
                        assignments.push(assignment);
                    } else {
                        if command_takes_assignments {
                            // This looks like an assignment, and the command being invoked is a
                            // well-known builtin that takes arguments that need to function like
                            // assignments (but which are processed by the builtin).
                            let expanded =
                                expand_assignment(&mut context.shell, &params, assignment).await?;
                            args.push(CommandArg::Assignment(expanded));
                        } else {
                            // This *looks* like an assignment, but it's really a string we should
                            // fully treat as a regular looking
                            // argument.
                            let mut next_args = expansion::full_expand_and_split_word(
                                &mut context.shell,
                                &params,
                                word,
                            )
                            .await?
                            .into_iter()
                            .map(CommandArg::String)
                            .collect();
                            args.append(&mut next_args);
                        }
                    }
                }
                CommandPrefixOrSuffixItem::Word(arg) => {
                    let mut next_args =
                        expansion::full_expand_and_split_word(&mut context.shell, &params, arg)
                            .await?;

                    if args.is_empty() {
                        if let Some(cmd_name) = next_args.first() {
                            // Aliases are only expanded when `expand_aliases` is enabled; it's
                            // enabled by default for interactive shells.
                            if context.shell.options().expand_aliases
                                && let Some(alias_value) =
                                    context.shell.aliases().get(cmd_name.as_str())
                            {
                                //
                                // TODO(#57): This is a total hack; aliases are supposed to be
                                // handled much earlier in the process.
                                //
                                // N.B. Tokenizing first releases our borrow of the shell's aliases,
                                // so we can take a mutable borrow of the shell to expand the words.
                                let alias_words = tokenize_alias_body(&context.shell, alias_value);
                                let mut alias_pieces =
                                    expand_words(&mut context.shell, &params, alias_words).await?;

                                next_args.remove(0);
                                alias_pieces.append(&mut next_args);

                                next_args = alias_pieces;
                            }

                            // Check if we're going to be invoking a special declaration builtin.
                            // That will change how we parse and process args. (An alias with an
                            // empty body leaves us with no words at all.)
                            if let Some(first_arg) = next_args.first()
                                && context
                                    .shell
                                    .builtins()
                                    .get(first_arg.as_str())
                                    .is_some_and(|r| {
                                        r.is_enabled()
                                            && r.declaration_role()
                                                == builtins::DeclarationRole::Utility
                                    })
                            {
                                command_takes_assignments = true;
                            }
                        }
                    }

                    let mut next_args = next_args.into_iter().map(CommandArg::String).collect();
                    args.append(&mut next_args);
                }
            }
        }

        // If we have a command, then execute it.
        if let Some(CommandArg::String(cmd_name)) = args.first() {
            let cmd_name = cmd_name.clone();
            let mut stderr = params.stderr(&context.shell);

            let (owned_shell, parent_shell) = match context.shell {
                commands::ShellForCommand::ParentShell(shell) => (None, shell),
                commands::ShellForCommand::OwnedShell { target, parent } => (Some(target), parent),
            };
            let in_owned_shell = owned_shell.is_some();

            let shell = if let Some(owned_shell) = owned_shell {
                commands::ShellForCommand::OwnedShell {
                    target: owned_shell,
                    parent: parent_shell,
                }
            } else {
                commands::ShellForCommand::ParentShell(parent_shell)
            };

            let context = PipelineExecutionContext {
                shell,
                process_group_id: context.process_group_id,
            };

            match execute_command(context, params, cmd_name, &assignments, args).await {
                Ok(result) => Ok(result),
                // In a shell of its own, as an expansion error in a prefix
                // assignment is, an error ends the stage alone.
                Err(err) if in_owned_shell => {
                    Ok(parent_shell.end_subshell(Err(err), || Some(stderr)).into())
                }
                Err(err) if err.is_interrupted() => Err(err),
                Err(err) => {
                    let _ = parent_shell.display_error(&mut stderr, &err);

                    let result = err.into_result(parent_shell);
                    Ok(result.into())
                }
            }
        } else {
            // No command to run; assignments must be applied to this shell.
            for assignment in assignments {
                // Apply the assignment. Don't mark as fatal - let errors be handled
                // at the program level so multiple complete_commands can execute independently.
                apply_assignment(
                    assignment,
                    &mut context.shell,
                    &params,
                    false,
                    None,
                    EnvironmentScope::Global,
                )
                .await?;
            }

            // Assignment-only statements clear $_ (set to empty string).
            // This matches bash behavior where assignments don't have a "last
            // argument".
            context.shell.update_last_arg_variable(None);

            // We need to set the last exit status to indicate assignment success,
            // but only if there was no status set during expansion. We use the
            // status count captured before expansion to detect if command
            // substitution (or other expansion) set an exit status.
            if status_change_count_before_expansion == context.shell.last_exit_status_change_count()
            {
                context.shell.set_last_exit_status(0);
            }

            // Return the last exit status we have; in some cases, an expansion
            // might result in a non-zero exit status stored in the shell.
            Ok(ExecutionResult::new(context.shell.last_exit_status()).into())
        }
    }
}

async fn execute_command(
    context: PipelineExecutionContext<'_, impl extensions::ShellExtensions>,
    params: ExecutionParameters,
    cmd_name: String,
    assignments: &[&ast::Assignment],
    args: Vec<CommandArg>,
) -> Result<ExecutionSpawnResult, error::Error> {
    // Run the command in a new ephemeral environment scope, for its variable assignments.
    let mut scoped;
    let mut shell = match context.shell {
        commands::ShellForCommand::ParentShell(shell) => {
            // The scope is left however the command ends, even if it's cancelled.
            scoped = shell.enter_scope(EnvironmentScope::Command);
            commands::ShellForCommand::ParentShell(&mut scoped)
        }
        commands::ShellForCommand::OwnedShell { mut target, parent } => {
            // The command's shell is discarded after it runs, scope and all.
            target.env_mut().push_scope(EnvironmentScope::Command);
            commands::ShellForCommand::OwnedShell { target, parent }
        }
    };

    for assignment in assignments {
        // Ensure it's tagged as exported and created in the command scope.
        apply_assignment(
            assignment,
            &mut shell,
            &params,
            true,
            Some(EnvironmentScope::Command),
            EnvironmentScope::Command,
        )
        .await?;
    }

    if shell.options().print_commands_and_arguments {
        shell
            .trace_command(
                &params,
                args.iter().map(|arg| arg.quote_for_tracing()).join(" "),
            )
            .await;
    }

    // Construct the command struct.
    let mut cmd = commands::SimpleCommand::new(shell, params, cmd_name, args);
    cmd.process_group_id = context.process_group_id;

    // Run through any pre-execution hooks as best effort.
    let _ = commands::on_preexecute(&mut cmd).await;

    // Execute
    // TODO(jobs): do we need to move self back to foreground on error here?
    cmd.execute().await
}

/// Tokenizes the body of an alias into the unexpanded words that should replace the aliased command
/// name.
///
/// This only handles alias bodies that amount to a simple sequence of words; bodies containing
/// operators (pipes, redirections, `&&`, ...) and recursive expansion of chained aliases require
/// alias substitution to happen in the tokenizer instead (see issue #57).
fn tokenize_alias_body(
    shell: &Shell<impl extensions::ShellExtensions>,
    alias_value: &str,
) -> Vec<String> {
    // Tokenize the body the same way the shell would tokenize any other input it's given.
    let options = shell.parser_options().tokenizer_options();

    // If we can't tokenize the body, fall back to naively splitting it on whitespace.
    brushx_parser::tokenize_str_with_options(alias_value, &options).map_or_else(
        |_| {
            alias_value
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect()
        },
        |tokens| tokens.iter().map(|t| t.to_str().to_owned()).collect(),
    )
}

/// Expands the given words, with splitting enabled, yielding the fields they expand to.
async fn expand_words(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    words: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Vec<String>, error::Error> {
    // N.B. Expansion needs `&mut shell`, so the words have to be expanded in sequence.
    let mut fields = vec![];
    for word in words {
        fields.extend(expansion::full_expand_and_split_word(shell, params, word).await?);
    }
    Ok(fields)
}

async fn expand_assignment(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    assignment: &ast::Assignment,
) -> Result<ast::Assignment, error::Error> {
    let value = expand_assignment_value(shell, params, &assignment.value).await?;
    Ok(ast::Assignment {
        name: basic_expand_assignment_name(shell, params, &assignment.name).await?,
        value,
        append: assignment.append,
        loc: assignment.loc.clone(),
    })
}

async fn basic_expand_assignment_name(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    name: &ast::AssignmentName,
) -> Result<ast::AssignmentName, error::Error> {
    match name {
        ast::AssignmentName::VariableName(name) => {
            let expanded = expansion::basic_expand_word(shell, params, name).await?;
            Ok(ast::AssignmentName::VariableName(expanded))
        }
        ast::AssignmentName::ArrayElementName(name, index) => {
            let expanded_name = expansion::basic_expand_word(shell, params, name).await?;
            let expanded_index = expansion::basic_expand_word(shell, params, index).await?;
            Ok(ast::AssignmentName::ArrayElementName(
                expanded_name,
                expanded_index,
            ))
        }
    }
}

async fn expand_assignment_value(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    value: &ast::AssignmentValue,
) -> Result<ast::AssignmentValue, error::Error> {
    let expanded = match value {
        ast::AssignmentValue::Scalar(s) => {
            let expanded_word = expansion::basic_expand_assignment_word(shell, params, s).await?;
            ast::AssignmentValue::Scalar(ast::Word::from(expanded_word))
        }
        ast::AssignmentValue::Array(arr) => {
            let mut expanded_values = vec![];
            for (key, value) in arr {
                if let Some(k) = key {
                    let expanded_key = expansion::basic_expand_assignment_word(shell, params, k)
                        .await?
                        .into();
                    let expanded_value =
                        expansion::basic_expand_assignment_word(shell, params, value)
                            .await?
                            .into();
                    expanded_values.push((Some(expanded_key), expanded_value));
                } else {
                    // Array elements are treated as regular words, not assignments
                    let split_expanded_value =
                        expansion::full_expand_and_split_word(shell, params, value).await?;
                    for expanded_value in split_expanded_value {
                        expanded_values.push((None, expanded_value.into()));
                    }
                }
            }

            ast::AssignmentValue::Array(expanded_values)
        }
    };

    Ok(expanded)
}

#[expect(clippy::too_many_lines)]
async fn apply_assignment(
    assignment: &ast::Assignment,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    mut export: bool,
    required_scope: Option<EnvironmentScope>,
    creation_scope: EnvironmentScope,
) -> Result<(), error::Error> {
    // Figure out if we are trying to assign to a variable or assign to an element of an existing
    // array.
    let mut array_index;
    let variable_name = match &assignment.name {
        ast::AssignmentName::VariableName(name) => {
            array_index = None;
            name
        }
        ast::AssignmentName::ArrayElementName(name, index) => {
            let expanded = expansion::basic_expand_word(shell, params, index).await?;
            array_index = Some(expanded);
            name
        }
    };

    // Expand the values.
    let new_value = match &assignment.value {
        ast::AssignmentValue::Scalar(unexpanded_value) => {
            let value =
                expansion::basic_expand_assignment_word(shell, params, unexpanded_value).await?;
            ShellValueLiteral::Scalar(value)
        }
        ast::AssignmentValue::Array(unexpanded_values) => {
            let mut elements = vec![];
            for (unexpanded_key, unexpanded_value) in unexpanded_values {
                let key = match unexpanded_key {
                    Some(unexpanded_key) => Some(
                        expansion::basic_expand_assignment_word(shell, params, unexpanded_key)
                            .await?,
                    ),
                    None => None,
                };

                if key.is_some() {
                    let value =
                        expansion::basic_expand_assignment_word(shell, params, unexpanded_value)
                            .await?;
                    elements.push((key, value));
                } else {
                    // Array elements are treated as regular words, not assignments
                    let values =
                        expansion::full_expand_and_split_word(shell, params, unexpanded_value)
                            .await?;
                    for value in values {
                        elements.push((None, value));
                    }
                }
            }
            ShellValueLiteral::Array(ArrayLiteral(elements))
        }
    };

    if shell.options().print_commands_and_arguments {
        let op = if assignment.append { "+=" } else { "=" };
        shell
            .trace_command(params, std::format!("{}{op}{new_value}", assignment.name))
            .await;
    }

    // See if we need to eval an array index.
    if let Some(idx) = &array_index {
        // An array subscript is arithmetically evaluated unless the target is an
        // associative array (in which case the subscript is used as a literal key).
        // A scalar or unset/untyped variable becomes an indexed array, so its
        // subscript still needs to be evaluated.
        let will_be_indexed_array =
            if let Some((_, existing_value)) = shell.env().get(variable_name) {
                !matches!(
                    existing_value.value(),
                    ShellValue::AssociativeArray(_)
                        | ShellValue::Unset(ShellValueUnsetType::AssociativeArray)
                )
            } else {
                true
            };

        if will_be_indexed_array {
            array_index = Some(
                arithmetic::expand_and_eval(shell, params, idx.as_str(), false)
                    .await?
                    .to_string(),
            );
        }
    }

    // Read option before taking mutable borrow on env.
    let export_variables_on_modification = shell.options().export_variables_on_modification;

    // Like bash, a variable for one command can't override a readonly one: report that and
    // skip this assignment. The command still runs.
    if required_scope.is_some()
        && shell
            .env()
            .get(variable_name.as_str())
            .is_some_and(|(_, var)| var.is_readonly())
    {
        let err = error::Error::from(error::ErrorKind::ReadonlyVariable);
        let _ = shell.display_error(&mut params.stderr(shell), &err);
        return Ok(());
    }

    // See if we can find an existing value associated with the variable. A variable for one
    // command (e.g. `FOO=1 cmd`) can only be one already set for that same command, in its
    // own scope -- not one set for a command it was called from.
    let lookup = required_scope.map_or(
        EnvironmentLookup::Anywhere,
        EnvironmentLookup::OnlyInCurrent,
    );
    let existing_value = shell
        .env_mut()
        .get_mut_using_policy(variable_name.as_str(), lookup);
    if let Some(existing_value) = existing_value {
        if let Some(array_index) = array_index {
            match new_value {
                ShellValueLiteral::Scalar(s) => {
                    existing_value.assign_at_index(array_index, s, assignment.append)?;
                }
                ShellValueLiteral::Array(_) => {
                    return Err(error::ErrorKind::AssigningListToArrayMember.into());
                }
            }
        } else {
            if !export
                && export_variables_on_modification
                && !matches!(new_value, ShellValueLiteral::Array(_))
            {
                export = true;
            }

            existing_value.assign(new_value, assignment.append)?;
        }

        if export {
            existing_value.export();
        }

        // That's it!
        return Ok(());
    }

    // If we fell down here, then we need to add it.
    let new_value = if let Some(array_index) = array_index {
        match new_value {
            ShellValueLiteral::Scalar(s) => {
                ShellValue::indexed_array_from_literals(ArrayLiteral(vec![(Some(array_index), s)]))
            }
            ShellValueLiteral::Array(_) => {
                return Err(error::ErrorKind::AssigningListToArrayMember.into());
            }
        }
    } else {
        match new_value {
            ShellValueLiteral::Scalar(s) => {
                export = export || shell.options().export_variables_on_modification;

                // A new variable for a command (e.g. `FOO+=x cmd`) appends to the value the
                // variable has where it's visible, as that variable would (e.g. adding, for
                // an integer); the result is a plain string.
                let s = match shell.env().get(variable_name.as_str()) {
                    Some((_, visible)) if assignment.append => {
                        let mut appended = visible.clone();
                        appended.assign(ShellValueLiteral::Scalar(s), true)?;
                        appended.value().to_cow_str(shell).into_owned()
                    }
                    _ => s,
                };
                ShellValue::String(s)
            }
            ShellValueLiteral::Array(values) => ShellValue::indexed_array_from_literals(values),
        }
    };

    let mut new_var = ShellVariable::new(new_value);

    if export {
        new_var.export();
    }

    shell.env_mut().add(variable_name, new_var, creation_scope)
}

#[expect(clippy::too_many_lines)]
pub(crate) async fn setup_redirect(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &'_ mut ExecutionParameters,
    redirect: &ast::IoRedirect,
) -> Result<(), error::Error> {
    match redirect {
        ast::IoRedirect::OutputAndError(f, append) => {
            let mut expanded_fields =
                expansion::full_expand_and_split_word(shell, params, f).await?;
            if expanded_fields.len() != 1 {
                return Err(error::ErrorKind::InvalidRedirection.into());
            }

            let expanded_file_path = expanded_fields.remove(0);
            setup_redirect_output_and_error_to(shell, params, &expanded_file_path, *append)?;
        }

        ast::IoRedirect::File(specified_fd_num, kind, target) => {
            match target {
                ast::IoFileRedirectTarget::Filename(f) => {
                    let mut options = std::fs::File::options();

                    let mut expanded_fields =
                        expansion::full_expand_and_split_word(shell, params, f).await?;

                    if expanded_fields.len() != 1 {
                        return Err(error::ErrorKind::InvalidRedirection.into());
                    }

                    let expanded_file_path = expanded_fields.remove(0);
                    let target = Path::new(&expanded_file_path);

                    let default_fd_if_unspecified = get_default_fd_for_redirect_kind(kind);
                    match kind {
                        ast::IoFileRedirectKind::Read => {
                            options.read(true);
                        }
                        ast::IoFileRedirectKind::Write => {
                            if shell
                                .options()
                                .disallow_overwriting_regular_files_via_output_redirection
                            {
                                // First check to see if the path points to an existing regular
                                // file.
                                if !shell
                                    .native_file_path(target)
                                    .is_ok_and(|path| path.is_file())
                                {
                                    options.create(true);
                                } else {
                                    options.create_new(true);
                                }
                                options.write(true);
                            } else {
                                options.create(true);
                                options.write(true);
                                options.truncate(true);
                            }
                        }
                        ast::IoFileRedirectKind::Append => {
                            options.create(true);
                            options.append(true);
                        }
                        ast::IoFileRedirectKind::ReadAndWrite => {
                            options.create(true);
                            options.read(true);
                            options.write(true);
                        }
                        ast::IoFileRedirectKind::Clobber => {
                            options.create(true);
                            options.write(true);
                            options.truncate(true);
                        }
                        ast::IoFileRedirectKind::DuplicateInput => {
                            options.read(true);
                        }
                        ast::IoFileRedirectKind::DuplicateOutput => {
                            options.create(true);
                            options.write(true);
                        }
                    }

                    let fd_num = specified_fd_num.unwrap_or(default_fd_if_unspecified);

                    let opened_file = shell.open_file(&options, target, params).map_err(|err| {
                        error::ErrorKind::RedirectionFailure(expanded_file_path, err.to_string())
                    })?;

                    params.open_files.set_fd(fd_num, opened_file);
                }

                ast::IoFileRedirectTarget::Fd(fd) => {
                    let default_fd_if_unspecified = match kind {
                        ast::IoFileRedirectKind::DuplicateInput => 0,
                        ast::IoFileRedirectKind::DuplicateOutput => 1,
                        _ => {
                            return error::unimp("unexpected redirect kind");
                        }
                    };

                    let fd_num = specified_fd_num.unwrap_or(default_fd_if_unspecified);

                    if let Some(target_file) = params.try_fd(shell, *fd) {
                        params.open_files.set_fd(fd_num, target_file);
                    } else {
                        return Err(error::ErrorKind::BadFileDescriptor(*fd).into());
                    }
                }

                ast::IoFileRedirectTarget::Duplicate(word) => {
                    let default_fd_if_unspecified = match kind {
                        ast::IoFileRedirectKind::DuplicateInput => 0,
                        ast::IoFileRedirectKind::DuplicateOutput => 1,
                        _ => {
                            return error::unimp("unexpected redirect kind");
                        }
                    };

                    let fd_num = specified_fd_num.unwrap_or(default_fd_if_unspecified);

                    let mut expanded_fields =
                        expansion::full_expand_and_split_word(shell, params, word).await?;

                    if expanded_fields.len() != 1 {
                        return Err(error::ErrorKind::InvalidRedirection.into());
                    }

                    let mut expanded = expanded_fields.remove(0);

                    let dash = if expanded.ends_with('-') {
                        expanded.pop();
                        true
                    } else {
                        false
                    };

                    if expanded.is_empty() {
                        // Nothing to do
                    } else if expanded.chars().all(|c: char| c.is_ascii_digit()) {
                        let source_fd_num = expanded
                            .parse::<ShellFd>()
                            .map_err(|_| error::ErrorKind::InvalidRedirection)?;

                        // Reference the same open file as the source fd (shared handle; no OS-level duplication).
                        let Some(target_file) = params.try_fd(shell, source_fd_num) else {
                            return Err(error::ErrorKind::BadFileDescriptor(source_fd_num).into());
                        };

                        params.open_files.set_fd(fd_num, target_file);
                    } else if fd_num == 1 && !dash {
                        // Special case for compatibility: redirect stdout and stderr to the file
                        // given by `expanded`.
                        setup_redirect_output_and_error_to(
                            shell, params, &expanded, false, /* append? */
                        )?;
                    } else {
                        return Err(error::ErrorKind::InvalidRedirection.into());
                    }

                    if dash {
                        // Close the specified fd. Ignore it if it's not valid.
                        params.open_files.remove_fd(fd_num);
                    }
                }

                ast::IoFileRedirectTarget::ProcessSubstitution(substitution_kind, subshell_cmd) => {
                    match kind {
                        ast::IoFileRedirectKind::Read
                        | ast::IoFileRedirectKind::Write
                        | ast::IoFileRedirectKind::Append
                        | ast::IoFileRedirectKind::ReadAndWrite
                        | ast::IoFileRedirectKind::Clobber => {
                            let previous = shell.last_asynchronous_id();
                            let (substitution_fd, substitution_file) = setup_process_substitution(
                                shell,
                                params,
                                substitution_kind,
                                subshell_cmd,
                            )?;
                            if let Some(current) = shell.last_asynchronous_id() {
                                let visible = params
                                    .redirection_wait()
                                    .filter(|(previous_redirect, _)| {
                                        Some(*previous_redirect) == previous
                                    })
                                    .map_or(previous, |(_, visible)| visible);
                                params.reporting_mut().redirection_wait = Some((current, visible));
                            }

                            let target_file = substitution_file.clone();
                            params.open_files.set_fd(substitution_fd, substitution_file);

                            let fd_num = specified_fd_num
                                .unwrap_or_else(|| get_default_fd_for_redirect_kind(kind));

                            params.open_files.set_fd(fd_num, target_file);
                        }
                        _ => return error::unimp("invalid process substitution"),
                    }
                }
            }
        }

        ast::IoRedirect::HereDocument(fd_num, io_here) => {
            // If not specified, default to stdin (fd 0).
            let fd_num = fd_num.unwrap_or(0);

            // Expand if required.
            let io_here_doc = if io_here.requires_expansion {
                expansion::basic_expand_heredoc_word(shell, params, &io_here.doc).await?
            } else {
                io_here.doc.flatten()
            };

            let f = setup_open_file_with_contents(io_here_doc.as_str())?;

            params.open_files.set_fd(fd_num, f);
        }

        ast::IoRedirect::HereString(fd_num, word) => {
            // If not specified, default to stdin (fd 0).
            let fd_num = fd_num.unwrap_or(0);

            let mut expanded_word = expansion::basic_expand_word(shell, params, word).await?;
            expanded_word.push('\n');

            let f = setup_open_file_with_contents(expanded_word.as_str())?;

            params.open_files.set_fd(fd_num, f);
        }
    }

    Ok(())
}

/// Sets up redirection of both stdout and stderr to the same file, given by `file_path`.
///
/// # Arguments
///
/// * `shell` - The shell instance.
/// * `params` - The execution parameters to modify.
/// * `file_path` - The path to the file to redirect output and error to.
/// * `append` - Whether to append. If `false`, the file will be truncated.
fn setup_redirect_output_and_error_to(
    shell: &Shell<impl extensions::ShellExtensions>,
    params: &mut ExecutionParameters,
    file_path: &str,
    append: bool,
) -> Result<(), error::Error> {
    let mut file_options = std::fs::File::options();
    file_options
        .create(true)
        .write(true)
        .truncate(!append)
        .append(append);

    let stdout_file = shell
        .open_file(&file_options, Path::new(file_path), params)
        .map_err(|err| {
            error::ErrorKind::RedirectionFailure(file_path.to_owned(), err.to_string())
        })?;

    let stderr_file = stdout_file.clone();

    params.open_files.set_fd(OpenFiles::STDOUT_FD, stdout_file);
    params.open_files.set_fd(OpenFiles::STDERR_FD, stderr_file);

    Ok(())
}

const fn get_default_fd_for_redirect_kind(kind: &ast::IoFileRedirectKind) -> ShellFd {
    match kind {
        ast::IoFileRedirectKind::Read => 0,
        ast::IoFileRedirectKind::Write => 1,
        ast::IoFileRedirectKind::Append => 1,
        ast::IoFileRedirectKind::ReadAndWrite => 0,
        ast::IoFileRedirectKind::Clobber => 1,
        ast::IoFileRedirectKind::DuplicateInput => 0,
        ast::IoFileRedirectKind::DuplicateOutput => 1,
    }
}

fn setup_process_substitution(
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
    kind: &ast::ProcessSubstitutionKind,
    subshell_cmd: &ast::SubshellCommand,
) -> Result<(ShellFd, OpenFile), error::Error> {
    // Execute in a subshell.
    let mut subshell = shell.clone();

    // Set up execution parameters for the child execution.
    let mut child_params = params.clone();
    child_params.set_process_group_policy(ProcessGroupPolicy::SameProcessGroup);
    subshell.options_mut().interactive = false;

    // Set up pipe so we can connect to the command.
    let (reader, writer) = sys::pipes::pipe()?;
    let (reader, writer) = (reader.into(), writer.into());

    let target_file = match kind {
        ast::ProcessSubstitutionKind::Read => {
            child_params.open_files.set_fd(OpenFiles::STDOUT_FD, writer);
            reader
        }
        ast::ProcessSubstitutionKind::Write => {
            child_params.open_files.set_fd(OpenFiles::STDIN_FD, reader);
            writer
        }
    };

    // Starting at 63 (a.k.a. 64-1)--and decrementing--look for an
    // available fd.
    let mut candidate_fd_num = 63;
    while params.open_files.contains_fd(candidate_fd_num) {
        candidate_fd_num -= 1;
        if candidate_fd_num == 0 {
            return error::unimp("no available file descriptors");
        }
    }

    let task = if let Some(process) = shell.process_launcher().spawn_process_substitution(
        &mut subshell,
        &child_params,
        &subshell_cmd.list,
    )? {
        jobs::JobTask::External(process)
    } else {
        let list = subshell_cmd.list.clone();
        let task = shell.task_spawner().spawn(async move {
            let result = list.execute(&mut subshell, &child_params).await;
            Ok(subshell.end_subshell(result, || child_params.try_stderr(&subshell)))
        });
        jobs::JobTask::Internal(task)
    };
    shell.add_process_substitution(jobs::Job::new(
        [task],
        String::new(),
        jobs::JobState::Running,
    ))?;

    Ok((candidate_fd_num, target_file))
}

fn setup_open_file_with_contents(contents: &str) -> Result<OpenFile, error::Error> {
    let (reader, mut writer) = sys::pipes::pipe()?;

    let bytes = contents.as_bytes();

    // ast-grep-ignore: platform-cfg-outside-sys
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsFd as _;

        let len = i32::try_from(bytes.len())
            .map_err(|_err| error::Error::from(error::ErrorKind::TooMuchData))?;
        nix::fcntl::fcntl(reader.as_fd(), nix::fcntl::FcntlArg::F_SETPIPE_SZ(len))?;
    }

    writer.write_all(bytes)?;
    drop(writer);

    Ok(reader.into())
}

// Sizes depend on the platform's types, so they're only checked where they were measured.
#[cfg(test)]
#[cfg(target_os = "linux")] // ast-grep-ignore: platform-cfg-outside-sys
#[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
mod tests {
    #[tokio::test]
    #[allow(clippy::panic_in_result_fn, reason = "test assertions")]
    async fn host_streams_do_not_replace_persistent_or_closed_descriptors()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::{Read as _, Seek as _, Write as _};

        let mut shell = Shell::builder()
            .profile(crate::ProfileLoadBehavior::Skip)
            .rc(crate::RcLoadBehavior::Skip)
            .build()
            .await?;
        let mut session_output = tempfile::tempfile()?;
        let mut command_output = tempfile::tempfile()?;
        let mut redirected_output = tempfile::tempfile()?;
        shell.set_inherited_stdio(Some([
            openfiles::null()?,
            session_output.try_clone()?.into(),
            openfiles::null()?,
        ]));
        let mut params = shell.default_exec_params().with_inherited_stdio(
            openfiles::null()?,
            command_output.try_clone()?.into(),
            openfiles::null()?,
        );
        write!(params.stdout(&shell), "command")?;
        params.set_fd(
            openfiles::OpenFiles::STDOUT_FD,
            redirected_output.try_clone()?.into(),
        );
        params.open_files.remove_fd(openfiles::OpenFiles::STDIN_FD);
        crate::ExecutionContext::new(&mut shell, "exec".to_owned(), params.clone())
            .persist_redirections();
        assert!(shell.default_exec_params().try_stdin(&shell).is_none());
        write!(shell.stdout(), "redirected")?;

        let read = |file: &mut std::fs::File| -> std::io::Result<String> {
            let mut text = String::new();
            file.rewind()?;
            file.read_to_string(&mut text)?;
            Ok(text)
        };
        assert_eq!(read(&mut session_output)?, "");
        assert_eq!(read(&mut command_output)?, "command");
        assert_eq!(read(&mut redirected_output)?, "redirected");
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::panic_in_result_fn, reason = "test assertions")]
    async fn async_submission_does_not_commit_its_shell_state_or_final_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut shell = Shell::builder()
            .profile(crate::ProfileLoadBehavior::Skip)
            .rc(crate::RcLoadBehavior::Skip)
            .build()
            .await?;
        let source = crate::SourceInfo::from("host");
        let params = shell.default_exec_params();
        let exit = shell
            .run_async_string(
                "hosted_value=child; [[ $hosted_value == parent ]]".to_owned(),
                &source,
                &params,
            )
            .await?;
        assert!(exit.is_success());
        assert!(shell.env_str("hosted_value").is_none());
        shell.set_last_exit_status(23);
        let job = shell
            .jobs_mut()
            .current_job_mut()
            .ok_or_else(|| std::io::Error::other("missing background job"))?;
        assert_eq!(u8::from(job.wait().await?.exit_code), 1);
        assert_eq!(shell.last_exit_status(), 23);
        Ok(())
    }
    use super::*;
    use crate::{ProfileLoadBehavior, RcLoadBehavior};

    /// Every simple command allocates these futures, so keep them small. A rarely
    /// taken branch can grow one by a kilobyte if it holds a `Shell` across an
    /// `.await`, and clippy's `large_futures` can't see futures whose layout
    /// depends on `SE`. The limits leave room for compiler updates; if one is
    /// exceeded, find out why before raising it.
    #[tokio::test]
    async fn futures_for_a_simple_command_stay_small() -> anyhow::Result<()> {
        let mut shell = Shell::builder()
            .profile(ProfileLoadBehavior::Skip)
            .rc(RcLoadBehavior::Skip)
            .build()
            .await?;
        let params = shell.default_exec_params();

        let program = shell.parse_string("true")?;
        let list = &program.complete_commands[0];
        let and_or = &list.0[0].0;
        let pipeline = &and_or.first;
        let command = &pipeline.seq[0];
        let ast::Command::Simple(simple) = command else {
            anyhow::bail!("expected a simple command");
        };

        let mut sizes = vec![];
        let context = PipelineExecutionContext {
            shell: commands::ShellForCommand::ParentShell(&mut shell),
            process_group_id: None,
        };
        let future = simple.execute_in_pipeline(context, params.clone());
        sizes.push((
            "SimpleCommand::execute_in_pipeline",
            size_of_val(&*future),
            3072,
        ));
        drop(future);

        let context = PipelineExecutionContext {
            shell: commands::ShellForCommand::ParentShell(&mut shell),
            process_group_id: None,
        };
        let future = command.execute_in_pipeline(context, params.clone());
        sizes.push(("Command::execute_in_pipeline", size_of_val(&*future), 768));
        drop(future);

        let future = pipeline.execute(&mut shell, &params);
        sizes.push(("Pipeline::execute", size_of_val(&*future), 768));
        drop(future);

        let future = and_or.execute(&mut shell, &params);
        sizes.push(("AndOrList::execute", size_of_val(&*future), 256));
        drop(future);

        let future = list.execute(&mut shell, &params);
        sizes.push(("CompoundList::execute", size_of_val(&*future), 128));
        drop(future);

        for (name, size, limit) in sizes {
            assert!(
                size <= limit,
                "{name}'s future takes {size} bytes; the limit is {limit}"
            );
        }

        Ok(())
    }
}
