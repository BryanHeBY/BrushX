# brushx-clap-adapter

Implement BrushX builtins using [clap](https://docs.rs/clap) for arguments and
help. Derive `clap::Parser` on the builtin argument type and use
`impl_parse_args!` to connect it to the core builtin contract.

[Adapter examples](https://github.com/BryanHeBY/BrushX/blob/main/brushx-clap-adapter/src/lib.rs)
