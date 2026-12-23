"""What the large model has read of a chat, kept on disk between two messages.

Reading a long conversation is most of the work of a local reply, and the core unloads the model
after each one. A state file holds the model's memory of the first ``n`` prompt tokens; the next
prompt that starts with exactly those tokens continues from there. Any other prompt does not match
a file, so a state can never put anything into a reply that is not in its prompt.

The directory belongs to the core, which removes it when the user deletes something: nothing here
creates it, and every failure only means that the prompt is read as usual.
"""

import array
import hashlib
import os
import shutil
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Final

#: Chats whose state is kept, the most recently used ones, and what they may take together.
KEEP_CHATS: Final[int] = 4
KEEP_BYTES: Final[int] = 2 * 1024**3
#: Leave the disk alone when it is nearly full.
MIN_FREE_BYTES: Final[int] = 5 * 1024**3
#: Fewer new tokens than this are read again sooner than written to disk.
MIN_NEW_TOKENS: Final[int] = 64

_SUFFIX: Final[str] = ".state"
#: ``start``: the instructions every new chat begins with. ``chat``: a conversation.
_KINDS: Final[tuple[str, str]] = ("start", "chat")


@dataclass(frozen=True, slots=True)
class Saved:
    path: Path
    tokens: int
    chat: bool


class StateFiles:
    """The state files of one model and one set of load options in one directory."""

    def __init__(self, directory: str, model_tag: str) -> None:
        self._dir = Path(directory)
        self._tag = model_tag

    def _digest(self, tokens: list[int]) -> str:
        digest = hashlib.sha256(self._tag.encode("utf-8"))
        digest.update(array.array("i", tokens).tobytes())
        return digest.hexdigest()[:40]

    def _all(self) -> list[Saved]:
        found = []
        try:
            names = os.listdir(self._dir)
        except OSError:
            return []
        for name in names:
            parts = name.removesuffix(_SUFFIX).split("-")
            if name.endswith(_SUFFIX) and len(parts) == 3 and parts[0] in _KINDS and parts[1].isdigit():
                found.append(Saved(self._dir / name, int(parts[1]), parts[0] == "chat"))
        return found

    def find(self, prompt: list[int]) -> Saved | None:
        """The longest state that is a beginning of ``prompt`` (and leaves something to read)."""
        for saved in sorted(self._all(), key=lambda s: s.tokens, reverse=True):
            if 0 < saved.tokens < len(prompt) and saved.path.stem.endswith(self._digest(prompt[: saved.tokens])):
                return saved
        return None

    def save(self, tokens: list[int], chat: bool, write: Callable[[str], bool], replaces: Saved | None) -> None:
        """Write the state of ``tokens`` with ``write(path)``. ``replaces`` is the state it grew from."""
        name = f"{_KINDS[chat]}-{len(tokens)}-{self._digest(tokens)}{_SUFFIX}"
        partial = self._dir / f"{os.getpid()}.partial"
        try:
            for left in self._dir.glob("*.partial"):  # of a worker that was stopped while writing
                left.unlink(missing_ok=True)
            if shutil.disk_usage(self._dir).free < MIN_FREE_BYTES:
                return
            os.close(os.open(partial, os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o600))
            if not write(str(partial)):
                raise OSError("the engine could not write its state")
            os.replace(partial, self._dir / name)
            if replaces is not None and replaces.chat and replaces.path.name != name:
                replaces.path.unlink(missing_ok=True)
            self._trim()
        except OSError as exc:
            print(f"worker: state not kept: {exc}", file=sys.stderr)
            partial.unlink(missing_ok=True)

    def used(self, saved: Saved) -> None:
        try:
            os.utime(saved.path)
        except OSError:
            pass

    def discard(self, saved: Saved) -> None:
        saved.path.unlink(missing_ok=True)

    def _trim(self) -> None:
        newest = []
        for saved in self._all():
            try:
                stat = saved.path.stat()
            except OSError:
                continue
            newest.append((stat.st_mtime_ns, stat.st_size, saved))
        newest.sort(key=lambda item: item[0], reverse=True)
        chats = starts = size = 0
        for _, file_size, saved in newest:
            size += file_size
            chats += saved.chat
            starts += not saved.chat
            if chats > KEEP_CHATS or starts > 1 or size > KEEP_BYTES:
                saved.path.unlink(missing_ok=True)
                size -= file_size
