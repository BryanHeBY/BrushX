# Brand assets

The [BrushX mark](brand/brushx-mark.svg) joins a lowercase `b` and `x` into
one white shape on a deep green rounded square. Use **BrushX** as the text
wordmark alongside it. The Windows executable uses the same mark in its
[icon resource](../../brushx-shell/resources/brushx.ico).

After editing the SVG, run `python3 scripts/update-windows-icon.py` from the
repository root with `rsvg-convert` available. The script regenerates the
multi-size icon in both application packages so each can be built on its own.

The older `brush-*` wordmarks, mascot, and [screenshot](brush-screenshot.png)
come from [upstream Brush](https://github.com/reubeno/brush) and document the
project's origin. See [BrushX demos](../demos/README.md) for current terminal
examples.
