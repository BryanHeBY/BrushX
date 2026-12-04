# Moving from Brush to BrushX

[Brush](https://github.com/reubeno/brush) is the upstream Rust shell. BrushX
continues that codebase under its own executable, Cargo packages, and release
channels. Both aim to run Bash scripts and configurations. GNU Bash runs
separately as the behavioral reference in the comparison suite.

## Switch the executable

[Install from the BrushX source checkout](../../README.md#get-started), then run
`brushx --version`. Update the absolute path in terminal profiles, login-shell
settings, and automation that invokes `brush`, and use `#!/usr/bin/env brushx`
in scripts that explicitly require BrushX. Existing Bash shebangs can stay as
they are. When selecting a Unix login shell, use the absolute installed path
and add it to the system's list of valid shells if required.

## Move the configuration you want to keep

Brush and BrushX have separate defaults. Copy only the Brush-specific files
you want to use in BrushX. Keep the original files if you use both shells.

| Setting | Brush | BrushX |
|---|---|---|
| User startup commands | `~/.brushrc` | `~/.brushxrc` |
| Default history | `~/.brush_history` | `~/.brushx_history` |
| History lock suffix | `.brush-lock` | `.brushx-lock` |
| Unix TOML configuration | `${XDG_CONFIG_HOME:-$HOME/.config}/brush/config.toml` | `${XDG_CONFIG_HOME:-$HOME/.config}/brushx/config.toml` |
| Windows preferred TOML configuration | `%USERPROFILE%\.config\brush\config.toml` | `%USERPROFILE%\.config\brushx\config.toml` |
| Windows roaming TOML fallback | `%APPDATA%\brush\config.toml` | `%APPDATA%\brushx\config.toml` |
| Readline application condition | `$if brush` | `$if brushx` |
| Readline hint functions | `brush-accept-hint`, `brush-accept-hint-word` | `brushx-accept-hint`, `brushx-accept-hint-word` |
| Shell inspection builtins | `brushctl`, `brushinfo` | `brushxctl`, `brushxinfo` |
| Shell version variable | `BRUSH_VERSION` | `BRUSHX_VERSION` |
| Alternate prompt variable | `BRUSH_PS_ALT` | `BRUSHX_PS_ALT` |
| Version suffix at build time | `BRUSH_VERSION_SUFFIX` | `BRUSHX_VERSION_SUFFIX` |

On Windows, an absolute `XDG_CONFIG_HOME` replaces the default
`%USERPROFILE%\.config` directory. BrushX looks for `brushx\config.toml`
under the chosen directory before using the roaming fallback.

BrushX uses the Bash-compatible startup paths and settings, including
`.bashrc`, `.bash_profile`, `.inputrc`, `PS1`, and `HISTFILE`. Update only the
Brush-specific references inside those files. For TOML locations on each
platform and history-sharing behavior, see [Configuration](../reference/configuration.md).

Use a separate history file for concurrent Brush and BrushX sessions. Each
uses its own lock suffix in portable history write mode.

## Update a Rust embedder

Switch each `brush-*` dependency to its corresponding `brushx-*` package from
the same BrushX revision. Update Rust imports from `brush_*` to `brushx_*`,
including fully qualified paths and type reexports. The line editor's package
is `brushx-reedline` and its Rust library is still `reedline`.

For example, a project that vendors BrushX under `vendor/BrushX` can use these
dependencies.

```toml
[dependencies]
brushx-core = { path = "vendor/BrushX/brushx-core" }
brushx-interactive = { path = "vendor/BrushX/brushx-interactive" }
brushx-shell = { path = "vendor/BrushX/brushx-shell" }
```

Update components that exchange shell and parser types together. Run
`cargo check --all-targets` and your tests after the change.
The [crate API migration index](../reference/migrations.md) records earlier
upstream API differences and the current package transition. See
[Embedding an interactive session](../reference/interactive-host.md) for
examples using the BrushX interfaces.
