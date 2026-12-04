use std::io::Write;

use brushx_core::env::{EnvironmentLookup, EnvironmentScope};
use brushx_core::jobs::{WaitFor, WaitOutcome};
use brushx_core::{
    ExecutionContext, ExecutionExitCode, ExecutionResult, Shell, builtins, variables,
};
use brushx_parser::word::Parameter;

/// Wait for jobs to terminate.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct WaitCommand {
    /// Wait for a job to terminate, even if it stops.
    #[arg(short = 'f')]
    wait_for_terminate: bool,

    /// Wait for any one job to complete.
    #[arg(short = 'n')]
    wait_for_next: bool,

    /// Name of the variable to receive the completed job's identifier.
    #[arg(short = 'p', value_name = "VAR_NAME")]
    result_variable: Option<String>,

    /// Process IDs or job specs to wait for.
    #[arg(positional, stop_flags)]
    ids: Vec<String>,
}

brushx_winnow_args_adapter::impl_parse_args!(WaitCommand);

impl<SE: brushx_core::ShellExtensions> builtins::Builtin<SE> for WaitCommand {
    type Error = brushx_core::Error;

    async fn execute(
        self,
        mut context: ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        let variable = match self.result_variable.as_deref() {
            Some(name) => match WaitVariable::prepare(context.shell, name) {
                Ok(variable) => Some(variable),
                Err(error) => {
                    match error.kind() {
                        brushx_core::ErrorKind::ReadonlyVariable => {
                            writeln!(
                                context.stderr(),
                                "wait: {name}: cannot unset: readonly variable"
                            )?;
                        }
                        brushx_core::ErrorKind::InvalidVariableName(_) => {
                            writeln!(context.stderr(), "wait: {error}")?;
                        }
                        _ => writeln!(context.stderr(), "wait: {name}: {error}")?,
                    }
                    return Ok(ExecutionResult::general_error());
                }
            },
            None => None,
        };

        if self.wait_for_next {
            let mut candidates = Vec::with_capacity(self.ids.len());
            for operand in &self.ids {
                if let Ok(id) = resolve_operand(&mut context, operand)? {
                    candidates.push(id);
                }
            }
            if candidates.is_empty() && !self.ids.is_empty() {
                return Ok(ExecutionExitCode::NotFound.into());
            }
            self.wait(&mut context, variable.as_ref(), WaitFor::Next(&candidates))
                .await
        } else if self.ids.is_empty() {
            self.wait(&mut context, variable.as_ref(), WaitFor::All)
                .await
        } else {
            let mut result = ExecutionResult::success();
            for operand in &self.ids {
                match resolve_operand(&mut context, operand)? {
                    Ok(id) => {
                        let outcome = context
                            .shell
                            .wait_for_jobs(
                                WaitFor::One(id),
                                self.wait_for_terminate,
                                &context.params,
                            )
                            .await?;
                        if let WaitOutcome::Interrupted(result) = outcome {
                            return Ok(result);
                        }
                        result = apply_outcome(&mut context, variable.as_ref(), outcome).await?;
                    }
                    Err(status) => result = status.into(),
                }
            }
            Ok(result)
        }
    }
}

impl WaitCommand {
    async fn wait(
        &self,
        context: &mut ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        variable: Option<&WaitVariable>,
        target: WaitFor<'_>,
    ) -> Result<ExecutionResult, brushx_core::Error> {
        let outcome = context
            .shell
            .wait_for_jobs(target, self.wait_for_terminate, &context.params)
            .await?;
        apply_outcome(context, variable, outcome).await
    }
}

fn resolve_operand(
    context: &mut ExecutionContext<'_, impl brushx_core::ShellExtensions>,
    operand: &str,
) -> Result<Result<u64, ExecutionExitCode>, brushx_core::Error> {
    if operand.starts_with('%') {
        if let Some(id) = context.shell.wait_job_id(operand) {
            return Ok(Ok(id));
        }
        writeln!(context.stderr(), "wait: {operand}: no such job")?;
    } else if let Ok(id) = operand.parse::<u64>() {
        if context.shell.knows_wait_id(id) {
            return Ok(Ok(id));
        }
        writeln!(
            context.stderr(),
            "wait: pid {operand} is not a child of this shell"
        )?;
    } else {
        writeln!(
            context.stderr(),
            "wait: `{operand}': not a pid or valid job spec"
        )?;
        return Ok(Err(ExecutionExitCode::GeneralError));
    }
    Ok(Err(ExecutionExitCode::NotFound))
}

async fn apply_outcome(
    context: &mut ExecutionContext<'_, impl brushx_core::ShellExtensions>,
    variable: Option<&WaitVariable>,
    outcome: WaitOutcome,
) -> Result<ExecutionResult, brushx_core::Error> {
    match outcome {
        WaitOutcome::Returned(id, status) => {
            if let Some((variable, id)) = variable.zip(id)
                && let Err(error) = variable.assign(context, id).await
            {
                writeln!(context.stderr(), "wait: {}: {error}", variable.name)?;
            }
            Ok(status.into())
        }
        WaitOutcome::Interrupted(result) => Ok(result),
        _ => Ok(ExecutionExitCode::NotFound.into()),
    }
}

struct WaitVariable {
    name: String,
    index: Option<String>,
}

impl WaitVariable {
    fn prepare(
        shell: &mut Shell<impl brushx_core::ShellExtensions>,
        operand: &str,
    ) -> Result<Self, brushx_core::Error> {
        let (name, index) =
            match brushx_parser::word::parse_parameter(operand, &shell.parser_options()) {
                Ok(Parameter::Named(name)) => (name, None),
                Ok(Parameter::NamedWithIndex { name, index }) => (name, Some(index)),
                _ => {
                    return Err(
                        brushx_core::ErrorKind::InvalidVariableName(operand.to_owned()).into(),
                    );
                }
            };
        // An array subscript is evaluated only when there is an identifier to assign.
        if index.is_none() {
            shell.env_mut().unset(&name)?;
        }
        Ok(Self { name, index })
    }

    async fn assign(
        &self,
        context: &mut ExecutionContext<'_, impl brushx_core::ShellExtensions>,
        id: u64,
    ) -> Result<(), brushx_core::Error> {
        let shell = &mut *context.shell;
        if let Some(index) = &self.index {
            let index = if shell
                .env()
                .get(&self.name)
                .is_some_and(|(_, var)| var.value().is_associative_array())
            {
                shell.basic_expand_string(&context.params, index).await?
            } else {
                let expression = brushx_parser::arithmetic::parse(index)?;
                shell.eval_arithmetic(&expression)?.to_string()
            };
            shell.env_mut().update_or_add_array_element(
                self.name.as_str(),
                index,
                id.to_string(),
                |_| Ok(()),
                EnvironmentLookup::Anywhere,
                EnvironmentScope::Global,
            )
        } else {
            shell.env_mut().update_or_add(
                self.name.as_str(),
                variables::ShellValueLiteral::Scalar(id.to_string()),
                |_| Ok(()),
                EnvironmentLookup::Anywhere,
                EnvironmentScope::Global,
            )
        }
    }
}
