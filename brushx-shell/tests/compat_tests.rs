//! Compatibility test harness for brushx shell.
//!
//! This test harness runs YAML-based test cases comparing brushx output against
//! bash (the oracle shell) to validate compatibility.

#![cfg(any(unix, windows))]

use anyhow::Result;
use brushx_test_harness::{
    OracleConfig, RunnerConfig, ShellConfig, TestMode, TestOptions, TestRunner, WhichShell,
};
use clap::Parser;
use std::path::{Path, PathBuf};

const BASH_CONFIG_NAME: &str = "bash";
const SH_CONFIG_NAME: &str = "sh";

fn get_bash_version_str(bash_path: &Path) -> Result<String> {
    brushx_test_harness::util::get_bash_version_str(bash_path)
}

fn create_bash_oracle(options: &TestOptions) -> Result<OracleConfig> {
    let bash_version_str = get_bash_version_str(&options.bash_path)?;
    if options.verbose {
        eprintln!("Detected bash version: {bash_version_str}");
    }

    Ok(OracleConfig {
        name: String::from(BASH_CONFIG_NAME),
        shell: ShellConfig {
            which: WhichShell::NamedShell(options.bash_path.clone()),
            default_args: vec![String::from("--norc"), String::from("--noprofile")],
            default_path_var: options.test_path_var.clone(),
            launcher: None,
        },
        version_str: Some(bash_version_str),
    })
}

fn create_sh_oracle(options: &TestOptions) -> OracleConfig {
    OracleConfig {
        name: String::from(SH_CONFIG_NAME),
        shell: ShellConfig {
            which: WhichShell::NamedShell(PathBuf::from("sh")),
            default_args: vec![],
            default_path_var: options.test_path_var.clone(),
            launcher: None,
        },
        version_str: None,
    }
}

fn create_test_shell_config(options: &TestOptions, oracle_name: &str) -> Result<ShellConfig> {
    let mut config = options.create_test_shell_config()?;

    // Add --sh flag when testing against sh oracle.
    if oracle_name == SH_CONFIG_NAME {
        config.default_args.insert(0, "--sh".into());
    }

    Ok(config)
}

async fn run_compat_tests(mut options: TestOptions) -> Result<bool> {
    // Resolve path to the shell-under-test.
    if options.brushx_path.is_empty() {
        options.brushx_path = assert_cmd::cargo::cargo_bin!("brushx")
            .to_string_lossy()
            .to_string();
    }
    if !Path::new(&options.brushx_path).exists() {
        return Err(anyhow::anyhow!(
            "brushx binary not found: {}",
            options.brushx_path
        ));
    }

    // Resolve bash path to absolute path to avoid issues when env is cleared.
    if options.bash_path.is_relative() || options.bash_path.as_path() == Path::new("bash") {
        if let Ok(resolved) = which::which(&options.bash_path) {
            options.bash_path = resolved;
        }
    }

    // Resolve test cases directory (now under compat/).
    let test_cases_dir = options.test_cases_path.as_deref().map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/cases/compat"),
        |p| p.to_owned(),
    );

    let mut all_passed = true;

    // Run tests for each enabled config
    if options.should_enable_config(BASH_CONFIG_NAME, &[BASH_CONFIG_NAME]) {
        let oracle = create_bash_oracle(&options)?;
        let test_shell = create_test_shell_config(&options, &oracle.name)?;

        let config = RunnerConfig::new(PathBuf::from(&options.brushx_path), test_cases_dir.clone())
            .with_oracle(oracle)
            .with_mode(TestMode::Oracle)
            .with_platform_tags(options.platform_tags());

        let config = RunnerConfig {
            test_shell,
            ..config
        };

        let runner = TestRunner::new(config, options.clone());
        if !runner.run().await? {
            all_passed = false;
        }
    }

    if options.should_enable_config(SH_CONFIG_NAME, &[BASH_CONFIG_NAME]) {
        let oracle = create_sh_oracle(&options);
        let test_shell = create_test_shell_config(&options, &oracle.name)?;

        let config = RunnerConfig::new(PathBuf::from(&options.brushx_path), test_cases_dir.clone())
            .with_oracle(oracle)
            .with_mode(TestMode::Oracle)
            .with_platform_tags(options.platform_tags());

        let config = RunnerConfig {
            test_shell,
            ..config
        };

        let runner = TestRunner::new(config, options.clone());
        if !runner.run().await? {
            all_passed = false;
        }
    }

    Ok(all_passed)
}

fn main() -> Result<()> {
    #[cfg(unix)]
    {
        // SIG_IGN survives exec. Use the same baseline for both shells even
        // when the process that launched the test harness ignored SIGQUIT.
        // SAFETY: SIG_DFL installs a default disposition, with no Rust handler.
        let previous = unsafe { libc::signal(libc::SIGQUIT, libc::SIG_DFL) };
        if previous == libc::SIG_ERR {
            return Err(std::io::Error::last_os_error().into());
        }
    }

    let unparsed_args: Vec<_> = std::env::args().collect();
    let options = TestOptions::parse_from(unparsed_args);

    let success = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(32)
        .build()?
        .block_on(run_compat_tests(options))?;

    if !success {
        std::process::exit(1);
    }

    Ok(())
}
