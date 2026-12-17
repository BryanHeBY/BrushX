//! Immutable shell facts published once per hosted input round.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use brushx_core::{Shell, ShellExtensions, ShellValue};

use super::SessionSnapshot;
#[cfg(reedline_backend)]
use crate::highlighting::RoundSyntax;

#[derive(Debug, PartialEq, Eq)]
struct Variable {
    value: Arc<str>,
    exported: bool,
}

/// Which shell variables to capture at the start of a hosted input round.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum InputRoundVariables {
    /// Capture shell facts and parser settings without enumerating variables.
    #[default]
    None,
    /// Capture all visible scalar strings and their export flags.
    Scalars,
}

pub(super) struct RoundState {
    pub(super) variables: InputRoundVariables,
    pub(super) snapshot: Mutex<Option<Arc<InputRoundSnapshot>>>,
    pub(super) handler: Mutex<Option<InputRoundHandler>>,
    pub(super) last_command_duration: Mutex<Option<Duration>>,
}

impl RoundState {
    pub(super) fn new(variables: InputRoundVariables) -> Self {
        Self {
            variables,
            snapshot: Mutex::default(),
            handler: Mutex::default(),
            last_command_duration: Mutex::default(),
        }
    }
}

/// Shell facts pinned to one input round and retained while its command executes.
#[non_exhaustive]
pub struct InputRoundSnapshot {
    /// Monotonically increasing round number within this session.
    pub round: u64,
    /// State captured after the shell prepared this round's prompt.
    pub session: SessionSnapshot,
    /// Whether PS1 carried the shell-initialized prompt when this read was prepared.
    /// A restart reuses the prepared prompt and its provenance.
    pub has_default_primary_prompt: bool,
    /// Time until the most recent interactive command returned foreground control.
    pub last_command_duration: Option<Duration>,
    /// Number of active or stopped shell jobs when this round was captured.
    pub job_count: usize,
    variables: Option<Arc<HashMap<Arc<str>, Variable>>>,
    parser: brushx_parser::ParserOptions,
    #[cfg(reedline_backend)]
    pub(crate) syntax: Option<Arc<RoundSyntax>>,
}

/// A host callback invoked after publishing the shell facts and before freezing
/// the round's presentation configuration. Called without a shell lock.
pub type InputRoundHandler = Arc<dyn Fn(&InputRoundSnapshot) + Send + Sync>;

impl InputRoundSnapshot {
    fn capture(
        shell: &Shell<impl ShellExtensions>,
        previous: Option<&Self>,
    ) -> Arc<HashMap<Arc<str>, Variable>> {
        let entries = shell
            .env()
            .iter()
            .filter_map(|(name, var)| {
                let ShellValue::String(value) = var.value() else {
                    // A dynamic read can have effects, for example advancing RANDOM.
                    return None;
                };
                Some((name, value, var.is_exported()))
            })
            .collect::<Vec<_>>();

        let previous = previous.and_then(|previous| previous.variables.as_ref());
        if let Some(previous) = previous
            && entries.len() == previous.len()
            && entries.iter().all(|&(name, value, exported)| {
                previous
                    .get(name.as_str())
                    .is_some_and(|old| old.value.as_ref() == value && old.exported == exported)
            })
        {
            return previous.clone();
        }
        Arc::new(
            entries
                .into_iter()
                .map(|(name, value, exported)| {
                    let existing = previous.and_then(|old| old.get_key_value(name.as_str()));
                    let key =
                        existing.map_or_else(|| Arc::from(name.as_str()), |(key, _)| key.clone());
                    let value = existing
                        .filter(|(_, old)| old.value.as_ref() == value)
                        .map_or_else(|| Arc::from(value.as_str()), |(_, old)| old.value.clone());
                    (key, Variable { value, exported })
                })
                .collect(),
        )
    }

    pub(crate) fn new(
        round: u64,
        session: SessionSnapshot,
        shell: &Shell<impl ShellExtensions>,
        last_command_duration: Option<Duration>,
        variables: InputRoundVariables,
        previous: Option<&Self>,
    ) -> Self {
        Self {
            round,
            session,
            has_default_primary_prompt: shell.has_default_primary_prompt(),
            last_command_duration,
            job_count: shell
                .jobs()
                .jobs
                .iter()
                .filter(|job| !matches!(job.state, brushx_core::jobs::JobState::Done))
                .count(),
            variables: match variables {
                InputRoundVariables::None => None,
                InputRoundVariables::Scalars => Some(Self::capture(shell, previous)),
            },
            parser: shell.parser_options(),
            #[cfg(reedline_backend)]
            syntax: RoundSyntax::capture(shell, previous.and_then(|round| round.syntax.as_ref())),
        }
    }

    pub(crate) fn next(&self) -> Self {
        Self {
            round: self.round + 1,
            session: self.session.clone(),
            has_default_primary_prompt: self.has_default_primary_prompt,
            last_command_duration: self.last_command_duration,
            job_count: self.job_count,
            variables: self.variables.clone(),
            parser: self.parser.clone(),
            #[cfg(reedline_backend)]
            syntax: self.syntax.clone(),
        }
    }

    /// Parses text with the options frozen for this input round.
    pub fn parse_input_unit(
        &self,
        text: &str,
    ) -> Option<Result<brushx_parser::ast::Program, brushx_parser::ParseError>> {
        Shell::parse_input_unit_with_options(text, &self.parser)
    }

    /// Returns a captured scalar variable. Dynamic variables and arrays are omitted.
    #[must_use]
    pub fn env(&self, name: &str) -> Option<&str> {
        self.variables
            .as_ref()?
            .get(name)
            .map(|variable| variable.value.as_ref())
    }

    /// Iterates over the exported scalar variables in this round.
    pub fn exported_env(&self) -> impl Iterator<Item = (&str, &str)> {
        self.variables
            .iter()
            .flat_map(|variables| variables.iter())
            .filter(|(_, var)| var.exported)
            .map(|(name, var)| (name.as_ref(), var.value.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionExtensions;

    #[tokio::test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    async fn unchanged_scalar_variables_are_shared_across_rounds() -> Result<(), brushx_core::Error>
    {
        let mut shell = Shell::builder().build().await?;
        let extensions =
            SessionExtensions::with_input_round_snapshots(InputRoundVariables::Scalars);
        shell.set_env_global(
            "ROUND_VAR",
            brushx_core::ShellVariable::new(ShellValue::String("first".into())),
        )?;
        let facts = extensions.snapshot(&shell);
        let snapshot = extensions.prepare_input_round(&shell, &facts).unwrap();
        let unchanged = InputRoundSnapshot::capture(&shell, Some(&snapshot));
        assert!(Arc::ptr_eq(
            snapshot.variables.as_ref().unwrap(),
            &unchanged
        ));

        shell.set_env_global(
            "ROUND_VAR",
            brushx_core::ShellVariable::new(ShellValue::String("second".into())),
        )?;
        let changed = InputRoundSnapshot::capture(&shell, Some(&snapshot));
        assert_eq!(snapshot.env("ROUND_VAR"), Some("first"));
        assert_eq!(
            changed.get("ROUND_VAR").map(|var| var.value.as_ref()),
            Some("second")
        );
        assert!(snapshot.env("RANDOM").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn capturing_shell_facts_and_scalars_requires_session_opt_in() {
        let mut shell = Shell::builder().build().await.unwrap();
        shell
            .set_env_global(
                "ROUND_VAR",
                brushx_core::ShellVariable::new(ShellValue::String("value".into())),
            )
            .unwrap();
        let config_only = SessionExtensions::with_input_config_snapshots();
        let facts = config_only.snapshot(&shell);
        assert!(config_only.prepare_input_round(&shell, &facts).is_none());

        let shell_facts = SessionExtensions::with_input_round_snapshots(InputRoundVariables::None);
        let snapshot = shell_facts.prepare_input_round(&shell, &facts).unwrap();
        assert_eq!(snapshot.env("ROUND_VAR"), None);
        assert_eq!(snapshot.exported_env().count(), 0);
        assert!(snapshot.parse_input_unit("if true; then").is_none());
    }

    #[cfg(reedline_backend)]
    #[tokio::test(flavor = "multi_thread")]
    #[allow(
        clippy::panic_in_result_fn,
        reason = "assertions in a hosted editor test"
    )]
    async fn restarted_input_keeps_the_prepared_prompt_provenance() -> Result<(), crate::ShellError>
    {
        use crate::session::{EditRequest, RestartDraft, UpdateStatus};
        use crate::{InputBackend, InteractiveOptions, InteractiveShell, ReedlineInputBackend};
        use brushx_core::{ProfileLoadBehavior, RcLoadBehavior, ShellVariable};
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        use std::io::Error;
        use std::time::Instant;

        let mut shell = Shell::builder()
            .interactive(true)
            .do_not_inherit_env(true)
            .profile(ProfileLoadBehavior::Skip)
            .rc(RcLoadBehavior::Skip)
            .var("HISTFILE", ShellVariable::new(""))
            .var(
                "PROMPT_COMMAND",
                ShellVariable::new(
                    "PROMPT_ROUND=$((PROMPT_ROUND + 1)); if ((PROMPT_ROUND == 2)); then PS1='hook> '; fi",
                ),
            )
            .build()
            .await?;
        shell.set_default_primary_prompt("native> ", None)?;
        let shell = Arc::new(tokio::sync::Mutex::new(shell));
        let handler_shell = shell.clone();
        let extensions =
            SessionExtensions::with_input_round_snapshots(InputRoundVariables::Scalars);
        let handler = extensions.clone();
        let frames = extensions.watch_editor_frames();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut restart = None;
        let mut input = ReedlineInputBackend::new(&crate::UIOptions::default(), &shell)?
            .with_host_input((80, 24), move |_| {
                if Instant::now() > deadline {
                    return Err(Error::other("hosted editor test timed out"));
                }
                let snapshot = handler
                    .round_snapshot()
                    .ok_or_else(|| Error::other("missing input round snapshot"))?;
                let (default, round, prompt) = match snapshot.round {
                    1 | 2 => (true, "1", "native> "),
                    3 => (false, "2", "hook> "),
                    _ => return Err(Error::other("unexpected input round")),
                };
                assert_eq!(snapshot.has_default_primary_prompt, default);
                assert_eq!(snapshot.env("PROMPT_ROUND"), Some(round));
                assert_eq!(snapshot.session.original_prompt.as_deref(), Some(prompt));
                match snapshot.round {
                    1 if restart.is_some() => Ok(None),
                    1 => {
                        // The live Shell can diverge from the prompt already prepared for this read.
                        handler_shell
                            .try_lock()
                            .map_err(Error::other)?
                            .set_env_global("PS1", ShellVariable::new("updated> "))
                            .map_err(Error::other)?;
                        let round = handler
                            .input_round()
                            .ok_or_else(|| Error::other("missing editor round ID"))?;
                        let EditRequest::Queued(pending) =
                            handler.request_input_restart(round, RestartDraft::Keep)
                        else {
                            return Err(Error::other("restart was not queued"));
                        };
                        restart = Some(pending);
                        Ok(None)
                    }
                    2 => {
                        assert_eq!(
                            restart.as_mut().and_then(|reply| reply.try_recv().ok()),
                            Some(UpdateStatus::Applied)
                        );
                        let frame = frames
                            .borrow()
                            .clone()
                            .ok_or_else(|| Error::other("missing editor frame"))?;
                        assert_eq!(frame.edit.text, "draft_ran=1");
                        assert_eq!(frame.edit.cursor, 4);
                        Ok(Some(Event::Key(KeyEvent::new(
                            KeyCode::Enter,
                            KeyModifiers::NONE,
                        ))))
                    }
                    _ => Ok(Some(Event::Key(KeyEvent::new(
                        KeyCode::Char('d'),
                        KeyModifiers::CONTROL,
                    )))),
                }
            });
        input.set_read_buffer("draft_ran=1".to_owned(), 4);
        InteractiveShell::new_hosted(&shell, &mut input, &InteractiveOptions::default())?
            .with_extensions(extensions)
            .run_interactively()
            .await?;
        assert_eq!(
            shell.lock().await.env_str("draft_ran").as_deref(),
            Some("1")
        );
        Ok(())
    }
}
