use brushx_core::builtins;

/// Evaluate the provided script in the current shell environment.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct DotCommand {
    /// Search this path instead of PATH.
    #[arg(short = 'p', value_name = "PATH")]
    search_path: Option<String>,

    /// Path to the script to evaluate.
    #[arg(positional, double_dash = "automatic", stop_flags)]
    script_path: String,

    /// Any arguments to be passed as positional parameters to the script.
    #[arg(positional, allow_negative_numbers)]
    script_args: Vec<String>,
}

brushx_winnow_args_adapter::impl_parse_args!(DotCommand);

impl<SE: brushx_core::ShellExtensions> builtins::Builtin<SE> for DotCommand {
    type Error = brushx_core::Error;

    async fn execute(
        self,
        context: brushx_core::ExecutionContext<'_, SE>,
    ) -> Result<brushx_core::ExecutionResult, Self::Error> {
        // TODO(dot): Handle trap inheritance.
        context
            .shell
            .source_script_by_name(
                &self.script_path,
                self.search_path.as_deref(),
                self.script_args.iter(),
                &context.params,
            )
            .await
    }
}
