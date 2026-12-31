use serde::{Deserialize, Serialize};
use std::path::PathBuf;
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceSettings {
    pub selected_port: String,
    pub last_profile_id: String,
    /// Manual board choices keyed by a port's serial number (or path).
    pub board_overrides: std::collections::HashMap<String, String>,
    /// Replacement `arduino-cli` FQBNs, keyed by catalog board id. Cores
    /// rename boards between releases, so the catalog's value is a default
    /// the user can correct without waiting for an Anode update.
    pub fqbn_overrides: std::collections::HashMap<String, String>,
    pub recent_boards: Vec<crate::hardware::RecentBoard>,
    /// Boards whose code is saved on every connection, by device key.
    pub save_code: Vec<String>,
}
pub fn config_dir() -> Option<PathBuf> {
    std::env::var_os("ANODE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::config_dir().map(|d| d.join("anode")))
}
pub fn settings_path() -> Option<PathBuf> {
    Some(config_dir()?.join("settings.json"))
}
impl DeviceSettings {
    pub fn load() -> Self {
        settings_path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|s| serde_json::from_slice(&s).ok())
            .unwrap_or_default()
    }
}
/// Edit one key without deserializing away GUI layout or chat history.
pub fn update_json(
    path: &std::path::Path,
    edit: impl FnOnce(&mut serde_json::Value),
) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("missing config directory"))?;
    std::fs::create_dir_all(dir)?;
    let lock = crate::leases::lock_file(&path.with_extension("lock"))?;
    lock.lock()?;
    let mut value = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e),
    };
    if !value.is_object() {
        return Err(std::io::Error::other("expected a JSON object"));
    }
    edit(&mut value);
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut tmp, &value)?;
    tmp.persist(path)?;
    Ok(())
}
