//! Shared command-line parsing and startup policy for shell executables and hosts.

use std::{
    ffi::{OsStr, OsString},
    io::Write,
    path::Path,
};

use brushx_core::{
    ExecutionResult, ProfileLoadBehavior, RcLoadBehavior, Shell, ShellExtensions, error::Error,
    namedoptions::options as named_options, options::RuntimeOptions,
};

use crate::{
    args::{CommandLineArgs, StartupOption},
    entry::argv,
};

/// Invoking a shell reads commands from exactly one of these sources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandSource<'a> {
    /// A command supplied by -c.
    CommandString(&'a str),
    /// A native script operand. Run it with [`Shell::run_invoked_script`] for PATH lookup.
    Script(&'a Path),
    /// Standard input, which can be interactive or redirected.
    Stdin,
}

/// A rendered invocation diagnostic or a successful request for help or version output.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct InvocationError {
    pub(crate) message: String,
    pub(crate) exit_code: u8,
}

impl InvocationError {
    /// Creates a diagnostic. Use status zero for information such as help.
    pub fn new(message: impl Into<String>, exit_code: u8) -> Self {
        Self {
            message: message.into(),
            exit_code,
        }
    }

    /// The status to return. Status zero messages are written to standard output.
    pub const fn exit_code(&self) -> u8 {
        self.exit_code
    }
}

/// Parsed shell invocation shared by the BrushX executable and embedding hosts.
#[derive(Clone)]
pub struct ShellInvocation {
    executable: Option<OsString>,
    args: CommandLineArgs,
}

impl ShellInvocation {
    /// Parses native invocation arguments, including argv[0].
    pub fn parse<T: Into<OsString>>(
        args: impl IntoIterator<Item = T>,
    ) -> Result<Self, InvocationError> {
        Self::parse_with(args, |_, _| Ok(None))
    }

    /// Parses an invocation, letting the host consume its own long options.
    ///
    /// The callback receives an option word, including any attached value, and
    /// the remaining words. Return the number of additional words to consume,
    /// or `None` to pass the option through to BrushX. The callback only visits
    /// long options in the options region. Operands, including a command string's
    /// arguments and the words following --, are preserved verbatim.
    pub fn parse_with<T: Into<OsString>>(
        args: impl IntoIterator<Item = T>,
        host_option: impl FnMut(&OsStr, &[OsString]) -> Result<Option<usize>, InvocationError>,
    ) -> Result<Self, InvocationError> {
        let mut args = args.into_iter().map(Into::into);
        let executable = args.next();
        let words = argv::normalize_shell_argv(args, host_option)?;
        let args = CommandLineArgs::parse_normalized(&words)?;
        Ok(Self { executable, args })
    }

    /// Returns the invocation's selected input.
    pub fn command_source(&self) -> CommandSource<'_> {
        if let Some(command) = self.args.command.as_deref() {
            CommandSource::CommandString(command)
        } else if self.args.will_read_commands_from_stdin() {
            CommandSource::Stdin
        } else {
            CommandSource::Script(Path::new(&self.args.script_args[0]))
        }
    }

    /// Returns the shell's initial value for dollar zero.
    pub fn shell_name(&self) -> Option<&OsStr> {
        self.args.effective_name(self.executable.as_deref())
    }

    /// Returns the native operands corresponding to the shell's positional parameters.
    pub fn positional_args(&self) -> &[OsString] {
        self.args.positional_args()
    }

    /// Returns whether the invocation is a login shell.
    pub fn is_login(&self) -> bool {
        self.args.is_login(self.executable.as_deref())
    }

    /// Resolves interactivity using the host's input and error terminal capabilities.
    pub const fn is_interactive(&self, stdin_is_terminal: bool, stderr_is_terminal: bool) -> bool {
        self.args
            .is_interactive_with_terminals(stdin_is_terminal, stderr_is_terminal)
    }

    /// Returns whether the invocation selected sh compatibility.
    pub const fn sh_mode(&self) -> bool {
        self.args.sh_mode
    }

    /// Returns the initial POSIX mode for shell construction.
    pub const fn posix_mode(&self) -> bool {
        self.args.posix || self.args.sh_mode
    }

    /// Returns whether the plain reader was requested.
    pub const fn no_editing(&self) -> bool {
        self.args.no_editing
    }

    /// Applies explicit short and named option settings in command-line order.
    /// Pass this to `ShellBuilder::build_with_runtime_options` so the settings
    /// also govern environment import.
    pub fn apply_options(&self, options: &mut RuntimeOptions) {
        self.args.apply_options(options);
    }

    /// Applies runtime settings and writes bare option listings in argument order.
    /// The invocation proceeds to its command source after printing the listings.
    pub fn apply_options_with_listings(
        &self,
        options: &mut RuntimeOptions,
        output: &mut impl Write,
    ) -> std::io::Result<()> {
        self.args.apply_options_with_listings(options, output)
    }

    /// Displays a single bare option listing from the supplied settings, if requested.
    /// Use [`Self::apply_options_with_listings`] for the ordered Bash startup behavior.
    pub fn write_option_listing(
        &self,
        options: &RuntimeOptions,
        output: &mut impl Write,
    ) -> std::io::Result<bool> {
        self.args.write_option_listing(options, output)
    }

    /// Loads the requested shell startup files and history.
    ///
    /// If a file exits the shell, the returned outcome replaces the main command.
    /// Finish that path with [`Shell::on_exit`].
    pub async fn load_startup<SE: ShellExtensions>(
        &self,
        shell: &mut Shell<SE>,
    ) -> Result<Option<ExecutionResult>, Error> {
        self.args.load_startup(shell).await
    }

    pub(crate) fn into_args(self) -> CommandLineArgs {
        self.args
    }
}

impl CommandLineArgs {
    pub(crate) fn is_login(&self, argv0: Option<&OsStr>) -> bool {
        self.login || argv0.is_some_and(|name| name.as_encoded_bytes().starts_with(b"-"))
    }

    pub(crate) fn effective_name<'a>(&'a self, argv0: Option<&'a OsStr>) -> Option<&'a OsStr> {
        let operand = !self.will_read_commands_from_stdin();
        self.script_args
            .first()
            .filter(|_| operand)
            .map(OsString::as_os_str)
            .or(argv0)
            .or_else(|| self.sh_mode.then(|| OsStr::new("sh")))
    }

    pub(crate) fn positional_args(&self) -> &[OsString] {
        let skip = usize::from(!self.will_read_commands_from_stdin());
        self.script_args.get(skip..).unwrap_or_default()
    }

    pub(crate) fn apply_options(&self, options: &mut RuntimeOptions) {
        self.apply_options_in_order(options, |_, _, _| {});
    }

    pub(crate) fn apply_options_with_listings(
        &self,
        options: &mut RuntimeOptions,
        output: &mut impl Write,
    ) -> std::io::Result<()> {
        let mut result = Ok(());
        self.apply_options_in_order(options, |options, kind, replay| {
            if result.is_ok() {
                result =
                    brushx_builtins::write_shell_option_settings(options, kind, replay, output);
            }
        });
        result
    }

    fn apply_options_in_order(
        &self,
        options: &mut RuntimeOptions,
        mut list: impl FnMut(&RuntimeOptions, brushx_core::namedoptions::ShellOptionKind, bool),
    ) {
        for (kind, name, on) in self
            .startup_options
            .iter()
            .filter_map(StartupOption::setting)
        {
            if name == argv::LIST_OPTIONS {
                list(options, kind, !on);
            } else if let Some(definition) = named_options(kind).get(name) {
                definition.set(options, on);
            }
        }
    }

    pub(crate) fn write_option_listing(
        &self,
        options: &RuntimeOptions,
        output: &mut impl Write,
    ) -> std::io::Result<bool> {
        for (kind, name, table) in self
            .startup_options
            .iter()
            .filter_map(StartupOption::setting)
        {
            if name == argv::LIST_OPTIONS {
                brushx_builtins::write_shell_option_settings(options, kind, !table, output)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) async fn load_startup<SE: ShellExtensions>(
        &self,
        shell: &mut Shell<SE>,
    ) -> Result<Option<ExecutionResult>, Error> {
        let profile = if self.no_profile {
            ProfileLoadBehavior::Skip
        } else {
            ProfileLoadBehavior::LoadDefault
        };
        let rc = if self.no_rc {
            RcLoadBehavior::Skip
        } else if let Some(file) = &self.rc_file {
            RcLoadBehavior::LoadCustom(file.clone())
        } else {
            RcLoadBehavior::LoadDefault
        };
        shell.load_config_for_invocation(&profile, &rc).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    fn host_can_handle_config_without_taking_command_operands() -> Result<(), InvocationError> {
        let mut config = None;
        let invocation = ShellInvocation::parse_with(
            [
                "-blush",
                "--config",
                "host.toml",
                "-e",
                "+o",
                "errexit",
                "-c",
                "echo command",
                "custom-argv0",
                "--config",
                "argument",
            ],
            |option, words| {
                if option == "--config" {
                    config = words.first().cloned();
                    Ok(Some(1))
                } else {
                    Ok(None)
                }
            },
        )?;

        assert_eq!(config.as_deref(), Some(OsStr::new("host.toml")));
        assert!(invocation.is_login());
        assert!(!invocation.is_interactive(true, true));
        assert_eq!(
            invocation.command_source(),
            CommandSource::CommandString("echo command")
        );
        assert_eq!(invocation.shell_name(), Some(OsStr::new("custom-argv0")));
        assert_eq!(invocation.positional_args(), ["--config", "argument"]);

        let mut options = RuntimeOptions::default();
        invocation.apply_options(&mut options);
        assert!(!options.exit_on_nonzero_command_exit);
        Ok(())
    }

    #[test]
    fn host_can_report_its_own_successful_help_request() {
        let outcome = ShellInvocation::parse_with(["blush", "--help"], |option, _| {
            assert_eq!(option, "--help");
            Err(InvocationError::new("blush help", 0))
        });
        assert!(
            matches!(outcome, Err(error) if error.exit_code() == 0 && error.to_string() == "blush help")
        );
    }
}
