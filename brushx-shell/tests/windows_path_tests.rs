//! Native Windows integration tests for shell path presentation and navigation.
#![cfg(windows)]
#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::{path::Path, process::Command};

use anyhow::Context;

fn invoke(dir: &Path, config: Option<&Path>, script: &str) -> anyhow::Result<String> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_brushx"));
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
    let script = format!(
        "cd / && pwd && ls && cd {drive} && pwd && pwd -P && cmd.exe /d /c cd && cd .. && pwd"
    );
    let stdout = invoke(dir.path(), None, &script)?;
    let lines: Vec<_> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"/"));
    assert!(lines.iter().any(|line| {
        line.split_whitespace()
            .any(|word| word == drive.to_string())
    }));
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.eq_ignore_ascii_case(&format!("{drive}:/")))
            .count(),
        2,
        "{stdout}",
    );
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
            .any(|line| *line == drive_dir || line.strip_suffix('/') == Some(drive_dir.as_str())),
        "{stdout}"
    );
    assert!(
        lines
            .last()
            .is_some_and(|line| line.eq_ignore_ascii_case(&format!("{drive}:/"))),
        "{stdout}"
    );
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
fn path_display_separator_can_be_changed_without_enabling_the_virtual_root() -> anyhow::Result<()> {
    let (dir, drive) = temp_target()?;
    let config = dir.path().join("brushx-test.toml");
    let script = format!("cd {drive}:/ && pwd");
    for separator in ["/", "\\"] {
        std::fs::write(
            &config,
            format!(
                "[windows]\nvirtual-drive-root = false\npath-display-separator = '{separator}'\n"
            ),
        )?;
        let stdout = invoke(dir.path(), Some(&config), &script)?;
        assert!(
            stdout
                .trim()
                .eq_ignore_ascii_case(&format!("{drive}:{separator}"))
        );
    }
    Ok(())
}

#[test]
fn unix_null_redirects_work_before_and_inside_the_virtual_root() -> anyhow::Result<()> {
    let (dir, _) = temp_target()?;
    let stdout = invoke(
        dir.path(),
        None,
        "echo hidden >/dev/null && cd / && echo hidden >>/dev/null && echo hidden &>/dev/null && ! read -r line </dev/null && pwd",
    )?;
    assert_eq!(stdout.trim(), "/");
    Ok(())
}

#[test]
fn native_dev_null_filename_is_not_a_device_alias() -> anyhow::Result<()> {
    let (dir, _) = temp_target()?;
    std::fs::create_dir(dir.path().join("dev"))?;
    let null = dir.path().join("dev/null");
    let path = null
        .to_str()
        .context("test path must be Unicode")?
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");
    let script = format!("printf 'preserved' > \"{path}\"");
    invoke(dir.path(), None, &script)?;
    assert_eq!(std::fs::read(null)?, b"preserved");
    Ok(())
}

#[test]
fn interactive_rc_hooks_keep_the_virtual_root_prompt_usable() -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::process::Stdio;

    let (dir, drive) = temp_target()?;
    let rcfile = dir.path().join("rc");
    std::fs::write(
        &rcfile,
        r#"trap 'timestamp=$(cmd.exe /d /c echo time)' DEBUG
PROMPT_COMMAND=': >/dev/null; PS1="$(cmd.exe /d /c echo external-prompt)"'
PS0='${prompt_time:$((prompt_time="$(cmd.exe /d /c echo 1)",0)):0}'
printf 'rc-loaded\n'
"#,
    )?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_brushx"))
        .current_dir(dir.path())
        .args([
            "--noprofile",
            "--no-config",
            "--noediting",
            "-i",
            "--rcfile",
        ])
        .arg(rcfile)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .context("interactive stdin should be piped")?;
    stdin.write_all(format!("cd /\npwd\nls\ncd /{drive}\npwd\nexit\n").as_bytes())?;
    drop(stdin);
    let out = child.wait_with_output()?;
    let stdout = String::from_utf8(out.stdout)?;
    let stderr = String::from_utf8(out.stderr)?;
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.lines().any(|line| line == "rc-loaded"), "{stdout}");
    assert!(stdout.lines().any(|line| line == "/"), "{stdout}");
    assert!(
        stdout
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&format!("{drive}:/"))),
        "{stdout}"
    );
    assert!(
        !stderr.contains("working directory does not exist"),
        "{stderr}"
    );
    assert!(!stderr.contains("failed to redirect"), "{stderr}");
    assert!(!stderr.contains("arithmetic evaluation error"), "{stderr}");
    assert!(!stderr.contains('\0'), "{stderr}");
    Ok(())
}

#[tokio::test]
async fn explicit_virtual_root_prompt_never_changes_native_directory_prompts() -> anyhow::Result<()>
{
    let (dir, drive) = temp_target()?;
    let mut shell = brushx_core::Shell::builder()
        .profile(brushx_core::ProfileLoadBehavior::Skip)
        .rc(brushx_core::RcLoadBehavior::Skip)
        .build()
        .await?;
    shell
        .env_mut()
        .set_global("PS1", brushx_core::ShellVariable::new("native> "))?;
    let opts = shell.options_mut();
    opts.windows_virtual_root = true;
    opts.windows_forward_slashes = true;
    opts.windows_virtual_root_prompt = Some(r"root \w> ".into());
    shell.set_working_dir(dir.path())?;
    assert_eq!(shell.compose_prompt().await?, "native> ");
    shell.set_working_dir("/")?;
    assert_eq!(shell.compose_prompt().await?, "root /> ");
    shell.options_mut().windows_virtual_root_prompt = None;
    assert_eq!(shell.compose_prompt().await?, "native> ");
    shell
        .env_mut()
        .set_global("PS1", brushx_core::ShellVariable::new(""))?;
    assert_eq!(shell.compose_prompt().await?, "");
    shell
        .env_mut()
        .set_global("PS1", brushx_core::ShellVariable::new("native> "))?;
    shell.options_mut().windows_virtual_root_prompt = Some(String::new());
    assert_eq!(shell.compose_prompt().await?, "");
    shell.set_working_dir(dir.path())?;
    shell.options_mut().windows_virtual_root = false;
    assert_eq!(shell.compose_prompt().await?, "native> ");

    shell.options_mut().windows_virtual_root = true;
    shell
        .env_mut()
        .set_global("PS1", brushx_core::ShellVariable::new(r"\w> "))?;
    shell.set_working_dir(format!("/{drive}"))?;
    assert!(
        shell
            .compose_prompt()
            .await?
            .eq_ignore_ascii_case(&format!("{drive}:/> "))
    );
    Ok(())
}
