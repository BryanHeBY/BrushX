"""Serve the installer test fixtures from disk instead of the network."""

import json
import os
import sys
from pathlib import Path


def main(args):
    responses = json.loads(Path(os.environ["INSTALLER_FIXTURES"]).read_text())
    response = responses.get(args[-1])
    if response is None:
        return 22  # curl's HTTP error exit status

    body = response["text"].encode() if "text" in response else Path(response["path"]).read_bytes()
    if "-w" in args or "-o" not in args:
        sys.stdout.buffer.write(body)
    else:
        Path(args[args.index("-o") + 1]).write_bytes(body)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
