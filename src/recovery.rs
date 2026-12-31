pub use anode_core::recovery::*;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::boards::Runtime;
    #[gpui_kit::test]
    fn a_failed_raw_repl_opens_guidance_and_board_setup_without_touching_hardware(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::{panels::Tool, workspace_state::Workspace};
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{px, size, AppContext as _, Bounds, WindowBounds, WindowOptions};
        let config = tempfile::tempdir().unwrap();
        std::env::set_var("ANODE_CONFIG_DIR", config.path());
        std::env::set_var("ANODE_DISABLE_HARDWARE_PROBE", "1");
        cx.update(gpui_kit::init);
        let (handle, workspace) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(1180.), px(700.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let workspace = cx.new(|cx| Workspace::new(window, cx));
                    workspace.update(cx, |workspace, cx| {
                        workspace.settings.agent_auto_connect = false;
                        workspace.device_recovery = RecoveryIssue::from_error(
                            RecoveryContext {
                                port: "/dev/anode-test-port".into(),
                                runtime: Runtime::MicroPython,
                                board: None,
                            },
                            "could not enter raw REPL (board may be booting or port in use)",
                        );
                        workspace.initialize_panels(window, cx);
                    });
                    workspace
                },
            )
            .unwrap()
        });
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.click("workspace-recovery-help", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("recovery-done").visible());
            assert!(window.find("recovery-done").bounds().bottom() <= px(700.));
            assert_eq!(window.find("recovery-repl").disabled(), Some(true));
            window.click("recovery-copy", cx);
            window.click("recovery-setup", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(workspace.read(cx).is_tool_visible(Tool::Device));
            assert!(!workspace.read(cx).device_busy);
        });
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("recovery-done").is_none());
            window.click("workspace-recovery-dismiss", cx);
            window.click("device-connection-help", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.find("recovery-done").visible());
            window.press("escape", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("recovery-done").is_none());
            assert!(window.try_find("workspace-recovery-help").is_none());
        })
        .unwrap();
    }
}
