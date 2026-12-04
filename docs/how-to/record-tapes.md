# Record BrushX demos

The [BrushX tapes](../demos/README.md#record-these-demos) are interactive scripts
for the [VHS terminal recorder](https://github.com/charmbracelet/vhs). Install
VHS and its terminal and video dependencies using the VHS install instructions.
The optional `fzf` tape needs a version that supports `fzf --bash`.

Run these commands from the BrushX checkout. Both tapes find the just-built
`brushx` on `PATH` and write their recordings to the temporary directory.

```sh
repo=$PWD
cargo build --locked -p brushx-shell --bin brushx
output=$(mktemp -d)
(
  cd "$output" || exit
  export PATH="$repo/target/debug:$PATH"
  vhs "$repo/docs/demos/demo.tape"
  # If fzf is installed, record the optional integration separately.
  # vhs "$repo/docs/demos/fzf.tape"
)
printf '%s\n' "$output"
```

The basic tape writes `brushx-demo.gif`. The optional tape writes
`brushx-fzf.gif`. Both open a clean BrushX session and keep history in memory
so the recording leaves your history file untouched.

The README uses a checked-in PNG. To capture an updated image with VHS, add a
temporary `Screenshot brushx-terminal.png` command when the desired frame is
visible. Inspect the frame and replace [`brushx-terminal.png`](../demos/brushx-terminal.png)
with it. Using a sample `PS1` in a public recording keeps local user and host
names out of the image.
