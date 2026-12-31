//! Device operations: run and upload code, flash firmware, deploy to
//! CircuitPython, build native projects, and drive `mpremote` for the device
//! file tree.
//!
//! Every function here blocks and spawns processes, so all of it runs on a
//! background thread. Progress reaches the UI as [`DeviceEvent`] lines.

use crate::boards::{BoardDef, Chip, FlashMethod, Runtime};
use crate::profiles::CircuitPythonDrive;
use crate::toolchain::{self, Tool};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum DeviceEvent {
    /// A progress line for the device log (already cleaned of ANSI codes).
    Progress(String),
}

/// Emit a progress line without the `DeviceEvent::Progress(...)` ceremony.
macro_rules! progress {
    ($emit:expr, $($arg:tt)*) => {
        $emit(DeviceEvent::Progress(format!($($arg)*)))
    };
}

/// Remove terminal control sequences: colours and cursor moves, and the window
/// titles CircuitPython sends around every run. One still arriving is left
/// alone, so a caller reading a stream can try again with more of it.
pub fn strip_ansi(text: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)").unwrap()
    })
    .replace_all(text, "")
    .to_string()
}

/// What a streamed command left behind: how it exited, and the tail of its
/// output for an error message.
pub struct CommandOutcome {
    pub status: std::process::ExitStatus,
    pub tail: String,
}

impl CommandOutcome {
    fn into_result(self, failure: &str) -> Result<(), String> {
        if self.status.success() {
            Ok(())
        } else {
            let tail = self.tail.trim();
            Err(if tail.is_empty() {
                failure.to_string()
            } else {
                format!("{failure}\n{tail}")
            })
        }
    }
}

// ---------------------------------------------------------------------------
// mpremote
// ---------------------------------------------------------------------------

/// Result of an mpremote invocation with cleaned-up stderr.
struct MpremoteResult {
    success: bool,
    stdout: String,
    stderr: String,
}

impl MpremoteResult {
    /// The message worth showing, preferring the cleaned stderr.
    fn error(self) -> String {
        if self.stderr.is_empty() {
            self.stdout
        } else {
            self.stderr
        }
    }
}

/// Clean tracebacks out of mpremote stderr — keep only the meaningful error.
fn clean_mpremote_stderr(stderr: &str) -> String {
    if stderr.trim().is_empty() {
        return String::new();
    }
    if stderr.contains("could not enter raw repl") {
        return "could not enter raw REPL (board may be booting or port in use)".into();
    }
    if stderr.contains("it may be in use by another program") {
        return "serial port in use (disconnect REPL first)".into();
    }
    if stderr.contains("No module named mpremote") {
        return "mpremote not installed (pip install mpremote)".into();
    }
    if stderr.contains("Device not configured") {
        return "device disconnected during operation".into();
    }
    let lines: Vec<&str> = stderr
        .trim()
        .lines()
        .filter(|line| {
            let text = line.trim();
            !text.is_empty()
                && !text.starts_with("File \"")
                && !text.starts_with("~~~")
                && !text.starts_with('^')
                && !text.contains("runpy")
                && !text.contains("mpremote/")
                && !text.contains("site-packages")
                && !text.contains("Traceback")
                && !text.contains("During handling")
        })
        .collect();
    lines
        .last()
        .map(|line| line.to_string())
        .unwrap_or_else(|| stderr.trim().lines().next_back().unwrap_or("").to_string())
}

fn missing_tool(tool: Tool) -> String {
    format!("{} is not installed. {}", tool.name(), tool.install_hint())
}

/// How long a board takes from reset to a prompt that answers.
pub const BOOT_TIME: Duration = Duration::from_millis(1500);

/// Whether mpremote gave up before it reached the board's interpreter, which
/// is what a board that is still starting looks like. Nothing has been run or
/// written at that point, so trying again repeats nothing.
///
/// Only mpremote's own last line counts: a program may print anything.
pub fn board_was_not_ready(output: &str) -> bool {
    output
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .is_some_and(|line| {
            line.starts_with("mpremote")
                && (line.trim_end().ends_with("could not enter raw repl")
                    // A port refuses to open for a moment after it appears.
                    || line.contains("failed to access"))
        })
}

fn run_mpremote(port_path: &str, sub_args: &[&str]) -> MpremoteResult {
    let first = run_mpremote_once(port_path, sub_args);
    if first.success || !board_was_not_ready(&first.stderr) {
        return first;
    }
    std::thread::sleep(BOOT_TIME);
    run_mpremote_once(port_path, sub_args)
}

fn run_mpremote_once(port_path: &str, sub_args: &[&str]) -> MpremoteResult {
    let Some(mut command) = toolchain::command_for(Tool::Mpremote) else {
        return MpremoteResult {
            success: false,
            stdout: String::new(),
            stderr: missing_tool(Tool::Mpremote),
        };
    };
    command.args(["connect", port_path]).args(sub_args);
    let output = crate::control::output(&mut command, 512 * 1024);

    match output {
        Ok(out) => MpremoteResult {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: clean_mpremote_stderr(&String::from_utf8_lossy(&out.stderr)),
        },
        Err(error) => MpremoteResult {
            success: false,
            stdout: String::new(),
            stderr: error.to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// CircuitPython: deploy via the mounted CIRCUITPY drive
// ---------------------------------------------------------------------------

/// Roots under which removable volumes mount, per OS. macOS mounts them flat
/// under /Volumes; Linux distros use /media/<user> or /run/media/<user>.
fn volume_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    match std::env::consts::OS {
        "macos" => roots.push(PathBuf::from("/Volumes")),
        "linux" => {
            for root in ["/media", "/run/media"] {
                let root = Path::new(root);
                if !root.exists() {
                    continue;
                }
                // Both /media/<label> and /media/<user>/<label> are in use.
                roots.push(root.to_path_buf());
                if let Ok(users) = std::fs::read_dir(root) {
                    roots.extend(users.flatten().map(|user| user.path()));
                }
            }
        }
        // Windows mounts volumes as drive letters; enumerating them by label
        // needs platform APIs this build does not link.
        _ => {}
    }
    roots
}

/// Every mounted CircuitPython drive, known by its `boot_out.txt`. A second
/// board's drive is mounted under a changed name, such as `CIRCUITPY 1`.
pub fn circuitpython_drives() -> Vec<CircuitPythonDrive> {
    let mut mounts: Vec<PathBuf> = volume_roots()
        .into_iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("CIRCUITPY"))
        .map(|entry| entry.path())
        .filter(|mount| mount.join("boot_out.txt").is_file())
        .collect();
    mounts.sort();
    mounts.dedup();
    mounts
        .into_iter()
        .map(|mount| {
            let text = std::fs::read_to_string(mount.join("boot_out.txt")).unwrap_or_default();
            let (board_name, version) = parse_boot_out(&text);
            CircuitPythonDrive {
                present: true,
                mount_path: Some(mount.to_string_lossy().to_string()),
                board_name,
                version,
                uid: text
                    .lines()
                    .find_map(|line| line.strip_prefix("UID:"))
                    .map(|uid| uid.trim().to_string()),
            }
        })
        .collect()
}

/// The mounted CircuitPython drive, when there is exactly one.
pub fn detect_circuitpython() -> CircuitPythonDrive {
    match circuitpython_drives().as_slice() {
        [drive] => drive.clone(),
        _ => Default::default(),
    }
}

/// The drive that belongs to a board known by `identities`.
///
/// With one board and one drive they can only belong together, whatever the
/// numbers say. With more, only a matching number decides: copying a program
/// to the wrong board is worse than asking.
pub fn drive_for_board(
    drives: &[CircuitPythonDrive],
    identities: &[&str],
    only_board: bool,
) -> CircuitPythonDrive {
    drives
        .iter()
        .find(|drive| identities.iter().any(|identity| drive.is_board(identity)))
        .or(match drives {
            [drive] if only_board => Some(drive),
            _ => None,
        })
        .cloned()
        .unwrap_or_default()
}

/// Parse `boot_out.txt` into (board name, version).
pub fn parse_boot_out(text: &str) -> (Option<String>, Option<String>) {
    let mut board_name = None;
    let mut version = None;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("ADAFRUIT") {
            // e.g. "ADAFRUIT Feather ESP32-S3 ..."
            board_name = Some(
                rest.split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        if let Some(rest) = line.strip_prefix("Board ID:") {
            if board_name.is_none() {
                board_name = Some(rest.trim().to_string());
            }
        }
        if let Some(rest) = line.strip_prefix("Adafruit CircuitPython ") {
            version = Some(rest.split_whitespace().next().unwrap_or("").to_string());
        }
    }
    (board_name, version)
}

/// Where `path` is on a mounted drive. Only plain names are followed, so it
/// can never lead out of the drive.
fn drive_path(drive: &CircuitPythonDrive, path: &str) -> Result<PathBuf, String> {
    const GONE: &str = "CIRCUITPY drive not mounted (reconnect the board)";
    let mount = Path::new(drive.mount_path.as_deref().ok_or(GONE)?);
    // Guard against a drive ejected between detection and this call.
    if !mount.join("boot_out.txt").exists() {
        return Err(GONE.into());
    }
    let mut full = mount.to_path_buf();
    for part in Path::new(path.trim_start_matches([':', '/'])).components() {
        match part {
            std::path::Component::Normal(name) => full.push(name),
            _ => return Err("invalid file name".into()),
        }
    }
    Ok(full)
}

/// Copy a file onto the mounted CIRCUITPY drive, keeping its folder. Writing
/// triggers the board's auto-reload, which re-runs code.py — no serial
/// protocol, no port handoff.
pub fn circuitpython_deploy(
    drive: &CircuitPythonDrive,
    path: &str,
    code: &str,
) -> Result<String, String> {
    let dest = drive_path(drive, path)?;
    if let Some(folder) = dest.parent() {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(&dest).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut file, code.as_bytes()).map_err(|e| e.to_string())?;
    // People unplug these boards without ejecting them.
    file.sync_all().map_err(|e| e.to_string())?;
    Ok(dest.to_string_lossy().to_string())
}

/// List a folder on the drive. The computer's own bookkeeping is left out.
pub fn drive_fs_ls(drive: &CircuitPythonDrive, path: &str) -> Result<Vec<DeviceFileEntry>, String> {
    const HOST_FILES: [&str; 6] = [
        ".DS_Store",
        ".Spotlight-V100",
        ".Trash-1000",
        ".Trashes",
        ".fseventsd",
        ".metadata_never_index",
    ];
    let folder = path.trim_end_matches('/');
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(drive_path(drive, path)?).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        if HOST_FILES.contains(&name.as_str()) || name.starts_with("._") {
            continue;
        }
        let about = entry.metadata().map_err(|e| e.to_string())?;
        entries.push(DeviceFileEntry {
            path: format!("{folder}/{name}"),
            name,
            is_directory: about.is_dir(),
            size: about.is_file().then_some(about.len()),
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

pub fn drive_fs_read(drive: &CircuitPythonDrive, path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(drive_path(drive, path)?).map_err(|e| e.to_string())
}

pub fn drive_fs_cat(drive: &CircuitPythonDrive, path: &str) -> Result<String, String> {
    String::from_utf8(drive_fs_read(drive, path)?).map_err(|_| NOT_TEXT.to_string())
}

pub fn drive_fs_rm(drive: &CircuitPythonDrive, path: &str) -> Result<(), String> {
    let target = drive_path(drive, path)?;
    if target.is_dir() {
        return Err("Is a directory".into());
    }
    std::fs::remove_file(target).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Run / upload via mpremote
// ---------------------------------------------------------------------------

/// Run Python code on the board via `mpremote run`, streaming progress.
pub fn run_code(
    port_path: &str,
    code: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    let tmp = temporary_transfer_file(".py")?;
    std::fs::write(&tmp, code).map_err(|error| error.to_string())?;

    progress!(emit, "Running code on device…");
    let result = run_mpremote(port_path, &["run", tmp.to_string_lossy().as_ref()]);

    if result.success {
        for line in result.stdout.lines() {
            progress!(emit, "{line}");
        }
        progress!(emit, "[OK] Code execution finished");
        Ok(())
    } else {
        let error = result.error();
        Err(if error.is_empty() {
            "Run failed".into()
        } else {
            error
        })
    }
}

/// Soft-reset the board (the Stop button).
pub fn stop_code(port_path: &str, emit: &mut dyn FnMut(DeviceEvent)) -> Result<(), String> {
    progress!(emit, "Sending soft reset to device…");
    let result = run_mpremote(port_path, &["soft-reset"]);
    if result.success {
        progress!(emit, "[OK] Device reset");
        Ok(())
    } else {
        Err(result.error())
    }
}

/// Upload one file to the board via `mpremote cp`.
pub fn upload_code(
    port_path: &str,
    file_name: &str,
    code: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    let tmp = temporary_transfer_file(".py")?;
    std::fs::write(&tmp, code).map_err(|error| error.to_string())?;

    progress!(emit, "Uploading {file_name} to {port_path}…");
    let result = run_mpremote(
        port_path,
        &[
            "fs",
            "cp",
            tmp.to_string_lossy().as_ref(),
            &format!(":{file_name}"),
        ],
    );

    if result.success {
        progress!(emit, "[OK] Uploaded {file_name}");
        return Ok(());
    }
    let error = result.error();
    Err(if error.is_empty() {
        format!("Could not upload {file_name}")
    } else {
        error
    })
}

// ---------------------------------------------------------------------------
// Firmware flashing
// ---------------------------------------------------------------------------

pub struct FlashOutcome {
    pub success: bool,
    pub error: Option<String>,
    pub hint: Option<String>,
}

impl FlashOutcome {
    fn ok() -> Self {
        Self {
            success: true,
            error: None,
            hint: None,
        }
    }

    fn failed(error: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(error.into()),
            hint: None,
        }
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// A failure already read for what it means.
    fn from_diagnosis(diagnosis: crate::esp::Diagnosis) -> Self {
        Self {
            success: false,
            error: Some(diagnosis.what),
            hint: diagnosis.next,
        }
    }

    /// The single message to show for a failure.
    pub fn message(self) -> String {
        let error = self.error.unwrap_or_else(|| "Flashing failed".into());
        match self.hint {
            Some(hint) => format!("{error}\n{hint}"),
            None => error,
        }
    }
}

/// Where the firmware image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareSource {
    /// The latest MicroPython build for the board's variant.
    MicroPython,
    /// The latest CircuitPython build for the board's slug.
    CircuitPython,
    /// An image the user picked from disk.
    LocalFile(PathBuf),
}

impl FirmwareSource {
    pub fn label(&self) -> String {
        match self {
            FirmwareSource::MicroPython => "MicroPython".into(),
            FirmwareSource::CircuitPython => "CircuitPython".into(),
            FirmwareSource::LocalFile(path) => path
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| "Local file".into()),
        }
    }
}

/// One firmware write, with everything the board already told us about
/// itself.
///
/// The chip report and the connection kind are what let the write choose its
/// own chip argument, offset, baud rate and firmware variant instead of
/// asking, so they travel with the request rather than being looked up again
/// on the worker thread.
#[derive(Clone)]
pub struct FlashRequest {
    pub port_path: String,
    pub board: &'static BoardDef,
    pub source: FirmwareSource,
    /// What `esptool` reported about the chip, when it was asked.
    pub report: Option<crate::esp::ChipReport>,
    /// True when the port is the chip's own USB peripheral rather than a
    /// USB-UART bridge in front of it.
    pub native_usb: bool,
}

impl FlashRequest {
    /// The settings this write will use, for the confirmation that precedes
    /// it. `None` for a board that is not written over serial by esptool.
    pub fn plan(&self) -> Option<crate::esp::FlashPlan> {
        (self.board.flash == FlashMethod::Esptool)
            .then(|| crate::esp::FlashPlan::full_image(self.chip(), self.native_usb))
    }

    /// The chip to write, preferring what the silicon said over what the
    /// catalog entry assumes.
    fn chip(&self) -> Chip {
        self.report
            .as_ref()
            .and_then(|report| report.chip)
            .filter(|chip| chip.is_espressif())
            .unwrap_or(self.board.chip)
    }

    /// The firmware image this write will fetch, named as the user sees it.
    pub fn image_label(&self) -> String {
        match &self.source {
            FirmwareSource::MicroPython => {
                crate::esp::micropython_variant(self.board, self.report.as_ref())
                    .unwrap_or_else(|| "MicroPython".into())
            }
            FirmwareSource::CircuitPython => {
                crate::esp::circuitpython_build(self.board, self.report.as_ref())
                    .unwrap_or("CircuitPython")
                    .into()
            }
            other => other.label(),
        }
    }
}

/// Download (or take) a firmware image and write it to the board.
pub fn flash_firmware(request: FlashRequest, emit: &mut dyn FnMut(DeviceEvent)) -> FlashOutcome {
    flash_guarded(request, emit, None, |_| Ok(()))
}

pub fn flash_guarded(
    request: FlashRequest,
    emit: &mut dyn FnMut(DeviceEvent),
    mount: Option<&Path>,
    mut before_write: impl FnMut(&Path) -> Result<(), String>,
) -> FlashOutcome {
    let FlashRequest {
        ref port_path,
        board,
        ref source,
        ref report,
        ..
    } = request;
    let port_path = port_path.as_str();
    progress!(
        emit,
        "Flashing {} on {} · {}",
        board.name,
        port_path,
        source.label()
    );

    if board.flash == FlashMethod::Unsupported {
        return FlashOutcome::failed(format!(
            "{} has no firmware-flashing path in Anode.",
            board.name
        ))
        .with_hint("Compile and upload a sketch or a native project instead.");
    }

    // A temp path has to outlive the write, so keep the guard in scope.
    let downloaded;
    let firmware: &Path = match &source {
        FirmwareSource::LocalFile(path) => {
            if !path.is_file() {
                return FlashOutcome::failed(format!("{} no longer exists.", path.display()));
            }
            path
        }
        FirmwareSource::MicroPython => {
            // The chip's own report decides the build: an ESP32-S3 with octal
            // PSRAM wants a different image from the same board without it.
            let Some(variant) = crate::esp::micropython_variant(board, report.as_ref()) else {
                return FlashOutcome::failed(format!(
                    "No MicroPython build is published for {}.",
                    board.name
                ))
                .with_hint("Pick a different firmware source, or flash an image from disk.");
            };
            match download_micropython(&variant, board.flash.firmware_extension(), emit) {
                Ok(path) => {
                    downloaded = path;
                    downloaded.as_ref()
                }
                Err(error) => return FlashOutcome::failed(error),
            }
        }
        FirmwareSource::CircuitPython => {
            let Some(slug) = crate::esp::circuitpython_build(board, request.report.as_ref()) else {
                return FlashOutcome::failed(format!(
                    "Anode does not know the CircuitPython board id for {}.",
                    board.name
                ))
                .with_hint("Download the image from circuitpython.org, then flash it from disk.");
            };
            match download_circuitpython(slug, board.flash.firmware_extension(), emit) {
                Ok(path) => {
                    downloaded = path;
                    downloaded.as_ref()
                }
                Err(error) => return FlashOutcome::failed(error),
            }
        }
    };

    if let Err(e) = before_write(firmware) {
        return FlashOutcome::failed(e);
    }
    write_firmware(
        &request,
        firmware,
        mount,
        &mut || before_write(firmware),
        emit,
    )
}

/// Write an image that is already on disk, using the board's flash method.
fn write_firmware(
    request: &FlashRequest,
    firmware: &Path,
    mount: Option<&Path>,
    before_retry: &mut dyn FnMut() -> Result<(), String>,
    emit: &mut dyn FnMut(DeviceEvent),
) -> FlashOutcome {
    let board = request.board;
    let port_path = request.port_path.as_str();
    match board.flash {
        FlashMethod::Esptool => write_with_esptool(
            port_path,
            crate::esp::FlashPlan::full_image(request.chip(), request.native_usb),
            firmware,
            before_retry,
            emit,
        ),
        FlashMethod::MassStorage { volume, marker } => {
            if let Some(path) = mount {
                return match copy_image(firmware, path) {
                    Ok(_) => {
                        progress!(emit, "[OK] Firmware copied to {}", path.display());
                        FlashOutcome::ok()
                    }
                    Err(e) => FlashOutcome::failed(e.to_string()),
                };
            }
            copy_to_boot_volume(volume, marker, firmware, emit)
        }
        FlashMethod::DfuUtil => write_with_dfu_util(firmware, emit),
        FlashMethod::Bossac => write_with_bossac(port_path, firmware, emit),
        FlashMethod::TeensyLoader => write_with_teensy_loader(board.chip, firmware, emit),
        FlashMethod::Unsupported => FlashOutcome::failed("This board cannot be flashed directly."),
    }
}

/// Write a full image with `esptool`, using the settings the chip and the
/// connection already decided.
///
/// A marginal link — a long cable, a hub, a bridge that cannot hold the
/// faster rate — is the one failure worth answering without the user: the
/// write is retried once at the conservative rate before anything is
/// reported, because "try a slower speed" is advice Anode can simply follow.
fn write_with_esptool(
    port_path: &str,
    plan: crate::esp::FlashPlan,
    firmware: &Path,
    before_retry: &mut dyn FnMut() -> Result<(), String>,
    emit: &mut dyn FnMut(DeviceEvent),
) -> FlashOutcome {
    progress!(
        emit,
        "Writing {} to the {} at {} ({} baud){}",
        firmware.display(),
        plan.chip.label(),
        plan.offset,
        plan.baud,
        if plan.erase_first {
            ", erasing first"
        } else {
            ""
        }
    );

    match esptool_write(port_path, &plan, firmware, emit) {
        Ok(()) => {
            progress!(emit, "[OK] Firmware written and verified");
            FlashOutcome::ok()
        }
        Err(diagnosis) if diagnosis.kind == crate::esp::FailureKind::LinkUnstable => {
            let slower = plan.slowed();
            progress!(
                emit,
                "The link dropped packets at {} baud. Retrying at {}…",
                plan.baud,
                slower.baud
            );
            if let Err(e) = before_retry() {
                return FlashOutcome::failed(e);
            }
            match esptool_write(port_path, &slower, firmware, emit) {
                Ok(()) => {
                    progress!(
                        emit,
                        "[OK] Firmware written and verified at {} baud",
                        slower.baud
                    );
                    FlashOutcome::ok()
                }
                Err(diagnosis) => FlashOutcome::from_diagnosis(diagnosis),
            }
        }
        Err(diagnosis) => FlashOutcome::from_diagnosis(diagnosis),
    }
}

/// One `esptool write_flash` run.
fn esptool_write(
    port_path: &str,
    plan: &crate::esp::FlashPlan,
    firmware: &Path,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), crate::esp::Diagnosis> {
    let Some(mut command) = toolchain::command_for(Tool::Esptool) else {
        return Err(crate::esp::Diagnosis {
            kind: crate::esp::FailureKind::Other,
            what: missing_tool(Tool::Esptool),
            next: None,
        });
    };
    let syntax = crate::esp::syntax();
    let baud = plan.baud.to_string();
    command.args([
        "--port",
        port_path,
        "--baud",
        &baud,
        // Naming the chip is what turns a mismatched board model into a
        // refusal with a clear message instead of a half-written flash.
        "--chip",
        plan.chip.esptool_name(),
        "--before",
        &syntax.spell("default_reset"),
        "--after",
        &syntax.spell("hard_reset"),
        &syntax.spell("write_flash"),
        "-z",
    ]);
    if plan.erase_first {
        // The image replaces the bootloader, the partition table and the
        // application, but not a filesystem the previous firmware left
        // behind — and a stale filesystem is the usual reason a freshly
        // flashed board does not come back.
        command.arg("--erase-all");
    }
    command.args([plan.offset, firmware.to_string_lossy().as_ref()]);

    match run_streaming(&mut command, emit) {
        Ok(outcome) if outcome.status.success() => Ok(()),
        Ok(outcome) => Err(crate::esp::diagnose(&outcome.tail, Some(plan.chip))),
        Err(error) => Err(crate::esp::Diagnosis {
            kind: crate::esp::FailureKind::Other,
            what: error,
            next: None,
        }),
    }
}

/// Copy an image onto a bootloader volume the board mounts as a disk.
fn copy_image(image: &Path, mount: &Path) -> std::io::Result<u64> {
    let mut input = std::fs::File::open(image)?;
    let name = image
        .file_name()
        .ok_or_else(|| std::io::Error::other("missing firmware filename"))?;
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(mount.join(name))?;
    std::io::copy(&mut input, &mut out)
}
fn copy_to_boot_volume(
    volume: Option<&'static str>,
    marker: &'static str,
    firmware: &Path,
    emit: &mut dyn FnMut(DeviceEvent),
) -> FlashOutcome {
    let wanted = volume.unwrap_or("bootloader");
    progress!(emit, "Looking for the {wanted} volume…");

    // The board reboots into its bootloader as the user watches, so give the
    // volume a few seconds to appear rather than failing on the first look.
    let mut found = Vec::new();
    for _ in 0..20 {
        found = boot_volumes(volume, marker);
        if !found.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }

    match found.len() {
        0 => FlashOutcome::failed(format!("No {wanted} volume is mounted.")).with_hint(
            FlashMethod::MassStorage { volume, marker }
                .preparation()
                .unwrap_or("Put the board into its bootloader and try again."),
        ),
        1 => {
            let dest = &found[0];
            let name = firmware.file_name().unwrap_or_default().to_string_lossy();
            match copy_image(firmware, dest) {
                Ok(_) => {
                    progress!(emit, "[OK] Copied {name} to {}", dest.display());
                    progress!(
                        emit,
                        "[OK] The board restarts on its own once the copy lands"
                    );
                    FlashOutcome::ok()
                }
                Err(error) => FlashOutcome::failed(error.to_string()),
            }
        }
        count => FlashOutcome::failed(format!("{count} bootloader volumes are mounted."))
            .with_hint("Disconnect the other boards, leaving only the one you are flashing."),
    }
}

/// Mounted bootloader volumes: those carrying `marker`, optionally narrowed
/// to a volume-name prefix.
pub fn boot_volumes(volume: Option<&str>, marker: &str) -> Vec<PathBuf> {
    let mut mounts: Vec<PathBuf> = volume_roots()
        .into_iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flatten()
        .flatten()
        .filter(|entry| match volume {
            Some(prefix) => entry.file_name().to_string_lossy().starts_with(prefix),
            None => true,
        })
        .map(|entry| entry.path())
        .filter(|path| path.join(marker).exists())
        .collect();
    mounts.sort();
    mounts.dedup();
    mounts
}

/// Boards that are in a UF2 bootloader. They have no serial port, only a drive,
/// which is also how a board that was never programmed shows itself. The drive
/// takes the place of the port path.
pub fn bootloader_boards() -> Vec<crate::boards::PortIdentity> {
    boot_volumes(None, "INFO_UF2.TXT")
        .into_iter()
        .map(|mount| {
            let info = std::fs::read_to_string(mount.join("INFO_UF2.TXT")).unwrap_or_default();
            bootloader_board(&mount.to_string_lossy(), &info)
        })
        .collect()
}

fn bootloader_board(mount: &str, info: &str) -> crate::boards::PortIdentity {
    let field = |name: &str| {
        info.lines()
            .find_map(|line| line.strip_prefix(name))
            .map(|value| value.trim().to_string())
    };
    // The two chips' own bootloaders say nothing about the board they are on.
    let product = match field("Board-ID:").as_deref() {
        Some("RPI-RP2") => Some("0003"),
        Some(id) if id.starts_with("RP2350") => Some("000f"),
        _ => None,
    };
    crate::boards::PortIdentity {
        path: mount.to_string(),
        vendor_id: product.map(|_| "2e8a".to_string()),
        product_id: product.map(str::to_string),
        manufacturer: field("Model:"),
        serial_number: None,
    }
}

/// Restart a board running Python into its bootloader, which saves the user
/// holding a button. Best effort: anything else on the board does not answer,
/// and one that does goes away before it can reply.
pub fn enter_bootloader(port_path: &str) {
    const SCRIPT: &str = "try:\n import microcontroller as m\n \
                          m.on_next_reset(m.RunMode.BOOTLOADER)\n m.reset()\n\
                          except ImportError:\n import machine\n machine.bootloader()";
    let _ = run_mpremote_once(port_path, &["exec", "--no-follow", SCRIPT]);
}

/// The first serial port that was not in `before`.
pub fn wait_for_new_port(before: &[String]) -> Option<String> {
    let deadline = std::time::Instant::now() + REAPPEAR_TIMEOUT;
    while std::time::Instant::now() < deadline {
        let ports = crate::hardware::enumerate_ports().unwrap_or_default();
        if let Some(port) = crate::hardware::canonical_ports(ports)
            .into_iter()
            .find(|port| port.vendor_id.is_some() && !before.contains(&port.path))
        {
            return Some(port.path);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

fn write_with_dfu_util(firmware: &Path, emit: &mut dyn FnMut(DeviceEvent)) -> FlashOutcome {
    let Some(mut command) = toolchain::command_for(Tool::DfuUtil) else {
        return FlashOutcome::failed(missing_tool(Tool::DfuUtil));
    };
    progress!(emit, "Writing {} with dfu-util…", firmware.display());
    command.args([
        "-a",
        "0",
        "-s",
        "0x08000000:leave",
        "-D",
        firmware.to_string_lossy().as_ref(),
    ]);
    match run_streaming(&mut command, emit) {
        Ok(outcome) if outcome.status.success() => {
            progress!(emit, "[OK] Firmware written");
            FlashOutcome::ok()
        }
        Ok(outcome) => FlashOutcome::failed(outcome.tail.trim().to_string())
            .with_hint("Put the board in DFU mode (BOOT0 high, then reset) and try again."),
        Err(error) => FlashOutcome::failed(error),
    }
}

fn write_with_bossac(
    port_path: &str,
    firmware: &Path,
    emit: &mut dyn FnMut(DeviceEvent),
) -> FlashOutcome {
    let Some(mut command) = toolchain::command_for(Tool::Bossac) else {
        return FlashOutcome::failed(missing_tool(Tool::Bossac));
    };
    // bossac wants the device name, not the full path.
    let device = port_path.rsplit('/').next().unwrap_or(port_path);
    progress!(emit, "Writing {} with bossac…", firmware.display());
    command.args([
        "-i",
        "-d",
        &format!("--port={device}"),
        "-U",
        "-e",
        "-w",
        "-v",
        firmware.to_string_lossy().as_ref(),
        "-R",
    ]);
    match run_streaming(&mut command, emit) {
        Ok(outcome) if outcome.status.success() => {
            progress!(emit, "[OK] Firmware written");
            FlashOutcome::ok()
        }
        Ok(outcome) => FlashOutcome::failed(outcome.tail.trim().to_string())
            .with_hint("Double-tap RESET to start the bootloader, then try again."),
        Err(error) => FlashOutcome::failed(error),
    }
}

fn write_with_teensy_loader(
    chip: Chip,
    firmware: &Path,
    emit: &mut dyn FnMut(DeviceEvent),
) -> FlashOutcome {
    let Some(mut command) = toolchain::command_for(Tool::TeensyLoader) else {
        return FlashOutcome::failed(missing_tool(Tool::TeensyLoader));
    };
    let mcu = match chip {
        Chip::Imxrt1062 => "TEENSY40",
        _ => "TEENSY31",
    };
    progress!(
        emit,
        "Writing {} with teensy_loader_cli…",
        firmware.display()
    );
    command.args([
        &format!("--mcu={mcu}"),
        "-w",
        "-v",
        firmware.to_string_lossy().as_ref(),
    ]);
    match run_streaming(&mut command, emit) {
        Ok(outcome) if outcome.status.success() => {
            progress!(emit, "[OK] Firmware written");
            FlashOutcome::ok()
        }
        Ok(outcome) => FlashOutcome::failed(outcome.tail.trim().to_string())
            .with_hint("Press the button on the Teensy to put it in programming mode."),
        Err(error) => FlashOutcome::failed(error),
    }
}

// ---------------------------------------------------------------------------
// After the write
// ---------------------------------------------------------------------------

/// How long to wait for a board to come back after a reset. A chip on its own
/// USB peripheral drops off the bus while it reboots and re-enumerates, which
/// takes a couple of seconds; behind a bridge the port never went away.
const REAPPEAR_TIMEOUT: Duration = Duration::from_secs(20);

/// A first start formats the drive before mounting it.
const CIRCUITPY_TIMEOUT: Duration = Duration::from_secs(10);

/// A board can hold CircuitPython and still show no drive: a USB-UART bridge
/// carries serial and nothing else.
pub const CIRCUITPY_NEEDS_USB: &str = "The drive only appears on the chip's own USB port. If the \
     board has two USB connectors, use the one marked USB, not UART or COM.";

fn wait_for_circuitpython(timeout: Duration) -> Option<CircuitPythonDrive> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let drive = detect_circuitpython();
        if drive.present {
            return Some(drive);
        }
        if crate::control::check().is_err() || std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Wait for the board to come back and say whether the new firmware is
/// actually running.
///
/// "Firmware written" is the flasher's result, not the user's. The question
/// they asked was whether the board works now, and the honest answer needs the
/// board to answer for itself.
pub fn settle_after_flash(
    port_path: &str,
    runtime: Runtime,
    emit: &mut dyn FnMut(DeviceEvent),
) -> bool {
    let result = settle_report(port_path, runtime, emit);
    result.port_returned
        && (runtime != Runtime::MicroPython
            || result.confirmed
            || toolchain::locate(Tool::Mpremote) == toolchain::Location::Missing)
}
#[derive(serde::Serialize)]
pub struct Settle {
    pub port_returned: bool,
    pub running_firmware: Option<String>,
    pub confirmed: bool,
    pub note: String,
}
pub fn settle_report(
    port_path: &str,
    runtime: Runtime,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Settle {
    progress!(emit, "Waiting for the board to restart…");
    let returned = wait_for_port(port_path, REAPPEAR_TIMEOUT);
    let mut firmware = None;
    let note = if !returned {
        format!("The board has not come back on {port_path} yet. Reconnect it or press RESET.")
    } else if runtime == Runtime::CircuitPython {
        match wait_for_circuitpython(CIRCUITPY_TIMEOUT) {
            Some(drive) => {
                let version = drive.version.as_deref().unwrap_or("");
                let name = format!("CircuitPython {version}").trim_end().to_string();
                let note = format!("[OK] {name} is running and its CIRCUITPY drive is mounted");
                firmware = Some(name);
                note
            }
            None => format!(
                "{port_path} is back, but no CIRCUITPY drive appeared. {CIRCUITPY_NEEDS_USB}"
            ),
        }
    } else if runtime != Runtime::MicroPython {
        format!("[OK] {port_path} is back")
    } else if toolchain::locate(Tool::Mpremote) == toolchain::Location::Missing {
        format!("[OK] {port_path} is back. Install mpremote to confirm the firmware booted.")
    } else {
        firmware = running_firmware(port_path);
        match &firmware{Some(f)=>format!("[OK] {f} is running on {port_path}"),None=>format!("{port_path} is back, but it did not answer a REPL prompt. Tap RESET, then open the REPL.")}
    };
    progress!(emit, "{note}");
    Settle {
        port_returned: returned,
        confirmed: returned && (firmware.is_some() || !runtime.is_interpreted()),
        running_firmware: firmware,
        note,
    }
}

/// Wait for a serial device node to exist again, polling rather than assuming.
fn wait_for_port(port_path: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if Path::new(port_path).exists() {
            // The node appears slightly before the CDC endpoint is ready to
            // talk, so give the board the moment it needs.
            std::thread::sleep(Duration::from_millis(600));
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Ask the board which firmware it is running, in its own words.
pub fn running_firmware(port_path: &str) -> Option<String> {
    // Two tries: the first REPL attempt often lands while the board is still
    // finishing its boot.
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(1200));
        }
        let result = run_mpremote(
            port_path,
            &[
                "exec",
                "import sys; v = sys.implementation.version; \
                 print(sys.implementation.name, '.'.join(str(part) for part in v[:3]))",
            ],
        );
        if !result.success {
            continue;
        }
        let answer = result.stdout.trim();
        let (name, version) = answer.split_once(char::is_whitespace)?;
        let label = match name {
            "micropython" => "MicroPython",
            "circuitpython" => "CircuitPython",
            other => other,
        };
        return Some(format!("{label} {version}"));
    }
    None
}

// ---------------------------------------------------------------------------
// Firmware downloads
// ---------------------------------------------------------------------------

fn temporary_transfer_file(ext: &str) -> Result<tempfile::TempPath, String> {
    tempfile::Builder::new()
        .prefix("anode-transfer-")
        .suffix(ext)
        .tempfile()
        .map(|file| file.into_temp_path())
        .map_err(|error| error.to_string())
}

/// Minimal HTTP(S) GET following redirects. `curl` ships with macOS, nearly
/// every Linux image and Windows 10+; shelling out to it keeps a full HTTP
/// client out of the dependency tree for the one thing that needs the network.
fn http_get(url: &str) -> Result<Vec<u8>, String> {
    let curl = toolchain::locate_executable("curl")
        .ok_or_else(|| "curl is not installed, so firmware cannot be downloaded".to_string())?;
    let mut command = Command::new(curl);
    command.args([
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-filesize",
        "67108864",
        "--connect-timeout",
        "15",
        "--max-time",
        "300",
        url,
    ]);
    let output = crate::control::output(&mut command, 64 * 1024 * 1024)
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "Could not download {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

/// Pull every `href`-like value out of a page. Firmware index pages are plain
/// enough that splitting on quotes finds the links without a HTML parser.
fn page_links(body: &str) -> Vec<&str> {
    body.split(['"', '\''])
        .filter(|candidate| candidate.contains("/firmware/") || candidate.contains("/bin/"))
        .collect()
}

/// Find the firmware link on a micropython.org download page.
///
/// One page lists every build in a variant family, so `ESP32_GENERIC_S3` and
/// `ESP32_GENERIC_S3-SPIRAM_OCT` both appear on the `ESP32_GENERIC_S3` page.
/// Matching the file name against the exact variant is what keeps a PSRAM
/// board from being handed the plain build, or the other way round.
fn micropython_url(variant: &str, extension: &str) -> Result<String, String> {
    let page = crate::esp::micropython_download_page(variant);
    let body = String::from_utf8_lossy(&http_get(&format!(
        "https://micropython.org/download/{page}/"
    ))?)
    .to_string();
    let links: Vec<&str> = page_links(&body)
        .into_iter()
        .filter(|link| link.starts_with("/resources/firmware/"))
        .collect();
    match pick_micropython_link(&links, variant, extension) {
        Some(link) => Ok(format!("https://micropython.org{link}")),
        None => Err(format!(
            "micropython.org lists no {extension} build for {variant}. Pick another board model, \
             or flash an image from disk."
        )),
    }
}

/// Choose the newest full image for exactly `variant`. The page is ordered
/// newest first, so the first match is the current release.
fn pick_micropython_link<'a>(links: &[&'a str], variant: &str, extension: &str) -> Option<&'a str> {
    let prefix = format!("{variant}-");
    links
        .iter()
        .copied()
        // `.app-bin` is the OTA image, not the full flash image.
        .filter(|link| link.ends_with(extension) && !link.ends_with(".app-bin"))
        .find(|link| {
            link.rsplit('/')
                .next()
                .is_some_and(|name| name.starts_with(&prefix))
        })
}

/// Find the firmware link on a circuitpython.org board page.
fn circuitpython_url(slug: &str, extension: &str) -> Result<String, String> {
    let page = format!("https://circuitpython.org/board/{slug}/");
    let body = String::from_utf8_lossy(&http_get(&page)?).to_string();
    let links: Vec<&str> = page_links(&body)
        .into_iter()
        .filter(|link| link.starts_with("https://downloads.circuitpython.org/bin/"))
        // The language menu joins a build's formats into one value.
        .filter(|link| !link.contains(','))
        .collect();
    // Prefer the English build in the board's own image format.
    let pick = links
        .iter()
        .find(|link| link.ends_with(extension) && link.contains("en_US"))
        .or_else(|| links.iter().find(|link| link.ends_with(extension)));
    match pick {
        Some(link) => Ok((*link).to_string()),
        None => Err(format!(
            "circuitpython.org lists no {extension} build for {slug}. Download the image yourself, \
             then flash it from disk."
        )),
    }
}

fn download(
    url: &str,
    extension: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<tempfile::TempPath, String> {
    progress!(emit, "Downloading {url}");
    let bytes = http_get(url)?;
    let dest = temporary_transfer_file(extension)?;
    std::fs::write(&dest, &bytes).map_err(|error| error.to_string())?;
    progress!(emit, "Downloaded {} KB", bytes.len() / 1024);
    Ok(dest)
}

fn download_micropython(
    variant: &str,
    extension: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<tempfile::TempPath, String> {
    progress!(
        emit,
        "Looking up the latest MicroPython build for {variant}…"
    );
    let url = micropython_url(variant, extension)?;
    download(&url, extension, emit)
}

fn download_circuitpython(
    slug: &str,
    extension: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<tempfile::TempPath, String> {
    progress!(
        emit,
        "Looking up the latest CircuitPython build for {slug}…"
    );
    let url = circuitpython_url(slug, extension)?;
    download(&url, extension, emit)
}

// ---------------------------------------------------------------------------
// Process streaming
// ---------------------------------------------------------------------------

/// Drain both pipes concurrently. esptool uses carriage returns for progress;
/// bounded chunks also keep unbroken output from accumulating indefinitely.
fn forward_process_lines(
    reader: impl Read,
    sender: std::sync::mpsc::Sender<String>,
) -> std::io::Result<()> {
    let mut line = Vec::new();
    for byte in BufReader::new(reader).bytes() {
        let byte = byte?;
        if byte == b'\n' || byte == b'\r' || line.len() >= 8192 {
            if !line.is_empty() {
                let cleaned = strip_ansi(&String::from_utf8_lossy(&line));
                if !cleaned.trim().is_empty() {
                    let _ = sender.send(cleaned);
                }
                line.clear();
            }
            if byte == b'\n' || byte == b'\r' {
                continue;
            }
        }
        line.push(byte);
    }
    if !line.is_empty() {
        let _ = sender.send(strip_ansi(&String::from_utf8_lossy(&line)));
    }
    Ok(())
}

/// Run a command, forwarding each output line to `emit` as it arrives, and
/// keeping the tail for an error message.
pub fn run_streaming(
    command: &mut Command,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<CommandOutcome, String> {
    crate::control::check()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let _tracked = crate::control::track(&child);
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let mut tail = String::new();
    let read_result = std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let errors = sender.clone();
        let out = scope.spawn(move || forward_process_lines(stdout, sender));
        let err = scope.spawn(move || forward_process_lines(stderr, errors));
        loop {
            if crate::control::check().is_err() {
                crate::control::kill(&mut child);
            }
            let line = match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(l) => l,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => break,
            };
            tail.push_str(&line);
            tail.push('\n');
            // Preserve a useful tail without retaining the entire process log.
            if tail.len() > 65536 {
                let mut start = tail.len() - 49152;
                while !tail.is_char_boundary(start) {
                    start += 1;
                }
                tail.drain(..start);
            }
            emit(DeviceEvent::Progress(line));
        }
        let out = out
            .join()
            .map_err(|_| "Output reader stopped".to_string())?;
        let err = err.join().map_err(|_| "Error reader stopped".to_string())?;
        out.and(err).map_err(|error| error.to_string())
    });
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if crate::control::check().is_err() {
            crate::control::kill(&mut child);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    crate::control::check()?;
    read_result?;
    Ok(CommandOutcome { status, tail })
}

// ---------------------------------------------------------------------------
// Arduino: compile and upload through arduino-cli
// ---------------------------------------------------------------------------

/// Add a third-party package index to `arduino-cli`, so its core can be
/// installed. Indexes already present are left alone.
fn add_board_index(index_url: &str, emit: &mut dyn FnMut(DeviceEvent)) -> Result<(), String> {
    let Some(mut command) = toolchain::command_for(Tool::ArduinoCli) else {
        return Err(missing_tool(Tool::ArduinoCli));
    };
    progress!(emit, "Registering board index {index_url}");
    command.args(["config", "add", "board_manager.additional_urls", index_url]);
    // A duplicate entry is reported as an error; the outcome we want is the
    // index being present either way, so only a failed update is fatal.
    let _ = run_streaming(&mut command, emit);

    let Some(mut update) = toolchain::command_for(Tool::ArduinoCli) else {
        return Err(missing_tool(Tool::ArduinoCli));
    };
    update.args(["core", "update-index"]);
    run_streaming(&mut update, emit)?.into_result("Could not refresh the board index")
}

/// Install the `arduino-cli` core a board's FQBN comes from.
pub fn arduino_core_install(
    board: &BoardDef,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    let Some(core) = board.core else {
        return Err(format!("{} has no Arduino core in Anode.", board.name));
    };
    if let Some(index_url) = core.index_url {
        add_board_index(index_url, emit)?;
    }
    let Some(mut command) = toolchain::command_for(Tool::ArduinoCli) else {
        return Err(missing_tool(Tool::ArduinoCli));
    };
    progress!(emit, "Installing the {} core…", core.id);
    command.args(["core", "install", core.id]);
    run_streaming(&mut command, emit)?
        .into_result(&format!("Could not install the {} core", core.id))?;
    progress!(emit, "[OK] {} installed", core.id);
    Ok(())
}

pub fn arduino_compile(
    sketch_path: &Path,
    fqbn: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    let Some(mut command) = toolchain::command_for(Tool::ArduinoCli) else {
        return Err(missing_tool(Tool::ArduinoCli));
    };
    progress!(emit, "Compiling {} for {fqbn}…", sketch_path.display());
    command.args(["compile", "--fqbn", fqbn]).arg(sketch_path);
    run_streaming(&mut command, emit)?.into_result("Compile failed")?;
    progress!(emit, "[OK] Compile finished");
    Ok(())
}

/// Compile a sketch and put it on the board.
///
/// `arduino-cli upload` on its own sends whatever was built last, which after an
/// edit is not the code on screen.
pub fn arduino_upload(
    port_path: &str,
    sketch_path: &Path,
    fqbn: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    arduino_compile(sketch_path, fqbn, emit)?;
    progress!(emit, "Uploading to {port_path} for {fqbn}…");
    let first = arduino_upload_built(port_path, sketch_path, fqbn, emit)?;
    let slower = slower_fqbn(fqbn).filter(|_| {
        !first.status.success()
            && crate::esp::diagnose(&first.tail, None).kind == crate::esp::FailureKind::LinkUnstable
    });
    let outcome = match slower {
        Some(slower) => {
            progress!(
                emit,
                "The link dropped data. Retrying at {} baud…",
                crate::esp::SLOW_BAUD
            );
            arduino_upload_built(port_path, sketch_path, &slower, emit)?
        }
        None => first,
    };
    outcome.into_result("Upload failed")?;
    progress!(emit, "[OK] Upload finished");
    Ok(())
}

fn arduino_upload_built(
    port_path: &str,
    sketch_path: &Path,
    fqbn: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<CommandOutcome, String> {
    let Some(mut command) = toolchain::command_for(Tool::ArduinoCli) else {
        return Err(missing_tool(Tool::ArduinoCli));
    };
    command
        .args(["upload", "-p", port_path, "--fqbn", fqbn])
        .arg(sketch_path);
    run_streaming(&mut command, emit)
}

/// The same board at the conservative upload speed. The ESP32 core starts at
/// 921600 baud, which many USB-UART bridges cannot hold. Other cores have no
/// such option, and a speed the user chose is left alone.
fn slower_fqbn(fqbn: &str) -> Option<String> {
    if !fqbn.starts_with("esp32:") || fqbn.contains("UploadSpeed=") {
        return None;
    }
    let separator = if fqbn.split(':').count() > 3 {
        ','
    } else {
        ':'
    };
    Some(format!(
        "{fqbn}{separator}UploadSpeed={}",
        crate::esp::SLOW_BAUD
    ))
}

// ---------------------------------------------------------------------------
// PlatformIO
// ---------------------------------------------------------------------------

fn platformio(project: &Path) -> Result<Command, String> {
    let mut command =
        toolchain::command_for(Tool::PlatformIo).ok_or_else(|| missing_tool(Tool::PlatformIo))?;
    command.current_dir(project);
    Ok(command)
}

/// Build a PlatformIO project. `environment` selects one `[env:…]` section;
/// `None` builds the default environments.
pub fn platformio_build(
    project: &Path,
    environment: Option<&str>,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    let mut command = platformio(project)?;
    command.arg("run");
    if let Some(environment) = environment {
        command.args(["-e", environment]);
    }
    progress!(emit, "Building {} with PlatformIO…", project.display());
    run_streaming(&mut command, emit)?.into_result("PlatformIO build failed")?;
    progress!(emit, "[OK] Build finished");
    Ok(())
}

/// Build and upload a PlatformIO project to `port_path`.
pub fn platformio_upload(
    project: &Path,
    environment: Option<&str>,
    port_path: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    let mut command = platformio(project)?;
    command.args(["run", "-t", "upload", "--upload-port", port_path]);
    if let Some(environment) = environment {
        command.args(["-e", environment]);
    }
    progress!(emit, "Uploading {} to {port_path}…", project.display());
    run_streaming(&mut command, emit)?.into_result("PlatformIO upload failed")?;
    progress!(emit, "[OK] Upload finished");
    Ok(())
}

/// The `[env:…]` names declared in a `platformio.ini`.
pub fn platformio_environments(project: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(project.join("platformio.ini")) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            line.strip_prefix("[env:")?
                .strip_suffix(']')
                .map(str::to_string)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// ESP-IDF
// ---------------------------------------------------------------------------

fn idf(project: &Path) -> Result<Command, String> {
    let mut command =
        toolchain::command_for(Tool::EspIdf).ok_or_else(|| missing_tool(Tool::EspIdf))?;
    command.current_dir(project);
    Ok(command)
}

/// Build an ESP-IDF project for the board's chip.
pub fn idf_build(
    project: &Path,
    target: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    // `set-target` reconfigures the build directory; it is a no-op when the
    // target already matches, so running it first keeps the build honest
    // after the user switches boards.
    let mut set_target = idf(project)?;
    set_target.args(["set-target", target]);
    progress!(emit, "Setting the ESP-IDF target to {target}…");
    run_streaming(&mut set_target, emit)?.into_result("Could not set the ESP-IDF target")?;

    let mut command = idf(project)?;
    command.arg("build");
    progress!(emit, "Building {} with ESP-IDF…", project.display());
    run_streaming(&mut command, emit)?.into_result("ESP-IDF build failed")?;
    progress!(emit, "[OK] Build finished");
    Ok(())
}

/// Build and flash an ESP-IDF project over `port_path`.
pub fn idf_flash(
    project: &Path,
    target: &str,
    port_path: &str,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<(), String> {
    idf_build(project, target, emit)?;
    let mut command = idf(project)?;
    command.args(["-p", port_path, "flash"]);
    progress!(emit, "Flashing {} to {port_path}…", project.display());
    run_streaming(&mut command, emit)?.into_result("ESP-IDF flash failed")?;
    progress!(emit, "[OK] Flash finished");
    Ok(())
}

// ---------------------------------------------------------------------------
// Device filesystem (mpremote fs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceFileEntry {
    pub name: String,
    pub path: String,
    pub is_directory: bool,
    /// `None` for a directory, and when mpremote did not say.
    pub size: Option<u64>,
}

pub fn device_fs_ls(port_path: &str, remote_path: &str) -> Result<Vec<DeviceFileEntry>, String> {
    let result = run_mpremote(port_path, &["fs", "ls", remote_path]);
    if !result.success {
        return Err(result.error());
    }
    Ok(parse_fs_ls(&result.stdout, remote_path))
}

/// Read `mpremote fs ls`: an `ls :/` header, then a right-aligned size, one
/// space and the name, with `/` after a directory. A name may contain spaces.
pub fn parse_fs_ls(text: &str, remote_path: &str) -> Vec<DeviceFileEntry> {
    let folder = remote_path.trim_end_matches('/');
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            let (size, name) = line.trim_start().split_once(' ')?;
            let size: u64 = size.parse().ok()?;
            let is_directory = name.ends_with('/');
            let name = name.trim_end_matches('/');
            (!name.is_empty()).then(|| DeviceFileEntry {
                name: name.to_string(),
                path: format!("{folder}/{name}"),
                is_directory,
                size: (!is_directory).then_some(size),
            })
        })
        .collect()
}

/// Read a text file from the board.
///
/// Copied rather than printed: `fs cat` goes through a console that turns every
/// line ending into CRLF, so what was read could not be written back unchanged.
pub fn device_fs_cat(port_path: &str, remote_path: &str) -> Result<String, String> {
    String::from_utf8(device_fs_read(port_path, remote_path)?).map_err(|_| NOT_TEXT.to_string())
}

pub fn device_fs_read(port_path: &str, remote_path: &str) -> Result<Vec<u8>, String> {
    let copy = temporary_transfer_file(".txt")?;
    let result = run_mpremote(
        port_path,
        &["fs", "cp", remote_path, copy.to_string_lossy().as_ref()],
    );
    if !result.success {
        return Err(result.error());
    }
    std::fs::read(&copy).map_err(|error| error.to_string())
}

/// Run a script and return what it printed.
pub fn run_script(port_path: &str, script: &str) -> Result<String, String> {
    let file = temporary_transfer_file(".py")?;
    std::fs::write(&file, script).map_err(|error| error.to_string())?;
    let result = run_mpremote(port_path, &["run", file.to_string_lossy().as_ref()]);
    if result.success {
        Ok(result.stdout)
    } else {
        Err(result.error())
    }
}

/// Start the board's own program again after mpremote stopped it.
///
/// Leaves mpremote's raw mode first, because a restart from there skips
/// `main.py`. Not a hard reset: that would drop a native USB board off the bus,
/// and its return would look like a new connection.
pub fn resume_program(port_path: &str) -> Result<(), String> {
    let mut port = serialport::new(port_path, crate::repl::REPL_BAUD)
        .timeout(Duration::from_millis(200))
        .open()
        .map_err(|error| error.to_string())?;
    for key in [b"\x02", b"\x04"] {
        std::io::Write::write_all(&mut port, key).map_err(|error| error.to_string())?;
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

pub const NOT_TEXT: &str = "This file is not UTF-8 text";

pub fn device_fs_put(port_path: &str, local_path: &Path, remote_path: &str) -> Result<(), String> {
    let result = run_mpremote(
        port_path,
        &[
            "fs",
            "cp",
            local_path.to_string_lossy().as_ref(),
            remote_path,
        ],
    );
    if result.success {
        Ok(())
    } else {
        Err(result.error())
    }
}

/// Make a directory on the board. An existing one is the usual reason this
/// fails, and a real failure shows up in the copy that follows.
pub fn device_fs_mkdir(port_path: &str, path: &str) {
    let path = path.trim_start_matches([':', '/']);
    let _ = run_mpremote(port_path, &["fs", "mkdir", &format!(":{path}")]);
}

pub fn device_fs_rm(port_path: &str, remote_path: &str) -> Result<(), String> {
    let result = run_mpremote(port_path, &["fs", "rm", remote_path]);
    if result.success {
        Ok(())
    } else {
        Err(result.error())
    }
}

/// The runtime a board is actually running right now, as far as a quick probe
/// can tell. Used to warn before overwriting a different runtime's firmware.
pub fn probe_runtime(port_path: &str) -> Option<Runtime> {
    let result = run_mpremote(
        port_path,
        &["exec", "import sys; print(sys.implementation.name)"],
    );
    if !result.success {
        return None;
    }
    match result.stdout.trim() {
        "micropython" => Some(Runtime::MicroPython),
        "circuitpython" => Some(Runtime::CircuitPython),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_mpremote_itself_can_say_the_board_was_not_ready() {
        assert!(board_was_not_ready(
            "Traceback (most recent call last):\nmpremote.transport.TransportError: could not enter raw repl\n"
        ));
        assert!(board_was_not_ready("mpremote: could not enter raw repl"));
        assert!(board_was_not_ready(
            "mpremote: failed to access /dev/cu.usbmodem21101 (it may be in use by another program)"
        ));
        // Printed by a program that did run, so running it again would repeat it.
        assert!(!board_was_not_ready("could not enter raw repl"));
        assert!(!board_was_not_ready(
            "mpremote.transport.TransportError: could not enter raw repl\nValueError: boom"
        ));
    }

    #[test]
    fn a_drive_goes_to_the_board_whose_number_it_carries() {
        let text = include_str!("../tests/fixtures/circuitpython/v11.0.1/boot_out-esp32s3.txt");
        let (name, version) = parse_boot_out(text);
        assert_eq!(name.as_deref(), Some("espressif_esp32s3_devkitc_1_n8r8"));
        assert_eq!(version.as_deref(), Some("11.0.1"));
        let drive = |mount: &str, uid: &str| CircuitPythonDrive {
            present: true,
            mount_path: Some(mount.into()),
            uid: Some(uid.into()),
            ..Default::default()
        };
        let drives = [drive("/a", "A1B2C3D4E5F6"), drive("/b", "0011223344AA")];
        let mount = |ids: &[&str], only| drive_for_board(&drives, ids, only).mount_path;
        // By MAC through a UART bridge, or by USB serial on its own port.
        assert_eq!(
            mount(&["5B5E1", "a1:b2:c3:d4:e5:f6"], false).as_deref(),
            Some("/a")
        );
        assert_eq!(mount(&["0011223344AA"], false).as_deref(), Some("/b"));
        assert_eq!(mount(&["other"], true), None, "two drives, no match");
        let one = &drives[..1];
        assert!(drive_for_board(one, &["other"], true).present);
        assert!(!drive_for_board(one, &["other"], false).present);
    }

    /// As CircuitPython 11.0.1 printed it.
    #[test]
    fn circuitpython_titles_are_removed_from_its_output() {
        let raw = "\u{1b}]0;🐍Wi-Fi: off Done 11.0.1\u{1b}\\soft reboot\r\n\u{1b}[2K\u{1b}[0Gcode.py output:\r\n";
        assert_eq!(strip_ansi(raw), "soft reboot\r\ncode.py output:\r\n");
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        let partial = "ok\u{1b}]0;🐍Wi";
        assert_eq!(strip_ansi(partial), partial);
    }

    #[test]
    fn only_an_esp32_sketch_can_be_uploaded_slower() {
        assert_eq!(
            slower_fqbn("esp32:esp32:esp32s3").as_deref(),
            Some("esp32:esp32:esp32s3:UploadSpeed=115200")
        );
        assert_eq!(
            slower_fqbn("esp32:esp32:esp32s3:PSRAM=opi").as_deref(),
            Some("esp32:esp32:esp32s3:PSRAM=opi,UploadSpeed=115200")
        );
        assert_eq!(slower_fqbn("esp32:esp32:esp32:UploadSpeed=460800"), None);
        assert_eq!(slower_fqbn("arduino:avr:uno"), None);
    }

    #[test]
    fn a_board_in_its_bootloader_is_known_by_its_chip_only() {
        let find = |info: &str| {
            let port = bootloader_board("/Volumes/X", info);
            crate::boards::identify_board(Some(&port), &Default::default())
        };
        // As a Raspberry Pi Pico printed it.
        let pico = find("UF2 Bootloader v3.0\r\nModel: Raspberry Pi RP2\r\nBoard-ID: RPI-RP2\r\n");
        assert_eq!(pico.board.unwrap().id, "rp2040-generic");
        assert!(!pico.exact, "a Pico W says the same");
        let pico2 = find("UF2 Bootloader v1.0\nModel: Raspberry Pi RP2350\nBoard-ID: RP2350\n");
        assert_eq!(pico2.board.unwrap().id, "rp2350-generic");
        assert!(find("Model: Feather M4\nBoard-ID: SAMD51J19A-Feather-v0")
            .board
            .is_none());
    }

    #[test]
    fn a_circuitpython_drive_names_its_board() {
        // A Pico running CircuitPython presents Adafruit's vendor id.
        let port = crate::boards::PortIdentity {
            path: "/dev/cu.usbmodem1".into(),
            vendor_id: Some("239a".into()),
            product_id: Some("80f4".into()),
            ..Default::default()
        };
        let find = |overrides: &[(&str, &str)]| {
            let overrides = overrides
                .iter()
                .map(|(port, board)| (port.to_string(), board.to_string()))
                .collect();
            crate::boards::identify_board(Some(&port), &overrides)
        };
        let named = find(&[]).refined_by_circuitpython("raspberry_pi_pico");
        assert_eq!(named.board.unwrap().id, "rpi-pico");
        assert!(named.exact);
        let s3 = find(&[]).refined_by_circuitpython("espressif_esp32s3_devkitc_1_n8r8");
        assert_eq!(s3.board.unwrap().id, "esp32-s3-devkitc-1");
        let pinned = find(&[("/dev/cu.usbmodem1", "xiao-rp2040")]);
        let id = pinned.board.unwrap().id;
        assert_eq!(
            pinned
                .refined_by_circuitpython("raspberry_pi_pico")
                .board
                .unwrap()
                .id,
            id
        );
    }

    #[test]
    fn a_drive_keeps_folders_and_nothing_leaves_it() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("CIRCUITPY");
        std::fs::create_dir(&mount).unwrap();
        std::fs::write(mount.join("boot_out.txt"), "UID:1").unwrap();
        std::fs::create_dir(mount.join(".fseventsd")).unwrap();
        let drive = CircuitPythonDrive {
            present: true,
            mount_path: Some(mount.display().to_string()),
            ..Default::default()
        };
        circuitpython_deploy(&drive, "lib/pkg/util.py", "V = 1\n").unwrap();
        assert!(mount.join("lib/pkg/util.py").is_file());
        assert_eq!(
            drive_fs_cat(&drive, ":/lib/pkg/util.py").unwrap(),
            "V = 1\n"
        );
        let names: Vec<_> = drive_fs_ls(&drive, ":/")
            .unwrap()
            .into_iter()
            .map(|e| (e.path, e.size))
            .collect();
        assert_eq!(
            names,
            [
                (":/boot_out.txt".to_string(), Some(5)),
                (":/lib".to_string(), None)
            ]
        );
        assert!(circuitpython_deploy(&drive, "../outside.py", "").is_err());
        assert!(drive_fs_rm(&drive, ":/../CIRCUITPY/boot_out.txt").is_err());
        assert!(drive_fs_rm(&drive, ":/lib").is_err());
        drive_fs_rm(&drive, ":/lib/pkg/util.py").unwrap();
        assert!(!mount.join("lib/pkg/util.py").exists());
        // An ejected drive leaves an ordinary folder behind. Never fill it.
        std::fs::remove_file(mount.join("boot_out.txt")).unwrap();
        assert!(circuitpython_deploy(&drive, "code.py", "").is_err());
    }

    #[test]
    fn a_listing_separates_sizes_from_names() {
        let text = include_str!("../tests/fixtures/mpremote/v1.28.0/fs-ls.txt");
        let entries = parse_fs_ls(text, ":/");
        let found: Vec<_> = entries
            .iter()
            .map(|e| (e.path.as_str(), e.is_directory, e.size))
            .collect();
        assert_eq!(found.len(), 8, "the header is not a file");
        assert!(found.contains(&(":/main.py", false, Some(707))));
        assert!(found.contains(&(":/empty.txt", false, Some(0))));
        assert!(found.contains(&(":/dir", true, None)));
        assert!(found.contains(&(":/my notes.txt", false, Some(6))));
        assert_eq!(
            parse_fs_ls("ls :/lib\n   1 a.py\n", ":/lib")[0].path,
            ":/lib/a.py"
        );
    }

    #[test]
    fn parallel_transfers_have_independent_files_and_cleanup() {
        let first = temporary_transfer_file(".bin").unwrap();
        let second = temporary_transfer_file(".bin").unwrap();
        assert_ne!(first.to_path_buf(), second.to_path_buf());
        std::fs::write(&first, b"first board").unwrap();
        std::fs::write(&second, b"second board").unwrap();
        let first_path = first.to_path_buf();
        drop(first);
        assert!(!first_path.exists());
        assert_eq!(std::fs::read(&second).unwrap(), b"second board");
    }

    #[test]
    fn streaming_splits_progress_and_preserves_unterminated_errors() {
        let (sender, receiver) = std::sync::mpsc::channel();
        forward_process_lines(
            &b"\x1b[32mWriting 10%\x1b[0m\rWriting 100%\r\nerror without newline"[..],
            sender,
        )
        .unwrap();
        assert_eq!(
            receiver.into_iter().collect::<Vec<_>>(),
            vec!["Writing 10%", "Writing 100%", "error without newline"]
        );
    }

    #[test]
    fn process_output_drains_both_pipes_and_returns_failure() {
        let mut command = Command::new("python3");
        command.args(["-u", "-c", "import sys; print('progress', flush=True); sys.stderr.write('x' * 131072 + '\\nlast error'); sys.exit(3)"]);
        let mut messages = Vec::new();
        let outcome = run_streaming(&mut command, &mut |DeviceEvent::Progress(line)| {
            messages.push(line)
        })
        .unwrap();
        assert_eq!(outcome.status.code(), Some(3));
        assert!(messages.iter().any(|line| line == "progress"));
        assert!(outcome.tail.ends_with("last error\n"));
        assert!(outcome.tail.len() <= 65536);
    }

    /// esptool reports a long write by rewriting one line with carriage
    /// returns and no newline until the end. If those only reached the UI
    /// when the process exited, a three-minute flash would look frozen.
    #[test]
    fn esptool_style_progress_arrives_while_the_write_is_still_running() {
        let mut command = Command::new("python3");
        command.args([
            "-u",
            "-c",
            concat!(
                "import sys, time\n",
                "for pct in (12, 47, 100):\n",
                "    sys.stdout.write('Writing at 0x0001%04x... (%d %%)\\r' % (pct, pct))\n",
                "    sys.stdout.flush()\n",
                "    time.sleep(0.12)\n",
                "sys.stdout.write('\\nHash of data verified.\\n')\n",
            ),
        ]);

        let started = std::time::Instant::now();
        let mut seen: Vec<(Duration, String)> = Vec::new();
        let outcome = run_streaming(&mut command, &mut |DeviceEvent::Progress(line)| {
            seen.push((started.elapsed(), line))
        })
        .unwrap();

        assert!(outcome.status.success());
        let lines: Vec<&str> = seen.iter().map(|(_, line)| line.as_str()).collect();
        assert_eq!(
            lines,
            vec![
                "Writing at 0x0001000c... (12 %)",
                "Writing at 0x0001002f... (47 %)",
                "Writing at 0x00010064... (100 %)",
                "Hash of data verified.",
            ],
            "each carriage-return update is its own progress line"
        );
        assert!(
            seen[0].0 + Duration::from_millis(100) < seen[2].0,
            "progress was buffered instead of streamed: {:?}",
            seen.iter().map(|(at, _)| *at).collect::<Vec<_>>()
        );
    }

    #[test]
    fn strip_ansi_removes_color_codes() {
        assert_eq!(strip_ansi("\x1b[1;31merror\x1b[0m"), "error");
        assert_eq!(strip_ansi("plain"), "plain");
    }

    #[test]
    fn parses_boot_out() {
        let text = "ADAFRUIT Feather ESP32-S3\nUID: 1234\nAdafruit CircuitPython 9.1.0 on 2024-01-01; Board ID:feather_esp32s3";
        let (board, version) = parse_boot_out(text);
        assert_eq!(board.as_deref(), Some("Feather ESP32-S3"));
        assert_eq!(version.as_deref(), Some("9.1.0"));
    }

    #[test]
    fn micropython_link_picking_prefers_the_full_image() {
        let body = r#"<a href="/resources/firmware/ESP32_GENERIC_S3-20240101-v1.22.0.app-bin">ota</a>
                      <a href="/resources/firmware/ESP32_GENERIC_S3-20240101-v1.22.0.bin">bin</a>"#;
        let links: Vec<&str> = page_links(body)
            .into_iter()
            .filter(|link| link.starts_with("/resources/firmware/"))
            .collect();
        let pick = links
            .iter()
            .find(|link| link.ends_with(".bin") && !link.ends_with(".app-bin"));
        assert_eq!(
            *pick.unwrap(),
            "/resources/firmware/ESP32_GENERIC_S3-20240101-v1.22.0.bin"
        );
    }

    #[test]
    fn circuitpython_link_picking_prefers_english() {
        let body = r#"<a href="https://downloads.circuitpython.org/bin/x/de_DE/a-de_DE-9.0.0.uf2">de</a>
                      <a href="https://downloads.circuitpython.org/bin/x/en_US/a-en_US-9.0.0.uf2">en</a>"#;
        let links: Vec<&str> = page_links(body)
            .into_iter()
            .filter(|link| link.starts_with("https://downloads.circuitpython.org/bin/"))
            .collect();
        let pick = links
            .iter()
            .find(|link| link.ends_with(".uf2") && link.contains("en_US"));
        assert!(pick.unwrap().contains("en_US"));
    }

    #[test]
    fn firmware_extension_follows_the_flash_method() {
        assert_eq!(FlashMethod::Esptool.firmware_extension(), ".bin");
        assert_eq!(
            FlashMethod::MassStorage {
                volume: Some("RPI-RP2"),
                marker: crate::boards::UF2_MARKER
            }
            .firmware_extension(),
            ".uf2"
        );
        assert_eq!(
            FlashMethod::MassStorage {
                volume: Some("MICROBIT"),
                marker: crate::boards::DAPLINK_MARKER
            }
            .firmware_extension(),
            ".hex"
        );
    }

    #[test]
    fn boot_volumes_tolerate_an_absent_mount_root() {
        // No board is attached in CI; the probe must come back empty rather
        // than failing.
        let _ = boot_volumes(Some("RPI-RP2"), crate::boards::UF2_MARKER);
    }

    #[test]
    fn platformio_environments_are_read_from_the_ini() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("platformio.ini"),
            "[platformio]\ndefault_envs = esp32\n\n[env:esp32]\nboard = esp32dev\n\n[env:pico]\nboard = pico\n",
        )
        .unwrap();
        assert_eq!(
            platformio_environments(dir.path()),
            vec!["esp32".to_string(), "pico".to_string()]
        );
    }

    #[test]
    fn a_failed_outcome_joins_the_error_and_its_tail() {
        let outcome = FlashOutcome::failed("Could not connect").with_hint("Hold BOOT.");
        assert_eq!(outcome.message(), "Could not connect\nHold BOOT.");
    }
}
