//! Optional host integration for one interactive session.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use tokio::sync::mpsc;

use crate::InteractivePrompt;

mod contributions;
mod editing;
mod recording;
#[cfg(feature = "hosted-session")]
mod round;
pub use contributions::*;
pub(crate) use editing::EditorState;
#[cfg(reedline_backend)]
pub use editing::HostedEditorFrame;
pub use editing::{
    CandidateId, CompletionSnapshot, EditAction, EditRequest, InputRoundId, RestartDraft,
    SubmissionMetadata,
};
use recording::EventObservers;
pub use recording::{RecordedSessionEvent, RecordingGap, SessionEventSubscription};
#[cfg(feature = "hosted-session")]
use round::RoundState;
#[cfg(feature = "hosted-session")]
pub use round::{InputRoundHandler, InputRoundSnapshot, InputRoundVariables};

/// Identifies a session within the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(u64);

/// Monotonically increasing accepted submission number within a session.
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
    /// The already expanded PS1 for this input round, before terminal integration
    /// or provider overrides. Present for prompt providers, reading events, and
    /// submission callbacks in an interactive session.
    pub original_prompt: Option<String>,
    /// Whether this read is at the Windows virtual drive picker.
    pub at_windows_virtual_root: bool,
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

/// Inherited streams installed for one hosted command.
pub struct CommandIo {
    /// Inherited standard input.
    pub stdin: brushx_core::openfiles::OpenFile,
    /// Inherited standard output.
    pub stdout: brushx_core::openfiles::OpenFile,
    /// Inherited standard error.
    pub stderr: brushx_core::openfiles::OpenFile,
}

/// Result of applying the host submission policy to an editor submission.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ResolvedSubmission {
    /// Editor text and shell context before pre-execution hooks.
    pub submission: Submission,
    /// Route selected for this submission.
    pub decision: SubmissionDecision,
    /// Accepted submission ID. Further editing does not allocate an ID.
    pub command: Option<CommandId>,
    /// Optional compact prompt for a host displaying the accepted command.
    #[cfg(feature = "hosted-session")]
    pub transient_prompt: Option<String>,
}

/// How the interpreter returned.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum CommandResult {
    /// The interpreter returned a status and a control-flow result.
    Returned {
        /// Actual brushx exit code.
        exit_code: u8,
        /// Control flow requested by the interpreter.
        control_flow: brushx_core::ExecutionControlFlow,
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
    pub foreground: brushx_core::results::ForegroundStatus,
}

/// Facts about the interactive session. The host owns correlation with PTY output.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum SessionEvent {
    /// The shell started the session.
    Started(SessionSnapshot),
    /// Prompt preparation finished and the shell is about to read input.
    Reading(SessionSnapshot),
    /// A host reopened the editor with the prepared prompt and the latest configuration.
    InputRestarted(SessionSnapshot),
    /// A submission was accepted for execution, consumed, or returned to editing.
    SubmissionResolved(ResolvedSubmission),
    /// A pre-execution hook ended the shell or prevented the command from running.
    CommandSkipped(SessionId, CommandId),
    /// An interactive submission is about to run.
    CommandStarted(CommandStart),
    /// The interpreter returned foreground control.
    CommandReturned(CommandReturn),
    /// A job associated with this session changed state.
    JobChanged(brushx_core::jobs::ObservedJobEvent),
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
    /// Compact prompt to include in an accepted submission's event for host displays.
    #[cfg(feature = "hosted-session")]
    pub transient: Option<String>,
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
        #[cfg(feature = "hosted-session")]
        if other.transient.is_some() {
            self.transient = other.transient;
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

#[derive(Clone, Default)]
pub(crate) struct Configuration {
    pub(crate) version: ConfigVersion,
    pub(crate) display: DisplaySettings,
    pub(crate) contributions: Vec<(ContributionId, Arc<SessionContributions>)>,
    #[cfg(feature = "highlighting")]
    theme: Arc<crate::theme::UiTheme>,
}

#[derive(Default)]
pub(crate) struct Configurations {
    published: Arc<Configuration>,
    input: Option<Arc<Configuration>>,
    #[cfg(feature = "hosted-session")]
    round_display: DisplaySettings,
    #[cfg(feature = "hosted-session")]
    next_display: Option<DisplaySettings>,
}

impl Configurations {
    pub(crate) fn active(&self) -> &Configuration {
        self.input.as_deref().unwrap_or(&self.published)
    }

    fn reset_display(&mut self) {
        #[cfg(feature = "hosted-session")]
        let defaults = self.round_display.clone();
        #[cfg(not(feature = "hosted-session"))]
        let defaults = DisplaySettings::default();
        Arc::make_mut(&mut self.published).display = defaults;
    }

    #[cfg(feature = "hosted-session")]
    fn apply_next_display(&mut self) {
        if let Some(display) = self.next_display.take() {
            self.round_display = display.clone();
            Arc::make_mut(&mut self.published).display = display;
        }
    }
}

struct SessionState {
    id: SessionId,
    observers: Mutex<EventObservers>,
    snapshot_input_config: bool,
    configuration: Mutex<Configurations>,
    #[cfg(feature = "hosted-session")]
    round: Option<Box<RoundState>>,
    #[cfg(feature = "hosted-session")]
    history_write_mode: Mutex<Option<brushx_core::history::HistoryWriteMode>>,
    editor: Mutex<EditorState>,
    key_sequences: Mutex<Option<KeySequenceQuery>>,
    #[cfg(reedline_backend)]
    frames: tokio::sync::watch::Sender<Option<Arc<HostedEditorFrame>>>,
}

type KeySequenceQuery = Arc<
    dyn Fn(
            brushx_core::interfaces::ReadlineKeymap,
            &brushx_core::interfaces::KeySequence,
        ) -> Option<KeySequenceStatus>
        + Send
        + Sync,
>;

/// Optional session integration. Create a separate instance for each
/// `InteractiveShell`. Clones address the same session, including from other threads.
#[derive(Clone)]
pub struct SessionExtensions(Arc<SessionState>);

/// Keeps the input's contributions alive through submission, including early returns.
pub(crate) struct InputConfigScope(SessionExtensions);

impl Drop for InputConfigScope {
    fn drop(&mut self) {
        let input = self.0.configuration().input.take();
        // A contribution can own host state that needs the session lock when dropped.
        drop(input);
    }
}

impl Default for SessionExtensions {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionExtensions {
    /// Creates a session handle whose configuration changes apply immediately.
    pub fn new() -> Self {
        Self::create(
            false,
            #[cfg(feature = "hosted-session")]
            None,
        )
    }

    /// Creates a session handle that captures host contributions before each read.
    ///
    /// The editor and submission handler use that generation through the end of
    /// the submission decision. Registration changes made during the read become
    /// effective on the next read. The input buffer and display updates stay live.
    pub fn with_input_config_snapshots() -> Self {
        Self::create(
            true,
            #[cfg(feature = "hosted-session")]
            None,
        )
    }

    /// Freezes the configuration and captures owned Shell facts for each input round.
    /// Select scalar variables only if the host needs to read them.
    #[cfg(feature = "hosted-session")]
    pub fn with_input_round_snapshots(variables: InputRoundVariables) -> Self {
        Self::create(true, Some(variables))
    }

    fn create(
        snapshot_input_config: bool,
        #[cfg(feature = "hosted-session")] variables: Option<InputRoundVariables>,
    ) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        Self(Arc::new(SessionState {
            id: SessionId(NEXT_SESSION.fetch_add(1, Ordering::Relaxed)),
            observers: Mutex::default(),
            snapshot_input_config,
            configuration: Mutex::default(),
            #[cfg(feature = "hosted-session")]
            round: variables.map(|variables| Box::new(RoundState::new(variables))),
            #[cfg(feature = "hosted-session")]
            history_write_mode: Mutex::default(),
            editor: Mutex::default(),
            key_sequences: Mutex::default(),
            #[cfg(reedline_backend)]
            frames: tokio::sync::watch::channel(None).0,
        }))
    }

    /// Identifies this session. Use the same ID to associate a separate PTY stream.
    pub fn id(&self) -> SessionId {
        self.0.id
    }

    /// Watches the latest host-rendered input frame. Intermediate paints may
    /// coalesce. A value of `None` indicates no active hosted input frame.
    #[cfg(reedline_backend)]
    pub fn watch_editor_frames(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<Arc<HostedEditorFrame>>> {
        self.0.frames.subscribe()
    }

    #[cfg(reedline_backend)]
    pub(crate) fn publish_editor_frame(&self, display: reedline::HostDisplayFrame) {
        let configuration = self.configuration();
        let version = configuration.active().version;
        let mut editor = self.editor();
        let input = editor.version;
        editor.publish_snapshot(EditSnapshot {
            text: display.draft.clone(),
            cursor: display.cursor,
            mode: display.mode.to_string(),
            selection: display.selection.clone(),
            version: input,
        });
        let frame = editor.snapshot.clone().map(|edit| {
            editor.display_revision += 1;
            Arc::new(HostedEditorFrame {
                revision: editor.display_revision,
                round: editor.round,
                configuration: version,
                completions: editor
                    .completions
                    .as_ref()
                    .filter(|list| list.configuration == version && list.input == edit.version)
                    .cloned(),
                edit,
                display,
            })
        });
        drop(editor);
        drop(configuration);
        if frame.is_some() {
            self.0.frames.send_replace(frame);
        }
    }

    #[cfg(reedline_backend)]
    pub(crate) fn clear_editor_frame(&self) {
        self.0.frames.send_replace(None);
    }

    /// Requests a provider refresh for the named input round. Multiple requests
    /// before the next frame coalesce into one `HostRequested` reason.
    #[cfg(reedline_backend)]
    pub fn request_presentation_refresh(&self, round: InputRoundId) -> UpdateStatus {
        let mut editor = self.editor();
        if editor.round != Some(round) {
            return UpdateStatus::Stale;
        }
        let Some(wake) = editor.wake.clone() else {
            return UpdateStatus::Unsupported;
        };
        editor.refresh_presentation = true;
        drop(editor);
        wake();
        UpdateStatus::Applied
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

    /// Retains up to `capacity` published events for reconnecting consumers.
    /// Set this before starting a session to retain its first events.
    pub fn set_recording_replay_capacity(&self, capacity: std::num::NonZeroUsize) {
        lock(&self.0.observers).set_replay_capacity(capacity);
    }

    /// Replays events after `after`, then subscribes to live events atomically.
    /// Pass zero to start at the first event. If the cursor is too old, returns
    /// the available window so that the consumer can recover its state.
    pub fn resume_recording(
        &self,
        after: u64,
        capacity: std::num::NonZeroUsize,
    ) -> Result<SessionEventSubscription, RecordingGap> {
        lock(&self.0.observers).resume_recording(after, capacity)
    }

    /// Returns the latest published edit state, while a supported editor is reading.
    pub fn edit_snapshot(&self) -> Option<EditSnapshot> {
        self.editor().snapshot.clone()
    }

    /// Checks the backend's live keymaps using the currently active host
    /// configuration. With input round snapshots, registrations pending for
    /// the next round do not appear until that round opens.
    ///
    /// Returns `None` while no backend is attached, on unsupported backends,
    /// for an unsupported mode, or while the editor is updating its keymaps.
    pub fn key_sequence_status(
        &self,
        mode: brushx_core::interfaces::ReadlineKeymap,
        sequence: &brushx_core::interfaces::KeySequence,
    ) -> Option<KeySequenceStatus> {
        let query = lock(&self.0.key_sequences).clone()?;
        query(mode, sequence)
    }

    #[cfg(reedline_backend)]
    pub(crate) fn set_key_sequence_query(&self, query: Option<KeySequenceQuery>) {
        *lock(&self.0.key_sequences) = query;
    }

    /// Returns the round currently accepting restart requests.
    pub fn input_round(&self) -> Option<InputRoundId> {
        self.editor().round
    }

    /// Captures the current round and draft under the same editor lock.
    pub fn input_round_snapshot(&self) -> Option<(InputRoundId, EditSnapshot)> {
        let editor = self.editor();
        Some((editor.round?, editor.snapshot.clone()?))
    }

    /// Queues a restart for this exact editing round. Changes to the draft
    /// target the revision visible when the request is queued.
    pub fn request_input_restart(&self, round: InputRoundId, draft: RestartDraft) -> EditRequest {
        self.queue_input_restart(round, None, draft)
    }

    /// Queues a restart only if both the round and the caller's draft revision
    /// still match. The editor checks the revision again before restarting.
    pub fn request_input_restart_at(
        &self,
        round: InputRoundId,
        input: InputVersion,
        draft: RestartDraft,
    ) -> EditRequest {
        self.queue_input_restart(round, Some(input), draft)
    }

    #[cfg_attr(
        not(reedline_backend),
        allow(clippy::unused_self, reason = "reports unsupported on other backends")
    )]
    fn queue_input_restart(
        &self,
        round: InputRoundId,
        expected: Option<InputVersion>,
        draft: RestartDraft,
    ) -> EditRequest {
        #[cfg(reedline_backend)]
        {
            let mut editor = self.editor();
            if editor.round != Some(round) || expected.is_some_and(|input| input != editor.version)
            {
                return EditRequest::Rejected(UpdateStatus::Stale);
            }
            let valid = match &draft {
                RestartDraft::Replace { text, cursor } => text.is_char_boundary(*cursor),
                RestartDraft::MoveCursor { cursor } => editor
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.text.is_char_boundary(*cursor)),
                RestartDraft::Keep | RestartDraft::Clear => true,
            };
            if !valid {
                return EditRequest::Rejected(UpdateStatus::Failed);
            }
            let Some(wake) = editor.wake.clone() else {
                return EditRequest::Rejected(UpdateStatus::Unsupported);
            };
            if editor.restart.is_some() {
                return EditRequest::Rejected(UpdateStatus::Failed);
            }
            let (response, result) = tokio::sync::oneshot::channel();
            let input = expected
                .or_else(|| (!matches!(draft, RestartDraft::Keep)).then_some(editor.version));
            editor.restart = Some(editing::PendingRestart {
                round,
                draft,
                input,
                response,
            });
            drop(editor);
            wake();
            EditRequest::Queued(result)
        }
        #[cfg(not(reedline_backend))]
        {
            let _ = (round, expected, draft);
            EditRequest::Rejected(UpdateStatus::Unsupported)
        }
    }

    /// Returns the latest published generation for registration changes.
    pub fn config_version(&self) -> ConfigVersion {
        self.configuration().published.version
    }

    /// Returns the generation the editor and submission handler currently use.
    /// Outside a read this is the latest published generation.
    pub fn active_config_version(&self) -> ConfigVersion {
        self.configuration().active().version
    }

    /// Publishes a theme for future rounds without invalidating existing completion work.
    #[cfg(feature = "highlighting")]
    pub fn set_theme(&self, theme: Arc<crate::theme::UiTheme>) {
        Arc::make_mut(&mut self.configuration().published).theme = theme;
    }

    /// Returns the theme selected for this read, or the published theme between reads.
    #[cfg(feature = "highlighting")]
    pub fn active_theme(&self) -> Arc<crate::theme::UiTheme> {
        Arc::clone(&self.configuration().active().theme)
    }

    /// Returns the latest input round, including while its submitted command is running.
    #[cfg(feature = "hosted-session")]
    #[must_use]
    pub fn round_snapshot(&self) -> Option<Arc<InputRoundSnapshot>> {
        lock(&self.0.round.as_ref()?.snapshot).clone()
    }

    /// Sets a round preparation callback for a session created with
    /// [`Self::with_input_round_snapshots`]. The callback runs outside the Shell lock.
    #[cfg(feature = "hosted-session")]
    pub fn set_input_round_handler(&self, handler: Option<InputRoundHandler>) {
        if let Some(round) = &self.0.round {
            let previous = std::mem::replace(&mut *lock(&round.handler), handler);
            drop(previous);
        }
    }

    /// Stages display defaults for the next read, including across configuration changes.
    #[cfg(feature = "hosted-session")]
    pub fn set_next_input_display(&self, display: DisplaySettings) {
        self.configuration().next_display = Some(display);
    }

    /// Schedules a history policy change for the next input round.
    #[cfg(feature = "hosted-session")]
    pub fn set_next_history_write_mode(&self, mode: brushx_core::history::HistoryWriteMode) {
        *lock(&self.0.history_write_mode) = Some(mode);
    }

    #[cfg(feature = "hosted-session")]
    pub(crate) fn take_next_history_write_mode(
        &self,
    ) -> Option<brushx_core::history::HistoryWriteMode> {
        lock(&self.0.history_write_mode).take()
    }

    #[cfg(feature = "hosted-session")]
    pub(crate) fn prepare_input_round(
        &self,
        shell: &brushx_core::Shell<impl brushx_core::ShellExtensions>,
        facts: &SessionSnapshot,
    ) -> Option<InputRoundSnapshot> {
        let state = self.0.round.as_ref()?;
        let previous = lock(&state.snapshot).clone();
        let round = previous.as_ref().map_or(1, |snapshot| snapshot.round + 1);
        let last_command_duration = *lock(&state.last_command_duration);
        Some(InputRoundSnapshot::new(
            round,
            facts.clone(),
            shell,
            last_command_duration,
            state.variables,
            previous.as_deref(),
        ))
    }

    #[cfg(feature = "hosted-session")]
    pub(crate) fn publish_input_round(&self, snapshot: &Arc<InputRoundSnapshot>) {
        if let Some(state) = &self.0.round {
            let previous = lock(&state.snapshot).replace(snapshot.clone());
            drop(previous);
            let handler = lock(&state.handler).clone();
            if let Some(handler) = handler {
                handler(snapshot);
            }
        }
    }

    pub(crate) fn begin_input_config(&self) -> std::io::Result<Option<InputConfigScope>> {
        if !self.0.snapshot_input_config {
            #[cfg(feature = "hosted-session")]
            self.configuration().apply_next_display();
            return Ok(None);
        }
        let mut configurations = self.configuration();
        if configurations.input.is_some() {
            return Err(std::io::Error::other(
                "session already has an active input read",
            ));
        }
        #[cfg(feature = "hosted-session")]
        configurations.apply_next_display();
        configurations.input = Some(configurations.published.clone());
        drop(configurations);
        Ok(Some(InputConfigScope(self.clone())))
    }

    /// Registers a bundle, to run after previously registered bundles.
    pub fn register(
        &self,
        expected: ConfigVersion,
        contributions: SessionContributions,
    ) -> Result<ContributionId, RegistrationError> {
        let mut configurations = self.configuration();
        let config = Arc::make_mut(&mut configurations.published);
        if config.version != expected {
            return Err(RegistrationError::Stale);
        }
        contributions::validate(
            config.contributions.iter().map(|(_, value)| value.as_ref()),
            &contributions,
        )?;
        config.version.0 += 1;
        let id = ContributionId(self.id(), config.version);
        config.contributions.push((id, Arc::new(contributions)));
        configurations.reset_display();
        let repaint = configurations.input.is_none();
        drop(configurations);
        if repaint {
            self.request_repaint();
        }
        Ok(id)
    }

    /// Replaces all of a bundle's contributions atomically, keeping its position.
    pub fn replace(
        &self,
        expected: ConfigVersion,
        id: ContributionId,
        contributions: SessionContributions,
    ) -> Result<ConfigVersion, RegistrationError> {
        let mut configurations = self.configuration();
        let config = Arc::make_mut(&mut configurations.published);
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
        let version = config.version;
        configurations.reset_display();
        let repaint = configurations.input.is_none();
        drop(configurations);
        drop(old);
        if repaint {
            self.request_repaint();
        }
        Ok(version)
    }

    /// Revokes the contributions registered under this identity.
    pub fn unregister(
        &self,
        expected: ConfigVersion,
        id: ContributionId,
    ) -> Result<ConfigVersion, RegistrationError> {
        let mut configurations = self.configuration();
        let config = Arc::make_mut(&mut configurations.published);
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
        let version = config.version;
        configurations.reset_display();
        let repaint = configurations.input.is_none();
        drop(configurations);
        drop(old);
        if repaint {
            self.request_repaint();
        }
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
            .filter(|list| list.configuration == configuration.active().version)
            .cloned()
    }

    /// Schedules an edit to apply before the editor processes another key.
    /// Use the active configuration generation and the targeted edit revision.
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
        if config.active().version != configuration {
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
    /// snapshot for each draw. The update must target the active generation.
    /// It carries into later reads only while that generation remains published.
    pub fn update_display(
        &self,
        expected: ConfigVersion,
        display: DisplaySettings,
    ) -> UpdateStatus {
        let mut configurations = self.configuration();
        if configurations.active().version != expected {
            return UpdateStatus::Stale;
        }
        if let Some(input) = &mut configurations.input {
            Arc::make_mut(input).display = display.clone();
        }
        if configurations.published.version == expected {
            Arc::make_mut(&mut configurations.published).display = display;
        }
        drop(configurations);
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
        let configurations = self.configuration();
        let config = configurations.active();
        let result = (
            config.version,
            config
                .contributions
                .iter()
                .map(|(_, value)| value.clone())
                .collect(),
        );
        drop(configurations);
        result
    }

    pub(crate) fn submission_handler(&self) -> Option<SubmissionHandler> {
        self.configuration()
            .active()
            .contributions
            .iter()
            .find_map(|(_, bundle)| bundle.submission.clone())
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

    pub(crate) fn configuration(&self) -> MutexGuard<'_, Configurations> {
        lock(&self.0.configuration)
    }

    pub(crate) fn editor(&self) -> MutexGuard<'_, EditorState> {
        lock(&self.0.editor)
    }

    pub(crate) fn snapshot(
        &self,
        shell: &brushx_core::Shell<impl brushx_core::ShellExtensions>,
    ) -> SessionSnapshot {
        SessionSnapshot {
            session: self.id(),
            working_dir: shell.working_dir().to_owned(),
            last_exit_status: shell.last_exit_status(),
            original_prompt: None,
            at_windows_virtual_root: cfg!(windows) && shell.at_windows_virtual_root(),
        }
    }

    pub(crate) fn record_command_start(
        &self,
        shell: &brushx_core::Shell<impl brushx_core::ShellExtensions>,
        command: CommandId,
        source: InputSource,
        text: &str,
    ) -> CommandStart {
        let start = CommandStart {
            before: self.snapshot(shell),
            command,
            source,
            text: text.to_owned(),
            started_at: SystemTime::now(),
        };
        self.emit(SessionEvent::CommandStarted(start.clone()));
        start
    }

    pub(crate) fn record_command_return(
        &self,
        shell: &brushx_core::Shell<impl brushx_core::ShellExtensions>,
        command: CommandId,
        elapsed: Duration,
        execution: &Result<brushx_core::ExecutionResult, brushx_core::Error>,
        foreground: brushx_core::results::ForegroundStatus,
    ) {
        #[cfg(feature = "hosted-session")]
        if let Some(round) = &self.0.round {
            *lock(&round.last_command_duration) = Some(elapsed);
        }
        self.emit(SessionEvent::CommandReturned(CommandReturn {
            after: self.snapshot(shell),
            command,
            elapsed,
            result: match execution {
                Ok(result) => CommandResult::Returned {
                    exit_code: result.exit_code.into(),
                    control_flow: result.next_control_flow,
                },
                Err(_) => CommandResult::Failed,
            },
            foreground,
        }));
    }

    pub(crate) fn emit(&self, event: SessionEvent) {
        lock(&self.0.observers).emit(event);
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "hosted-session")]
    #[test]
    fn staged_display_waits_for_next_read_even_without_frozen_config() {
        for extensions in [
            SessionExtensions::new(),
            SessionExtensions::with_input_config_snapshots(),
        ] {
            let current = extensions.begin_input_config().unwrap();
            extensions.set_next_input_display(DisplaySettings {
                syntax_highlighting: Some(false),
                ..DisplaySettings::default()
            });
            assert_eq!(
                extensions
                    .configuration()
                    .active()
                    .display
                    .syntax_highlighting,
                None
            );
            drop(current);
            let _next = extensions.begin_input_config().unwrap();
            assert_eq!(
                extensions
                    .configuration()
                    .active()
                    .display
                    .syntax_highlighting,
                Some(false)
            );
        }
    }

    #[cfg(feature = "highlighting")]
    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn theme_publication_waits_for_a_new_round() -> std::io::Result<()> {
        use crate::theme::{Color, StylePatch, UiTheme};

        let extensions = SessionExtensions::with_input_config_snapshots();
        let generation = extensions.config_version();
        let first = extensions.begin_input_config()?;
        let original = extensions.active_theme();
        let mut next = UiTheme::default();
        assert!(next.set(
            "syntax.comment",
            Some(StylePatch {
                fg: Some(Color::Rgb(1, 2, 3)),
                ..StylePatch::default()
            })
        ));
        extensions.set_theme(Arc::new(next));
        assert!(Arc::ptr_eq(&original, &extensions.active_theme()));
        assert_eq!(extensions.config_version(), generation);

        drop(first);
        let _second = extensions.begin_input_config()?;
        assert_eq!(
            extensions.active_theme().overrides("syntax.comment").fg,
            Some(Color::Rgb(1, 2, 3))
        );
        Ok(())
    }

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn live_display_stays_with_its_configuration_generation()
    -> Result<(), Box<dyn std::error::Error>> {
        let extensions = SessionExtensions::with_input_config_snapshots();
        let generation = extensions.config_version();
        let highlighting = |enabled| DisplaySettings {
            syntax_highlighting: Some(enabled),
            ..DisplaySettings::default()
        };
        let active_highlighting = || {
            extensions
                .configuration()
                .active()
                .display
                .syntax_highlighting
        };

        let first = extensions.begin_input_config()?;
        assert_eq!(
            extensions.update_display(generation, highlighting(true)),
            UpdateStatus::Applied
        );
        assert_eq!(active_highlighting(), Some(true));
        drop(first);

        let second = extensions.begin_input_config()?;
        assert_eq!(active_highlighting(), Some(true));
        let _ = extensions.register(generation, SessionContributions::default())?;
        let next = extensions.config_version();
        assert_eq!(
            extensions.update_display(next, highlighting(true)),
            UpdateStatus::Stale
        );
        assert_eq!(
            extensions.update_display(generation, highlighting(false)),
            UpdateStatus::Applied
        );
        assert_eq!(active_highlighting(), Some(false));
        drop(second);

        assert_eq!(active_highlighting(), None);
        assert_eq!(
            extensions.update_display(generation, highlighting(true)),
            UpdateStatus::Stale
        );
        Ok(())
    }
}
