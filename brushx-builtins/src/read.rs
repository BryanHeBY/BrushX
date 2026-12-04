use itertools::Itertools;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use brushx_core::{ErrorKind, builtins, env, error, variables};

use std::io::{Read, Write};
use utf8_chars::BufReadCharsExt;

mod fields;

use fields::{build_array_fields, build_variable_fields};

/// Exit code returned when `read` times out.
/// This is 128 + SIGALRM (14) = 142, matching bash behavior.
const TIMEOUT_EXIT_CODE: u8 = 142;

/// ASCII control character for Ctrl+C (ETX - End of Text).
const CTRL_C: char = '\x03';
/// ASCII control character for Ctrl+D (EOT - End of Transmission).
const CTRL_D: char = '\x04';
/// Backslash character used for escape processing.
const BACKSLASH: char = '\\';
/// Default line delimiter (newline).
const DEFAULT_DELIMITER: char = '\n';
/// NUL character used as delimiter when `-d ''` is specified.
const NUL_DELIMITER: char = '\0';

/// Parse standard input.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ReadCommand {
    /// Use readline-like input.
    #[arg(short = 'e')]
    use_readline: bool,

    /// Read input in raw mode; no escape sequences.
    #[arg(short = 'r')]
    raw_mode: bool,

    /// Do not echo input.
    #[arg(short = 's')]
    silent: bool,

    /// Optionally, name of an array variable to receive read words
    /// of input.
    #[arg(short = 'a', value_name = "VAR_NAME")]
    array_variable: Option<String>,

    /// Optionally, a delimiter to use other than a newline character.
    #[arg(short = 'd')]
    delimiter: Option<String>,

    /// Provide text to use as initial input for readline.
    #[arg(short = 'i', value_name = "STR")]
    initial_text: Option<String>,

    /// Read only the first N characters or until a specified
    /// delimiter is reached, whichever happens first.
    #[arg(short = 'n', value_name = "COUNT")]
    return_after_n_chars: Option<usize>,

    /// Read exactly N characters, ignoring any specified delimiter.
    #[arg(short = 'N', value_name = "COUNT")]
    return_after_n_chars_no_delimiter: Option<usize>,

    /// Prompt to display before reading.
    #[arg(short = 'p')]
    prompt: Option<String>,

    /// Specify timeout in seconds; fail if the timeout elapses before
    /// input is completed.
    #[arg(short = 't', value_name = "SECONDS", allow_hyphen_values)]
    timeout_in_seconds: Vec<String>,

    /// File descriptor to read from instead of stdin.
    #[arg(short = 'u', value_name = "FD")]
    fd_num_to_read: Vec<u8>,

    /// Optionally, names of variables to receive read input.
    #[arg(positional)]
    variable_names: Vec<String>,
}

brushx_winnow_args_adapter::impl_parse_args!(ReadCommand);

impl<SE: brushx_core::ShellExtensions> builtins::Builtin<SE> for ReadCommand {
    type Error = brushx_core::Error;

    async fn execute(
        self,
        context: brushx_core::ExecutionContext<'_, SE>,
    ) -> Result<brushx_core::ExecutionResult, Self::Error> {
        if self.use_readline {
            return error::unimp("read -e");
        }
        if self.initial_text.is_some() {
            return error::unimp("read -i");
        }

        // Every -t and -u given is checked before reading, and the last one is used.
        let mut timeout = None;
        for spec in &self.timeout_in_seconds {
            let Some(parsed) = parse_timeout(spec) else {
                writeln!(
                    context.stderr(),
                    "{}: {spec}: invalid timeout specification",
                    context.command_name
                )?;
                return Ok(brushx_core::ExecutionResult::general_error());
            };
            timeout = Some(parsed);
        }

        let mut fd_num = brushx_core::openfiles::OpenFiles::STDIN_FD;
        for fd in &self.fd_num_to_read {
            fd_num = brushx_core::ShellFd::from(*fd);
            context
                .try_fd(fd_num)
                .ok_or_else(|| ErrorKind::BadFileDescriptor(fd_num))?;
        }

        // Retrieve the file.
        let input_stream = context
            .try_fd(fd_num)
            .ok_or_else(|| ErrorKind::BadFileDescriptor(fd_num))?;

        // Retrieve effective value of IFS for splitting.
        // We convert to owned String to release the borrow before the mutable borrow
        // needed for variable assignment.
        let ifs = context.shell.ifs().into_owned();

        // Perform the read operation (potentially with timeout).
        let read_result = self
            .read_line(input_stream, context.stderr(), timeout)
            .await?;

        // Determine whether to skip IFS splitting (for -N option).
        let skip_ifs_splitting = self.return_after_n_chars_no_delimiter.is_some();

        // Extract the input line and determine exit code based on result.
        let (input_line, result) = match &read_result {
            ReadResult::Line(line) => (Some(line.clone()), brushx_core::ExecutionResult::success()),
            ReadResult::Eof(Some(line)) => (
                Some(line.clone()),
                brushx_core::ExecutionResult::general_error(),
            ),
            ReadResult::Eof(None) | ReadResult::Interrupted | ReadResult::InputNotReady => {
                (None, brushx_core::ExecutionResult::general_error())
            }
            ReadResult::TimedOut(partial) => (
                partial.clone(),
                brushx_core::ExecutionResult::new(TIMEOUT_EXIT_CODE),
            ),
            ReadResult::InputReady => (None, brushx_core::ExecutionResult::success()),
        };

        // Assign input to variables based on options.
        assign_input_to_variables(
            context.shell,
            input_line.as_deref(),
            &ifs,
            skip_ifs_splitting,
            self.array_variable.as_deref(),
            &self.variable_names,
        )?;

        Ok(result)
    }
}

/// Assigns read input to shell variables based on the specified options.
///
/// This handles three modes:
/// - Array mode (`-a`): Split input by IFS and assign to array elements
/// - Named variables: Split input by IFS and assign to each variable, with remainder to last
/// - Default (`REPLY`): Assign entire input line to the `REPLY` variable
fn assign_input_to_variables(
    shell: &mut brushx_core::Shell<impl brushx_core::ShellExtensions>,
    input_line: Option<&str>,
    ifs: &str,
    skip_ifs_splitting: bool,
    array_variable: Option<&str>,
    variable_names: &[String],
) -> Result<(), brushx_core::Error> {
    if let Some(array_variable) = array_variable {
        let literal_fields = build_array_fields(input_line, ifs, skip_ifs_splitting);
        shell.env_mut().update_or_add(
            array_variable,
            variables::ShellValueLiteral::Array(variables::ArrayLiteral::new(literal_fields)),
            |_| Ok(()),
            env::EnvironmentLookup::Anywhere,
            env::EnvironmentScope::Global,
        )?;
    } else if !variable_names.is_empty() {
        assign_to_named_variables(shell, input_line, ifs, skip_ifs_splitting, variable_names)?;
    } else {
        shell.env_mut().update_or_add(
            "REPLY",
            variables::ShellValueLiteral::Scalar(input_line.unwrap_or_default().to_owned()),
            |_| Ok(()),
            env::EnvironmentLookup::Anywhere,
            env::EnvironmentScope::Global,
        )?;
    }
    Ok(())
}

/// Assigns split fields to named variables.
///
/// Fields are assigned one per variable, with any remaining fields joined by space
/// and assigned to the last variable. If there are more variables than fields,
/// the extra variables are set to empty strings.
fn assign_to_named_variables(
    shell: &mut brushx_core::Shell<impl brushx_core::ShellExtensions>,
    input_line: Option<&str>,
    ifs: &str,
    skip_ifs_splitting: bool,
    variable_names: &[String],
) -> Result<(), brushx_core::Error> {
    let mut fields =
        build_variable_fields(input_line, ifs, skip_ifs_splitting, variable_names.len());

    for (i, name) in variable_names.iter().enumerate() {
        let is_last = i == variable_names.len() - 1;

        let value = if fields.is_empty() {
            String::new()
        } else if is_last {
            // Last variable gets all remaining fields joined by space.
            std::mem::take(&mut fields).into_iter().join(" ")
        } else {
            fields.pop_front().unwrap_or_default()
        };

        shell.env_mut().update_or_add(
            name,
            variables::ShellValueLiteral::Scalar(value),
            |_| Ok(()),
            env::EnvironmentLookup::Anywhere,
            env::EnvironmentScope::Global,
        )?;

        if is_last {
            break;
        }
    }
    Ok(())
}

/// Result of a `read` operation.
///
/// This enum clearly represents all possible outcomes of `read_line()`,
/// making the contract with callers explicit.
enum ReadResult {
    /// Successfully read a complete line (delimiter or char limit reached).
    Line(String),
    /// Reached end of input. Contains any partial content read before EOF.
    Eof(Option<String>),
    /// Input was interrupted (e.g., Ctrl+C). No content is returned.
    Interrupted,
    /// The operation timed out. Contains any partial content read before timeout.
    TimedOut(Option<String>),
    /// For `-t 0`: input is immediately available (exit 0).
    InputReady,
    /// For `-t 0`: no input immediately available (exit 1).
    InputNotReady,
}

/// Helper struct that encapsulates the state for reading input character by character.
///
/// This separates the concerns of character-level I/O with timeout handling from the
/// higher-level logic of line building and escape processing.
struct InputReader {
    /// The input source.
    input: std::io::BufReader<PolledInput>,
    /// Bytes from a malformed UTF-8 sequence, still owed to the caller one at a time.
    pending: VecDeque<char>,
    /// Terminal mode guard, which restores the original settings on drop.
    term_mode: Option<brushx_core::terminal::AutoModeGuard>,
}

/// Events that can occur when reading input.
enum InputEvent {
    /// A regular character was read.
    Char(char),
    /// End of file was reached.
    Eof,
    /// The read operation timed out.
    Timeout,
    /// Ctrl+C was pressed.
    CtrlC,
    /// Ctrl+D was pressed.
    CtrlD,
    /// No input is available yet, but more may come (e.g., an empty in-memory pipe on
    /// wasm whose writer, another task, hasn't finished).
    WouldBlock,
}

impl InputReader {
    /// Creates a new input reader with optional timeout.
    fn new(
        input: brushx_core::openfiles::OpenFile,
        timeout: Option<Duration>,
        term_mode: Option<brushx_core::terminal::AutoModeGuard>,
    ) -> Self {
        Self {
            input: std::io::BufReader::with_capacity(
                1,
                PolledInput {
                    input,
                    // A deadline too far off to represent is no deadline at all.
                    deadline: timeout.and_then(|t| Instant::now().checked_add(t)),
                    unread: VecDeque::new(),
                },
            ),
            pending: VecDeque::new(),
            term_mode,
        }
    }

    /// Checks if input is immediately available (for `-t 0`). Returns `false` if an error
    /// occurs while checking for available input.
    fn check_input_available(&self) -> bool {
        brushx_core::sys::poll::poll_for_input(&self.input.get_ref().input, Duration::ZERO)
            .unwrap_or(false)
    }

    /// Reads the next input event, handling timeout and control characters.
    fn read_event(&mut self) -> Result<InputEvent, brushx_core::Error> {
        let ch = loop {
            if let Some(ch) = self.pending.pop_front() {
                break ch;
            }

            match self.input.read_char_raw() {
                Ok(Some(ch)) => break ch,
                Ok(None) => return Ok(InputEvent::Eof),
                Err(e) if e.as_io_error().kind() == std::io::ErrorKind::WouldBlock => {
                    // Nothing more to read yet, but more may come: give back the start of
                    // any sequence it consumed, to decode once the rest arrives.
                    self.input.get_mut().unread.extend(e.as_bytes());
                    return Ok(InputEvent::WouldBlock);
                }
                Err(e) => {
                    // Hand back the bytes it consumed, one at a time; the byte that broke
                    // the sequence was left unconsumed, for the next call to re-read.
                    //
                    // TODO(utf-8): `line` is a `String`, so an invalid byte can't
                    // round-trip; bash preserves it verbatim, we re-encode it.
                    if e.as_bytes().is_empty() {
                        if e.as_io_error().kind() == std::io::ErrorKind::TimedOut {
                            return Ok(InputEvent::Timeout);
                        }
                        return Err(e.into_io_error().into());
                    }
                    self.pending
                        .extend(e.as_bytes().iter().copied().map(char::from));
                }
            }
        };

        // The terminal guard disables the line discipline's interrupt and EOF
        // processing. Only in that mode are these bytes input events rather than data.
        Ok(match ch {
            CTRL_C if self.term_mode.is_some() => InputEvent::CtrlC,
            CTRL_D if self.term_mode.is_some() => InputEvent::CtrlD,
            _ => InputEvent::Char(ch),
        })
    }
}

/// Reads the input file one byte at a time, enforcing the deadline on every byte.
///
/// Wrapped in a 1-byte `BufReader`, which gives us both the pushback a byte that turns
/// out not to belong to the current UTF-8 sequence needs, and the guarantee that `read`
/// never consumes more of the descriptor than it asked for -- whatever runs next may
/// want the rest.
struct PolledInput {
    /// The input source.
    input: brushx_core::openfiles::OpenFile,
    /// Optional deadline for timeout.
    deadline: Option<Instant>,
    /// Bytes given back after a read that would have blocked, to read again first.
    unread: VecDeque<u8>,
}

impl Read for PolledInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.unread.is_empty() {
            return self.unread.read(buf);
        }
        if let Some(deadline) = self.deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero()
                || !brushx_core::sys::poll::poll_for_input(&self.input, remaining)?
            {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
        }
        self.input.read(buf)
    }
}

/// Configuration for line reading behavior.
struct LineReaderConfig {
    /// Character that terminates input (None for -N mode).
    delimiter: Option<char>,
    /// Maximum characters to read (for -n or -N).
    char_limit: Option<usize>,
    /// Whether to process backslash escapes (false for -r mode).
    process_escapes: bool,
}

/// Reads a complete line of input using the given reader and configuration.
///
/// Returns a `ReadResult` indicating success, EOF, timeout, or interruption.
///
/// Note on character counting for `-n` limit:
/// Bash counts OUTPUT characters (after escape processing) toward the limit.
/// For example, with `-n 3` and input `a\bc` (4 bytes):
/// - Bash processes: 'a' (output 1), '\b' → 'b' (output 2), 'c' (output 3) → "abc"
/// - The backslash is consumed but doesn't count toward the limit
async fn read_line_with_reader(
    reader: &mut InputReader,
    config: &LineReaderConfig,
) -> Result<ReadResult, brushx_core::Error> {
    let mut line = String::new();
    // Tracked alongside `line`, which is a `String`: the limit counts characters, and
    // recounting a growing string on every one of them is quadratic.
    let mut output_chars = 0usize;
    let mut pending_backslash = false;

    loop {
        let event = reader.read_event()?;

        match event {
            InputEvent::Eof => {
                // Bash discards pending backslash on EOF.
                return Ok(ReadResult::Eof(if line.is_empty() {
                    None
                } else {
                    Some(line)
                }));
            }

            InputEvent::Timeout => {
                // Include pending backslash on timeout (different from EOF).
                if pending_backslash {
                    line.push(BACKSLASH);
                }
                return Ok(ReadResult::TimedOut(if line.is_empty() {
                    None
                } else {
                    Some(line)
                }));
            }

            InputEvent::CtrlC => {
                return Ok(ReadResult::Interrupted);
            }

            // Let whatever feeds the input (on wasm, another task writing to the
            // pipe) run, then try again.
            InputEvent::WouldBlock => tokio::task::yield_now().await,

            InputEvent::CtrlD => {
                // At line start = EOF, mid-input = flush current input.
                // Bash discards pending backslash here too.
                return Ok(if line.is_empty() && !pending_backslash {
                    ReadResult::Eof(None)
                } else {
                    ReadResult::Line(line)
                });
            }

            InputEvent::Char(ch) => {
                if ch == NUL_DELIMITER && config.delimiter != Some(NUL_DELIMITER) {
                    // A discarded NUL still consumes a preceding escape.
                    pending_backslash = false;
                    continue;
                }
                // Handle backslash escape processing (when enabled).
                if config.process_escapes {
                    if pending_backslash {
                        pending_backslash = false;

                        // Backslash-delimiter is line continuation.
                        if let Some(delim) = config.delimiter
                            && ch == delim
                        {
                            continue; // Line continuation.
                        }

                        // For other chars, add char literally (backslash consumed).
                        line.push(ch);
                        output_chars += 1;

                        // Check character limit (based on output length).
                        if let Some(limit) = config.char_limit
                            && output_chars >= limit
                        {
                            return Ok(ReadResult::Line(line));
                        }
                        continue;
                    }

                    if ch == BACKSLASH {
                        pending_backslash = true;
                        continue;
                    }
                }

                // Check for delimiter.
                if let Some(delim) = config.delimiter
                    && ch == delim
                {
                    return Ok(ReadResult::Line(line));
                }

                line.push(ch);
                output_chars += 1;

                // Check character limit (based on output length).
                if let Some(limit) = config.char_limit
                    && output_chars >= limit
                {
                    return Ok(ReadResult::Line(line));
                }
            }
        }
    }
}

impl ReadCommand {
    /// Reads a line of input, optionally with a timeout.
    ///
    /// Handles backslash escape processing:
    /// - Without `-r`: backslash-newline is line continuation, other backslashes escape the next
    ///   char
    /// - With `-r`: backslash is treated as a literal character
    async fn read_line(
        &self,
        input_file: brushx_core::openfiles::OpenFile,
        mut stderr_file: impl std::io::Write,
        timeout: Option<Duration>,
    ) -> Result<ReadResult, brushx_core::Error> {
        let term_mode = self.setup_terminal_settings(&input_file)?;

        // Display prompt on stderr, but only if input is from a terminal (per bash behavior).
        if let Some(prompt) = &self.prompt {
            if input_file.is_terminal() {
                write!(stderr_file, "{prompt}")?;
                stderr_file.flush()?;
            }
        }

        // Determine delimiter based on options.
        let delimiter = if self.return_after_n_chars_no_delimiter.is_some() {
            None
        } else if let Some(delimiter_str) = &self.delimiter {
            if delimiter_str.is_empty() {
                Some(NUL_DELIMITER)
            } else {
                delimiter_str.chars().next()
            }
        } else {
            Some(DEFAULT_DELIMITER)
        };

        let char_limit = self
            .return_after_n_chars_no_delimiter
            .or(self.return_after_n_chars);

        // Create the input reader.
        let mut reader = InputReader::new(input_file, timeout, term_mode);

        // Handle -t 0 special case: just check if input is available without reading.
        if timeout == Some(Duration::ZERO) {
            return Ok(if reader.check_input_available() {
                ReadResult::InputReady
            } else {
                ReadResult::InputNotReady
            });
        }

        // Configure and perform the read.
        let config = LineReaderConfig {
            delimiter,
            char_limit,
            process_escapes: !self.raw_mode,
        };

        read_line_with_reader(&mut reader, &config).await
    }

    fn setup_terminal_settings(
        &self,
        file: &brushx_core::openfiles::OpenFile,
    ) -> Result<Option<brushx_core::terminal::AutoModeGuard>, brushx_core::Error> {
        // The terminal settings stubs can create a guard for any file.
        if !file.is_terminal() {
            return Ok(None);
        }

        let mode = brushx_core::terminal::AutoModeGuard::new(file.to_owned()).ok();
        if let Some(mode) = &mode {
            let config = brushx_core::terminal::Settings::builder()
                .line_input(false)
                .interrupt_signals(false)
                .echo_input(!self.silent)
                .build();

            mode.apply_settings(&config)?;
        }

        Ok(mode)
    }
}

/// Parses a `-t` timeout given in seconds, returning `None` if it isn't a valid timeout.
///
/// TODO(read): Bash uses $TMOUT as a default timeout for `read` when -t is not specified.
fn parse_timeout(spec: &str) -> Option<Duration> {
    let secs: f64 = spec.parse().ok()?;

    // -0 is a zero timeout; other negatives, infinities and NaN are invalid.
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }

    // A timeout too long to represent is as good as one that never expires.
    Some(Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ==================== UTF-8 decoding tests ====================

    // Decoding is otherwise covered end-to-end by the compat suite; what can't be
    // expressed there is a partial sequence that never completes, since it needs a
    // writer held open while `read` gives up on it.
    //
    // `-t` needs `poll_for_input`, which only the unix backend implements; elsewhere it
    // reports `Unsupported`, so there's no timeout to observe.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_read_times_out_mid_sequence_without_losing_the_partial_bytes() {
        let (rx, mut tx) = std::io::pipe().unwrap();
        tx.write_all(b"\xc3").unwrap();

        let mut reader = InputReader::new(rx.into(), Some(Duration::from_millis(100)), None);
        let config = LineReaderConfig {
            delimiter: Some(DEFAULT_DELIMITER),
            char_limit: None,
            process_escapes: false,
        };

        // Holding `tx` means the continuation byte never arrives, so the deadline has to
        // be enforced on it and not just on the byte that started the sequence.
        let result = read_line_with_reader(&mut reader, &config).await.unwrap();
        drop(tx);

        assert!(matches!(result, ReadResult::TimedOut(Some(line)) if line == "\u{c3}"));
    }

    // ==================== Input that isn't ready yet ====================

    #[tokio::test]
    async fn test_read_waits_for_input_that_isnt_ready_yet() {
        // Not ready before the line starts, mid-line, and mid-way through a two-byte
        // UTF-8 sequence.
        let file = crate::not_ready::NotReadyYet::file([
            None,
            Some(b"ab".as_slice()),
            None,
            Some(b"c\xc3".as_slice()),
            None,
            Some(b"\xa9d\nrest".as_slice()),
        ]);
        let mut reader = InputReader::new(file, None, None);
        let config = LineReaderConfig {
            delimiter: Some(DEFAULT_DELIMITER),
            char_limit: None,
            process_escapes: false,
        };

        let result = read_line_with_reader(&mut reader, &config).await.unwrap();
        assert!(matches!(result, ReadResult::Line(line) if line == "abc\u{e9}d"));
    }
}
