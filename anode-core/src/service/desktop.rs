//! Only the elected GUI host installs this in-process channel. No socket
//! method can approve a request or supply a buffer-flush response.
use super::*;
use std::sync::OnceLock;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Deny,
    Once,
    Always,
}
pub enum Request {
    Approve {
        operation: String,
        device: String,
        details: Value,
        /// Whether [`Decision::Always`] may be offered.
        can_remember: bool,
        reply: SyncSender<Decision>,
    },
    Flush {
        root: PathBuf,
        reply: SyncSender<Vec<String>>,
    },
}
/// The Output panel's lines, kept so an agent can see what the user did in the
/// window. Memory only: nothing here is persisted.
static LOG: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());
pub fn log(kind: &str, message: &str) {
    let mut log = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if log.len() >= 500 {
        log.pop_front();
    }
    log.push_back(json!({"at_unix_ms":now(),"kind":kind,"message":jobs::clip(message,4096)}));
}
pub(super) fn entries() -> Vec<Value> {
    LOG.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect()
}
static DESKTOP: OnceLock<SyncSender<Request>> = OnceLock::new();
pub fn register() -> Receiver<Request> {
    let (tx, rx) = mpsc::sync_channel(8);
    let _ = DESKTOP.set(tx);
    rx
}
/// Call when the window closes. A program with no time limit is still being
/// relayed at that point, and its process would go on holding the port.
pub fn closing() {
    crate::control::end_programs();
}
pub fn available() -> bool {
    DESKTOP.get().is_some()
}
pub(super) fn flush(root: &std::path::Path) -> Result<Vec<String>, Value> {
    let Some(gui) = DESKTOP.get() else {
        return Ok(vec![]);
    };
    let (tx, rx) = mpsc::sync_channel(1);
    gui.try_send(Request::Flush {
        root: root.to_path_buf(),
        reply: tx,
    })
    .map_err(|_| err("approval_unavailable", "Desktop is unavailable"))?;
    rx.recv_timeout(Duration::from_secs(10))
        .map_err(|_| err("timeout", "Could not flush editor buffers"))
}
pub(super) fn authorize(
    c: &Client,
    op: &str,
    key: &str,
    p: &Value,
    idle: bool,
    detail: &Value,
) -> Result<Client, Value> {
    match policy::authorize(c, op, key, p, idle) {
        Ok(()) => Ok(c.clone()),
        Err(e) if e["code"] == "approval_unavailable" && available() => {
            let (tx, rx) = mpsc::sync_channel(1);
            // The caller's own folder, which need not be the one open here.
            let mut details = detail.clone();
            details["root"] = json!(c.root);
            let standing = policy::standing(c, op, key, p);
            DESKTOP
                .get()
                .unwrap()
                .try_send(Request::Approve {
                    can_remember: standing.is_some(),
                    operation: op.into(),
                    device: key.into(),
                    details,
                    reply: tx,
                })
                .map_err(|_| err("approval_unavailable", "Desktop approval queue is full"))?;
            match (rx.recv_timeout(Duration::from_secs(90)), standing) {
                (Ok(Decision::Once), _) => (),
                (Ok(Decision::Always), Some((action, place))) => {
                    policy::allow_always(&action, &place)?
                }
                _ => return Err(err("permission_denied", "Operation was not approved")),
            }
            let mut authorized = c.clone();
            authorized.approved = true;
            Ok(authorized)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// One test, because the desktop channel and the config path are global.
    #[test]
    fn allow_always_covers_one_action_in_one_place_until_revoked() {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("ANODE_CONFIG_DIR", dir.path());
        policy::set_mode("supervised").unwrap();
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let rx = register();
        std::thread::spawn(move || {
            for request in rx {
                if let Request::Approve {
                    can_remember,
                    reply,
                    ..
                } = request
                {
                    count.fetch_add(1, Ordering::SeqCst);
                    let _ = reply.send(if can_remember {
                        Decision::Always
                    } else {
                        Decision::Once
                    });
                }
            }
        });
        let agent = Client {
            approved: false,
            surface: "mcp".into(),
            root: dir.path().into(),
            id: String::new(),
        };
        // Returns how many times a person was asked.
        let ask = |op: &str, key: &str, p: Value| {
            let before = asked.load(Ordering::SeqCst);
            authorize(&agent, op, key, &p, false, &p).unwrap();
            asked.load(Ordering::SeqCst) - before
        };
        let read = json!({"action":"read","path":":/main.py"});
        assert_eq!(ask("device_fs", "usb:1", read.clone()), 1);
        assert_eq!(ask("device_fs", "usb:1", read.clone()), 0);
        // Not another file action, another operation, or another board.
        assert_eq!(ask("device_fs", "usb:1", json!({"action":"remove"})), 1);
        assert_eq!(ask("exec", "usb:1", json!({})), 1);
        assert_eq!(ask("device_fs", "usb:2", read.clone()), 1);
        // A port is not an identity, so its answer is never remembered.
        assert_eq!(ask("exec", "/dev/cu.port", json!({})), 1);
        assert_eq!(ask("exec", "/dev/cu.port", json!({})), 1);
        // A build is remembered for its project, whatever board is attached.
        std::fs::create_dir(dir.path().join("other")).unwrap();
        assert_eq!(ask("build", "", json!({})), 1);
        assert_eq!(ask("build", "usb:1", json!({})), 0);
        assert_eq!(ask("build", "", json!({"project":"other"})), 1);

        policy::revoke("usb:1").unwrap();
        assert_eq!(ask("device_fs", "usb:1", read.clone()), 1);
        assert_eq!(ask("device_fs", "usb:2", read), 0);
        // Look only wins over everything remembered, and forgets it.
        policy::set_mode("read_only").unwrap();
        assert!(authorize(&agent, "exec", "usb:1", &json!({}), false, &json!({})).is_err());
        policy::set_mode("supervised").unwrap();
        assert_eq!(ask("exec", "usb:1", json!({})), 1);
    }
}
