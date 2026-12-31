//! What the Board inspector offers for a board Anode has identified.
//!
//! The settings a flash uses are derived rather than asked for, which means
//! the user's only sight of them is what this surface shows. These tests run
//! the real `Workspace` in a headless window with a board injected, so the
//! chain from "a port is selected" to "here is the chip, offset, speed and
//! image you are about to write" is checked without hardware.

use anode::boards::PortIdentity;
use anode::device::FirmwareSource;
use anode::Workspace;
use gpui_kit::{px, size, AppContext as _, Bounds, TestAppContext, WindowBounds, WindowOptions};
use std::sync::OnceLock;

/// One throwaway config directory for the whole test binary, so no test reads
/// or writes a developer's real Anode settings — or touches a board that
/// happens to be plugged into the machine running the tests.
fn config_directory() -> &'static std::path::Path {
    static CONFIG: OnceLock<tempfile::TempDir> = OnceLock::new();
    let directory = CONFIG.get_or_init(|| {
        let directory = tempfile::Builder::new()
            .prefix("anode-inspector-test")
            .tempdir()
            .expect("config directory");
        std::env::set_var("ANODE_CONFIG_DIR", directory.path());
        std::env::set_var("ANODE_DISABLE_HARDWARE_PROBE", "1");
        directory
    });
    directory.path()
}

fn open_workspace(cx: &mut TestAppContext) -> gpui_kit::Entity<Workspace> {
    assert!(config_directory().is_dir());
    cx.update(gpui_kit::init);
    cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Default::default(),
                    size(px(1540.), px(1400.)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(window, cx));
                workspace.update(cx, |workspace, cx| {
                    workspace.initialize_panels(window, cx);
                });
                workspace
            },
        )
        .expect("open the Anode window")
    })
    .1
}

/// A board on the bench, as the workspace would have discovered it: an
/// ESP32-S3 behind a CH343 bridge, pinned by the user because its descriptor
/// cannot name the chip.
fn attach_bench_board(workspace: &gpui_kit::Entity<Workspace>, cx: &mut TestAppContext) {
    let port = PortIdentity {
        path: "/dev/cu.usbmodem5B5E1061311".into(),
        vendor_id: Some("1a86".into()),
        product_id: Some("55d3".into()),
        manufacturer: None,
        serial_number: Some("5B5E106131".into()),
    };
    workspace.update(cx, |workspace, _| {
        workspace
            .settings
            .board_overrides
            .insert("5B5E106131".into(), "esp32-s3-generic".into());
        workspace.ports = vec![port.clone()];
        workspace.selected_port = port.path.clone();
    });
}

/// The inspector's firmware section reads its settings from here, so if this
/// is empty the user is told nothing about what a flash will do.
#[test]
fn an_identified_board_offers_a_complete_set_of_derived_flash_settings() {
    let mut cx = TestAppContext::single();
    let workspace = open_workspace(&mut cx);
    attach_bench_board(&workspace, &mut cx);

    workspace.update(&mut cx, |workspace, _| {
        let board = workspace
            .active_board()
            .expect("a pinned board resolves without a probe");
        assert_eq!(board.id, "esp32-s3-generic");

        let request = workspace
            .flash_request(FirmwareSource::MicroPython)
            .expect("a resolved board yields a flash request");
        assert_eq!(request.image_label(), "ESP32_GENERIC_S3");

        let detail = request
            .plan()
            .expect("an esptool board yields a plan")
            .detail();
        let text = detail.join(" | ");
        assert!(text.contains("Chip: ESP32-S3"), "{text}");
        assert!(text.contains("0x0"), "the write offset is stated: {text}");
        assert!(text.contains("baud"), "the speed is stated: {text}");
        assert!(text.contains("erase"), "the erase is stated: {text}");
    });
}

/// With nothing attached there is no board, so the firmware section has
/// nothing to promise and must not invent settings for one.
#[test]
fn an_empty_bench_derives_no_flash_settings() {
    let mut cx = TestAppContext::single();
    let workspace = open_workspace(&mut cx);
    workspace.update(&mut cx, |workspace, _| {
        workspace.ports.clear();
        workspace.selected_port.clear();
        workspace.active_profile = None;
        assert!(workspace.active_board().is_none());
        assert!(workspace
            .flash_request(FirmwareSource::MicroPython)
            .is_none());
    });
}

/// A chip that answered for itself outranks the descriptor everywhere the
/// inspector reads from, including the image it says it will write.
#[test]
fn a_probed_chip_changes_what_the_inspector_offers() {
    let mut cx = TestAppContext::single();
    let workspace = open_workspace(&mut cx);
    attach_bench_board(&workspace, &mut cx);

    workspace.update(&mut cx, |workspace, _| {
        // Drop the pin so the probe is what resolves the board, the way it
        // does for a board the user has never pinned.
        workspace.settings.board_overrides.clear();
        assert!(
            workspace.active_board().is_none(),
            "a CH343 descriptor alone names no board"
        );

        workspace.chip_probes.insert(
            anode::hardware::device_key(&workspace.ports[0].clone()),
            anode::workspace_state::ChipProbe::Found(anode::esp::ChipReport {
                chip: Some(anode::boards::Chip::Esp32S3),
                psram: Some(anode::esp::Psram {
                    megabytes: 8,
                    octal: true,
                }),
                ..Default::default()
            }),
        );

        let resolved = workspace.resolved_board();
        assert_eq!(resolved.board.expect("a board").id, "esp32-s3-generic");
        assert_eq!(resolved.confidence(), "Chip detected");

        let request = workspace
            .flash_request(FirmwareSource::MicroPython)
            .expect("a probed board yields a flash request");
        assert_eq!(
            request.image_label(),
            "ESP32_GENERIC_S3-SPIRAM_OCT",
            "the reported PSRAM picks the build, which is what the board actually runs"
        );
    });
}
