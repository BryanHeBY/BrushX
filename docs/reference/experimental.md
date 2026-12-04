# Experimental Features

`brushx` ships several features that are intentionally marked as
**experimental**. They are usable today, but their interface or behavior
may evolve based on feedback before being stabilized. This page is the
canonical index of what's currently experimental and how to opt in.

Experimental features fall into two categories:

1. **Build-time experiments** — additional functionality gated behind
   Cargo feature flags. To get them, you build `brushx-shell` with the
   relevant feature(s) enabled.
2. **Run-time experiments** — features that ship in standard builds but
   are off by default and enabled through configuration.

> Names, defaults, and semantics of experimental features may change
> between releases.

---

## Build-time experiments (Cargo features)

These are flags on the `brushx-shell` crate. You can enable them
individually, or pull in the whole set with the umbrella `experimental`
feature. Run the install commands from a BrushX source checkout.

```bash
# Enable everything experimental
cargo install --path brushx-shell --locked --features experimental

# Or pick and choose
cargo install --path brushx-shell --locked --features experimental-bundled-coreutils
```

### `experimental-bundled-coreutils`

Bundles a configurable subset of [`uutils/coreutils`](https://github.com/uutils/coreutils)
implementations directly into `brushx-shell` as builtins. Useful when:

- shipping `brushx` into containers, embedded systems, or other
  environments where a standalone coreutils package is inconvenient or
  unavailable,
- distributing a single self-contained `brushx` binary that doesn't
  rely on host utilities being present.

When enabled (via the umbrella `experimental` feature, or directly), the
full set of supported utilities is bundled. When building the
`brushx-coreutils-builtins` crate directly, individual utilities can be
selected via `coreutils.<name>` features (e.g., `coreutils.cat`,
`coreutils.ls`); the `coreutils.all` feature enables all of them.

Bundled utilities run in-process and take precedence over external
executables of the same name on `PATH` when invoked unqualified. As with
any builtin, you can bypass the in-process implementation with
`command <name>` or by giving an explicit path.

### `experimental-builtins`

Pulls in the [`brushx-experimental-builtins`](../../brushx-experimental-builtins)
crate, which provides additional builtins that are too new or too
narrow-purpose to ship in the default builtin set. Currently this
includes:

- **`save`** — serializes the current shell state to JSON on stdout.
  Primarily intended for debugging and tooling. ⚠️ The serialized state
  may include sensitive information (variable values, command history,
  environment).

### `experimental-load`

Enables `serde`-based serialization support in `brushx-core`, and adds a
`--load <FILE>` command-line flag that restores shell state from a JSON
file previously produced by the experimental [`save`](#experimental-builtins)
builtin (or by other tooling that emits the same format). State loaded
this way overrides non-UI command-line options. Useful for tooling
built on top of `brushx-core` that wants to snapshot or transfer shell
state.

### `experimental-parser`

Switches on the in-development [`winnow`](https://crates.io/crates/winnow)-based
parser scaffolding in `brushx-parser`, and adds an `--experimental-parser`
command-line flag that selects it at runtime. This parser is not yet the
production parser; the existing PEG parser remains the default. Enable
this only if you're contributing to or experimenting with the parser
work.

---

## Run-time experiments (configuration)

These features ship in standard builds but are off by default. Each one
can be enabled either through the optional [TOML configuration
file](configuration.md) (under the `[experimental]` section, persistent
across sessions) or through a command-line flag at startup (one-shot).

When both are specified, command-line flags take precedence over the
configuration file.

```toml
[experimental]
zsh-hooks = true
terminal-shell-integration = true
```

| Feature | TOML setting (`[experimental]`) | Command-line flag |
|---------|---------------------------------|-------------------|
| zsh-style hooks | `zsh-hooks = true` | `--enable-zsh-hooks` |
| Terminal shell integration | `terminal-shell-integration = true` | `--enable-terminal-integration` |

### `zsh-hooks`

Enables zsh-style `precmd` and `preexec` hook functions, registered through
the `precmd_functions` and `preexec_functions` arrays. This is what prompt
frameworks, command timers, and history tools expect; in stock bash the
same effect requires `DEBUG`/`PROMPT_COMMAND` plumbing.

BrushX implements the hooks natively, with bash semantics, taking
[bash-preexec](https://github.com/rcaloras/bash-preexec) as the reference for
what the hooks mean in a bash shell. It also claims bash-preexec's inclusion
guards, so an integration that sources bash-preexec (or inlines a copy of it,
as atuin does) finds it already loaded and leaves the hooks to BrushX rather
than dispatching them a second time.

Enable persistently with `zsh-hooks = true` under `[experimental]` in
`config.toml`, or per-invocation with `brushx --enable-zsh-hooks`.

See [zsh-style hooks](zsh-hooks.md) for the full contract: what each hook
sees, which entries are dispatched, and where BrushX differs from zsh and
from bash-preexec.

### `terminal-shell-integration`

Emits standard terminal shell-integration escape sequences (semantic
prompt and command boundary marking) that modern terminal emulators —
including VS Code, iTerm2, WezTerm, and others — use to enable features
like command navigation, exit-status display, and selective output
copying. On Unix, BrushX also reports its current working directory
before each prompt using OSC 7 in terminals that support it, including
Herdr. This setting is off by default.

Enable persistently with `terminal-shell-integration = true` under
`[experimental]` in `config.toml`, or per-invocation with
`brushx --enable-terminal-integration`.

---

## Reporting feedback

Experimental features are the place where your feedback is most valuable
— they exist precisely because we want to iterate on them before
stabilizing. If you try one and find a rough edge, missing capability,
or behavior that surprises you, please [file an
issue](https://github.com/BryanHeBY/BrushX/issues).
