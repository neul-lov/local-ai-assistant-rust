"""The files that hold what the large model has read of a chat."""

import os
from pathlib import Path

import pytest

from lai_engines import states
from lai_engines.states import StateFiles


@pytest.fixture(autouse=True)
def enough_disk(monkeypatch: pytest.MonkeyPatch) -> None:
    """Nothing is kept on a nearly full disk: the tests must not depend on the machine they run on."""
    monkeypatch.setattr(states, "MIN_FREE_BYTES", 0)


def put(files: StateFiles, tokens: list[int], text: bytes = b"state", replaces: states.Saved | None = None) -> None:
    def write(path: str) -> bool:
        Path(path).write_bytes(text)
        return True

    files.save(tokens, write, replaces)


def test_only_an_exact_beginning_of_the_prompt_is_found(tmp_path: Path) -> None:
    files = StateFiles(str(tmp_path), "model")
    put(files, [1, 2, 3])
    put(files, [1, 2, 3, 4, 5])
    found = files.find([1, 2, 3, 4, 5, 6])
    assert found is not None and found.tokens == 5
    found = files.find([1, 2, 3, 9, 9, 9])
    assert found is not None and found.tokens == 3
    assert files.find([1, 2, 3]) is None  # something must be left to read
    assert files.find([7, 2, 3, 4]) is None
    assert StateFiles(str(tmp_path), "another model").find([1, 2, 3, 4]) is None


def test_a_longer_state_replaces_the_one_it_grew_from_and_old_chats_go(tmp_path: Path) -> None:
    files = StateFiles(str(tmp_path), "model")
    put(files, [1, 2])
    put(files, [1, 2, 3], replaces=files.find([1, 2, 3]))
    assert len(os.listdir(tmp_path)) == 1
    for chat in range(10, 10 + states.KEEP_CHATS):
        put(files, [chat, chat])
        for age, path in enumerate(sorted(tmp_path.iterdir(), key=lambda p: p.stat().st_mtime_ns)):
            os.utime(path, (1000 + age, 1000 + age))
    assert len(os.listdir(tmp_path)) == states.KEEP_CHATS
    assert files.find([1, 2, 3, 4]) is None
    assert all(p.stat().st_mode & 0o077 == 0 for p in tmp_path.iterdir())


def test_size_limit_keeps_at_least_the_newest(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(states, "KEEP_BYTES", 10)
    files = StateFiles(str(tmp_path), "model")
    put(files, [1], b"x" * 8)
    for path in tmp_path.iterdir():
        os.utime(path, (1, 1))
    put(files, [2], b"x" * 20)
    assert files.find([1, 0]) is None
    assert files.find([2, 0]) is not None


def test_nothing_is_written_when_it_must_not_be(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    gone = tmp_path / "cleared"
    put(StateFiles(str(gone), "model"), [1])  # the core removed the directory meanwhile
    assert not gone.exists()

    files = StateFiles(str(tmp_path), "model")
    files.save([1], lambda path: False, None)
    assert os.listdir(tmp_path) == []
    (tmp_path / "123.partial").write_bytes(b"cut off")
    put(files, [1])
    assert files.find([1, 2]) is not None and len(os.listdir(tmp_path)) == 1
    monkeypatch.setattr(states, "MIN_FREE_BYTES", 1 << 62)
    put(files, [5])
    assert files.find([5, 6]) is None


def test_the_apps_instructions_and_chats_do_not_push_each_other_out(tmp_path: Path) -> None:
    fixed, chats = StateFiles(str(tmp_path), "m", fixed=True), StateFiles(str(tmp_path), "m")

    def write(path: str) -> bool:
        Path(path).write_bytes(b"x")
        return True

    fixed.save([7] * 100, write, None)
    for chat in range(6):
        chats.save([chat] * 100, write, None)
    assert fixed.find([7] * 101) is not None
    assert chats.find([7] * 101) is None
    assert chats.find([5] * 101) is not None and fixed.find([5] * 101) is None
    assert len(list(tmp_path.iterdir())) == 5
