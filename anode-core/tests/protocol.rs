#![cfg(unix)]
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
struct Host {
    child: Child,
    _dir: tempfile::TempDir,
    root: PathBuf,
    socket: PathBuf,
    boards: Vec<&'static str>,
}
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
/// Stand-ins for the external tools. Each records its arguments in `$CALLS`, so
/// a test can check what was asked of the tool as well as what came back. They
/// are files in the repository because macOS scans every new executable, which
/// costs seconds per test when each one writes its own.
fn stubs() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stubs")
}
impl Host {
    fn new() -> Self {
        Self::with_boards(&["fixture"])
    }
    /// One simulated USB-UART board for each serial number.
    fn with_boards(boards: &[&'static str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        for board in boards {
            fs::write(root.join(format!("usb-{board}")), []).unwrap();
        }
        let socket = root.join("run/anode.sock");
        Self {
            child: Self::spawn(&root, &socket, boards),
            _dir: dir,
            root,
            socket,
            boards: boards.to_vec(),
        }
    }
    fn spawn(root: &Path, socket: &Path, boards: &[&str]) -> Child {
        let _ = fs::remove_file(socket);
        let ports: Vec<_> = boards
            .iter()
            .map(|board| json!({"path":root.join(format!("usb-{board}")),"vendor_id":"1a86","product_id":"55d3","serial_number":board}))
            .collect();
        let mut child = Command::new(env!("CARGO_BIN_EXE_anode-cli"))
            .args(["serve", "--foreground"])
            .env("ANODE_RUNTIME_DIR", socket.parent().unwrap())
            .env("ANODE_CONFIG_DIR", root)
            .env("ANODE_ALLOW_FAKE_HARDWARE", "1")
            .env("ANODE_FAKE_PORTS", json!(ports).to_string())
            .env("ANODE_TOOL_STUB_DIR", stubs())
            .env("CALLS", root.join("calls"))
            .env("ANODE_DISABLE_HARDWARE_PROBE", "1")
            .env(
                "FIXTURE",
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/esptool/v5.2.0/flash-id-esp32s3.txt"),
            )
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // macOS checks a freshly linked binary the first time it runs, which
        // can take several seconds.
        let until = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(socket).is_err() {
            if Instant::now() >= until {
                // No `Host` owns the process yet, so nothing else stops it.
                let _ = child.kill();
                let _ = child.wait();
                panic!("host did not start");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        child
    }
    fn restart(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
        self.child = Self::spawn(&self.root, &self.socket, &self.boards);
    }
    /// Run the CLI and return its exit code, stdout and stderr.
    fn cli(&self, args: &[&str]) -> (i32, String, String) {
        let out = self.command().args(args).output().unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }
    fn calls(&self) -> String {
        fs::read_to_string(self.root.join("calls")).unwrap_or_default()
    }
    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_anode-cli"));
        c.arg("--socket")
            .arg(&self.socket)
            .env("ANODE_RUNTIME_DIR", self.socket.parent().unwrap())
            .env("ANODE_CONFIG_DIR", &self.root);
        c
    }
    fn call(&self, m: &str, v: &Value) -> Value {
        let mut c = BufReader::new(UnixStream::connect(&self.socket).unwrap());
        rpc(&mut c, "hello", &json!({"protocol_version":1}));
        rpc(&mut c, m, v)
    }
}
fn rpc(c: &mut BufReader<UnixStream>, m: &str, p: &Value) -> Value {
    writeln!(
        c.get_mut(),
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":m,"params":p})
    )
    .unwrap();
    let mut line = String::new();
    c.read_line(&mut line).unwrap();
    serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
}
#[test]
fn headless_lifecycle_and_confirmation() {
    let h = Host::new();
    let dev = h.call("devices.list", &json!({}))["data"]["devices"][0].clone();
    assert_eq!(dev["identification"]["confidence"], "unidentified");
    let mut p =
        json!({"device_key":dev["device_key"],"generation":dev["generation"],"wait_ms":5000});
    assert_eq!(
        h.call("devices.identify", &p)["error"]["code"],
        "policy_refused"
    );
    let out = h
        .command()
        .args(["grant", "--operations", "identify,flash,exec", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
    let identified = h.call("devices.identify", &p);
    assert_eq!(
        identified["data"]["result"]["device"]["identification"]["confidence"], "chip_detected",
        "{identified}"
    );
    assert_eq!(
        identified["data"]["result"]["device"]["lease"]["held"],
        false
    );
    let image = h.root.join("image.bin");
    fs::write(&image, b"firmware").unwrap();
    p["source"] = json!({"kind":"local_image","path":image});
    assert_eq!(
        h.call("firmware.flash", &p)["error"]["code"],
        "confirmation_required"
    );
    let prev = h.call("firmware.preview", &p);
    assert_eq!(prev["data"]["plan"]["offset"], "0x0");
    p["confirmation"] = prev["data"]["confirmation"]["token"].clone();
    fs::write(&image, b"different").unwrap();
    assert_eq!(
        h.call("firmware.flash", &p)["error"]["code"],
        "confirmation_invalid"
    );
    p["confirmation"] = h.call("firmware.preview", &p)["data"]["confirmation"]["token"].clone();
    p["wait_ms"] = json!(0);
    let job = h.call("firmware.flash", &p)["data"]["job_id"].clone();
    assert!(job.is_string());
    assert_eq!(
        h.call("firmware.flash", &p)["error"]["code"],
        "confirmation_invalid"
    );
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < until);
        if h.call("jobs.get", &json!({"job_id":job}))["data"]["phase"] == "writing" {
            break;
        }
        std::thread::sleep(Duration::from_millis(10))
    }
    assert_eq!(
        h.call("jobs.cancel", &json!({"job_id":job}))["error"]["code"],
        "cancel_refused"
    );
    let job = h.call("jobs.get", &json!({"job_id":job,"wait_ms":5000}));
    assert_eq!(job["data"]["state"], "succeeded", "{job}");
    assert_eq!(job["data"]["result"]["write"]["ok"], true);
    assert_eq!(job["data"]["result"]["settle"]["port_returned"], true);
    assert_eq!(
        h.call("leases.list", &json!({}))["data"]["leases"],
        json!([])
    );
    let mut stale = p.clone();
    stale["generation"] = json!(999);
    assert_eq!(
        h.call("firmware.preview", &stale)["error"]["code"],
        "device_changed"
    );
}
#[test]
fn mcp_is_a_translator_and_never_exposes_authority() {
    let h = Host::new();
    let mut proc = h
        .command()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = proc.stdin.take().unwrap();
    let mut out = BufReader::new(proc.stdout.take().unwrap());
    for (m, p) in [
        ("tools/list", json!({})),
        (
            "tools/call",
            json!({"name":"anode_device_identify","arguments":{"device_key":"usb:1a86:fixture","yes":true}}),
        ),
        ("resources/read", json!({"uri":"anode://devices"})),
    ] {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":1,"method":m,"params":p})
        )
        .unwrap();
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        let r = serde_json::from_str::<Value>(&line).unwrap()["result"].clone();
        match m {
            "tools/list" => {
                assert_eq!(r["tools"].as_array().unwrap().len(), 12);
                assert!(!r.to_string().contains("anode_pin"));
            }
            "tools/call" => assert_eq!(r["structuredContent"]["error"]["code"], "invalid_argument"),
            _ => assert!(r["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("usb:1a86:fixture")),
        }
    }
    drop(input);
    assert!(proc.wait().unwrap().success());
}

#[test]
fn approval_is_required_until_a_grant_names_the_operation() {
    let h = Host::new();
    let dev = h.call("devices.list", &json!({}))["data"]["devices"][0].clone();
    let p = json!({"device_key":dev["device_key"],"generation":dev["generation"],"code":"1","runtime":"micropython","wait_ms":5000});
    let code = |v: Value| v["error"]["code"].clone();
    assert_eq!(code(h.call("device.exec", &p)), "policy_refused");

    let (status, out, _) = h.cli(&["policy", "supervised"]);
    assert_eq!(status, 0);
    assert!(out.contains("needs your approval"), "{out}");
    assert_eq!(code(h.call("device.exec", &p)), "approval_unavailable");
    // No socket client can approve itself or change the policy.
    let mut forged = p.clone();
    forged["yes"] = json!(true);
    forged["approved"] = json!(true);
    assert_eq!(code(h.call("device.exec", &forged)), "approval_unavailable");
    assert_eq!(
        code(h.call("policy.set", &json!({"mode":"autonomous"}))),
        "unsupported_operation"
    );

    assert_eq!(h.cli(&["grant", "--operations", "exec"]).0, 0);
    assert_eq!(h.call("device.exec", &p)["data"]["state"], "succeeded");
    // The grant names exec alone, so identify in use or a stop still asks.
    assert_eq!(code(h.call("device.stop", &p)), "approval_unavailable");
    // Choosing a mode revokes it.
    h.cli(&["policy", "read_only"]);
    assert_eq!(code(h.call("device.exec", &p)), "policy_refused");
}
#[test]
fn cli_exit_codes_and_output_tell_failures_apart() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    let (status, out, _) = h.cli(&["devices"]);
    assert_eq!(status, 0);
    assert!(out.contains("CONFIDENCE") && out.contains("usb:1a86:fixture"));
    assert_eq!(h.cli(&["stop", "nothing-like-this"]).0, 3);

    let run = ["run", "-c", "print(1)"];
    assert_eq!(h.cli(&run).0, 9);
    let (status, out, _) = h.cli(&["run", "-c", "print(1)", "--yes"]);
    assert_eq!((status, out.as_str()), (0, "hello from fixture\n"));

    // A traceback is the answer to "why did it fail", so it must survive.
    let (status, out, _) = h.cli(&["run", "-c", "raise ValueError", "--yes", "--json"]);
    assert_eq!(status, 1);
    let v: Value = serde_json::from_str(&out).unwrap();
    let printed = v["error"]["details"]["output"].as_str().unwrap();
    assert!(printed.contains("before the error") && printed.contains("ValueError: boom"));

    // A lease held by another process is named, not guessed at.
    let leases = anode_core::leases::LeaseRegistry::new(h.root.join("run/leases"));
    let lease = leases
        .take(
            &anode_core::leases::LeaseKey::Device("usb:1a86:fixture".into()),
            anode_core::leases::LeaseHolder::new("gui", "REPL session", None),
        )
        .unwrap();
    let (status, _, stderr) = h.cli(&["stop", "--yes"]);
    assert_eq!(status, 4);
    assert!(stderr.contains("REPL session"), "{stderr}");
    drop(lease);
    assert_eq!(h.cli(&["stop", "--yes"]).0, 0);
}
#[test]
fn an_unconfirmed_chip_blocks_the_write_and_the_preview_says_so() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    let image = h.root.join("image.bin");
    fs::write(&image, b"firmware").unwrap();
    let image = image.to_str().unwrap();
    // The bridge names no chip, so there is nothing to plan a write from.
    assert_eq!(h.cli(&["flash", "--image", image, "--yes"]).0, 1);
    assert_eq!(h.cli(&["pin", "esp32-s3-generic"]).0, 0);
    let (status, _, stderr) = h.cli(&["flash", "--image", image]);
    assert_eq!(status, 9);
    assert!(stderr.contains("Erases the entire flash"), "{stderr}");
    assert!(stderr.contains("relies on the pinned board"), "{stderr}");
    assert!(!h.calls().contains("write-flash"));
    let (status, out, stderr) = h.cli(&["flash", "--image", image, "--yes"]);
    assert_eq!(status, 0, "{stderr}");
    assert!(out.contains("MicroPython 1.24.1"), "{out}");
    assert!(h.calls().contains("write-flash"));
}
#[test]
fn projects_upload_packages_and_build_one_environment() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    // With no entry file and nothing known about the board, the runtime has to
    // be named.
    let library = h.root.join("library");
    fs::create_dir(&library).unwrap();
    fs::write(library.join("util.py"), "x = 1").unwrap();
    let library = library.to_str().unwrap();
    let (status, _, stderr) = h.cli(&["upload", "--project", library, "--yes"]);
    assert_eq!(status, 2);
    assert!(stderr.contains("Name the runtime"), "{stderr}");
    let named = [
        "upload",
        "--project",
        library,
        "--runtime",
        "micropython",
        "--yes",
    ];
    assert_eq!(h.cli(&named).0, 0);

    let python = h.root.join("python");
    fs::create_dir_all(python.join("lib")).unwrap();
    fs::write(python.join("main.py"), "import lib.util").unwrap();
    fs::write(python.join("lib/util.py"), "x = 1").unwrap();
    let (status, _, stderr) = h.cli(&["upload", "--project", python.to_str().unwrap(), "--yes"]);
    assert_eq!(status, 0, "{stderr}");
    let calls = h.calls();
    let made = calls.find("fs mkdir :lib\n").expect("make the directory");
    assert!(made < calls.find(":lib/util.py").expect("copy into it"));

    let native = h.root.join("native");
    fs::create_dir(&native).unwrap();
    fs::write(
        native.join("platformio.ini"),
        "[env:esp32]\nboard = esp32dev\n[env:pico]\nboard = pico\n",
    )
    .unwrap();
    let (status, _, stderr) = h.cli(&["build", "--project", native.to_str().unwrap(), "--yes"]);
    assert_eq!(status, 0, "{stderr}");
    // Once a compiled program is on the board, Python has nothing to talk to.
    let project = native.to_str().unwrap();
    assert_eq!(h.cli(&["upload", "--project", project, "--yes"]).0, 0);
    let before = h.calls().matches("mpremote").count();
    for command in [&["stop", "--yes"][..], &["run", "-c", "1", "--yes"]] {
        let (_, _, stderr) = h.cli(command);
        assert!(stderr.contains("compiled program"), "{stderr}");
    }
    assert_eq!(
        h.calls().matches("mpremote").count(),
        before,
        "asked anyway"
    );

    let calls = h.calls();
    let build = calls
        .lines()
        .find(|l| l.contains(" run") && l.starts_with("pio"))
        .unwrap();
    assert!(
        build.contains("esp32") && !build.contains("pico"),
        "{build}"
    );
}
#[test]
fn mcp_survives_a_new_host_without_repeating_an_action() {
    let mut h = Host::new();
    let mut proc = h
        .command()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = proc.stdin.take().unwrap();
    let mut out = BufReader::new(proc.stdout.take().unwrap());
    let mut tool = |name: &str, arguments: Value| {
        let call = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        writeln!(input, "{call}").unwrap();
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"]["structuredContent"].clone()
    };
    assert_eq!(tool("anode_devices", json!({}))["status"], "ok");
    h.restart();
    assert_eq!(tool("anode_devices", json!({}))["status"], "ok");
    h.restart();
    let stop = json!({"device_key":"usb:1a86:fixture","action":"stop"});
    let lost = tool("anode_exec", stop.clone());
    assert_eq!(lost["error"]["code"], "host_unavailable");
    assert_eq!(
        tool("anode_exec", stop)["error"]["code"],
        "policy_refused",
        "the next call reaches the new host"
    );
    drop(input);
    assert!(proc.wait().unwrap().success());
}

#[test]
fn only_the_desktop_can_take_over_an_auto_started_host() {
    use anode_core::transport::Connection;
    let mut h = Host::new();
    assert_eq!(
        h.call("host.yield", &json!({}))["error"]["code"],
        "permission_denied"
    );
    let authority = fs::read_to_string(h.root.join("run/authority")).unwrap();
    let ask = |h: &Host| {
        let mut c = BufReader::new(UnixStream::connect(&h.socket).unwrap());
        rpc(
            &mut c,
            "hello",
            &json!({"protocol_version":1,"surface":"gui","local_authority":authority}),
        );
        rpc(&mut c, "host.yield", &json!({}))
    };
    // This one was started with no idle timeout, as `anode serve` is: it stays.
    assert_eq!(ask(&h)["status"], "ok");
    std::thread::sleep(Duration::from_millis(200));
    assert!(h.child.try_wait().unwrap().is_none());
    assert!(Connection::connect(&h.socket, "mcp", &h.root, false).is_ok());
}

#[test]
fn stopping_or_cancelling_a_program_ends_it_and_resets_the_board() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    let start = || {
        let (status, out, stderr) = h.cli(&[
            "run",
            "-c",
            "# forever",
            "--timeout",
            "120",
            "--yes",
            "--no-wait",
            "--json",
        ]);
        assert_eq!(status, 0, "{stderr}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let id = v["data"]["job_id"].clone();
        let until = Instant::now() + Duration::from_secs(10);
        while h.call("jobs.output", &json!({"job_id":id}))["data"]["events"] == json!([]) {
            assert!(Instant::now() < until, "the program did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        id
    };
    let resets = || h.calls().matches("soft-reset").count();

    let id = start();
    let (status, _, stderr) = h.cli(&["stop", "--yes"]);
    assert_eq!(status, 0, "{stderr}");
    assert_eq!(resets(), 1);
    let job = h.call("jobs.get", &json!({"job_id":id}));
    assert_eq!(job["data"]["state"], "cancelled");
    assert_eq!(job["data"]["error"]["details"]["board_reset"], true);
    assert!(job["data"]["error"]["details"]["output"]
        .as_str()
        .unwrap()
        .contains("tick"));

    let id = start();
    h.call("jobs.cancel", &json!({"job_id":id}));
    let job = h.call("jobs.get", &json!({"job_id":id,"wait_ms":10000}));
    assert_eq!(job["data"]["state"], "cancelled");
    assert_eq!(resets(), 2);
    assert_eq!(
        h.call("leases.list", &json!({}))["data"]["leases"],
        json!([])
    );
}
#[test]
fn only_the_desktop_runs_without_a_limit_and_never_past_its_connection() {
    let h = Host::new();
    let device = h.call("devices.list", &json!({}))["data"]["devices"][0].clone();
    let run = json!({"device_key":device["device_key"],"generation":device["generation"],
        "runtime":"micropython","code":"# forever","until_stopped":true,"timeout_ms":300});
    let authority = fs::read_to_string(h.root.join("run/authority")).unwrap();
    let mut desktop = BufReader::new(UnixStream::connect(&h.socket).unwrap());
    rpc(
        &mut desktop,
        "hello",
        &json!({"protocol_version":1,"surface":"gui","local_authority":authority}),
    );
    let id = rpc(&mut desktop, "device.exec", &run)["data"]["job_id"].clone();
    let get = |wait: u64| h.call("jobs.get", &json!({"job_id":id,"wait_ms":wait}))["data"].clone();
    assert_eq!(get(1500)["state"], "running", "past timeout_ms");
    drop(desktop);
    assert_eq!(get(10000)["state"], "cancelled");

    // The same request from an agent is still limited.
    h.cli(&["grant", "--operations", "exec"]);
    let mut run = run;
    run["wait_ms"] = json!(10000);
    let v = h.call("device.exec", &run);
    assert_eq!(v["data"]["error"]["code"], "timeout", "{v}");
    assert_eq!(v["data"]["error"]["details"]["board_reset"], true);
}

#[test]
fn reading_a_board_file_is_exact_and_a_missing_one_is_not_a_lost_board() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    let (status, out, stderr) = h.cli(&["fs", "get", ":/notes.txt", "--yes"]);
    assert_eq!((status, out.as_str()), (0, "one\ntwo"), "{stderr}");
    for (path, reason) in [
        (":/missing.py", "no_such_file"),
        (":/binary.dat", "not_text"),
    ] {
        let (_, out, _) = h.cli(&["fs", "get", path, "--yes", "--json"]);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["error"]["code"], "invalid_argument");
        assert_eq!(v["error"]["details"]["reason"], reason);
    }
}

#[test]
fn a_flash_over_a_noisy_link_is_retried_once_at_a_slower_speed() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    h.cli(&["pin", "esp32-s3-generic"]);
    let image = h.root.join("image.bin");
    fs::write(&image, b"noisy").unwrap();
    let (status, _, stderr) = h.cli(&["flash", "--image", image.to_str().unwrap(), "--yes"]);
    assert_eq!(status, 0, "{stderr}");
    let calls = h.calls();
    let writes: Vec<_> = calls
        .lines()
        .filter(|l| l.contains("write-flash"))
        .collect();
    assert_eq!(writes.len(), 2, "{calls}");
    assert!(writes[0].ends_with("/image.bin"), "keeps its name: {calls}");
    assert!(writes[0].contains("--baud 460800") && writes[1].contains("--baud 115200"));
    let jobs = h.call("jobs.list", &json!({}));
    let id = jobs["data"]["jobs"][0]["job_id"].clone();
    let output = h.call("jobs.output", &json!({"job_id":id})).to_string();
    assert!(output.contains(r#""reason":"link_unstable""#), "{output}");
}

#[test]
fn two_boards_are_never_confused() {
    let h = Host::with_boards(&["alpha", "beta"]);
    h.cli(&["policy", "supervised"]);
    let (alpha, beta) = ("usb:1a86:alpha", "usb:1a86:beta");
    let image = h.root.join("image.bin");
    fs::write(&image, b"firmware").unwrap();
    let image = image.to_str().unwrap();

    // With no board named there is nothing to guess from.
    for command in [
        &["stop", "--yes"][..],
        &["run", "-c", "1", "--yes"],
        &["flash", "--image", image, "--yes"],
        &["stop", "usb:1a86:", "--yes"],
    ] {
        let (status, _, stderr) = h.cli(command);
        assert_eq!(status, 2, "{command:?}: {stderr}");
        assert!(stderr.contains(alpha) && stderr.contains(beta), "{stderr}");
    }
    assert!(!h.calls().contains("connect") && !h.calls().contains("write-flash"));

    // An approval for one board is worthless on the other.
    for board in [alpha, beta] {
        h.cli(&["pin", board, "esp32-s3-generic"]);
        let grant = ["grant", board, "--operations", "flash,exec,stop"];
        assert_eq!(h.cli(&grant).0, 0);
    }
    let devices = h.call("devices.list", &json!({}))["data"]["devices"].clone();
    let target = |key: &str| {
        let device = devices
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["device_key"] == key);
        json!({"device_key":key,"generation":device.unwrap()["generation"],
            "source":{"kind":"local_image","path":image},"wait_ms":10000})
    };
    let token = h.call("firmware.preview", &target(alpha))["data"]["confirmation"]["token"].clone();
    let mut wrong = target(beta);
    wrong["confirmation"] = token;
    assert_eq!(
        h.call("firmware.flash", &wrong)["error"]["code"],
        "confirmation_invalid"
    );
    assert!(!h.calls().contains("write-flash"));

    // Both work at once, and stopping one leaves the other running.
    let run = |board: &str, code: &str| {
        let mut p = target(board);
        p["code"] = json!(code);
        p["runtime"] = json!("micropython");
        p["wait_ms"] = json!(if code == "1" { 10000 } else { 0 });
        h.call("device.exec", &p)["data"].clone()
    };
    let long = run(alpha, "# forever")["job_id"].clone();
    assert_eq!(run(beta, "1")["state"], "succeeded");
    assert_eq!(h.cli(&["stop", beta, "--yes"]).0, 0);
    let state = |id: &Value| h.call("jobs.get", &json!({"job_id":id}))["data"]["state"].clone();
    assert_eq!(state(&long), "running");
    let mut flash = target(beta);
    flash["confirmation"] =
        h.call("firmware.preview", &target(beta))["data"]["confirmation"]["token"].clone();
    assert_eq!(
        h.call("firmware.flash", &flash)["data"]["state"],
        "succeeded"
    );
    assert_eq!(state(&long), "running");
    assert_eq!(h.cli(&["stop", alpha, "--yes"]).0, 0);
    assert_eq!(state(&long), "cancelled");
    let calls = h.calls();
    for line in calls.lines().filter(|l| l.contains("write-flash")) {
        assert!(
            line.contains("usb-beta") && !line.contains("usb-alpha"),
            "{line}"
        );
    }
}

#[test]
fn a_sketch_is_rebuilt_before_upload_and_retried_on_a_noisy_link() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    h.cli(&["pin", "esp32-s3-generic"]);
    let sketch = h.root.join("Blink");
    fs::create_dir(&sketch).unwrap();
    let upload = |code: &str| {
        fs::write(sketch.join("Blink.ino"), code).unwrap();
        let _ = fs::remove_file(h.root.join("calls"));
        let (status, _, stderr) =
            h.cli(&["upload", "--project", sketch.to_str().unwrap(), "--yes"]);
        assert_eq!(status, 0, "{stderr}");
        let calls = h.calls();
        calls
            .lines()
            .filter_map(|l| l.strip_prefix("arduino-cli "))
            .filter(|l| !l.starts_with("--version"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let quiet = upload("void setup() {}");
    assert_eq!(quiet.len(), 2, "{quiet:?}");
    assert!(quiet[0].starts_with("compile") && quiet[1].starts_with("upload"));
    let noisy = upload("// noisy");
    assert_eq!(noisy.len(), 3, "{noisy:?}");
    assert!(!noisy[1].contains("UploadSpeed") && noisy[2].contains("UploadSpeed=115200"));
}

#[test]
fn an_agent_cannot_save_a_boards_code() {
    let h = Host::new();
    h.cli(&["policy", "supervised"]);
    let device = h.call("devices.list", &json!({}))["data"]["devices"][0].clone();
    let p =
        json!({"device_key":device["device_key"],"generation":device["generation"],"into":h.root});
    let v = h.call("project.pull", &p);
    assert_eq!(v["error"]["code"], "permission_denied");
    assert!(!h.calls().contains("connect"));
}
