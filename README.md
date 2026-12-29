<h1><img src="https://raw.githubusercontent.com/BryanHeBY/BrushX/main/docs/extras/brand/brushx-mark.svg" width="44" height="44" alt="" align="absmiddle"> BrushX</h1>

[![CI](https://github.com/BryanHeBY/BrushX/actions/workflows/ci.yaml/badge.svg?branch=main)](https://github.com/BryanHeBY/BrushX/actions/workflows/ci.yaml)

BrushX is a Bash-compatible shell and embeddable Rust engine. It is an
independent fork of [Brush](https://github.com/reubeno/brush) with its own
executable, packages, and releases. GNU Bash 5.3+ is the reference for
compatibility testing.

[Install](#get-started) · [Demos](https://github.com/BryanHeBY/BrushX/blob/main/docs/demos/README.md) ·
[Configuration](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/configuration.md) ·
[Compatibility](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/compatibility.md) ·
[Migration from Brush](https://github.com/BryanHeBY/BrushX/blob/main/docs/how-to/migrate-from-brush.md) ·
[Documentation](https://github.com/BryanHeBY/BrushX/blob/main/docs/README.md)

[![BrushX running an array and a pipeline, with syntax highlighting on the command being edited](https://raw.githubusercontent.com/BryanHeBY/BrushX/main/docs/demos/brushx-terminal.png)](https://github.com/BryanHeBY/BrushX/blob/main/docs/demos/README.md)

## Get started

Install the released command with [Cargo](https://rustup.rs/). Prebuilt archives
for Linux and Windows are available under
[BrushX releases](https://github.com/BryanHeBY/BrushX/releases). Use Cargo to
install on macOS while prebuilt macOS releases are paused.

```sh
cargo install --locked brushx
brushx --version
```

To build and install from a checkout, run:

```sh
git clone https://github.com/BryanHeBY/BrushX.git
cd BrushX
cargo install --path brushx-shell --locked
brushx --version
brushx -c 'items=(BrushX Bash Rust); printf "%s\n" "${items[@]}"'
```

Start an interactive shell with `brushx` or run a script with
`brushx ./script.sh`. For development builds and target support, see
[How to build](https://github.com/BryanHeBY/BrushX/blob/main/docs/how-to/build.md).

## Use the shell

- **Existing shell setup.** BrushX supports Bash startup files, aliases,
  functions, `PS1`, and `PROMPT_COMMAND`. Use
  `~/.brushxrc` for BrushX-specific startup commands.
- **Interactive editing.** The default terminal prompt shows the current
  directory in brackets. Reedline supports live syntax highlighting, history
  suggestions, and programmable completion. See the
  [configuration reference](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/configuration.md).
- **Scripts and jobs.** Run pipelines, redirections, arrays, and common Bash
  options. Suspend and resume foreground jobs, or wait for a background job
  with `wait -n`.
- **Optional integration.** Enable zsh-style hooks and terminal integration
  through the [experimental settings](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/experimental.md).

See the [compatibility reference](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/compatibility.md) for partial
features and known gaps.

## Build with the engine

The shell executable uses the same crates available to Rust embedders.
Create a shell, run a command, and inspect its result.

```rust
let mut shell = brushx_core::Shell::builder().build().await?;

let result = shell
    .run_string(
        r#"greet() { echo "Hello, $1!"; }; greet world"#,
        &brushx_core::SourceInfo::default(),
        &shell.default_exec_params(),
    )
    .await?;

assert!(result.is_success());
```

| Crate | Role |
|---|---|
| [`brushx-core`](https://github.com/BryanHeBY/BrushX/blob/main/brushx-core) | Shell runtime with expansion, execution, jobs, and completion |
| [`brushx-parser`](https://github.com/BryanHeBY/BrushX/blob/main/brushx-parser) | Bash and POSIX shell tokenizer and parser, with optional serde support |
| [`brushx-builtins`](https://github.com/BryanHeBY/BrushX/blob/main/brushx-builtins) | Standard shell builtins |
| [`brushx-interactive`](https://github.com/BryanHeBY/BrushX/blob/main/brushx-interactive) | Line editing, highlighting, history suggestions, and interactive host APIs |
| [`brushx-shell`](https://github.com/BryanHeBY/BrushX/blob/main/brushx-shell) | Command-line application and shared shell invocation parsing |

The [embedding examples](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/examples.md) include custom Rust
builtins, shell function calls, and syntax tree serialization. The
[interactive host guide](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/interactive-host.md) covers session
events, host prompts, versioned editor updates, and command execution.

## Compatibility and contributions

The [Bash comparison suite](https://github.com/BryanHeBY/BrushX/blob/main/brushx-shell/tests/cases) compares output, exit
status, and filesystem effects. [End-to-end tests](https://github.com/BryanHeBY/BrushX/blob/main/e2e) exercise real shell
integrations such as bash-completion, fzf, and Atuin. See
[Contributing](https://github.com/BryanHeBY/BrushX/blob/main/CONTRIBUTING.md) and [How to run tests](https://github.com/BryanHeBY/BrushX/blob/main/docs/how-to/run-tests.md)
to get started. For differences from Bash, please include a small reproduction
in a [compatibility issue](https://github.com/BryanHeBY/BrushX/issues/new?template=compatibility-bug.yml).

## Credits

BrushX builds on [Brush](https://github.com/reubeno/brush), created by
Reuben Olinsky and developed by the
[Brush contributors](https://github.com/reubeno/brush/graphs/contributors).
The line editor builds on [Reedline](https://github.com/nushell/reedline).
Other dependencies include [winnow-args](https://github.com/lu-zero/winnow-args),
[fancy-regex](https://github.com/fancy-regex/fancy-regex),
[Tokio](https://github.com/tokio-rs/tokio), and
[nix](https://github.com/nix-rust/nix).

BrushX is distributed under the [MIT license](https://github.com/BryanHeBY/BrushX/blob/main/LICENSE).
