use super::*;
use crate::repl::{ReplConnection, ReplEvent};
use std::sync::Condvar;
#[derive(Default)]
pub(super) struct Sessions(Mutex<HashMap<String, Arc<Session>>>);
struct Session {
    owner: String,
    key: String,
    generation: u64,
    conn: Mutex<Option<ReplConnection>>,
    buf: Mutex<Buffer>,
    change: Condvar,
}
struct Buffer {
    bytes: VecDeque<u8>,
    end: u64,
    state: &'static str,
    last: u64,
    orphan: Option<u64>,
}
impl Session {
    fn close(&self) {
        self.conn.lock().unwrap().take();
        self.buf.lock().unwrap().state = "disconnected";
        self.change.notify_all();
    }
}
impl Sessions {
    pub fn active(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .values()
            .any(|s| s.buf.lock().unwrap().state == "open")
    }
    pub fn detach(&self, key: &str) {
        for s in self.0.lock().unwrap().values().filter(|s| s.key == key) {
            s.close()
        }
    }
    pub fn disconnect(&self, id: &str) {
        for s in self.0.lock().unwrap().values().filter(|s| s.owner == id) {
            s.buf.lock().unwrap().orphan = Some(now())
        }
    }
    pub fn reap(&self) {
        self.0.lock().unwrap().retain(|_, s| {
            let b = s.buf.lock().unwrap();
            let keep = now().saturating_sub(b.last) < 900000
                && b.orphan.is_none_or(|t| now().saturating_sub(t) < 60000);
            drop(b);
            if !keep {
                s.close()
            }
            keep
        });
    }
}
impl HardwareService {
    pub(super) fn repl(&self, c: &Client, m: &str, p: &Value) -> Reply {
        if m == "repl.open" {
            let d = self.device(p, true)?;
            self.needs_running(&d)?;
            desktop::authorize(c, "repl", &d.key, p, false, p)?;
            let lease = self.lease(LeaseKey::Device(d.key.clone()), c, "REPL session", None)?;
            self.device(p, true)?;
            let (conn, events) = ReplConnection::open_exclusive(&d.port.path, lease)
                .map_err(|e| err("device_silent", e))?;
            let id = format!("repl_{}", uuid::Uuid::new_v4());
            let s = Arc::new(Session {
                owner: c.id.clone(),
                key: d.key,
                generation: d.generation,
                conn: Mutex::new(Some(conn)),
                buf: Mutex::new(Buffer {
                    bytes: Default::default(),
                    end: 0,
                    state: "open",
                    last: now(),
                    orphan: None,
                }),
                change: Condvar::new(),
            });
            self.sessions
                .0
                .lock()
                .unwrap()
                .insert(id.clone(), s.clone());
            let sid = id.clone();
            let bus = self.bus.clone();
            std::thread::spawn(move || {
                for event in events {
                    let mut b = s.buf.lock().unwrap();
                    match event {
                        ReplEvent::Data(data) => {
                            b.end += data.len() as u64;
                            b.bytes.extend(data.as_bytes());
                            let excess = b.bytes.len().saturating_sub(256 * 1024);
                            b.bytes.drain(..excess);
                            bus.send("repl.data", json!({"session_id":sid,"cursor":b.end}));
                        }
                        other => {
                            b.state = if matches!(other, ReplEvent::Error(_)) {
                                "error"
                            } else {
                                "disconnected"
                            };
                            drop(b);
                            s.conn.lock().unwrap().take();
                            s.change.notify_all();
                            break;
                        }
                    }
                    s.change.notify_all();
                }
            });
            return Ok(json!({"session_id":id,"cursor":0}));
        }
        let id = string(p, "session_id")?;
        let s = self
            .sessions
            .0
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .filter(|s| s.owner == c.id)
            .ok_or_else(|| {
                err(
                    "permission_denied",
                    "Session is not owned by this connection",
                )
            })?;
        {
            let mut b = s.buf.lock().unwrap();
            b.orphan = None;
            b.last = now();
        }
        match m {
            "repl.close" => {
                self.sessions.0.lock().unwrap().remove(id);
                s.close();
                Ok(json!({"ok":true}))
            }
            "repl.read" => {
                let cursor = p["cursor"].as_u64().unwrap_or(0);
                let (b, _) = s
                    .change
                    .wait_timeout_while(
                        s.buf.lock().unwrap(),
                        Duration::from_millis(p["wait_ms"].as_u64().unwrap_or(0).min(10000)),
                        |b| b.end <= cursor && b.state == "open",
                    )
                    .unwrap();
                let start = b.end - b.bytes.len() as u64;
                let from = cursor.clamp(start, b.end);
                let mut data: Vec<u8> = b
                    .bytes
                    .iter()
                    .skip((from - start) as usize)
                    .take(p["limit_bytes"].as_u64().unwrap_or(16384).min(262144) as usize)
                    .copied()
                    .collect();
                // A byte limit can split a character. Leave the partial one for
                // the next read instead of replacing it.
                if let Err(e) = std::str::from_utf8(&data) {
                    if e.error_len().is_none() && e.valid_up_to() > 0 {
                        data.truncate(e.valid_up_to());
                    }
                }
                Ok(
                    json!({"cursor":from+data.len() as u64,"data":String::from_utf8_lossy(&data),"state":b.state,"elided":start.saturating_sub(cursor)}),
                )
            }
            "repl.send" | "repl.interrupt" | "repl.soft_reset" => {
                self.device(&json!({"device_key":s.key,"generation":s.generation}), true)?;
                let conn = s.conn.lock().unwrap();
                let conn = conn
                    .as_ref()
                    .ok_or_else(|| err("device_changed", "REPL disconnected"))?;
                conn.send(match m {
                    "repl.interrupt" => b"\x03\x03",
                    "repl.soft_reset" => b"\x04",
                    _ => string(p, "data")?.as_bytes(),
                });
                Ok(json!({"cursor":s.buf.lock().unwrap().end}))
            }
            _ => Err(err("unsupported_operation", "Unknown REPL action")),
        }
    }
}
