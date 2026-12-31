use super::*;
use crate::{
    boards::FlashMethod,
    device::{DeviceEvent, FirmwareSource, FlashRequest},
    esp, project, sync,
    toolchain::{self, Tool},
};
use sha2::{Digest, Sha256};
use std::{io::Write, time::Instant};
fn failure(msg: String, d: Option<&Device>, r: Runtime) -> Value {
    let report = crate::diagnosis::diagnose(
        &msg,
        &crate::recovery::RecoveryContext {
            port: d.map(|d| d.port.path.clone()).unwrap_or_default(),
            board: d.and_then(|d| d.matched(&DeviceSettings::load()).board),
            runtime: r,
        },
    );
    use crate::diagnosis::FailureKind::*;
    let mut e = err(
        match report.kind {
            PortBusy => "port_busy",
            AccessDenied => "access_denied",
            ToolMissing => "tool_missing",
            RawReplFailed | NoAnswer => "device_silent",
            Disconnected => "device_changed",
            AmbiguousVolume => "ambiguous_volume",
            Timeout => "timeout",
            _ => "internal",
        },
        &report.what,
    );
    e["next"] = json!(report.next);
    e["details"] = json!({"failure":report});
    e
}
/// A precondition the caller can fix. `reason` is stable; the message is not.
fn precondition(reason: &str, message: impl ToString, next: &str) -> Value {
    let mut e = err("invalid_argument", message);
    e["next"] = json!(next);
    e["details"] = json!({"reason":reason});
    e
}
/// Failures that are about the path and not about the board.
fn file_failure(message: &str, path: &str) -> Option<Value> {
    let text = message.to_lowercase();
    if text.contains("/dev/") {
        None
    } else if text.contains("no such file or directory") {
        Some(precondition(
            "no_such_file",
            format!("{path} does not exist on the board"),
            "List the folder to see what is there",
        ))
    } else if ["-r not specified", "is a directory", "oserror: 39"]
        .iter()
        .any(|s| text.contains(s))
    {
        Some(precondition(
            "is_directory",
            format!("{path} is a folder"),
            "Name a file inside it",
        ))
    } else if text.contains("not a directory") {
        Some(precondition(
            "not_a_directory",
            format!("{path} is a file"),
            "Read it instead of listing it",
        ))
    } else if message == device::NOT_TEXT {
        Some(precondition(
            "not_text",
            format!("{path} is not UTF-8 text"),
            "Only text files can be read here",
        ))
    } else {
        None
    }
}
fn file_content(p: &Value) -> Result<&str, Value> {
    p["content"]
        .as_str()
        .filter(|s| s.len() <= 262144)
        .ok_or_else(|| {
            err(
                "invalid_argument",
                "Expected up to 256 KiB of UTF-8 content",
            )
        })
}
fn entries(files: &[device::DeviceFileEntry]) -> Value {
    json!({"entries":files.iter().map(|e|json!({"path":e.path,"name":e.name,"is_directory":e.is_directory,"size":e.size})).collect::<Vec<_>>()})
}
enum DriveError {
    Request(Value),
    Io(String),
}
/// The same four actions as over serial, on a mounted CIRCUITPY drive.
fn drive_fs(
    drive: &crate::profiles::CircuitPythonDrive,
    path: &str,
    p: &Value,
) -> Result<Value, DriveError> {
    use DriveError::*;
    match p["action"].as_str() {
        Some("list") => Ok(entries(&device::drive_fs_ls(drive, path).map_err(Io)?)),
        Some("read") => Ok(json!({"content":device::drive_fs_cat(drive, path).map_err(Io)?})),
        Some("write") => {
            let content = file_content(p).map_err(Request)?;
            device::circuitpython_deploy(drive, path, content).map_err(Io)?;
            Ok(json!({"bytes":content.len()}))
        }
        _ => {
            device::drive_fs_rm(drive, path).map_err(Io)?;
            Ok(json!({"removed":path}))
        }
    }
}
fn no_circuitpy() -> Value {
    let message = if device::circuitpython_drives().is_empty() {
        "This board has no CIRCUITPY drive mounted"
    } else {
        "The CIRCUITPY drive that is mounted belongs to another board"
    };
    let mut e = err("no_such_device", message);
    e["next"] = json!(device::CIRCUITPY_NEEDS_USB);
    e
}
/// A drive that is gone after a failed copy means the board was unplugged or
/// reset partway, whatever the system called the error.
fn copy_interrupted(mount: &std::path::Path) -> Option<Value> {
    if mount.exists() {
        return None;
    }
    let mut e = err(
        "device_changed",
        "The board was disconnected before its firmware was fully copied",
    );
    e["next"] = json!(
        "Plug it back in and flash again. If it does not start, hold its bootloader button while connecting it"
    );
    e["details"] = json!({"reason":"copy_interrupted"});
    Some(e)
}
/// Whether the evidence names the silicon well enough to choose an offset.
/// This is the `chip_detected` rung of the ladder and everything above it.
/// A chip that answered with a name the catalog lacks contradicts any
/// descriptor, so only a pin gets past that.
fn silicon_known(m: &boards::BoardMatch, d: &Device) -> bool {
    let unlisted = d.report.as_ref().is_some_and(|r| r.chip.is_none());
    m.from_override || !unlisted && (m.exact || m.probed)
}
fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
fn source(p: &Value) -> Result<FirmwareSource, Value> {
    let s = &p["source"];
    match string(s, "kind")? {
        "micropython" => Ok(FirmwareSource::MicroPython),
        "circuitpython" => Ok(FirmwareSource::CircuitPython),
        "local_image" => {
            let path = PathBuf::from(string(s, "path")?);
            if !path.is_absolute() || !path.is_file() {
                return Err(err(
                    "invalid_argument",
                    "Expected an absolute path to a regular firmware image",
                ));
            }
            Ok(FirmwareSource::LocalFile(path))
        }
        _ => Err(err("invalid_argument", "Unknown firmware source")),
    }
}
fn plan(d: &Device, p: &Value) -> Result<(FlashRequest, Value), Value> {
    let m = d.matched(&DeviceSettings::load());
    let waiting = crate::hardware::is_bootloader(&d.port);
    // A drive cannot be pinned, so its model is named for this write alone.
    let named = match p["board_id"].as_str().filter(|_| waiting) {
        Some(id) => Some(
            boards::board_by_id(id).ok_or_else(|| err("invalid_argument", "Unknown board id"))?,
        ),
        None => None,
    };
    let b = named.or(m.board).ok_or_else(|| {
        if waiting {
            let mut e = err(
                "board_unknown",
                "This bootloader does not say which board it is",
            );
            e["next"] = json!("Name the model: --board <id>");
            e
        } else {
            err("board_unknown", "Identify or pin the board first")
        }
    })?;
    if waiting {
        let fits = matches!(b.flash, FlashMethod::MassStorage { volume, marker }
            if device::boot_volumes(volume, marker).iter().any(|v| v.to_str() == Some(&d.port.path)));
        if !fits {
            return Err(err(
                "invalid_argument",
                format!("{} does not use this bootloader", b.name),
            ));
        }
    }
    let req = FlashRequest {
        board: b,
        report: d.report.clone(),
        native_usb: esp::is_native_usb(&d.port),
        port_path: d.port.path.clone(),
        source: source(p)?,
    };
    let mut image =
        json!({"source":p["source"]["kind"],"verified":false,"label":req.image_label()});
    match &req.source {
        FirmwareSource::LocalFile(path) => {
            let mut h = Sha256::new();
            let mut f = std::fs::File::open(path).map_err(internal)?;
            std::io::copy(&mut f, &mut h).map_err(internal)?;
            image["sha256"] = json!(format!("sha256:{:x}", h.finalize()));
            image["path"] = json!(path);
            image["resolved_from"] = json!("local file");
        }
        FirmwareSource::MicroPython => {
            let v = esp::micropython_variant(b, d.report.as_ref())
                .ok_or_else(|| err("firmware_unavailable", "No catalog MicroPython build"))?;
            image["download_page"] = json!(format!(
                "https://micropython.org/download/{}/",
                esp::micropython_download_page(&v)
            ));
            image["resolved_from"] = json!(if d.report.is_some() {
                "chip report and catalog"
            } else {
                "catalog"
            });
        }
        FirmwareSource::CircuitPython => {
            let slug = esp::circuitpython_build(b, d.report.as_ref()).ok_or_else(|| {
                let mut e = err(
                    "firmware_unavailable",
                    format!("Anode knows no CircuitPython build for {}", b.name),
                );
                e["next"] = json!("Pin the exact board model if it is another one, or flash an image downloaded from circuitpython.org");
                e
            })?;
            image["label"] = json!(slug);
            image["resolved_from"] = json!(if b.cpy_board.is_some() {
                "catalog"
            } else {
                "chip report"
            });
            image["download_page"] = json!(format!("https://circuitpython.org/board/{slug}/"));
        }
    }
    if b.flash == FlashMethod::Unsupported {
        return Err(err("unsupported_operation", "Board cannot flash firmware"));
    }
    let plan = req
        .plan()
        .map(|x| {
            let mut v = json!(x);
            v["detail"] = json!(x.detail());
            v["chip_source"] = json!(if d.report.as_ref().and_then(|r| r.chip).is_some() {
                "esptool_probe"
            } else if m.from_override {
                "user_override"
            } else {
                "catalog_default"
            });
            v["baud_reason"] = json!(if req.native_usb {
                "native USB"
            } else {
                "UART bridge"
            });
            v
        })
        .unwrap_or_else(|| {
            json!({"kind":discovery::method(b.flash),"detail":[if waiting {
                Some("The board is in its bootloader and ready to be written.")
            } else {
                b.flash.preparation()
            }]})
        });
    let mut effects = vec![match b.flash {
        FlashMethod::Esptool => {
            "Erases the entire flash, including any files saved on the board.".to_owned()
        }
        _ => "Replaces the firmware and may erase files saved on the board.".to_owned(),
    }];
    if let Some(running) = &d.running {
        effects.push(format!("Replaces the currently running {running}."));
    }
    let mut warnings = vec![];
    if waiting && named.is_none() && b.generic {
        warnings.push("The bootloader names the chip and not the board. If this is a Pico W or another model with its own build, name it.");
    }
    if b.flash == FlashMethod::Esptool && !silicon_known(&m, d) {
        warnings.push("Nothing has confirmed which chip this is. The write will be refused until the board is identified or pinned.");
    } else if m.from_override && d.report.is_none() {
        warnings.push("The chip has not been asked what it is; this plan relies on the pinned board being right.");
    } else if m.from_override
        && d.report
            .as_ref()
            .and_then(|r| r.chip)
            .is_some_and(|c| c != b.chip)
    {
        warnings.push("The chip that answered is not the one on the pinned board.");
    }
    Ok((
        req,
        json!({"device":{"device_key":d.key,"generation":d.generation,"port_path":d.port.path,"board_id":b.id,"confidence":m.confidence().to_lowercase().replace(' ',"_")},"image":image,"plan":plan,"warnings":warnings,"effects":effects,"preparation":b.flash.preparation()}),
    ))
}
pub(super) fn scoped(c: &Client, p: &Value) -> Result<PathBuf, Value> {
    let root = c.root.canonicalize().map_err(internal)?;
    let path = root
        .join(p["project"].as_str().unwrap_or("."))
        .canonicalize()
        .map_err(|e| err("invalid_argument", e))?;
    if !path.starts_with(root) || !path.is_dir() {
        return Err(err("path_escape", "Project must be inside the workspace"));
    }
    Ok(path)
}
fn remote(p: &Value) -> Result<String, Value> {
    let path = string(p, "path")?.trim_start_matches(':');
    if !path.starts_with('/')
        || path.contains(['\0', '\\', ':'])
        || path.split('/').any(|s| matches!(s, ".." | "."))
    {
        return Err(err(
            "invalid_argument",
            "Expected an absolute device path such as :/main.py",
        ));
    }
    Ok(format!(":{path}"))
}
/// The person at the window can see a program running and has a Stop button, so
/// their run has no time limit. Nobody else's does.
fn until_stopped(c: &Client, op: &str, p: &Value) -> bool {
    op == "exec" && c.surface == "gui" && p["until_stopped"] == true
}
/// A failed run still printed something, and the traceback is in it.
fn with_output(mut e: Value, (output, truncated): &(String, bool)) -> Value {
    if !output.is_empty() {
        e["details"]["output"] = json!(output);
        e["details"]["truncated"] = json!(truncated);
    }
    e
}
impl HardwareService {
    fn confirmation(&self, binds: Value, token: Option<&str>) -> Reply {
        let mut tokens = self.tokens.lock().unwrap();
        tokens.retain(|_, (t, _)| *t > now());
        if let Some(tok) = token {
            if !tokens.remove(tok).is_some_and(|(_, b)| b == binds) {
                return Err(err(
                    "confirmation_invalid",
                    "Preview expired, was used, or names a different plan",
                ));
            }
            return Ok(Value::Null);
        }
        let token = format!("cnf_{}", uuid::Uuid::new_v4());
        let expires = now() + 120000;
        tokens.insert(token.clone(), (expires, binds.clone()));
        Ok(json!({"token":token,"expires_unix_ms":expires,"binds":binds}))
    }
    pub(super) fn operation(self: &Arc<Self>, c: &Client, method: &str, p: &Value) -> Reply {
        let op = match method {
            "devices.identify" => "identify",
            "firmware.preview" | "firmware.flash" => "flash",
            "project.build" => "build",
            "project.upload" => "upload",
            "project.pull" => "pull",
            "device.exec" => "exec",
            "device.stop" => "stop",
            "device.fs" => "device_fs",
            "toolchain.install" => "tool_install",
            _ => return Err(err("unsupported_operation", "Unknown hardware method")),
        };
        let d = if op == "tool_install" || op == "build" && p["device_key"].is_null() {
            None
        } else {
            Some(self.device(
                p,
                matches!(op, "flash" | "exec" | "upload" | "pull")
                    || op == "device_fs"
                        && matches!(p["action"].as_str(), Some("write" | "remove")),
            )?)
        };
        if op == "pull" {
            if c.surface != "cli" && c.surface != "gui" {
                return Err(err(
                    "permission_denied",
                    "Only a person can save a board's code to this computer",
                ));
            }
            if d.as_ref()
                .and_then(|d| d.active)
                .is_some_and(|r| !r.is_interpreted())
            {
                return Err(err(
                    "unsupported_operation",
                    "This board runs a compiled program, which no longer contains its source",
                ));
            }
        }
        if let Some(d) = d.as_ref().filter(|_| !matches!(op, "flash" | "build")) {
            self.needs_running(d)?;
        }
        let key = d.as_ref().map(|d| d.key.as_str()).unwrap_or("");
        let mut preview = Value::Null;
        if op == "flash" {
            let d = d.as_ref().unwrap();
            let (_, v) = plan(d, p)?;
            preview = v;
            let binds = json!({"device_key":key,"generation":d.generation,"plan_digest":digest(preview.to_string().as_bytes())});
            if method == "firmware.preview" {
                preview["confirmation"] = self.confirmation(binds, None)?;
                return Ok(preview);
            }
            let token = p["confirmation"]
                .as_str()
                .ok_or_else(|| err("confirmation_required", "Preview the flash first"))?;
            self.confirmation(binds, Some(token))?;
            let m = d.matched(&DeviceSettings::load());
            if m.board.is_some_and(|b| b.flash == FlashMethod::Esptool) && !silicon_known(&m, d) {
                let mut e = err(
                    "board_unknown",
                    "USB identification does not prove the silicon family",
                );
                e["next"] = json!("run anode_device_identify first");
                return Err(e);
            }
        }
        if op == "device_fs" {
            remote(p)?;
            if !matches!(
                p["action"].as_str(),
                Some("list" | "read" | "write" | "remove")
            ) {
                return Err(err("invalid_argument", "Unknown device filesystem action"));
            }
        }
        if matches!(op, "build" | "upload") {
            scoped(c, p)?;
        }
        if op == "tool_install" {
            let tool = Tool::from_id(string(p, "tool")?)
                .ok_or_else(|| err("invalid_argument", "Unknown tool"))?;
            if !tool.is_installable() {
                return Err(err("unsupported_operation", tool.install_hint()));
            }
        }

        if op == "tool_install"
            || op == "device_fs" && p["action"] == "remove"
            || op == "upload" && policy::policy()?["mode"] == "supervised"
        {
            let binds = json!({"operation":op,"device_key":key,"generation":d.as_ref().map(|d|d.generation),"path":p["path"],"tool":p["tool"],"project":p["project"],"root":c.root});
            if p["confirmation"].is_null() {
                return Ok(
                    json!({"confirmation":self.confirmation(binds,None)?,"effects":[format!("Confirm {op}")]}),
                );
            }
            self.confirmation(binds, Some(string(p, "confirmation")?))?;
        }
        let authorized = desktop::authorize(
            c,
            op,
            key,
            p,
            op == "identify" && !self.leases.is_busy(key),
            if op == "flash" { &preview } else { p },
        )?;
        let c = &authorized;
        let mut p = p.clone();
        if let Some(d) = &d {
            p["generation"] = json!(d.generation)
        }
        if op == "stop" {
            let d = d.unwrap();
            // A running program holds the board, so stopping it means ending
            // its job. The job resets the board on its way out.
            if let Some(job) = self.jobs.program(&d.key) {
                job.cancel()?;
                let v = job.wait(15000);
                if pending(&v) {
                    return Err(err("timeout", "The program did not stop in time"));
                }
                if v["error"]["details"]["board_reset"] == false {
                    return Err(v["error"].clone());
                }
                return Ok(json!({"ok":true,"job_id_stopped":job.id}));
            }
            if d.active.is_some_and(|r| !r.is_interpreted()) {
                let mut e = err(
                    "unsupported_operation",
                    "This board is running a compiled program, which cannot be stopped from here",
                );
                e["next"] = json!("It runs until you upload another program or flash MicroPython");
                return Err(e);
            }
            let _l = self.lease(LeaseKey::Device(d.key.clone()), c, op, None)?;
            self.device(&p, true)?;
            device::stop_code(&d.port.path, &mut |_| {})
                .map_err(|e| failure(e, Some(&d), Runtime::MicroPython))?;
            return Ok(json!({"ok":true}));
        }
        let j = self.jobs.create(
            op,
            key,
            until_stopped(c, op, &p).then(|| c.id.clone()),
            self.bus.clone(),
        );
        let worker = j.clone();
        let service = self.clone();
        let c = c.clone();
        let wait = p["wait_ms"].as_u64().unwrap_or(0);
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                service.work(&worker, &c, op, &p, d, preview)
            }))
            .unwrap_or_else(|_| Err(internal("Hardware worker stopped unexpectedly")));
            worker.finish(result);
        });
        Ok(j.wait(wait))
    }
    fn work(
        &self,
        j: &Arc<Job>,
        c: &Client,
        op: &str,
        p: &Value,
        mut d: Option<Device>,
        preview: Value,
    ) -> Reply {
        let start = Instant::now();
        j.check()?;
        let _lease = if let Some(d) = &d {
            if op != "build" {
                Some(loop {
                    j.check()?;
                    match self.lease(LeaseKey::Device(d.key.clone()), c, op, Some(j)) {
                        Ok(l) => break l,
                        Err(e)
                            if e["code"] == "port_busy"
                                && start.elapsed() < Duration::from_secs(5) =>
                        {
                            j.set("waiting_for_lease", Value::Null);
                            std::thread::sleep(Duration::from_millis(100))
                        }
                        Err(e) => return Err(e),
                    }
                })
            } else {
                None
            }
        } else {
            None
        };
        if d.is_some() {
            d = Some(self.device(p, true)?)
        }
        let key = d.as_ref().map(|d| d.key.as_str()).unwrap_or("");
        policy::authorize(c, op, key, p, op == "identify")?;
        j.check()?;
        j.set("running", Value::Null);
        let mut emit = |DeviceEvent::Progress(s)| j.progress(&s);
        let r = runtime(p)?
            .or_else(|| d.as_ref().and_then(|d| d.active))
            .or_else(|| {
                d.as_ref()?
                    .matched(&DeviceSettings::load())
                    .board
                    .map(|b| b.default_runtime())
            })
            .unwrap_or(Runtime::MicroPython);
        let fail = |s| failure(s, d.as_ref(), r);
        let port = d.as_ref().map(|d| d.port.path.as_str()).unwrap_or("");
        let watch = j.clone();
        let timeout = if until_stopped(c, op, p) {
            Duration::MAX
        } else {
            Duration::from_millis(p["timeout_ms"].as_u64().unwrap_or(30000).clamp(1, 300000))
        };
        let exec_start = Instant::now();
        let is_exec = op == "exec";
        let captured = std::cell::RefCell::new((String::new(), false));
        let result = crate::control::scope(
            move || {
                watch.check().map_err(|_| "cancelled".to_owned())?;
                if is_exec && exec_start.elapsed() >= timeout {
                    Err("timed out".into())
                } else {
                    Ok(())
                }
            },
            || match op {
                "identify" => {
                    let d = d.as_ref().unwrap();
                    self.update(d, |d| {
                        d.probe_state = "running";
                        d.report = None
                    })?;
                    let deliberate = p["deliberate"] == true;
                    let res = esp::probe(port, if deliberate { 7 } else { 2 }, &mut emit);
                    if res.is_ok() {
                        // Asking reset the board. Keep it until it has started,
                        // or a Run that follows at once finds nobody there.
                        std::thread::sleep(device::BOOT_TIME);
                    }
                    self.device(p, true)?;
                    self.update(d, |d| {
                        d.probe_time = Some(now());
                        match &res {
                            Ok(r) => {
                                d.report = Some(r.clone());
                                d.probe_state = "found";
                                d.message = None
                            }
                            Err(esp::ProbeError::NoAnswer(_)) => d.probe_state = "silent",
                            Err(e) => {
                                d.probe_state = "failed";
                                d.message = Some(e.message())
                            }
                        }
                    })?;
                    if let Err(e) = res {
                        if deliberate || !matches!(e, esp::ProbeError::NoAnswer(_)) {
                            return Err(fail(e.message()));
                        }
                    }
                    let mut v = self.snapshot(&self.device(p, true)?);
                    // This job still holds the board, but the caller reads the
                    // answer once it has let go.
                    v["lease"] = json!({"held":false,"holder":null});
                    self.bus.send(
                        "device.identified",
                        json!({"device_key":d.key,"generation":d.generation}),
                    );
                    Ok(json!({"device":v}))
                }
                "flash" => self.flash(j, c, p, d.as_ref().unwrap(), &preview, &mut emit),
                "tool_install" => {
                    toolchain::install(Tool::from_id(string(p, "tool")?).unwrap(), &mut emit)
                        .map_err(fail)?;
                    self.tools.lock().unwrap().take();
                    Ok(json!({"installed":p["tool"]}))
                }
                "exec" => {
                    if !r.is_interpreted() {
                        let mut e = err(
                            "unsupported_operation",
                            "This board is running a compiled program, not Python",
                        );
                        e["next"] =
                            json!("Build and upload the project, or flash MicroPython first");
                        return Err(e);
                    }
                    let mut tmp = tempfile::Builder::new()
                        .suffix(".py")
                        .tempfile()
                        .map_err(internal)?;
                    tmp.write_all(string(p, "code")?.as_bytes())
                        .map_err(internal)?;
                    let mut cmd = toolchain::command_for(Tool::Mpremote)
                        .ok_or_else(|| err("tool_missing", Tool::Mpremote.install_hint()))?;
                    cmd.args(["connect", port, "run"]).arg(tmp.path());
                    let limit =
                        p["output_limit"].as_u64().unwrap_or(32768).min(256 * 1024) as usize;
                    let mut run = || {
                        crate::control::as_program(|| {
                            device::run_streaming(&mut cmd, &mut |DeviceEvent::Progress(line)| {
                                j.progress(&line);
                                let (output, truncated) = &mut *captured.borrow_mut();
                                output.push_str(&line);
                                output.push('\n');
                                if output.len() > limit {
                                    *truncated = true;
                                    let mut i = output.len() - limit;
                                    while !output.is_char_boundary(i) {
                                        i += 1
                                    }
                                    output.drain(..i);
                                }
                            })
                        })
                    };
                    let mut outcome = run().map_err(fail)?;
                    if !outcome.status.success() && device::board_was_not_ready(&outcome.tail) {
                        j.progress("The board was still starting. Trying once more…");
                        *captured.borrow_mut() = Default::default();
                        std::thread::sleep(device::BOOT_TIME);
                        outcome = run().map_err(fail)?;
                    }
                    if !outcome.status.success() {
                        Err(fail(outcome.tail))
                    } else {
                        let (output, truncated) = &*captured.borrow();
                        Ok(json!({"output":output,"truncated":truncated}))
                    }
                }
                "device_fs" => {
                    let path = remote(p)?;
                    let fail = |e: String| file_failure(&e, &path).unwrap_or_else(|| fail(e));
                    let drive = self.drive(d.as_ref().unwrap());
                    if let Some(mount) = &drive.mount_path {
                        // CircuitPython lets the computer write or the board
                        // write, never both. With the drive mounted it is us.
                        let _volume =
                            self.lease(LeaseKey::Volume(mount.clone()), c, "device_fs", Some(j))?;
                        return drive_fs(&drive, &path, p).map_err(|e| match e {
                            DriveError::Request(e) => e,
                            DriveError::Io(e) => fail(e),
                        });
                    }
                    match string(p, "action")? {
                        "list" => Ok(entries(&device::device_fs_ls(port, &path).map_err(fail)?)),
                        "read" => {
                            Ok(json!({"content":device::device_fs_cat(port,&path).map_err(fail)?}))
                        }
                        "write" => {
                            let content = file_content(p)?;
                            let mut tmp = tempfile::NamedTempFile::new().map_err(internal)?;
                            tmp.write_all(content.as_bytes()).map_err(internal)?;
                            let mut put = device::device_fs_put(port, tmp.path(), &path);
                            if put
                                .as_ref()
                                .is_err_and(|e| file_failure(e, &path).is_some())
                            {
                                // The folder is missing. Make it, as upload does.
                                for (i, _) in path.match_indices('/').filter(|(i, _)| *i > 1) {
                                    device::device_fs_mkdir(port, &path[..i]);
                                }
                                put = device::device_fs_put(port, tmp.path(), &path);
                            }
                            put.map_err(fail)?;
                            Ok(json!({"bytes":content.len()}))
                        }
                        "remove" => {
                            if path == ":/" || path.ends_with('/') {
                                return Err(err(
                                    "unsupported_operation",
                                    "Directory removal is not supported",
                                ));
                            }
                            device::device_fs_rm(port, &path).map_err(fail)?;
                            Ok(json!({"removed":path}))
                        }
                        _ => Err(err("invalid_argument", "Unknown filesystem operation")),
                    }
                }
                "pull" => self.pull(j, c, p, d.as_ref().unwrap(), &fail),
                "build" | "upload" => self.project(j, c, p, d.as_ref(), op == "upload", &mut emit),
                _ => Err(internal("Unknown job")),
            },
        );
        if !is_exec {
            j.check()?;
            return result;
        }
        let cancelled = j.check().is_err();
        let timed_out = exec_start.elapsed() >= timeout;
        if result.is_err() && (cancelled || timed_out) {
            // Ending mpremote only stops the listening. The program itself runs
            // on until the board is reset.
            let reset = self
                .device(p, true)
                .map_err(|e| e["message"].as_str().unwrap_or("").to_owned())
                .and_then(|_| {
                    let start = Instant::now();
                    crate::control::scope(
                        move || {
                            if start.elapsed() > Duration::from_secs(5) {
                                Err("The board did not answer the reset".into())
                            } else {
                                Ok(())
                            }
                        },
                        || device::stop_code(port, &mut |_| {}),
                    )
                });
            let mut e = if cancelled {
                err("cancelled", "The program was stopped")
            } else {
                failure("Device execution timed out".into(), d.as_ref(), r)
            };
            e["details"]["board_reset"] = json!(reset.is_ok());
            if let Err(reason) = reset {
                e["message"] = json!(format!(
                    "The program may still be running: the board could not be reset. {reason}"
                ));
                e["next"] = json!("Press RESET on the board, or reconnect it");
            }
            return Err(with_output(e, &captured.borrow()));
        }
        result.map_err(|e| with_output(e, &captured.borrow()))
    }
    fn flash(
        &self,
        j: &Job,
        c: &Client,
        p: &Value,
        d: &Device,
        preview: &Value,
        emit: &mut dyn FnMut(DeviceEvent),
    ) -> Reply {
        let (mut req, current) = plan(d, p)?;
        if &current != preview {
            return Err(err(
                "confirmation_invalid",
                "Flash plan changed after preview",
            ));
        }
        let snapshot;
        let mut bytes = None;
        if let FirmwareSource::LocalFile(path) = &req.source {
            // A copy, so the file cannot change under the write, that keeps its
            // name for the log and for the bootloader drive.
            let name = path
                .file_name()
                .ok_or_else(|| err("invalid_argument", "Expected a firmware file"))?;
            snapshot = tempfile::tempdir().map_err(internal)?;
            let copy = snapshot.path().join(name);
            std::fs::copy(path, &copy).map_err(internal)?;
            let mut hash = Sha256::new();
            let mut file = std::fs::File::open(&copy).map_err(internal)?;
            std::io::copy(&mut file, &mut hash).map_err(internal)?;
            req.source = FirmwareSource::LocalFile(copy);
            if current["image"]["sha256"] != format!("sha256:{:x}", hash.finalize()) {
                return Err(err("confirmation_invalid", "Firmware image changed"));
            }
        }
        let runtime = match req.source {
            FirmwareSource::CircuitPython => Runtime::CircuitPython,
            FirmwareSource::MicroPython => Runtime::MicroPython,
            _ => req.board.default_runtime(),
        };
        // The board may already be waiting in its bootloader.
        let waiting = crate::hardware::is_bootloader(&d.port).then(|| PathBuf::from(&d.port.path));
        let ports_before: Vec<String> = crate::hardware::enumerate_ports()
            .unwrap_or_default()
            .into_iter()
            .map(|port| port.path)
            .collect();
        let mut asked = false;
        let mut volume_lease = None;
        let vol = if let FlashMethod::MassStorage { volume, marker } = req.board.flash {
            let end = Instant::now() + Duration::from_secs(60);
            loop {
                j.check()?;
                let v = match &waiting {
                    Some(mount) => vec![mount.clone()],
                    None => device::boot_volumes(volume, marker),
                };
                match v.as_slice() {
                    [] if Instant::now() < end => {
                        j.set("waiting_for_user",json!({"kind":"enter_bootloader","instruction":req.board.flash.preparation(),"expires_unix_ms":now()+end.saturating_duration_since(Instant::now()).as_millis() as u64,"waiting_for":marker}));
                        if !std::mem::replace(&mut asked, true)
                            && d.active.is_none_or(|r| r.is_interpreted())
                        {
                            device::enter_bootloader(&d.port.path);
                        }
                        std::thread::sleep(Duration::from_millis(250))
                    }
                    [] => return Err(err("timeout", "Bootloader volume did not appear")),
                    [mount] => {
                        volume_lease = Some(self.lease(
                            LeaseKey::Volume(mount.display().to_string()),
                            c,
                            "flash",
                            Some(j),
                        )?);
                        break Some((volume, marker, mount.clone()));
                    }
                    _ => {
                        return Err(err(
                            "ambiguous_volume",
                            "More than one bootloader volume is mounted",
                        ))
                    }
                }
            }
        } else {
            None
        };
        let _volume_lease = volume_lease;
        j.set("running", Value::Null);
        let start = Instant::now();
        let mut refused = None;
        let out = device::flash_guarded(
            req,
            emit,
            vol.as_ref().map(|(_, _, p)| p.as_path()),
            |image| {
                bytes = std::fs::metadata(image).ok().map(|m| m.len());
                let check = (|| {
                    if let Some((v, m, ref path)) = vol {
                        self.refresh()?;
                        if self.registry.lock().unwrap().generations.get(&d.key)
                            != Some(&d.generation)
                        {
                            return Err(err(
                                "device_changed",
                                "Device changed while awaiting its bootloader",
                            ));
                        }
                        let mounted = device::boot_volumes(v, m);
                        let same = match &waiting {
                            Some(_) => mounted.contains(path),
                            None => mounted == [path.clone()],
                        };
                        if !same {
                            return Err(err("ambiguous_volume", "Bootloader selection changed"));
                        }
                    } else {
                        let latest = self.device(p, true)?;
                        if plan(&latest, p)?.1 != current {
                            return Err(err(
                                "confirmation_invalid",
                                "Device or image changed before write",
                            ));
                        }
                    }
                    policy::authorize(c, "flash", &d.key, p, false)?;
                    j.protect()?;
                    if vol.is_some() {
                        j.phase("writing");
                    }
                    Ok(())
                })();
                check.map_err(|e| {
                    refused = Some(e);
                    "Write refused".into()
                })
            },
        );
        if let Some(e) = refused {
            return Err(e);
        }
        if !out.success {
            if let Some(e) = vol
                .as_ref()
                .and_then(|(_, _, mount)| copy_interrupted(mount))
            {
                return Err(e);
            }
            return Err(failure(out.message(), Some(d), runtime));
        }
        let elapsed = start.elapsed().as_millis() as u64;
        // A board flashed from its bootloader comes back as a port nobody has
        // seen yet.
        let port = match &waiting {
            Some(_) => {
                device::wait_for_new_port(&ports_before).unwrap_or_else(|| "its serial port".into())
            }
            None => d.port.path.clone(),
        };
        let settle = device::settle_report(&port, runtime, emit);
        // A board that re-enumerated is a new generation and starts unknown, so
        // this only updates one that kept its port throughout.
        let running = settle.running_firmware.clone();
        let _ = self.update(d, |d| {
            d.active = running.as_deref().and_then(firmware_runtime);
            d.running = running;
            d.checked = Some(now());
        });
        Ok(json!({"write":{"ok":true,"duration_ms":elapsed,"bytes":bytes},"settle":settle}))
    }
    /// Save the board's code to its folder, or bring that folder up to date.
    fn pull(
        &self,
        j: &Job,
        c: &Client,
        p: &Value,
        d: &Device,
        fail: &dyn Fn(String) -> Value,
    ) -> Reply {
        let drive = self.drive(d);
        let _volume = match &drive.mount_path {
            Some(mount) => Some(self.lease(LeaseKey::Volume(mount.clone()), c, "pull", Some(j))?),
            None => None,
        };
        /// The board's program was stopped to read it, so start it again
        /// however this ends.
        struct Resume<'a>(Option<&'a str>);
        impl Drop for Resume<'_> {
            fn drop(&mut self) {
                if let Some(port) = self.0 {
                    let _ = device::resume_program(port);
                }
            }
        }
        let port = d.port.path.as_str();
        let _resume = Resume((!drive.present).then_some(port));
        j.progress("Reading the board's file list…");
        let listing = if drive.present {
            sync::list_drive(&drive)
        } else {
            sync::list_serial(port)
        }
        .map_err(fail)?;
        if !sync::has_code(&listing.files) {
            return Ok(json!({"status":"empty","skipped":listing.skipped}));
        }

        // A board on a bridge without a serial number is still known by its
        // chip's address, once it has been asked.
        let mut identity: Vec<String> = vec![];
        if d.key.starts_with("usb:") {
            identity.push(d.key.clone());
        }
        if let Some(mac) = d.report.as_ref().and_then(|r| r.mac.as_deref()) {
            identity.push(format!("mac:{mac}"));
        }
        let links = sync::links();
        let link = sync::find(&links, &identity, &listing.files);
        let own = link.filter(|link| link.board.iter().any(|id| identity.contains(id)));
        // Another board's folder with the same code starts from that code.
        let base = own
            .map(|link| link.base.clone())
            .unwrap_or_else(|| link.map(|_| listing.files.clone()).unwrap_or_default());
        let known = link.is_some();
        let folder = match link {
            Some(link) => link.folder.clone(),
            None => {
                let parent = p["into"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(sync::default_parent);
                let name = d.matched(&DeviceSettings::load()).board.map(|b| b.name);
                sync::create_folder(&parent, name.unwrap_or("board"), &listing.files)
                    .map_err(internal)?
            }
        };
        if known {
            // Unsaved edits count as edits.
            desktop::flush(&folder)?;
        }
        let changes = sync::compare(&base, &listing.files, |path| {
            sync::local_checksum(&folder, path)
        });
        let copied = changes.pull.iter().try_for_each(|path| {
            j.check()?;
            j.progress(&format!("Reading {path}"));
            let bytes = if drive.present {
                device::drive_fs_read(&drive, path)
            } else {
                device::device_fs_read(port, &format!(":/{path}"))
            }
            .map_err(fail)?;
            if sync::checksum(&bytes) != listing.files[path] {
                return Err(internal(format!("{path} changed while it was being read")));
            }
            sync::write(&folder, path, &bytes).map_err(internal)
        });
        if let Err(e) = copied {
            if !known {
                // Made a moment ago, and holding only part of the code.
                let _ = std::fs::remove_dir_all(&folder);
            }
            return Err(e);
        }
        sync::remember(sync::Link {
            board: identity,
            folder: folder.clone(),
            base: sync::next_base(&base, &listing.files, &changes),
        })
        .map_err(internal)?;
        let status = match (known, &changes) {
            (false, _) => "new",
            (_, c) if !c.conflicts.is_empty() => "conflicts",
            (_, c) if !c.pull.is_empty() => "updated",
            _ => "same",
        };
        Ok(
            json!({"status":status,"folder":folder,"files":listing.files.len(),"fingerprint":sync::fingerprint(&listing.files),"changes":changes,"skipped":listing.skipped}),
        )
    }
    fn project(
        &self,
        j: &Job,
        c: &Client,
        p: &Value,
        d: Option<&Device>,
        upload: bool,
        emit: &mut dyn FnMut(DeviceEvent),
    ) -> Reply {
        let dir = scoped(c, p)?;
        let unsaved = desktop::flush(&dir)?;
        let kind = project::detect_project_kind(&dir);
        let r = runtime(p)?
            .or(kind.runtime())
            .or(d.and_then(|d| d.active))
            .ok_or_else(|| {
                precondition(
                    "runtime_unknown",
                    "Nothing in this project says which runtime it is for",
                    "Name the runtime, or add an entry file such as main.py",
                )
            })?;
        let s = DeviceSettings::load();
        let board = d
            .and_then(|d| d.matched(&s).board)
            .or_else(|| p["board_id"].as_str().and_then(boards::board_by_id));
        let port = d.map(|d| d.port.path.as_str()).unwrap_or("");
        let fail = |e| {
            let mut e = failure(e, d, r);
            if e["details"]["failure"]["kind"] == "wrong_chip" {
                // The project chose the chip, not the board picker.
                let next = if kind == project::ProjectKind::EspIdf {
                    "Set the project's target to this chip, then build again"
                } else {
                    "Set `board` in platformio.ini to one with this chip, then upload again"
                };
                e["next"] = json!(next);
                e["details"]["failure"]["next"] = json!(next);
                e["details"]["failure"]["steps"] = json!([]);
            }
            e
        };
        if !upload && r.is_interpreted() {
            return Ok(json!({"not_applicable":true,"unsaved_buffers":unsaved}));
        }
        // One board, one environment: without this PlatformIO builds, and then
        // uploads, every environment in the file.
        let environments = device::platformio_environments(&dir);
        let environment = environments.first().map(String::as_str);
        match r {
            Runtime::Arduino => {
                let fqbn = board
                    .and_then(|b| s.fqbn_overrides.get(b.id).map(String::as_str).or(b.fqbn))
                    .ok_or_else(|| {
                        precondition(
                            "fqbn_missing",
                            match board {
                                Some(b) => format!("{} has no Arduino board name (FQBN)", b.name),
                                None => "Building a sketch needs a board".into(),
                            },
                            "Name the board, or set its Arduino board name in Anode's board panel",
                        )
                    })?;
                if upload {
                    device::arduino_upload(port, &dir, fqbn, emit)
                } else {
                    device::arduino_compile(&dir, fqbn, emit)
                }
                .map_err(fail)?
            }
            Runtime::Native => if kind == project::ProjectKind::EspIdf {
                let target = board.and_then(|b| b.idf_target()).ok_or_else(|| {
                    precondition(
                        "idf_target_missing",
                        "ESP-IDF only builds for Espressif chips",
                        "Name an Espressif board, or build with PlatformIO",
                    )
                })?;
                if upload {
                    device::idf_flash(&dir, target, port, emit)
                } else {
                    device::idf_build(&dir, target, emit)
                }
            } else if upload {
                device::platformio_upload(&dir, environment, port, emit)
            } else {
                device::platformio_build(&dir, environment, emit)
            }
            .map_err(fail)?,
            _ => {
                let drive = d.map(|d| self.drive(d)).unwrap_or_default();
                let _volume = if r == Runtime::CircuitPython {
                    Some(self.lease(
                        LeaseKey::Volume(drive.mount_path.clone().ok_or_else(no_circuitpy)?),
                        c,
                        "upload",
                        Some(j),
                    )?)
                } else {
                    None
                };
                let mut files: Vec<_> = project::load_project(&dir)
                    .map_err(internal)?
                    .into_iter()
                    .filter(|f| {
                        f.language.is_device_source()
                            && p["files"]
                                .as_array()
                                .is_none_or(|names| names.iter().any(|v| v == &f.relative))
                    })
                    .collect();
                if files.is_empty() {
                    return Err(precondition(
                        "no_device_source",
                        "This project has no Python files to upload",
                        "Add a main.py, or choose the project's own runtime",
                    ));
                }
                if r == Runtime::CircuitPython {
                    // The board restarts on every write. With its entry file
                    // last, it never runs new code against old modules.
                    files.sort_by_key(|f| matches!(f.relative.as_str(), "code.py" | "main.py"));
                }
                let mut made = std::collections::BTreeSet::new();
                for f in &files {
                    j.check()?;
                    if !f.path.canonicalize().map_err(internal)?.starts_with(&dir) {
                        return Err(err("path_escape", "Source outside the project"));
                    }
                    if r == Runtime::CircuitPython {
                        device::circuitpython_deploy(&drive, &f.relative, &f.content)
                            .map_err(fail)?;
                        emit(DeviceEvent::Progress(format!(
                            "[OK] Uploaded {}",
                            f.relative
                        )));
                    } else {
                        // `fs cp` does not create the directory it copies into.
                        for (i, _) in f.relative.match_indices('/') {
                            if made.insert(f.relative[..i].to_owned()) {
                                device::device_fs_mkdir(port, &f.relative[..i]);
                            }
                        }
                        device::upload_code(port, &f.relative, &f.content, emit).map_err(fail)?;
                    }
                }
            }
        }
        if let (true, Some(d)) = (upload, d) {
            // This replaced whatever was running, so what was known is stale.
            let _ = self.update(d, |d| {
                if d.active != Some(r) {
                    d.active = Some(r);
                    d.running = None;
                    d.checked = Some(now());
                }
            });
        }
        Ok(json!({"runtime":r,"project":dir,"unsaved_buffers":unsaved}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_interrupted_only_when_its_drive_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("RPI-RP2");
        std::fs::create_dir(&mount).unwrap();
        assert!(copy_interrupted(&mount).is_none(), "a full drive, perhaps");
        std::fs::remove_dir(&mount).unwrap();
        let e = copy_interrupted(&mount).unwrap();
        assert_eq!(e["code"], "device_changed");
        assert!(e["message"].as_str().unwrap().contains("disconnected"));
    }
}
