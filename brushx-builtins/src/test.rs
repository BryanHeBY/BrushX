use std::io::Write;

use brushx_core::{
    ErrorKind, ExecutionExitCode, ExecutionParameters, ExecutionResult, Shell, builtins, tests,
};

/// Evaluate test expression.
#[derive(winnow_args::Args)]
#[arg(
    unknown_flags = "value",
    disable_help_flag,
    disable_version_flag,
    disable_help_subcommand
)]
pub(crate) struct TestCommand {
    #[arg(positional, double_dash = "preserve")]
    args: Vec<String>,
}

brushx_winnow_args_adapter::impl_parse_args!(TestCommand, keep_double_dash = args);

impl<SE: brushx_core::ShellExtensions> builtins::Builtin<SE> for TestCommand {
    type Error = brushx_core::Error;

    async fn execute(
        self,
        context: brushx_core::ExecutionContext<'_, SE>,
    ) -> Result<brushx_core::ExecutionResult, Self::Error> {
        let mut args = self.args.as_slice();

        if context.command_name == "[" {
            match args.last() {
                Some(s) if s == "]" => (),
                None | Some(_) => {
                    writeln!(context.stderr(), "[: missing ']'")?;
                    return Ok(ExecutionExitCode::InvalidUsage.into());
                }
            }

            args = &args[0..args.len() - 1];
        }

        if execute_test(context.shell, &context.params, args)? {
            Ok(ExecutionResult::success())
        } else {
            Ok(ExecutionResult::general_error())
        }
    }
}

fn execute_test(
    shell: &mut Shell<impl brushx_core::ShellExtensions>,
    params: &ExecutionParameters,
    args: &[String],
) -> Result<bool, brushx_core::Error> {
    let test_command =
        brushx_parser::test_command::parse(args).map_err(ErrorKind::TestCommandParseError)?;
    tests::eval_expr(&test_command, shell, params)
}
