# API migration from `brushx-interactive` 0.1.1 to unreleased

This guide uses [`brushx-interactive` 0.1.1](https://docs.rs/brushx-interactive/0.1.1/brushx_interactive/struct.UIOptions.html)
as its baseline. See the [crate migration index](https://github.com/BryanHeBY/BrushX/blob/main/brushx-interactive/MIGRATIONS.md)
for all transitions.

## Update exhaustive `UIOptions` literals and patterns

Exhaustive `brushx_interactive::UIOptions` literals now require
`fill_submitted_input_background: false`. Prefer the builder or a struct update
for code that sets only a few fields. Add `..` to destructuring patterns that
only use selected fields.

```rust
use brushx_interactive::UIOptions;

let options = UIOptions {
    italics: true,
    ..UIOptions::default()
};
let UIOptions { italics, .. } = options;
assert!(italics);
```

Existing builder and struct-update calls already get the default of `false`.
To opt in, call `.fill_submitted_input_background(true)` on the builder. Reedline
uses the theme's `input.background` for blank cells on a submitted input row.
Run `cargo check` with the features your host uses to find any exhaustive
literals and patterns that need updating.
