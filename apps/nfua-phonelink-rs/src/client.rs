//! Daemon communication client for the GUI window and CLI commands.
//!
//! Talks to the running daemon over Unix domain socket (`NFUA_PHONELINK_SERVER` or
//! `nfua-phonelink.sock`) and/or `zbus` session D-Bus (`io.github.nfuaos.PhoneLink1`),
//! degrading cleanly to offline status when no daemon is running.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nfua_common_rs::ipc::{self, AskResult};
use serde_json::{json, Value};

use crate::model::{self, StatusSnapshot, BUS_NAME, OBJ_PATH};

pub struct DaemonClient {
    sock: PathBuf,
    timeout: Duration,
}

impl DaemonClient {
    pub fn new() -> Self {
        Self {
            sock: model::daemon_socket_path(),
            timeout: Duration::from_millis(600),
        }
    }

    pub fn fetch_status(&self) -> Option<StatusSnapshot> {
        // Fast path: Unix socket STATUS (< 0.2 ms)
        if let AskResult::Reply(reply) = ipc::ask(&self.sock, "STATUS", self.timeout) {
            if let Ok(v) = serde_json::from_str::<Value>(&reply) {
                let mut snap = StatusSnapshot::from_json(&v);
                snap.running = true;
                return Some(snap);
            }
        }
        // Fallback: D-Bus PhoneLink1.Status() (e.g. talking to Python or standalone D-Bus daemon)
        if let Ok(conn) = zbus::blocking::Connection::session() {
            if let Ok(reply) = conn.call_method(Some(BUS_NAME), OBJ_PATH, Some(BUS_NAME), "Status", &()) {
                if let Ok(raw) = reply.body().deserialize::<String>() {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        let mut snap = StatusSnapshot::from_json(&v);
                        snap.running = true;
                        return Some(snap);
                    }
                }
            }
        }
        None
    }

    fn send_cmd(&self, payload: Value) -> Result<Value, String> {
        let line = format!("CMD {payload}");
        match ipc::ask(&self.sock, &line, Duration::from_secs(2)) {
            AskResult::Reply(r) => {
                let v = serde_json::from_str::<Value>(&r).unwrap_or_else(|_| json!({"ok": false, "err": r}));
                if v.get("ok").and_then(Value::as_bool) == Some(true) {
                    Ok(v)
                } else {
                    Err(v
                        .get("err")
                        .and_then(Value::as_str)
                        .unwrap_or("request failed")
                        .to_string())
                }
            }
            _ => Err("Phone Link is not running".into()),
        }
    }

    pub fn pair(&self, device: &str) -> Result<String, String> {
        if let Ok(v) = self.send_cmd(json!({"op": "pair", "device": device})) {
            return Ok(v
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        let reply = conn
            .call_method(Some(BUS_NAME), OBJ_PATH, Some(BUS_NAME), "Pair", &(device,))
            .map_err(|e| e.to_string())?;
        reply
            .body()
            .deserialize::<String>()
            .map_err(|e| e.to_string())
    }

    pub fn accept_pair(&self, device: &str) -> Result<(), String> {
        if self.send_cmd(json!({"op": "accept_pair", "device": device})).is_ok() {
            return Ok(());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        conn.call_method(
            Some(BUS_NAME),
            OBJ_PATH,
            Some(BUS_NAME),
            "AcceptPair",
            &(device,),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn refuse_pair(&self, device: &str) -> Result<(), String> {
        if self.send_cmd(json!({"op": "refuse_pair", "device": device})).is_ok() {
            return Ok(());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        conn.call_method(
            Some(BUS_NAME),
            OBJ_PATH,
            Some(BUS_NAME),
            "RefusePair",
            &(device,),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn unpair(&self, device: &str) -> Result<(), String> {
        if self.send_cmd(json!({"op": "unpair", "device": device})).is_ok() {
            return Ok(());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        conn.call_method(
            Some(BUS_NAME),
            OBJ_PATH,
            Some(BUS_NAME),
            "Unpair",
            &(device,),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn ring(&self, device: &str) -> Result<(), String> {
        if self.send_cmd(json!({"op": "ring", "device": device})).is_ok() {
            return Ok(());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        conn.call_method(Some(BUS_NAME), OBJ_PATH, Some(BUS_NAME), "Ring", &(device,))
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn send_clipboard(&self, device: &str, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Err("no text to send".into());
        }
        if self
            .send_cmd(json!({"op": "send_clipboard", "device": device, "text": text}))
            .is_ok()
        {
            return Ok(());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        conn.call_method(
            Some(BUS_NAME),
            OBJ_PATH,
            Some(BUS_NAME),
            "SendText",
            &(device, text),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn send_files(&self, device: &str, paths: &[String]) -> Result<u32, String> {
        if paths.is_empty() {
            return Err("no files selected".into());
        }
        if let Ok(v) = self.send_cmd(json!({"op": "send_files", "device": device, "paths": paths})) {
            return Ok(v.get("count").and_then(Value::as_u64).unwrap_or(0) as u32);
        }
        if let Ok(conn) = zbus::blocking::Connection::session() {
            let reply = conn
                .call_method(
                    Some(BUS_NAME),
                    OBJ_PATH,
                    Some(BUS_NAME),
                    "SendFiles",
                    &(device, paths),
                )
                .map_err(|e| e.to_string())?;
            return reply.body().deserialize::<u32>().map_err(|e| e.to_string());
        }
        Err("Phone Link is not running".into())
    }

    pub fn reply(&self, device: &str, reply_id: &str, message: &str) -> Result<(), String> {
        if self
            .send_cmd(json!({
                "op": "reply",
                "device": device,
                "reply_id": reply_id,
                "message": message,
            }))
            .is_ok()
        {
            return Ok(());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        conn.call_method(
            Some(BUS_NAME),
            OBJ_PATH,
            Some(BUS_NAME),
            "Reply",
            &(device, reply_id, message),
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn refresh(&self) -> Result<u32, String> {
        if let AskResult::Reply(r) = ipc::ask(&self.sock, "REFRESH", Duration::from_secs(2)) {
            if let Ok(v) = serde_json::from_str::<Value>(&r) {
                return Ok(v.get("sent").and_then(Value::as_u64).unwrap_or(0) as u32);
            }
        }
        if let Ok(conn) = zbus::blocking::Connection::session() {
            let reply = conn
                .call_method(Some(BUS_NAME), OBJ_PATH, Some(BUS_NAME), "Refresh", &())
                .map_err(|e| e.to_string())?;
            return reply.body().deserialize::<u32>().map_err(|e| e.to_string());
        }
        Err("Phone Link is not running".into())
    }

    pub fn set_name(&self, name: &str) -> Result<String, String> {
        if let Ok(v) = self.send_cmd(json!({"op": "set_name", "name": name})) {
            return Ok(v
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_string());
        }
        let conn = zbus::blocking::Connection::session().map_err(|e| e.to_string())?;
        let reply = conn
            .call_method(
                Some(BUS_NAME),
                OBJ_PATH,
                Some(BUS_NAME),
                "SetName",
                &(name,),
            )
            .map_err(|e| e.to_string())?;
        reply
            .body()
            .deserialize::<String>()
            .map_err(|e| e.to_string())
    }

    pub fn set_option(&self, key: &str, value: Value) -> Result<(), String> {
        if self
            .send_cmd(json!({"op": "set_option", "key": key, "value": value}))
            .is_ok()
        {
            return Ok(());
        }
        if let Ok(conn) = zbus::blocking::Connection::session() {
            let zv: zbus::zvariant::OwnedValue = if let Some(b) = value.as_bool() {
                b.into()
            } else if let Some(s) = value.as_str() {
                zbus::zvariant::Value::from(s)
                    .try_to_owned()
                    .map_err(|e| e.to_string())?
            } else if let Some(i) = value.as_i64() {
                i.into()
            } else {
                return Err("unsupported option value".into());
            };
            conn.call_method(
                Some(BUS_NAME),
                OBJ_PATH,
                Some(BUS_NAME),
                "SetOption",
                &(key, zv),
            )
            .map_err(|e| e.to_string())?;
            return Ok(());
        }
        Err("Phone Link is not running".into())
    }

    pub fn add_address(&self, address: &str) -> Result<u32, String> {
        if let Ok(v) = self.send_cmd(json!({"op": "add_address", "address": address})) {
            return Ok(v.get("sent").and_then(Value::as_u64).unwrap_or(0) as u32);
        }
        if let Ok(conn) = zbus::blocking::Connection::session() {
            let reply = conn
                .call_method(
                    Some(BUS_NAME),
                    OBJ_PATH,
                    Some(BUS_NAME),
                    "AddAddress",
                    &(address,),
                )
                .map_err(|e| e.to_string())?;
            return reply.body().deserialize::<u32>().map_err(|e| e.to_string());
        }
        Err("Phone Link is not running".into())
    }

    pub fn dismiss_notification(&self, id: &str) -> Result<(), String> {
        let _ = self.send_cmd(json!({"op": "dismiss_notification", "id": id}))?;
        Ok(())
    }

    pub fn start_local_daemon(&self) -> Result<(), String> {
        let mut cmd = nfua_common_rs::paths::self_command("nfua-phonelink");
        cmd.arg("--daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        nfua_common_rs::paths::spawn_reaped(&mut cmd)
            .map_err(|e| format!("failed to start daemon: {e}"))?;
        Ok(())
    }
}
