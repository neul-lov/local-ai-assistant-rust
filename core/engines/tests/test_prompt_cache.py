"""Reuse of the last prompt's state between replies (MLX), with a stand-in for mlx_lm's cache."""

import sys
import types
from collections.abc import Iterator
from typing import Any

import pytest

from lai_engines.engines import PromptCache


class Layer:
    """What mlx_lm keeps per layer, reduced to how many tokens it holds."""

    trimmable = True

    def __init__(self) -> None:
        self.offset = 0


@pytest.fixture
def cache(monkeypatch: pytest.MonkeyPatch) -> Iterator[PromptCache]:
    api: Any = types.ModuleType("mlx_lm.models.cache")

    def trim(layers: list[Layer], count: int) -> int:
        for layer in layers:
            layer.offset -= count
        return count

    api.make_prompt_cache = lambda model: [Layer(), Layer()]
    api.can_trim_prompt_cache = lambda layers: all(layer.trimmable for layer in layers)
    api.trim_prompt_cache = trim
    models: Any = types.ModuleType("mlx_lm.models")
    models.cache = api
    monkeypatch.setitem(sys.modules, "mlx_lm", types.ModuleType("mlx_lm"))
    monkeypatch.setitem(sys.modules, "mlx_lm.models", models)
    monkeypatch.setitem(sys.modules, "mlx_lm.models.cache", api)
    made = PromptCache(model=object())
    yield made
    made.release()


def reply(cache: PromptCache, prompt: list[int], length: int = 7) -> int:
    """One reply of ``length`` tokens; how many prompt tokens had to be read."""
    layers, unread = cache.take(prompt)
    assert unread and prompt[len(prompt) - len(unread) :] == unread
    assert layers[0].offset == len(prompt) - len(unread)
    for layer in layers:
        layer.offset += len(unread) + length
    cache.keep(prompt, layers)
    return len(unread)


def test_a_longer_prompt_is_read_from_where_it_differs(cache: PromptCache) -> None:
    first = list(range(1000))
    assert reply(cache, first) == 1000
    assert reply(cache, first + [5, 6, 7]) == 3
    # The same prompt again: a model needs at least one token to start from.
    assert reply(cache, first + [5, 6, 7]) == 1
    # It goes back too: the history was shortened, or another conversation came.
    assert reply(cache, first[:600] + [9, 9]) == 2
    assert reply(cache, [9, 9, 9] + first) == 1003


def test_a_model_that_cannot_go_back_starts_over(cache: PromptCache, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(Layer, "trimmable", False)
    prompt = list(range(500))
    assert reply(cache, prompt) == 500
    assert reply(cache, prompt + [1]) == 501


def test_a_reply_that_failed_leaves_nothing_behind(cache: PromptCache) -> None:
    prompt = list(range(500))
    reply(cache, prompt)
    cache.take(prompt)  # and never kept
    assert reply(cache, prompt) == 500


def test_the_state_is_given_up_when_unused(cache: PromptCache) -> None:
    prompt = list(range(500))
    reply(cache, prompt)
    cache.release()  # what the timer does
    assert reply(cache, prompt) == 500
