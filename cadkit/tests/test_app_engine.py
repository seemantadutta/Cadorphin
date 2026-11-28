"""Terminal `cadkit` runs handed to the desktop app's engine, and the engine reusing unchanged runs."""

from __future__ import annotations

import json
import socket
import threading

from test_serve_info import MODEL, Server


class FakeApp:
    """Stands in for the app's listener (app/src-tauri/src/bridge.rs): records requests, sends `answer`."""

    def __init__(self, root, answer):
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen()
        self.requests = []
        self.answer = answer
        (root / ".cad").mkdir(exist_ok=True)
        (root / ".cad" / "engine.json").write_text(json.dumps({"port": self.sock.getsockname()[1], "token": "t0k"}))
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self):
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            with conn:
                buf = b""
                while not buf.endswith(b"\n"):
                    buf += conn.recv(65536)
                msg = json.loads(buf)
                self.requests.append(msg)
                conn.sendall((json.dumps(self.answer(msg)) + "\n").encode())

    def close(self):
        self.sock.close()


def _result(op="check"):
    return {"ok": True, "op": op, "exit_code": 0, "bodies": [], "problems": [], "errors": [], "notes": [], "files": [],
            "model_reused": True}


def test_cli_runs_in_the_open_app(make_project, cli, monkeypatch):
    monkeypatch.delenv("CADKIT_NO_APP", raising=False)
    root = make_project(MODEL, params="size = 10\n")
    app = FakeApp(root, lambda msg: {"result": _result()})
    try:
        code, res = cli("check", str(root), "--timeout", "12")
    finally:
        app.close()
    assert code == 0 and res["model_reused"] and res["notes"][0] == "Ran in the Cadorphin app's engine"
    (msg,) = app.requests
    assert msg["token"] == "t0k" and msg["timeout"] == 12
    assert msg["request"]["op"] == "check" and msg["request"]["project"] == str(root.resolve())
    assert msg["request"]["cadkit"]  # so an engine of another version can decline


def test_cli_runs_the_model_itself_when_the_app_declines(make_project, cli, monkeypatch):
    monkeypatch.delenv("CADKIT_NO_APP", raising=False)
    root = make_project(MODEL, params="size = 10\n")
    app = FakeApp(root, lambda msg: {"result": {"fallback": "the app has another project open"}})
    try:
        code, res = cli("check", str(root))
    finally:
        app.close()
    assert code == 0 and len(app.requests) == 1
    assert res["bodies"][0]["bbox"] == [10.0, 10.0, 10.0] and "script_ms" in res


def test_cli_ignores_a_stale_engine_file(make_project, cli, monkeypatch):
    monkeypatch.delenv("CADKIT_NO_APP", raising=False)
    root = make_project(MODEL, params="size = 10\n")
    FakeApp(root, lambda msg: {}).close()  # the app crashed: the file is left, nothing listens
    code, res = cli("build", str(root))
    assert code == 0 and res["bodies"][0]["bbox"] == [10.0, 10.0, 10.0]


def test_serve_reuses_the_last_run_while_project_files_are_unchanged(make_project):
    root = make_project(MODEL, params="size = 10\n")
    s = Server()
    try:
        first = s.ask(op="build", project=str(root))["result"]
        assert "model_reused" not in first and first["log"] == "building 10"

        again = s.ask(op="check", project=str(root), level="full")["result"]
        assert again["model_reused"] and again["log"] == ""  # model.py didn't run again
        assert again["bodies"][0]["fingerprint"] == first["bodies"][0]["fingerprint"]

        (root / "notes.txt").write_text("any file in the project counts")
        assert "model_reused" not in s.ask(op="check", project=str(root))["result"]

        (root / "params.toml").write_text("size = 12\n", encoding="utf-8")
        r = s.ask(op="build", project=str(root))["result"]
        assert "model_reused" not in r and r["bodies"][0]["bbox"] == [12.0, 12.0, 12.0]

        # Going back to an earlier state (undo) reuses that run
        (root / "params.toml").write_text("size = 10\n", encoding="utf-8")
        r = s.ask(op="build", project=str(root))["result"]
        assert r["model_reused"] and r["bodies"][0]["bbox"] == [10.0, 10.0, 10.0]
        assert r["bodies"][0]["fingerprint"] == first["bodies"][0]["fingerprint"]

        # Edits under .cad (the engine's own output) don't count
        (root / ".cad" / "selection.json").write_text("{}")
        assert s.ask(op="build", project=str(root))["result"]["model_reused"]
    finally:
        s.close()


def test_serve_declines_requests_from_another_cadkit_version(make_project):
    root = make_project(MODEL, params="size = 10\n")
    s = Server()
    try:
        r = s.ask(op="check", project=str(root), cadkit="0.0.1")["result"]
        assert "fallback" in r
        assert s.ask(op="check", project=str(root), cadkit=s.ready["cadkit"])["result"]["ok"]
    finally:
        s.close()
