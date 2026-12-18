//! Downloads beatmaps that are in a collection but not installed, from public
//! osu! beatmap mirrors, and hands the .osz files to osu!lazer to import.
//!
//! A collection only knows each map's MD5, so every hash is first looked up on
//! a mirror to find its beatmap set; each set is then downloaded once. The job
//! runs on its own thread and reports through `report` (shown in the page).

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// MD5 → beatmap JSON with `beatmapset_id`. Tried in order.
const LOOKUP: &[&str] = &["https://catboy.best/api/v2/md5/", "https://osu.direct/api/v2/md5/"];
/// Beatmap set id → .osz. Tried in order.
const DOWNLOAD: &[&str] = &["https://catboy.best/d/", "https://osu.direct/api/d/"];
const MAX_OSZ: u64 = 400 * 1024 * 1024;

static RUNNING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);

pub fn cancel() {
    CANCEL.store(true, Ordering::SeqCst);
}

pub fn downloads_dir() -> PathBuf {
    crate::config_dir().join("downloads")
}

fn agent() -> ureq::Agent {
    #[allow(deprecated)] // ring has no post-quantum key exchange yet; fine for downloading maps
    let _ = rustls::crypto::ring::default_provider().install_default();
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_recv_body(Some(Duration::from_secs(600)))
        .user_agent(concat!("osu-tools/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// GET that waits and retries when the mirror says "too many requests".
fn get(agent: &ureq::Agent, url: &str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    let mut tries = 0;
    loop {
        match agent.get(url).call() {
            Err(ureq::Error::StatusCode(429)) if tries < 3 && !CANCEL.load(Ordering::SeqCst) => {
                tries += 1;
                std::thread::sleep(Duration::from_secs(10 * tries));
            }
            r => return r,
        }
    }
}

fn is_md5(h: &str) -> bool {
    h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Beatmap set id for a map's MD5: Ok(None) when no mirror knows it
/// (usually the map was updated or deleted since it went into the collection).
fn lookup_set(agent: &ureq::Agent, md5: &str) -> Result<Option<i64>, String> {
    let (mut last_err, mut unknown) = (None, false);
    for base in LOOKUP {
        match get(agent, &format!("{base}{md5}")) {
            Ok(mut res) => {
                let text = res.body_mut().read_to_string().map_err(|e| e.to_string())?;
                let v: Value = serde_json::from_str(&text).unwrap_or_default();
                match v["beatmapset_id"].as_i64() {
                    Some(id) if id > 0 => return Ok(Some(id)),
                    _ => last_err = Some(format!("{base}: unexpected answer")),
                }
            }
            Err(ureq::Error::StatusCode(404)) => unknown = true,
            Err(e) => last_err = Some(e.to_string()),
        }
    }
    if unknown {
        return Ok(None);
    }
    Err(last_err.unwrap_or_default())
}

/// Downloads set `id` into `dir` as `<id>.osz` (written to a .part file first).
fn download_set(agent: &ureq::Agent, id: i64, dir: &Path) -> Result<PathBuf, String> {
    let path = dir.join(format!("{id}.osz"));
    if fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
        return Ok(path);
    }
    let part = dir.join(format!("{id}.osz.part"));
    let mut last_err = String::new();
    for base in DOWNLOAD {
        if CANCEL.load(Ordering::SeqCst) {
            break;
        }
        let res = get(agent, &format!("{base}{id}"));
        let mut res = match res {
            Ok(r) => r,
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        let result = (|| -> Result<(), String> {
            let mut reader = res.body_mut().with_config().limit(MAX_OSZ).reader();
            let mut out = fs::File::create(&part).map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 64 * 1024];
            let mut first = true;
            loop {
                if CANCEL.load(Ordering::SeqCst) {
                    return Err("cancelled".into());
                }
                let n = reader.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                // .osz is a zip: anything else is an error page.
                if first && !buf[..n].starts_with(b"PK") {
                    return Err("mirror sent something that isn't a beatmap".into());
                }
                first = false;
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
            }
            if first {
                return Err("empty download".into());
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                fs::rename(&part, &path).map_err(|e| e.to_string())?;
                return Ok(path);
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                last_err = e;
            }
        }
    }
    Err(if CANCEL.load(Ordering::SeqCst) { "cancelled".into() } else { last_err })
}

/// Removes leftovers older than a week (osu! normally deletes an .osz once imported).
fn clean_old(dir: &Path) {
    let week = Duration::from_secs(7 * 24 * 3600);
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age > week);
        if old {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// osu!lazer's executable, where its installer puts it.
fn lazer_exe() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let p = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("osulazer").join("current").join("osu!.exe");
        p.exists().then_some(p)
    }
    #[cfg(not(windows))]
    None
}

/// Asks osu!lazer to import the files: starting osu!.exe with file paths
/// imports them (a running osu! gets them passed over). Without a known exe,
/// each file is opened with its default app, which is osu! when lazer is installed.
/// Returns false when nothing could be started.
fn import(files: &[PathBuf]) -> bool {
    if files.is_empty() {
        return true;
    }
    if let Some(exe) = lazer_exe() {
        // Windows command lines max out at 32k characters.
        for (i, chunk) in files.chunks(200).enumerate() {
            if i > 0 {
                std::thread::sleep(Duration::from_secs(15)); // let the first instance start up
            }
            if std::process::Command::new(&exe).args(chunk).spawn().is_err() {
                return false;
            }
        }
        return true;
    }
    let opener = if cfg!(windows) { "explorer" } else { "xdg-open" };
    if files.len() == 1 {
        return std::process::Command::new(opener).arg(&files[0]).spawn().is_ok();
    }
    false
}

pub fn open_folder() -> Result<(), String> {
    let dir = downloads_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let opener = if cfg!(windows) { "explorer" } else { "xdg-open" };
    std::process::Command::new(opener).arg(&dir).spawn().map(drop).map_err(|e| e.to_string())
}

/// Starts the background job for `hashes`. `report` gets JSON events:
/// {kind: "progress", done, total, text} and finally
/// {kind: "done", sets, downloaded, notFound: [md5], failed: [{set, error}], imported, folder, cancelled}.
pub fn start(hashes: Vec<String>, report: impl Fn(Value) + Send + 'static) -> Result<(), String> {
    let hashes: BTreeSet<String> = hashes.into_iter().map(|h| h.to_ascii_lowercase()).filter(|h| is_md5(h)).collect();
    if hashes.is_empty() {
        return Err("Nothing to download.".into());
    }
    if RUNNING.swap(true, Ordering::SeqCst) {
        return Err("A download is already running.".into());
    }
    CANCEL.store(false, Ordering::SeqCst);
    let dir = downloads_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        RUNNING.store(false, Ordering::SeqCst);
        return Err(format!("{}: {e}", dir.display()));
    }
    std::thread::spawn(move || {
        clean_old(&dir);
        let agent = agent();
        let cancelled = || CANCEL.load(Ordering::SeqCst);
        let total = hashes.len();
        // Each set is downloaded as soon as its first map is found, and passed
        // to osu! in batches, so a big download imports as it goes.
        let mut sets = BTreeSet::new();
        let (mut not_found, mut failed) = (Vec::new(), Vec::new());
        let (mut pending, mut downloaded) = (Vec::new(), 0usize);
        let mut imported = true;
        let mut last_import: Option<Instant> = None;
        let can_batch = lazer_exe().is_some();
        for (i, h) in hashes.iter().enumerate() {
            if cancelled() {
                break;
            }
            let progress = |what: String| {
                report(json!({"kind": "progress", "done": i, "total": total,
                    "text": format!("Map {}/{total} · {downloaded} {} downloaded · {what}", i + 1, if downloaded == 1 { "set" } else { "sets" })}));
            };
            progress("looking up…".into());
            let id = match lookup_set(&agent, h) {
                Ok(Some(id)) => id,
                Ok(None) => {
                    not_found.push(h.clone());
                    continue;
                }
                Err(e) => {
                    failed.push(json!({"md5": h, "error": e}));
                    continue;
                }
            };
            if !sets.insert(id) {
                continue; // another difficulty of a set we already have
            }
            progress(format!("downloading set #{id}…"));
            match download_set(&agent, id, &dir) {
                Ok(p) => {
                    pending.push(p);
                    downloaded += 1;
                }
                Err(e) if e == "cancelled" => break,
                Err(e) => failed.push(json!({"set": id, "error": e})),
            }
            // Give a just-started osu! time to come up before sending more.
            let settled = last_import.is_none_or(|t| t.elapsed() > Duration::from_secs(30));
            if can_batch && pending.len() >= 25 && settled {
                imported &= import(&pending);
                pending.clear();
                last_import = Some(Instant::now());
            }
        }
        if !pending.is_empty() {
            report(json!({"kind": "progress", "done": total, "total": total, "text": "Sending the maps to osu! to import…"}));
            if let Some(t) = last_import {
                std::thread::sleep(Duration::from_secs(30).saturating_sub(t.elapsed()));
            }
            imported &= import(&pending);
        }
        report(json!({
            "kind": "done", "sets": sets.len(), "downloaded": downloaded, "notFound": not_found, "failed": failed,
            "imported": imported, "folder": dir, "cancelled": cancelled(),
        }));
        RUNNING.store(false, Ordering::SeqCst);
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Talks to the real mirrors: cargo test --release -- --ignored mirror
    #[test]
    #[ignore]
    fn mirror() {
        let agent = agent();
        assert_eq!(lookup_set(&agent, "0bca43ebbcc2a0cee849c21553029da8").unwrap(), Some(1942294));
        assert_eq!(lookup_set(&agent, &"f".repeat(32)).unwrap(), None);
        let dir = std::env::temp_dir().join(format!("osr-dl-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let p = download_set(&agent, 1942294, &dir).unwrap();
        let bytes = fs::read(&p).unwrap();
        assert!(bytes.starts_with(b"PK") && bytes.len() > 1_000_000);
        let _ = fs::remove_dir_all(dir);
    }
}
