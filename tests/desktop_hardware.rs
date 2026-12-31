//! The window's own buttons, clicked in a headless window against a real board.
//!
//! Ignored, so `cargo test` never touches hardware. Name the port to run it:
//!
//! ```sh
//! ANODE_TEST_PORT=/dev/cu.usbmodem… cargo test --test desktop_hardware -- --ignored --nocapture
//! ```
//!
//! It resets the board and uploads one temporary file, which it removes. With
//! `ANODE_TEST_FLASH=1` it also flashes MicroPython, which erases everything.
#![cfg(unix)]

use anode::project::load_project;
use anode::workspace_state::Workspace;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{px, size, AppContext as _, Bounds, TestAppContext, WindowBounds, WindowOptions};
use serde_json::json;
use std::time::{Duration, Instant};

const FILE: &str = "anode_tmp_app.py";

#[gpui_kit::test]
#[ignore = "needs a board attached; resets it"]
async fn the_buttons_work_on_a_real_board(cx: &mut TestAppContext) {
    let port = std::env::var("ANODE_TEST_PORT").expect("set ANODE_TEST_PORT");
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("ANODE_CONFIG_DIR", dir.path());
    std::env::set_var("ANODE_RUNTIME_DIR", dir.path().join("run"));
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let code =
        "import time\nn = 0\nwhile True:\n    print('tick', n)\n    n += 1\n    time.sleep(0.2)\n";
    std::fs::write(project.join(FILE), code).unwrap();

    anode::hardware_client::start();
    cx.update(gpui_kit::init);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Default::default(),
            size(px(1540.), px(1800.)),
        ))),
        ..Default::default()
    };
    let (handle, workspace) = cx.update(|cx| {
        gpui_kit::open_window(options, cx, |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(window, cx));
            workspace.update(cx, |workspace, cx| {
                workspace.settings.agent_auto_connect = false;
                workspace.initialize_panels(window, cx);
            });
            workspace
        })
        .unwrap()
    });
    let until =
        |cx: &mut TestAppContext, what: &str, seconds: u64, done: &dyn Fn(&Workspace) -> bool| {
            let started = Instant::now();
            loop {
                cx.executor().advance_clock(Duration::from_millis(1000));
                cx.run_until_parked();
                cx.update_window(handle, |_, window, cx| window.render_frame(cx))
                    .unwrap();
                if cx.update(|cx| done(workspace.read(cx))) {
                    println!("{what}: {:.1}s", started.elapsed().as_secs_f32());
                    return;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(seconds),
                    "{what}\n{}",
                    cx.update(|cx| workspace.read(cx).log_as_text())
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    let log = |cx: &mut TestAppContext| cx.update(|cx| workspace.read(cx).log_as_text());

    until(cx, "board identified by its chip", 30, &|w| {
        w.selected_port == port && w.resolved_board().board.is_some() && !w.device_busy
    });
    workspace.update(cx, |workspace, _| {
        workspace.current_file = load_project(&project).unwrap().into_iter().next();
        workspace.project_path = Some(project.clone());
        workspace.project_files = load_project(&project).unwrap();
    });

    click(cx, "editor-run");
    until(cx, "Run prints", 20, &|w| {
        w.log_as_text().contains("tick 3")
    });
    click(cx, "editor-stop");
    until(cx, "Stop ends it", 20, &|w| !w.device_busy);
    assert!(log(cx).contains("Program stopped"), "{}", log(cx));

    click(cx, "editor-upload");
    until(cx, "Upload finishes", 30, &|w| !w.device_busy);
    let uploaded = format!("Uploaded {FILE}");
    assert!(log(cx).contains(&uploaded), "{}", log(cx));
    let device = anode::hardware_client::snapshot().unwrap().0["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|device| device["port_path"] == port.as_str())
        .unwrap()
        .clone();
    let remove = json!({"device_key":device["device_key"],"generation":device["generation"],
        "action":"remove","path":format!(":/{FILE}")});
    anode::hardware_client::run(None, "device.fs", remove, &mut |_| {}).unwrap();

    click(cx, "device-repl");
    until(cx, "REPL shows a prompt", 20, &|w| {
        w.repl_output.contains("MicroPython v") && w.repl_output.trim_end().ends_with(">>>")
    });
    workspace.update(cx, |w, _| w.repl_send_raw("6*7\r".into()));
    until(cx, "REPL answers", 10, &|w| w.repl_output.contains("\n42"));

    if std::env::var("ANODE_TEST_FLASH").as_deref() == Ok("1") {
        // The REPL is still open: flashing has to take the port from it.
        click(cx, "firmware-micropython");
        click(cx, "firmware-confirm");
        until(cx, "Flash finishes", 240, &|w| !w.device_busy);
        let log = log(cx);
        assert!(
            log.contains("MicroPython") && log.contains("is running on"),
            "{log}"
        );
        until(cx, "REPL comes back", 30, &|w| w.repl_connected);
    }
}

/// A Raspberry Pi Pico running MicroPython, and `picotool` to bring it back from
/// its bootloader. Its files are only read.
#[gpui_kit::test]
#[ignore = "needs a Raspberry Pi Pico with MicroPython; restarts it"]
async fn a_boards_code_is_saved_and_recognised_on_reconnection(cx: &mut TestAppContext) {
    let port = std::env::var("ANODE_TEST_PORT").expect("set ANODE_TEST_PORT");
    let dir = tempfile::tempdir().unwrap();
    let projects = dir.path().join("projects");
    std::env::set_var("ANODE_CONFIG_DIR", dir.path());
    std::env::set_var("ANODE_RUNTIME_DIR", dir.path().join("run"));
    std::env::set_var("ANODE_PROJECTS_DIR", &projects);
    anode::hardware_client::start();
    cx.update(gpui_kit::init);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Default::default(),
            size(px(1540.), px(1800.)),
        ))),
        ..Default::default()
    };
    let (handle, workspace) = cx.update(|cx| {
        gpui_kit::open_window(options, cx, |window, cx| {
            let workspace = cx.new(|cx| Workspace::new(window, cx));
            workspace.update(cx, |workspace, cx| {
                workspace.settings.agent_auto_connect = false;
                workspace.initialize_panels(window, cx);
            });
            workspace
        })
        .unwrap()
    });
    // Draw until `id` is on screen, or gone.
    let until =
        |cx: &mut TestAppContext, what: &str, done: &dyn Fn(&mut TestAppContext) -> bool| {
            let started = Instant::now();
            while !done(cx) {
                cx.executor().advance_clock(Duration::from_millis(1000));
                cx.run_until_parked();
                cx.update_window(handle, |_, window, cx| window.render_frame(cx))
                    .unwrap();
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "{what}\n{}",
                    cx.update(|cx| {
                        let w = workspace.read(cx);
                        let ports: Vec<_> = w.ports.iter().map(|p| &p.path).collect();
                        format!(
                            "selected {:?} of {ports:?}, runtime {:?}, busy {}\n{}",
                            w.selected_port,
                            w.active_runtime(),
                            w.device_busy,
                            w.log_as_text()
                        )
                    })
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            println!("{what}: {:.1}s", started.elapsed().as_secs_f32());
        };
    let shown = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle, |_, window, _| window.try_find(id).is_some())
            .unwrap()
    };
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
    };
    let project = |cx: &mut TestAppContext| cx.update(|cx| workspace.read(cx).project_path.clone());
    let saves = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            let log = workspace.read(cx).log_as_text();
            log.matches("The code on").count()
        })
    };

    until(cx, "Anode asks", &|cx| shown(cx, "board-code-save"));
    assert!(!projects.exists(), "nothing is read before the answer");
    click(cx, "board-code-always");
    until(cx, "the project opens", &|cx| project(cx).is_some());
    let folder = project(cx).unwrap();
    assert!(folder.starts_with(projects.canonicalize().unwrap()) || folder.starts_with(&projects));
    assert!(folder.join("main.py").is_file());

    // Away for longer than a look at the ports takes, as when unplugged.
    let run = |program: &mut std::process::Command| {
        let _ = program.status().expect("run a tool");
    };
    let mpremote = anode::toolchain::command_for(anode::toolchain::Tool::Mpremote);
    run(mpremote.unwrap().args(["connect", &port, "bootloader"]));
    until(cx, "the board is gone", &|cx| {
        cx.update(|cx| workspace.read(cx).ports.iter().all(|p| p.path != port))
    });
    std::thread::sleep(Duration::from_secs(3));
    run(std::process::Command::new("picotool").arg("reboot"));
    until(cx, "it is read again without asking", &|cx| saves(cx) == 2);
    assert_eq!(project(cx).unwrap(), folder);
    assert_eq!(
        std::fs::read_dir(&projects).unwrap().count(),
        1,
        "one folder"
    );
    assert!(!shown(cx, "board-code-save"));
}
