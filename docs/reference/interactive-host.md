# Embedding an interactive BrushX session

Construct a shell and input backend as usual. Install a `SessionExtensions`
handle on `InteractiveShell::with_extensions` to opt in. Create one handle per
session. The host can clone it for use from other threads. A shell instance's
Bash execution semantics, history, startup files, and Readline bindings still
come from the same APIs as in the CLI.

Start the reference host with `cargo run`.

```sh
cargo run -p brushx-shell --example interactive_host
```

- Type `false` and move left three times. The host changes the prompt to
  `updated>` and enables syntax highlighting during the same read. Press Enter
  to run the command with the draft and cursor still in place.
- Type `ask '` and press Alt+S. The host receives the original draft, including
  the single quote. Enter would use BrushX's normal multiline validator.
- Run `complete -W 'demo-visible demo-hidden' echo`, then type `echo demo-`
  and press Tab. The provider keeps only the visible candidate.
- Run `printf 'data\n' | host-copy "two words"`. The example builtin reads
  from the pipeline, writes its output and a diagnostic to the command's
  respective streams, and exits with status 7.
- Run `exit`. The example prints the observed session and command events,
  including `false`'s status and elapsed time, after releasing the terminal.

## Starting an embedded shell

Use `brushx_shell::invocation::ShellInvocation` to parse argv, including argv[0].
`parse_with` lets the host handle its own long options, such as `--config`,
`--help`, and `--version`, before passing the remaining options to BrushX.
The callback sees options only before the first command or script operand and
does not interpret options inside the command or its positional arguments.

Use `command_source`, `shell_name`, `positional_args`, and the login, interactive,
sh, and POSIX mode accessors when constructing the shell. Select the command
string and stdin modes on the builder from `command_source`. A host can select
the plain reader from `no_editing`. Skip profile and rc loading on the builder
if startup has to wait for host configuration or backend installation.

Apply the ordered runtime settings in `ShellBuilder::build_with_runtime_options`.
Use `apply_options_with_listings` to also write bare `-o` and `-O` listings at
their position in the option sequence. Continue with `load_startup` and the
selected command source after printing them.
An exit request from startup replaces the main command and still runs the
shell's `on_exit` handling. Execute script operands with `Shell::run_invoked_script`
to preserve PATH lookup and the script's original dollar-zero operand.

On Unix, script paths remain native filesystem paths through opening. The shell's
command text and positional parameters currently require UTF-8.

## Running with a host-owned terminal

Use `InteractiveShell::new_hosted` when the host owns the physical terminal.
Use `with_command_io` to supply inherited streams after the pre-execution hooks.
The provider can await a host service without holding the shell lock. Returning
an error aborts the command. Pipelines, explicit and persistent redirections,
and closed descriptors still take precedence over the inherited streams.
The `LaunchRequest::execution_id` identifies the same command to a launch backend.
Use `with_session_io` for output between submissions, such as prompt hook output
and job notifications. To route startup scripts too, set the shell's inherited
streams before loading configuration.

A supervisor can implement `ProcessLauncher::spawn_async` and return a
`ChildProcess::from_managed`. It supplies per-process stop and exit
notifications plus a `ManagedJobControl` for the process group. The launcher
handles the foreground request in `ProcessGroup::New` when launching the job.
Relinquishing the foreground must be safe after the last process has exited.

## Observing execution

Use `subscribe_recording` before starting the session to receive events with
session-local sequence numbers. Start comparing them at the subscription's
`first_sequence`. Each queue is bounded. When it fills, new events count toward
that subscriber's `dropped_events` total until space is available. The queue
closes after session cleanup. Read the count after draining it to detect a
gap at the end, including a dropped `Ended` event. The simpler `subscribe`
method provides the events on their own.

Hosts that reconnect can opt into a bounded replay window with
`set_recording_replay_capacity` before the session starts. `resume_recording`
replays events after the last processed sequence and atomically follows live
events. A `RecordingGap` reports the retained window when the cursor is too old.

`SubmissionResolved` reports the dispatcher outcome before execution. A shell
submission rejected by pre-execution hooks has a `CommandSkipped` event.
Use the session ID and command ID to correlate submission, start and return events. A
record covers the foreground execution from one direct interactive submission.
It includes the submitted text, working directory on each side of execution,
the returned result, and elapsed monotonic time. The boundary begins after
the dispatcher selects Bash and the pre-execution hooks return. Commands from
Readline bindings, startup files, completion functions, and hooks have their
own lifecycles.

A foreground return can report stopped job IDs and signals that terminated
waited-for native processes. A stop leaves a managed job that can be resumed
with `fg`. The native signal list remains empty for an ordinary exit with
status 130. A successful `exec` replaces BrushX, so a recording host should close
the record when it observes the process or transport end.

`JobChanged` reports shell-observed job transitions. Use its stable job ID
for host records. The optional `%job` number is only a shell job-table index.
`SubmissionDecision::BashAsync` explicitly runs a submission in its own shell
job. Its foreground return acknowledges scheduling; use the job's lifecycle
to learn the eventual status.

## Contributing interactive behavior

Prompt providers and `Reading` events receive `SessionSnapshot::original_prompt`.
It holds that input round's expanded PS1 before terminal integration and provider
overrides. The submission callback receives the same value. Reading this field
does not rerun the prompt command, expand PS1 again, or force PS2 expansion.

Register a `SessionContributions` bundle and keep its `ContributionId`.
`replace` validates a new bundle before changing the configuration. `unregister`
removes that identity's contributions. Every successful change advances the
configuration version. Send the version used to start delayed work when
applying its result. Configuration changes clear previous live display data.

- **Prompts.** Providers can supply the left, right, or continuation text. Later
  supplied fields override earlier fields. BrushX still runs `PROMPT_COMMAND`
  and expands `PS1` at the normal input boundary and expands `PS2` only when
  needed. Provider output for the current configuration is calculated before
  drawing. Updating `DisplaySettings` adds a final prompt override and can
  change syntax highlighting while the editor is reading. With `hosted-session`,
  a Reedline provider can supply `PromptOverride::transient` as a compact
  prompt. When the dispatcher accepts the submission, Reedline uses it in
  terminal scrollback and `ResolvedSubmission::transient_prompt` carries it
  for host-managed command displays.
- **Submission.** One dispatcher chooses Bash, host consumption, or further
  editing. The dispatcher sees an owned shell snapshot after the input is
  submitted and before Bash history or pre-execution hooks. Callback errors
  use the Bash path. A host key or a versioned `EditAction::SubmitRaw` bypasses
  multiline validation and reaches the same dispatcher with `InputSource::Raw`.
- **Highlighter.** Style providers receive the default semantic spans over the
  input. Style overrides are applied in registration order. Invalid UTF-8
  ranges discard the provider's contribution for that draw.
- **Completion.** Providers filter, reorder, replace, or combine results after
  default Bash completion has run. Host-provided candidate text is insertion
  text, so it must include the intended escaping and any trailing delimiter.
  Each candidate keeps its own UTF-8 byte replacement range. The Readline
  prefix and listing actions use the shared Bash replacement range for
  multi-candidate prefix insertion and listing. Candidates with separate ranges
  remain individually selectable through the live host list. An asynchronous
  host source can submit `EditAction::OfferCompletions` with its original input
  and configuration versions. Those candidates are available to the host's
  own picker.
- **Keys.** `HostKeyBinding` supplies a fallback for one stroke.
  `HostKeySequenceBinding` adds mode-specific sequences and native edit
  actions. Both use the same editor keymaps as `bind` and `.inputrc`.
- **Editor actions.** Read `edit_snapshot` for the current draft, byte cursor,
  edit mode, optional selection and input version. UTF-8 byte offsets are
  measured from the start of that draft. Use `completions` to obtain candidate
  IDs for that input and configuration. Calls to `request_edit` return either
  a rejection or a receiver for the editor's eventual disposition. Typing,
  moving the cursor, completing the read, or replacing the configuration makes
  an older selection stale.

Interactive providers and handlers are synchronous and run without a held
`ShellRef` lock. Host implementations can schedule slower work elsewhere and
send back a versioned update.

## Host key sequences

Enable the `reedline` feature and check `InputCapabilities::host_key_sequences`.
Use `SessionContributions::key_sequences` and the same `register`, `replace`,
and `unregister` calls as other contributions. `None` for the mode covers
Emacs, Vi Insert, and Vi Command. Select an individual mode with `ReadlineKeymap`.

```rust
use brushx_core::interfaces::{InputFunction, Key, KeySequence, KeyStroke, ReadlineKeymap};
use brushx_interactive::session::{
    HostKeyAction, HostKeySequenceBinding, SessionContributions, SessionExtensions,
};

let ctrl = |key| KeyStroke {
    control: true,
    ..KeyStroke::from(Key::Character(key))
};
let mut plugin = SessionContributions::default();
plugin.key_sequences.push(HostKeySequenceBinding {
    sequence: KeySequence::Strokes(vec![ctrl('x'), ctrl('g')]),
    mode: Some(ReadlineKeymap::Emacs),
    action: HostKeyAction::Edit(vec![InputFunction::BeginningOfLine]),
});
let session = SessionExtensions::with_input_config_snapshots();
let registration = session.register(session.config_version(), plugin)?;
```

`HostKeyAction::Callback` receives the matching sequence, mode, and edit
snapshot. Use the snapshot's version with `request_edit` to update the draft
before the next key. Return `KeyDecision::SubmitRaw` to bypass multiline
validation. Native actions use the editor's existing behavior, including
normal validation for `InputFunction::AcceptLine`. Registration rejects empty
sequences, overlapping host bindings, unsupported modes, and unsupported
native actions. Use `supports_host_key_action` to check a native action.

Terminal control, quoted input, and bracketed paste retain their usual
behavior. Readline's explicit bindings, macros, and unbindings take precedence
over the same host sequence. A shorter exact Readline binding also prevents
waiting for a longer host sequence beneath it. Otherwise, Readline and host
sequences may share a prefix. Incomplete host prefixes use `keyseq-timeout`.
On timeout or mismatch, the editor uses an available short binding or replays
the unhandled keys in order. Host sequences take precedence over ordinary
editor defaults. Legacy single-stroke fallbacks retain their existing priority.

Call `SessionExtensions::key_sequence_status` to inspect the matching source,
blocking prefix, and shared prefixes for a sequence in one mode. A terminal
control such as the configured interrupt key can occupy a sequence or block a
longer binding. The query reports eligible legacy single-stroke callbacks as
`KeyBindingSource::HostFallback`. They handle a stroke when Readline and host
sequences leave it available. The query uses the active configuration during a
read and the published configuration between reads. It uses the same terminal
encoding as matching, so `Ctrl-I` and Tab can refer to the same key. Sessions
with snapshots apply changes to host bindings when the next input round opens.

## Themes and restarting an editor round

Use `SessionExtensions::with_input_config_snapshots()` to freeze host
contributions and the theme at the start of an input round. Publish an owned
`UiTheme` with `set_theme`. It is picked up on the next read, and publishing a
theme leaves the contribution generation and current completion work intact.
VT uses the syntax palette; Reedline also uses the interactive display roles.

To carry `input.background` into the transcript, enable
`UIOptions::builder().fill_submitted_input_background(true)` when constructing the
Reedline backend. An accepted submission fills unused cells in the displayed
input rows up to the right prompt or terminal edge. The option defaults to `false`.

With Reedline, use `input_round` to obtain the round ID and
`request_input_restart` to queue a restart for that ID. The returned receiver
reports whether the editing thread accepted the request. `RestartDraft::Keep`
keeps the latest text and cursor and inserts any plain characters waiting in
a host key sequence. Pending shortcuts are cleared when the old round ends.
`Clear` and `Replace { text, cursor }` require
the draft version from the time of the request. A replacement cursor is a
zero-based UTF-8 byte offset into the new text. A concurrent submission or a
later round makes the request stale. A restart opens a new editor round with
the existing Bash prompt, including any continuation prompt already expanded. It emits
`InputRestarted` and skips command dispatch.

## Optional shell snapshots for hosts

Enable the non-default `brushx-interactive/hosted-session` Cargo feature to
capture Shell state or stage changes for the next editor read. Keep the required
input backend features in the same dependency declaration. For example, Blush
also enables `minimal`, `reedline`, and `vt` and constructs its session handle with:

```rust
use brushx_interactive::session::{InputRoundVariables, SessionExtensions};

let extensions = SessionExtensions::with_input_round_snapshots(InputRoundVariables::Scalars);
```

Select `InputRoundVariables::None` for hosts that only need the session facts
and parser options. `Scalars` captures visible string variables and their
export flags at the boundary. The shell lock is held during capture and released
before host callbacks. `round_snapshot()` returns the latest snapshot, including
while its submitted command runs. The snapshot's `has_default_primary_prompt`
field tells hosts when to supply a fallback for the shell-initialized PS1.
Assigning PS1, even to the same text, or unsetting it clears the flag. BrushX
samples the field after `PROMPT_COMMAND` and retains it on editor restarts
along with the prepared prompt. Reedline also uses captured command names
and parser options for highlighting and validation. Programmable completion
keeps using the Shell.

`set_input_round_handler` runs after publishing the facts and before the host
configuration is frozen. The callback can stage display defaults with
`set_next_input_display` or a history policy with `set_next_history_write_mode`
for the opening read. Use `update_display` for changes to an active read.
Snapshot capture is a separate opt-in from `with_input_config_snapshots()`,
including when Cargo enables the feature elsewhere in the same build.

## Frame presentation

For a host-rendered Reedline session, pair `InteractiveShell::new_hosted` with
`ReedlineInputBackend::with_host_input`. The host feeds key, paste, and resize
events and owns raw mode and terminal output. Use `watch_editor_frames` for the
current draft, effective prompt and styled display fragments, history search
state, and completion candidates. Display revisions advance independently of
edit revisions and intermediate frames can coalesce. Apply a selected candidate
through the usual versioned `EditAction::SelectCompletion` request.

Use `request_presentation_refresh` for external changes such as a completed
query. The request targets the active round and triggers the `HostRequested`
reason for providers that opt in. It reuses the prepared native Bash prompt.

Register `PromptPresentation` and `HighlightPresentation` in
`SessionContributions` to derive display overrides from editor input. Reedline
captures the raw draft and the visible inline suggestion before layout. It
compares text, cursor, selection, and the suggestion with the previous frame to
produce refresh reasons. Each provider runs on input start and can subscribe to
additional changes. Highlighters also refresh automatically when text, cursor,
or preview changes. Plain repaints reuse the cached provider results.

`PromptContext` contains the native prompt already prepared for the Bash read.
Refreshing a prompt within a read reuses that native prompt. Backends without
frame presentation call prompt providers at input start. Providers are evaluated
outside the shell and editor locks. The round snapshot also captures the last
interactive command's foreground duration and the count of active or stopped
shell jobs.

`HighlightContext` contains semantic draft spans and, when a suggestion is
visible, its replacement range and semantic spans for the prospective text.
Request `with_ast` to also receive parse status and an AST for complete inputs.
`HighlightOverride` uses `StylePatch` for field-wise overrides. The renderer
clips preview styles to the inserted fragment and applies them over the history
suggestion palette. A failing callback leaves the base styles in place.

## Runtime builtin registration

Use `Shell::builtins_mut().register_host_commands` to install a group of
ordinary builtins. Existing builtin names are conflicts. A group is replaced
or revoked through its ownership token. Same-name updates retain the builtin's
enabled state. A replacement introduced through a different registration is
protected from a stale revocation.

A callback receives the expanded operands and the actual invocation's
`ExecutionContext`. Use its I/O methods for redirections and pipelines.
Changes through `context.shell` and `context.state_mut` have the same scope as
any builtin, including execution in a subshell or pipeline stage. Use the
provided context to access the shell while a command is executing.

Return `HostCommandOutcome::Completed` with the work's exit result. A callback
can await work before returning that result. `HostCommandOutcome::Queued`
returns zero for the enqueue operation. The eventual work result belongs to
the host.

## Backend capabilities

Inspect `InputBackend::extension_capabilities` for the active backend.

| Feature | Reedline | VT and Basic | Minimal |
| --- | --- | --- | --- |
| Session events and submission dispatcher | Yes | Yes | Yes |
| Prompt providers at the read boundary | Left, right, continuation | Left, continuation | Left, continuation on a terminal |
| Restore a submitted draft | Yes | When reading from a terminal | |
| Live prompt, display updates and repaint | Yes | | |
| Edit snapshots and versioned actions | Yes | | |
| Explicit raw submit and host keys | Yes | | |
| Host key sequences and native edit actions | Yes | | |
| Host styles and completion transforms | Yes, style requires color | | |
| Restart an active editor round | Yes | | |

The live editor does not expose input-area screen coordinates. In byte-oriented
Readline mode, the adapter omits the selection and reports the cursor in the
decoded draft. The runtime builtin API belongs to `brushx-core` and works
independently of the input backend.
