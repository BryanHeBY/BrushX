//! Integration tests for brushx shell
//!
//! Most CLI tests have been moved to YAML format in tests/cases/brushx/cli.yaml.
//! This file contains tests that require dynamic value comparison.

// For now, only compile this for Unix-like platforms (Linux, macOS).
#![cfg(unix)]
#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use anyhow::Context;

#[test]
fn get_version_variables() -> anyhow::Result<()> {
    let shell_path = assert_cmd::cargo::cargo_bin!("brushx");
    let brushx_ver_str = get_variable(
        shell_path,
        /* shell_is_brushx */ true,
        "BRUSHX_VERSION",
    )?;
    let bash_ver_str = get_variable(shell_path, /* shell_is_brushx */ false, "BASH_VERSION")?;

    assert_eq!(brushx_ver_str, env!("CARGO_PKG_VERSION"));
    assert_ne!(
        brushx_ver_str, bash_ver_str,
        "Should differ for scripting use-case"
    );

    Ok(())
}

fn get_variable(
    shell_path: &std::path::Path,
    shell_is_brushx: bool,
    var: &str,
) -> anyhow::Result<String> {
    let mut cmd = std::process::Command::new(shell_path);

    if shell_is_brushx {
        cmd.arg("--no-config");
    }

    let output = cmd
        .arg("--norc")
        .arg("--noprofile")
        .arg("-c")
        .arg(format!("echo -n ${{{var}}}"))
        .output()
        .with_context(|| format!("failed to retrieve {var}"))?
        .stdout;
    Ok(String::from_utf8(output)?)
}
