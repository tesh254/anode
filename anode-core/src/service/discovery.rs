use super::*;
use crate::{
    boards::{self, BoardDef, BoardMatch, FlashMethod as F},
    esp, profiles,
    settings::DeviceSettings,
    toolchain::{self, Location, Tool},
};
#[derive(Clone)]
pub(super) struct Device {
    pub port: PortIdentity,
    pub key: String,
    pub generation: u64,
    pub first: u64,
    pub last: u64,
    pub aliases: Vec<String>,
    pub report: Option<esp::ChipReport>,
    pub probe_state: &'static str,
    pub probe_time: Option<u64>,
    pub message: Option<String>,
    pub active: Option<Runtime>,
    /// What the board said it is running, such as `MicroPython 1.24.1`.
    pub running: Option<String>,
    pub checked: Option<u64>,
    /// The build its CIRCUITPY drive names, while one is mounted.
    pub circuitpython: Option<String>,
}
impl Device {
    pub fn matched(&self, s: &DeviceSettings) -> BoardMatch {
        let mut m = boards::identify_board(Some(&self.port), &s.board_overrides);
        if let Some(build) = &self.circuitpython {
            m = m.refined_by_circuitpython(build);
        }
        match self.report.as_ref().and_then(|r| r.chip) {
            Some(c) => m.refined_by_chip(c),
            None => m,
        }
    }
    pub fn snapshot(
        &self,
        s: &DeviceSettings,
        leases: &LeaseRegistry,
        drive: &profiles::CircuitPythonDrive,
        tools: &[Value],
    ) -> Value {
        let p = &self.port;
        let m = self.matched(s);
        let b = m.board;
        let holder = leases.holder(&LeaseKey::Device(self.key.clone()));
        let mut evidence = vec![];
        if p.vendor_id.is_some() {
            let usb = boards::identify_board(Some(p), &Default::default());
            let id = format!(
                "{}:{}",
                p.vendor_id.as_deref().unwrap_or("?"),
                p.product_id.as_deref().unwrap_or("?")
            );
            let (source, supports, detail) = if usb.exact {
                (
                    "usb_product_id",
                    "board",
                    format!("{id} is used by one catalog board"),
                )
            } else if boards::is_usb_uart_bridge(p) {
                (
                    "usb_shared_descriptor",
                    "nothing",
                    format!("{id} is a USB-UART bridge; it names no chip"),
                )
            } else if usb.board.is_some() {
                (
                    "usb_shared_descriptor",
                    "chip",
                    format!("{id} is shared by several boards; at best it suggests a chip family"),
                )
            } else {
                (
                    "usb_shared_descriptor",
                    "nothing",
                    format!("{id} is not in the catalog"),
                )
            };
            evidence.push(json!({"source":source,"detail":detail,"supports":supports}));
        }
        let mut chip = json!({"state":self.probe_state,"message":self.message});
        if let Some(r) = &self.report {
            chip = json!(r);
            chip["state"] = json!("found");
            chip["summary"] = json!(r.summary());
            chip["probed_at_unix_ms"] = json!(self.probe_time);
            evidence.push(json!({"source":"esptool_probe","detail":r.summary(),"supports":"chip","at_unix_ms":self.probe_time}));
        }
        if m.from_override {
            evidence.push(
                json!({"source":"user_override","detail":b.map(|b|b.name),"supports":"board"}),
            );
        }
        if drive.present {
            evidence.push(json!({"source":"circuitpy_volume","detail":format!("{} · CircuitPython {}",drive.board_name.as_deref().unwrap_or("Unnamed board"),drive.version.as_deref().unwrap_or("of unknown version")),"supports":if m.exact{"board"}else{"runtime"}}));
        }
        if let Some(running) = &self.running {
            evidence.push(json!({"source":"repl_banner","detail":running,"supports":"runtime","at_unix_ms":self.checked}));
        }
        let profiles = profiles::detect_profiles(p, &m, Some(drive));
        let selected = profiles
            .iter()
            .find(|p| p.id == s.last_profile_id)
            .or(profiles.first());
        let profiles = profiles
            .iter()
            .map(|p| {
                let mut v = json!(p);
                v["selected"] = json!(selected == Some(p));
                v
            })
            .collect::<Vec<_>>();
        let caps=b.map(|b|{let needed=toolchain::required_tools(b,b.default_runtime());let required:Vec<_>=tools.iter().filter(|t|needed.iter().any(|n|t["tool"]==n.id())).collect();let blocking:Vec<_>=required.iter().filter(|t|t["available"]==false).map(|t|format!("{} is not installed",t["tool"].as_str().unwrap_or("tool"))).collect();let mut c=board(b);c["required_tools"]=json!(required);c["blocking"]=json!(blocking);c["ready"]=json!(required.len()==needed.len()&&blocking.is_empty());let v=esp::micropython_variant(b,self.report.as_ref());c["firmware"]=json!({"micropython":v.as_ref().map(|v|json!({"variant":v,"page":esp::micropython_download_page(v),"availability":"catalog_declared"})),"circuitpython":esp::circuitpython_build(b,self.report.as_ref()).map(|slug|json!({"slug":slug,"availability":"catalog_declared"})),"local_image":{"availability":"always"}});c["toolchain_ids"]=json!({"fqbn":s.fqbn_overrides.get(b.id).map(String::as_str).or(b.fqbn),"fqbn_source":if s.fqbn_overrides.contains_key(b.id){"user_override"}else{"catalog"},"arduino_core":b.core.map(|c|c.id),"pio_board":b.pio_board,"idf_target":b.idf_target()});c});
        let active = self
            .active
            .or(drive.present.then_some(Runtime::CircuitPython));
        json!({"device_key":self.key,"port_path":p.path,"aliases":self.aliases,"generation":self.generation,"usb":{"vendor_id":p.vendor_id,"product_id":p.product_id,"manufacturer":p.manufacturer,"serial_number":p.serial_number,"is_uart_bridge":boards::is_usb_uart_bridge(p),"is_native_usb":esp::is_native_usb(p)},"identification":{"board_id":b.map(|b|b.id),"name":b.map(|b|b.name),"vendor":b.map(|b|b.vendor),"chip":b.map(|b|b.chip),"generic":b.map(|b|b.generic),"confidence":m.confidence().to_lowercase().replace(' ',"_"),"confidence_label":m.confidence(),"stability":if self.key.starts_with("usb:"){"usb_serial"}else{"port_path"},"evidence":evidence,"candidates":m.candidates,"pinned_by_user":m.from_override},"chip":chip,"runtime":{"active":active,"source":if self.active.is_some_and(|r|!r.is_interpreted()){"upload"}else if self.active.is_some(){"repl_banner"}else if drive.present{"circuitpy_volume"}else{"not_checked"},"detail":self.running,"checked_at_unix_ms":self.checked,"circuitpython_drive":drive,"profiles":profiles},"capabilities":caps,"lease":{"held":holder.is_some(),"holder":holder},"first_seen_unix_ms":self.first,"last_seen_unix_ms":self.last})
    }
}
pub fn method(f: F) -> &'static str {
    match f {
        F::Esptool => "esptool",
        F::MassStorage { .. } => "mass_storage",
        F::DfuUtil => "dfu_util",
        F::Bossac => "bossac",
        F::TeensyLoader => "teensy_loader",
        F::Unsupported => "unsupported",
    }
}
fn board(b: &BoardDef) -> Value {
    json!({"board_id":b.id,"id":b.id,"name":b.name,"vendor":b.vendor,"generic":b.generic,"chip":b.chip,"architecture":b.chip.architecture().label(),"silicon_vendor":b.chip.silicon_vendor(),"flash_offset":b.chip.flash_offset(),"esptool_name":b.chip.esptool_name(),"idf_target":b.idf_target(),"summary":b.summary(),"usb":b.usb,"runtimes":b.runtimes,"default_runtime":b.default_runtime(),"mpy_variant":b.mpy_variant,"cpy_board":b.cpy_board,"fqbn":b.fqbn,"core":b.core.map(|c|json!({"id":c.id,"index_url":c.index_url})),"pio_board":b.pio_board,"note":b.note,"flash_method":{"kind":method(b.flash),"firmware_extension":b.flash.firmware_extension(),"preparation":b.flash.preparation(),"requires_user_action":!matches!(b.flash,F::Esptool|F::Unsupported),"tool":toolchain::flash_tool(b.flash).map(Tool::id)}})
}
pub fn catalog(p: &Value) -> Value {
    let all: Vec<_> = boards::BOARD_CATALOG
        .iter()
        .filter(|b| {
            p["query"].as_str().is_none_or(|q| b.matches_query(q))
                && p["board_id"].as_str().is_none_or(|id| b.id == id)
                && p["chip"].as_str().is_none_or(|c| json!(b.chip) == c)
                && p["vendor"]
                    .as_str()
                    .is_none_or(|v| b.vendor.eq_ignore_ascii_case(v))
                && p["runtime"]
                    .as_str()
                    .is_none_or(|r| b.runtimes.iter().any(|t| t.id() == r))
                && p["flash_method"]
                    .as_str()
                    .is_none_or(|m| method(b.flash) == m)
        })
        .collect();
    let offset = p["offset"].as_u64().unwrap_or(0) as usize;
    let rows: Vec<_> = all
        .iter()
        .skip(offset)
        .take(p["limit"].as_u64().unwrap_or(25) as usize)
        .map(|b| board(b))
        .collect();
    json!({"total":all.len(),"truncated":offset.saturating_add(rows.len())<all.len(),"boards":rows})
}
pub fn tool_reports() -> Vec<Value> {
    toolchain::probe_all(Tool::ALL).into_iter().map(|s|{let t=s.tool;json!({"tool":t.id(),"available":s.is_available(),"version":s.version,"location":match &s.location{Location::Executable(path)=>json!({"kind":"executable","path":path}),Location::PythonModule(module)=>json!({"kind":"python_module","module":module}),Location::Missing=>json!({"kind":"missing"})},"esptool_syntax":(t==Tool::Esptool&&s.is_available()).then(||format!("{:?}",esp::syntax()).to_lowercase()),"installable":t.is_installable(),"install_hint":t.install_hint(),"docs_url":t.docs_url(),"purpose":t.purpose()})}).collect()
}
pub fn status(tools: &[Value], p: &Value) -> Reply {
    let b = p["board_id"]
        .as_str()
        .map(|id| {
            boards::board_by_id(id).ok_or_else(|| err("invalid_argument", "Unknown board id"))
        })
        .transpose()?;
    let runtime = runtime(p)?.or_else(|| b.map(|b| b.default_runtime()));
    let needed = match (b, runtime) {
        (Some(b), Some(r)) => toolchain::required_tools(b, r),
        _ => Tool::ALL.to_vec(),
    };
    let rows: Vec<_> = tools
        .iter()
        .filter(|t| needed.iter().any(|n| n.id() == t["tool"]))
        .collect();
    // ESP-IDF and PlatformIO are alternatives: one is enough for a native build.
    let satisfied = b.is_some()
        && runtime == Some(Runtime::Native)
        && rows.iter().any(|t| t["available"] == true);
    let problems: Vec<_>=rows.iter().filter(|t|!satisfied&&t["available"]==false).map(|t|json!({"code":"tool_missing","tool":t["tool"],"effect":t["purpose"],"fix":t["install_hint"]})).collect();
    Ok(
        json!({"tools":rows,"required_for":{"board_id":b.map(|b|b.id),"runtime":runtime,"tools":needed.into_iter().map(Tool::id).collect::<Vec<_>>()},"problems":problems,"ready":problems.is_empty(),"search_path":{"inherited_path_entries":std::env::var_os("PATH").map(|p|std::env::split_paths(&p).count()),"extra_dirs_searched":toolchain::extra_search_dirs(),"note":"A program launched from the Dock inherits a minimal PATH; these directories are searched as well."}}),
    )
}
