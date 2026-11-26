//! sh0 —— 轻量级跨平台 TUI SSH/SFTP 连接管理工具。
//!
//! 单 crate 多模块：`core` 是领域模型与编排，`term` 终端仿真，`ssh` 传输，
//! `store` 持久化，`ipc` 进程间协议，`ai` 结构化命令层，`tui` 前端，`cli` 入口。
//! 模块之间单向依赖，方向见 docs/architecture.md §2。

pub mod ai;
pub mod cli;
pub mod core;
pub mod ipc;
pub mod ssh;
pub mod store;
pub mod term;
pub mod tui;
