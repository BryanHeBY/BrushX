# API migration from Brush to BrushX (unreleased)

This transition applies to Rust consumers of upstream `brush-core` moving to
`brushx-core`. The upstream baseline for this fork is
[`brush-core` 0.6.0](https://docs.rs/brush-core/0.6.0/brush_core/).
See the [crate migration index](https://github.com/BryanHeBY/BrushX/blob/main/brushx-core/MIGRATIONS.md)
for earlier upstream transitions.

## Change the package and import path

Use the `brushx-core` package and the `brushx_core` Rust path. Apply the same
package and import migration to the other BrushX crates your application uses.
For a vendored checkout under `vendor/BrushX`, the new dependency looks like
this.

```toml
[dependencies]
brushx-core = { path = "vendor/BrushX/brushx-core" }
```

An import such as `use brush_core::Shell` becomes `use brushx_core::Shell`.
Update Rust imports, fully qualified paths, and exported types together.
Cargo treats the old and new packages as different crates. Update dependencies
across components that exchange shell types, register builtins, or share an
execution context.

```rust
use brushx_core::Shell;

async fn create_shell() -> Result<Shell, brushx_core::Error> {
    Shell::builder().build().await
}
```

Run `cargo check --all-targets` and your integration tests after changing the
dependency. Check that components exchanging shell types resolve to the same
BrushX revision. For executable names, startup files, and shell variables, see
[Moving from Brush to BrushX](https://github.com/BryanHeBY/BrushX/blob/main/docs/how-to/migrate-from-brush.md).

## Rename the history hint input functions

In constructors and match arms for `brushx_core::interfaces::InputFunction`,
replace `InputFunction::BrushAcceptHint` with `InputFunction::BrushXAcceptHint`
and `InputFunction::BrushAcceptHintWord` with
`InputFunction::BrushXAcceptHintWord`. Update any stored Readline function
names to the BrushX spellings as well. The first function accepts the entire
history hint, and the second accepts one word.

```rust
use brushx_core::interfaces::InputFunction;

assert_eq!(InputFunction::BrushXAcceptHint.to_string(), "brushx-accept-hint");
assert!(matches!(
    "brushx-accept-hint-word".parse::<InputFunction>(),
    Ok(InputFunction::BrushXAcceptHintWord)
));
```
