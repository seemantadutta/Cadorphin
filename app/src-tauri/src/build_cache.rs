//! Finished builds by project state, so undo (or setting a parameter back) shows the model at once.
//!
//! `.cad/cache/builds/<state>.json` is a build's manifest; `.cad/cache/builds/objects/` holds each
//! distinct body's viewer files once, compressed. The UI shows a cached build as a preview while the
//! normal rebuild runs and replaces it, so a wrong or outdated entry never stays on screen.
//!
//! cadkit's `.cad/out/<body>.key` says what a body's viewer files were made from. cadkit removes it
//! before rewriting the files and writes it again afterwards, so files are only cached when the key
//! is the same before and after reading them and matches the build's fingerprint: a build that
//! starts meanwhile can't get its files stored under this state.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::history::write_atomic;

/// Bump when the stored form changes: older entries are then ignored and age out.
const VERSION: &str = "1";
/// How the UI asks for a cached file (`load_asset`).
pub const PREFIX: &str = "cache:";
const MAX_OBJECT_BYTES: u64 = 256 << 20;

fn dir(root: &Path) -> PathBuf {
    root.join(".cad").join("cache").join("builds")
}

fn hash(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn is_hash(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn manifest_path(root: &Path, state: &str) -> PathBuf {
    let id = hash(&[VERSION, env!("CARGO_PKG_VERSION"), state]);
    dir(root).join(format!("{id}.json"))
}

fn object_path(root: &Path, id: &str) -> PathBuf {
    dir(root).join("objects").join(id)
}

/// Keeps a finished build. Ok(false) if it can't be cached (a failed build, or its files are already
/// being replaced by another). `limit` is the cache's size in bytes; 0 turns it off.
pub fn store(root: &Path, state: &str, result: &Value, limit: u64) -> Result<bool, String> {
    if limit == 0 {
        clear(root);
        return Ok(false);
    }
    if !matches!(result["exit_code"].as_i64(), Some(0 | 1)) {
        return Ok(false);
    }
    let objects = dir(root).join("objects");
    fs::create_dir_all(&objects).map_err(|e| format!("{}: {e}", objects.display()))?;
    let mut manifest = result.clone();
    manifest["log"] = json!("");
    for body in manifest["bodies"].as_array_mut().into_iter().flatten() {
        if body["glb"].is_null() {
            continue; // an invalid body has no viewer files
        }
        match store_body(root, body)? {
            Some((glb, topo)) => {
                body["glb"] = json!(format!("{PREFIX}{glb}"));
                body["topo"] = json!(format!("{PREFIX}{topo}"));
            }
            None => return Ok(false),
        }
    }
    write_atomic(&manifest_path(root, state), manifest.to_string().as_bytes())?;
    prune(root, limit);
    Ok(true)
}

/// Stores one body's files unless they are there already. None if they don't belong to this build.
fn store_body(root: &Path, body: &Value) -> Result<Option<(String, String)>, String> {
    let (Some(name), Some(fingerprint)) = (body["name"].as_str(), body["fingerprint"].as_str()) else { return Ok(None) };
    let valid = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-');
    if !valid || fingerprint.is_empty() {
        return Ok(None);
    }
    let out = root.join(".cad").join("out");
    let key_path = out.join(format!("{name}.key"));
    let Ok(key) = fs::read_to_string(&key_path) else { return Ok(None) };
    let color = body["color"].as_str().unwrap_or("None");
    let parts: Vec<&str> = key.split('|').collect();
    if !(parts.contains(&fingerprint) && parts.contains(&color)) {
        return Ok(None);
    }
    let ids = [hash(&[VERSION, name, &key, "glb"]), hash(&[VERSION, name, &key, "topo"])];
    for (id, ext) in ids.iter().zip(["glb", "topo.json"]) {
        let path = object_path(root, id);
        if path.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(out.join(format!("{name}.{ext}"))) else { return Ok(None) };
        if fs::read_to_string(&key_path).ok().as_ref() != Some(&key) {
            return Ok(None); // being rewritten
        }
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        let packed = enc.write_all(&bytes).and_then(|_| enc.finish()).map_err(|e| e.to_string())?;
        write_atomic(&path, &packed)?;
    }
    let [glb, topo] = ids;
    Ok(Some((glb, topo)))
}

/// The cached build of this state, if all its files are there.
pub fn find(root: &Path, state: &str) -> Option<Value> {
    let path = manifest_path(root, state);
    let manifest: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    if !objects_of(&manifest)?.iter().all(|id| object_path(root, id).is_file()) {
        let _ = fs::remove_file(&path);
        return None;
    }
    if let Ok(f) = fs::OpenOptions::new().append(true).open(&path) {
        let _ = f.set_modified(SystemTime::now()); // most recently used: pruned last
    }
    Some(manifest)
}

/// Reads one cached file (`id` is what follows PREFIX).
pub fn load(root: &Path, id: &str) -> Result<Vec<u8>, String> {
    if !is_hash(id) {
        return Err("Not a cached file".into());
    }
    let gone = |_| "The cached file is gone or damaged".to_string();
    let path = object_path(root, id);
    let packed = fs::read(&path).map_err(gone)?;
    let mut bytes = vec![];
    let read = flate2::read::ZlibDecoder::new(&packed[..]).take(MAX_OBJECT_BYTES).read_to_end(&mut bytes);
    if read.is_err() {
        let _ = fs::remove_file(&path); // stored again by the next build that has it
    }
    read.map_err(gone)?;
    Ok(bytes)
}

/// Objects a manifest uses; None if it isn't one of ours.
fn objects_of(manifest: &Value) -> Option<Vec<String>> {
    let mut ids = vec![];
    for body in manifest["bodies"].as_array()? {
        for field in ["glb", "topo"] {
            if let Some(v) = body[field].as_str() {
                ids.push(v.strip_prefix(PREFIX).filter(|id| is_hash(id))?.to_string());
            }
        }
    }
    Some(ids)
}

pub fn clear(root: &Path) {
    let _ = fs::remove_dir_all(dir(root));
}

/// Drops the least recently used builds until the rest fit in `limit`, and files no build uses.
pub fn prune(root: &Path, limit: u64) {
    if limit == 0 {
        return clear(root);
    }
    let mut builds: Vec<(SystemTime, PathBuf, u64, Vec<String>)> = vec![];
    for entry in fs::read_dir(dir(root)).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let ids = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|m| objects_of(&m));
        match ids {
            Some(ids) => builds.push((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), path, meta.len(), ids)),
            None => drop(fs::remove_file(path)), // damaged
        }
    }
    let sizes: BTreeMap<String, u64> = fs::read_dir(dir(root).join("objects"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.metadata().ok()?.len())))
        .collect();
    builds.sort_by_key(|b| std::cmp::Reverse(b.0)); // newest first
    let (mut total, mut used, mut full) = (0u64, BTreeSet::new(), false);
    for (_, path, len, ids) in builds {
        let new: BTreeSet<&String> = ids.iter().filter(|id| !used.contains(*id)).collect();
        let cost = len + new.iter().map(|id| sizes.get(*id).copied().unwrap_or(0)).sum::<u64>();
        full = full || total + cost > limit;
        if full {
            let _ = fs::remove_file(path);
        } else {
            total += cost;
            used.extend(ids);
        }
    }
    for id in sizes.keys().filter(|id| !used.contains(*id)) {
        let _ = fs::remove_file(object_path(root, id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct Project(PathBuf);
    const BIG: u64 = 1 << 30;

    impl Project {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let root = std::env::temp_dir().join(format!("cadorphin-builds-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join(".cad/out")).unwrap();
            Self(root)
        }
        /// As cadkit leaves a body on disk after building it.
        fn body(&self, name: &str, fp: &str, data: &str) -> Value {
            let out = self.0.join(".cad/out");
            fs::write(out.join(format!("{name}.key")), format!("v1|1.0.0|viewer|{fp}|#112233|0.1|0.5")).unwrap();
            fs::write(out.join(format!("{name}.glb")), data).unwrap();
            fs::write(out.join(format!("{name}.topo.json")), format!("topo {data}")).unwrap();
            json!({"name": name, "fingerprint": fp, "color": "#112233", "glb": format!(".cad/out/{name}.glb"),
                   "topo": format!(".cad/out/{name}.topo.json")})
        }
        fn objects(&self) -> usize {
            fs::read_dir(dir(&self.0).join("objects")).map(|d| d.count()).unwrap_or(0)
        }
        fn glb(&self, manifest: &Value, i: usize) -> String {
            let id = manifest["bodies"][i]["glb"].as_str().unwrap().strip_prefix(PREFIX).unwrap();
            String::from_utf8(load(&self.0, id).unwrap()).unwrap()
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn result(bodies: Vec<Value>) -> Value {
        json!({"exit_code": 0, "bodies": bodies, "problems": [], "errors": [], "log": "noise"})
    }

    /// Random-looking text that doesn't compress away, so sizes mean something.
    fn noise(seed: &str) -> String {
        (0..64).map(|i| hash(&[seed, &i.to_string()])).collect()
    }

    #[test]
    fn an_earlier_build_comes_back_after_its_files_were_replaced() {
        let p = Project::new();
        let lid = p.body("lid", "L1", "lid data");
        assert!(store(&p.0, "s1", &result(vec![p.body("case", "C1", "old case"), lid.clone()]), BIG).unwrap());
        assert!(store(&p.0, "s2", &result(vec![p.body("case", "C2", "new case"), lid]), BIG).unwrap());
        assert_eq!(p.objects(), 6); // the lid is stored once
        let (s1, s2) = (find(&p.0, "s1").unwrap(), find(&p.0, "s2").unwrap());
        assert_eq!((p.glb(&s1, 0), p.glb(&s2, 0), p.glb(&s1, 1)), ("old case".into(), "new case".into(), "lid data".into()));
        assert_eq!(s1["log"], "");
        assert!(find(&p.0, "never built").is_none());
    }

    #[test]
    fn files_of_another_build_are_never_stored() {
        let p = Project::new();
        let mine = p.body("case", "C1", "mine");
        p.body("case", "C2", "another build's"); // replaced before we got to it
        assert!(!store(&p.0, "s1", &result(vec![mine.clone()]), BIG).unwrap());
        fs::remove_file(p.0.join(".cad/out/case.key")).unwrap(); // half-written
        assert!(!store(&p.0, "s1", &result(vec![mine]), BIG).unwrap());
        assert!(find(&p.0, "s1").is_none());
    }

    #[test]
    fn failed_builds_are_not_cached_but_invalid_bodies_are_fine() {
        let p = Project::new();
        for code in [2, 3] {
            let mut r = result(vec![]);
            r["exit_code"] = json!(code);
            assert!(!store(&p.0, "s", &r, BIG).unwrap());
        }
        let mut r = result(vec![json!({"name": "bad", "fingerprint": "X", "valid": false}), p.body("ok", "O", "x")]);
        r["exit_code"] = json!(1);
        assert!(store(&p.0, "s", &r, BIG).unwrap());
        assert_eq!(find(&p.0, "s").unwrap()["bodies"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn the_least_recently_used_builds_go_first() {
        let p = Project::new();
        let mut newest = SystemTime::now();
        for i in 0..4 {
            let body = p.body("case", &format!("C{i}"), &noise(&i.to_string()));
            store(&p.0, &format!("s{i}"), &result(vec![body]), BIG).unwrap();
            newest = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1000 + i);
            let f = fs::OpenOptions::new().append(true).open(manifest_path(&p.0, &format!("s{i}"))).unwrap();
            f.set_modified(newest).unwrap();
        }
        let _ = newest;
        assert!(find(&p.0, "s0").is_some()); // used just now, so kept although it is the oldest
        let one: u64 = fs::read_dir(dir(&p.0).join("objects")).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum::<u64>() / 4;
        prune(&p.0, one * 2 + one / 2);
        let kept: Vec<bool> = (0..4).map(|i| find(&p.0, &format!("s{i}")).is_some()).collect();
        assert_eq!(kept, [true, false, false, true]);
        assert_eq!(p.objects(), 4);
    }

    #[test]
    fn off_means_empty() {
        let p = Project::new();
        let r = result(vec![p.body("case", "C1", "x")]);
        store(&p.0, "s", &r, BIG).unwrap();
        assert!(!store(&p.0, "s", &r, 0).unwrap());
        assert!(!dir(&p.0).exists() && find(&p.0, "s").is_none());
    }

    #[test]
    fn missing_or_damaged_files_are_a_miss_and_recover() {
        let p = Project::new();
        let r = result(vec![p.body("case", "C1", "data")]);
        store(&p.0, "s", &r, BIG).unwrap();
        let id = find(&p.0, "s").unwrap()["bodies"][0]["glb"].as_str().unwrap()[PREFIX.len()..].to_string();
        fs::write(object_path(&p.0, &id), "garbage").unwrap();
        assert!(load(&p.0, &id).is_err());
        assert!(find(&p.0, "s").is_none());
        store(&p.0, "s", &r, BIG).unwrap();
        assert_eq!(p.glb(&find(&p.0, "s").unwrap(), 0), "data");
        fs::write(manifest_path(&p.0, "s"), "{").unwrap();
        assert!(find(&p.0, "s").is_none());
        for bad in ["../../x", "", "zz", &"g".repeat(64)] {
            assert!(load(&p.0, bad).is_err());
        }
    }

    /// Times a real project's build: CADORPHIN_BENCH=<project that has been built> cargo test --release bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench() {
        let root = PathBuf::from(std::env::var("CADORPHIN_BENCH").unwrap());
        let mut r: Value = serde_json::from_slice(&fs::read(root.join(".cad/manifest.json")).unwrap()).unwrap();
        r["exit_code"] = json!(0);
        let ms = |t: std::time::Instant| t.elapsed().as_secs_f64() * 1000.0;
        clear(&root);
        for label in ["store, all new", "store, all there"] {
            let t = std::time::Instant::now();
            assert!(store(&root, "bench", &r, BIG).unwrap());
            println!("{label}: {:.1} ms", ms(t));
        }
        let t = std::time::Instant::now();
        let state = crate::history::History::load(&root, 200).unwrap().state_id().unwrap();
        println!("project state: {:.1} ms ({})", ms(t), &state[..8]);
        let t = std::time::Instant::now();
        let m = find(&root, "bench").unwrap();
        let n: usize = objects_of(&m).unwrap().iter().map(|id| load(&root, id).unwrap().len()).sum();
        println!("find and load all: {:.1} ms, {n} bytes", ms(t));
        let packed: u64 = fs::read_dir(dir(&root).join("objects")).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum();
        println!("on disk: {packed} bytes");
        clear(&root);
    }
}
