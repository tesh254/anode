//! Shared hardware state owned by the elected host. No windowing dependencies.
pub mod desktop;
mod discovery;
mod jobs;
mod operations;
pub mod policy;
mod sessions;
use crate::{
    boards::{self, PortIdentity, Runtime},
    device, hardware,
    leases::{now, LeaseError, LeaseHolder, LeaseKey, LeaseRegistry},
    profiles,
    settings::DeviceSettings,
};
use discovery::Device;
use jobs::{Job, Jobs};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    path::PathBuf,
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    time::Duration,
};
pub type Reply = Result<Value, Value>;
pub fn err(code: &str, msg: impl ToString) -> Value {
    let next = match code {
        "device_changed" => Some("List devices again and use the current generation"),
        "confirmation_invalid" => Some("Request a new preview and use its token"),
        "host_unavailable" => Some("Start one with: anode serve"),
        _ => None,
    };
    json!({"code":code,"message":msg.to_string(),"retryable":matches!(code,"port_busy"|"timeout"|"host_unavailable"),"next":next,"details":{}})
}
pub fn internal(e: impl ToString) -> Value {
    err("internal", e)
}
/// True for a job that has not reached a terminal state.
pub fn pending(v: &Value) -> bool {
    matches!(
        v["state"].as_str(),
        Some(
            "queued"
                | "running"
                | "waiting_for_user"
                | "waiting_for_lease"
                | "blocked_on_confirmation"
        )
    )
}
pub fn envelope(r: Reply) -> Value {
    match r {
        Err(e) => json!({"status":"error","error":e}),
        Ok(v) => {
            let status = if v.get("job_id").is_some() && pending(&v) {
                "running"
            } else {
                "ok"
            };
            json!({"status":status,"data":v,"warnings":[]})
        }
    }
}
pub(super) fn string<'a>(p: &'a Value, k: &str) -> Result<&'a str, Value> {
    p[k].as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err("invalid_argument", format!("Expected {k}")))
}
fn runtime(p: &Value) -> Result<Option<Runtime>, Value> {
    p["runtime"]
        .as_str()
        .map(|r| Runtime::from_id(r).ok_or_else(|| err("invalid_argument", "Unknown runtime")))
        .transpose()
}
/// `device::running_firmware` answers with a display name and a version.
fn firmware_runtime(label: &str) -> Option<Runtime> {
    Runtime::from_id(&label.split_whitespace().next()?.to_lowercase())
}
#[derive(Clone)]
pub struct Client {
    pub(crate) approved: bool,
    pub surface: String,
    pub root: PathBuf,
    pub id: String,
}
#[derive(Default)]
pub struct Bus {
    listeners: Mutex<Vec<SyncSender<Value>>>,
    log: Mutex<VecDeque<Value>>,
}
impl Bus {
    pub fn subscribe(&self) -> Receiver<Value> {
        let (s, r) = mpsc::sync_channel(256);
        self.listeners.lock().unwrap().push(s);
        r
    }
    fn send(&self, name: &str, data: Value) {
        let v = json!({"jsonrpc":"2.0","method":name,"params":data});
        {
            let mut log = self.log.lock().unwrap();
            if log.len() >= 128 {
                log.pop_front();
            }
            log.push_back(v.clone());
        }
        self.listeners.lock().unwrap().retain(|s| {
            !matches!(
                s.try_send(v.clone()),
                Err(mpsc::TrySendError::Disconnected(_))
            )
        });
    }
}
#[derive(Default)]
struct Registry {
    devices: BTreeMap<String, Device>,
    generations: HashMap<String, u64>,
    error: Option<String>,
}
pub struct HardwareService {
    registry: Mutex<Registry>,
    scan: Mutex<()>,
    pub bus: Arc<Bus>,
    jobs: Jobs,
    leases: LeaseRegistry,
    tools: Mutex<Option<(u64, Vec<Value>)>>,
    tokens: Mutex<HashMap<String, (u64, Value)>>,
    sessions: sessions::Sessions,
    since: u64,
    pub surface: String,
    /// The desktop asked to host. Only an auto-started host honours it.
    pub yielding: std::sync::atomic::AtomicBool,
}
impl HardwareService {
    pub fn new(surface: &str) -> Arc<Self> {
        Arc::new(Self {
            registry: Default::default(),
            scan: Default::default(),
            bus: Default::default(),
            jobs: Default::default(),
            leases: Default::default(),
            tools: Default::default(),
            tokens: Default::default(),
            sessions: Default::default(),
            since: now(),
            surface: surface.into(),
            yielding: Default::default(),
        })
    }
    pub fn refresh(&self) -> Result<(), Value> {
        let _scan = self.scan.lock().unwrap();
        let raw = match std::env::var("ANODE_FAKE_PORTS") {
            Ok(s) if std::env::var("ANODE_ALLOW_FAKE_HARDWARE").as_deref() == Ok("1") => {
                serde_json::from_str(&s).map_err(internal)?
            }
            _ => {
                let mut ports = hardware::enumerate_ports().map_err(internal)?;
                ports.extend(device::bootloader_boards());
                ports
            }
        };
        let ports = hardware::canonical_ports(raw.clone());
        let mut r = self.registry.lock().unwrap();
        let previous: Vec<_> = r.devices.values().map(|d| d.port.clone()).collect();
        if previous != ports {
            let settings = DeviceSettings::load();
            let mut history = settings.recent_boards;
            if hardware::remember_connections(
                &mut history,
                &previous,
                &ports,
                &settings.board_overrides,
                now(),
            ) {
                if let Some(path) = crate::settings::settings_path() {
                    crate::settings::update_json(&path, |v| v["recent_boards"] = json!(history))
                        .map_err(internal)?;
                }
            }
        }
        let mut old = std::mem::take(&mut r.devices);
        let now = now();
        let mut current = BTreeMap::new();
        for p in ports {
            let key = hardware::device_key(&p);
            let previous = old.remove(&key);
            let d = previous.filter(|d| d.port == p);
            let mut d = if let Some(d) = d {
                d
            } else {
                self.sessions.detach(&key);
                let g = r.generations.entry(key.clone()).or_insert(self.since);
                *g += 1;
                self.bus
                    .send("device.attached", json!({"device_key":key,"generation":*g}));
                Device {
                    port: p.clone(),
                    key: key.clone(),
                    generation: *g,
                    first: now,
                    last: now,
                    aliases: vec![],
                    report: None,
                    probe_state: "not_probed",
                    probe_time: None,
                    message: None,
                    active: None,
                    running: None,
                    checked: None,
                    circuitpython: None,
                }
            };
            d.last = now;
            d.aliases = raw
                .iter()
                .filter(|n| hardware::device_key(n) == key && n.path != p.path)
                .map(|n| n.path.clone())
                .collect();
            current.insert(key, d);
        }
        for (k, d) in old {
            self.bus.send(
                "device.detached",
                json!({"device_key":k,"generation":d.generation}),
            );
            self.sessions.detach(&k);
        }
        r.devices = current;
        r.error = None;
        let devices: Vec<_> = r.devices.values().cloned().collect();
        drop(r);
        for d in devices {
            let build = self.drive(&d).board_name;
            if build != d.circuitpython {
                let _ = self.update(&d, |d| d.circuitpython = build);
            }
        }
        Ok(())
    }
    pub fn tick(&self) {
        if let Err(e) = self.refresh() {
            self.registry.lock().unwrap().error = Some(e.to_string())
        }
        self.sessions.reap();
    }
    fn device(&self, p: &Value, required: bool) -> Result<Device, Value> {
        self.refresh()?;
        let key = string(p, "device_key")?;
        let r = self.registry.lock().unwrap();
        let d = r.devices.get(key).ok_or_else(|| {
            err(
                if p["generation"].is_u64() {
                    "device_changed"
                } else {
                    "no_such_device"
                },
                "Board is no longer attached",
            )
        })?;
        if required && !p["generation"].is_u64() {
            return Err(err("invalid_argument", "Device generation required"));
        }
        if !p["generation"].is_null() && p["generation"].as_u64() != Some(d.generation) {
            return Err(err(
                "device_changed",
                "Device generation changed. Inspect the board again.",
            ));
        }
        Ok(d.clone())
    }
    /// Refuse what only a running program can answer.
    fn needs_running(&self, d: &Device) -> Result<(), Value> {
        if !hardware::is_bootloader(&d.port) {
            return Ok(());
        }
        let mut e = err(
            "unsupported_operation",
            "This board is in its bootloader and is not running a program",
        );
        e["next"] = json!("Flash firmware to it, or reconnect it without holding the button");
        Err(e)
    }
    fn update(&self, d: &Device, f: impl FnOnce(&mut Device)) -> Result<(), Value> {
        let mut r = self.registry.lock().unwrap();
        let target = r
            .devices
            .get_mut(&d.key)
            .filter(|t| t.generation == d.generation)
            .ok_or_else(|| err("device_changed", "Device changed during operation"))?;
        f(target);
        Ok(())
    }
    fn tools(&self) -> Vec<Value> {
        let mut c = self.tools.lock().unwrap();
        if c.as_ref()
            .is_none_or(|(at, _)| now().saturating_sub(*at) > 60000)
        {
            *c = Some((now(), discovery::tool_reports()))
        }
        c.as_ref().unwrap().1.clone()
    }
    fn drive(&self, d: &Device) -> profiles::CircuitPythonDrive {
        if std::env::var_os("ANODE_FAKE_PORTS").is_some() {
            return Default::default();
        }
        let boards = self
            .registry
            .lock()
            .unwrap()
            .devices
            .values()
            .filter(|d| profiles::is_likely_hardware_port(&d.port))
            .filter(|d| !hardware::is_bootloader(&d.port))
            .count();
        let identities: Vec<&str> = [
            d.port.serial_number.as_deref(),
            d.report.as_ref().and_then(|r| r.mac.as_deref()),
        ]
        .into_iter()
        .flatten()
        .collect();
        device::drive_for_board(
            &device::circuitpython_drives(),
            &identities,
            boards == 1 && profiles::is_likely_hardware_port(&d.port),
        )
    }
    fn snapshot(&self, d: &Device) -> Value {
        d.snapshot(
            &DeviceSettings::load(),
            &self.leases,
            &self.drive(d),
            &self.tools(),
        )
    }
    fn lease(
        &self,
        k: LeaseKey,
        c: &Client,
        op: &str,
        job: Option<&Job>,
    ) -> Result<crate::leases::PortLease, Value> {
        let h = LeaseHolder::new(&c.surface, op, job.map(|j| j.id.clone()));
        let holder = json!(h);
        let lease = self.leases.take(&k, h).map_err(|e| {
            let mut v = err("port_busy", e.to_string());
            match e {
                LeaseError::Busy(h) => v["details"] = json!({"holder":h}),
                LeaseError::Io(e) => return internal(e),
            }
            v
        })?;
        self.bus.send(
            "lease.changed",
            json!({"key":k,"held":true,"holder":holder}),
        );
        let bus = self.bus.clone();
        Ok(lease.on_release(move || {
            bus.send("lease.changed", json!({"key":k,"held":false,"holder":null}))
        }))
    }
    pub fn active(&self) -> bool {
        self.jobs.active() || self.sessions.active()
    }
    pub fn disconnect(&self, id: &str) {
        self.sessions.disconnect(id);
        self.jobs.disconnect(id);
    }
    pub fn dispatch(self: &Arc<Self>, c: &Client, method: &str, p: &Value) -> Reply {
        if !p.is_object() && !p.is_null() {
            return Err(err("invalid_argument", "Expected an object for params"));
        }
        match method {
            "hello" => {
                if p["protocol_version"] != 1 {
                    return Err(err("protocol_mismatch", "Supported protocol versions: 1–1"));
                }
                Ok(
                    json!({"protocol_version":1,"app_version":env!("CARGO_PKG_VERSION"),"host":{"pid":std::process::id(),"surface":self.surface,"since_unix_ms":self.since},"capabilities":{"flash":true,"repl":true,"device_fs":true,"tool_install":true,"boot_volumes":!cfg!(windows),"live_buffers":desktop::available()}}),
                )
            }
            "host.yield" => {
                if c.surface != "gui" {
                    return Err(err("permission_denied", "Only the desktop can take over"));
                }
                self.yielding
                    .store(true, std::sync::atomic::Ordering::Release);
                Ok(json!({"ok":true}))
            }
            "policy.get" => policy::policy(),
            "catalog.query" => Ok(discovery::catalog(p)),
            "toolchain.status" => discovery::status(&self.tools(), p),
            "devices.list" => {
                self.refresh()?;
                let ds: Vec<_> = self
                    .registry
                    .lock()
                    .unwrap()
                    .devices
                    .values()
                    .filter(|d| {
                        p["include_all"] == true || profiles::is_likely_hardware_port(&d.port)
                    })
                    .cloned()
                    .collect();
                Ok(json!({"devices":ds.iter().map(|d|self.snapshot(d)).collect::<Vec<_>>() }))
            }
            "devices.get" => {
                let mut d = self.device(p, false)?;
                if p["check_runtime"] == true {
                    self.needs_running(&d)?;
                    desktop::authorize(c, "check_runtime", &d.key, p, false, p)?;
                    let _l =
                        self.lease(LeaseKey::Device(d.key.clone()), c, "check runtime", None)?;
                    d =
                        self.device(&json!({"device_key":d.key,"generation":d.generation}), true)?;
                    let running = device::running_firmware(&d.port.path);
                    self.update(&d, |d| {
                        // A compiled program answers nothing, so silence does
                        // not contradict the upload that put it there.
                        if running.is_some() || d.active.is_none_or(|r| r.is_interpreted()) {
                            d.active = running.as_deref().and_then(firmware_runtime);
                        }
                        d.running = running;
                        d.checked = Some(now());
                    })?;
                    d = self.device(p, false)?;
                }
                Ok(json!({"device":self.snapshot(&d)}))
            }
            "devices.set_board_override" => {
                if c.surface != "cli" && c.surface != "gui" {
                    return Err(err("permission_denied", "Only a person can pin a board"));
                }
                let d = self.device(p, true)?;
                if hardware::is_bootloader(&d.port) {
                    let mut e = err(
                        "unsupported_operation",
                        "A board in its bootloader has no lasting identity to pin",
                    );
                    e["next"] = json!("Name the model when flashing it instead: --board <id>");
                    return Err(e);
                }
                let id = string(p, "board_id")?;
                boards::board_by_id(id)
                    .ok_or_else(|| err("invalid_argument", "Unknown board id"))?;
                let _l = self.lease(LeaseKey::Device(d.key.clone()), c, "pin board", None)?;
                crate::settings::update_json(
                    &crate::settings::settings_path()
                        .ok_or_else(|| internal("No config directory"))?,
                    |s| s["board_overrides"][boards::port_key(&d.port)] = json!(id),
                )
                .map_err(internal)?;
                Ok(json!({"device":self.snapshot(&d)}))
            }
            "leases.list" => Ok(
                json!({"leases":self.leases.held().into_iter().map(|(key,h)|json!({"key":key,"holder":h,"age_ms":now().saturating_sub(h.since_unix_ms)})).collect::<Vec<_>>(),"caveat":"Programs such as screen or mpremote can hold a port without taking an Anode lease."}),
            ),
            "jobs.list" => Ok(json!({"jobs":self.jobs.list()})),
            "jobs.get" => Ok(self
                .jobs
                .get(string(p, "job_id")?)?
                .wait(p["wait_ms"].as_u64().unwrap_or(0))),
            "jobs.output" => Ok(self.jobs.get(string(p, "job_id")?)?.output(p)),
            "jobs.cancel" => self.jobs.get(string(p, "job_id")?)?.cancel(),
            "diagnose" => {
                let ctx = p.get("context").unwrap_or(p);
                let d = ctx["device_key"]
                    .as_str()
                    .and_then(|k| self.registry.lock().unwrap().devices.get(k).cloned());
                let r = runtime(ctx)?
                    .or_else(|| d.as_ref().and_then(|d| d.active))
                    .or_else(|| {
                        d.as_ref()?
                            .matched(&DeviceSettings::load())
                            .board
                            .map(|b| b.default_runtime())
                    })
                    .unwrap_or(Runtime::MicroPython);
                let text = if let Some(id) = p["job_id"].as_str() {
                    let j = self.jobs.get(id)?;
                    let v = j.view();
                    if !v["error"]["details"]["failure"].is_null() {
                        return Ok(json!({"failure":v["error"]["details"]["failure"]}));
                    }
                    format!(
                        "{}\n{}",
                        j.output(&json!({}))["events"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter_map(|e| e["line"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                        v["error"]["message"].as_str().unwrap_or("")
                    )
                } else {
                    string(p, "text")?.into()
                };
                Ok(
                    json!({"failure":crate::diagnosis::diagnose(&text,&crate::recovery::RecoveryContext{port:d.as_ref().map(|d|d.port.path.clone()).unwrap_or_default(),runtime:r,board:d.and_then(|d|d.matched(&DeviceSettings::load()).board)})}),
                )
            }
            "log.device" => {
                Ok(json!({"entries":desktop::entries(),"events":*self.bus.log.lock().unwrap()}))
            }
            m if m.starts_with("repl.") => self.repl(c, m, p),
            _ => self.operation(c, method, p),
        }
    }
}
