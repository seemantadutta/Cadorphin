"""Per-body result cache: unchanged bodies reuse their viewer files, checks and renders."""

from __future__ import annotations

import json

TWO = """
from build123d import *
from cadkit import Body

def build(p):
    a = Box(20, 20, p.a_height, align=(Align.CENTER, Align.CENTER, Align.MIN))
    b = Pos(40, 0, 0) * Box(20, 20, 10, align=(Align.CENTER, Align.CENTER, Align.MIN))
    b -= Pos(40, 0, 0) * Box(20 - 2 * p.b_wall, 30, 30)  # a U channel with walls p.b_wall thick
    return {"a": Body(a, color="#4C8BF5"), "b": Body(b)}
"""

PARAMS = """
[a_height]
value = 10.0

[b_wall]
value = 3.0
"""


def _set(root, **values):
    text = PARAMS
    for k, v in values.items():
        text = text.replace(f"[{k}]\nvalue = ", f"[{k}]\nvalue = {v} #")
    (root / "params.toml").write_text(text, encoding="utf-8")


def _mtimes(root, *names):
    return {n: (root / n).stat().st_mtime_ns for n in names}


def test_fingerprint_is_stable_across_builds_and_kept_on_the_body():
    from build123d import Box

    from cadkit import Body
    from cadkit.cache import fingerprint, shape_fingerprint

    body = Body(Box(10, 10, 10))
    fp = fingerprint(body)
    assert shape_fingerprint(Box(10, 10, 10)) == fp  # same geometry built again
    assert shape_fingerprint(Box(10, 10, 11)) != fp
    body.shape.tessellate(0.01)  # meshing flips B-rep flags, but the body keeps its first fingerprint
    assert fingerprint(body) == fp


def test_worker_fingerprints_before_meshing(make_project, cli):
    # Building twice must give the same fingerprints even though the first build meshed the shapes
    root = make_project(TWO, PARAMS)
    _, first = cli("build", str(root))
    _, second = cli("build", str(root))
    assert [b["fingerprint"] for b in first["bodies"]] == [b["fingerprint"] for b in second["bodies"]]


def test_build_rewrites_only_changed_bodies(make_project, cli):
    root = make_project(TWO, PARAMS)
    code, first = cli("build", str(root))
    assert code == 0, first
    files = [".cad/out/a.glb", ".cad/out/a.topo.json", ".cad/out/b.glb", ".cad/out/b.topo.json"]
    before = _mtimes(root, *files)

    _set(root, a_height=12)
    code, second = cli("build", str(root))
    assert code == 0, second
    after = _mtimes(root, *files)
    assert after[".cad/out/b.glb"] == before[".cad/out/b.glb"]  # b didn't change: kept
    assert after[".cad/out/b.topo.json"] == before[".cad/out/b.topo.json"]
    assert after[".cad/out/a.glb"] != before[".cad/out/a.glb"]  # a did: rewritten
    fps = lambda res: {b["name"]: b["fingerprint"] for b in res["bodies"]}  # noqa: E731
    assert fps(first)["b"] == fps(second)["b"] and fps(first)["a"] != fps(second)["a"]


def test_viewer_files_are_rewritten_if_their_key_does_not_match(make_project, cli):
    root = make_project(TWO, PARAMS)
    cli("build", str(root))
    (root / ".cad/out/a.key").write_text("something else", encoding="utf-8")
    (root / ".cad/out/a.glb").write_bytes(b"broken")
    code, res = cli("build", str(root))
    assert code == 0, res
    assert (root / ".cad/out/a.glb").read_bytes()[:4] == b"glTF"


def test_cached_checks_follow_geometry_changes(make_project, cli):
    root = make_project(TWO, PARAMS)
    code, res = cli("check", str(root), "--full")
    assert code == 0, res
    assert not [p for p in res["problems"] if p["code"] == "thin_wall"]
    renders = [root / r for r in res["renders"]]
    assert renders and (root / ".cad/cache/results.json").is_file()
    stamp = {r: r.stat().st_mtime_ns for r in renders}

    # Same model again: same answer, and the renders are kept rather than redrawn
    code, again = cli("check", str(root), "--full")
    assert code == 0
    assert json.dumps(again["problems"], sort_keys=True) == json.dumps(res["problems"], sort_keys=True)
    assert {r: r.stat().st_mtime_ns for r in renders} == stamp

    # Thin b's walls: the cached "no thin walls" for the old b must not be reused
    _set(root, b_wall=0.5)
    code, thin = cli("check", str(root), "--full")
    assert [p for p in thin["problems"] if p["code"] == "thin_wall" and p["body"] == "b"]
    assert any(r.stat().st_mtime_ns != stamp[r] for r in renders if r.exists())


def test_damaged_cache_file_is_ignored(make_project, cli):
    root = make_project(TWO, PARAMS)
    cli("check", str(root))
    (root / ".cad/cache/results.json").write_text("{not json", encoding="utf-8")
    code, res = cli("check", str(root))
    assert code == 0, res
