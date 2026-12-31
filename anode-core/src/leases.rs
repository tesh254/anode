//! Kernel-owned advisory locks. Never unlink a lock file: a waiter could still
//! hold its old inode and a new opener would acquire an independent lock.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub fn runtime_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("ANODE_RUNTIME_DIR") {
        return p.into();
    }
    if let Some(p) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(p).join("anode");
    }
    #[cfg(target_os = "macos")]
    if let Some(p) = dirs::data_local_dir().map(|d| d.join("anode/run")) {
        if p.join("anode.sock").as_os_str().len() < 104 {
            return p;
        }
    }
    #[cfg(unix)]
    return std::env::temp_dir().join(format!("anode-{}", unsafe { libc::geteuid() }));
    #[cfg(not(unix))]
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("anode/run")
}
pub fn private_dir(p: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(p)?;
    let m = fs::symlink_metadata(p)?;
    if !m.is_dir() {
        return Err(io::Error::other("runtime path is not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 {
            return Err(io::Error::other(format!(
                "{} must be a private directory (0700)",
                p.display()
            )));
        }
    }
    Ok(())
}
pub fn lock_file(p: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(p)
}
pub fn payload(f: &mut File, v: impl Serialize) -> io::Result<()> {
    f.seek(SeekFrom::Start(0))?;
    f.set_len(0)?;
    serde_json::to_writer(&mut *f, &v)?;
    f.flush()
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum LeaseKey {
    Device(String),
    Volume(String),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LeaseHolder {
    pub pid: u32,
    pub process: String,
    pub surface: String,
    pub operation: String,
    pub job_id: Option<String>,
    pub since_unix_ms: u64,
}
impl LeaseHolder {
    pub fn new(surface: &str, op: &str, job_id: Option<String>) -> Self {
        Self {
            pid: std::process::id(),
            process: std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "anode".into()),
            surface: surface.into(),
            operation: op.into(),
            job_id,
            since_unix_ms: now(),
        }
    }
}
#[derive(Debug)]
pub enum LeaseError {
    Busy(Option<LeaseHolder>),
    Io(io::Error),
}
impl From<io::Error> for LeaseError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Busy(Some(h)) => write!(
                f,
                "Board is in use by {} (pid {}): {}",
                h.process, h.pid, h.operation
            ),
            Self::Busy(None) => f.write_str("Board is in use by another operation"),
        }
    }
}
pub struct PortLease {
    file: File,
    /// Runs once the kernel lock is gone, so an observer never hears "free"
    /// while the board is still held.
    released: Option<Box<dyn FnOnce() + Send + Sync>>,
}
impl std::fmt::Debug for PortLease {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("PortLease").finish_non_exhaustive()
    }
}
impl PortLease {
    pub fn on_release(mut self, f: impl FnOnce() + Send + Sync + 'static) -> Self {
        self.released = Some(Box::new(f));
        self
    }
}
#[derive(Clone)]
pub struct LeaseRegistry {
    dir: PathBuf,
}
impl Default for LeaseRegistry {
    fn default() -> Self {
        Self::new(runtime_dir().join("leases"))
    }
}
impl LeaseRegistry {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }
    fn path(&self, key: &LeaseKey) -> PathBuf {
        self.dir.join(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(key).unwrap())
        ))
    }
    pub fn take(&self, key: &LeaseKey, h: LeaseHolder) -> Result<PortLease, LeaseError> {
        private_dir(&self.dir)?;
        let path = self.path(key);
        let mut file = lock_file(&path)?;
        match file.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(LeaseError::Busy(Self::record(&path).map(|r| r.1)))
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        };
        payload(&mut file, (key, h))?;
        Ok(PortLease {
            file,
            released: None,
        })
    }
    fn record(path: &Path) -> Option<(LeaseKey, LeaseHolder)> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }
    fn active(path: &Path) -> Option<(LeaseKey, LeaseHolder)> {
        let f = File::open(path).ok()?;
        match f.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) => Self::record(path),
            _ => None,
        }
    }
    pub fn holder(&self, key: &LeaseKey) -> Option<LeaseHolder> {
        Self::active(&self.path(key)).map(|r| r.1)
    }
    pub fn held(&self) -> Vec<(LeaseKey, LeaseHolder)> {
        fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Self::active(&e.path()))
            .collect()
    }
    pub fn acquire(&self, key: &str) -> Result<PortLease, String> {
        self.take(
            &LeaseKey::Device(key.into()),
            LeaseHolder::new("gui", "device operation", None),
        )
        .map_err(|e| e.to_string())
    }
    pub fn is_busy(&self, key: &str) -> bool {
        self.holder(&LeaseKey::Device(key.into())).is_some()
    }
}

impl Drop for PortLease {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        if let Some(f) = self.released.take() {
            f()
        }
    }
}
