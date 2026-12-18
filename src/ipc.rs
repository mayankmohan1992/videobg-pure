//! Minimal mpv-compatible JSON IPC server over a Unix socket.
//!
//! Speaks newline-delimited JSON:
//!   request:  {"command":[...],"request_id":N}
//!   response: {"request_id":N,"error":"success|...","data":...}
//!
//! Supports the subset the videobg plugin uses: get_property path/time-pos/
//! duration/pause/mute/track-list; set_property mute/pause/user-agent/
//! http-header-fields; commands loadfile (replace) and audio-add.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::control::Shared;

pub fn spawn(socket_path: &Path, shared: Arc<Shared>) -> Result<()> {
    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("bind IPC socket {}", socket_path.display()))?;
    log::info!("IPC socket listening at {}", socket_path.display());
    std::thread::Builder::new()
        .name("ipc-accept".into())
        .spawn(move || {
            for conn in listener.incoming() {
                match conn {
                    Ok(stream) => {
                        let shared = shared.clone();
                        let _ = std::thread::Builder::new()
                            .name("ipc-conn".into())
                            .spawn(move || {
                                let _ = handle_conn(stream, shared);
                            });
                    }
                    Err(e) => {
                        log::debug!("IPC accept: {e}");
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
        })
        .context("spawn IPC accept thread")?;
    Ok(())
}

fn handle_conn(stream: UnixStream, shared: Arc<Shared>) -> std::io::Result<()> {
    let reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;
    for line in reader.lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::InvalidData {
                    // Non-UTF8 line: reply with parse error and keep going.
                    let _ = writeln!(writer, "{}", json!({"error": "invalid utf-8"}));
                    continue;
                }
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => handle_request(&v, &shared),
            Err(_) => json!({"error": "invalid json"}),
        };
        writeln!(writer, "{response}")?;
        writer.flush()?;
    }
    Ok(())
}

fn err(id: Option<i64>, msg: &str) -> Value {
    let mut obj = serde_json::Map::new();
    if let Some(id) = id {
        obj.insert("request_id".into(), json!(id));
    }
    obj.insert("error".into(), json!(msg));
    Value::Object(obj)
}

fn ok(id: Option<i64>, data: Option<Value>) -> Value {
    let mut obj = serde_json::Map::new();
    if let Some(id) = id {
        obj.insert("request_id".into(), json!(id));
    }
    obj.insert("error".into(), json!("success"));
    if let Some(d) = data {
        obj.insert("data".into(), d);
    }
    Value::Object(obj)
}

fn parse_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|x| x != 0.0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "yes" | "true" | "on" | "1" => Some(true),
            "no" | "false" | "off" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn handle_request(req: &Value, shared: &Shared) -> Value {
    let id = req.get("request_id").and_then(|v| v.as_i64());
    let Some(cmd) = req.get("command").and_then(|v| v.as_array()) else {
        return err(id, "missing command");
    };
    let Some(name) = cmd.first().and_then(|v| v.as_str()) else {
        return err(id, "empty command");
    };
    match name {
        "get_property" => {
            let Some(prop) = cmd.get(1).and_then(|v| v.as_str()) else {
                return err(id, "missing property name");
            };
            let data = match prop {
                "path" | "filename" => json!(shared.path()),
                "time-pos" => json!(shared.time_pos_secs()),
                "duration" => json!(shared.duration_secs()),
                "pause" => json!(shared.is_paused()),
                "mute" => json!(shared.is_muted()),
                "track-list" => {
                    if shared.audio_selected() {
                        json!([{
                            "id": 1,
                            "type": "audio",
                            "selected": true,
                            "external": true,
                        }])
                    } else {
                        json!([])
                    }
                }
                "media-title" => json!(shared.path()),
                "idle-active" => json!(!shared.loaded()),
                "eof-reached" => json!(false),
                _ => return err(id, "property unavailable"),
            };
            ok(id, Some(data))
        }
        "set_property" => {
            let Some(prop) = cmd.get(1).and_then(|v| v.as_str()) else {
                return err(id, "missing property name");
            };
            let Some(value) = cmd.get(2) else {
                return err(id, "missing property value");
            };
            match prop {
                "pause" => match parse_bool(value) {
                    Some(b) => {
                        shared.set_pause(b);
                        ok(id, None)
                    }
                    None => err(id, "invalid parameter"),
                },
                "mute" => match parse_bool(value) {
                    Some(b) => {
                        shared.set_mute(b);
                        ok(id, None)
                    }
                    None => err(id, "invalid parameter"),
                },
                "user-agent" => {
                    let Some(ua) = value.as_str() else {
                        return err(id, "invalid parameter");
                    };
                    shared.set_user_agent(ua.to_string());
                    ok(id, None)
                }
                "http-header-fields" => {
                    let lines: Vec<String> = match value {
                        Value::Array(a) => a
                            .iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect(),
                        Value::String(s) => s
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect(),
                        _ => return err(id, "invalid parameter"),
                    };
                    shared.set_header_fields(&lines);
                    ok(id, None)
                }
                _ => err(id, "property unavailable"),
            }
        }
        "loadfile" => {
            let Some(url) = cmd.get(1).and_then(|v| v.as_str()) else {
                return err(id, "missing url");
            };
            shared.request_load(url.to_string());
            ok(id, None)
        }
        "audio-add" => {
            let Some(url) = cmd.get(1).and_then(|v| v.as_str()) else {
                return err(id, "missing url");
            };
            shared.request_audio(url.to_string());
            ok(id, None)
        }
        "quit" => {
            shared.request_shutdown();
            ok(id, None)
        }
        _ => err(id, "unrecognized command"),
    }
}
