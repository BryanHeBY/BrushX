# brushx-interactive

Add prompts, history navigation, programmable completion, and line editing
to a BrushX session. Use `InteractiveShell` with an input backend.

```sh
cargo add brushx-interactive --features hosted-session,reedline
```

The opt-in `hosted-session` feature exposes session events, input snapshots,
and editor actions for Rust hosts. Choose the `reedline`, `vt`, `basic`, or
`minimal` backend for the target and interaction you need.

```rust
use brushx_interactive::{InteractiveOptions, InteractiveShell, session::SessionExtensions};

// Given a shared shell and an initialized input backend:
let extensions = SessionExtensions::new();
let mut shell_ui = InteractiveShell::new(&shell, &mut backend, &InteractiveOptions::default())?
    .with_extensions(extensions.clone());
shell_ui.run_interactively().await?;
```

[Interactive host guide](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/interactive-host.md)
