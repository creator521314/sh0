//! TOML 配置与持久化层。
//!
//! M0 落地配置层（TOML）；M2 引入 SQLite 审计库（`db`）与凭据存储
//! （`creds`：OS 钥匙串 + 本地 data-key 加密 vault 双后端）。

pub mod config;
pub mod creds;
pub mod db;
pub mod error;
pub mod highlight;
pub mod import;
pub mod log;
pub mod paths;

pub use self::config::{AppConfig, AuditConfig, HostsFile, LimitsConfig, RiskConfig, Store, CONFIG_VERSION};
pub use self::creds::{CredentialStatus, CredentialStore, MASTER_PASSWORD_ENV};
pub use self::db::{
    AuditDb, AuditFilter, AuditRecord, BatchResultRow, BatchRunDetail, BatchRunRecord,
    BatchRunSummary, redact,
};
pub use self::error::{Result, StoreError};
pub use self::highlight::{
    BUILTIN_SCHEMES, DEFAULT_HIGHLIGHT_TOML, HighlightColor, HighlightRule, HighlightStyle,
    builtin_highlight_schemes, default_highlight_rules, load_or_init_schemes,
};
pub use self::import::{
    ImportReport, ImportSource, ImportedHost, import_xsh_dir, merge_into, parse_ssh_config, parse_xsh,
};
pub use self::log::{LogConfig, RotatingFileWriter, prune_old_logs, rotate_file};
pub use self::paths::{Paths, APP_NAME};
