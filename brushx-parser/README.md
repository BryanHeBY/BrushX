# brushx-parser

Tokenize and parse Bash and POSIX shell syntax into source-located Rust ASTs.
Add this crate when analyzing shell scripts or providing editor tooling.

```sh
cargo add brushx-parser
```

```rust
use brushx_parser::{Parser, ParserOptions};

let mut parser = Parser::new(b"echo hello\n".as_slice(), &ParserOptions::default());
let program = parser.parse_program().expect("valid shell input");
assert_eq!(program.complete_commands.len(), 1);
```

The `serde` feature supports serializing the syntax tree.

[Parsing and serialization examples](https://github.com/BryanHeBY/BrushX/blob/main/docs/reference/examples.md) · [API migrations](https://github.com/BryanHeBY/BrushX/blob/main/brushx-parser/MIGRATIONS.md)
