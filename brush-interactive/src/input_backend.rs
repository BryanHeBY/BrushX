use crate::ShellError;

/// Represents an input backend for reading lines of input.
pub trait InputBackend: Send {
    /// Attaches optional host integration for a session. Backends without a
    /// live editor can keep the default implementation.
    fn set_session_extensions(&mut self, _extensions: Option<crate::session::SessionExtensions>) {}

    /// Reports support for the optional session extensions.
    fn extension_capabilities(&self) -> InputCapabilities {
        InputCapabilities::default()
    }

    /// Whether this backend expands PS2 only when it requests a continuation line.
    fn expands_continuation_prompt_lazily(&self) -> bool {
        false
    }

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

    /// Reads with an optional lazy PS2 policy. The default preserves the original
    /// pre-rendered-prompt behavior for existing input backends.
    fn read_line_with_continuation(
        &mut self,
        shell: &crate::ShellRef<impl brush_core::ShellExtensions>,
        prompt: InteractivePrompt,
        _lazy_continuation: bool,
    ) -> impl Future<Output = Result<ReadResult, ShellError>> {
        self.read_line(shell, prompt)
    }

    /// Reads with the session's computed prompt overrides and owned context.
    fn read_line_in_session(
        &mut self,
        shell: &crate::ShellRef<impl brush_core::ShellExtensions>,
        mut prompt: InteractivePrompt,
        lazy_continuation: bool,
        _snapshot: &crate::session::SessionSnapshot,
        provided: crate::session::PromptOverride,
    ) -> impl Future<Output = Result<ReadResult, ShellError>> {
        provided.apply(&mut prompt);
        self.read_line_with_continuation(shell, prompt, lazy_continuation)
    }

    /// Takes backend metadata for a preceding `ReadResult::Input`, if any.
    fn take_submission_metadata(&mut self) -> Option<crate::session::SubmissionMetadata> {
        None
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

/// Host features available on one input backend.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct InputCapabilities {
    /// Displays a right-side prompt.
    pub right_prompt: bool,
    /// Applies display updates while input is active.
    pub live_display: bool,
    /// Publishes a versioned edit snapshot and accepts edit requests.
    pub editing: bool,
    /// Can submit the raw draft before shell validation.
    pub raw_submission: bool,
    /// Can restore a submitted draft if requested by the dispatcher.
    pub restore_draft: bool,
    /// Runs host highlight style providers.
    pub highlight_styles: bool,
    /// Runs host completion transforms and accepts versioned selections.
    pub completion: bool,
    /// Supports fallback host key handlers.
    pub host_keys: bool,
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

#[cfg(any(feature = "minimal", reedline_backend))]
impl InteractivePrompt {
    pub(crate) async fn continuation(
        &self,
        shell: &crate::ShellRef<impl brush_core::ShellExtensions>,
        lazy_continuation: bool,
        provided: Option<&str>,
    ) -> Result<String, ShellError> {
        if lazy_continuation {
            let expanded = shell.lock().await.compose_continuation_prompt().await?;
            Ok(provided.map_or(expanded, str::to_owned))
        } else {
            Ok(self.continuation_prompt.clone())
        }
    }
}
