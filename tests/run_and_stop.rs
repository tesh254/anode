//! Run and Stop, driven through the workspace against a real host and stand-in
//! tools. A file of its own because the host's environment is process-wide.
#![cfg(unix)]

use anode::project::load_project;
use anode::workspace_state::Workspace;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, WindowOptions};
use std::time::{Duration, Instant};

#[gpui_kit::test]
async fn stop_ends_a_running_program_that_has_no_time_limit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let calls = root.join("calls");
    let port = root.join("usb-board");
    std::fs::write(&port, []).unwrap();
    let ports = serde_json::json!([{"path":port,"vendor_id":"1a86","product_id":"55d3","serial_number":"fixture"}]);
    for (name, value) in [
        ("ANODE_CONFIG_DIR", root.display().to_string()),
        ("ANODE_RUNTIME_DIR", root.join("run").display().to_string()),
        ("ANODE_ALLOW_FAKE_HARDWARE", "1".into()),
        ("ANODE_FAKE_PORTS", ports.to_string()),
        ("ANODE_DISABLE_HARDWARE_PROBE", "1".into()),
        (
            "ANODE_TOOL_STUB_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/anode-core/tests/stubs").into(),
        ),
        ("CALLS", calls.display().to_string()),
    ] {
        std::env::set_var(name, value);
    }
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("main.py"), "# forever\n").unwrap();

    anode::hardware_client::start();
    cx.update(gpui_kit::init);
    let (handle, workspace) = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(window, cx));
            workspace.update(cx, |workspace, cx| {
                workspace.settings.agent_auto_connect = false;
                workspace.initialize_panels(window, cx);
            });
            workspace
        })
        .unwrap()
    });
    // Let the workspace's own timers run until `done`, drawing as it goes.
    let until = |cx: &mut TestAppContext, what: &str, done: &dyn Fn(&Workspace) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            cx.executor().advance_clock(Duration::from_millis(1000));
            cx.run_until_parked();
            cx.update_window(handle, |_, window, cx| window.render_frame(cx))
                .unwrap();
            if cx.update(|cx| done(workspace.read(cx))) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{what}\n{}",
                cx.update(|cx| workspace.read(cx).log_as_text())
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    until(cx, "the board is selected", &|w| {
        w.selected_port == port.display().to_string()
    });
    workspace.update(cx, |workspace, _| {
        workspace.current_file = load_project(&project).unwrap().into_iter().next();
        workspace.run_code();
        assert!(workspace.device_busy);
    });
    until(cx, "the program prints", &|w| {
        w.log_as_text().contains("tick")
    });
    workspace.update(cx, |workspace, _| workspace.stop_code());
    until(cx, "the run ends", &|w| !w.device_busy);

    let log = cx.update(|cx| workspace.read(cx).log_as_text());
    assert!(log.contains("Program stopped"), "{log}");
    assert!(!log.contains("still running"), "{log}");
    assert!(std::fs::read_to_string(calls)
        .unwrap()
        .contains("soft-reset"));
}
