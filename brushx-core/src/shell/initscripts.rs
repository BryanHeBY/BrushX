//! Init script support for shells.

use std::path::{Path, PathBuf};

use crate::{ExecutionParameters, ExecutionResult, Shell, error, extensions, interp, sys};

/// Behavior for loading profile files.
#[derive(Default)]
pub enum ProfileLoadBehavior {
    /// Load the default profile files.
    #[default]
    LoadDefault,
    /// Skip loading profile files.
    Skip,
}

impl ProfileLoadBehavior {
    /// Returns whether profile loading should be skipped.
    pub const fn skip(&self) -> bool {
        matches!(self, Self::Skip)
    }
}

/// Behavior for loading rc files.
#[derive(Default)]
pub enum RcLoadBehavior {
    /// Load the default rc files.
    #[default]
    LoadDefault,
    /// Load a custom rc file; do not load defaults.
    LoadCustom(PathBuf),
    /// Skip loading rc files.
    Skip,
}

impl RcLoadBehavior {
    /// Returns whether rc loading should be skipped.
    pub const fn skip(&self) -> bool {
        matches!(self, Self::Skip)
    }
}

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Loads and executes standard shell configuration files (i.e., rc and profile), and then
    /// loads the history file (if command history is enabled). History is loaded last since
    /// the configuration files may change `HISTFILE`.
    ///
    /// # Arguments
    ///
    /// * `profile_behavior` - Behavior for loading profile files.
    /// * `rc_behavior` - Behavior for loading rc files.
    pub async fn load_config(
        &mut self,
        profile_behavior: &ProfileLoadBehavior,
        rc_behavior: &RcLoadBehavior,
    ) -> Result<(), error::Error> {
        self.load_config_for_invocation(profile_behavior, rc_behavior)
            .await?;
        Ok(())
    }

    /// Loads startup files and history for a shell invocation.
    ///
    /// A returned result requests termination from within a startup file.
    /// Callers should run exit handling and skip the main command source in that case.
    pub async fn load_config_for_invocation(
        &mut self,
        profile_behavior: &ProfileLoadBehavior,
        rc_behavior: &RcLoadBehavior,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        if self.options.enable_command_history {
            self.history
                .get_or_insert_with(crate::history::History::default);
        }

        if let Some(result) = self
            .enter_startup_files()
            .load_config_files(profile_behavior, rc_behavior)
            .await?
        {
            return Ok(Some(result));
        }

        // As bash does, skip the file if startup files already added entries (e.g. via
        // `history -s`). Do NOT fail if we can't load history.
        // As in bash, only an interactive shell loads the history file at startup;
        // `set -o history` in a non-interactive shell enables recording, not importing.
        if self.options.interactive
            && self.options.enable_command_history
            && self
                .history
                .as_ref()
                .is_none_or(crate::history::History::is_empty)
        {
            let _ = self.load_startup_history();
        }

        Ok(None)
    }

    async fn load_config_files(
        &mut self,
        profile_behavior: &ProfileLoadBehavior,
        rc_behavior: &RcLoadBehavior,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        let mut params = self.default_exec_params();
        params.set_process_group_policy(interp::ProcessGroupPolicy::SameProcessGroup);
        let login = self.options.login_shell;
        let interactive = self.options.interactive;
        let sh_mode = self.options.sh_mode;
        let posix = self.options.posix_mode;
        let privileged = self.options.real_effective_uid_mismatch;

        if sys::users::has_elevated_ids() {
            return Ok(None);
        }

        if login
            && (!posix || sh_mode)
            && !profile_behavior.skip()
            && let Some(result) = self.load_profiles(sh_mode, &params).await?
        {
            return Ok(Some(result));
        }

        if interactive && (sh_mode || posix) {
            if !privileged {
                return self.load_environment_file("ENV", &params).await;
            }
        } else if interactive && !login {
            return self.load_rc(rc_behavior, true, &params).await;
        } else if !interactive && !privileged && !sh_mode && !posix {
            if !login && !rc_behavior.skip() && self.is_remote_command(&params) {
                return self.load_rc(rc_behavior, false, &params).await;
            }
            return self.load_environment_file("BASH_ENV", &params).await;
        }

        Ok(None)
    }

    async fn load_profiles(
        &mut self,
        sh_mode: bool,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        if let Some(path) = sys::fs::get_system_profile_path()
            && let Some(result) = self.source_startup_file(path, params).await?
            && result.is_exit()
        {
            return Ok(Some(result));
        }
        let Some(home) = self.home_dir() else {
            return Ok(None);
        };
        let names: &[_] = if sh_mode {
            &[".profile"]
        } else {
            &[".bash_profile", ".bash_login", ".profile"]
        };
        for name in names {
            if let Some(result) = self.source_startup_file(&home.join(name), params).await? {
                return Ok(result.is_exit().then_some(result));
            }
        }
        Ok(None)
    }

    async fn load_rc(
        &mut self,
        behavior: &RcLoadBehavior,
        include_brushxrc: bool,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        match behavior {
            RcLoadBehavior::Skip => Ok(None),
            RcLoadBehavior::LoadCustom(path) => Ok(self
                .source_startup_file(path, params)
                .await?
                .filter(ExecutionResult::is_exit)),
            RcLoadBehavior::LoadDefault => {
                if let Some(path) = sys::fs::get_system_rc_path()
                    && let Some(result) = self.source_startup_file(path, params).await?
                    && result.is_exit()
                {
                    return Ok(Some(result));
                }
                if let Some(home) = self.home_dir() {
                    if let Some(result) = self
                        .source_startup_file(&home.join(".bashrc"), params)
                        .await?
                        && result.is_exit()
                    {
                        return Ok(Some(result));
                    }
                    if include_brushxrc {
                        return Ok(self
                            .source_startup_file(&home.join(".brushxrc"), params)
                            .await?
                            .filter(ExecutionResult::is_exit));
                    }
                }
                Ok(None)
            }
        }
    }

    async fn load_environment_file(
        &mut self,
        name: &str,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        let Some(value) = self
            .env_str(name)
            .filter(|value| !value.is_empty())
            .map(std::borrow::Cow::into_owned)
        else {
            return Ok(None);
        };
        let previous_status = self.last_exit_status();
        let path = match crate::expansion::expand_startup_filename(self, params, &value).await {
            Ok(path) => path,
            Err(err) => {
                if let Some(result) = err.expansion_control_flow()
                    && result.is_exit()
                {
                    return Ok(Some(result));
                }
                let _ = self.display_error(&mut params.stderr(self), &err);
                self.set_last_exit_status(1);
                return Ok(None);
            }
        };
        // POSIX ENV does not retain the status of a filename command
        // substitution. BASH_ENV exposes it to the file and main command.
        if name == "ENV" && self.last_exit_status() != previous_status {
            self.set_last_exit_status(previous_status);
        }
        if path.is_empty() {
            return Ok(None);
        }
        Ok(self
            .source_startup_file(Path::new(&path), params)
            .await?
            .filter(ExecutionResult::is_exit))
    }

    fn is_remote_command(&self, params: &ExecutionParameters) -> bool {
        self.options.command_string_mode
            && self
                .env_str("SHLVL")
                .and_then(|level| level.parse::<u32>().ok())
                .is_some_and(|level| level <= 1)
            && (self.env.is_set("SSH_CLIENT")
                || self.env.is_set("SSH2_CLIENT")
                || self.env.is_set("SSH_CONNECTION")
                || params
                    .try_stdin(self)
                    .as_ref()
                    .is_some_and(sys::network::is_connected_socket))
    }

    async fn source_startup_file(
        &mut self,
        path: &Path,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        let result = self.run_startup_file(path, params).await;
        self.optional_startup_result(result, params)
    }

    fn optional_startup_result(
        &self,
        result: Result<ExecutionResult, error::Error>,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        match result {
            Ok(result) => Ok(Some(result)),
            Err(err) if matches!(err.kind(), error::ErrorKind::FailedSourcingFile(_, _)) => {
                if let error::ErrorKind::FailedSourcingFile(_, io) = err.kind()
                    && io.kind() != std::io::ErrorKind::NotFound
                {
                    let _ = self.display_error(&mut params.stderr(self), &err);
                }
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    /// Runs a login shell's logout file once on explicit exit or interactive EOF.
    ///
    /// The incoming exit status is used unless the file itself exits the shell.
    /// A cloned subshell never runs the login shell's logout file.
    pub async fn run_login_logout(&mut self, status: u8) -> u8 {
        if !self.options.login_shell || self.is_subshell() || self.logout_started {
            return status;
        }
        self.logout_started = true;

        let Some(home) = self.home_dir() else {
            return status;
        };
        let mut params = self.default_exec_params();
        params.set_process_group_policy(interp::ProcessGroupPolicy::SameProcessGroup);
        let path = home.join(".bash_logout");
        let result = self
            .source_script(&path, std::iter::empty::<String>(), &params)
            .await;
        match self.optional_startup_result(result, &params) {
            Ok(Some(result)) if result.is_exit() => result.exit_code.into(),
            _ => status,
        }
    }
}
