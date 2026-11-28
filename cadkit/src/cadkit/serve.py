"""`cadkit serve`: a long-lived worker for the desktop app.

Importing build123d takes seconds, far too slow to pay on every rebuild. The app starts one
`cadkit serve` process, which imports build123d once and then answers requests:

    stdin:  {"id": 1, "op": "build", "project": "/path/to/project", "quality": "coarse"}
    stdout: {"id": 1, "result": { ...same JSON as `cadkit build --json`... }}

The first stdout line is {"ready": true, "cadkit": "...", "build123d": "..."}.
Requests are handled one at a time. While the desktop app has a project open, it also forwards
`cadkit build/check/export` runs from the terminal here (see cli.via_app), and a request whose
project files haven't changed since the last one reuses that run's bodies instead of running
model.py again. The caller enforces timeouts by killing the process.
Anything the model prints is captured into the result's "log"; stray C-level output goes to stderr,
so stdout carries only protocol lines.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import sys
import time
import traceback


def main() -> int:
    # Keep a private handle on the real stdout for protocol lines, then point fd 1 at stderr
    # so output from C libraries (OpenCASCADE) can't corrupt the protocol.
    proto = os.fdopen(os.dup(sys.stdout.fileno()), "w", encoding="utf-8", buffering=1)
    os.dup2(sys.stderr.fileno(), sys.stdout.fileno())

    from . import __version__, worker
    from .worker import execute

    worker.REUSE_RUNS = True  # an unchanged project reuses the last run's bodies (see worker.run_model)

    t0 = time.perf_counter()
    import build123d

    _send(proto, {"ready": True, "cadkit": __version__, "build123d": build123d.__version__,
                  "startup_ms": round((time.perf_counter() - t0) * 1000)})

    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req_id = None
        try:
            req = json.loads(line)
            req_id = req.get("id")
            if req.get("op") == "shutdown":
                _send(proto, {"id": req_id, "result": {"ok": True}})
                break
            if req.get("cadkit") not in (None, __version__):
                # Forwarded from a `cadkit` CLI of another version (see cli.via_app): it runs the model itself
                _send(proto, {"id": req_id, "result": {"fallback": f"the app runs cadkit {__version__}"}})
                continue
            log = io.StringIO()
            with contextlib.redirect_stdout(log), contextlib.redirect_stderr(log):
                result = execute(req)
            result["log"] = "\n".join(l for l in log.getvalue().splitlines() if "cannot open font" not in l)
            _send(proto, {"id": req_id, "result": result})
        except Exception as e:  # noqa: BLE001 - never die on a bad request
            _send(proto, {"id": req_id, "error": f"{type(e).__name__}: {e}", "traceback": traceback.format_exc()})
    return 0


def _send(proto, obj) -> None:
    proto.write(json.dumps(obj) + "\n")
    proto.flush()
