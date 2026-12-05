# BrushX

Install this package for the `brushx` command. BrushX is a Bash-compatible shell
and an independent fork of [Brush](https://github.com/reubeno/brush).

```sh
cargo install --locked brushx
brushx --version
brushx -c 'items=(BrushX Bash Rust); printf "%s\n" "${items[@]}"'
```

The command runs the same shell as `brushx-shell`. Rust hosts looking for the
invocation API can depend on `brushx-shell`.

[Prebuilt binaries](https://github.com/BryanHeBY/BrushX/releases) · [Configuration](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/configuration.md) · [Bash compatibility](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/compatibility.md)
