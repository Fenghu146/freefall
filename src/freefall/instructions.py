"""The user's standing instructions: preferences the model follows in every app.

OpenAI Skydive calls these Custom instructions. They are the user's own words
("Use Apple Mail for email", "Always answer in French"), kept in one
owner-only JSON file in the data folder (~/.freefall/instructions.json). They
are sent with every planner turn as the user's preferences, fenced as untrusted
data like per-app notes, and they never change the safety rules: the prompt
says so, and the gate, confirmations and modes do not read them at all.

Per-app notes (app_notes.py) are separate: those reach the model only while
their app is the one in use.
"""

from __future__ import annotations

import json
import os
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

try:
    import fcntl
except ImportError:  # Windows: msvcrt.locking below instead
    fcntl = None
try:
    import msvcrt
except ImportError:  # macOS and Linux: fcntl.flock above
    msvcrt = None

LOCK_WAIT_S = 10.0  # how long a writer waits for another one on Windows
# Windows: another program can hold the file open for a moment (a reader, a
# virus scan); renaming over it or deleting it is retried then.
SHARING_RETRY_S = (0.001, 0.004, 0.016, 0.032, 0.064)

FILE_NAME = "instructions.json"
MAX_LINES = 10
MAX_CHARS = 300  # per line
MAX_TOTAL_CHARS = 1_500  # all lines together, as one prompt block


def _lock_windows(fd: int) -> None:
    """The Windows equivalent of flock here: lock the first byte of the lock
    file. LK_NBLCK fails at once while another writer (a process, or another
    handle in this one) holds it, so wait with short sleeps, up to LOCK_WAIT_S."""
    deadline = time.monotonic() + LOCK_WAIT_S
    while True:
        os.lseek(fd, 0, os.SEEK_SET)
        try:
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
            return
        except OSError:
            if time.monotonic() >= deadline:
                raise InstructionsError("another program kept the instructions locked; try again") from None
            time.sleep(0.01)


def _while_shared(op):
    """Run `op`, retrying when Windows says another program has the file open
    (winerror 5 or 32); any other error is raised at once."""
    for delay in SHARING_RETRY_S:
        try:
            return op()
        except PermissionError as exc:
            if getattr(exc, "winerror", None) not in (5, 32):
                raise
            time.sleep(delay)
    return op()


class InstructionsError(ValueError):
    """An instruction the store refuses, or a file it will not overwrite."""


def _check_line(line: str) -> str:
    if not isinstance(line, str) or not line.strip():
        raise InstructionsError("instruction is empty")
    line = line.strip()
    if not line.isprintable():
        raise InstructionsError("an instruction is one line of plain text")
    if len(line) > MAX_CHARS:
        raise InstructionsError(f"an instruction is at most {MAX_CHARS} characters")
    return line


def _checked(lines: list[str]) -> list[str]:
    """Every line checked, the count and total caps enforced; the list to keep."""
    if not isinstance(lines, list):
        raise InstructionsError("instructions must be a list of lines")
    out: list[str] = []
    for line in lines:
        out.append(_check_line(line))
    if len(out) > MAX_LINES:
        raise InstructionsError(f"instructions are kept to at most {MAX_LINES} lines; remove one first")
    if sum(len(line) for line in out) > MAX_TOTAL_CHARS:
        raise InstructionsError(
            f"instructions are kept to at most {MAX_TOTAL_CHARS} characters in all; remove one first"
        )
    return out


class Instructions:
    def __init__(self, path: str | Path):
        self.path = Path(path).expanduser()

    @classmethod
    def in_data_dir(cls, data_dir: str | Path) -> Instructions:
        return cls(Path(data_dir).expanduser() / FILE_NAME)

    # ------------------------------------------------------------------ read
    def _read(self) -> list[str]:
        """The stored instructions; raises InstructionsError when unreadable."""
        try:
            raw = json.loads(self.path.read_text(encoding="utf-8"))
        except FileNotFoundError:
            return []
        except (OSError, ValueError) as exc:
            raise InstructionsError(f"cannot read {self.path}: {exc}") from exc
        version = raw.get("version", 1) if isinstance(raw, dict) else None
        lines = raw.get("lines") if isinstance(raw, dict) else None
        if not isinstance(lines, list) or type(version) is not int or version != 1:
            raise InstructionsError(f"cannot read {self.path}: no instructions list")
        # The file can be edited by hand: keep only what the caps allow.
        out: list[str] = []
        total = 0
        for line in lines:
            if len(out) >= MAX_LINES:
                break
            try:
                line = _check_line(line)
            except InstructionsError:
                continue
            if total + len(line) > MAX_TOTAL_CHARS:
                break
            out.append(line)
            total += len(line)
        return out

    def lines(self) -> list[str]:
        """The instructions for the planner prompt. Never raises: a broken
        file means no instructions, not a failed task."""
        try:
            return self._read()
        except InstructionsError:
            return []

    def all(self) -> list[str]:
        """The stored instructions; raises InstructionsError when unreadable."""
        return self._read()

    # ----------------------------------------------------------------- write
    @contextmanager
    def _locked(self):
        """One writer at a time (the app and a terminal can both change the
        file): an exclusive lock on a lock file next to it for the whole
        read-modify-write, flock on macOS and Linux and msvcrt.locking on
        Windows. Writes go through a unique temp file and an atomic replace,
        so a reader never sees half a file."""
        self.path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        fd = os.open(self.path.with_name(self.path.name + ".lock"), os.O_CREAT | os.O_RDWR, 0o600)
        try:
            if fcntl is not None:
                fcntl.flock(fd, fcntl.LOCK_EX)
                yield
            elif msvcrt is not None:
                _lock_windows(fd)
                try:
                    yield
                finally:
                    os.lseek(fd, 0, os.SEEK_SET)
                    msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)
            else:  # no lock call on this system: the atomic replace still keeps the file whole
                yield
        finally:
            os.close(fd)  # closing releases the flock

    def _write(self, lines: list[str]) -> None:
        """Replace the file atomically. Call with the lock held."""
        if not lines:
            self._unlink()
            return
        fd, tmp = tempfile.mkstemp(dir=self.path.parent, prefix=self.path.name + ".", suffix=".tmp")
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as fh:  # mkstemp makes it 0600
                json.dump({"version": 1, "lines": lines}, fh, ensure_ascii=False, indent=2)
            _while_shared(lambda: os.replace(tmp, self.path))
        except BaseException:
            Path(tmp).unlink(missing_ok=True)
            raise

    def _unlink(self) -> None:
        try:
            _while_shared(self.path.unlink)
        except FileNotFoundError:
            pass

    def add(self, line: str) -> list[str]:
        """Append one instruction; returns every instruction now stored."""
        line = _check_line(line)
        with self._locked():
            lines = self._read()
            if line in lines:
                raise InstructionsError("already has that instruction")
            lines = _checked([*lines, line])
            self._write(lines)
        return lines

    def set(self, text: str) -> list[str]:
        """Replace every instruction with the lines of `text` (one per line).
        Blank lines are dropped; an empty text clears the file."""
        if not isinstance(text, str):
            raise InstructionsError("instructions must be text")
        wanted = _checked([line for line in text.splitlines() if line.strip()])
        with self._locked():
            self._write(wanted)
        return wanted

    def remove(self, number: int) -> str:
        """Remove instruction `number` (1-based); returns the removed line."""
        with self._locked():
            lines = self._read()
            if not isinstance(number, int) or isinstance(number, bool) or not 1 <= number <= len(lines):
                raise InstructionsError(f"there is no instruction {number} (there are {len(lines)})")
            gone = lines.pop(number - 1)
            self._write(lines)
        return gone

    def clear(self) -> None:
        """Delete the instructions file."""
        with self._locked():
            self._unlink()
