# API migration from Brush to BrushX (unreleased)

This transition applies to Rust consumers of upstream `brush-parser` moving
to `brushx-parser`. The upstream baseline for this fork is
[`brush-parser` 0.5.0](https://docs.rs/brush-parser/0.5.0/brush_parser/).
See the [crate migration index](https://github.com/BryanHeBY/BrushX/blob/main/brushx-parser/MIGRATIONS.md)
for earlier upstream transitions.

## Change the package and import path

Use the `brushx-parser` package and the `brushx_parser` Rust path. For a
vendored checkout under `vendor/BrushX`, the new dependency looks like this.

```toml
[dependencies]
brushx-parser = { path = "vendor/BrushX/brushx-parser" }
```

An import such as `use brush_parser::tokenize_str` becomes
`use brushx_parser::tokenize_str`. Update public type paths and any other
dependencies that hand the parser's AST or token types to your code.
Cargo treats the old and new packages as different crates.

```rust
use brushx_parser::tokenize_str;

assert!(tokenize_str("echo hello").is_ok());
```

Run `cargo check --all-targets` and your parser tests. For features such as
`serde` or diagnostics, include the feature combinations your callers use.
