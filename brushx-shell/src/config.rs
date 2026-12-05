//! Configuration file support for BrushX.
//!
//! This module provides TOML-based configuration file loading with the following features:
//! - Forward-compatible: unknown fields are ignored
//! - Graceful degradation: parse errors are logged but don't prevent shell startup
//! - Layered configuration: defaults < config file < command-line arguments

use brushx_interactive::{HistoryNavigationDedup, UIOptions};
use etcetera::BaseStrategy;
use std::{
    borrow::Cow,
    io::IsTerminal as _,
    path::{Path, PathBuf},
};

use crate::args::CommandLineArgs;

/// Root configuration structure for BrushX.
///
/// All fields are optional to support forward compatibility and partial configuration.
/// Unknown fields in the TOML file are silently ignored.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Config {
    /// User interface configuration options.
    pub ui: UiConfig,

    /// Experimental features configuration.
    pub experimental: ExperimentalConfig,

    /// Command history configuration.
    pub history: HistoryConfig,

    /// Windows path formatting and navigation configuration.
    pub windows: WindowsConfig,
}

/// Controls the native Windows CLI's path conventions.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, rename_all = "kebab-case")]
pub struct WindowsConfig {
    /// Separator in native Windows paths displayed by the prompt and pwd.
    #[serde(deserialize_with = "WindowsPathDisplaySeparator::deserialize_string")]
    pub path_display_separator: WindowsPathDisplaySeparator,
    /// Use a virtual root containing drive-letter directories.
    pub virtual_drive_root: Option<bool>,
    /// Optional Bash-style primary prompt to display only at the Windows virtual root.
    pub virtual_root_prompt: Option<String>,
}

/// Separator for displaying native Windows paths in the shell.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum WindowsPathDisplaySeparator {
    /// Display paths with forward slashes.
    #[default]
    #[serde(rename = "/")]
    ForwardSlash,
    /// Display paths with backslashes.
    #[serde(rename = "\\")]
    Backslash,
}

impl WindowsPathDisplaySeparator {
    // TOML also accepts enums written as tagged tables, but this setting uses plain strings.
    fn deserialize_string<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let value = <String as serde::Deserialize>::deserialize(deserializer)?;
        serde::Deserialize::deserialize(serde::de::value::StringDeserializer::new(value))
    }
}

impl WindowsConfig {
    pub(crate) fn virtual_drive_root(&self, args: &CommandLineArgs) -> bool {
        self.virtual_drive_root
            .unwrap_or(!args.sh_mode && !args.posix)
    }
}

/// User interface configuration options.
///
/// Built from a configuration file or with [`Default`]. New settings are added as the shell
/// gains them; use `..Default::default()` when constructing a value by hand so later fields
/// do not break the literal.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct UiConfig {
    /// Enable syntax highlighting in the input line (enabled by default).
    #[serde(rename = "syntax-highlighting")]
    pub syntax_highlighting: Option<bool>,

    /// Allow italics in syntax highlighting and history suggestions.
    pub italics: Option<bool>,

    /// Browse visible history suggestions with Up and Down and accept with Right.
    #[serde(rename = "history-suggestion-navigation")]
    pub history_suggestion_navigation: Option<bool>,

    /// Duplicate handling for Up/Down and explicit prefix history searches.
    #[serde(rename = "history-navigation-dedup")]
    pub history_navigation_dedup: Option<HistoryNavigationDedupConfig>,
}

/// Interactive history duplicate handling exposed in the configuration file.
#[derive(Debug, Default, Clone, Copy, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HistoryNavigationDedupConfig {
    /// Show only the newest occurrence of each exact command line.
    #[default]
    Unique,
    /// Skip consecutive equal matches while traversing.
    Adjacent,
    /// Skip consecutive duplicates only when traversing with a nonempty prefix.
    PrefixAdjacent,
}

impl From<HistoryNavigationDedupConfig> for HistoryNavigationDedup {
    fn from(value: HistoryNavigationDedupConfig) -> Self {
        match value {
            HistoryNavigationDedupConfig::Unique => Self::Unique,
            HistoryNavigationDedupConfig::Adjacent => Self::Adjacent,
            HistoryNavigationDedupConfig::PrefixAdjacent => Self::Bash,
        }
    }
}

/// History file write policy exposed in the configuration file.
#[derive(Debug, Default, Clone, Copy, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum HistoryWriteModeConfig {
    /// Lock writers and replace the history file atomically on rewrites.
    #[default]
    LockedAtomicReplace,
    /// Write directly to the history file without a lock.
    UnlockedInPlace,
}

impl From<HistoryWriteModeConfig> for brushx_core::history::HistoryWriteMode {
    fn from(value: HistoryWriteModeConfig) -> Self {
        match value {
            HistoryWriteModeConfig::LockedAtomicReplace => Self::Portable,
            HistoryWriteModeConfig::UnlockedInPlace => Self::Bash,
        }
    }
}

/// Command history configuration.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct HistoryConfig {
    /// Append each command to the history file as soon as it finishes.
    #[serde(rename = "append-immediately")]
    pub append_immediately: Option<bool>,

    /// Import new entries other sessions append to the history file, and append this session's
    /// commands as they finish.
    #[serde(rename = "share")]
    pub share: Option<bool>,

    /// How history file writes handle concurrency and replacement.
    #[serde(rename = "write-mode")]
    pub write_mode: Option<HistoryWriteModeConfig>,
}

/// Experimental features configuration.
///
/// These options control unstable features that may change or be removed in future versions.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct ExperimentalConfig {
    /// Enable zsh-style preexec/precmd hooks.
    #[serde(rename = "zsh-hooks")]
    pub zsh_hooks: Option<bool>,

    /// Enable terminal shell integration.
    #[serde(rename = "terminal-shell-integration")]
    pub terminal_shell_integration: Option<bool>,
}

impl Config {
    /// Converts the configuration to [`UIOptions`], merging with CLI arguments.
    ///
    /// Settings are applied with the following priority (highest to lowest):
    /// 1. CLI arguments (if explicitly set, i.e., different from default)
    /// 2. Config file values
    /// 3. Default values
    ///
    /// CLI defaults are inferred by parsing an empty command line.
    ///
    /// # Arguments
    ///
    /// * `args` - The parsed command-line arguments
    #[must_use]
    pub(crate) fn to_ui_options(&self, args: &CommandLineArgs) -> UIOptions {
        self.to_ui_options_with_terminal(
            args,
            std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        )
    }

    fn to_ui_options_with_terminal(&self, args: &CommandLineArgs, has_terminal: bool) -> UIOptions {
        // Get the defaults by parsing an empty argument list.
        // This lets us detect which CLI values were explicitly set vs. defaulted.
        let defaults = CommandLineArgs::default_values();

        let enable_highlighting = merge_bool_setting(
            args.enable_highlighting,
            defaults.enable_highlighting,
            self.ui.syntax_highlighting.or(Some(true)),
        );
        let terminal_shell_integration = merge_bool_setting(
            args.terminal_shell_integration,
            defaults.terminal_shell_integration,
            self.experimental.terminal_shell_integration,
        );
        let zsh_style_hooks = merge_bool_setting(
            args.zsh_style_hooks,
            defaults.zsh_style_hooks,
            self.experimental.zsh_hooks,
        );

        UIOptions::builder()
            .disable_bracketed_paste(args.disable_bracketed_paste)
            .disable_color(args.disable_color)
            .disable_highlighting(!enable_highlighting)
            .italics(self.ui.italics.unwrap_or_default())
            .history_suggestion_navigation(
                self.ui.history_suggestion_navigation.unwrap_or_default(),
            )
            .history_navigation_dedup(self.ui.history_navigation_dedup.unwrap_or_default().into())
            .history_append_immediately(self.history.append_immediately.unwrap_or_default())
            // Even -i can read from a pipe. Do not create HISTFILE early in that case.
            .history_share(self.history.share.unwrap_or_else(|| {
                has_terminal && args.is_interactive() && !args.sh_mode && !args.posix
            }))
            .history_write_mode(self.history.write_mode.unwrap_or_default().into())
            .terminal_shell_integration(terminal_shell_integration)
            .zsh_style_hooks(zsh_style_hooks)
            .build()
    }
}

/// Merges a boolean setting from CLI args, config file, and defaults.
///
/// Priority: CLI (if explicitly set) > config file > default.
///
/// Since boolean CLI flags can't distinguish between "explicitly set to false" and
/// "not provided" (both result in `false`), we use a heuristic:
/// - If the CLI value differs from the default, the user explicitly provided it
/// - Otherwise, use the config value if present, or fall back to the default
const fn merge_bool_setting(
    cli_value: bool,
    cli_default: bool,
    config_value: Option<bool>,
) -> bool {
    if cli_value != cli_default {
        // CLI was explicitly set to a non-default value
        cli_value
    } else if let Some(config) = config_value {
        // Use config file value
        config
    } else {
        // Fall back to default
        cli_default
    }
}

/// Result of attempting to load a configuration file.
#[derive(Debug, Default)]
pub struct ConfigLoadResult {
    /// The loaded configuration, or default if loading failed.
    pub config: Config,

    /// The path that was used (or attempted) for loading.
    pub path: Option<PathBuf>,

    /// Any error that occurred during loading.
    pub error: Option<ConfigLoadError>,

    /// Whether the path was explicitly provided by the user (via `--config`).
    pub explicit_path: bool,
}

impl ConfigLoadResult {
    /// Consumes the result and returns the configuration.
    ///
    /// If an error occurred:
    /// - For explicit paths (user-provided via `--config`): returns `Err` with a formatted error
    /// - For default paths: logs a warning and returns the default configuration
    ///
    /// # Errors
    ///
    /// Returns an error if an explicit config path was provided and loading failed.
    pub fn into_config_or_log(self) -> Result<Config, String> {
        let Some(err) = self.error else {
            return Ok(self.config);
        };

        let path_display = self.path.as_ref().map_or(Cow::Borrowed("<unknown>"), |p| {
            Cow::Owned(p.display().to_string())
        });

        if self.explicit_path {
            // User explicitly provided --config; treat errors as fatal.
            return Err(format!("failed to load config from {path_display}: {err}"));
        }

        // Default config path; log warning but continue with defaults.
        tracing::warn!("failed to load config from {path_display}: {err}");
        Ok(self.config)
    }
}

/// Errors that can occur when loading configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigLoadError {
    /// Failed to read the configuration file.
    #[error("failed to read config file: {0}")]
    Io(#[from] std::io::Error),

    /// Failed to parse the TOML content.
    #[error("failed to parse config file: {0}")]
    Parse(#[from] toml::de::Error),
}

const CONFIG_SUBDIR_NAME: &str = "brushx";
const CONFIG_FILE_NAME: &str = "config.toml";

/// Returns the preferred default configuration file path, regardless of whether it exists.
/// On Windows, loading may additionally fall back to the platform's legacy configuration path.
pub fn default_config_path() -> Option<PathBuf> {
    let strategy = etcetera::choose_base_strategy().ok()?;
    #[cfg(windows)]
    return Some(windows_config_path(
        strategy.home_dir(),
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
    ));
    #[cfg(not(windows))]
    Some(config_path_in(strategy.config_dir()))
}

fn config_path_in(mut config_dir: PathBuf) -> PathBuf {
    config_dir.push(CONFIG_SUBDIR_NAME);
    config_dir.push(CONFIG_FILE_NAME);
    config_dir
}

#[cfg(any(windows, test))]
fn windows_config_path(home: &Path, xdg_config_home: Option<&std::ffi::OsStr>) -> PathBuf {
    // Like XDG on Unix, ignore empty and relative environment values.
    let dir = xdg_config_home
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .map_or_else(|| home.join(".config"), Path::to_path_buf);
    config_path_in(dir)
}

fn load_default_candidates(preferred: PathBuf, fallback: Option<&Path>) -> ConfigLoadResult {
    for candidate in
        std::iter::once(preferred.as_path()).chain(fallback.filter(|p| *p != preferred))
    {
        let result = load_from_path(candidate);
        if !matches!(&result.error, Some(ConfigLoadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return result;
        }
        // Do not hide a dangling explicit symlink by reading a different configuration.
        if std::fs::symlink_metadata(candidate).is_ok() {
            return result;
        }
    }
    ConfigLoadResult {
        path: Some(preferred),
        ..Default::default()
    }
}

/// Loads configuration from the specified path.
///
/// Returns a `ConfigLoadResult` containing:
/// - The parsed configuration (or default on error)
/// - The path that was used
/// - Any error that occurred
///
/// Note: This function sets `explicit_path` to `false`. Use `load_config` for
/// proper handling of explicit vs. default paths.
pub fn load_from_path(path: &Path) -> ConfigLoadResult {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) => {
            return ConfigLoadResult {
                path: Some(path.to_path_buf()),
                error: Some(ConfigLoadError::Io(e)),
                ..Default::default()
            };
        }
    };

    match toml::from_str(&content) {
        Ok(config) => ConfigLoadResult {
            config,
            path: Some(path.to_path_buf()),
            ..Default::default()
        },
        Err(e) => ConfigLoadResult {
            path: Some(path.to_path_buf()),
            error: Some(ConfigLoadError::Parse(e)),
            ..Default::default()
        },
    }
}

/// Loads configuration based on the provided options.
///
/// # Arguments
///
/// * `disabled` - If true, skip loading and return defaults
/// * `explicit_path` - If provided, use this path instead of the default
///
/// # Returns
///
/// A `ConfigLoadResult` containing the configuration and any errors encountered.
/// If `explicit_path` is provided and loading fails, the result will have
/// `explicit_path: true` to indicate that the error should be treated as fatal.
pub fn load_config(disabled: bool, explicit_path: Option<&Path>) -> ConfigLoadResult {
    if disabled {
        return ConfigLoadResult::default();
    }

    if let Some(path) = explicit_path {
        let mut result = load_from_path(path);
        result.explicit_path = true;
        return result;
    }

    let Some(preferred) = default_config_path() else {
        return ConfigLoadResult::default();
    };
    #[cfg(windows)]
    let fallback = etcetera::choose_base_strategy()
        .ok()
        .map(|strategy| config_path_in(strategy.config_dir()));
    #[cfg(not(windows))]
    let fallback: Option<PathBuf> = None;
    load_default_candidates(preferred, fallback.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferred_config_overrides_legacy_only_if_present() {
        let temp = tempfile::tempdir().unwrap();
        let preferred = temp.path().join("preferred.toml");
        let legacy = temp.path().join("legacy.toml");
        std::fs::write(&legacy, "[ui]\nitalics = true\n").unwrap();

        let load = || load_default_candidates(preferred.clone(), Some(legacy.as_path()));
        let result = load();
        assert_eq!(result.path.as_deref(), Some(legacy.as_path()));
        assert_eq!(result.config.ui.italics, Some(true));

        std::fs::write(&preferred, "[ui]\nitalics = false\n").unwrap();
        let result = load();
        assert_eq!(result.path.as_deref(), Some(preferred.as_path()));
        assert_eq!(result.config.ui.italics, Some(false));

        std::fs::write(&preferred, "[not-closed").unwrap();
        let result = load();
        assert_eq!(result.path.as_deref(), Some(preferred.as_path()));
        assert!(matches!(result.error, Some(ConfigLoadError::Parse(_))));
    }

    #[test]
    fn windows_path_display_separator_accepts_single_slashes() {
        use WindowsPathDisplaySeparator::{Backslash, ForwardSlash};

        let defaults = toml::from_str::<Config>("").unwrap();
        assert_eq!(defaults.windows.path_display_separator, ForwardSlash);

        for (value, expected) in [("'/'", ForwardSlash), (r"'\'", Backslash)] {
            let source = format!("[windows]\npath-display-separator = {value}\n");
            let config = toml::from_str::<Config>(&source).unwrap();
            assert_eq!(config.windows.path_display_separator, expected);
        }

        for value in ["true", "'other'", r"'\\'", r#"{ "/" = {} }"#] {
            let source = format!("[windows]\npath-display-separator = {value}\n");
            assert!(toml::from_str::<Config>(&source).is_err(), "{source}");
        }
    }

    #[test]
    fn virtual_root_prompt_preserves_bash_escapes_and_is_opt_in() {
        let defaults = toml::from_str::<Config>("").unwrap();
        assert!(defaults.windows.virtual_root_prompt.is_none());
        let config = toml::from_str::<Config>(
            r"[windows]
virtual-drive-root = true
virtual-root-prompt = 'root \w> '",
        )
        .unwrap();
        assert_eq!(config.windows.virtual_drive_root, Some(true));
        assert_eq!(
            config.windows.virtual_root_prompt.as_deref(),
            Some(r"root \w> ")
        );
    }

    #[test]
    fn windows_config_path_falls_back_to_dot_config_for_invalid_xdg_values() {
        use std::ffi::OsStr;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let expected = home.join(".config").join("brushx").join("config.toml");
        for value in [None, Some(OsStr::new("")), Some(OsStr::new("relative"))] {
            assert_eq!(windows_config_path(home, value), expected);
        }
        let xdg = home.join("xdg");
        assert_eq!(
            windows_config_path(home, Some(xdg.as_os_str())),
            xdg.join("brushx").join("config.toml"),
        );
    }

    #[cfg(unix)]
    #[test]
    fn preferred_link_continues_to_work_and_dangling_links_do_not_fall_back() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let preferred = temp.path().join("preferred.toml");
        let legacy = temp.path().join("legacy.toml");
        std::fs::write(&legacy, "[ui]\nitalics = true\n").unwrap();
        symlink(&legacy, &preferred).unwrap();
        let load = || load_default_candidates(preferred.clone(), Some(legacy.as_path()));
        assert_eq!(load().path.as_deref(), Some(preferred.as_path()));
        assert_eq!(load().config.ui.italics, Some(true));

        std::fs::remove_file(&preferred).unwrap();
        symlink(temp.path().join("missing"), &preferred).unwrap();
        let result = load();
        assert_eq!(result.path.as_deref(), Some(preferred.as_path()));
        assert!(matches!(result.error, Some(ConfigLoadError::Io(_))));
    }

    #[test]
    fn empty_config() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.ui.syntax_highlighting.is_none());
        assert!(config.experimental.zsh_hooks.is_none());
        assert!(config.experimental.terminal_shell_integration.is_none());
    }

    #[test]
    fn full_config() {
        let toml = r"
            [ui]
            syntax-highlighting = true

            [experimental]
            zsh-hooks = true
            terminal-shell-integration = false
        ";

        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.syntax_highlighting, Some(true));
        assert_eq!(config.experimental.zsh_hooks, Some(true));
        assert_eq!(config.experimental.terminal_shell_integration, Some(false));
    }

    #[test]
    fn partial_config() {
        let toml = r"
            [ui]
            syntax-highlighting = false
        ";

        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.syntax_highlighting, Some(false));
        assert!(config.experimental.zsh_hooks.is_none());
    }

    #[test]
    fn unknown_fields_ignored() {
        let toml = r#"
            [ui]
            syntax-highlighting = true
            unknown-field = "should be ignored"
            another-unknown = 42

            [experimental]
            zsh-hooks = false
            future-feature = true

            [unknown-section]
            foo = "bar"
        "#;

        let config: Config = toml::from_str(toml).unwrap();
        assert_eq!(config.ui.syntax_highlighting, Some(true));
        assert_eq!(config.experimental.zsh_hooks, Some(false));
    }

    #[test]
    fn italics_are_opt_in() {
        let args = CommandLineArgs::default_values();
        for (setting, expected) in [
            ("", false),
            ("italics = false", false),
            ("italics = true", true),
        ] {
            let config: Config = toml::from_str(&format!("[ui]\n{setting}")).unwrap();
            assert_eq!(config.to_ui_options(&args).italics, expected);
        }
    }

    #[test]
    fn history_write_mode_config_maps_to_ui_mode() {
        use brushx_core::history::HistoryWriteMode;

        let args = CommandLineArgs::default_values();
        for (value, expected) in [
            ("locked_atomic_replace", HistoryWriteMode::Portable),
            ("unlocked_in_place", HistoryWriteMode::Bash),
        ] {
            let config: Config =
                toml::from_str(&format!("[history]\nwrite-mode = {value:?}\n")).unwrap();
            assert_eq!(config.to_ui_options(&args).history_write_mode, expected);
        }
        assert_eq!(
            Config::default().to_ui_options(&args).history_write_mode,
            HistoryWriteMode::Portable
        );
        for retired in ["portable", "bash"] {
            let source = format!("[history]\nwrite-mode = {retired:?}\n");
            assert!(toml::from_str::<Config>(&source).is_err());
        }
    }

    #[test]
    fn history_navigation_dedup_config_maps_to_ui_mode() {
        let args = CommandLineArgs::default_values();
        for (value, expected) in [
            ("unique", HistoryNavigationDedup::Unique),
            ("adjacent", HistoryNavigationDedup::Adjacent),
            ("prefix_adjacent", HistoryNavigationDedup::Bash),
        ] {
            let config: Config =
                toml::from_str(&format!("[ui]\nhistory-navigation-dedup = {value:?}\n")).unwrap();
            assert_eq!(
                config.to_ui_options(&args).history_navigation_dedup,
                expected
            );
        }
        assert!(toml::from_str::<Config>("[ui]\nhistory-navigation-dedup = \"bash\"\n").is_err());
    }

    #[test]
    fn load_config_disabled() {
        let result = load_config(true, None);
        assert!(result.path.is_none());
        assert!(result.error.is_none());
    }

    #[test]
    fn load_config_nonexistent_default() {
        // When using default path and file doesn't exist, should return defaults without error
        let result = load_config(false, None);
        // We may or may not get a path depending on platform, but shouldn't error
        assert!(result.error.is_none());
    }

    #[test]
    fn load_config_nonexistent_explicit() {
        let path = Path::new("/nonexistent/path/to/config.toml");
        let result = load_config(false, Some(path));
        assert!(result.error.is_some());
        assert!(matches!(result.error, Some(ConfigLoadError::Io(_))));
    }

    #[test]
    fn to_ui_options_defaults_only() {
        let config = Config::default();
        let args = CommandLineArgs::default_values();
        let ui = config.to_ui_options(&args);

        assert!(!ui.disable_bracketed_paste);
        assert!(!ui.disable_color);
        assert!(!ui.disable_highlighting);
        assert!(!ui.terminal_shell_integration);
        assert!(!ui.zsh_style_hooks);
    }

    #[test]
    fn history_sharing_defaults_only_for_normal_brushx_mode() {
        let defaults = Config::default();
        let brushx = CommandLineArgs::parse_shell_args(["brushx", "-i"].map(String::from)).unwrap();
        let batch = CommandLineArgs::parse_shell_args(
            ["brushx", "-o", "history", "-c", ":"].map(String::from),
        )
        .unwrap();
        assert!(
            !defaults
                .to_ui_options_with_terminal(&batch, true)
                .history_share
        );
        assert!(
            !defaults
                .to_ui_options_with_terminal(&brushx, false)
                .history_share
        );
        let ui = defaults.to_ui_options_with_terminal(&brushx, true);
        assert!(ui.history_share);
        assert!(!ui.history_append_immediately);

        let disabled: Config = toml::from_str("[history]\nshare = false\n").unwrap();
        assert!(
            !disabled
                .to_ui_options_with_terminal(&brushx, true)
                .history_share
        );

        let enabled: Config = toml::from_str("[history]\nshare = true\n").unwrap();
        assert!(
            enabled
                .to_ui_options_with_terminal(&brushx, false)
                .history_share
        );
        for flag in ["--sh", "--posix"] {
            let args = CommandLineArgs::parse_shell_args(["brushx", flag, "-i"].map(String::from))
                .unwrap();
            assert!(
                !defaults
                    .to_ui_options_with_terminal(&args, true)
                    .history_share
            );
            assert!(
                enabled
                    .to_ui_options_with_terminal(&args, true)
                    .history_share
            );
        }
    }

    #[test]
    fn to_ui_options_config_can_disable_highlighting() {
        let config: Config = toml::from_str("[ui]\nsyntax-highlighting = false\n").unwrap();
        let args = CommandLineArgs::default_values();
        assert!(config.to_ui_options(&args).disable_highlighting);
    }

    #[test]
    fn to_ui_options_config_overrides_defaults() {
        let toml = r"
            [ui]
            syntax-highlighting = true

            [experimental]
            zsh-hooks = true
            terminal-shell-integration = true
        ";
        let config: Config = toml::from_str(toml).unwrap();
        let args = CommandLineArgs::default_values();

        // CLI values match defaults, so config should take effect
        let ui = config.to_ui_options(&args);

        assert!(!ui.disable_highlighting); // config enabled highlighting
        assert!(ui.terminal_shell_integration);
        assert!(ui.zsh_style_hooks);
    }

    #[test]
    fn to_ui_options_cli_overrides_config() {
        let toml = r"
            [ui]
            syntax-highlighting = false

            [experimental]
            zsh-hooks = false
        ";
        let config: Config = toml::from_str(toml).unwrap();

        // Simulate CLI explicitly setting values different from defaults
        // by parsing with the flags enabled
        let args = CommandLineArgs::parse_shell_args(
            ["brushx", "--enable-highlighting", "--enable-zsh-hooks"].map(String::from),
        )
        .unwrap();

        // CLI explicitly enables highlighting and zsh-hooks (differs from default)
        let ui = config.to_ui_options(&args);

        assert!(!ui.disable_highlighting); // CLI enabled highlighting
        assert!(ui.zsh_style_hooks); // CLI enabled
    }

    #[test]
    fn to_ui_options_cli_only_settings() {
        let config = Config::default();
        let args = CommandLineArgs::parse_shell_args(
            ["brushx", "--disable-bracketed-paste", "--disable-color"].map(String::from),
        )
        .unwrap();

        let ui = config.to_ui_options(&args);

        assert!(ui.disable_bracketed_paste);
        assert!(ui.disable_color);
    }
}
