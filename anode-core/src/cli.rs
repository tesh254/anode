use crate::{
    service::{self, err, Reply},
    transport::{self, Connection},
};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    time::Duration,
};
#[derive(Parser)]
#[command(
    name = "anode",
    version,
    about = "Discover, program and diagnose boards through the local Anode host"
)]
struct Args {
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, global = true)]
    yes: bool,
    #[arg(long, global = true, conflicts_with = "no_wait")]
    wait: bool,
    #[arg(long, global = true)]
    no_wait: bool,
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    /// Own this machine's boards and serve other Anode clients
    Serve {
        #[arg(long, default_value_t = 0)]
        idle_timeout: u64,
        #[arg(long)]
        daemonize: bool,
        #[arg(long, conflicts_with = "daemonize")]
        foreground: bool,
    },
    /// Serve the hardware tools over MCP on stdin and stdout
    Mcp,
    /// Show the running host and the agent policy
    Status,
    /// List attached boards and how each was identified
    Devices {
        device: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        check_runtime: bool,
    },
    /// Ask the chip what it is; this resets the board
    Identify {
        device: Option<String>,
        #[arg(long)]
        deliberate: bool,
    },
    /// Say which board this is
    Pin {
        #[arg(num_args=1..=2)]
        args: Vec<String>,
    },
    /// Search the board catalog
    Catalog {
        query: Option<String>,
        #[arg(long)]
        chip: Option<String>,
        #[arg(long)]
        runtime: Option<String>,
        #[arg(long)]
        vendor: Option<String>,
        #[arg(long)]
        flash_method: Option<String>,
        #[arg(long, default_value_t = 25)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Check the tools a board needs
    Doctor {
        #[arg(long)]
        board: Option<String>,
        #[arg(long)]
        runtime: Option<String>,
    },
    /// Replace the board's firmware
    Flash {
        device: Option<String>,
        #[arg(long)]
        micropython: bool,
        #[arg(long)]
        circuitpython: bool,
        #[arg(long)]
        image: Option<PathBuf>,
        /// The model, for a board that is waiting in its bootloader
        #[arg(long)]
        board: Option<String>,
    },
    /// Compile a project
    Build {
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long)]
        board: Option<String>,
        #[arg(long)]
        runtime: Option<String>,
    },
    /// Put a project on the board
    Upload {
        device: Option<String>,
        #[arg(long)]
        project: Option<PathBuf>,
        /// Needed when the project has no entry file such as main.py
        #[arg(long)]
        runtime: Option<String>,
    },
    /// Save a Python board's code to a folder, or bring that folder up to date
    Pull {
        device: Option<String>,
        /// Where a new folder goes. The default is Documents/Anode
        #[arg(long)]
        into: Option<PathBuf>,
    },
    /// Run Python on the board: run [DEVICE] FILE, or -c CODE
    Run {
        #[arg(num_args=0..=2)]
        args: Vec<String>,
        #[arg(short = 'c')]
        code: Option<String>,
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// Stop the running program
    Stop { device: Option<String> },
    /// Open an interactive REPL
    Repl { device: Option<String> },
    /// Use the board's files: fs [DEVICE] ls|get|put|rm PATH
    Fs {
        #[arg(num_args=2..=5)]
        args: Vec<String>,
    },
    /// List recent jobs
    Jobs,
    /// Print a job's output
    Logs {
        job_id: String,
        #[arg(long)]
        follow: bool,
    },
    /// Explain a failed job or pasted error text
    Explain {
        job_id: Option<String>,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        runtime: Option<String>,
    },
    /// Show which boards are in use and by what
    Leases,
    /// Show or choose how much an agent may do
    Policy {
        #[arg(value_parser = ["read_only", "supervised"])]
        mode: Option<String>,
    },
    /// Let an agent use one board unattended for a limited time
    Grant {
        device: Option<String>,
        #[arg(long = "for", default_value = "8h")]
        duration: String,
        #[arg(long, value_delimiter = ',', required = true)]
        operations: Vec<String>,
    },
}
fn select(c: &mut Connection, key: Option<&str>) -> Reply {
    let v = c.call("devices.list", &json!({}))?;
    let ds = v["devices"]
        .as_array()
        .ok_or_else(|| service::internal("Invalid device list"))?;
    let exact = ds.iter().find(|d| {
        key.is_some_and(|s| {
            d["device_key"] == s
                || d["port_path"] == s
                || d["aliases"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == s))
        })
    });
    let matches: Vec<_> = ds
        .iter()
        .filter(|d| {
            key.is_none_or(|k| {
                ["device_key", "port_path"]
                    .iter()
                    .any(|f| d[*f].as_str().is_some_and(|s| s.starts_with(k)))
            })
        })
        .collect();
    let d = if let Some(d) = exact {
        d
    } else {
        match matches.as_slice() {
            [d] => d,
            [] => return Err(err("no_such_device", "No matching device")),
            _ => {
                return Err(err(
                    "invalid_argument",
                    format!(
                        "Choose one device: {}",
                        matches
                            .iter()
                            .filter_map(|d| d["device_key"].as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ))
            }
        }
    };
    Ok(json!({"device_key":d["device_key"],"generation":d["generation"]}))
}
fn duration(s: &str) -> Result<Duration, Value> {
    let (n, f) = if let Some(n) = s.strip_suffix('h') {
        (n, 3600)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60)
    } else {
        (s.trim_end_matches('s'), 1)
    };
    n.parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(f))
        .map(Duration::from_secs)
        .ok_or_else(|| err("invalid_argument", "Use a duration such as 8h or 30m"))
}
/// Where a job's output goes while it runs.
#[derive(Clone, Copy, PartialEq)]
enum Progress {
    /// NDJSON on stderr, leaving stdout for the one result document.
    Json,
    /// Lines on stderr, with a percentage that rewrites itself on a terminal.
    Status,
    /// The job's output is the result: `run` prints what the board printed.
    Output,
}
fn result(c: &mut Connection, mut v: Value, wait: bool, progress: Progress) -> Reply {
    use std::io::IsTerminal;
    let live = io::stderr().is_terminal();
    let mut open_line = false;
    let mut cursor = 0;
    while wait && v["job_id"].is_string() {
        let id = v["job_id"].clone();
        let ev = c.call("jobs.output", &json!({"job_id":id,"cursor":cursor}))?;
        for e in ev["events"].as_array().into_iter().flatten() {
            let line = e["line"].as_str().unwrap_or("");
            match progress {
                Progress::Json => eprintln!("{e}"),
                Progress::Output => println!("{line}"),
                // Only a line that carries a percentage may overwrite another.
                Progress::Status if live && line.contains('%') && e["percent"].is_number() => {
                    let phase = e["phase"].as_str().unwrap_or("working");
                    eprint!(
                        "\r\x1b[2K{phase} {:.0}%",
                        e["percent"].as_f64().unwrap_or(0.)
                    );
                    open_line = true;
                }
                Progress::Status => {
                    if std::mem::take(&mut open_line) {
                        eprintln!();
                    }
                    eprintln!("{line}")
                }
            }
        }
        cursor = ev["cursor"].as_u64().unwrap_or(cursor);
        if !service::pending(&v) {
            // Output can outrun one page, so finish only on an empty read.
            if ev["events"].as_array().is_none_or(|e| e.is_empty()) {
                break;
            }
            continue;
        }
        let before = v["action_required"]["instruction"].clone();
        v = c.call("jobs.get", &json!({"job_id":id,"wait_ms":250}))?;
        let action = &v["action_required"]["instruction"];
        if progress != Progress::Json && action.is_string() && *action != before {
            eprintln!("{}", action.as_str().unwrap_or(""));
        }
    }
    if open_line {
        eprintln!();
    }
    if v["state"] == "failed" || v["state"] == "cancelled" {
        Err(v["error"].clone())
    } else {
        Ok(v)
    }
}
fn execute(a: &Args) -> Reply {
    use Cmd::*;
    let path = a.socket.clone().unwrap_or_else(transport::socket);
    match &a.cmd {
        Serve {
            daemonize,
            idle_timeout,
            ..
        } => {
            if *daemonize {
                transport::daemon(&path, *idle_timeout).map_err(service::internal)?;
                return Ok(json!({"socket":path}));
            }
            return transport::serve(&path, *idle_timeout, "cli");
        }
        Mcp => return crate::mcp::serve(&path),
        // The file is the authority, so this needs no host and no socket method.
        Policy { mode } => {
            return match mode {
                Some(mode) => service::policy::set_mode(mode),
                None => service::policy::policy(),
            }
        }
        _ => (),
    };
    let root = match &a.cmd {
        Build { project, .. } | Upload { project, .. } => project.clone(),
        _ => None,
    }
    .unwrap_or(std::env::current_dir().map_err(service::internal)?)
    .canonicalize()
    .map_err(|e| err("invalid_argument", e))?;
    let mut c = Connection::connect(&path, "cli", &root, true)?;
    let mut default_wait = false;
    let progress = match &a.cmd {
        _ if a.json => Progress::Json,
        Run { .. } | Logs { .. } => Progress::Output,
        _ => Progress::Status,
    };
    let (m, mut p) = match &a.cmd {
        Status => {
            let mut hello = c.call("hello", &json!({"protocol_version":1}))?;
            hello["socket"] = json!(path);
            hello["policy"] = c.call("policy.get", &json!({}))?;
            return Ok(hello);
        }
        Devices {
            device,
            all,
            check_runtime,
        } => {
            if device.is_none() && !*check_runtime {
                ("devices.list", json!({"include_all":all}))
            } else {
                let mut p = select(&mut c, device.as_deref())?;
                p["check_runtime"] = json!(check_runtime);
                ("devices.get", p)
            }
        }
        Identify { device, deliberate } => {
            let mut p = select(&mut c, device.as_deref())?;
            p["deliberate"] = json!(deliberate);
            default_wait = true;
            ("devices.identify", p)
        }
        Pin { args } => {
            let mut p = select(&mut c, (args.len() == 2).then(|| args[0].as_str()))?;
            p["board_id"] = json!(args.last());
            ("devices.set_board_override", p)
        }
        Catalog {
            query,
            chip,
            runtime,
            vendor,
            flash_method,
            limit,
            offset,
        } => (
            "catalog.query",
            json!({"query":query,"chip":chip,"runtime":runtime,"vendor":vendor,"flash_method":flash_method,"limit":limit,"offset":offset}),
        ),
        Doctor { board, runtime } => (
            "toolchain.status",
            json!({"board_id":board,"runtime":runtime}),
        ),
        Leases => ("leases.list", json!({})),
        Jobs => ("jobs.list", json!({})),
        Logs { job_id, follow } => {
            if *follow {
                let v = c.call("jobs.get", &json!({"job_id":job_id}))?;
                let v = result(&mut c, v, true, progress)?;
                if !a.json {
                    return Ok(v);
                }
            }
            ("jobs.output", json!({"job_id":job_id}))
        }
        Explain {
            job_id,
            text,
            runtime,
        } => {
            let text = if text.as_deref() == Some("-") {
                let mut s = String::new();
                io::stdin()
                    .take(450000)
                    .read_to_string(&mut s)
                    .map_err(service::internal)?;
                Some(s)
            } else {
                text.clone()
            };
            (
                "diagnose",
                json!({"job_id":job_id,"text":text,"runtime":runtime}),
            )
        }
        Flash {
            device,
            micropython,
            circuitpython,
            image,
            board,
        } => {
            if *micropython as u8 + *circuitpython as u8 + image.is_some() as u8 != 1 {
                return Err(err(
                    "invalid_argument",
                    "Choose exactly one firmware source",
                ));
            }
            let mut p = select(&mut c, device.as_deref())?;
            p["source"] = if let Some(f) = image {
                json!({"kind":"local_image","path":f.canonicalize().map_err(|e|err("invalid_argument",e))?})
            } else {
                json!({"kind":if *micropython{"micropython"}else{"circuitpython"}})
            };
            p["board_id"] = json!(board);
            let preview = c.call("firmware.preview", &p)?;
            if !a.yes {
                let mut e = err(
                    "confirmation_required",
                    "Review this flash plan and supply --yes to write",
                );
                e["details"] = preview;
                return Err(e);
            }
            p["confirmation"] = preview["confirmation"]["token"].clone();
            default_wait = true;
            ("firmware.flash", p)
        }
        Build { board, runtime, .. } => {
            default_wait = true;
            ("project.build", json!({"board_id":board,"runtime":runtime}))
        }
        Upload {
            device, runtime, ..
        } => {
            default_wait = true;
            let mut p = select(&mut c, device.as_deref())?;
            p["runtime"] = json!(runtime);
            ("project.upload", p)
        }
        Pull { device, into } => {
            default_wait = true;
            let mut p = select(&mut c, device.as_deref())?;
            p["into"] = json!(into
                .as_ref()
                .map(std::path::absolute)
                .transpose()
                .map_err(service::internal)?);
            ("project.pull", p)
        }
        Stop { device } => ("device.stop", select(&mut c, device.as_deref())?),
        Run {
            args,
            code,
            timeout,
        } => {
            let (dev, code) = match (args.as_slice(), code) {
                ([], Some(s)) => (None, s.clone()),
                ([d], Some(s)) => (Some(d.as_str()), s.clone()),
                ([d, f], None) => (
                    Some(d.as_str()),
                    std::fs::read_to_string(f).map_err(service::internal)?,
                ),
                ([f], None) => (None, std::fs::read_to_string(f).map_err(service::internal)?),
                _ => {
                    return Err(err(
                        "invalid_argument",
                        "Use run [DEVICE] FILE or run [DEVICE] -c CODE",
                    ))
                }
            };
            let mut p = select(&mut c, dev)?;
            p["code"] = json!(code);
            p["timeout_ms"] = json!(timeout.saturating_mul(1000));
            default_wait = true;
            ("device.exec", p)
        }
        Fs { args } => {
            let i = if matches!(args[0].as_str(), "ls" | "get" | "put" | "rm") {
                0
            } else {
                1
            };
            let mut p = select(&mut c, (i == 1).then(|| args[0].as_str()))?;
            let (action, path) = match &args[i..] {
                [act, path] if act == "ls" => ("list", path),
                [act, path] if act == "get" => ("read", path),
                [act, path] if act == "rm" => ("remove", path),
                [act, local, path] if act == "put" => {
                    p["content"] =
                        json!(std::fs::read_to_string(local).map_err(service::internal)?);
                    ("write", path)
                }
                _ => {
                    return Err(err(
                        "invalid_argument",
                        "Expected ls PATH, get PATH, put LOCAL REMOTE, or rm PATH",
                    ))
                }
            };
            p["path"] = json!(path);
            p["action"] = json!(action);
            default_wait = true;
            ("device.fs", p)
        }
        Grant {
            device,
            duration: s,
            operations,
        } => {
            let p = select(&mut c, device.as_deref())?;
            return service::policy::grant(
                p["device_key"].as_str().unwrap(),
                operations,
                duration(s)?,
            );
        }
        Repl { device } => {
            if a.json {
                return Err(err(
                    "invalid_argument",
                    "Interactive REPL does not support --json",
                ));
            }
            let mut p = select(&mut c, device.as_deref())?;
            p["yes"] = json!(true);
            return interactive(&mut c, &p);
        }
        _ => unreachable!(),
    };
    p["yes"] = json!(a.yes);
    let mut v = c.call(m, &p)?;
    if v["confirmation"]["token"].is_string() {
        if !a.yes {
            return Err(err(
                "confirmation_required",
                "This operation requires --yes",
            ));
        }
        p["confirmation"] = v["confirmation"]["token"].clone();
        v = c.call(m, &p)?;
    }
    result(&mut c, v, a.wait || default_wait && !a.no_wait, progress)
}
fn interactive(c: &mut Connection, p: &Value) -> Reply {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() {
        return Err(err(
            "invalid_argument",
            "REPL requires an interactive terminal",
        ));
    }
    let session = c.call("repl.open", p)?;
    let id = &session["session_id"];
    #[cfg(unix)]
    let _raw = raw()?;
    eprintln!("Ctrl-C interrupts the board; Ctrl-] leaves the REPL.");
    let (tx, rx) = std::sync::mpsc::sync_channel(16);
    std::thread::spawn(move || {
        for b in io::stdin().lock().bytes().map_while(Result::ok) {
            if tx.send(b).is_err() || b == 29 {
                break;
            }
        }
    });
    let mut cursor = 0;
    let mut typed: Vec<u8> = vec![];
    let mut leaving = false;
    while !leaving {
        let mut interrupt = false;
        // Take everything waiting, so a paste is one message and a character
        // that arrives as several bytes stays whole.
        loop {
            match rx.try_recv() {
                Ok(29) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    leaving = true;
                    break;
                }
                Ok(3) => {
                    typed.clear();
                    interrupt = true;
                }
                Ok(b) => typed.push(b),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
            }
        }
        if interrupt {
            c.call("repl.interrupt", &json!({"session_id":id}))?;
        }
        let whole = match std::str::from_utf8(&typed) {
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            _ => typed.len(),
        };
        if whole > 0 {
            let rest = typed.split_off(whole);
            let data = String::from_utf8_lossy(&typed).into_owned();
            typed = rest;
            c.call("repl.send", &json!({"session_id":id,"data":data}))?;
        }
        let v = c.call(
            "repl.read",
            &json!({"session_id":id,"cursor":cursor,"wait_ms":25}),
        )?;
        print!("{}", v["data"].as_str().unwrap_or(""));
        io::stdout().flush().map_err(service::internal)?;
        cursor = v["cursor"].as_u64().unwrap_or(0);
        if v["state"] != "open" {
            break;
        }
    }
    c.call("repl.close", &json!({"session_id":id}))
}
#[cfg(unix)]
fn raw() -> Result<impl Drop, Value> {
    struct Restore(libc::termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.0);
            }
        }
    }
    unsafe {
        let mut t = std::mem::MaybeUninit::uninit();
        if libc::tcgetattr(0, t.as_mut_ptr()) != 0 {
            return Err(service::internal(io::Error::last_os_error()));
        }
        let mut t = t.assume_init();
        let restore = Restore(t);
        libc::cfmakeraw(&mut t);
        if libc::tcsetattr(0, libc::TCSANOW, &t) != 0 {
            return Err(service::internal(io::Error::last_os_error()));
        }
        Ok(restore)
    }
}
fn exit(v: &Value) -> i32 {
    match v["error"]["code"].as_str() {
        None if v["data"]["result"]["settle"]["confirmed"] == false => 7,
        None => 0,
        Some("invalid_argument" | "path_escape") => 2,
        Some("no_such_device" | "device_changed") => 3,
        Some("port_busy") => 4,
        Some("tool_missing") => 5,
        Some("device_silent") => 6,
        Some("timeout" | "cancelled") => 8,
        Some(
            "policy_refused"
            | "confirmation_invalid"
            | "confirmation_required"
            | "approval_unavailable"
            | "permission_denied",
        ) => 9,
        Some("host_unavailable") => 10,
        _ => 1,
    }
}
pub fn run() -> i32 {
    let a = match Args::try_parse() {
        Ok(a) => a,
        Err(e) => {
            if e.exit_code() != 0 && std::env::args().any(|a| a == "--json") {
                println!(
                    "{}",
                    service::envelope(Err(err("invalid_argument", e.to_string())))
                );
            } else {
                let _ = e.print();
            }
            return e.exit_code();
        }
    };
    let v = service::envelope(execute(&a));
    if matches!(a.cmd, Cmd::Mcp) {
        if v["status"] == "error" {
            eprintln!("{}", v["error"])
        }
        return exit(&v);
    }
    if a.json {
        println!("{v}")
    } else if v["status"] == "error" {
        eprint!("{}", crate::render::error(&v["error"]))
    } else {
        print!("{}", crate::render::success(&v["data"]))
    }
    exit(&v)
}
