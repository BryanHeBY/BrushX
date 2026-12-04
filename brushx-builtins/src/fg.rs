use std::io::Write;

use brushx_core::{ExecutionResult, builtins, jobs};

/// Move a specified job to the foreground.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct FgCommand {
    /// Job spec for the job to move to the foreground; if not specified, the current job is moved.
    #[arg(positional)]
    job_spec: Option<String>,
}

brushx_winnow_args_adapter::impl_parse_args!(FgCommand);

impl<SE: brushx_core::ShellExtensions> builtins::Builtin<SE> for FgCommand {
    type Error = brushx_core::Error;

    async fn execute(
        self,
        context: brushx_core::ExecutionContext<'_, SE>,
    ) -> Result<brushx_core::ExecutionResult, Self::Error> {
        let mut stdout = context.stdout();
        let mut stderr = context.stderr();
        let is_interactive = context.shell.options().interactive;
        let job = if let Some(job_spec) = &self.job_spec {
            context.shell.jobs_mut().resolve_job_spec(job_spec)
        } else {
            context.shell.jobs_mut().current_job_mut()
        };
        let Some(job) = job else {
            if let Some(job_spec) = &self.job_spec {
                writeln!(
                    stderr,
                    "{}: {}: no such job",
                    context.command_name, job_spec
                )?;
            } else {
                writeln!(stderr, "{}: no current job", context.command_name)?;
            }
            return Ok(ExecutionResult::general_error());
        };

        let managed = job.managed_control();
        let waited = async {
            job.move_to_foreground_with_host(context.params.host_owns_terminal())?;
            writeln!(stdout, "{}", job.command_line)?;
            job.wait_foreground(&context.params).await
        }
        .await;
        let restored = if let Some(managed) = managed {
            managed.set_foreground(false)
        } else if is_interactive {
            context.params.restore_terminal_foreground()
        } else {
            Ok(())
        };
        let result = waited?;
        restored?;

        if matches!(job.state, jobs::JobState::Stopped) {
            // The carriage return overwrites the terminal's ^Z echo.
            writeln!(stderr, "\r{job}")?;
        }
        Ok(result)
    }
}
