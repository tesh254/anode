//! Desktop adapter for the same host protocol used by the CLI and MCP.
use crate::{
    boards::PortIdentity,
    device::{DeviceEvent, FirmwareSource},
    workspace_state::{ChipProbe, LogKind, Workspace},
};
use anode_core::{
    service::{desktop, Reply},
    transport::{self, Connection},
};
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{
        mpsc::{Receiver, Sender},
        Mutex, OnceLock,
    },
};
static UI: OnceLock<Mutex<Receiver<desktop::Request>>> = OnceLock::new();
pub fn start() {
    UI.get_or_init(|| Mutex::new(desktop::register()));
    // Another host may already own the boards. One started on demand yields to
    // the window; `anode serve` does not, so stay its client until it exits.
    std::thread::spawn(|| loop {
        match transport::serve(&transport::socket(), 0, "gui") {
            Err(e) if e["code"] == "host_already_running" => {
                if let Ok(mut c) = connect(None) {
                    let _ = c.call("host.yield", &json!({}));
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => {
                eprintln!("Anode hardware host: {e}");
                break;
            }
            Ok(_) => break,
        }
    });
}
pub fn enabled() -> bool {
    UI.get().is_some()
}
pub fn connect(root: Option<&Path>) -> Result<Connection, String> {
    let root = root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    Connection::connect(&transport::socket(), "gui", &root, false).map_err(message)
}
pub fn message(e: Value) -> String {
    [e["message"].as_str(), e["next"].as_str()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
}
pub fn source(s: &FirmwareSource) -> Value {
    match s {
        FirmwareSource::LocalFile(path) => json!({"kind":"local_image","path":path}),
        FirmwareSource::MicroPython => json!({"kind":"micropython"}),
        FirmwareSource::CircuitPython => json!({"kind":"circuitpython"}),
    }
}
pub fn run(
    root: Option<&Path>,
    m: &str,
    mut p: Value,
    emit: &mut dyn FnMut(DeviceEvent),
) -> Result<Value, String> {
    let mut c = connect(root)?;
    let mut v = c.call(m, &p).map_err(message)?;
    if v["confirmation"]["token"].is_string() {
        p["confirmation"] = v["confirmation"]["token"].clone();
        v = c.call(m, &p).map_err(message)?;
    }
    let mut cursor = 0;
    while let Some(id) = v["job_id"].as_str().map(str::to_owned) {
        let out = c
            .call("jobs.output", &json!({"job_id":id,"cursor":cursor}))
            .map_err(message)?;
        for e in out["events"].as_array().into_iter().flatten() {
            if let Some(s) = e["line"].as_str() {
                emit(DeviceEvent::Progress(s.into()));
            }
        }
        cursor = out["cursor"].as_u64().unwrap_or(cursor);
        match v["state"].as_str() {
            Some("succeeded") => return Ok(v["result"].clone()),
            // Someone pressed Stop. That is how a program is meant to end.
            Some("cancelled")
                if m == "device.exec" && v["error"]["details"]["board_reset"] == true =>
            {
                emit(DeviceEvent::Progress("[OK] Program stopped".into()));
                return Ok(Value::Null);
            }
            Some("failed" | "cancelled") => return Err(message(v["error"].clone())),
            _ => {
                v = c
                    .call("jobs.get", &json!({"job_id":id,"wait_ms":200}))
                    .map_err(message)?
            }
        }
    }
    Ok(v)
}
pub fn snapshot() -> Result<(Value, String), String> {
    let mut c = connect(None)?;
    let host = c
        .call("hello", &json!({"protocol_version":1}))
        .map_err(message)?;
    Ok((
        c.call("devices.list", &json!({"include_all":true}))
            .map_err(message)?,
        host["host"]["surface"].as_str().unwrap_or("cli").into(),
    ))
}
impl Workspace {
    pub(crate) fn target(&self, port: &PortIdentity) -> Value {
        let key = crate::hardware::device_key(port);
        json!({"device_key":key,"generation":self.hardware_generations.get(&key)})
    }
    pub(crate) fn apply_host(&mut self, v: Value, host: String, cx: &mut gpui_kit::Context<Self>) {
        let mut ports = vec![];
        let mut drive = Default::default();
        let mut drives = std::collections::HashMap::new();
        let mut generations = std::collections::HashMap::new();
        let mut runtimes = std::collections::HashMap::new();
        let mut probes = std::collections::HashMap::new();
        for d in v["devices"].as_array().into_iter().flatten() {
            let usb = &d["usb"];
            let field = |k: &str| usb[k].as_str().map(str::to_owned);
            let key = d["device_key"].as_str().unwrap_or_default().to_owned();
            if let Some(runtime) = d["runtime"]["active"]
                .as_str()
                .and_then(crate::boards::Runtime::from_id)
            {
                runtimes.insert(key.clone(), runtime);
            }
            generations.insert(key.clone(), d["generation"].as_u64().unwrap_or(0));
            ports.push(PortIdentity {
                path: d["port_path"].as_str().unwrap_or_default().into(),
                vendor_id: field("vendor_id"),
                product_id: field("product_id"),
                manufacturer: field("manufacturer"),
                serial_number: field("serial_number"),
            });
            if d["runtime"]["circuitpython_drive"]["present"] == true {
                drive = serde_json::from_value::<crate::profiles::CircuitPythonDrive>(
                    d["runtime"]["circuitpython_drive"].clone(),
                )
                .unwrap_or_default();
                drives.insert(key.clone(), drive.clone());
            }
            if let Some(probe) = match d["chip"]["state"].as_str() {
                Some("found") => serde_json::from_value(d["chip"].clone())
                    .ok()
                    .map(ChipProbe::Found),
                Some("running") => Some(ChipProbe::Running),
                Some("silent") => Some(ChipProbe::Silent),
                Some("failed") => Some(ChipProbe::Failed(
                    d["chip"]["message"].as_str().unwrap_or("").into(),
                )),
                _ => None,
            } {
                probes.insert(key, probe);
            }
        }
        let changed = self.hardware_host != host
            || self.chip_probes != probes
            || self.device_drives != drives
            || self.hardware_generations != generations;
        self.hardware_host = host;
        self.chip_probes = probes;
        self.device_drives = drives;
        self.hardware_generations = generations;
        self.device_runtimes = runtimes;
        self.settings.device = anode_core::settings::DeviceSettings::load();
        if self.apply_port_snapshot(ports, drive, cx) || changed {
            if changed {
                if let Some(port) = self.selected_port_identity() {
                    self.rebuild_profiles_for(&port);
                }
            }
            cx.notify();
        }
        self.check_board_code(cx);
    }
    pub(crate) fn host_requests(
        &mut self,
        window: &mut gpui_kit::Window,
        cx: &mut gpui_kit::Context<Self>,
    ) {
        let Some(rx) = UI.get() else { return };
        let request = rx.lock().unwrap().try_recv();
        match request {
            Ok(desktop::Request::Flush { root, reply }) => {
                let mut dirty = vec![];
                if self
                    .project_path
                    .as_ref()
                    .and_then(|p| p.canonicalize().ok())
                    == Some(root)
                {
                    self.save_all_files();
                    dirty = self
                        .open_tabs
                        .iter()
                        .filter(|t| t.is_dirty)
                        .map(|t| t.path.display().to_string())
                        .collect();
                }
                let _ = reply.send(dirty);
            }
            Ok(desktop::Request::Approve {
                operation,
                device,
                details,
                can_remember,
                reply,
            }) => {
                let name = self
                    .ports
                    .iter()
                    .find(|port| crate::hardware::device_key(port) == device)
                    .and_then(|port| self.board_for_port(port).board)
                    .map(|board| format!("{} ({device})", board.name))
                    .unwrap_or(device);
                let (action, mut detail) = approval(&operation, &details);
                let mut choices = vec!["Cancel", "Allow once"];
                if can_remember {
                    choices.push("Allow always");
                    let place = if operation == "build" {
                        "in this project"
                    } else {
                        "on this board"
                    };
                    detail.push_str(&format!(
                        "\n\nAllow always lets agents {action} {place} without asking, until you revoke it in Settings → Agent."
                    ));
                }
                let rx = window.prompt(
                    gpui_kit::PromptLevel::Warning,
                    &if name.is_empty() {
                        format!("Allow an agent to {action}?")
                    } else {
                        format!("Allow an agent to {action} on {name}?")
                    },
                    Some(&detail),
                    &choices,
                    cx,
                );
                request_attention();
                cx.spawn(async move |_, _| {
                    let _ = reply.send(match rx.await {
                        Ok(1) => desktop::Decision::Once,
                        Ok(2) => desktop::Decision::Always,
                        _ => desktop::Decision::Deny,
                    });
                })
                .detach();
            }
            _ => (),
        }
    }
    pub(crate) fn poll_host(&mut self, cx: &mut gpui_kit::Context<Self>) {
        use gpui_kit::AppContext as _;
        cx.spawn(async move |this, cx| {
            let snap = cx.background_spawn(async { snapshot() }).await;
            _ = this.update(cx, |this, cx| match snap {
                Ok((v, h)) => this.apply_host(v, h, cx),
                Err(e) => this.add_log(LogKind::Error, e),
            });
        })
        .detach();
    }
}
/// An approval that nobody sees times out. Bounce the Dock icon when Anode is in
/// the background; coming forward by itself would take the user's typing.
fn request_attention() {
    #[cfg(target_os = "macos")]
    if let Some(main) = objc2::MainThreadMarker::new() {
        use objc2_app_kit::{NSApplication, NSRequestUserAttentionType};
        let app = NSApplication::sharedApplication(main);
        if !app.isActive() {
            app.requestUserAttention(NSRequestUserAttentionType::CriticalRequest);
        }
    }
}
/// Name an action as the policy file stores it, such as `device_fs.read`.
pub(crate) fn action_label(stored: &str) -> String {
    let (operation, action) = stored.split_once('.').unwrap_or((stored, ""));
    approval(operation, &json!({"action":action})).0.into()
}
/// Say what an approval covers in the user's terms: the action, then exactly
/// what will be written, run or removed.
fn approval(operation: &str, details: &Value) -> (&'static str, String) {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let lines =
        |v: &Value| -> Vec<String> { v.as_array().into_iter().flatten().map(text).collect() };
    let project = || {
        std::path::PathBuf::from(text(&details["root"]))
            .join(details["project"].as_str().unwrap_or(""))
            .display()
            .to_string()
    };
    match operation {
        "flash" => {
            let mut body = vec![format!("Image: {}", text(&details["image"]["label"]))];
            body.extend(
                details["image"]["path"]
                    .as_str()
                    .map(|p| format!("File: {p}")),
            );
            for part in [
                &details["plan"]["detail"],
                &details["effects"],
                &details["warnings"],
            ] {
                body.extend(lines(part));
            }
            ("flash firmware", body.join("\n"))
        }
        "exec" => (
            "run code",
            format!(
                "Code can move anything wired to the board.\n\n{}",
                text(&details["code"])
            ),
        ),
        "repl" => (
            "open the REPL",
            "The agent can run any code on the board until the session closes.".into(),
        ),
        "device_fs" => {
            let path = text(&details["path"]);
            match details["action"].as_str() {
                Some("remove") => (
                    "remove a file",
                    format!("{path} is deleted from the board."),
                ),
                Some("write") => (
                    "write a file",
                    format!("{path} is replaced with:\n\n{}", text(&details["content"])),
                ),
                Some("read") => ("read a file", path),
                _ => ("list files", path),
            }
        }
        "upload" => (
            "upload a project",
            format!(
                "Project: {}\nFiles with the same names on the board are replaced.",
                project()
            ),
        ),
        "build" => (
            "build a project",
            format!(
                "Project: {}\nIts build scripts run on this computer.",
                project()
            ),
        ),
        "identify" => (
            "identify the chip",
            "This resets the board and stops the program it is running.".into(),
        ),
        "check_runtime" => (
            "check what is running",
            "This interrupts the program on the board.".into(),
        ),
        "stop" => ("stop the program", "The board is reset.".into()),
        "tool_install" => ("install a tool", text(&details["tool"])),
        _ => (
            "use the hardware",
            format!(
                "{operation}\n{}",
                serde_json::to_string_pretty(details).unwrap_or_default()
            ),
        ),
    }
}
pub struct RemoteRepl(Sender<Vec<u8>>);
impl RemoteRepl {
    pub fn send(&self, b: &[u8]) {
        let _ = self.0.send(b.to_vec());
    }
    pub fn open(p: &Value) -> Result<(Self, Receiver<crate::repl::ReplEvent>), String> {
        let mut c = connect(None)?;
        let session = c.call("repl.open", p).map_err(message)?;
        let id = session["session_id"].clone();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let (out, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = (|| -> Reply {
                let mut cursor = 0;
                loop {
                    match rx.try_recv() {
                        Ok(b) => {
                            c.call(
                                "repl.send",
                                &json!({"session_id":id,"data":String::from_utf8_lossy(&b)}),
                            )?;
                        }
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
                        _ => (),
                    }
                    let v = c.call(
                        "repl.read",
                        &json!({"session_id":id,"cursor":cursor,"wait_ms":50}),
                    )?;
                    cursor = v["cursor"].as_u64().unwrap_or(0);
                    if let Some(s) = v["data"].as_str().filter(|s| !s.is_empty()) {
                        if out.send(crate::repl::ReplEvent::Data(s.into())).is_err() {
                            break;
                        }
                    }
                    if v["state"] != "open" {
                        break;
                    }
                }
                c.call("repl.close", &json!({"session_id":id}))
            })();
            if let Err(e) = result {
                let _ = out.send(crate::repl::ReplEvent::Error(message(e)));
            }
            let _ = out.send(crate::repl::ReplEvent::Disconnected);
        });
        Ok((Self(tx), events))
    }
}
/// Capture the host token before opening a confirmation dialog. A user can
/// leave that dialog open while a board detaches or a local image changes.
pub(crate) fn preview(
    mut target: Value,
    req: &crate::device::FlashRequest,
) -> Result<(Value, Vec<String>), String> {
    target["source"] = source(&req.source);
    let v = connect(None)?
        .call("firmware.preview", &target)
        .map_err(message)?;
    if v["device"]["board_id"] != req.board.id {
        return Err("Board identity changed; refresh and review the plan again".into());
    }
    let mut lines = vec![format!(
        "Image: {}",
        v["image"]["label"].as_str().unwrap_or("local image")
    )];
    for field in [&v["plan"]["detail"], &v["effects"]] {
        lines.extend(
            field
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned)),
        );
    }
    target["confirmation"] = v["confirmation"]["token"].clone();
    Ok((target, lines))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_approval_shows_what_will_be_run_or_written() {
        let (action, body) = approval("exec", &json!({"code":"motor.on()"}));
        assert_eq!(action, "run code");
        assert!(body.contains("motor.on()"));
        let (_, body) = approval("build", &json!({"root":"/work","project":"blink"}));
        assert!(body.contains("/work/blink"), "{body}");
        let (_, body) = approval(
            "flash",
            &json!({"image":{"label":"ESP32_GENERIC_S3","path":"/tmp/a.bin"},
                "plan":{"detail":["Write: erase, then 0x0"]},"effects":["Erases the entire flash"],"warnings":[]}),
        );
        for part in ["ESP32_GENERIC_S3", "/tmp/a.bin", "0x0", "Erases"] {
            assert!(body.contains(part), "{body}");
        }
    }
}
