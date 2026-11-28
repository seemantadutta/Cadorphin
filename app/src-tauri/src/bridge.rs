//! Lets `cadkit build/check/export` in a terminal run in the app's engine.
//!
//! An agent's `cadkit check` would otherwise start its own Python, import build123d and run the
//! model again, seconds after the app did exactly that for its rebuild. While a project is open,
//! the app listens on a local port and writes it to `.cad/engine.json` with a random token; the
//! cadkit CLI sends its request there (cadkit/src/cadkit/cli.py, `via_app`) and falls back to its
//! own worker if anything goes wrong. Requests join the app's own builds in the engine's queue,
//! so the two never compete for the CPU, and only the open project is accepted.
//!
//! Protocol: one JSON line each way.
//!     -> {"token": "...", "timeout": 30, "request": {"op": "check", "project": "...", ...}}
//!     <- {"result": {...same JSON as `cadkit check --json`...}}   or   {"result": {"fallback": "why"}}

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use crate::{clean_path, engine_request, project_root};

const FILE: &str = "engine.json";
const OPS: &[&str] = &["build", "check", "export"];
const MAX_REQUEST: u64 = 1 << 20;
const MAX_TIMEOUT_S: f64 = 600.0;

pub struct Bridge {
    pub port: u16,
    pub token: String,
}

/// Starts listening on 127.0.0.1. None if the port can't be opened: the CLI then just runs
/// models itself, as it does when the app isn't running.
pub fn start(app: &AppHandle) -> Option<Bridge> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    let token = random_token();
    let (app2, token2) = (app.clone(), token.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (app, token) = (app2.clone(), token2.clone());
            std::thread::spawn(move || handle(&app, &token, stream));
        }
    });
    Some(Bridge { port, token })
}

/// 128 bits from the standard library's randomly seeded hasher (seeded from the OS).
fn random_token() -> String {
    use std::hash::{BuildHasher, Hasher};
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    (0..2u64)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(i);
            h.write_u128(nanos);
            h.write_u32(std::process::id());
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// Tells the CLI in `root` where to find the engine.
pub fn advertise(bridge: &Bridge, root: &Path) {
    let dir = root.join(".cad");
    let info = json!({"port": bridge.port, "token": bridge.token, "pid": std::process::id()});
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = crate::write_atomic(&dir.join(FILE), info.to_string().as_bytes());
    }
}

/// Removes `root/.cad/engine.json`, unless another Cadorphin window has since claimed the project.
pub fn withdraw(bridge: &Bridge, root: &Path) {
    let path = root.join(".cad").join(FILE);
    let ours = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|v| v["token"] == json!(bridge.token))
        .unwrap_or(false);
    if ours {
        let _ = std::fs::remove_file(path);
    }
}

fn fallback(why: &str) -> Value {
    json!({"result": {"fallback": why}})
}

fn handle(app: &AppHandle, token: &str, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(writer) = stream.try_clone() else { return };
    let mut line = String::new();
    if BufReader::new(stream.take(MAX_REQUEST)).read_line(&mut line).is_err() {
        return;
    }
    let answer = answer(app, token, &line);
    let mut writer = writer;
    let _ = writer.write_all(format!("{answer}\n").as_bytes());
    let _ = writer.flush();
}

fn answer(app: &AppHandle, token: &str, line: &str) -> Value {
    let Ok(msg) = serde_json::from_str::<Value>(line) else { return fallback("not a cadkit request") };
    if msg["token"].as_str() != Some(token) {
        return fallback("wrong token");
    }
    let req = msg["request"].clone();
    let op = req["op"].as_str().unwrap_or_default().to_string();
    if !OPS.contains(&op.as_str()) {
        return fallback("the app only runs build, check and export");
    }
    let Ok(open) = project_root(app) else { return fallback("no project is open") };
    let asked = req["project"].as_str().map(|p| clean_path(Path::new(p)));
    if !matches!(asked, Some(Ok(ref p)) if *p == open) {
        return fallback("the app has another project open");
    }
    let timeout = msg["timeout"].as_f64().unwrap_or(30.0).clamp(1.0, MAX_TIMEOUT_S);
    let level = req["level"].as_str().unwrap_or_default().to_string();
    let _ = app.emit("agent-run", json!({"op": op, "level": level, "running": true}));
    match engine_request(app, req, Duration::from_secs_f64(timeout)) {
        Ok(res) => {
            let summary = json!({
                "op": op, "level": level, "running": false,
                "exit_code": res["exit_code"], "duration_ms": res["duration_ms"],
                "model_reused": res["model_reused"], "problems": res["problems"],
            });
            let _ = app.emit("agent-run", summary);
            json!({"result": res})
        }
        Err(e) => {
            let _ = app.emit("agent-run", json!({"op": op, "level": level, "running": false, "exit_code": 2}));
            fallback(&e)
        }
    }
}
