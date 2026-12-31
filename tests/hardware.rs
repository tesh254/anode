//! The flashing path against a real board.
//!
//! Every test here is `#[ignore]`d, so `cargo test` never touches hardware.
//! Run them deliberately, with a board connected:
//!
//! ```sh
//! cargo test --test hardware -- --ignored --nocapture
//! ```
//!
//! They exist because the parts that matter most here — whether a chip
//! answers, whether an image lands, whether the board comes back — cannot be
//! proved by a fixture. The unit tests cover the decisions; these cover the
//! hardware those decisions are made about.

use anode::boards::{self, Runtime};
use anode::device::{self, DeviceEvent, FirmwareSource, FlashRequest};
use anode::esp;

/// The port to work with: `$ANODE_TEST_PORT`, or the one attached board.
fn port() -> anode::boards::PortIdentity {
    if let Some(path) = std::env::var_os("ANODE_TEST_PORT") {
        let path = path.to_string_lossy().to_string();
        let ports = anode::workspace_state::list_serial_ports().unwrap_or_default();
        return anode::hardware::canonical_ports(ports)
            .into_iter()
            .find(|port| port.path == path)
            .unwrap_or(anode::boards::PortIdentity {
                path,
                ..Default::default()
            });
    }
    let ports = anode::workspace_state::list_serial_ports().expect("serial ports");
    let mut likely: Vec<_> = anode::hardware::canonical_ports(ports)
        .into_iter()
        .filter(|port| port.vendor_id.is_some())
        .collect();
    assert_eq!(
        likely.len(),
        1,
        "connect exactly one board, or set ANODE_TEST_PORT: found {:?}",
        likely.iter().map(|port| &port.path).collect::<Vec<_>>()
    );
    likely.remove(0)
}

fn say(label: &str) -> impl FnMut(DeviceEvent) + '_ {
    move |DeviceEvent::Progress(line)| println!("[{label}] {line}")
}

/// Asking the chip is the step that makes detection trustworthy, so prove it
/// against silicon rather than against captured text.
#[test]
#[ignore = "needs a board attached"]
fn the_attached_chip_answers_for_itself() {
    let port = port();
    println!("port: {} ({:?})", port.path, port.vendor_id);

    let descriptor = boards::identify_board(Some(&port), &Default::default());
    println!(
        "from USB alone: {:?} ({})",
        descriptor.board.map(|board| board.id),
        descriptor.confidence()
    );

    let report = esp::probe(&port.path, 7, &mut say("probe")).expect("the chip answers");
    println!("reported: {}", report.summary());
    let chip = report.chip.expect("a chip Anode knows");
    assert!(chip.is_espressif());

    let refined = descriptor.refined_by_chip(chip);
    println!(
        "after asking: {:?} ({})",
        refined.board.map(|board| board.id),
        refined.confidence()
    );
    assert_eq!(refined.board.expect("a board").chip, chip);
}

/// The whole path a user takes: identify, derive every setting, write, and
/// confirm the board came back running the firmware.
#[test]
#[ignore = "needs a board attached; erases it"]
fn flashing_micropython_leaves_the_board_running_it() {
    let port = port();
    let report = esp::probe(&port.path, 7, &mut say("probe")).expect("the chip answers");
    let chip = report.chip.expect("a chip Anode knows");
    let board = boards::identify_board(Some(&port), &Default::default())
        .refined_by_chip(chip)
        .board
        .expect("a board");

    let request = FlashRequest {
        port_path: port.path.clone(),
        board,
        source: FirmwareSource::MicroPython,
        report: Some(report),
        native_usb: esp::is_native_usb(&port),
    };
    let plan = request.plan().expect("a plan");
    println!(
        "plan: {} at {} · {} baud · erase {} · image {}",
        plan.chip.label(),
        plan.offset,
        plan.baud,
        plan.erase_first,
        request.image_label()
    );

    let outcome = device::flash_firmware(request, &mut say("flash"));
    assert!(outcome.success, "flash failed: {}", outcome.message());

    assert!(
        device::settle_after_flash(&port.path, Runtime::MicroPython, &mut say("settle")),
        "the board did not come back running MicroPython"
    );
    let running = device::running_firmware(&port.path).expect("the board names its firmware");
    println!("running: {running}");
    assert!(running.starts_with("MicroPython"));
}
