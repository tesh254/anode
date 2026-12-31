//! Offer to keep a board's code in a folder, and say what came of it.
//!
//! CircuitPython's code is on a drive, so it is read without asking.
//! MicroPython has to stop the running program to answer, and that program may
//! be driving a motor, so the first time is always the user's decision.
use crate::{boards::Runtime, hardware::device_key, workspace_state::Workspace, LogKind};
use gpui_kit::base::h_flex;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    spinner::Spinner,
    ActiveTheme as _, Sizable as _,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{div, Context, IntoElement, ParentElement as _, SharedString, Styled};
use serde_json::Value;
use std::path::PathBuf;

/// Where the selected board's code stands.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BoardCode {
    Offer {
        key: String,
        name: String,
    },
    Reading {
        name: String,
    },
    Done {
        message: String,
        folder: Option<PathBuf>,
    },
}

/// Only a lasting identity can carry an "always". A port path cannot: the next
/// board plugged in there would inherit it.
pub(crate) fn can_remember(key: &str) -> bool {
    key.starts_with("usb:")
}

/// The sentence for a finished read, or none when nothing needs saying.
fn outcome(name: &str, result: &Value, is_open: bool) -> Option<String> {
    let names = |field: &Value| {
        let names: Vec<_> = field
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .collect();
        match names.as_slice() {
            [.., _] if names.len() > 3 => {
                format!("{} and {} more", names[..3].join(", "), names.len() - 3)
            }
            _ => names.join(", "),
        }
    };
    let changes = &result["changes"];
    match result["status"].as_str() {
        Some("conflicts") => Some(format!(
            "Changed both on {name} and here, so your copy was kept: {}.",
            names(&changes["conflicts"])
        )),
        Some("updated") => Some(format!(
            "Brought over from {name}: {}.",
            names(&changes["pull"])
        )),
        Some("new" | "same") if !is_open => Some(format!("The code on {name} is saved.")),
        _ => None,
    }
}

impl Workspace {
    /// Called with every look at the ports. Acts once for each connection.
    pub(crate) fn check_board_code(&mut self, cx: &mut Context<Self>) {
        if std::env::var_os("ANODE_DISABLE_HARDWARE_PROBE").is_some() {
            return;
        }
        let Some(port) = self.selected_port_identity() else {
            // The question was about a board that is no longer there.
            if matches!(self.board_code, Some(BoardCode::Offer { .. })) {
                self.board_code = None;
            }
            return;
        };
        let key = device_key(&port);
        let Some(generation) = self.hardware_generations.get(&key).copied() else {
            return;
        };
        let waiting = self.device_busy
            || self.repl_connected
            || self.chip_probe_running()
            || matches!(self.board_code, Some(BoardCode::Reading { .. }));
        if waiting || self.board_code_seen.get(&key) == Some(&generation) {
            return;
        }
        self.board_code_seen.insert(key.clone(), generation);
        self.board_code = None;
        let compiled = self
            .device_runtimes
            .get(&key)
            .is_some_and(|runtime| !runtime.is_interpreted());
        if compiled || crate::hardware::is_bootloader(&port) {
            return;
        }
        let on_drive = self.device_drives.contains_key(&key);
        if on_drive || self.settings.device.save_code.contains(&key) {
            self.save_board_code(cx);
        } else if self.active_runtime() == Runtime::MicroPython {
            let name = self.board_code_name();
            self.board_code = Some(BoardCode::Offer { key, name });
            cx.notify();
        }
    }

    fn board_code_name(&self) -> String {
        self.active_board()
            .map(|board| board.name.to_string())
            .unwrap_or_else(|| "this board".into())
    }

    pub(crate) fn set_save_code(&mut self, key: &str, on: bool, cx: &mut Context<Self>) {
        self.settings.device.save_code.retain(|saved| saved != key);
        if on {
            self.settings.device.save_code.push(key.to_string());
        }
        self.settings.save();
        cx.notify();
    }

    pub(crate) fn save_board_code(&mut self, cx: &mut Context<Self>) {
        let Some(port) = self.selected_port_identity() else {
            return;
        };
        let name = self.board_code_name();
        let target = self.target(&port);
        self.board_code = Some(BoardCode::Reading { name: name.clone() });
        cx.notify();
        // A thread of its own: the host may ask this window to save open files
        // before it answers, so nothing the window runs on can wait for it.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(crate::hardware_client::run(
                None,
                "project.pull",
                target,
                &mut |_| {},
            ));
        });
        cx.spawn(async move |this, cx| {
            use std::sync::mpsc::TryRecvError;
            let result = loop {
                match receiver.try_recv() {
                    Ok(result) => break result,
                    Err(TryRecvError::Disconnected) => {
                        break Err("The read stopped unexpectedly".into())
                    }
                    Err(TryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(100))
                            .await
                    }
                }
            };
            _ = this.update(cx, |this, cx| {
                this.finish_board_code(&name, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_board_code(
        &mut self,
        name: &str,
        result: Result<Value, String>,
        _: &mut Context<Self>,
    ) {
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                self.add_log(LogKind::Warn, format!("Could not read {name}: {error}"));
                self.board_code = Some(BoardCode::Done {
                    message: format!(
                        "The code on {name} could not be read. Output has the details."
                    ),
                    folder: None,
                });
                return;
            }
        };
        let Some(folder) = result["folder"].as_str().map(PathBuf::from) else {
            self.board_code = None;
            self.add_log(LogKind::Info, format!("{name} has no Python code to save"));
            return;
        };
        let same = |a: &std::path::Path| a.canonicalize().ok() == folder.canonicalize().ok();
        let is_open = self.project_path.as_deref().is_some_and(same);
        self.add_log(
            LogKind::Ok,
            format!("The code on {name} is in {}", folder.display()),
        );
        // Take the user there only if that replaces nothing they had open.
        let opens = self.project_path.is_none();
        if opens || is_open && result["status"] == "updated" {
            self.pending_open_path = Some(folder.clone());
        }
        self.board_code = outcome(name, &result, is_open || opens).map(|message| BoardCode::Done {
            message,
            folder: (!is_open && !opens).then_some(folder),
        });
    }

    pub(crate) fn render_board_code_notice(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div().when_some(self.board_code.clone(), |notice, code| {
            let (text, reading) = match &code {
                BoardCode::Offer { name, .. } => (
                    format!(
                        "Save the code on {name} to this computer? Its program stops for a few seconds."
                    ),
                    false,
                ),
                BoardCode::Reading { name } => (format!("Reading the code on {name}…"), true),
                BoardCode::Done { message, .. } => (message.clone(), false),
            };
            let row = h_flex()
                .gap_2()
                .flex_wrap()
                .when(reading, |row| row.child(Spinner::new().small()))
                .child(div().flex_1().min_w_0().text_sm().child(text));
            let row = match code {
                BoardCode::Offer { key, .. } => row
                    .child(
                        Button::new("board-code-save")
                            .label("Save code")
                            .outline()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| this.save_board_code(cx))),
                    )
                    .when(can_remember(&key), |row| {
                        row.child(
                            Button::new("board-code-always")
                                .label("Always for this board")
                                .outline()
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_save_code(&key, true, cx);
                                    this.save_board_code(cx);
                                })),
                        )
                    })
                    .child(dismiss("Not now", cx)),
                BoardCode::Reading { .. } => row,
                BoardCode::Done { folder, .. } => row
                    .when_some(folder, |row, folder| {
                        row.child(
                            Button::new("board-code-open")
                                .label("Open project")
                                .outline()
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.save_all_files();
                                    this.pending_open_path = Some(folder.clone());
                                    this.board_code = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(dismiss("Dismiss", cx)),
            };
            notice
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(row)
        })
    }
}

fn dismiss(label: &'static str, cx: &mut Context<Workspace>) -> impl IntoElement {
    Button::new("board-code-dismiss")
        .label(SharedString::from(label))
        .ghost()
        .small()
        .on_click(cx.listener(|this, _, _, cx| {
            this.board_code = None;
            cx.notify();
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_news_is_announced() {
        let result = |status: &str, field: &str, names: &[&str]| json!({"status":status,"changes":{field:names}});
        let quiet = result("same", "pull", &[]);
        assert_eq!(outcome("Pico", &quiet, true), None);
        assert!(outcome("Pico", &quiet, false).unwrap().contains("saved"));
        let conflict = result(
            "conflicts",
            "conflicts",
            &["a.py", "b.py", "c.py", "d.py", "e.py"],
        );
        let text = outcome("Pico", &conflict, true).unwrap();
        assert!(
            text.contains("your copy was kept: a.py, b.py, c.py and 2 more"),
            "{text}"
        );
        assert!(!can_remember("/dev/cu.usbserial-2120"));
    }
}
