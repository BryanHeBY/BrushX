//! Execution support for shell.

use std::io::{BufRead, BufReader, ErrorKind as IoErrorKind, Write as _};
use std::path::{Path, PathBuf};

use crate::{
    ExecutionControlFlow, ExecutionParameters, ExecutionResult, SourceInfo,
    arithmetic::Evaluatable as _, callstack, error, interp::Execute as _, openfiles,
};

const MIN_SOURCE_LOOKAHEAD: usize = 8 * 1024;
const MAX_SOURCE_LOOKAHEAD: usize = 1024 * 1024;

#[derive(Clone, Copy)]
enum InputMode {
    CommandString,
    Script,
    Source,
    Startup,
}

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Executes a process substitution in an isolated child using the inherited descriptors.
    /// The shell must already contain the state cloned from the parent before launch.
    #[cfg(feature = "serde")]
    pub async fn run_process_substitution(
        &mut self,
        list: &brushx_parser::ast::CompoundList,
    ) -> ExecutionResult {
        let mut params = self.default_exec_params();
        params.set_process_group_policy(crate::ProcessGroupPolicy::SameProcessGroup);
        let result = async {
            let mut defaults = Self::default();
            crate::wellknownvars::init_well_known_vars(&mut defaults)?;
            self.env.restore_dynamic_bindings(&defaults.env);
            list.execute(self, &params).await
        }
        .await;
        self.end_subshell(result, || params.try_stderr(self))
    }

    /// Returns the default execution parameters for this shell.
    pub fn default_exec_params(&self) -> ExecutionParameters {
        let mut params = ExecutionParameters::default();

        params.set_default_process_group_policy(self.options.enable_job_control);

        if self.host_owns_terminal {
            params.with_host_terminal()
        } else {
            params
        }
    }

    /// Source the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.parse_and_execute_script_file(
            path.as_ref(),
            args,
            params,
            callstack::ScriptCallType::Source,
        )
        .await
    }

    /// Sources a file using the lookup rules of the `.` builtin.
    ///
    /// `search_path` overrides `PATH` and suppresses the working-directory fallback.
    /// Names containing a path separator are always opened directly.
    pub async fn source_script_by_name<S: Into<String>, I: Iterator<Item = S>>(
        &mut self,
        name: &str,
        search_path: Option<&str>,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let operand = Path::new(name);
        let default_path = self.env_str("PATH");
        let lookup = (!name.is_empty() && !crate::sys::fs::contains_path_separator(name))
            .then_some(())
            .and_then(|()| search_path.or(default_path.as_deref()));
        let searched = lookup
            .filter(|_| search_path.is_some() || self.options().source_builtin_searches_path)
            .and_then(|path| self.open_script_in_search_path(operand, path, params));
        let opened = if let Some(found) = searched {
            Ok(found)
        } else if lookup.is_none() || (search_path.is_none() && !self.options().posix_mode) {
            self.open_script_file(operand, params)
                .map(|file| (operand.to_owned(), file))
        } else {
            Err(IoErrorKind::NotFound.into())
        };
        let (path, file) =
            opened.map_err(|err| error::ErrorKind::FailedSourcingFile(operand.to_owned(), err))?;
        self.execute_opened_script(&path, file, args, params, callstack::ScriptCallType::Source)
            .await
    }

    /// Source an already parsed program, as [`Self::source_script`] sources a file: in a
    /// script's call frame, with `args` as its positional parameters. A library sourced by
    /// many scripts then needs parsing only once.
    ///
    /// Parsing is the caller's job. A parse error never reaches this function, so it is not
    /// reported as fatal the way [`Self::source_script`] reports one. The program also keeps
    /// the [`Self::parser_options`] it was parsed with (e.g., extended globbing), so a cache
    /// of parsed programs should be keyed on them.
    ///
    /// # Arguments
    ///
    /// * `program` - The parsed program to run.
    /// * `source_info` - Where the program came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_program<S: Into<String>, I: Iterator<Item = S>>(
        &mut self,
        program: &brushx_parser::ast::Program,
        source_info: &crate::SourceInfo,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.run_in_script_frame(
            callstack::ScriptCallType::Source,
            source_info,
            args,
            Ok(program),
            params,
        )
        .await
    }

    /// Parse and execute the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    /// * `call_type` - The type of script call being made.
    async fn parse_and_execute_script_file<
        S: Into<String>,
        P: AsRef<Path>,
        I: Iterator<Item = S>,
    >(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
        call_type: callstack::ScriptCallType,
    ) -> Result<ExecutionResult, error::Error> {
        let path = path.as_ref();
        tracing::debug!("sourcing: {}", path.display());

        let opened_file = self
            .open_script_file(path, params)
            .map_err(|err| error::ErrorKind::FailedSourcingFile(path.to_owned(), err))?;
        self.execute_opened_script(path, opened_file, args, params, call_type)
            .await
    }

    async fn execute_opened_script<S: Into<String>, I: Iterator<Item = S>>(
        &mut self,
        path: &Path,
        opened_file: openfiles::OpenFile,
        args: I,
        params: &ExecutionParameters,
        call_type: callstack::ScriptCallType,
    ) -> Result<ExecutionResult, error::Error> {
        let source_info = crate::SourceInfo::from(path.to_owned());
        let lookahead = match (&opened_file, call_type) {
            (openfiles::OpenFile::File(file), callstack::ScriptCallType::Source)
                if !self.options().print_shell_input_lines =>
            {
                file.metadata()
                    .ok()
                    .filter(std::fs::Metadata::is_file)
                    .and_then(|metadata| usize::try_from(metadata.len()).ok())
                    .filter(|&bytes| bytes >= MIN_SOURCE_LOOKAHEAD)
                    .map(|bytes| bytes.min(MAX_SOURCE_LOOKAHEAD))
            }
            _ => None,
        };
        let reader = if let Some(capacity) = lookahead {
            BufReader::with_capacity(capacity, opened_file)
        } else {
            BufReader::new(opened_file)
        };
        let mut shell = self.enter_script(call_type, &source_info, args.map(Into::into));
        let result = shell
            .run_input_units(
                reader,
                &source_info,
                params,
                match call_type {
                    callstack::ScriptCallType::Run => InputMode::Script,
                    callstack::ScriptCallType::Source => InputMode::Source,
                },
            )
            .await?;
        Ok(finish_script_result(result))
    }

    pub(super) async fn run_startup_file(
        &mut self,
        path: &Path,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let file = self
            .open_script_file(path, params)
            .map_err(|err| error::ErrorKind::FailedSourcingFile(path.to_owned(), err))?;
        let source = SourceInfo::from(path.to_owned());
        let mut shell = self.enter_script(
            callstack::ScriptCallType::Source,
            &source,
            std::iter::empty(),
        );
        let result = shell
            .run_input_units(BufReader::new(file), &source, params, InputMode::Startup)
            .await?;
        Ok(finish_script_result(result))
    }

    fn open_script_file(
        &self,
        path: &Path,
        params: &ExecutionParameters,
    ) -> std::io::Result<openfiles::OpenFile> {
        if path.as_os_str().is_empty() {
            return Err(IoErrorKind::NotFound.into());
        }
        let file = self.open_file(std::fs::OpenOptions::new().read(true), path, params)?;
        if file.is_dir() {
            return Err(IoErrorKind::IsADirectory.into());
        }
        Ok(file)
    }

    fn open_invoked_script(
        &self,
        operand: &Path,
        params: &ExecutionParameters,
    ) -> std::io::Result<(PathBuf, openfiles::OpenFile)> {
        match self.open_script_file(operand, params) {
            Ok(file) => return Ok((operand.to_owned(), file)),
            Err(err)
                if err.kind() == IoErrorKind::NotFound
                    && operand.file_name() == Some(operand.as_os_str()) => {}
            Err(err) => return Err(err),
        }

        self.env_str("PATH")
            .and_then(|path| self.open_script_in_search_path(operand, &path, params))
            .ok_or_else(|| IoErrorKind::NotFound.into())
    }

    fn open_script_in_search_path(
        &self,
        operand: &Path,
        path: &str,
        params: &ExecutionParameters,
    ) -> Option<(PathBuf, openfiles::OpenFile)> {
        crate::sys::fs::split_paths(path).find_map(|dir| {
            let base = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                &dir
            };
            let candidate = base.join(operand);
            let file = self.open_script_file(&candidate, params).ok()?;
            Some((candidate, file))
        })
    }

    /// Runs a script's program in a new call frame for the script, as every way of running
    /// a script file or a parsed program as a script does: enters the frame, runs the
    /// program (or reports why it failed to parse), reports any error, and ends the
    /// script's `return` at the script's boundary.
    ///
    /// # Arguments
    ///
    /// * `call_type` - The type of script call being made.
    /// * `source_info` - Where the script came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `parse_result` - The script's parsed program, or the error parsing it failed with.
    /// * `params` - Execution parameters.
    async fn run_in_script_frame<
        S: Into<String>,
        I: Iterator<Item = S>,
        P: std::borrow::Borrow<brushx_parser::ast::Program>,
    >(
        &mut self,
        call_type: callstack::ScriptCallType,
        source_info: &crate::SourceInfo,
        args: I,
        parse_result: Result<P, brushx_parser::ParseError>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let result = self
            .enter_script(call_type, source_info, args.map(Into::into))
            .run_parsed_result(parse_result, source_info, params)
            .await?;

        Ok(finish_script_result(result))
    }

    /// Echoes input read by the shell to standard error when verbose mode is on.
    pub fn echo_shell_input(
        &self,
        text: &str,
        params: &ExecutionParameters,
    ) -> std::io::Result<()> {
        if self.options().print_shell_input_lines && !text.is_empty() {
            let mut stderr = params.stderr(self);
            stderr.write_all(text.as_bytes())?;
            if !text.ends_with('\n') {
                stderr.write_all(b"\n")?;
            }
            stderr.flush()?;
        }
        Ok(())
    }

    /// Reads complete command units from an invocation's file or command string.
    async fn run_input_units(
        &mut self,
        mut reader: impl BufRead,
        source: &SourceInfo,
        params: &ExecutionParameters,
        mode: InputMode,
    ) -> Result<ExecutionResult, error::Error> {
        let mut buffered_unit =
            if matches!(mode, InputMode::Source) && !self.options().print_shell_input_lines {
                self.read_buffered_source_unit(&mut reader)?
            } else {
                None
            };
        let mut input = String::new();
        let mut result = if matches!(mode, InputMode::Source) {
            ExecutionResult::success()
        } else {
            ExecutionResult::new(self.last_exit_status())
        };
        let mut lines = 0;
        let mut ran_command = false;
        loop {
            let (parsed, eof) = if let Some((program, line_count)) = buffered_unit.take() {
                lines = line_count;
                (Ok(program), false)
            } else {
                let offset = input.len();
                let eof = reader.read_line(&mut input)? == 0;
                if eof && input.is_empty() {
                    break;
                }
                if !eof {
                    // Verbose echo is diagnostic output. An unavailable stderr
                    // must not prevent the command from running.
                    let _ = self.echo_shell_input(input.get(offset..).unwrap_or_default(), params);
                    lines += 1;
                }
                let parsed = if eof {
                    self.parse_string(input.as_str())
                } else if let Some(parsed) = self.parse_input_unit(&input) {
                    parsed
                } else {
                    continue;
                };
                (parsed, eof)
            };

            // A blank line is an input unit for -t but does not change $?'s value.
            if !parsed
                .as_ref()
                .is_ok_and(|program| program.complete_commands.is_empty())
            {
                let location = self.call_stack().current_frame().map_or_else(
                    || source.clone(),
                    |frame| {
                        let mut location = frame.adjusted_source_info();
                        location.source.clone_from(&source.source);
                        location
                    },
                );
                let sourced_syntax_error =
                    matches!(mode, InputMode::Source | InputMode::Startup) && parsed.is_err();
                result = match self.run_parsed_result(parsed, &location, params).await {
                    Err(error)
                        if matches!(mode, InputMode::Script)
                            && error.is_input_aborted_by_interrupt() =>
                    {
                        let status = crate::ExecutionExitCode::Interrupted;
                        self.set_last_exit_status(status.into());
                        status.into()
                    }
                    other => other?,
                };
                if sourced_syntax_error {
                    // POSIX mode can exit on a syntax error in the first command of a
                    // sourced file. Once it has run a command, return the status instead.
                    if !matches!(mode, InputMode::Source)
                        || !self.options().posix_mode
                        || ran_command
                    {
                        result.next_control_flow = ExecutionControlFlow::Normal;
                    }
                    break;
                }
                ran_command = true;
            }
            if !result.is_normal_flow()
                || eof
                || (matches!(mode, InputMode::Script) && self.options().exit_after_one_command)
            {
                break;
            }
            self.call_stack.increment_current_line_offset(lines);
            input.clear();
            lines = 0;
        }
        Ok(result)
    }

    /// Avoid reparsing each prefix when a sourced file starts with a large compound command.
    /// Only consume a complete unit that ends on the last buffered line, so later lines are
    /// read under whatever options the command leaves in effect.
    fn read_buffered_source_unit(
        &self,
        reader: &mut impl BufRead,
    ) -> std::io::Result<Option<(brushx_parser::ast::Program, usize)>> {
        use brushx_parser::ast::SourceLocation as _;

        let bytes = reader.fill_buf()?;
        if bytes.len() < MIN_SOURCE_LOOKAHEAD || !bytes.ends_with(b"\n") {
            return Ok(None);
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            return Ok(None);
        };
        let Some(Ok(program)) = self.parse_input_unit(text) else {
            return Ok(None);
        };
        let lines = text.lines().count();
        if let [command] = program.complete_commands.as_slice()
            && command
                .location()
                .is_some_and(|span| span.end.line == lines)
        {
            let consumed = bytes.len();
            reader.consume(consumed);
            return Ok(Some((program, lines)));
        }
        Ok(None)
    }

    /// Executes the given string as a shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    /// * `source_info` - Information about the source of the command text.
    /// * `params` - Execution parameters.
    pub async fn run_string<S: Into<String>>(
        &mut self,
        command: S,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let parse_result = self.parse_string(command);
        self.run_parsed_result(parse_result, source_info, params)
            .await
    }

    /// Accepts an explicitly asynchronous submission. The parsed program runs
    /// in its own shell job, and the returned status indicates submission.
    /// The job's final status is reported separately.
    pub async fn run_async_string(
        &mut self,
        command: String,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let parsed = match self.parse_string(command.clone()) {
            Ok(parsed) => parsed,
            Err(error) => {
                return self
                    .run_parsed_result(
                        Err::<brushx_parser::ast::Program, _>(error),
                        source_info,
                        params,
                    )
                    .await;
            }
        };
        let show_job = self.options().interactive && !self.is_subshell();
        let mut stderr = params.stderr(self);
        let job = crate::interp::spawn_async_command(parsed, command, self, params);
        if show_job {
            let job = job.to_pid_style_string();
            writeln!(stderr, "{job}")?;
        }
        self.set_last_exit_status(0);
        Ok(ExecutionResult::success())
    }

    /// Executes the given command, provided to a shell executable on the command
    /// line (i.e., via `-c`).
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    pub async fn run_dash_c_command<S: Into<String>>(
        &mut self,
        command: S,
    ) -> Result<ExecutionResult, error::Error> {
        self.start_command_string_mode();

        // Execute the command string.
        let params = self.default_exec_params();
        let source_info = SourceInfo::from("-c");
        let command = command.into();
        let result = self
            .run_input_units(
                command.as_bytes(),
                &source_info,
                &params,
                InputMode::CommandString,
            )
            .await;
        self.end_command_string_mode()?;
        self.finish_invocation(result).await
    }

    /// Executes the given script file, returning the resulting exit status.
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `script_path` - The path to the script file to execute.
    /// * `args` - The arguments to pass to the script as positional parameters.
    pub async fn run_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        script_path: P,
        args: I,
    ) -> Result<ExecutionResult, error::Error> {
        let params = self.default_exec_params();
        let result = self
            .parse_and_execute_script_file(
                script_path.as_ref(),
                args,
                &params,
                callstack::ScriptCallType::Run,
            )
            .await;
        self.finish_invocation(result).await
    }

    /// Runs a shell invocation's script operand. A basename missing from the working
    /// directory is searched for in PATH. The resolved file is retained as the source
    /// location, while the original operand supplies `$0`.
    ///
    /// Missing scripts return 127, and a direct operand that cannot be opened or is a
    /// binary file returns 126. With errexit, opening or reading the script fails
    /// with status 1. This entry point performs shell exit handling.
    pub async fn run_invoked_script<S: Into<String>>(
        &mut self,
        operand: &Path,
        args: impl IntoIterator<Item = S>,
    ) -> Result<ExecutionResult, error::Error> {
        let params = self.default_exec_params();
        let result = match self.open_invoked_script(operand, &params) {
            Ok((path, file)) => {
                let mut reader = BufReader::new(file);
                let binary = reader
                    .fill_buf()?
                    .iter()
                    .take_while(|&&byte| byte != b'\n')
                    .any(|&byte| byte == 0);
                if binary {
                    writeln!(
                        params.stderr(self),
                        "{}: cannot execute binary file",
                        path.display()
                    )?;
                    Ok(self.script_open_failure(crate::ExecutionExitCode::CannotExecute))
                } else {
                    let source_info = SourceInfo::from(path);
                    let mut shell = self.enter_script(
                        callstack::ScriptCallType::Run,
                        &source_info,
                        args.into_iter().map(Into::into),
                    );
                    shell
                        .call_stack
                        .set_invoked_script_name(operand.to_string_lossy().into_owned());
                    shell
                        .run_input_units(reader, &source_info, &params, InputMode::Script)
                        .await
                        .map(finish_script_result)
                }
            }
            Err(err) => {
                let exit = if err.kind() == IoErrorKind::NotFound {
                    crate::ExecutionExitCode::NotFound
                } else {
                    crate::ExecutionExitCode::CannotExecute
                };
                let reason = error::ErrorKind::FailedSourcingFile(operand.to_owned(), err).into();
                let _ = self.display_error(&mut params.stderr(self), &reason);
                Ok(self.script_open_failure(exit))
            }
        };
        self.finish_invocation(result).await
    }

    async fn finish_invocation(
        &mut self,
        result: Result<ExecutionResult, error::Error>,
    ) -> Result<ExecutionResult, error::Error> {
        let interrupted = result.as_ref().is_err_and(error::Error::is_interrupted);
        let mut result = result.or_else(finish_interrupt)?;
        if !interrupted {
            self.set_last_exit_status(result.exit_code.into());
        }
        // An unhandled SIGINT leaves the previous command's status visible to EXIT,
        // while the invocation itself still ends with the interrupted status.
        if let Ok(Some(status)) = self.run_exit_trap().await
            && !interrupted
        {
            result.exit_code = status.into();
        }
        self.set_last_exit_status(result.exit_code.into());
        Ok(result)
    }

    fn script_open_failure(&self, status: crate::ExecutionExitCode) -> ExecutionResult {
        if self.options().exit_on_nonzero_command_exit {
            ExecutionResult::general_error()
        } else {
            status.into()
        }
    }

    pub(crate) async fn run_parsed_result<P: std::borrow::Borrow<brushx_parser::ast::Program>>(
        &mut self,
        parse_result: Result<P, brushx_parser::ParseError>,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // If parsing succeeded, run the program. If there's a parse error, it's fatal (per spec).
        let result = match parse_result {
            Ok(prog) => prog.borrow().execute(self, params).await,
            Err(parse_err) => Err(error::Error::from(error::ErrorKind::ParseError(
                parse_err,
                source_info.clone(),
            ))
            .into_fatal()),
        };

        // Report any errors.
        match result {
            Ok(result) => Ok(result),
            Err(err) if err.is_interrupted() => Err(err),
            Err(err) => {
                let _ = self.display_error(&mut params.stderr(self), &err);

                let result = err.into_result(self);
                self.set_last_exit_status(result.exit_code.into());

                Ok(result)
            }
        }
    }

    /// Executes the given parsed shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `program` - The program to execute.
    /// * `params` - Execution parameters.
    pub async fn run_program(
        &mut self,
        program: brushx_parser::ast::Program,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        program.execute(self, params).await
    }

    /// Evaluate the given arithmetic expression, returning the result.
    pub fn eval_arithmetic(
        &mut self,
        expr: &brushx_parser::ast::ArithmeticExpr,
    ) -> Result<i64, error::Error> {
        Ok(expr.eval(self)?)
    }
}

fn finish_interrupt(error: error::Error) -> Result<ExecutionResult, error::Error> {
    if error.is_interrupted() {
        Ok(crate::ExecutionExitCode::Interrupted.into())
    } else {
        Err(error)
    }
}

const fn finish_script_result(mut result: ExecutionResult) -> ExecutionResult {
    // A return has been used up at the script's boundary.
    if matches!(
        result.next_control_flow,
        ExecutionControlFlow::ReturnFromFunctionOrScript
    ) {
        result.next_control_flow = ExecutionControlFlow::Normal;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn buffered_source_requires_one_complete_unit() -> std::io::Result<()> {
        let shell: crate::Shell = crate::Shell::default();
        let comment = "ignored".repeat(MIN_SOURCE_LOOKAHEAD);
        let source = format!("{{\n  # {comment}\n  :\n}}\n");

        let mut reader = std::io::Cursor::new(&source);
        let unit = shell.read_buffered_source_unit(&mut reader)?;
        assert_eq!(unit.map(|(_, lines)| lines), Some(4));
        assert_eq!(reader.position(), source.len() as u64);

        for tail in ["# later input\n", ": second command\n", "if\n"] {
            let mut reader = std::io::Cursor::new(format!("{source}{tail}"));
            assert!(shell.read_buffered_source_unit(&mut reader)?.is_none());
            assert_eq!(reader.position(), 0);
        }
        Ok(())
    }
}
