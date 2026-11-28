"""Per-body result cache: skip work for bodies whose geometry didn't change.

A body's fingerprint is a hash of its exact B-rep (without triangulation), so two builds that
produce the same geometry share results: an edit to the lid re-checks the lid, not the other
nine bodies. Results are kept in memory (a long-lived `cadkit serve` reuses them between
builds) and in .cad/cache/results.json (so the CLI and the next app session benefit too).

Every key starts with CACHE_VERSION and cadkit's version: bump CACHE_VERSION whenever a cached
check or render changes what it returns.
"""

from __future__ import annotations

import hashlib
import io
import json
import os
from collections import OrderedDict
from pathlib import Path
from typing import Any

from . import __version__
from .body import Body

CACHE_VERSION = 1
MAX_ENTRIES = 5000


def fingerprint(body: Body) -> str:
    """Hash of the body's exact geometry (B-rep without triangles). Memoized on the body.

    The B-rep also carries a few state flags that meshing and validity checks flip, so take the
    fingerprint as soon as the model returns (worker.run_model does), before anything else runs.
    """
    fp = getattr(body, "_fingerprint", None)
    if fp is None:
        fp = shape_fingerprint(body.shape)
        body._fingerprint = fp  # noqa: SLF001 - a Body is built once per run, so this can't go stale
    return fp


def shape_fingerprint(shape: Any) -> str:
    from OCP.BinTools import BinTools, BinTools_FormatVersion

    wrapped = getattr(shape, "wrapped", None)
    h = hashlib.blake2b(digest_size=12)
    if wrapped is None:
        h.update(b"empty")
    else:
        buf = io.BytesIO()
        # Without triangles, which a model may or may not have attached
        BinTools.Write_s(wrapped, buf, False, False, BinTools_FormatVersion.BinTools_FormatVersion_CURRENT)
        h.update(buf.getvalue())
    return h.hexdigest()


def make_key(kind: str, *parts: Any) -> str:
    return "|".join([f"v{CACHE_VERSION}", __version__, kind, *(str(p) for p in parts)])


class ResultCache:
    """JSON-serializable results by key, least recently used dropped first."""

    def __init__(self, path: Path | None):
        self.path = path
        self.data: OrderedDict[str, Any] = OrderedDict()
        self.dirty = False
        self.mtime = 0.0
        self._load()

    def _load(self) -> None:
        if self.path is None or not self.path.is_file():
            return
        try:
            mtime = self.path.stat().st_mtime
            if mtime == self.mtime:
                return
            disk = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return  # a damaged cache is just an empty one
        if isinstance(disk, dict):
            for k, v in disk.items():  # another process (the CLI, the app) may have added results
                self.data.setdefault(k, v)
        self.mtime = mtime

    def refresh(self) -> None:
        """Pick up results another process saved since we last looked."""
        self._load()

    def get(self, key: str) -> Any | None:
        if key not in self.data:
            return None
        self.data.move_to_end(key)
        return self.data[key]

    def put(self, key: str, value: Any) -> None:
        self.data[key] = value
        self.data.move_to_end(key)
        self.dirty = True

    def save(self) -> None:
        if not self.dirty or self.path is None:
            return
        while len(self.data) > MAX_ENTRIES:
            self.data.popitem(last=False)
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            tmp = self.path.with_name(f"{self.path.name}.{os.getpid()}.tmp")
            tmp.write_text(json.dumps(self.data, separators=(",", ":")), encoding="utf-8")
            tmp.replace(self.path)
            self.mtime = self.path.stat().st_mtime
            self.dirty = False
        except OSError:
            pass  # a read-only project still works, just without a disk cache


_caches: dict[Path, ResultCache] = {}


def for_project(cad_dir: Path) -> ResultCache:
    """The cache for one project. `cadkit serve` keeps it in memory between requests."""
    path = cad_dir / "cache" / "results.json"
    cache = _caches.get(path)
    if cache is None:
        cache = _caches[path] = ResultCache(path)
    else:
        cache.refresh()
    return cache


class _Memo:
    """A small in-memory LRU for values that can't go to JSON (meshes)."""

    def __init__(self, size: int):
        self.size = size
        self.data: OrderedDict[Any, Any] = OrderedDict()

    def get(self, key: Any) -> Any | None:
        if key in self.data:
            self.data.move_to_end(key)
            return self.data[key]
        return None

    def put(self, key: Any, value: Any) -> None:
        self.data[key] = value
        self.data.move_to_end(key)
        while len(self.data) > self.size:
            self.data.popitem(last=False)


memo = _Memo(256)
