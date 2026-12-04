use crate::ShellError;

/// Represents an input backend for reading lines of input.
pub trait InputBackend: Send {
    /// Reads a line of input, using the given prompt.
    ///
    /// # Arguments
    ///
    /// * `shell` - The shell instance for which input is being read.
    /// * `prompt` - The prompt to display to the user.
    fn read_line(
        &mut self,
        shell: &crate::ShellRef<impl brush_core::ShellExtensions>,
        prompt: InteractivePrompt,
    ) -> impl Future<Output = Result<ReadResult, ShellError>>;

    /// Reads input using a shell-generated continuation prompt.
    ///
    /// The default expands PS2 before calling [`Self::read_line`]. Backends
    /// that can detect when more input is needed should expand it at that point.
    fn read_line_with_shell_prompt(
        &mut self,
        shell: &crate::ShellRef<impl brush_core::ShellExtensions>,
        mut prompt: InteractivePrompt,
    ) -> impl Future<Output = Result<ReadResult, ShellError>> {
        async move {
            prompt.continuation_prompt = shell_continuation_prompt(shell).await?;
            self.read_line(shell, prompt).await
        }
    }

    /// Returns the current contents of the read buffer and the current cursor
    /// position within the buffer; None is returned if the read buffer is
    /// empty or cannot be read by this implementation.
    fn get_read_buffer(&self) -> Option<(String, usize)> {
        None
    }

    /// Updates the read buffer with the given string and cursor. Considered a
    /// no-op if the implementation does not support updating read buffers.
    fn set_read_buffer(&mut self, _buffer: String, _cursor: usize) {
        // No-op by default.
    }
}

pub(crate) async fn shell_continuation_prompt(
    shell: &crate::ShellRef<impl brush_core::ShellExtensions>,
) -> Result<String, ShellError> {
    let mut shell = shell.lock().await;
    if shell.options().interactive {
        Ok(shell.compose_continuation_prompt().await?)
    } else {
        Ok(String::new())
    }
}

/// Result of a read operation.
pub enum ReadResult {
    /// The user entered a line of input.
    Input(String),
    /// A bound key sequence yielded a registered command.
    BoundCommand(String),
    /// End of input was reached.
    Eof,
    /// The user interrupted the input operation.
    Interrupted,
}

/// Represents an interactive prompt.
#[derive(Default)]
pub struct InteractivePrompt {
    /// Prompt to display.
    pub prompt: String,
    /// Alternate-side prompt (typically right) to display.
    pub alt_side_prompt: String,
    /// Prompt to display on a continuation line of input.
    pub continuation_prompt: String,
}
