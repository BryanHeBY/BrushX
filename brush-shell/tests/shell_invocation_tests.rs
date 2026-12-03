//! Checks the shell executable's startup contracts in a Unix process environment.

#![cfg(unix)]

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};

#[test]
fn remote_command_uses_rc_instead_of_environment_startup_file() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join(".bashrc"), "echo bashrc\n")?;
    std::fs::write(home.path().join(".brushrc"), "echo brushrc\n")?;
    std::fs::write(home.path().join("env"), "echo bashenv\n")?;
    for (ssh, socket, level, norc, startup) in [
        (false, false, "0", false, "bashenv"),
        (true, false, "0", false, "bashrc"),
        (false, true, "0", false, "bashrc"),
        (true, false, "1", false, "bashenv"),
        (true, false, "0", true, "bashenv"),
    ] {
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin!("brush"));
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
        let output = Command::new(assert_cmd::cargo::cargo_bin!("brush"))
            .args(["--no-config", flag])
            .stdin(Stdio::null())
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8(output.stdout)?.contains(example));
    }
    Ok(())
}
