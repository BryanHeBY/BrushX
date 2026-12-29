# API migrations

Moving from upstream Brush to `brushx-parser`? Start with the version in
your `Cargo.lock` and read each transition between it and your target package.

| From | To | Guide |
|---|---|---|
| `brushx-parser` 0.1.1 | `brushx-parser` 0.1.2 | [Parser behavior changes](migrations/0.1.2.md) |
| `brushx-parser` 0.5.0 | `brushx-parser` 0.1.0 | [BrushX migration](migrations/0.1.0.md) |
| `brush-parser` 0.4.0 | `brushx-parser` 0.5.0 | [Historical upstream migration](migrations/0.5.0.md) |

The current transition is also rendered in crate-level rustdoc with runnable
examples. Historical guides use the upstream package and import names.
