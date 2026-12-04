#!/usr/bin/env python3
"""Generate both Windows icon resources from the BrushX SVG mark."""

import struct
import subprocess
from pathlib import Path


def make_icon(mark: Path) -> bytes:
    sizes = (16, 24, 32, 48, 64, 128, 256)
    images = []
    for size in sizes:
        dimension = str(size)
        render = subprocess.run(
            ["rsvg-convert", "-w", dimension, "-h", dimension, str(mark)],
            check=True,
            stdout=subprocess.PIPE,
        )
        images.append(render.stdout)

    # Windows icons can store PNG frames directly. A zero dimension means 256.
    header = struct.pack("<HHH", 0, 1, len(images))
    entry = struct.Struct("<BBBBHHII")
    offset = len(header) + entry.size * len(images)
    directory = bytearray()
    for size, image in zip(sizes, images):
        dimension = size if size < 256 else 0
        directory.extend(entry.pack(dimension, dimension, 0, 0, 1, 32, len(image), offset))
        offset += len(image)

    return header + bytes(directory) + b"".join(images)


def main() -> None:
    repo = Path(__file__).resolve().parent.parent
    icon = make_icon(repo / "docs/extras/brand/brushx-mark.svg")
    for package in ("brushx-shell", "brushx"):
        (repo / package / "resources/brushx.ico").write_bytes(icon)


if __name__ == "__main__":
    main()
