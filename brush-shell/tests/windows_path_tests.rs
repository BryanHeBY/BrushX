//! Native Windows integration tests for shell path presentation and navigation.
#![cfg(windows)]
#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::{path::Path, process::Command};

use anyhow::Context;

fn invoke(dir: &Path, config: Option<&Path>, script: &str) -> anyhow::Result<String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_brush"));
    command.current_dir(dir).args(["--noprofile", "--norc"]);
    if let Some(config) = config {
        command.arg("--config").arg(config);
    } else {
        command.arg("--no-config");
    }
    let output = command.args(["-c", script]).output()?;
    anyhow::ensure!(
        output.status.success(),
        "script failed: stdout={:?}, stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn temp_target() -> anyhow::Result<(tempfile::TempDir, char)> {
    let dir = tempfile::tempdir()?;
    let mut path = dir.path().display().to_string();
    if let Some(real) = path.strip_prefix(r"\\?\") {
        path = real.to_owned();
    }
    let drive = path
        .as_bytes()
        .first()
        .copied()
        .filter(u8::is_ascii_alphabetic)
        .context("the native test needs a local drive")?;
    anyhow::ensure!(path.as_bytes().get(1) == Some(&b':'));
    Ok((dir, char::from(drive.to_ascii_lowercase())))
}

#[test]
fn default_virtual_root_lists_and_enters_real_drives() -> anyhow::Result<()> {
    let (dir, drive) = temp_target()?;
    let script =
        format!("cd / && pwd && ls && cd {drive} && pwd && cmd.exe /d /c cd && cd .. && pwd");
    let stdout = invoke(dir.path(), None, &script)?;
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"/"));
    assert!(lines.iter().any(|line| {
        line.split_whitespace()
            .any(|word| word == drive.to_string())
    }));
    assert!(lines.contains(&format!("/{drive}").as_str()));
    assert!(
        lines
            .iter()
            .any(|line| line.eq_ignore_ascii_case(&format!("{drive}:\\")))
    );
    assert_eq!(lines.last(), Some(&"/"));
    Ok(())
}

#[test]
fn globbing_and_completion_list_the_same_drive_root() -> anyhow::Result<()> {
    let (dir, drive) = temp_target()?;
    let stdout = invoke(
        dir.path(),
        None,
        &format!(r"cd / && printf 'glob:%s\n' /?; compgen -d -- /; cd /{drive} && pwd"),
    )?;
    let drive_dir = format!("/{drive}");
    let rooted = format!("glob:{drive_dir}");
    let lines: Vec<_> = stdout.lines().collect();
    assert!(lines.contains(&rooted.as_str()), "{stdout}");
    assert!(
        lines
            .iter()
            .any(|line| line.strip_suffix('/') == Some(drive_dir.as_str()))
            || lines.iter().filter(|line| **line == drive_dir).count() >= 2,
        "{stdout}"
    );
    assert_eq!(lines.last(), Some(&drive_dir.as_str()));
    Ok(())
}

#[test]
fn virtual_drive_root_does_not_run_external_commands_with_a_hidden_cwd() -> anyhow::Result<()> {
    let (dir, _) = temp_target()?;
    std::fs::write(dir.path().join("hidden-cwd-marker"), b"marker")?;
    let stdout = invoke(
        dir.path(),
        None,
        "cd / || exit 80; if cmd.exe /d /c echo external-ran; then exit 81; fi; if : < hidden-cwd-marker; then exit 82; fi; pwd",
    )?;
    assert_eq!(stdout.trim(), "/");
    Ok(())
}

#[test]
fn forward_slashes_can_be_changed_without_enabling_the_virtual_root() -> anyhow::Result<()> {
    let (dir, drive) = temp_target()?;
    let config = dir.path().join("brush-test.toml");
    let script = format!("cd {drive}:/ && pwd");
    for (enabled, suffix) in [(true, "/"), (false, "\\")] {
        std::fs::write(
            &config,
            format!("[windows]\nvirtual-drive-root = false\nforward-slashes = {enabled}\n"),
        )?;
        let stdout = invoke(dir.path(), Some(&config), &script)?;
        assert!(
            stdout
                .trim()
                .eq_ignore_ascii_case(&format!("{drive}:{suffix}"))
        );
    }
    Ok(())
}
