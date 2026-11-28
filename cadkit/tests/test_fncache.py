"""@cadkit.cached: slow geometry is reused until its arguments or the code it uses change."""

from __future__ import annotations

import textwrap

import pytest

COUNTS: dict[str, int] = {}


def tick(name="f"):
    """Counts calls. Lives outside the tests' project folders, so it isn't part of any key."""
    COUNTS[name] = COUNTS.get(name, 0) + 1


@pytest.fixture(autouse=True)
def _fresh():
    COUNTS.clear()


MODEL = """
from build123d import *
from cadkit import Body, cached
from helpers import rim

@cached
def slow(size):
    print("slow ran")
    return rim(Box(size, size, size))

def unrelated():
    return 1

def build(p):
    return {"a": Body(slow(p.size))}
"""

HELPERS = """
def rim(s):
    return s
"""


def _ran(res):
    return "slow ran" in res.get("log", "")


def test_cached_function_reruns_only_when_its_inputs_change(make_project, cli):
    root = make_project(MODEL, "[size]\nvalue = 10\n")
    (root / "helpers.py").write_text(textwrap.dedent(HELPERS), encoding="utf-8")

    code, first = cli("build", str(root))
    assert code == 0, first
    assert _ran(first) and first["bodies"][0]["volume_mm3"] == 1000

    code, again = cli("build", str(root))  # a new process: the result comes from .cad/cache/fn
    assert code == 0 and not _ran(again)
    assert again["bodies"][0]["fingerprint"] == first["bodies"][0]["fingerprint"]

    # Code the function doesn't use: still cached
    (root / "model.py").write_text(textwrap.dedent(MODEL).replace("return 1", "return 2"), encoding="utf-8")
    assert not _ran(cli("build", str(root))[1])

    # A helper it calls, in another module: runs again
    (root / "helpers.py").write_text("from build123d import *\n\ndef rim(s):\n    return s - Cylinder(1, 100)\n", encoding="utf-8")
    code, edited = cli("build", str(root))
    assert _ran(edited) and edited["bodies"][0]["volume_mm3"] < 1000

    # Its arguments: runs again
    (root / "params.toml").write_text("[size]\nvalue = 12\n", encoding="utf-8")
    code, bigger = cli("build", str(root))
    assert _ran(bigger) and bigger["bodies"][0]["bbox"] == [12.0, 12.0, 12.0]


def test_each_call_gets_its_own_copy(tmp_path):
    from build123d import Box, Pos

    from cadkit import cached, fncache

    fncache.set_project(tmp_path)

    @cached
    def part(size):
        tick()
        return {"box": Box(size, size, size), "n": 3}

    try:
        a = part(5)
        a["box"].move(Pos(100, 0, 0))  # in place: must not reach the cache
        b = part(5)
        assert COUNTS["f"] == 1 and b["n"] == 3
        assert abs(b["box"].center().X) < 1e-9 and b["box"].volume == a["box"].volume
        part(6)
        assert COUNTS["f"] == 2
    finally:
        fncache.set_project(None)


def test_unsupported_arguments_run_uncached(tmp_path, capsys):
    from cadkit import cached, fncache

    fncache.set_project(tmp_path)

    @cached
    def f(thing):
        tick()
        return 1

    try:
        token = object()
        assert f(token) == 1 and f(token) == 1
        assert COUNTS["f"] == 2
        assert "ran uncached: can't compare values of type object" in capsys.readouterr().out
    finally:
        fncache.set_project(None)


def test_shapes_as_arguments_are_compared_by_geometry(tmp_path):
    from build123d import Box, Cylinder

    from cadkit import cached, fncache

    fncache.set_project(tmp_path)

    @cached
    def hollow(shape):
        tick()
        return shape - Cylinder(1, 50)

    try:
        hollow(Box(10, 10, 10))
        hollow(Box(10, 10, 10))  # a different object, the same geometry
        hollow(Box(10, 10, 11))
        assert COUNTS["f"] == 2
    finally:
        fncache.set_project(None)


def test_params_count_only_the_names_a_function_reads(tmp_path):
    from build123d import Box

    from cadkit import cached, fncache
    from cadkit.params import load_params

    def params(**v):
        (tmp_path / "params.toml").write_text("".join(f"{k} = {x}\n" for k, x in v.items()), encoding="utf-8")
        return load_params(tmp_path / "params.toml")

    fncache.set_project(tmp_path)

    @cached
    def inner(p):
        tick("inner")
        return Box(p.b, 1, 1)

    @cached
    def outer(p):
        tick("outer")
        return Box(p.a, 1, 1) + inner(p)

    try:
        outer(params(a=1, b=2, c=3))
        assert (COUNTS["outer"], COUNTS["inner"]) == (1, 1)
        outer(params(a=1, b=2, c=4))  # c: read by neither
        assert (COUNTS["outer"], COUNTS["inner"]) == (1, 1)
        outer(params(a=5, b=2, c=4))  # a: outer only; inner is a hit
        assert (COUNTS["outer"], COUNTS["inner"]) == (2, 1)
        # b: inner's, and so outer's too, even though outer's last run got inner from the cache
        outer(params(a=5, b=7, c=4))
        assert (COUNTS["outer"], COUNTS["inner"]) == (3, 2)
    finally:
        fncache.set_project(None)
