"""Exercise BrushX's virtual drive root through its native Windows line editor."""
import argparse
import os
from pathlib import Path
from queue import Empty, Queue
import re
from tempfile import TemporaryDirectory
from threading import Event, Thread
from time import monotonic

from winpty import PtyProcess

ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
STYLED_COMMAND = re.compile(r"(?:\x1b\[[0-9;]+m)+echo")
STYLED_ARGUMENT = re.compile(r"(?:\x1b\[[0-9;]+m)+'brushx-color-probe'")


class Terminal:
    """Bounded ConPTY reads, including the cursor query used by the line editor."""

    def __init__(self, argv, cwd, env):
        self.child = PtyProcess.spawn(argv, cwd=str(cwd), env=env, dimensions=(24, 120))
        self.output = Queue()
        self.closing = Event()
        self.reader = Thread(target=self._read, daemon=True)
        self.reader.start()

    def _read(self):
        try:
            while text := self.child.read():
                self.output.put(text)
        except (EOFError, OSError) as error:
            if not self.closing.is_set():
                self.output.put(error)

    def take(self, predicate, timeout=5):
        end = monotonic() + timeout
        output = ""
        while monotonic() < end:
            try:
                chunk = self.output.get(timeout=0.08)
            except Empty:
                continue
            if isinstance(chunk, BaseException):
                raise AssertionError(f"terminal closed early: {output[-1200:]!r}") from chunk
            cursor_size_before = output.count("\x1b[6n")
            output += chunk
            for _ in range(output.count("\x1b[6n") - cursor_size_before):
                self.child.write("\x1b[1;1R")
            if predicate(output):
                return output
        raise AssertionError(f"terminal predicate failed: {output[-1600:]!r}")

    def text(self, text):
        return self.take(lambda output: text in ANSI.sub("", output))

    def key(self, value):
        self.child.write(value)

    def send(self, command):
        self.key(command + "\r")

    def close(self):
        self.closing.set()
        if self.child.isalive():
            try:
                self.send("exit")
            except (EOFError, OSError):
                pass
            self.reader.join(timeout=0.5)
        if self.child.isalive():
            self.child.close(force=True)
        self.reader.join(timeout=0.2)


def line(text, value):
    return value in ANSI.sub("", text).replace("\r", "").splitlines()


def verify(exe, directory, enabled):
    rc = directory / "startup.sh"
    rc.write_text(
        """PS1='native-fixture> '
PROMPT_COMMAND=': >/dev/null'
trap 'timestamp=$(cmd.exe /d /c echo 1)' DEBUG
PS0='${prompt_time:$((prompt_time="$(cmd.exe /d /c echo 1)",0)):0}'
printf 'startup:%s\\n' loaded
""",
        encoding="utf-8",
    )
    cfg = directory / "config.toml"
    flag = str(enabled).lower()
    cfg.write_text(
        "[windows]\n"
        f"virtual-drive-root = {flag}\n"
        "path-display-separator = '/'\n"
        r"virtual-root-prompt = 'root-fixture \w> '" "\n",
        encoding="utf-8",
    )
    drive = directory.drive.removesuffix(":")
    slug = drive.lower()
    environment = os.environ.copy()
    environment.pop("NO_COLOR", None)
    environment.update(
        TERM="xterm-256color",
        COLORTERM="truecolor",
        HISTFILE=str(directory / "history"),
    )
    terminal = Terminal(
        [str(exe), "--noprofile", "--config", str(cfg), "--rcfile", str(rc)],
        directory,
        environment,
    )
    try:
        loaded = terminal.text("native-fixture>")
        assert line(loaded, "startup:loaded"), loaded
        terminal.send("cd /")
        if not enabled:
            screen = terminal.text("native-fixture>")
            assert "root-fixture" not in ANSI.sub("", screen), screen
            return

        screen = terminal.text("root-fixture />")
        assert "brushx:/$" not in screen, screen
        terminal.key("echo 'brushx-color-probe'")
        terminal.take(lambda text: STYLED_COMMAND.search(text) and STYLED_ARGUMENT.search(text))
        terminal.key("\x15")
        terminal.send(
            "if : >/dev/null; then printf 'redirect:%s\\n' ok; fi; pwd; ls; compgen -d -- /"
        )
        printed = terminal.take(
            lambda text: line(text, "redirect:ok") and line(text, "/")
            and line(text, slug) and (line(text, "/" + slug) or line(text, "/" + slug + "/"))
        )
        for diagnostic in (
            "arithmetic evaluation error",
            "cannot contain NULs",
            "failed to redirect",
            "working directory does not exist",
        ):
            assert diagnostic not in printed, printed
        terminal.send(f"cd /{slug}; pwd; pwd -P")
        results = terminal.take(
            lambda text: sum(
                record.casefold() == f"{drive}:/".casefold()
                for record in ANSI.sub("", text).replace("\r", "").splitlines()
            ) >= 2
        )
        assert "root-fixture" not in ANSI.sub("", results).splitlines()[-1], results
        terminal.send("cd /")
        terminal.text("root-fixture />")
        terminal.send("cd ~")
        terminal.text("native-fixture>")
    finally:
        terminal.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("brushx", type=lambda path: Path(path).resolve(strict=True))
    args = parser.parse_args()
    for enabled in (True, False):
        with TemporaryDirectory(prefix="brushx-win-root-") as folder:
            verify(args.brushx, Path(folder), enabled)
    print("Native Windows virtual-root regression passed.")


if __name__ == "__main__":
    main()
