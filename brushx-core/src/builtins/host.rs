//! Runtime registrations for host commands.

use std::sync::Arc;

use super::{BoxFuture, Builtin, ContentOptions, ContentType, Invocation, ParseArgs, UsageError};
use crate::{CommandArg, Error, ExecutionContext, ExecutionResult, ShellExtensions};

/// A runtime builtin's callback. Arguments follow the command name and are
/// already expanded. Use the context for I/O and shell-local state.
pub type HostCommand<SE> = Arc<
    dyn for<'a> Fn(
            ExecutionContext<'a, SE>,
            Vec<CommandArg>,
        ) -> BoxFuture<'a, Result<HostCommandOutcome, Error>>
        + Send
        + Sync,
>;

/// Result of invoking a host command.
#[non_exhaustive]
pub enum HostCommandOutcome {
    /// The command completed and its result is available to BrushX.
    Completed(ExecutionResult),
    /// The host accepted a request for later work. The builtin returns status
    /// zero for successful enqueueing. To report the work's actual result,
    /// await it in the callback and return `Completed` instead.
    Queued,
}

/// One named runtime builtin in a host registration.
pub struct HostCommandEntry<SE: ShellExtensions> {
    /// Command name used by BrushX.
    pub name: String,
    /// Implementation for this registration.
    pub execute: HostCommand<SE>,
}

/// Ownership token for a group of runtime builtins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HostCommandRegistration(pub(super) u64);

/// A conflicting or invalid runtime builtin registration.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum HostCommandRegistrationError {
    /// One name was proposed more than once or is already registered.
    #[error("builtin already registered: {0}")]
    Conflict(String),
    /// The name is empty or contains a NUL.
    #[error("invalid builtin name: {0:?}")]
    InvalidName(String),
    /// The group is not owned by this registry.
    #[error("unknown host command registration")]
    UnknownRegistration,
}

pub(super) struct RegisteredHostCommand<SE: ShellExtensions> {
    pub(super) owner: HostCommandRegistration,
    pub(super) execute: HostCommand<SE>,
}

pub(super) struct HostBuiltin(Vec<CommandArg>);

impl ParseArgs for HostBuiltin {
    fn content(
        name: &str,
        _content_type: ContentType,
        _options: &ContentOptions,
    ) -> Result<String, Error> {
        Ok(format!("{name}: host command\n"))
    }

    fn parse(invocation: Invocation<'_>) -> Result<Self, UsageError> {
        Ok(Self(invocation.into_args()))
    }
}

impl<SE: ShellExtensions> Builtin<SE> for HostBuiltin {
    type Error = Error;

    async fn execute(self, context: ExecutionContext<'_, SE>) -> Result<ExecutionResult, Error> {
        let callback = context
            .shell
            .builtins()
            .get(&context.command_name)
            .and_then(|registration| registration.host.as_ref())
            .map(|entry| entry.execute.clone())
            .ok_or_else(|| std::io::Error::other("host command registration disappeared"))?;
        Ok(match callback(context, self.0).await? {
            HostCommandOutcome::Completed(result) => result,
            HostCommandOutcome::Queued => ExecutionResult::success(),
        })
    }
}
