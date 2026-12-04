# API migrations

Moving from upstream Brush to `brushx-parser`? Start with the version in
your `Cargo.lock` and read each transition between it and your target package.

| From | To | Guide |
|---|---|---|
| `brush-parser` 0.5.0 | `brushx-parser` (unreleased) | [BrushX migration](migrations/unreleased.md) |
| `brush-parser` 0.4.0 | `brush-parser` 0.5.0 | [Historical upstream migration](migrations/0.5.0.md) |

The current transition is also rendered in crate-level rustdoc with runnable
examples. Historical guides use the upstream package and import names.
