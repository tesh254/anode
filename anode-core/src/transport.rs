//! Local NDJSON JSON-RPC. Host election precedes stale socket cleanup.
use crate::{
    leases,
    service::{self, err, Client, HardwareService, Reply},
};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::net::{UnixListener as Listener, UnixStream as Stream};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
#[cfg(windows)]
mod pipe;
#[cfg(windows)]
use pipe::{Listener, Stream};
pub const LIMIT: usize = 1024 * 1024;
pub fn socket() -> PathBuf {
    std::env::var_os("ANODE_SOCKET")
        .map(PathBuf::from)
        .unwrap_or_else(|| leases::runtime_dir().join("anode.sock"))
}
pub fn read(r: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut buf = Vec::new();
    let n = r.take(LIMIT as u64 + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if n > LIMIT || buf.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid or oversized JSON-RPC frame",
        ));
    }
    serde_json::from_slice(&buf).map(Some).map_err(Into::into)
}
pub fn write(w: &mut impl Write, v: &Value) -> io::Result<()> {
    let b = serde_json::to_vec(v)?;
    if b.len() >= LIMIT {
        return Err(io::Error::other("Response exceeds 1 MiB"));
    }
    w.write_all(&b)?;
    w.write_all(b"\n")?;
    w.flush()
}
fn unavailable(e: impl ToString) -> Value {
    let mut v = err("host_unavailable", e);
    v["next"] = json!("Start anode serve");
    v
}
pub fn daemon(path: &Path, timeout: u64) -> io::Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("serve")
        .arg("--socket")
        .arg(path)
        .args(["--foreground", "--idle-timeout", &timeout.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    cmd.spawn()?;
    Ok(())
}
pub struct Connection {
    r: BufReader<Stream>,
    id: u64,
}
impl Connection {
    pub fn connect(
        path: &Path,
        surface: &str,
        root: &Path,
        autostart: bool,
    ) -> Result<Self, Value> {
        Self::connect_as(path, surface, root, autostart, None)
    }
    /// Connect as a returning client. REPL sessions belong to `client_id`, so
    /// one that reconnects within the grace period keeps the sessions it had.
    pub fn connect_as(
        path: &Path,
        surface: &str,
        root: &Path,
        autostart: bool,
        client_id: Option<&str>,
    ) -> Result<Self, Value> {
        let stream = match Stream::connect(path) {
            Ok(s) => s,
            Err(e)
                if autostart
                    && matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
            {
                daemon(path, 900).map_err(unavailable)?;
                let end = Instant::now() + Duration::from_secs(3);
                loop {
                    if let Ok(s) = Stream::connect(path) {
                        break s;
                    }
                    if Instant::now() >= end {
                        return Err(unavailable("Host did not start within 3 seconds"));
                    }
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
            Err(e) => return Err(unavailable(e)),
        };
        let mut c = Self {
            r: BufReader::new(stream),
            id: 0,
        };
        let local_authority = matches!(surface, "gui" | "cli")
            .then(|| std::fs::read_to_string(leases::runtime_dir().join("authority")).ok())
            .flatten();
        c.call(
            "hello",
            &json!({"protocol_version":1,"surface":surface,"project_root":root,"local_authority":local_authority,"client_id":client_id}),
        )?;
        Ok(c)
    }
    pub fn call(&mut self, method: &str, p: &Value) -> Reply {
        self.id += 1;
        write(
            self.r.get_mut(),
            &json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":p}),
        )
        .map_err(unavailable)?;
        loop {
            let v = read(&mut self.r)
                .map_err(unavailable)?
                .ok_or_else(|| unavailable("Host disconnected"))?;
            if v["id"] != self.id {
                continue;
            }
            if let Some(e) = v.get("error") {
                return Err(err(
                    "invalid_argument",
                    e["message"].as_str().unwrap_or("RPC error"),
                ));
            }
            let r = &v["result"];
            return if r["status"] == "error" {
                Err(r["error"].clone())
            } else {
                Ok(r["data"].clone())
            };
        }
    }
}
impl Connection {
    /// Give the connection over to notifications. `f` returns false to stop.
    pub fn listen(mut self, mut f: impl FnMut(&Value) -> bool) -> Result<(), Value> {
        self.call("events.subscribe", &json!({}))?;
        while let Some(v) = read(&mut self.r).map_err(unavailable)? {
            if v["method"].is_string() && !f(&v) {
                break;
            }
        }
        Ok(())
    }
}
fn client(stream: Stream, s: Arc<HardwareService>, authority: String) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let mut r = BufReader::new(stream);
    let mut ctx = None;
    let mut subscribed = false;
    let alive = Arc::new(AtomicBool::new(true));
    let res = (|| {
        while let Some(q) = read(&mut r)? {
            let id = &q["id"];
            let m = q["method"].as_str().unwrap_or("");
            let p = &q["params"];
            let result = if q["jsonrpc"] != "2.0" || !q.is_object() {
                json!({"id":id,"jsonrpc":"2.0","error":{"code":-32600,"message":"Invalid request"}})
            } else {
                let result = if m == "hello" {
                    let out = s.dispatch(
                        &Client {
                            approved: false,
                            id: String::new(),
                            root: PathBuf::new(),
                            surface: String::new(),
                        },
                        m,
                        p,
                    );
                    if out.is_ok() && ctx.is_none() {
                        ctx = Some(Client {
                            approved: false,
                            // A caller-chosen id must be unguessable, because
                            // it is what owns a REPL session.
                            id: p["client_id"]
                                .as_str()
                                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                                .filter(|id| !id.is_nil())
                                .unwrap_or_else(uuid::Uuid::new_v4)
                                .to_string(),
                            root: p["project_root"]
                                .as_str()
                                .map(PathBuf::from)
                                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default()),
                            surface: match p["surface"].as_str() {
                                Some("cli") if p["local_authority"] == authority => "cli",
                                Some("gui") if p["local_authority"] == authority => "gui",
                                Some("acp") => "acp",
                                _ => "mcp",
                            }
                            .into(),
                        })
                    }
                    out
                } else if let Some(c) = &ctx {
                    if m == "events.subscribe" {
                        if !subscribed {
                            let rx = s.bus.subscribe();
                            let w = writer.clone();
                            let alive = alive.clone();
                            std::thread::spawn(move || {
                                while alive.load(Ordering::Acquire) {
                                    if let Ok(event) = rx.recv_timeout(Duration::from_millis(200)) {
                                        if write(&mut *w.lock().unwrap(), &event).is_err() {
                                            break;
                                        }
                                    }
                                }
                            });
                            subscribed = true;
                        }
                        Ok(json!({"subscription_id":c.id}))
                    } else {
                        s.dispatch(c, m, p)
                    }
                } else {
                    Err(err(
                        "protocol_mismatch",
                        "Send hello with protocol_version 1 first",
                    ))
                };
                json!({"jsonrpc":"2.0","id":id,"result":service::envelope(result)})
            };
            if !id.is_null() {
                write(&mut *writer.lock().unwrap(), &result)?;
            }
        }
        Ok(())
    })();
    alive.store(false, Ordering::Release);
    if let Some(c) = ctx {
        s.disconnect(&c.id)
    }
    res
}
pub fn serve(path: &Path, idle: u64, surface: &str) -> Reply {
    let dir = leases::runtime_dir();
    leases::private_dir(&dir).map_err(unavailable)?;
    let fake = std::env::var_os("ANODE_FAKE_PORTS").is_some()
        || std::env::var_os("ANODE_ALLOW_FAKE_HARDWARE").is_some();
    if fake {
        if std::env::var("ANODE_ALLOW_FAKE_HARDWARE").as_deref() != Ok("1")
            || std::env::var_os("ANODE_RUNTIME_DIR").is_none()
            || !dir.canonicalize().is_ok_and(|d| {
                d.starts_with(std::env::temp_dir().canonicalize().unwrap_or_default())
            })
            || path.parent() != Some(dir.as_path())
        {
            return Err(err("permission_denied","Fake hardware requires explicit opt-in and an isolated temporary runtime directory"));
        }
        eprintln!("Anode: test hardware is enabled");
    }
    let lock = dir.join("host.lock");
    let mut host = leases::lock_file(&lock).map_err(unavailable)?;
    host.try_lock().map_err(|_| {
        err(
            "host_already_running",
            format!(
                "Host already running (pid {})",
                std::fs::read_to_string(&lock).unwrap_or_default()
            ),
        )
    })?;
    leases::payload(&mut host, std::process::id()).map_err(unavailable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let parent = path
            .parent()
            .ok_or_else(|| unavailable("Invalid socket path"))?;
        leases::private_dir(parent).map_err(unavailable)?;
        if let Ok(m) = std::fs::symlink_metadata(path) {
            if !m.file_type().is_socket() || Stream::connect(path).is_ok() {
                return Err(unavailable("Socket path is occupied"));
            }
            std::fs::remove_file(path).map_err(unavailable)?;
        }
    }
    let authority = uuid::Uuid::new_v4().to_string();
    let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(unavailable)?;
    tmp.write_all(authority.as_bytes()).map_err(unavailable)?;
    tmp.persist(dir.join("authority")).map_err(unavailable)?;
    let l = Listener::bind(path).map_err(unavailable)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(unavailable)?;
    }
    l.set_nonblocking(true).map_err(unavailable)?;
    let s = HardwareService::new(surface);
    let count = Arc::new(AtomicUsize::new(0));
    let mut last = Instant::now();
    let mut poll = None;
    loop {
        if poll.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(1)) {
            s.tick();
            poll = Some(Instant::now());
        }
        match l.accept() {
            Ok((stream, _)) => {
                count.fetch_add(1, Ordering::AcqRel);
                let n = count.clone();
                let svc = s.clone();
                let auth = authority.clone();
                std::thread::spawn(move || {
                    struct Count(Arc<AtomicUsize>);
                    impl Drop for Count {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    let _count = Count(n);
                    let _ = client(stream, svc, auth);
                });
                last = Instant::now();
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(unavailable(e)),
        }
        // Approvals and editor buffers live in the window, so a host nobody
        // asked for steps aside for it once no job or REPL would be cut off.
        if idle > 0 && s.yielding.load(Ordering::Acquire) && !s.active() {
            break;
        }
        if count.load(Ordering::Acquire) > 0 || s.active() {
            last = Instant::now()
        } else if idle > 0 && last.elapsed() >= Duration::from_secs(idle) {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    #[cfg(unix)]
    std::fs::remove_file(path).map_err(unavailable)?;
    Ok(json!({"stopped":true}))
}
