//! Anode: a native hardware programming IDE built with GPUI Kit.

pub mod agent;
pub mod assets;
pub mod hardware_client;
pub use anode_core::boards;
pub use anode_core::device;
pub use anode_core::esp;
pub use anode_core::hardware;
pub(crate) mod panels;
pub use anode_core::profiles;
pub use anode_core::project;
pub(crate) mod recovery;
pub use anode_core::repl;
pub mod settings;
pub(crate) mod terminal;
pub mod theme;
pub use anode_core::toolchain;
pub mod views;
pub mod workspace_state;

pub use panels::{Tool, ToolGroup};
pub use workspace_state::{LogEntry, LogKind, OpenTab, Workspace};
