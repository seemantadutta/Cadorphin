"""@cached must never miss a dependency: stale geometry is worse than a slow rebuild."""

from __future__ import annotations

import importlib
import sys

import pytest

CASES = {
    "import inside the function": (
        "def f():\n    import dep_a\n    return dep_a.V\n", {"dep_a": "V = 1\n"}, {"dep_a": "V = 2\n"}),
    "from-import inside the function": (
        "def f():\n    from dep_a import V\n    return V\n", {"dep_a": "V = 1\n"}, {"dep_a": "V = 2\n"}),
    "module that uses another module": (
        "import dep_a\ndef f():\n    return dep_a.g()\n",
        {"dep_a": "import dep_b\ndef g():\n    return dep_b.V\n", "dep_b": "V = 1\n"}, {"dep_b": "V = 2\n"}),
    "class that uses another module": (
        "from dep_a import C\ndef f():\n    return C().v()\n",
        {"dep_a": "import dep_b\nclass C:\n    def v(self):\n        return dep_b.V\n", "dep_b": "V = 1\n"}, {"dep_b": "V = 2\n"}),
    "set global": ("from dep_a import S\ndef f():\n    return sum(S)\n", {"dep_a": "S = {1}\n"}, {"dep_a": "S = {2}\n"}),
    "object global": (
        "from dep_a import O\ndef f():\n    return O.v\n",
        {"dep_a": "from types import SimpleNamespace\nO = SimpleNamespace(v=1)\n"},
        {"dep_a": "from types import SimpleNamespace\nO = SimpleNamespace(v=2)\n"}),
    "dict holding an object": (
        "from dep_a import D\ndef f():\n    return D['v'].v\n",
        {"dep_a": "from types import SimpleNamespace as N\nD = {'v': N(v=1)}\n"},
        {"dep_a": "from types import SimpleNamespace as N\nD = {'v': N(v=2)}\n"}),
    "OpenCASCADE enum": (
        "from dep_a import J\ndef f():\n    return J.value + 1\n",
        {"dep_a": "from OCP.GeomAbs import GeomAbs_Arc as J\n"},
        {"dep_a": "from OCP.GeomAbs import GeomAbs_Tangent as J\n"}),
    "partial": (
        "from dep_a import P\ndef f():\n    return P()\n",
        {"dep_a": "from functools import partial\nP = partial(max, 1, 0)\n"},
        {"dep_a": "from functools import partial\nP = partial(max, 2, 0)\n"}),
    "keyword default": (
        "from dep_a import K\ndef f(*, k=K):\n    return k\n", {"dep_a": "K = 1\n"}, {"dep_a": "K = 2\n"}),
    "decorated helper": (
        "from dep_a import g\ndef f():\n    return g()\n",
        {"dep_a": "import functools\nfrom dep_b import twice\n@twice\ndef g():\n    return 1\n",
         "dep_b": "import functools\ndef twice(fn):\n    @functools.wraps(fn)\n    def w():\n        return 1 * fn()\n    return w\n"},
        {"dep_b": "import functools\ndef twice(fn):\n    @functools.wraps(fn)\n    def w():\n        return 2 * fn()\n    return w\n"}),
}


@pytest.mark.parametrize("name", CASES)
def test_changed_dependency_reruns(name, tmp_path, monkeypatch):
    from cadkit import fncache

    src, before, after = CASES[name]
    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(sys, "dont_write_bytecode", True)
    fncache.set_project(tmp_path)

    def run(files):
        for mod, text in files.items():
            (tmp_path / f"{mod}.py").write_text(text, encoding="utf-8")
        (tmp_path / "dep_main.py").write_text("from cadkit import cached\n" + src.replace("def f(", "@cached\ndef f("), encoding="utf-8")
        for m in [m for m in sys.modules if m.startswith("dep_")]:
            del sys.modules[m]
        importlib.invalidate_caches()
        return importlib.import_module("dep_main").f()

    try:
        assert run(before) == 1
        assert run(after) == 2
    finally:
        fncache.set_project(None)
        for m in [m for m in sys.modules if m.startswith("dep_")]:
            del sys.modules[m]
