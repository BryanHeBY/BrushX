# brushx-shell

This package provides the BrushX command implementation and the
`invocation::ShellInvocation` API for applications that share its argument
parsing, command source, and startup policy. Install `brushx` for the end-user
command or add `brushx-shell` to embed its invocation API.

```sh
cargo add brushx-shell
```

The default input backends are selected for the target. Applications can choose
specific backends with the `minimal`, `basic`, `reedline`, and `vt` features.

[Invocation API](https://github.com/BryanHeBY/BrushX/blob/main/brushx-shell/src/invocation.rs) · [Embedding examples](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/examples.md)
