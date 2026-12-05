//! Shell startup tests run over a real pseudo-terminal (pty).
//!
//! These tests verify that the shell becomes responsive — prints a prompt and executes
//! a first command — within a bounded amount of time when attached to a controlling
//! terminal, across the invocation modes real terminal environments use: plain
//! invocation, explicit `-i`, explicit `-l`, presence/absence of rc and profile files,
//! and different process topologies (the shell as the direct pty-attached child vs. a
//! descendant of another pty-attached process).
//!
//! They complement `interactive_tests.rs`, which exercises interactive *behavior* (job
//! control, suspension, pipelines) using the simplified `basic` input backend and
//! argv0-based login detection. This file instead focuses on *startup*, uses the
//! default input backend (the one real terminal sessions get), and exercises the
//! explicit `--login` flag. Startup is where terminal-ownership setup happens
//! (process-group creation, `tcsetpgrp`, `SIGTTIN`/`SIGTTOU` handling), and bugs there
//! tend to appear only with a real controlling terminal — piped stdin bypasses the
//! whole path. (See issue #1318 for an example of such a regression.)

// Only compile this for platforms supported by expectrl's pty backend.
#![cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "freebsd"
))]
#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use anyhow::Context;
use std::time::Duration;

use expectrl::{
    Expect, Session,
    process::unix::{PtyStream, UnixProcess},
    stream::log::LogStream,
};

/// Bound on how long we wait for the shell to become responsive. A healthy shell prompts
/// in well under a second; the generous margin only accommodates slow CI machines. Kept
/// well under any outer test-harness timeout so a startup hang fails here, with a
/// specific message, rather than stalling the harness.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(8);

const DEFAULT_PROMPT: &str = "brushx> ";

/// The shell invoked with no flags, as by `exec brushx` or a terminal emulator configured
/// with a bare command line; interactivity is inferred from stdin being a terminal.
#[test]
fn default_backend_plain_starts_promptly() -> anyhow::Result<()> {
    let session = spawn_shell(brushx_command(&[]))?;
    expect_responsive_shell(session, /* expect_prompt */ true)
}

/// The shell invoked with an explicit `-i`, as scripts and embedders commonly do to force
/// interactive mode.
#[test]
fn default_backend_interactive_flag_starts_promptly() -> anyhow::Result<()> {
    let session = spawn_shell(brushx_command(&["-i"]))?;
    expect_responsive_shell(session, /* expect_prompt */ true)
}

#[test]
fn bare_option_listings_continue_to_stdin() -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::process::Stdio;

    for (args, listing) in [
        (&["-oe"][..], "errexit off"),
        (&["-e", "+o"][..], "set -o errexit"),
        (&["-O", "nullglob", "-O"][..], "nullglob on"),
        (&["-O", "nullglob", "+O"][..], "shopt -s nullglob"),
    ] {
        let mut shell = brushx_command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        writeln!(
            shell.stdin.take().context("piped stdin")?,
            "echo after-listing"
        )?;
        let output = shell.wait_with_output()?;
        assert!(output.status.success(), "{args:?}: {}", output.status);
        let stdout = String::from_utf8(output.stdout)?;
        assert!(
            stdout
                .lines()
                .any(|line| line.split_whitespace().eq(listing.split_whitespace())),
            "{args:?}: {stdout}"
        );
        assert_eq!(stdout.lines().last(), Some("after-listing"));
    }
    Ok(())
}

#[test]
fn startup_monitor_mode_with_controlling_terminal() -> anyhow::Result<()> {
    let mut session = spawn_shell(brushx_command(&[
        "-m",
        "-c",
        "case $- in *m*) echo monitor-on;; *) echo monitor-off;; esac",
    ]))?;
    session.expect("monitor-on")?;
    session.expect(expectrl::Eof)?;
    Ok(())
}

#[test]
fn monitored_command_string_restores_its_terminal() -> anyhow::Result<()> {
    let mut session = spawn_shell(brushx_command(&[
        "-o",
        "monitor",
        "-c",
        r#"sh -c 'printf "child-%s\n" ready'; read -r word; printf "read=%s\n" "$word""#,
    ]))?;
    session.expect("child-ready")?;
    session.send_line("terminal-data")?;
    session.expect("read=terminal-data")?;
    session.expect(expectrl::Eof)?;
    Ok(())
}

#[test]
fn monitored_shell_distinguishes_a_killed_child_from_exit_130() -> anyhow::Result<()> {
    // With a real controlling terminal, the monitored job has its own process
    // group. Only a SIGINT sent to the shell itself can run its INT trap.
    for (command, expected) in [
        (r#"sh -c 'kill -INT "$$"' | true"#, "exit:1\r\n"),
        ("sh -c 'exit 130'", "after:130\r\nexit:0\r\n"),
        (
            r#"sh -c 'kill -INT "$PPID"; kill -INT "$$"'"#,
            "trap:130\r\nafter:130\r\nexit:0\r\n",
        ),
    ] {
        let script =
            format!("trap 'echo trap:$?' INT; trap 'echo exit:$?' EXIT; {command}; echo after:$?");
        let mut session = spawn_shell(brushx_command(&["-o", "monitor", "-c", &script]))?;
        let output = session.expect(expectrl::Eof)?;
        assert_eq!(output.get(0), Some(expected.as_bytes()), "{command}");
    }
    Ok(())
}

/// --noediting uses the terminal's plain line input rather than sending editor queries.
#[test]
fn noediting_reads_without_cursor_position_queries() -> anyhow::Result<()> {
    let mut session = spawn_shell(brushx_command(&["--noediting", "-i"]))?;
    let captures = session.expect(expectrl::Any::boxed(vec![
        Box::new(DEFAULT_PROMPT),
        Box::new("\x1b[6n"),
    ]))?;
    assert_eq!(captures.get(0), Some(DEFAULT_PROMPT.as_bytes()));
    expect_responsive_shell(session, false)
}

#[cfg(all(reedline_backend, minimal_backend))]
#[test]
fn noediting_can_enable_and_disable_emacs_mode_at_runtime() -> anyhow::Result<()> {
    let mut session = spawn_shell(brushx_command(&["--noediting", "-i"]))?;
    session.expect(DEFAULT_PROMPT)?;
    session.send_line("set -o emacs")?;
    session.expect("\x1b[6n")?;
    session.send("\x1b[1;1R")?;
    expect_answering_queries(&mut session, DEFAULT_PROMPT)?;
    session.send("echo OLD; \x01\x0bprintf 'edited:%d\\n' 42\r")?;
    let captures = session.expect("edited:42\r\n")?;
    assert!(!captures.before().windows(5).any(|part| part == b"OLD\r\n"));
    expect_answering_queries(&mut session, DEFAULT_PROMPT)?;

    // Repainting the command also draws the prompt. Wait for its output before
    // checking the next prompt or sending input to the unedited reader.
    session.send_line("set +o emacs; printf 'mode:%d\\n' 42")?;
    session.expect("mode:42\r\n")?;
    let captures = session.expect(expectrl::Any::boxed(vec![
        Box::new(DEFAULT_PROMPT),
        Box::new("\x1b[6n"),
    ]))?;
    assert_eq!(captures.get(0), Some(DEFAULT_PROMPT.as_bytes()));
    expect_responsive_shell(session, false)
}

#[cfg(all(reedline_backend, minimal_backend))]
#[test]
fn default_editor_round_trips_a_bound_commands_buffer() -> anyhow::Result<()> {
    let mut session = spawn_shell(brushx_command(&[]))?;
    expect_answering_queries(&mut session, DEFAULT_PROMPT)?;
    session.send_line(
        r#"widget() { READLINE_LINE="${READLINE_LINE}4"; READLINE_POINT=${#READLINE_LINE}; }; bind -x '"\C-g": widget'; printf 'bound:%d\n' 42"#,
    )?;
    expect_answering_queries(&mut session, "bound:42\r\n")?;
    expect_answering_queries(&mut session, DEFAULT_PROMPT)?;
    session.send("echo result:\x07")?;
    expect_answering_queries(&mut session, "echo result:4")?;
    session.send("2\r")?;
    expect_answering_queries(&mut session, "\r\nresult:42\r\n")?;
    expect_answering_queries(&mut session, DEFAULT_PROMPT)?;
    session.send_line("exit")?;
    session.expect(expectrl::Eof)?;
    Ok(())
}

#[cfg(minimal_backend)]
#[test]
fn stock_prompt_colors_are_part_of_ps1() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut session = spawn_shell(stock_prompt_command(home.path(), true)?)?;
    let prompt_end = session.expect(expectrl::Regex("\x1b\\[1;95m[\\$#]\x1b\\[0m "))?;
    let opening = String::from_utf8_lossy(prompt_end.before());
    assert!(
        opening.contains("\x1b[90m[\x1b[0m\x1b[1;32m"),
        "{opening:?}"
    );
    assert!(
        opening.contains("\x1b[1;34msample repo\x1b[0m\x1b[90m]\x1b[0m"),
        "{opening:?}"
    );

    session.send_line(r#"saved_ps1=$PS1; printf 'SPEC_%s\n' "$saved_ps1"; PS1='custom> '"#)?;
    session.expect(r"SPEC_\[\e[90m\][")?;
    session.expect("custom> ")?;
    session.send_line(r#"PS1="$saved_ps1""#)?;
    session.expect(expectrl::Regex("\x1b\\[1;95m[\\$#]\x1b\\[0m "))?;
    session.send_line("exit")?;
    session.expect(expectrl::Eof)?;
    Ok(())
}

#[cfg(minimal_backend)]
#[test]
fn stock_prompt_respects_terminal_color_settings() -> anyhow::Result<()> {
    for (term, no_color, flags) in [
        ("dumb", None, &[][..]),
        ("xterm-256color", Some("1"), &[][..]),
        ("xterm-256color", None, &["--disable-color"][..]),
    ] {
        let home = tempfile::tempdir()?;
        let mut cmd = stock_prompt_command(home.path(), true)?;
        cmd.env("TERM", term).args(flags);
        if let Some(no_color) = no_color {
            cmd.env("NO_COLOR", no_color);
        }
        let mut session = spawn_shell(cmd)?;
        let prompt = session.expect(expectrl::Regex(r" sample repo\][\$#] "))?;
        assert!(!prompt.before().contains(&0x1b));
        session.send_line(r#"printf 'SPEC_%s\n' "$PS1"; exit"#)?;
        session.expect(r"SPEC_[\u@\h \W]\$ ")?;
        session.expect(expectrl::Eof)?;
    }
    Ok(())
}

#[cfg(minimal_backend)]
#[test]
fn stock_prompt_yields_to_explicit_values() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut cmd = stock_prompt_command(home.path(), true)?;
    cmd.env("PS1", "environment> ");
    expect_prompt_and_exit(cmd, "environment> ")?;

    let rc = home.path().join("startup");
    std::fs::write(&rc, "PS1='startup> '\n")?;
    let mut cmd = stock_prompt_command(home.path(), false)?;
    cmd.arg("--rcfile").arg(rc);
    expect_prompt_and_exit(cmd, "startup> ")?;

    let mut cmd = stock_prompt_command(home.path(), true)?;
    cmd.env("PROMPT_COMMAND", "PS1='hook> '");
    expect_prompt_and_exit(cmd, "hook> ")?;

    let mut cmd = stock_prompt_command(home.path(), true)?;
    cmd.env("PS1", "");
    let mut session = spawn_shell(cmd)?;
    session.send_line(r#"printf 'EMPTY_%s\n' "${PS1+x}:${#PS1}"; exit"#)?;
    let capture = session.expect("EMPTY_x:0")?;
    assert!(!String::from_utf8_lossy(capture.before()).contains("sample repo]"));
    session.expect(expectrl::Eof)?;
    Ok(())
}

#[cfg(minimal_backend)]
#[test]
fn compatibility_modes_keep_their_prompt_initialization() -> anyhow::Result<()> {
    for flag in ["--posix", "--sh"] {
        let home = tempfile::tempdir()?;
        let mut cmd = stock_prompt_command(home.path(), true)?;
        cmd.arg(flag);
        let mut session = spawn_shell(cmd)?;
        session.send_line(r#"printf 'SPEC_%s\n' "$PS1"; exit"#)?;
        session.expect(r"SPEC_\s-\v\$ ")?;
        session.expect(expectrl::Eof)?;
    }
    Ok(())
}

#[test]
fn default_input_backend_displays_styled_stock_prompt() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let mut cmd = stock_prompt_environment(home.path())?;
    cmd.arg("--norc");
    let mut session = spawn_shell(cmd)?;
    expect_answering_queries(&mut session, "\x1b[1;95m")?;
    expect_responsive_shell(session, false)
}

/// The shell invoked with an explicit `-l`, as terminal emulators configured to start
/// login shells do. This is a distinct code path from argv0-based login detection, which
/// `login_shell_via_argv0_shows_prompt` in `interactive_tests.rs` covers.
#[test]
fn default_backend_login_flag_starts_promptly() -> anyhow::Result<()> {
    let session = spawn_shell(brushx_command(&["-l"]))?;
    expect_responsive_shell(session, /* expect_prompt */ true)
}

/// A login shell for a user with no rc/profile files at all (fresh account, minimal
/// container image): startup must not depend on any dotfile existing. Since system-wide
/// profile files may still run and set their own PS1, this asserts on command output
/// rather than a specific prompt string.
#[test]
fn login_flag_with_empty_home_starts_promptly() -> anyhow::Result<()> {
    let empty_home = tempfile::tempdir()?;

    let shell_path = assert_cmd::cargo::cargo_bin!("brushx");
    let mut cmd = std::process::Command::new(shell_path);
    cmd.args(["-l", "--disable-bracketed-paste", "--disable-color"]);
    cmd.env("HOME", empty_home.path());
    cmd.env("TERM", "linux");

    let session = spawn_shell(cmd)?;
    expect_responsive_shell(session, /* expect_prompt */ false)
}

/// The shell started by a wrapper process rather than directly by whatever owns the pty —
/// as happens under `script(1)`, `su`, terminal multiplexers, and nested-shell setups. The
/// shell is then not the pty's session leader and must take terminal ownership from
/// another process group; spawning it directly (as the other tests here and all of
/// `interactive_tests.rs` do) never exercises that transition, since the direct child *is*
/// the session leader and already owns the terminal.
#[test]
fn login_shell_as_grandchild_starts_promptly() -> anyhow::Result<()> {
    let shell_path = assert_cmd::cargo::cargo_bin!("brushx");

    let mut cmd = std::process::Command::new("sh");
    // The trailing `exit $?` keeps `sh` from optimizing the command into an exec, so brushx
    // really runs as a grandchild of the pty session leader. PS1 is set inline since some
    // `sh` implementations drop it from the environment of non-interactive shells.
    cmd.args([
        "-c",
        "PS1='brushx> ' \"$BRUSHX_BIN\" --norc --noprofile --no-config \
         --disable-bracketed-paste --disable-color -l; exit $?",
    ]);
    cmd.env("BRUSHX_BIN", shell_path);
    cmd.env("TERM", "linux");

    let session = spawn_shell(cmd)?;
    expect_responsive_shell(session, /* expect_prompt */ true)
}

//
// Helpers
//

type PtySession = Session<UnixProcess, LogStream<PtyStream, std::io::Stdout>>;

/// Builds a hermetic brushx invocation that, unlike the sessions in `interactive_tests.rs`,
/// leaves the input backend at its default (reedline/crossterm) — the backend real
/// terminal sessions use.
fn brushx_command(extra_args: &[&str]) -> std::process::Command {
    let shell_path = assert_cmd::cargo::cargo_bin!("brushx");

    let mut cmd = std::process::Command::new(shell_path);
    cmd.args([
        "--norc",
        "--noprofile",
        "--no-config",
        "--disable-bracketed-paste",
        "--disable-color",
    ]);
    cmd.args(extra_args);
    cmd.env("PS1", DEFAULT_PROMPT);
    cmd.env("TERM", "linux");
    cmd.env("HISTFILE", "");
    cmd.env("INPUTRC", "/dev/null");

    cmd
}

#[cfg(minimal_backend)]
fn stock_prompt_command(
    home: &std::path::Path,
    skip_rc: bool,
) -> anyhow::Result<std::process::Command> {
    let mut cmd = stock_prompt_environment(home)?;
    cmd.arg("--input-backend=minimal");
    if skip_rc {
        cmd.arg("--norc");
    }
    Ok(cmd)
}

fn stock_prompt_environment(home: &std::path::Path) -> anyhow::Result<std::process::Command> {
    let cwd = home.join("sample repo");
    std::fs::create_dir_all(&cwd)?;
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin!("brushx"));
    cmd.args(["--noprofile", "--no-config", "--disable-bracketed-paste"])
        .current_dir(cwd)
        .env("HOME", home)
        .env("HISTFILE", "")
        .env("TERM", "xterm-256color")
        .env_remove("PS1")
        .env_remove("PROMPT_COMMAND")
        .env_remove("NO_COLOR");
    Ok(cmd)
}

#[cfg(minimal_backend)]
fn expect_prompt_and_exit(cmd: std::process::Command, prompt: &str) -> anyhow::Result<()> {
    let mut session = spawn_shell(cmd)?;
    let capture = session.expect(prompt)?;
    assert!(!capture.before().contains(&0x1b));
    session.send_line("exit")?;
    session.expect(expectrl::Eof)?;
    Ok(())
}

fn spawn_shell(cmd: std::process::Command) -> anyhow::Result<PtySession> {
    let session = Session::spawn(cmd)?;
    let mut session = expectrl::session::log(session, std::io::stdout())?;

    // Enforce a bounded expect timeout so a startup hang fails fast with a clear error
    // instead of relying on the outer test-harness timeout.
    session.set_expect_timeout(Some(STARTUP_TIMEOUT));

    Ok(session)
}

/// Asserts the shell comes up and responds to input within `STARTUP_TIMEOUT`.
fn expect_responsive_shell(mut session: PtySession, expect_prompt: bool) -> anyhow::Result<()> {
    if expect_prompt {
        expect_answering_queries(&mut session, DEFAULT_PROMPT)
            .context("No prompt appeared within the startup timeout")?;
    }

    session.send_line("echo marker $((6*7))")?;
    expect_answering_queries(&mut session, "marker 42")
        .context("Shell did not respond to input within the startup timeout")?;

    session.send_line("exit")?;
    session
        .expect(expectrl::Eof)
        .context("Shell did not exit cleanly")?;

    Ok(())
}

/// Waits for `needle`, answering any cursor-position (DSR) queries the shell's terminal
/// backend emits along the way, as a real terminal emulator would. Without a response the
/// default input backend fails on its own query timeout, which would mask whatever this
/// test is actually trying to observe.
fn expect_answering_queries(session: &mut PtySession, needle: &str) -> anyhow::Result<()> {
    const CURSOR_POSITION_QUERY: &str = "\x1b[6n";

    loop {
        let captures = session.expect(expectrl::Any::boxed(vec![
            Box::new(needle.to_owned()),
            Box::new(CURSOR_POSITION_QUERY.to_owned()),
        ]))?;

        if captures.get(0) == Some(CURSOR_POSITION_QUERY.as_bytes()) {
            // Report the cursor as being at row 1, column 1.
            session.send("\x1b[1;1R")?;
        } else {
            return Ok(());
        }
    }
}
