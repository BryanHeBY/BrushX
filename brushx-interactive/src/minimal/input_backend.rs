use std::io::{BufRead, IsTerminal, Write};

use crate::{
    InputBackend, ShellError,
    input_backend::{InteractivePrompt, ReadResult},
};

/// Represents a minimal shell input backend, capable of taking commands from standard input.
#[derive(Default)]
pub struct MinimalInputBackend;

impl InputBackend for MinimalInputBackend {
    fn expands_continuation_prompt_lazily(&self) -> bool {
        true
    }

    async fn read_line(
        &mut self,
        shell_ref: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
    ) -> Result<ReadResult, ShellError> {
        self.read_line_with_continuation(shell_ref, prompt, false)
            .await
    }

    async fn read_line_with_continuation(
        &mut self,
        shell_ref: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
        lazy_continuation: bool,
    ) -> Result<ReadResult, ShellError> {
        Self::read_prompt(shell_ref, prompt, lazy_continuation, None).await
    }

    async fn read_line_in_session(
        &mut self,
        shell_ref: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        mut prompt: InteractivePrompt,
        lazy_continuation: bool,
        _snapshot: &crate::session::SessionSnapshot,
        provided: crate::session::PromptOverride,
    ) -> Result<ReadResult, ShellError> {
        let continuation = provided.continuation.clone();
        provided.apply(&mut prompt);
        Self::read_prompt(
            shell_ref,
            prompt,
            lazy_continuation,
            continuation.as_deref(),
        )
        .await
    }
}

impl MinimalInputBackend {
    pub(crate) async fn read_prompt(
        shell_ref: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: InteractivePrompt,
        lazy_continuation: bool,
        continuation: Option<&str>,
    ) -> Result<ReadResult, ShellError> {
        let stdin = std::io::stdin();
        let at_terminal = stdin.is_terminal();
        let prompt = at_terminal.then_some(&prompt);

        Self::read_program_from_with_wait(
            shell_ref,
            prompt,
            // Do not retain the stdin guard across PS2; a substitution may read it.
            || Self::read_input_line(&mut stdin.lock()),
            &mut std::io::stderr(),
            lazy_continuation,
            continuation,
            || {
                loop {
                    if crate::hangup::requested() {
                        return false;
                    }
                    // Only a terminal read needs to wake for the hangup watch.
                    // Read redirected stdin directly, including /dev/null on macOS.
                    if !at_terminal {
                        return true;
                    }
                    match brushx_core::sys::poll::poll_for_input(
                        &brushx_core::openfiles::OpenFile::from(std::io::stdin()),
                        std::time::Duration::from_millis(100),
                    ) {
                        Ok(true) => return true,
                        Ok(false) => {}
                        // Let the read itself report the error.
                        Err(_) => return true,
                    }
                }
            },
        )
        .await
    }
}

impl MinimalInputBackend {
    /// Reads lines from the given reader until they form a complete shell program.
    /// Compound commands, here documents, and backslash continuations all span lines,
    /// so a single line is often not a program on its own.
    ///
    /// # Arguments
    ///
    /// * `shell_ref` - The shell whose parsing options decide when input is complete.
    /// * `prompt` - The prompt to display, or `None` to display nothing.
    /// * `reader` - The source to read lines from.
    /// * `writer` - Where prompts are written.
    #[cfg(test)]
    async fn read_program_from<R: BufRead, W: Write>(
        shell_ref: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: Option<&InteractivePrompt>,
        reader: &mut R,
        writer: &mut W,
        lazy_continuation: bool,
    ) -> Result<ReadResult, ShellError> {
        Self::read_program_from_with_wait(
            shell_ref,
            prompt,
            || Self::read_input_line(reader),
            writer,
            lazy_continuation,
            None,
            || true,
        )
        .await
    }

    /// Like [`Self::read_program_from`], but `wait_for_input` is consulted before each blocking
    /// read. The minimal backend uses it to notice a hangup while waiting for a terminal.
    async fn read_program_from_with_wait<W: Write>(
        shell_ref: &crate::ShellRef<impl brushx_core::ShellExtensions>,
        prompt: Option<&InteractivePrompt>,
        mut read_line: impl FnMut() -> Result<Option<String>, ShellError>,
        writer: &mut W,
        lazy_continuation: bool,
        continuation: Option<&str>,
        mut wait_for_input: impl FnMut() -> bool,
    ) -> Result<ReadResult, ShellError> {
        let mut result = String::new();

        loop {
            if let Some(prompt) = prompt {
                let to_display = if result.is_empty() {
                    prompt.prompt.clone()
                } else {
                    prompt
                        .continuation(shell_ref, lazy_continuation, continuation)
                        .await?
                };

                write!(writer, "{to_display}")?;
                writer.flush()?;
            }

            // Wait in small steps so a hangup is noticed even when no input arrives.
            if !wait_for_input() {
                break;
            }

            // Nothing more is coming; run what we have and let the parser complain if
            // it's still incomplete.
            let Some(line) = read_line()? else {
                break;
            };

            result.push_str(line.as_str());

            if !crate::completeness::needs_more_input(shell_ref, result.as_str()) {
                break;
            }
        }

        if result.is_empty() {
            Ok(ReadResult::Eof)
        } else {
            Ok(ReadResult::Input(result))
        }
    }

    /// Reads a single line, returning `None` at end of input.
    fn read_input_line<R: BufRead>(reader: &mut R) -> Result<Option<String>, ShellError> {
        let mut input = String::new();
        let bytes_read = reader
            .read_line(&mut input)
            .map_err(ShellError::InputError)?;

        Ok((bytes_read > 0).then_some(input))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Cursor, sync::Arc};

    async fn test_shell_ref() -> crate::ShellRef {
        Arc::new(tokio::sync::Mutex::new(
            brushx_core::Shell::builder().build().await.unwrap(),
        ))
    }

    fn test_prompt() -> InteractivePrompt {
        InteractivePrompt {
            prompt: String::from("$ "),
            alt_side_prompt: String::new(),
            continuation_prompt: String::from("> "),
        }
    }

    /// Reads one program from `input`, returning what the backend accumulated.
    async fn read_program(input: &str) -> ReadResult {
        let shell_ref = test_shell_ref().await;
        let mut reader = Cursor::new(input.as_bytes());

        MinimalInputBackend::read_program_from(
            &shell_ref,
            None,
            &mut reader,
            &mut Vec::new(),
            false,
        )
        .await
        .unwrap()
    }

    async fn assert_reads(input: &str, expected: &str) {
        let actual = match read_program(input).await {
            ReadResult::Input(s) => format!("Input({s:?})"),
            ReadResult::BoundCommand(s) => format!("BoundCommand({s:?})"),
            ReadResult::Eof => String::from("Eof"),
            ReadResult::Interrupted => String::from("Interrupted"),
        };

        assert_eq!(
            actual,
            format!("Input({expected:?})"),
            "for input {input:?}"
        );
    }

    #[tokio::test]
    async fn stops_at_a_complete_program() {
        assert_reads("echo one\necho two\n", "echo one\n").await;
    }

    #[tokio::test]
    async fn accumulates_until_complete() {
        assert_reads("true &&\necho yes\n", "true &&\necho yes\n").await;
        assert_reads(
            "if true\nthen\necho yes\nfi\necho after\n",
            "if true\nthen\necho yes\nfi\n",
        )
        .await;
        assert_reads("cat <<EOF\nbody\nEOF\n", "cat <<EOF\nbody\nEOF\n").await;
        assert_reads("echo a\\\nb\n", "echo a\\\nb\n").await;
    }

    #[tokio::test]
    async fn returns_incomplete_input_at_end_of_input() {
        // Truncated mid-construct: hand it over anyway so the parser reports the error.
        assert_reads("if true\nthen\n", "if true\nthen\n").await;
    }

    #[tokio::test]
    async fn reports_end_of_input_when_there_is_nothing_to_read() {
        assert!(matches!(read_program("").await, ReadResult::Eof));
    }

    #[tokio::test]
    async fn displays_a_continuation_prompt_for_each_extra_line() {
        let shell_ref = test_shell_ref().await;
        let prompt = test_prompt();
        let mut prompts = Vec::new();

        MinimalInputBackend::read_program_from(
            &shell_ref,
            Some(&prompt),
            &mut Cursor::new(b"if true\nthen\necho hi\nfi\n".as_slice()),
            &mut prompts,
            false,
        )
        .await
        .unwrap();

        assert_eq!(String::from_utf8(prompts).unwrap(), "$ > > > ");
    }

    #[tokio::test]
    async fn expands_ps2_only_for_actual_continuations() {
        let shell = test_shell_ref().await;
        {
            let mut shell = shell.lock().await;
            let params = shell.default_exec_params();
            let setup = shell
                .run_string(
                    "n=0; PS2='${| n=$((n+1)); REPLY=$n; }'".to_owned(),
                    &brushx_core::SourceInfo::from("PS2 fixture"),
                    &params,
                )
                .await
                .unwrap();
            drop(shell);
            assert_eq!(u8::from(setup.exit_code), 0);
        }
        let prompt = test_prompt();
        for (input, expected) in [("true\n", "$ "), ("if true\nthen\ntrue\nfi\n", "$ 123")] {
            let mut output = Vec::new();
            MinimalInputBackend::read_program_from(
                &shell,
                Some(&prompt),
                &mut Cursor::new(input),
                &mut output,
                true,
            )
            .await
            .unwrap();
            assert_eq!(String::from_utf8(output).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn displays_no_prompts_without_one_to_display() {
        let shell_ref = test_shell_ref().await;
        let mut prompts = Vec::new();

        MinimalInputBackend::read_program_from(
            &shell_ref,
            None,
            &mut Cursor::new(b"if true\nthen\necho hi\nfi\n".as_slice()),
            &mut prompts,
            false,
        )
        .await
        .unwrap();

        assert_eq!(prompts, Vec::<u8>::new());
    }
}
