use std::io::Write as _;

use brushx_core::{ExecutionControlFlow, ExecutionResult, builtins};

/// Exit the shell.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct ExitCommand {
    /// The exit code to return.
    #[arg(positional, allow_negative_numbers)]
    code: Option<i64>,

    #[arg(skip)]
    logout_usage_error: Option<builtins::UsageError>,
}

brushx_winnow_args_adapter::impl_parse_args!(
    ExitCommand,
    parse = |invocation: builtins::Invocation<'_>| {
        let logout = invocation.name() == "logout";
        match brushx_winnow_args_adapter::__private::parse::<ExitCommand>(invocation) {
            Err(error) if logout => Ok(ExitCommand {
                code: None,
                logout_usage_error: Some(error),
            }),
            result => result,
        }
    }
);

impl<SE: brushx_core::ShellExtensions> builtins::Builtin<SE> for ExitCommand {
    type Error = brushx_core::Error;

    async fn execute(
        self,
        context: brushx_core::ExecutionContext<'_, SE>,
    ) -> Result<brushx_core::ExecutionResult, Self::Error> {
        if context.command_name == "logout" && !context.shell.options().login_shell {
            writeln!(context.stderr(), "logout: not login shell: use `exit'")?;
            return Ok(ExecutionResult::general_error());
        }
        if let Some(error) = self.logout_usage_error {
            if error.is_help() {
                writeln!(context.stdout(), "{error}")?;
            } else {
                writeln!(context.stderr(), "{error}")?;
            }
            return Ok(brushx_core::ExecutionExitCode::InvalidUsage.into());
        }
        #[expect(clippy::cast_sign_loss)]
        let code_8bit = if let Some(code_32bit) = &self.code {
            (code_32bit & 0xFF) as u8
        } else {
            context.shell.last_exit_status()
        };

        let status = context.shell.run_login_logout(code_8bit).await;
        let mut result = ExecutionResult::new(status);
        result.next_control_flow = ExecutionControlFlow::ExitShell;

        Ok(result)
    }
}
