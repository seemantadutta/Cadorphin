"""`@cadkit.cached`: skip slow geometry (text, threads, fillets) that didn't change.

    from cadkit import cached

    @cached
    def lid_lettering(text: str, size: float, depth: float):
        ...

The result is kept, keyed on the arguments and on the code: the function's own, and that of every
function and value from the project it uses, followed transitively (using a project class or
module counts all of the project's code). So editing
`lid_lettering` or a helper it calls runs it again, while editing anything else in model.py doesn't.
Arguments can be numbers, strings, None, lists, tuples, dicts, enums, build123d shapes (compared
by exact geometry), build123d vectors, locations, planes and axes, and cadkit Bodies. A Params
argument (`p`) counts only the parameters the function (and anything it calls) reads, so changing
`wall` reruns the functions that use `p.wall` and no others. With any other argument the function
just runs, uncached, and the log says why.

Results are kept in memory (the app's engine) and in .cad/cache/fn/ (the CLI, the next session).
Each call gets its own copy, so moving or modifying the result can't change what is cached.
A result can hold build123d shapes, numbers, strings and lists, tuples or dicts of them.

Only for functions whose result depends on nothing but their arguments and the project's code: not
on files they read, the time, random numbers, or global state that changes. See docs/cadkit-cli.md.
"""

from __future__ import annotations

import enum
import functools
import hashlib
import io
import os
import pickle
import sys
import types
from collections import OrderedDict
from pathlib import Path
from typing import Any, Callable

FORMAT = 1
MEMORY_ENTRIES = 128
MEMORY_BYTES = 256 << 20
DISK_ENTRIES = 300
DISK_KEEP = 200


class Uncachable(Exception):
    pass


# ---------------------------------------------------------------- where the project is

_active_root: Path | None = None  # the root while a key is being made
_project_root: Path | None = None  # set by the worker while it runs a project's model.py


def set_project(root: Path | None) -> None:
    global _project_root
    _project_root = Path(root).resolve() if root else None


def _root_for(func: Callable) -> Path:
    return _project_root or Path(func.__code__.co_filename).resolve().parent


def _in_project(filename: str | None, root: Path) -> bool:
    if not filename:
        return False
    try:
        return Path(filename).resolve().is_relative_to(root)
    except (OSError, ValueError):
        return False


# ---------------------------------------------------------------- hashing values

def _hash_value(v: Any, h: Any) -> None:
    """Feed a canonical form of an argument (or constant) to `h`; Uncachable if there is none."""
    from .body import Body
    from .params import Params

    if v is None or isinstance(v, (bool, int, float, str, bytes)):
        h.update(f"{type(v).__name__}:{v!r};".encode())
    elif isinstance(v, enum.Enum):
        h.update(f"enum:{type(v).__module__}.{type(v).__qualname__}.{v.name}={v.value!r};".encode())
    elif isinstance(v, (list, tuple)):
        h.update(f"{type(v).__name__}[{len(v)}](".encode())
        for item in v:
            _hash_value(item, h)
        h.update(b")")
    elif isinstance(v, dict):
        h.update(f"dict[{len(v)}](".encode())
        for k in sorted(v, key=repr):
            _hash_value(k, h)
            _hash_value(v[k], h)
        h.update(b")")
    elif isinstance(v, Params):
        h.update(b"params")
        _hash_value(v.values(), h)
    elif isinstance(v, Body):
        from .cache import shape_fingerprint

        h.update(f"body:{shape_fingerprint(v.shape)}:{v.color}:{v.material};".encode())
    elif hasattr(v, "wrapped") and type(v).__module__.startswith("build123d"):
        from .cache import shape_fingerprint

        if hasattr(v, "is_valid"):  # a Shape: by exact geometry
            h.update(f"shape:{shape_fingerprint(v)};".encode())
        else:  # Vector, Location, Plane, Axis: their repr has every number
            _hash_repr(v, h)
    elif type(v).__module__.startswith("build123d"):
        _hash_repr(v, h)
    elif isinstance(v, types.FunctionType):
        _hash_global(v, h, _active_root or _root_for(v), set())
    elif type(v).__module__.startswith("OCP") and hasattr(type(v), "__members__"):  # OpenCASCADE's enums
        h.update(f"enum:{type(v).__qualname__}.{v.name};".encode())
    elif isinstance(v, (set, frozenset)):
        digests = []
        for item in v:  # their order varies between runs
            d = hashlib.blake2b(digest_size=16)
            _hash_value(item, d)
            digests.append(d.digest())
        h.update(f"{type(v).__name__}[{len(v)}]".encode() + b"".join(sorted(digests)))
    elif isinstance(v, (range, os.PathLike)):
        h.update(f"{type(v).__name__}:{v!r};".encode())
    elif isinstance(v, functools.partial) and _active_root is not None:
        h.update(b"partial")
        _hash_global(v.func, h, _active_root, set())
        _hash_value((v.args, v.keywords), h)
    elif _plain_object(v):
        h.update(f"object:{type(v).__module__}.{type(v).__qualname__};".encode())
        if _class_in_project(type(v), _active_root):  # its methods can be called
            _hash_project_code(_active_root, h, set())
        _hash_value(vars(v), h)
    else:
        raise Uncachable(f"can't compare values of type {type(v).__name__}")


def _class_in_project(cls: type, root: Path | None) -> bool:
    mod = sys.modules.get(cls.__module__)
    return root is not None and _in_project(getattr(mod, "__file__", None), root)


def _plain_object(v: Any) -> bool:
    """Objects whose whole state is their __dict__: the project's own simple classes, SimpleNamespace."""
    cls = type(v)
    if isinstance(v, type) or callable(v) or not hasattr(v, "__dict__"):
        return False
    if any("__slots__" in c.__dict__ for c in cls.__mro__):
        return False
    return cls is types.SimpleNamespace or (_class_in_project(cls, _active_root) and cls.__base__ is object)


def _hash_repr(v: Any, h: Any) -> None:
    r = repr(v)
    if " at 0x" in r:
        raise Uncachable(f"can't compare arguments of type {type(v).__name__}")
    h.update(f"{type(v).__qualname__}:{r};".encode())


# ---------------------------------------------------------------- hashing code

def _hash_code(code: types.CodeType, h: Any, names: set[str]) -> None:
    """Bytecode, constants and names, but not line numbers: moving a function doesn't change it."""
    h.update(code.co_code)
    h.update(repr((code.co_names, code.co_varnames, code.co_freevars, code.co_cellvars, code.co_argcount,
                   code.co_kwonlyargcount, code.co_flags)).encode())
    names.update(code.co_names)
    for c in code.co_consts:
        if isinstance(c, types.CodeType):
            _hash_code(c, h, names)
        else:
            text = repr(sorted(map(repr, c))) if isinstance(c, frozenset) else repr(c)  # a set's order varies
            h.update(f"{type(c).__name__}:{text};".encode())


def _hash_project_code(root: Path, h: Any, seen: set[Any]) -> None:
    """All of the project's Python files: for classes and modules, whose uses can't be followed
    name by name. Reruns more often than needed, but never too rarely."""
    if "project" in seen:
        return
    seen.add("project")
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if not d.startswith(".") and d not in ("__pycache__", "venv", "node_modules"))
        for f in sorted(filenames):
            if f.endswith(".py"):
                path = os.path.join(dirpath, f)
                h.update(os.path.relpath(path, root).encode("utf-8", "surrogatepass"))
                try:
                    with open(path, "rb") as fh:
                        h.update(hashlib.blake2b(fh.read()).digest())
                except OSError:
                    h.update(b"?")


def _names_project_module(name: str, root: Path) -> bool:
    """Could `name` be a project module, imported inside the function?"""
    top = name.split(".")[0]
    return bool(top) and ((root / f"{top}.py").is_file() or (root / top).is_dir())


def _hash_function(func: Any, h: Any, root: Path, seen: set[Any]) -> None:
    # A decorated function runs its wrapper too, so follow the whole chain
    while func is not None and id(func) not in seen:
        seen.add(id(func))
        code = getattr(func, "__code__", None)
        if code is not None and not getattr(func, "__cadkit_cached__", False):
            _hash_one_function(func, code, h, root, seen)
        func = getattr(func, "__wrapped__", None)


def _hash_one_function(func: Any, code: types.CodeType, h: Any, root: Path, seen: set[Any]) -> None:
    h.update(f"fn:{func.__qualname__};".encode())
    names: set[str] = set()
    _hash_code(code, h, names)
    for d in (*(func.__defaults__ or ()), *(x for kv in sorted((func.__kwdefaults__ or {}).items()) for x in kv)):
        _hash_global(d, h, root, seen)
    for cell in func.__closure__ or ():
        try:
            contents = cell.cell_contents
        except ValueError:  # an empty cell
            continue
        _hash_global(contents, h, root, seen)
    g = func.__globals__
    for name in sorted(names):
        if name in g:
            h.update(f"g:{name}=".encode())
            _hash_global(g[name], h, root, seen)
        elif _names_project_module(name, root):
            _hash_project_code(root, h, seen)


def _hash_global(v: Any, h: Any, root: Path, seen: set[Any]) -> None:
    """Something a cached function uses. Libraries are covered by their versions in the key; any
    value that can't be compared makes the function uncachable rather than possibly stale."""
    if isinstance(v, types.FunctionType):
        f: Any = v
        while f is not None:  # a library's wrapper may hold project code
            if _in_project(getattr(getattr(f, "__code__", None), "co_filename", None), root):
                _hash_function(v, h, root, seen)
                return
            f = getattr(f, "__wrapped__", None)
        return
    if isinstance(v, types.ModuleType):
        paths = [getattr(v, "__file__", None), *map(str, getattr(v, "__path__", ()))]
        if any(_in_project(x, root) for x in paths):
            _hash_project_code(root, h, seen)
        return
    if isinstance(v, type):
        if _class_in_project(v, root):
            _hash_project_code(root, h, seen)
        return
    if isinstance(v, types.MethodType):
        _hash_global(v.__func__, h, root, seen)
        _hash_global(v.__self__, h, root, seen)
        return
    if isinstance(v, types.BuiltinFunctionType):
        if v.__self__ is not None and not isinstance(v.__self__, (types.ModuleType, type)):
            _hash_global(v.__self__, h, root, seen)  # a bound method, like TABLE.get
        return
    if callable(v) and hasattr(v, "__wrapped__"):  # functools.lru_cache and the like
        _hash_global(v.__wrapped__, h, root, seen)
        return
    _hash_value(v, h)


# ---------------------------------------------------------------- storing results

def _shape_class(shape: Any) -> type:
    """The nearest build123d topology class (Part, Sketch, Solid...): a Text or Box can't be
    rebuilt from a B-rep through its own constructor, which takes dimensions."""
    for cls in type(shape).__mro__:
        if cls.__module__.startswith("build123d.topology"):
            return cls
    raise Uncachable(f"can't store results of type {type(shape).__name__}")


def _encode(v: Any) -> Any:
    from .body import Body

    if v is None or isinstance(v, (bool, int, float, str, bytes)):
        return v
    if isinstance(v, (list, tuple)):
        return (type(v).__name__, [_encode(x) for x in v])
    if isinstance(v, dict):
        return ("dict", [(_encode(k), _encode(x)) for k, x in v.items()])
    if isinstance(v, Body):
        return ("body", _encode(v.shape), v.color, v.material)
    if hasattr(v, "wrapped") and hasattr(v, "is_valid") and type(v).__module__.startswith("build123d"):
        from OCP.BinTools import BinTools, BinTools_FormatVersion

        cls = _shape_class(v)
        buf = io.BytesIO()
        if v.wrapped is not None:
            BinTools.Write_s(v.wrapped, buf, False, False, BinTools_FormatVersion.BinTools_FormatVersion_CURRENT)
        return ("shape", cls.__module__, cls.__qualname__, buf.getvalue(), getattr(v, "label", "") or "")
    placed = _encode_placement(v)
    if placed is not None:
        return placed
    if isinstance(v, enum.Enum) or type(v).__module__.startswith("build123d"):
        try:
            return ("pickle", pickle.dumps(v))
        except Exception as e:  # noqa: BLE001
            raise Uncachable(f"can't store results of type {type(v).__name__}") from e
    raise Uncachable(f"can't store results of type {type(v).__name__}")


def _encode_placement(v: Any) -> tuple | None:
    """Vectors, axes, planes and locations, by their numbers (they don't pickle)."""
    from build123d import Axis, Location, Plane, Vector

    if isinstance(v, Vector):
        return ("vector", tuple(v))
    if isinstance(v, Axis):
        return ("axis", tuple(v.position), tuple(v.direction))
    if isinstance(v, Plane):
        return ("plane", tuple(v.origin), tuple(v.x_dir), tuple(v.z_dir))
    if isinstance(v, Location):
        t = v.wrapped.Transformation()
        return ("location", tuple(t.Value(i, j) for i in (1, 2, 3) for j in (1, 2, 3, 4)))
    return None


def _decode_placement(v: tuple) -> Any:
    from build123d import Axis, Location, Plane, Vector

    kind = v[0]
    if kind == "vector":
        return Vector(*v[1])
    if kind == "axis":
        return Axis(v[1], v[2])
    if kind == "plane":
        return Plane(origin=v[1], x_dir=v[2], z_dir=v[3])
    from OCP.gp import gp_Trsf

    t = gp_Trsf()
    t.SetValues(*v[1])
    return Location(t)


def _decode(v: Any) -> Any:
    if not isinstance(v, tuple):
        return v
    kind = v[0]
    if kind in ("list", "tuple"):
        items = [_decode(x) for x in v[1]]
        return items if kind == "list" else tuple(items)
    if kind == "dict":
        return {_decode(k): _decode(x) for k, x in v[1]}
    if kind == "body":
        from .body import Body

        return Body(_decode(v[1]), color=v[2], material=v[3])
    if kind == "shape":
        from OCP.BinTools import BinTools
        from OCP.TopoDS import TopoDS_Shape
        import importlib

        from build123d.topology.shape_core import downcast

        _, module, qualname, data, label = v
        cls = getattr(importlib.import_module(module), qualname)
        if not data:
            return cls()
        shape = TopoDS_Shape()
        BinTools.Read_s(shape, io.BytesIO(data))
        out = cls(downcast(shape))
        if label:
            out.label = label
        return out
    if kind in ("vector", "axis", "plane", "location"):
        return _decode_placement(v)
    if kind == "pickle":
        return pickle.loads(v[1])
    raise ValueError(f"unknown cached value {kind!r}")


class _Store:
    """Pickled results by key: in memory (least recently used dropped first) and on disk."""

    def __init__(self) -> None:
        self.mem: OrderedDict[str, bytes] = OrderedDict()
        self.size = 0

    def _dir(self, root: Path) -> Path:
        return root / ".cad" / "cache" / "fn"

    def get(self, root: Path, key: str) -> bytes | None:
        blob = self.mem.get(key)
        if blob is not None:
            self.mem.move_to_end(key)
            return blob
        path = self._dir(root) / f"{key}.bin"
        try:
            blob = path.read_bytes()
            os.utime(path)  # most recently used: pruned last
        except OSError:
            return None
        self._remember(key, blob)
        return blob

    def put(self, root: Path, key: str, blob: bytes) -> None:
        self._remember(key, blob)
        d = self._dir(root)
        try:
            d.mkdir(parents=True, exist_ok=True)
            tmp = d / f"{key}.{os.getpid()}.tmp"
            tmp.write_bytes(blob)
            tmp.replace(d / f"{key}.bin")
            files = list(d.glob("*.bin"))
            if len(files) > DISK_ENTRIES:
                files.sort(key=lambda p: p.stat().st_mtime)
                for old in files[: len(files) - DISK_KEEP]:
                    old.unlink(missing_ok=True)
        except OSError:
            pass  # a read-only project still works, just without a disk cache

    def _remember(self, key: str, blob: bytes) -> None:
        if key in self.mem:
            self.size -= len(self.mem.pop(key))
        self.mem[key] = blob
        self.size += len(blob)
        while self.mem and (len(self.mem) > MEMORY_ENTRIES or self.size > MEMORY_BYTES):
            self.size -= len(self.mem.popitem(last=False)[1])


_store = _Store()


def _versions() -> str:
    import build123d

    from . import __version__

    return f"{FORMAT}|{__version__}|{build123d.__version__}|{sys.version_info[:2]}"


# ---------------------------------------------------------------- parameters a function reads

ALL = "*"
_MISSING = "<no such parameter>"


def _tracked_params_class() -> type:
    from .params import Params

    class TrackedParams(Params):
        """Params that note which names are read, so a cached function taking `p` reruns only
        when a parameter it uses changes. Reads also reach `parent`: an outer cached function
        depends on everything a cached function it calls reads."""

        def __init__(self, inner: Params, reads: set[str], parent: Any = None):
            self.__dict__.update(specs=inner.specs, _reads=reads, _parent=parent)

        def _note(self, name: str) -> None:
            self._reads.add(name)
            if self._parent is not None:
                self._parent._note(name)

        def __getattr__(self, name: str) -> Any:
            if not name.startswith("__"):
                self._note(name)
            return super().__getattr__(name)

        def __getitem__(self, name: str) -> Any:
            self._note(name)
            return super().__getitem__(name)

        def __contains__(self, name: object) -> bool:
            self._note(str(name))
            return super().__contains__(name)

        def get(self, name: str, default: Any = None) -> Any:
            self._note(name)
            return super().get(name, default)

        def __iter__(self):
            self._note(ALL)
            return super().__iter__()

        def values(self) -> dict[str, Any]:
            self._note(ALL)
            return super().values()

    return TrackedParams


_TrackedParams: type | None = None


def _tracker(p: Any, reads: set[str]) -> Any:
    global _TrackedParams
    if _TrackedParams is None:
        _TrackedParams = _tracked_params_class()
    return _TrackedParams(p, reads, p if isinstance(p, _TrackedParams) else None)


def _params_values_key(base: str, params: list[Any], names: list[str]) -> str:
    h = hashlib.blake2b(digest_size=20)
    h.update(base.encode())
    for p in params:
        vals = p.specs if ALL in names else {n: p.specs.get(n) for n in names}
        _hash_value({n: (s.value if s is not None else _MISSING) for n, s in vals.items()}, h)
    return h.hexdigest()


def _note_reads(params: list[Any], names: list[str]) -> None:
    """Tell an enclosing cached function what this one read (a hit doesn't read anything)."""
    for p in params:
        if _TrackedParams is not None and isinstance(p, _TrackedParams):
            for n in names:
                p._note(n)


# ---------------------------------------------------------------- the decorator

def cached(func: Callable) -> Callable:
    """Keep this function's results; see the module docstring for what makes a good candidate."""
    from .params import Params

    warned: set[str] = set()

    def uncached(reason: Exception, result_thunk: Callable[[], Any]) -> Any:
        if str(reason) not in warned:
            warned.add(str(reason))
            print(f"cadkit: {func.__qualname__} ran uncached: {reason}")
        return result_thunk()

    @functools.wraps(func)
    def wrapper(*args: Any, **kwargs: Any) -> Any:
        if os.environ.get("CADKIT_NO_FN_CACHE", "") not in ("", "0"):
            return func(*args, **kwargs)
        root = _root_for(func)
        # Params passed directly are keyed on the parameters the function reads, not on all of them
        p_args = [i for i, a in enumerate(args) if isinstance(a, Params)]
        p_kwargs = [k for k, a in kwargs.items() if isinstance(a, Params)]
        params = [args[i] for i in p_args] + [kwargs[k] for k in p_kwargs]
        global _active_root
        outer_root, _active_root = _active_root, root
        try:
            h = hashlib.blake2b(digest_size=20)
            h.update(_versions().encode())
            h.update(f"{func.__module__}.{func.__qualname__};".encode())
            _hash_function(func, h, root, set())
            h.update(b"args")
            _hash_value(["<params>" if i in p_args else a for i, a in enumerate(args)], h)
            _hash_value({k: "<params>" if k in p_kwargs else a for k, a in kwargs.items()}, h)
            key = h.hexdigest()
        except (Uncachable, RecursionError) as e:
            reason: Exception | None = e
        else:
            reason = None
        finally:
            _active_root = outer_root
        if reason is not None:
            return uncached(reason, lambda: func(*args, **kwargs))

        names: list[str] = []
        if params:
            index = _store.get(root, f"{key}-names")
            try:
                names = pickle.loads(index) if index is not None else []
            except Exception:  # noqa: BLE001
                index = None
            result_key = _params_values_key(key, params, names) if index is not None else None
        else:
            index, result_key = b"", key
        if result_key is not None:
            blob = _store.get(root, result_key)
            if blob is not None:
                try:
                    out = _decode(pickle.loads(blob))
                    _note_reads(params, names)
                    return out
                except Exception:  # noqa: BLE001 - a damaged entry is just a miss
                    pass

        if params:
            reads: set[str] = set()
            args = tuple(_tracker(a, reads) if i in p_args else a for i, a in enumerate(args))
            kwargs = {k: _tracker(a, reads) if k in p_kwargs else a for k, a in kwargs.items()}
        result = func(*args, **kwargs)
        try:
            blob = pickle.dumps(_encode(result), protocol=pickle.HIGHEST_PROTOCOL)
        except Uncachable as e:
            return uncached(e, lambda: result)
        if params:
            names = [ALL] if ALL in reads else sorted(reads)
            _store.put(root, f"{key}-names", pickle.dumps(names))
            result_key = _params_values_key(key, params, names)
        _store.put(root, result_key, blob)
        # A copy, like every later call gets: the same geometry (and fingerprints) on hits and misses
        return _decode(pickle.loads(blob))

    wrapper.__cadkit_cached__ = True  # type: ignore[attr-defined]
    return wrapper
