//! 三平台配置/数据/运行时目录解析（需求 FR-9.1）

use std::path::PathBuf;

use crate::store::error::{Result, StoreError};

/// 应用名，同时决定配置目录名
pub const APP_NAME: &str = "sh0";

#[derive(Debug, Clone)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Paths {
    pub fn discover() -> Result<Self> {
        let config_dir = Self::roaming_dir()?.join(APP_NAME);
        let data_dir = Self::roaming_dir()?.join(APP_NAME);
        let runtime_dir = data_dir.join("run");
        Ok(Self {
            config_dir,
            data_dir,
            runtime_dir,
        })
    }

    /// Roaming 配置目录。
    ///
    /// 正常走 `dirs::config_dir()`（SHGetKnownFolderPath）。但 Windows 上它依赖
    /// 注册表里 `%USERPROFILE%\AppData\Roaming` 的展开，**USERPROFILE 被重定向的
    /// 进程会解析失败**（最小复现：`USERPROFILE=x dirs::config_dir() == None`），
    /// 这也是 `tests/cli.rs` 用临时目录隔离配置时必炸的原因。此时退回
    /// `%USERPROFILE%\AppData\Roaming` 手动展开——与 Known Folder 指向一致，
    /// 正常环境不受影响。
    fn roaming_dir() -> Result<PathBuf> {
        if let Some(dir) = dirs::config_dir() {
            return Ok(dir);
        }
        #[cfg(target_os = "windows")]
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let profile = PathBuf::from(profile);
            if profile.is_absolute() {
                return Ok(profile.join("AppData").join("Roaming"));
            }
        }
        Err(StoreError::NoConfigDir)
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn hosts_file(&self) -> PathBuf {
        self.config_dir.join("hosts.toml")
    }

    /// known_hosts 走独立文件，格式与 OpenSSH 兼容（需求 FR-1.8）
    pub fn known_hosts(&self) -> PathBuf {
        self.data_dir.join("known_hosts")
    }

    /// daemon 监听地址与鉴权令牌，仅本机可读
    pub fn daemon_info(&self) -> PathBuf {
        self.runtime_dir.join("daemon.json")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.runtime_dir.join("sh0.pid")
    }

    /// 后台 daemon 的日志。后台进程没有控制台，不落盘的话出错时完全无迹可寻。
    ///
    /// 由 tracing 写入，按大小轮转（FR-8.5）：`daemon.log` / `.1` / `.2`……
    pub fn daemon_log(&self) -> PathBuf {
        self.runtime_dir.join("daemon.log")
    }

    /// TUI 的日志。TUI 占着整屏，任何 stdout/stderr 日志都会把界面打花，
    /// 所以 `sh0 tui` 的 tracing 输出单独落这里。
    pub fn tui_log(&self) -> PathBuf {
        self.runtime_dir.join("tui.log")
    }

    /// 兜底日志：进程启动早期（tracing 还没接管）的 stdout/stderr 与 panic。
    ///
    /// 与 `daemon_log` 分开是因为这边是**覆盖写**、每次启动归零，
    /// 而那边是追加 + 轮转。混在一个文件里会互相截断。
    pub fn daemon_boot_log(&self) -> PathBuf {
        self.runtime_dir.join("daemon.boot.log")
    }

    /// 审计库（SQLite 单文件，需求 FR-9.2：与配置同目录 → 放 data_dir）
    pub fn audit_db(&self) -> PathBuf {
        self.data_dir.join("audit.db")
    }

    /// 终端输出正则高亮规则（可选；缺省时首次 TUI 启动会生成默认文件）
    pub fn highlight_file(&self) -> PathBuf {
        self.config_dir.join("highlight.toml")
    }

    /// 凭据加密 vault（钥匙串不可用时的回落，需求 FR-1.6 / FR-1.7）
    pub fn vault_file(&self) -> PathBuf {
        self.data_dir.join("creds.vault")
    }

    /// vault 的本地数据密钥（0600）。与 vault 分离存放，
    /// 让 daemon 在没有主密码、没有 TTY 的情况下也能解密（见 creds.rs）。
    pub fn cred_key(&self) -> PathBuf {
        self.data_dir.join("creds.key")
    }

    /// 目录不存在时创建（幂等）
    pub fn ensure_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.config_dir)?;
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(&self.runtime_dir)?;
        Ok(())
    }
}
