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
}
