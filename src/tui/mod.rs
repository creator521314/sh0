//! TUI 前端（ratatui + crossterm）。
//!
//! M1 的布局遵循需求 FR-3.1：左侧主机树 + 顶部标签栏 + 主区终端 + 底部状态栏。
//! 每个标签页在**本地**持有一份 `sh0::term::Screen`——daemon 只推字节流过来，
//! 渲染在自己进程里做，避免每帧跨进程传整个网格。

pub mod app;
pub mod clipboard;
pub mod file_dialog;
pub mod files;
pub mod highlight;
pub mod hosts;
pub mod palette;
pub mod render;
pub mod theme;

pub use self::app::{
    App, Drag, Focus, Tab, TabHit, TabSegment, TabTarget, View, dispatch_key, run, should_handle_key,
};
pub use self::highlight::Highlighter;
pub use self::hosts::{HostForm, HostTree};
pub use self::palette::Palette;
pub use self::theme::Theme;
