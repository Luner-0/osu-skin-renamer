//! Native window + system webview (WebView2 / WebKitGTK) showing index.html.
//! The page calls `window.ipc.postMessage({id, cmd, args})`; replies go back
//! through `__reply(id, ok, value)`.

use crate::realm::Edit;
use crate::{blob_path, config_dir, open_db, resolve_db, write_edits, write_files};
use base64::Engine;
use serde_json::{json, Value};
use std::borrow::Cow;
use std::fs;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Window, WindowBuilder};
use wry::http::Response;
use wry::{WebContext, WebViewBuilder};

const INDEX: &str = include_str!("index.html");

fn load_config() -> Value {
    fs::read_to_string(config_dir().join("config.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn osu_folder() -> Option<String> {
    load_config()["osuFolder"].as_str().map(String::from)
}

fn handle(cmd: &str, args: &Value, window: &Window) -> Result<Value, String> {
    let db = || resolve_db(osu_folder().as_deref());
    match cmd {
        "list" => {
            let skins = open_db(&db())?.skins()?;
            Ok(skins.iter().map(|s| json!({"id": s.id, "name": s.name, "creator": s.creator, "type": s.ty})).collect())
        }
        "getFolder" => Ok(json!(osu_folder())),
        "chooseFolder" => {
            let mut cfg = load_config();
            let mut dlg = rfd::FileDialog::new()
                .set_title("Choose your osu! data folder (the one containing client.realm)")
                .set_parent(window);
            if let Some(f) = osu_folder() {
                dlg = dlg.set_directory(f);
            }
            let Some(dir) = dlg.pick_folder() else { return Ok(Value::Null) };
            if !dir.join("client.realm").exists() {
                return Err(format!(
                    "No client.realm in \"{}\". Pick the osu! data folder: the one with client.realm, files/ and storage.ini in it.",
                    dir.display()
                ));
            }
            cfg["osuFolder"] = json!(dir.to_string_lossy());
            fs::create_dir_all(config_dir()).map_err(|e| e.to_string())?;
            fs::write(config_dir().join("config.json"), serde_json::to_string_pretty(&cfg).unwrap())
                .map_err(|e| e.to_string())?;
            Ok(cfg["osuFolder"].clone())
        }
        // One transaction + one backup for all pending renames.
        "save" => {
            let edits: Vec<_> = args[0]
                .as_array()
                .ok_or("bad save request")?
                .iter()
                .filter_map(|r| {
                    let field = |k: &str| r[k].as_str().map(String::from);
                    Some((field("id")?, Edit::Update { name: field("name"), creator: field("creator") }))
                })
                .collect();
            let (done, backup) = write_edits(&db(), &edits)?;
            Ok(json!({"renamed": done.len(), "backup": backup}))
        }
        "delete" => {
            let id = args[0].as_str().ok_or("bad delete request")?.to_string();
            let (done, backup) = write_edits(&db(), &[(id.clone(), Edit::Delete)])?;
            let (_, name) = done.into_iter().next().ok_or(format!("No skin with ID {id}"))?;
            Ok(json!({"name": name, "backup": backup}))
        }
        // ---- sprite editor ----
        "files" => {
            let files = open_db(&db())?.files(str_arg(args, 0)?)?;
            Ok(files.iter().map(|(name, hash)| json!({"name": name, "hash": hash})).collect())
        }
        // args: id, [{name, data: base64 | null}] — null removes the file.
        "saveFiles" => {
            let changes = args[1]
                .as_array()
                .ok_or("bad saveFiles request")?
                .iter()
                .map(|c| {
                    let name = c["name"].as_str().ok_or("bad file name")?.to_string();
                    Ok((name, c["data"].as_str().map(b64_decode).transpose()?))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let (n, backup) = write_files(&db(), str_arg(args, 0)?, changes)?;
            Ok(json!({"changed": n, "backup": backup}))
        }
        // args: skin id, filename, hash, staged base64 or null. Copies the file
        // to an edit folder and opens it in the default app; the page then
        // polls readIfChanged to pick up every save.
        "openExternal" => {
            let name = str_arg(args, 1)?;
            if name.split(['/', '\\']).any(|p| p.is_empty() || p == "..") {
                return Err(format!("Can't open \"{name}\" outside the edit folder"));
            }
            let bytes = match args[3].as_str() {
                Some(b64) => b64_decode(b64)?,
                None => {
                    let src = blob_path(&db(), str_arg(args, 2)?).ok_or("bad hash")?;
                    fs::read(&src).map_err(|e| format!("Reading {}: {e}", src.display()))?
                }
            };
            // Rebuild skin subfolders ("taiko/x.png") with native separators for explorer.
            let path = name.split(['/', '\\']).fold(edit_dir().join(str_arg(args, 0)?), |p, part| p.join(part));
            fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
            fs::write(&path, bytes).map_err(|e| e.to_string())?;
            open_in_default_app(&path)?;
            Ok(json!({"path": path, "mtime": mtime_ms(&path)}))
        }
        // args: path, last mtime. Returns {mtime, data} once the file has
        // changed and sat still for a moment (editors may write in chunks).
        "readIfChanged" => {
            let path = std::path::PathBuf::from(str_arg(args, 0)?);
            if !path.starts_with(edit_dir()) {
                return Err("not an edit file".into());
            }
            let (m, since) = (mtime_ms(&path), args[1].as_i64().unwrap_or(0));
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
            if m <= since || now - m < 400 {
                return Ok(Value::Null);
            }
            let bytes = fs::read(&path).map_err(|e| e.to_string())?;
            Ok(json!({"mtime": m, "data": base64::engine::general_purpose::STANDARD.encode(bytes)}))
        }
        _ => Err(format!("unknown command {cmd}")),
    }
}

fn str_arg(args: &Value, i: usize) -> Result<&str, String> {
    args[i].as_str().ok_or_else(|| format!("missing argument {i}"))
}

fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD.decode(s).map_err(|e| e.to_string())
}

fn edit_dir() -> std::path::PathBuf {
    config_dir().join("edit")
}

fn mtime_ms(p: &std::path::Path) -> i64 {
    fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64)
}

fn open_in_default_app(path: &std::path::Path) -> Result<(), String> {
    let opener = if cfg!(windows) { "explorer" } else { "xdg-open" };
    std::process::Command::new(opener).arg(path).spawn().map(drop).map_err(|e| format!("Couldn't open {}: {e}", path.display()))
}

/// app://localhost/file/<hash>/<name> serves a skin file from lazer's store
/// (for thumbnails); everything else is the page.
fn serve(path: &str) -> Response<Cow<'static, [u8]>> {
    let file = path.strip_prefix("/file/").and_then(|rest| {
        let (hash, name) = rest.split_once('/')?;
        let bytes = fs::read(blob_path(&resolve_db(osu_folder().as_deref()), hash)?).ok()?;
        let ext = name.rsplit('.').next()?.to_ascii_lowercase();
        let ty = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "wav" => "audio/wav",
            "ogg" => "audio/ogg",
            "mp3" => "audio/mpeg",
            _ => "application/octet-stream",
        };
        Some((bytes, ty))
    });
    let (body, ty) = match file {
        Some((b, ty)) => (Cow::Owned(b), ty),
        None => (Cow::Borrowed(INDEX.as_bytes()), "text/html; charset=utf-8"),
    };
    Response::builder().header("Content-Type", ty).body(body).unwrap()
}

pub fn run() {
    let event_loop = EventLoopBuilder::<String>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let window = WindowBuilder::new()
        .with_title("osu! skin renamer")
        .with_inner_size(LogicalSize::new(960.0, 720.0))
        .build(&event_loop)
        .expect("create window");

    // Keeps localStorage (tags) in our config dir instead of next to the exe.
    let mut ctx = WebContext::new(Some(config_dir().join("webview")));
    let builder = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_custom_protocol("app".into(), |_, req| serve(req.uri().path()))
        .with_url("app://localhost/")
        .with_background_color((0x0f, 0x10, 0x12, 0xff))
        .with_ipc_handler(move |req| {
            let _ = proxy.send_event(req.into_body());
        });
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window).expect("create webview");
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().unwrap()).expect("create webview")
    };

    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            // The page asks to confirm if there are unsaved renames, then sends "quit".
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                let _ = webview.evaluate_script("__tryClose()");
            }
            Event::UserEvent(msg) => {
                let req: Value = serde_json::from_str(&msg).unwrap_or_default();
                let cmd = req["cmd"].as_str().unwrap_or_default();
                if cmd == "quit" {
                    *flow = ControlFlow::Exit;
                    return;
                }
                let (ok, val) = match handle(cmd, &req["args"], &window) {
                    Ok(v) => (true, v),
                    Err(e) => (false, json!(e)),
                };
                let _ = webview.evaluate_script(&format!("__reply({},{ok},{val})", req["id"]));
            }
            _ => {}
        }
    });
}
