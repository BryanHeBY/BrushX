//! Checks the shell executable's startup contracts in a Unix process environment.

#![cfg(test)]
#![cfg(unix)]
#![allow(clippy::panic_in_result_fn, reason = "assertions in fallible tests")]

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

#[test]
fn brushx_uses_its_own_startup_and_history_defaults() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join(".bashrc"), "echo bashrc\n")?;
    std::fs::write(home.path().join(".brushrc"), "echo legacy_rc\n")?;
    std::fs::write(home.path().join(".brushxrc"), "echo brushxrc\n")?;

    let output = Command::new(assert_cmd::cargo::cargo_bin!("brushx"))
        .env_clear()
        .env("HOME", home.path())
        .args([
            "--no-config",
            "--noprofile",
            "-ic",
            r#"printf '%s\n' "$HISTFILE" "${BRUSH_VERSION-unset}"; type -t brushxctl"#,
        ])
        .output()?;

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        format!(
            "bashrc\nbrushxrc\n{}\nunset\nbuiltin\n",
            home.path().join(".brushx_history").display()
        )
    );
    Ok(())
}

#[test]
fn remote_command_uses_rc_instead_of_environment_startup_file() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join(".bashrc"), "echo bashrc\n")?;
    std::fs::write(home.path().join(".brushxrc"), "echo brushxrc\n")?;
    std::fs::write(home.path().join("env"), "echo bashenv\n")?;
    for (ssh, socket, level, norc, startup) in [
        (false, false, "0", false, "bashenv"),
        (true, false, "0", false, "bashrc"),
        (false, true, "0", false, "bashrc"),
        (false, true, "-1", false, "bashrc"),
        (true, false, "1", false, "bashenv"),
        (true, false, "0", true, "bashenv"),
    ] {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("brushx"));
        cmd.env_clear()
            .env("HOME", home.path())
            .env("SHLVL", level)
            .env("BASH_ENV", home.path().join("env"))
            .args(["--no-config", "--noprofile"]);
        if ssh {
            cmd.env("SSH_CLIENT", "127.0.0.1 42001 22");
        }
        if norc {
            cmd.arg("--norc");
        }
        let peer = if socket {
            let (input, peer) = UnixStream::pair()?;
            cmd.stdin(Stdio::from(OwnedFd::from(input)));
            Some(peer)
        } else {
            cmd.stdin(Stdio::null());
            None
        };
        let output = cmd.args(["-c", "echo command"]).output()?;
        drop(peer);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, format!("{startup}\ncommand\n").as_bytes());
    }
    Ok(())
}

#[test]
fn bare_option_flags_list_settings_without_running_stdin() -> anyhow::Result<()> {
    for (flag, example) in [
        ("-o", "errexit"),
        ("+o", "set +o errexit"),
        ("-O", "nullglob"),
        ("+O", "shopt -u nullglob"),
    ] {
        let output = Command::new(assert_cmd::cargo::cargo_bin!("brushx"))
            .env_remove("BASH_ENV")
            .args(["--no-config", "--noprofile", "--norc", flag])
            .stdin(Stdio::null())
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8(output.stdout)?.contains(example));
    }
    Ok(())
}

#[test]
fn native_script_path_opens_on_the_current_filesystem() -> anyhow::Result<()> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;

    let home = tempfile::tempdir()?;
    let path = home
        .path()
        .join(OsString::from_vec(b"script-\xff".to_vec()));
    let script = "echo native-path\n";
    let path = match std::fs::write(&path, script) {
        Ok(()) => path,
        // APFS and other filesystems that require UTF-8 names reject this path.
        Err(err) if err.raw_os_error() == Some(libc::EILSEQ) => {
            let path = home.path().join("script-λ");
            std::fs::write(&path, script)?;
            path
        }
        Err(err) => return Err(err.into()),
    };
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("brushx"));
    cmd.env_clear()
        .args(["--norc", "--noprofile", "--no-config"]);
    let output = cmd.arg(&path).output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"native-path\n");
    Ok(())
}

#[test]
fn invalid_text_arguments_do_not_panic() -> anyhow::Result<()> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;

    let output = Command::new(assert_cmd::cargo::cargo_bin!("brushx"))
        .args(["--no-config", "-c", "echo unexpected", "zero"])
        .arg(OsString::from_vec(vec![0xff]))
        .output()?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(output.stdout, b"");
    Ok(())
}

#[test]
fn invalid_startup_filename_is_reported_before_the_command_runs() -> anyhow::Result<()> {
    let output = Command::new(assert_cmd::cargo::cargo_bin!("brushx"))
        .env_clear()
        .env("BASH_ENV", "${MISSING:?missing startup filename}")
        .args([
            "--no-config",
            "--noprofile",
            "--norc",
            "-e",
            "-c",
            "echo command:$?",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"command:1\n");
    assert!(
        String::from_utf8(output.stderr)?.contains("missing startup filename"),
        "missing the startup filename diagnostic"
    );
    Ok(())
}
