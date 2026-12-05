# brushx-core

Embed a Bash-compatible shell engine in a Rust application. This crate owns
shell state, expansion, execution, job control, and programmable completion.

```sh
cargo add brushx-core
```

Inside an async function, create a shell and run a program:

```rust
let mut shell = brushx_core::Shell::builder().build().await?;
let result = shell
    .run_string("answer=42", &brushx_core::SourceInfo::default(), &shell.default_exec_params())
    .await?;
assert!(result.is_success());
```

Use `brushx-builtins` to register standard builtins, or `brushx-interactive`
for line editing.

[Embedding examples](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/examples.md) · [API migrations](https://github.com/BryanHeBY/BrushX/blob/main/brushx-core/MIGRATIONS.md)
