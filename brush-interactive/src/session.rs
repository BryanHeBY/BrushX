//! Optional host integration for one interactive session.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;

use crate::InteractivePrompt;

mod contributions;
mod editing;
mod recording;
pub use contributions::*;
pub(crate) use editing::EditorState;
pub use editing::{CandidateId, CompletionSnapshot, EditAction, EditRequest, SubmissionMetadata};
use recording::EventObservers;
pub use recording::{RecordedSessionEvent, SessionEventSubscription};

/// Identifies a session within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);

/// Monotonically increasing command number within a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CommandId(pub(crate) u64);

impl SessionId {
    /// Process-local session number, for use in host output.
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl CommandId {
    /// Command's order within its session, starting at one.
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Where an interactive submission came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputSource {
    /// Regular submission through the editor or line reader.
    Enter,
    /// Explicit submit before Bash multiline validation.
    Raw,
}

/// Owned shell facts captured at an interactive boundary.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SessionSnapshot {
    /// The session to which the facts belong.
    pub session: SessionId,
    /// Working directory at the boundary.
    pub working_dir: PathBuf,
    /// The shell's last command status at the boundary.
    pub last_exit_status: u8,
}

/// Start of one interactive submission's foreground execution.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CommandStart {
    /// State just before execution, after the pre-execution hooks.
    pub before: SessionSnapshot,
    /// The identifier for correlation with the return event.
    pub command: CommandId,
    /// How the text was submitted.
    pub source: InputSource,
    /// Original submission, before shell parsing and expansion.
    pub text: String,
    /// Wall-clock time for correlation with other streams.
    pub started_at: SystemTime,
}

/// How the interpreter returned.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum CommandResult {
    /// The interpreter returned a status and a control-flow result.
    Returned {
        /// Actual brush exit code.
        exit_code: u8,
        /// Control flow requested by the interpreter.
        control_flow: brush_core::ExecutionControlFlow,
    },
    /// The interpreter returned an error before producing a result.
    Failed,
}

/// Return of foreground control after an interactive submission.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CommandReturn {
    /// State upon return from the interpreter.
    pub after: SessionSnapshot,
    /// Corresponding start event's identifier.
    pub command: CommandId,
    /// Monotonic time elapsed in the interpreter.
    pub elapsed: Duration,
    /// The interpreter's result.
    pub result: CommandResult,
    /// Job stops and native terminating signals observed during this execution.
    pub foreground: brush_core::results::ForegroundStatus,
}

/// Facts about the interactive session. The host owns correlation with PTY output.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum SessionEvent {
    /// The shell started the session.
    Started(SessionSnapshot),
    /// Prompt preparation finished and the shell is about to read input.
    Reading(SessionSnapshot),
    /// An interactive submission is about to run.
    CommandStarted(CommandStart),
    /// The interpreter returned foreground control.
    CommandReturned(CommandReturn),
    /// The shell finished its exit actions and history handling.
    Ended(SessionSnapshot),
}

/// Fields supplied by a prompt provider or display update. Omitted fields defer
/// to the preceding provider or the shell's prompt.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct PromptOverride {
    /// Left prompt.
    pub left: Option<String>,
    /// Right prompt.
    pub right: Option<String>,
    /// Continuation prompt. The shell still expands PS2 when a continuation is requested.
    pub continuation: Option<String>,
    pub(crate) version: ConfigVersion,
    pub(crate) decoration: Option<(String, String)>,
}

impl PromptOverride {
    pub(crate) fn overlay(&mut self, other: Self) {
        if other.left.is_some() {
            self.left = other.left;
        }
        if other.right.is_some() {
            self.right = other.right;
        }
        if other.continuation.is_some() {
            self.continuation = other.continuation;
        }
    }

    pub(crate) fn render_left(&self, left: String) -> String {
        match &self.decoration {
            Some((prefix, suffix)) => format!("{prefix}{left}{suffix}"),
            None => left,
        }
    }

    pub(crate) fn apply(mut self, prompt: &mut InteractivePrompt) {
        if let Some(left) = self.left.take() {
            let left = self.render_left(left);
            prompt.prompt = left;
        }
        if let Some(right) = self.right {
            prompt.alt_side_prompt = right;
        }
        if let Some(continuation) = self.continuation {
            prompt.continuation_prompt = continuation;
        }
    }
}

/// A synchronous prompt contribution. Returning an error preserves the content
/// accumulated so far. Called without holding the shell lock.
pub type PromptProvider =
    Arc<dyn Fn(&SessionSnapshot) -> Result<PromptOverride, HostError> + Send + Sync>;

/// A recoverable failure in a host callback.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct HostError(pub String);

/// A generation of host configuration. Delayed work must carry the generation
/// it was calculated for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ConfigVersion(u64);

/// A generation of the current edit state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct InputVersion(pub(crate) u64);

/// A copy of the live editor state.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EditSnapshot {
    /// The current buffer.
    pub text: String,
    /// Byte offset from the beginning of the text.
    pub cursor: usize,
    /// Backend edit mode (for example, Emacs or vi insert).
    pub mode: String,
    /// Selected byte range, if the backend can report it.
    pub selection: Option<std::ops::Range<usize>>,
    /// Revision to use for actions targeting this state.
    pub version: InputVersion,
}

/// Live display settings for the active editor.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct DisplaySettings {
    /// Overrides applied at repaint time after prompt providers.
    pub prompt: PromptOverride,
    /// Override the session's default syntax highlighting setting.
    pub syntax_highlighting: Option<bool>,
}

/// The result of attempting a host update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UpdateStatus {
    /// The state owner accepted the update.
    Applied,
    /// The update arrived for an obsolete input or configuration.
    Stale,
    /// This editor cannot perform the update.
    Unsupported,
    /// The editor rejected an invalid operation or its queue is full.
    Failed,
}

#[derive(Default)]
pub(crate) struct Configuration {
    pub(crate) version: ConfigVersion,
    pub(crate) display: DisplaySettings,
    pub(crate) contributions: Vec<(ContributionId, Arc<SessionContributions>)>,
}

struct SessionState {
    id: SessionId,
    observers: Mutex<EventObservers>,
    configuration: Mutex<Configuration>,
    editor: Mutex<EditorState>,
}

/// Optional session integration. Create a separate instance for each
/// `InteractiveShell`. Clones address the same session, including from other threads.
#[derive(Clone)]
pub struct SessionExtensions(Arc<SessionState>);

impl Default for SessionExtensions {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionExtensions {
    /// Creates a session configuration and handle.
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        Self(Arc::new(SessionState {
            id: SessionId(NEXT_SESSION.fetch_add(1, Ordering::Relaxed)),
            observers: Mutex::default(),
            configuration: Mutex::default(),
            editor: Mutex::default(),
        }))
    }

    /// Identifies this session. Use the same ID to associate a separate PTY stream.
    pub fn id(&self) -> SessionId {
        self.0.id
    }

    /// Subscribes to future events. A full queue drops new events for that
    /// subscriber. Dropping the receiver unsubscribes without affecting the shell.
    pub fn subscribe(&self, capacity: std::num::NonZeroUsize) -> mpsc::Receiver<Arc<SessionEvent>> {
        lock(&self.0.observers).subscribe(capacity)
    }

    /// Subscribes to future events with sequence numbers and a per-subscriber
    /// loss count. The queue closes when the session finishes.
    pub fn subscribe_recording(
        &self,
        capacity: std::num::NonZeroUsize,
    ) -> SessionEventSubscription {
        lock(&self.0.observers).subscribe_recording(capacity)
    }

    /// Returns the latest published edit state, while a supported editor is reading.
    pub fn edit_snapshot(&self) -> Option<EditSnapshot> {
        self.editor().snapshot.clone()
    }

    /// Returns the current configuration generation.
    pub fn config_version(&self) -> ConfigVersion {
        self.configuration().version
    }

    /// Registers a bundle, to run after previously registered bundles.
    pub fn register(
        &self,
        expected: ConfigVersion,
        contributions: SessionContributions,
    ) -> Result<ContributionId, RegistrationError> {
        let mut config = self.configuration();
        if config.version != expected {
            return Err(RegistrationError::Stale);
        }
        contributions::validate(
            config.contributions.iter().map(|(_, value)| value.as_ref()),
            &contributions,
        )?;
        config.version.0 += 1;
        config.display = DisplaySettings::default();
        let id = ContributionId(self.id(), config.version);
        config.contributions.push((id, Arc::new(contributions)));
        drop(config);
        self.request_repaint();
        Ok(id)
    }

    /// Replaces all of a bundle's contributions atomically, keeping its position.
    pub fn replace(
        &self,
        expected: ConfigVersion,
        id: ContributionId,
        contributions: SessionContributions,
    ) -> Result<ConfigVersion, RegistrationError> {
        let mut config = self.configuration();
        if config.version != expected {
            return Err(RegistrationError::Stale);
        }
        let index = config
            .contributions
            .iter()
            .position(|(other, _)| *other == id)
            .ok_or(RegistrationError::Unknown)?;
        contributions::validate(
            config
                .contributions
                .iter()
                .filter(|(other, _)| *other != id)
                .map(|(_, value)| value.as_ref()),
            &contributions,
        )?;
        let old = std::mem::replace(&mut config.contributions[index].1, Arc::new(contributions));
        config.version.0 += 1;
        config.display = DisplaySettings::default();
        let version = config.version;
        drop(config);
        drop(old);
        self.request_repaint();
        Ok(version)
    }

    /// Revokes the contributions registered under this identity.
    pub fn unregister(
        &self,
        expected: ConfigVersion,
        id: ContributionId,
    ) -> Result<ConfigVersion, RegistrationError> {
        let mut config = self.configuration();
        if config.version != expected {
            return Err(RegistrationError::Stale);
        }
        let index = config
            .contributions
            .iter()
            .position(|(other, _)| *other == id)
            .ok_or(RegistrationError::Unknown)?;
        let old = config.contributions.remove(index);
        config.version.0 += 1;
        config.display = DisplaySettings::default();
        let version = config.version;
        drop(config);
        drop(old);
        self.request_repaint();
        Ok(version)
    }

    /// Returns completions offered for the current edit and configuration,
    /// when the editor has calculated a list.
    pub fn completions(&self) -> Option<CompletionSnapshot> {
        let configuration = self.configuration();
        let state = self.editor();
        state
            .completions
            .as_ref()
            .filter(|list| list.configuration == configuration.version)
            .cloned()
    }

    /// Schedules an edit to apply before the editor processes another key.
    pub fn request_edit(
        &self,
        configuration: ConfigVersion,
        input: InputVersion,
        action: EditAction,
    ) -> EditRequest {
        #[cfg(reedline_backend)]
        {
            self.queue_edit(configuration, input, action)
        }
        #[cfg(not(reedline_backend))]
        {
            let _ = (configuration, input, action);
            EditRequest::Rejected(UpdateStatus::Unsupported)
        }
    }

    #[cfg(reedline_backend)]
    fn queue_edit(
        &self,
        configuration: ConfigVersion,
        input: InputVersion,
        action: EditAction,
    ) -> EditRequest {
        let config = self.configuration();
        if config.version != configuration {
            return EditRequest::Rejected(UpdateStatus::Stale);
        }
        let mut editor = self.editor();
        let Some(wake) = editor.wake.clone() else {
            return EditRequest::Rejected(UpdateStatus::Unsupported);
        };
        if editor
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.version != input)
        {
            return EditRequest::Rejected(UpdateStatus::Stale);
        }
        if editor.pending.len() >= 32 {
            return EditRequest::Rejected(UpdateStatus::Failed);
        }
        let (response, result) = tokio::sync::oneshot::channel();
        editor.pending.push_back(editing::PendingAction {
            configuration,
            input,
            action,
            response,
        });
        drop(editor);
        drop(config);
        wake();
        EditRequest::Queued(result)
    }

    /// Changes display data and requests a repaint. The editor uses one display
    /// snapshot for each draw. The expected generation prevents a stale host
    /// response from replacing newer configuration.
    pub fn update_display(
        &self,
        expected: ConfigVersion,
        display: DisplaySettings,
    ) -> UpdateStatus {
        let mut configuration = self.configuration();
        if configuration.version != expected {
            return UpdateStatus::Stale;
        }
        configuration.display = display;
        drop(configuration);
        self.request_repaint();
        UpdateStatus::Applied
    }

    /// Asks the active editor to repaint. Requests may coalesce.
    pub fn request_repaint(&self) -> UpdateStatus {
        let wake = self.editor().wake.clone();
        if let Some(wake) = wake {
            wake();
            UpdateStatus::Applied
        } else {
            UpdateStatus::Unsupported
        }
    }

    pub(crate) fn contributions(&self) -> (ConfigVersion, Vec<Arc<SessionContributions>>) {
        let config = self.configuration();
        (
            config.version,
            config
                .contributions
                .iter()
                .map(|(_, value)| value.clone())
                .collect(),
        )
    }

    pub(crate) fn prompt(&self, snapshot: &SessionSnapshot) -> PromptOverride {
        let (version, contributions) = self.contributions();
        let mut provided = PromptOverride::default();
        for provider in contributions.iter().flat_map(|bundle| &bundle.prompts) {
            match provider(snapshot) {
                Ok(value) => provided.overlay(value),
                Err(error) => tracing::debug!("interactive prompt provider failed: {error}"),
            }
        }
        provided.version = version;
        provided
    }

    pub(crate) fn configuration(&self) -> MutexGuard<'_, Configuration> {
        lock(&self.0.configuration)
    }

    pub(crate) fn editor(&self) -> MutexGuard<'_, EditorState> {
        lock(&self.0.editor)
    }

    pub(crate) fn snapshot(
        &self,
        shell: &brush_core::Shell<impl brush_core::ShellExtensions>,
    ) -> SessionSnapshot {
        SessionSnapshot {
            session: self.id(),
            working_dir: shell.working_dir().to_owned(),
            last_exit_status: shell.last_exit_status(),
        }
    }

    pub(crate) fn emit(&self, event: SessionEvent) {
        lock(&self.0.observers).emit(event);
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
