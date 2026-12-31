//! A stateless MCP adapter. Mutations and sessions belong to the hardware host.
use crate::{
    service::{self, err, Reply},
    transport::{self, Connection},
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
const TOOLS:&[(&str,&str,&str)]=&[
("anode_devices","List attached boards, their evidence and leases, or inspect one device.","device_key generation check_runtime include_all"),("anode_catalog","Search the board catalog by name, chip, vendor or runtime.","board_id query chip vendor runtime flash_method offset limit"),("anode_toolchain","Inspect installed tools. Installation requires policy approval and confirmation.","action tool board_id runtime confirmation wait_ms"),("anode_diagnose","Explain a failure. Use firmware_help only for an identified board.","job_id text device_key runtime"),("anode_job","List, inspect, read output, or cancel a job. Cancelling a run also resets the board. Writes in progress cannot be interrupted.","action job_id cursor limit wait_ms"),("anode_device_identify","Reset the chip into its bootloader and ask what silicon is present.","device_key generation deliberate wait_ms"),("anode_build","Build saved files in the current workspace.","project runtime device_key board_id generation wait_ms"),("anode_device_fs","List, read, write UTF-8, or remove one device file.","device_key generation action path content confirmation wait_ms"),("anode_upload","Upload saved project files to the selected device.","device_key generation project runtime confirmation wait_ms"),("anode_exec","Run Python on the device, or stop what is running and soft reset it. Code can move attached actuators.","device_key generation action code timeout_ms output_limit wait_ms"),("anode_repl","Open an exclusive REPL session. Send raw bytes including the trailing carriage return; read by cursor.","device_key generation action session_id data cursor limit_bytes wait_ms"),("anode_flash","Preview the image and erase effects; call again with the token to write. Relay bootloader instructions and report settle separately.","device_key generation source board_id confirmation wait_ms")];
const PROMPTS:&[(&str,&str)]=&[("identify-this-board","List devices and their evidence. Probe ambiguous bridges with permission. Report what is known and offer candidates for the user to pin."),("flash-micropython","Identify the board. Preview MicroPython and show the erase effects, image and plan. Obtain agreement, submit the token, poll the job, and report settle as well as write."),("why-wont-my-board-work","Check the toolchain and device lease. Other serial programs do not appear in leases. Diagnose the latest failed job and give its runtime-specific steps. Never guess a bootloader sequence.")];
/// Fields each tool cannot do without in every action it offers.
fn required(name: &str) -> &'static [&'static str] {
    match name {
        "anode_flash" => &["device_key", "generation", "source"],
        "anode_upload" => &["device_key", "generation"],
        "anode_device_fs" => &["device_key", "generation", "action", "path"],
        "anode_exec" | "anode_device_identify" => &["device_key"],
        "anode_repl" | "anode_job" => &["action"],
        _ => &[],
    }
}
fn actions(name: &str) -> &'static [&'static str] {
    match name {
        "anode_toolchain" => &["status", "install"],
        "anode_job" => &["list", "get", "output", "cancel"],
        "anode_device_fs" => &["list", "read", "write", "remove"],
        "anode_exec" => &["run", "stop"],
        "anode_repl" => &["open", "send", "read", "interrupt", "soft_reset", "close"],
        _ => &[],
    }
}
fn schema(name: &str, fields: &str) -> Value {
    let mut props = json!({});
    for k in fields.split_whitespace() {
        props[k] = match k {
            "source" => {
                json!({"type":"object","properties":{"kind":{"type":"string","enum":["micropython","circuitpython","local_image"]},"path":{"type":"string","description":"Absolute path, for local_image only"}},"required":["kind"],"additionalProperties":false})
            }
            "action" => json!({"type":"string","enum":actions(name)}),
            "deliberate" | "include_all" | "check_runtime" => json!({"type":"boolean"}),
            "wait_ms" => {
                json!({"type":"integer","minimum":0,"maximum":60000,"description":"How long to wait before returning a running job"})
            }
            "generation" | "timeout_ms" | "output_limit" | "offset" | "limit" | "cursor"
            | "limit_bytes" => json!({"type":"integer","minimum":0}),
            _ => json!({"type":"string"}),
        };
    }
    json!({"type":"object","properties":props,"required":required(name),"additionalProperties":false})
}
pub fn tools() -> Vec<Value> {
    TOOLS
        .iter()
        .map(|(n, d, f)| {
            let read_only = matches!(*n, "anode_devices" | "anode_catalog" | "anode_diagnose");
            let destructive = matches!(
                *n,
                "anode_flash" | "anode_upload" | "anode_device_fs" | "anode_exec" | "anode_repl"
            );
            json!({"name":n,"description":d,"inputSchema":schema(n,f),"annotations":{"readOnlyHint":read_only,"destructiveHint":destructive}})
        })
        .collect()
}
pub fn method(name: &str, p: &Value) -> Result<String, Value> {
    let (_, _, fields) = TOOLS
        .iter()
        .find(|(n, _, _)| *n == name)
        .ok_or_else(|| err("invalid_argument", "Unknown hardware tool"))?;
    if p.as_object()
        .is_none_or(|o| o.keys().any(|k| !fields.split_whitespace().any(|f| f == k)))
    {
        return Err(err("invalid_argument", "Unexpected tool argument"));
    }
    let a = p["action"].as_str();
    let m = match (name, a) {
        ("anode_devices", _) => {
            if p["device_key"].is_null() {
                "devices.list"
            } else {
                "devices.get"
            }
        }
        ("anode_catalog", _) => "catalog.query",
        ("anode_toolchain", None | Some("status")) => "toolchain.status",
        ("anode_toolchain", Some("install")) => "toolchain.install",
        ("anode_diagnose", _) => "diagnose",
        ("anode_device_identify", _) => "devices.identify",
        ("anode_build", _) => "project.build",
        ("anode_upload", _) => "project.upload",
        ("anode_device_fs", _) => "device.fs",
        ("anode_exec", None | Some("run")) => "device.exec",
        ("anode_exec", Some("stop")) => "device.stop",
        ("anode_flash", _) => {
            if p["confirmation"].is_null() {
                "firmware.preview"
            } else {
                "firmware.flash"
            }
        }
        ("anode_job", Some(a @ ("list" | "get" | "output" | "cancel"))) => {
            return Ok(format!("jobs.{a}"))
        }
        (
            "anode_repl",
            Some(a @ ("open" | "send" | "interrupt" | "soft_reset" | "read" | "close")),
        ) => return Ok(format!("repl.{a}")),
        _ => return Err(err("invalid_argument", "Invalid action")),
    };
    Ok(m.into())
}
/// Connections to the hardware host. A REPL session belongs to the connection
/// that opened it, so those calls share one; everything else borrows from a
/// pool, because an approval or a long poll must not hold up a cancel.
struct Host {
    path: PathBuf,
    root: PathBuf,
    client_id: String,
    repl: Mutex<Option<Connection>>,
    idle: Mutex<Vec<Connection>>,
}
impl Host {
    fn connect(&self, client_id: Option<&str>) -> Result<Connection, Value> {
        Connection::connect_as(&self.path, "mcp", &self.root, true, client_id)
    }
    /// A lost host is forgotten, so the next call finds or starts another. A
    /// lookup is simply asked again; anything that might have reached a board
    /// is reported, because repeating it could repeat a write.
    fn call(&self, m: &str, p: &Value) -> Reply {
        let r = self.call_once(m, p);
        let lookup = matches!(m, "devices.list" | "catalog.query" | "toolchain.status")
            || m == "devices.get" && p["check_runtime"] != true;
        if lookup && lost(&r) {
            return self.call_once(m, p);
        }
        r
    }
    fn call_once(&self, m: &str, p: &Value) -> Reply {
        if m.starts_with("repl.") {
            let mut slot = self.repl.lock().unwrap();
            let mut c = match slot.take() {
                Some(c) => c,
                None => self.connect(Some(&self.client_id))?,
            };
            let r = c.call(m, p);
            if !lost(&r) {
                *slot = Some(c);
            }
            return r;
        }
        let idle = self.idle.lock().unwrap().pop();
        let mut c = match idle {
            Some(c) => c,
            None => self.connect(None)?,
        };
        let r = c.call(m, p);
        if lost(&r) {
            // The others went with it.
            self.idle.lock().unwrap().clear();
        } else {
            self.idle.lock().unwrap().push(c);
        }
        r
    }
}
fn lost(r: &Reply) -> bool {
    matches!(r, Err(e) if e["code"] == "host_unavailable")
}
/// Tell the agent host when boards come and go. This never starts a hardware
/// host by itself; it waits for the first tool call to do that.
fn watch(h: Arc<Host>) {
    std::thread::spawn(move || loop {
        if let Ok(c) = Connection::connect(&h.path, "mcp", &h.root, false) {
            let _ = c.listen(|v| {
                if matches!(
                    v["method"].as_str(),
                    Some("device.attached" | "device.detached")
                ) {
                    send(json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"}));
                }
                true
            });
        }
        std::thread::sleep(Duration::from_secs(2));
    });
}
fn resources(h: &Host) -> Value {
    let mut rows: Vec<_> = ["catalog", "devices", "toolchain", "log/device"]
        .iter()
        .map(|n| json!({"uri":format!("anode://{n}"),"name":n,"mimeType":"application/json"}))
        .collect();
    let v = h.call("devices.list", &json!({})).unwrap_or_default();
    for d in v["devices"].as_array().into_iter().flatten() {
        let key = d["device_key"].as_str().unwrap_or_default();
        let name = d["identification"]["name"]
            .as_str()
            .unwrap_or("Unidentified board");
        rows.push(json!({"uri":format!("anode://device/{key}"),"name":name,"description":d["port_path"],"mimeType":"application/json"}));
    }
    json!({"resources":rows})
}
/// One tool call, start to finish, on its own thread.
fn call_tool(h: &Host, p: &Value, cancelled: &AtomicBool) -> Reply {
    let mut a = p.get("arguments").cloned().unwrap_or(json!({}));
    let m = method(p["name"].as_str().unwrap_or(""), &a)?;
    let wait = a["wait_ms"].as_u64().unwrap_or(0).min(60000);
    if m != "repl.read" {
        a["wait_ms"] = json!(0);
    }
    let mut v = h.call(&m, &a)?;
    let end = Instant::now() + Duration::from_millis(wait);
    let token = &p["_meta"]["progressToken"];
    while v["job_id"].is_string() && service::pending(&v) {
        if cancelled.load(Ordering::Acquire) {
            return h.call("jobs.cancel", &json!({"job_id":v["job_id"]}));
        }
        if !token.is_null() {
            send(
                json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":token,"progress":v["percent"].as_f64().unwrap_or(0.),"total":100,"message":v["phase"].as_str().or(v["state"].as_str())}}),
            );
        }
        let left = end.saturating_duration_since(Instant::now()).as_millis() as u64;
        if left == 0 {
            break;
        }
        v = h.call(
            "jobs.get",
            &json!({"job_id":v["job_id"],"wait_ms":left.min(200)}),
        )?;
    }
    Ok(v)
}
fn tool_result(r: Reply) -> Value {
    let e = service::envelope(r);
    json!({"content":[{"type":"text","text":e.to_string()}],"structuredContent":e,"isError":e["status"]=="error"})
}
fn resource(h: &Host, uri: &str) -> Reply {
    let (m, p) = match uri {
        "anode://catalog" => ("catalog.query", json!({"limit":10000})),
        "anode://devices" => ("devices.list", json!({})),
        "anode://log/device" => ("log.device", json!({})),
        "anode://toolchain" => ("toolchain.status", json!({})),
        v if v.starts_with("anode://catalog/") => ("catalog.query", json!({"board_id":&v[16..]})),
        v if v.starts_with("anode://device/") => ("devices.get", json!({"device_key":&v[15..]})),
        v if v.starts_with("anode://job/") && v.ends_with("/log") && v.len() > 16 => {
            ("jobs.output", json!({"job_id":&v[12..v.len()-4]}))
        }
        _ => return Err(err("invalid_argument", "Unknown resource URI")),
    };
    let mut v = h.call(m, &p)?;
    let (text, mime) = if m == "jobs.output" {
        let mut lines = vec![];
        loop {
            let events = v["events"].as_array().unwrap();
            if events.is_empty() {
                break;
            }
            lines.extend(
                events
                    .iter()
                    .filter_map(|e| e["line"].as_str().map(String::from)),
            );
            if lines.iter().map(String::len).sum::<usize>() > 450000 {
                lines.push("[output capped; use anode_job with a cursor]".into());
                break;
            }
            v = h.call(m, &json!({"job_id":p["job_id"],"cursor":v["cursor"]}))?;
        }
        (lines.join("\n"), "text/plain")
    } else {
        (v.to_string(), "application/json")
    };
    Ok(json!({"contents":[{"uri":uri,"mimeType":mime,"text":text}]}))
}
fn send(v: Value) {
    let _ = transport::write(&mut io::stdout().lock(), &v);
}
fn prompt(name: &Value) -> Reply {
    let (_, text) = PROMPTS
        .iter()
        .find(|(n, _)| name == n)
        .ok_or_else(|| err("invalid_argument", "Unknown prompt"))?;
    Ok(json!({"messages":[{"role":"user","content":{"type":"text","text":text}}]}))
}
pub fn serve(path: &Path) -> Reply {
    let h = Arc::new(Host {
        path: path.into(),
        root: std::env::current_dir().map_err(service::internal)?,
        client_id: uuid::Uuid::new_v4().to_string(),
        repl: Default::default(),
        idle: Default::default(),
    });
    let pending = Arc::new(Mutex::new(HashMap::<String, Arc<AtomicBool>>::new()));
    let mut watching = false;
    let mut r = BufReader::new(io::stdin().lock());
    let mut workers: Vec<std::thread::JoinHandle<()>> = vec![];
    while let Some(q) = transport::read(&mut r).map_err(service::internal)? {
        let id = q["id"].clone();
        let p = &q["params"];
        let m = q["method"].as_str().unwrap_or("");
        if m == "notifications/cancelled" {
            if let Some(t) = pending.lock().unwrap().get(&p["requestId"].to_string()) {
                t.store(true, Ordering::Release)
            }
            continue;
        }
        if m == "notifications/initialized" && !watching {
            watching = true;
            watch(h.clone());
        }
        if id.is_null() {
            continue;
        }
        let result = match m {
            "initialize" => Ok(
                json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{},"resources":{"listChanged":true},"prompts":{}},"serverInfo":{"name":"anode-hardware","version":env!("CARGO_PKG_VERSION")}}),
            ),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools":tools()})),
            "tools/call" => {
                let (h, pending, p) = (h.clone(), pending.clone(), p.clone());
                let cancelled = Arc::new(AtomicBool::new(false));
                pending
                    .lock()
                    .unwrap()
                    .insert(id.to_string(), cancelled.clone());
                workers.retain(|w| !w.is_finished());
                workers.push(std::thread::spawn(move || {
                    let r = call_tool(&h, &p, &cancelled);
                    send(json!({"id":id,"jsonrpc":"2.0","result":tool_result(r)}));
                    pending.lock().unwrap().remove(&id.to_string());
                }));
                continue;
            }
            "resources/list" => Ok(resources(&h)),
            "resources/templates/list" => Ok(
                json!({"resourceTemplates":(["catalog/{board_id}","device/{device_key}","job/{job_id}/log"]).map(|n|json!({"name":n,"uriTemplate":format!("anode://{n}")}))}),
            ),
            "resources/read" => resource(&h, p["uri"].as_str().unwrap_or("")),
            "prompts/list" => Ok(
                json!({"prompts":PROMPTS.iter().map(|(n,d)|json!({"name":n,"description":d})).collect::<Vec<_>>()}),
            ),
            "prompts/get" => prompt(&p["name"]),
            _ => Err(err("unsupported_operation", "Unknown MCP method")),
        };
        send(match result {
            Ok(v) => json!({"jsonrpc":"2.0","id":id,"result":v}),
            Err(e) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":if e["code"]=="unsupported_operation"{-32601}else{-32602},"message":e["message"],"data":e}})
            }
        });
    }
    for w in workers {
        let _ = w.join();
    }
    Ok(Value::Null)
}
