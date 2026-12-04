# API migrations

Moving from upstream Brush to `brushx-core`? Start with the version in
your `Cargo.lock` and read each transition between it and your target package.

| From | To | Guide |
|---|---|---|
| `brush-core` 0.6.0 | `brushx-core` (unreleased) | [BrushX migration](migrations/unreleased.md) |
| `brush-core` 0.5.0 | `brush-core` 0.6.0 | [Historical upstream migration](migrations/0.6.0.md) |

The current transition is also rendered in crate-level rustdoc with runnable
examples. Historical guides use the upstream package and import names.
