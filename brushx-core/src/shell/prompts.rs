//! Prompt handling for shell instances.

use std::borrow::Cow;

use crate::{Shell, ShellVariable, error, expansion, extensions, prompt};

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Returns the default prompt string for the shell.
    const fn default_prompt(&self) -> &'static str {
        if self.options.sh_mode {
            "$ "
        } else {
            "brushx$ "
        }
    }

    /// Composes the shell's post-input, pre-command prompt, applying all appropriate expansions.
    pub async fn compose_precmd_prompt(&mut self) -> Result<String, error::Error> {
        self.expand_prompt_var("PS0", "", &self.default_exec_params())
            .await
    }

    /// Composes the shell's prompt, applying all appropriate expansions.
    pub async fn compose_prompt(&mut self) -> Result<String, error::Error> {
        self.compose_primary_prompt(false)
            .await
            .map(|(text, _)| text)
    }

    /// Returns whether PS1 still carries the shell-initialized prompt.
    ///
    /// Assigning PS1, even to the same value, or unsetting it clears this flag.
    #[must_use]
    pub fn has_default_primary_prompt(&self) -> bool {
        self.env_var("PS1")
            .and_then(ShellVariable::default_prompt_display)
            .is_some()
    }

    /// Replaces the shell-initialized PS1. An explicitly configured or unset PS1 is left alone.
    ///
    /// The optional display specification is expanded in place of the plain specification
    /// when the interactive front end draws the default prompt.
    pub fn set_default_primary_prompt(
        &mut self,
        spec: &str,
        display: Option<&'static str>,
    ) -> Result<(), error::Error> {
        if self.has_default_primary_prompt() {
            self.set_env_global("PS1", ShellVariable::default_primary_prompt(spec, display))?;
        }
        Ok(())
    }

    /// Composes the primary prompt for display. The second value indicates that
    /// the default's display specification was used in place of PS1.
    pub async fn compose_primary_prompt_for_display(
        &mut self,
    ) -> Result<(String, bool), error::Error> {
        self.compose_primary_prompt(true).await
    }

    async fn compose_primary_prompt(
        &mut self,
        for_display: bool,
    ) -> Result<(String, bool), error::Error> {
        let params = self.default_exec_params();
        if self.at_windows_virtual_root()
            && let Some(spec) = self.options().windows_virtual_root_prompt.clone()
        {
            // An explicit, even empty, override takes precedence over PS1.
            return Ok((self.expand_prompt_spec(&spec, &params).await?, false));
        }
        if for_display
            && let Some(display) = self
                .env_var("PS1")
                .and_then(ShellVariable::default_prompt_display)
            && !display.is_empty()
        {
            return Ok((self.expand_prompt_spec(display, &params).await?, true));
        }
        Ok((
            self.expand_prompt_var("PS1", self.default_prompt(), &params)
                .await?,
            false,
        ))
    }

    /// Composes the shell's alternate-side prompt, applying all appropriate expansions.
    pub async fn compose_alt_side_prompt(&mut self) -> Result<String, error::Error> {
        // This is a brushx extension.
        self.expand_prompt_var("BRUSHX_PS_ALT", "", &self.default_exec_params())
            .await
    }

    /// Composes the shell's continuation prompt.
    pub async fn compose_continuation_prompt(&mut self) -> Result<String, error::Error> {
        self.expand_prompt_var("PS2", "> ", &self.default_exec_params())
            .await
    }

    pub(super) async fn expand_prompt_var(
        &mut self,
        var_name: &str,
        default: &str,
        params: &crate::interp::ExecutionParameters,
    ) -> Result<String, error::Error> {
        //
        // TODO(prompt): bash appears to do this in a subshell; we need to investigate
        // if that's required.
        //

        // Own the spec because expanding it requires a mutable shell.
        let spec = self.parameter_or_default(var_name, default).into_owned();
        self.expand_prompt_spec(&spec, params).await
    }

    async fn expand_prompt_spec(
        &mut self,
        spec: &str,
        params: &crate::interp::ExecutionParameters,
    ) -> Result<String, error::Error> {
        if spec.is_empty() {
            return Ok(String::new());
        }
        let saved_status = self.save_command_status();
        let hook_params;
        let params = if self.at_windows_virtual_root() {
            hook_params = params.clone().for_prompt_hook();
            &hook_params
        } else {
            params
        };
        let result =
            prompt::expand_prompt(self, params, spec, &expansion::ExpanderOptions::default()).await;

        self.restore_command_status(saved_status);

        // Strip out special characters that readline would typically drop:
        // \001 and \002 (start and end of non-printing sequences).
        let mut expanded = result?;
        expanded.retain(|c| c != '\x01' && c != '\x02');

        Ok(expanded)
    }

    fn parameter_or_default<'a>(&'a self, name: &str, default: &'a str) -> Cow<'a, str> {
        self.env_str(name).unwrap_or_else(|| default.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[allow(clippy::panic_in_result_fn, reason = "assertions in a fallible test")]
    async fn default_prompt_provenance_follows_ps1_assignment() -> Result<(), error::Error> {
        let mut shell = Shell::builder()
            .interactive(true)
            .do_not_inherit_env(true)
            .profile(crate::ProfileLoadBehavior::Skip)
            .rc(crate::RcLoadBehavior::Skip)
            .build()
            .await?;
        assert!(shell.has_default_primary_prompt());

        shell.set_default_primary_prompt("native> ", Some("styled> "))?;
        assert!(shell.has_default_primary_prompt());

        let parameters = shell.default_exec_params();
        let result = shell
            .run_string(
                "PS1=$PS1".to_owned(),
                &crate::SourceInfo::default(),
                &parameters,
            )
            .await?;
        assert!(result.is_success());
        assert_eq!(shell.env_str("PS1").as_deref(), Some("native> "));
        assert!(!shell.has_default_primary_prompt());

        shell.set_default_primary_prompt("other> ", None)?;
        assert_eq!(shell.env_str("PS1").as_deref(), Some("native> "));

        shell.set_env_global(
            "PS1",
            ShellVariable::default_primary_prompt("native> ", None),
        )?;
        assert!(shell.has_default_primary_prompt());
        shell.env_mut().unset("PS1")?;
        assert!(!shell.has_default_primary_prompt());
        shell.set_default_primary_prompt("other> ", None)?;
        assert!(shell.env_var("PS1").is_none());
        Ok(())
    }
}
