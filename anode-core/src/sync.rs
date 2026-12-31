//! Keep a folder on this computer in step with the code on a board.
//!
//! The first time a board's code is read it is saved to a new folder. From then
//! on the same code, on that board or another, leads back to that folder, and
//! what changed on the board is brought over. Only Python boards can do this: a
//! compiled program no longer contains its source.
//!
//! Nothing here overwrites work. A local file is replaced only if it is still
//! exactly what was last read from the board.
use crate::{device, profiles::CircuitPythonDrive, project};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

/// Larger files are data, and slow to read over serial.
const MAX_FILE: u64 = 256 * 1024;
const MAX_FILES: usize = 200;

/// Checksums by path, relative to the board's root.
pub type Files = BTreeMap<String, String>;

#[derive(Debug, Default)]
pub struct Listing {
    pub files: Files,
    /// Too large, or past the limit on how many are read.
    pub skipped: Vec<String>,
}

/// A folder that holds one board's code.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Link {
    /// What the board is known by. Empty for one with nothing lasting, which
    /// can still be recognised by its code.
    pub board: Vec<String>,
    pub folder: PathBuf,
    /// The board's files when the two were last compared.
    pub base: Files,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Changes {
    /// Changed on the board only. Safe to bring over.
    pub pull: Vec<String>,
    /// Changed here only.
    pub edited: Vec<String>,
    /// Changed in both places.
    pub conflicts: Vec<String>,
    /// Gone from the board and still here.
    pub removed_on_board: Vec<String>,
}

pub fn checksum(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// One value for the whole codebase: every path and its contents.
pub fn fingerprint(files: &Files) -> String {
    let mut hash = Sha256::new();
    for (path, sum) in files {
        hash.update(path.as_bytes());
        hash.update([0]);
        hash.update(sum.as_bytes());
        hash.update([0]);
    }
    format!("{:x}", hash.finalize())
}

/// Find the folder for a board: its own first, then any with the same code.
///
/// A board that now holds a different project shares few paths with its old
/// one. It gets a folder of its own, and the old one is left alone.
pub fn find<'a>(links: &'a [Link], board: &[String], files: &Files) -> Option<&'a Link> {
    let usable = |link: &&Link| link.folder.is_dir();
    let own = links
        .iter()
        .filter(usable)
        .filter(|link| link.board.iter().any(|id| board.contains(id)))
        .find(|link| {
            let shared = link.base.keys().filter(|p| files.contains_key(*p)).count();
            shared * 2 >= link.base.len().max(files.len())
        });
    own.or_else(|| {
        let print = fingerprint(files);
        links
            .iter()
            .filter(usable)
            .find(|link| fingerprint(&link.base) == print)
    })
}

/// Compare three versions of every file: last read, on the board, and here.
pub fn compare(base: &Files, board: &Files, local: impl Fn(&str) -> Option<String>) -> Changes {
    let mut changes = Changes::default();
    for (path, now) in board {
        let here = local(path);
        let before = base.get(path);
        if here.as_ref() == Some(now) {
            continue;
        }
        let list = if before == Some(now) {
            &mut changes.edited
        } else if here.as_ref() == before {
            // Both are absent for a file that is new on the board.
            &mut changes.pull
        } else {
            &mut changes.conflicts
        };
        list.push(path.clone());
    }
    for path in base.keys().filter(|path| !board.contains_key(*path)) {
        if local(path).is_some() {
            changes.removed_on_board.push(path.clone());
        }
    }
    changes
}

/// What to remember after `changes` were dealt with. A conflict keeps its old
/// base, so it is still a conflict next time.
pub fn next_base(base: &Files, board: &Files, changes: &Changes) -> Files {
    board
        .iter()
        .filter_map(|(path, now)| {
            if changes.conflicts.contains(path) {
                base.get(path).map(|old| (path.clone(), old.clone()))
            } else {
                Some((path.clone(), now.clone()))
            }
        })
        .collect()
}

/// Where a board's path lands in `folder`. A board is not trusted to name a
/// place outside it, by dots or through a link.
pub fn local_path(folder: &Path, path: &str) -> Result<PathBuf, String> {
    let relative = Path::new(path);
    let plain = relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    if path.is_empty() || !plain || path.contains(['\\', '\0', ':']) {
        return Err(format!(
            "The board has a file with an unusable name: {path:?}"
        ));
    }
    let mut at = folder.to_path_buf();
    for part in relative.components() {
        at.push(part);
        if at
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(format!("{} is a link", at.display()));
        }
    }
    Ok(at)
}

pub fn local_checksum(folder: &Path, path: &str) -> Option<String> {
    std::fs::read(local_path(folder, path).ok()?)
        .ok()
        .map(|bytes| checksum(&bytes))
}

pub fn write(folder: &Path, path: &str, bytes: &[u8]) -> Result<(), String> {
    let target = local_path(folder, path)?;
    let parent = target.parent().ok_or("No folder for the file")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut temporary, bytes).map_err(|e| e.to_string())?;
    temporary.persist(target).map_err(|e| e.to_string())?;
    Ok(())
}

/// A new folder under `parent`, private to the user: a board's code often holds
/// a Wi-Fi password.
pub fn create_folder(parent: &Path, board: &str, files: &Files) -> Result<PathBuf, String> {
    let mut name = String::new();
    for c in board.chars() {
        if c.is_ascii_alphanumeric() {
            name.push(c.to_ascii_lowercase());
        } else if !name.ends_with('-') {
            name.push('-');
        }
    }
    let name = format!("{}-{}", name.trim_matches('-'), &fingerprint(files)[..6]);
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    for n in 1..100 {
        let folder = match n {
            1 => parent.join(&name),
            n => parent.join(format!("{name}-{n}")),
        };
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&folder) {
            Ok(()) => return Ok(folder),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Err(format!("Too many folders are named {name}"))
}

/// Where new folders go. Tests point this away from the user's documents.
pub fn default_parent() -> PathBuf {
    if let Some(parent) = std::env::var_os("ANODE_PROJECTS_DIR") {
        return parent.into();
    }
    dirs::document_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Anode")
}

fn store() -> Option<PathBuf> {
    Some(crate::settings::config_dir()?.join("board-projects.json"))
}

pub fn links() -> Vec<Link> {
    store()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|value| serde_json::from_value(value["links"].clone()).ok())
        .unwrap_or_default()
}

/// Remember `link`, in place of what the same board had for the same folder.
pub fn remember(link: Link) -> Result<(), String> {
    let path = store().ok_or("No config directory")?;
    crate::settings::update_json(&path, |value| {
        let mut links: Vec<Link> =
            serde_json::from_value(value["links"].clone()).unwrap_or_default();
        links.retain(|old| {
            let same_board = if link.board.is_empty() {
                old.board.is_empty()
            } else {
                old.board.iter().any(|id| link.board.contains(id))
            };
            !(same_board && old.folder == link.folder)
        });
        links.insert(0, link);
        links.truncate(200);
        value["links"] = serde_json::json!(links);
    })
    .map_err(|e| e.to_string())
}

/// Printed by the board: size, checksum and path, one file to a line.
const LIST: &str = r#"
import os, hashlib
try:
    from binascii import hexlify
except ImportError:
    from ubinascii import hexlify
def walk(folder):
    for entry in os.ilistdir(folder or '/'):
        path = folder + '/' + entry[0]
        if entry[1] == 0x4000:
            walk(path)
            continue
        size = os.stat(path)[6]
        digest = hashlib.sha256()
        if size <= 262144:
            with open(path, 'rb') as file:
                while True:
                    block = file.read(512)
                    if not block:
                        break
                    digest.update(block)
        print('@@', size, hexlify(digest.digest()).decode(), path)
walk('')
print('@@ end')
"#;

fn parse_listing(text: &str) -> Result<Listing, String> {
    let mut listing = Listing::default();
    for line in text.lines().filter_map(|line| line.strip_prefix("@@ ")) {
        if line.trim_end() == "end" {
            return Ok(listing);
        }
        let mut parts = line.splitn(3, ' ');
        let (Some(size), Some(sum), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            return Err("The board's file list was not readable".into());
        };
        let path = path.trim_end_matches('\r').trim_start_matches('/');
        let size: u64 = size
            .parse()
            .map_err(|_| "The board's file list was not readable")?;
        if size > MAX_FILE || listing.files.len() >= MAX_FILES {
            listing.skipped.push(path.into());
        } else {
            listing.files.insert(path.into(), sum.into());
        }
    }
    Err("The board stopped before listing all of its files".into())
}

pub fn list_serial(port: &str) -> Result<Listing, String> {
    parse_listing(&device::run_script(port, LIST)?)
}

/// CircuitPython's drive, without what CircuitPython and the computer put there.
pub fn list_drive(drive: &CircuitPythonDrive) -> Result<Listing, String> {
    fn walk(drive: &CircuitPythonDrive, folder: &str, listing: &mut Listing) -> Result<(), String> {
        for entry in device::drive_fs_ls(drive, folder)? {
            let path = entry.path.trim_start_matches([':', '/']).to_string();
            if path == "boot_out.txt" || path == "sd" {
                continue;
            }
            match entry.size {
                None => walk(drive, &entry.path, listing)?,
                Some(size) if size > MAX_FILE || listing.files.len() >= MAX_FILES => {
                    listing.skipped.push(path)
                }
                Some(_) => {
                    let bytes = device::drive_fs_read(drive, &entry.path)?;
                    listing.files.insert(path, checksum(&bytes));
                }
            }
        }
        Ok(())
    }
    let mut listing = Listing::default();
    walk(drive, ":/", &mut listing)?;
    Ok(listing)
}

/// Whether there is any code to save, and not only settings or data.
pub fn has_code(files: &Files) -> bool {
    files.keys().any(|path| {
        path.ends_with(".mpy")
            || project::language_for_file(path).is_some_and(|l| l.is_device_source())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(entries: &[(&str, &str)]) -> Files {
        entries
            .iter()
            .map(|(path, text)| (path.to_string(), checksum(text.as_bytes())))
            .collect()
    }

    #[test]
    fn a_change_is_pulled_only_when_nothing_here_would_be_lost() {
        let base = files(&[
            ("same.py", "1"),
            ("board.py", "1"),
            ("here.py", "1"),
            ("both.py", "1"),
            ("gone.py", "1"),
        ]);
        let board = files(&[
            ("same.py", "1"),
            ("board.py", "2"),
            ("here.py", "1"),
            ("both.py", "2"),
            ("new.py", "1"),
            ("clash.py", "1"),
        ]);
        let local = files(&[
            ("same.py", "1"),
            ("board.py", "1"),
            ("here.py", "9"),
            ("both.py", "9"),
            ("gone.py", "1"),
            ("clash.py", "9"),
        ]);
        let changes = compare(&base, &board, |path| local.get(path).cloned());
        assert_eq!(changes.pull, ["board.py", "new.py"]);
        assert_eq!(changes.edited, ["here.py"]);
        assert_eq!(changes.conflicts, ["both.py", "clash.py"]);
        assert_eq!(changes.removed_on_board, ["gone.py"]);

        // Nothing is resolved by looking, so a conflict stays one.
        let mut after = local.clone();
        for path in &changes.pull {
            after.insert(path.clone(), board[path].clone());
        }
        let next = next_base(&base, &board, &changes);
        let again = compare(&next, &board, |path| after.get(path).cloned());
        assert!(again.pull.is_empty());
        assert_eq!(again.conflicts, changes.conflicts);
        assert_eq!(again.edited, changes.edited);
    }

    #[test]
    fn a_folder_is_found_by_its_board_or_by_its_code() {
        let dir = tempfile::tempdir().unwrap();
        let link = |id: &str, name: &str, base: Files| {
            let folder = dir.path().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            Link {
                board: vec![id.into()],
                folder,
                base,
            }
        };
        let code = files(&[("main.py", "1"), ("lib/a.py", "1")]);
        let links = [link("usb:1", "one", code.clone())];
        let edited = files(&[("main.py", "2"), ("lib/a.py", "1")]);
        let other = files(&[("robot.py", "1"), ("arm.py", "1"), ("leg.py", "1")]);
        let find = |id: &str, files: &Files| find(&links, &[id.to_string()], files).is_some();
        assert!(find("usb:1", &edited), "the same board, changed");
        assert!(find("usb:2", &code), "another board, the same code");
        assert!(!find("usb:2", &edited), "another board, other code");
        assert!(!find("usb:1", &other), "the same board, another project");
        std::fs::remove_dir(&links[0].folder).unwrap();
        assert!(!find("usb:1", &code), "the folder was deleted");
    }

    #[test]
    fn a_board_cannot_write_outside_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../a.py", "/etc/a.py", "a/../../b.py", "", "c:\\a.py"] {
            assert!(local_path(dir.path(), bad).is_err(), "{bad}");
        }
        write(dir.path(), "lib/a b.py", b"ok").unwrap();
        assert_eq!(
            local_checksum(dir.path(), "lib/a b.py").unwrap(),
            checksum(b"ok")
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/tmp", dir.path().join("out")).unwrap();
            assert!(write(dir.path(), "out/a.py", b"no").is_err());
        }
    }

    #[test]
    fn a_listing_must_be_complete() {
        let text = "noise\r\n@@ 3 abc /main.py\r\n@@ 999999 def /data.bin\r\n@@ 1 aa /lib/a b.py\r\n@@ end\r\n";
        let listing = parse_listing(text).unwrap();
        assert_eq!(
            listing.files.keys().collect::<Vec<_>>(),
            ["lib/a b.py", "main.py"]
        );
        assert_eq!(listing.skipped, ["data.bin"]);
        assert!(parse_listing("@@ 3 abc /main.py\n").is_err(), "cut short");
    }
}
