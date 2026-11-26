//! 常驻 daemon：全部会话的唯一持有者（架构文档 §1.1）
//!
//! M1 的变化：会话编排从"这里手写循环"换成 `sh0::core::session::spawn_session`。
//! 这一层现在只剩三件事——把配置翻译成 `SessionConfig`、把会话事件转成 IPC 事件、
//! 以及方法分发。状态机与重连逻辑都在 core 里，可独立单测。
//!
//! M2 的变化：本文件长出 `exec` / `log` 两组方法（AI 接口的核心），
//! 并持有风险引擎、审计库、确认令牌与速率限制器。exec 的纯逻辑
//! （哨兵截取、令牌、限速）在 `exec.rs`，可单测。

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::RwLock;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::core::session::{SessionConfig, SessionEvent, SessionHandle, spawn_session};
use crate::core::sftp::{SftpClient, SftpError, SftpResult};
use crate::core::{
    Host, RiskEngine, RiskLevel, SessionSnapshot, SessionState, TransportFactory, new_session_id,
};
use crate::ipc::protocol::{DaemonInfo, ErrorBody, events, methods};
use crate::ipc::{EventHub, Handler, ServerMsg, serve};
use crate::ssh::session::RusshFactory;
use crate::store::{
    AppConfig, AuditDb, AuditFilter, AuditRecord, BatchResultRow, BatchRunRecord,
    CredentialStore, Store,
};
use crate::term::{GridView, MemoryBudget};

use crate::cli::exec::{
    BatchRequest, ConfirmStore, ExecData, ExecMode, ExecRequest, PendingConfirm, RateLimiter,
    exec_sentinel_on, parse_batch_request, truncate_output,
};

/// 保留多少个已结束会话的快照，供事后查询
const RECENT_LIMIT: usize = 32;

/// 确认令牌有效期（FR-7.4：无人值守时 AI 拿着 token 二次调用）
const CONFIRM_TTL_SECS: u64 = 300;

/// 广播态（FR-5.1）。
///
/// `targets` 为空表示"全部已打开会话"——这是最常用的广播语义：
/// 新开的标签自动加入，不必维护名单；TUI 里再逐台取消勾选做例外。
#[derive(Debug, Default, Clone)]
struct Broadcast {
    enabled: bool,
    /// 参与广播的会话 id；空 = 全部
    targets: BTreeSet<String>,
}

impl Broadcast {
    fn json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "all": self.targets.is_empty(),
            "sessions": self.targets.iter().cloned().collect::<Vec<_>>(),
        })
    }
}

pub struct DaemonState {
    sessions: Mutex<HashMap<String, SessionHandle>>,
    /// 已结束会话的最后一份快照，只查不写
    recent: Mutex<VecDeque<SessionSnapshot>>,
    hub: EventHub,
    store: Arc<Store>,
    /// 全局配置。`RwLock` 是因为它支持热重载（FR-9.3）：改完 config.toml
    /// 不用重启 daemon。读的地方取一份快照即可，AppConfig 很小。
    cfg: RwLock<AppConfig>,
    factory: Arc<dyn TransportFactory>,
    budget: Option<MemoryBudget>,
    shutdown: Mutex<Option<oneshot::Sender<()>>>,
    /// 风险引擎（内置 + 用户规则，FR-7）。可替换：risk.toml 改完要热重载
    engine: RwLock<Arc<RiskEngine>>,
    /// 审计库；None = 关闭或打开失败
    audit: Option<Arc<AuditDb>>,
    /// 待确认令牌（FR-7.4）
    confirms: ConfirmStore,
    /// 单 actor 每分钟 exec 上限（FR-7.7）
    rate: RateLimiter,
    /// 广播开关与参与会话（FR-5.1）
    broadcast: Mutex<Broadcast>,
    /// 凭据存储（钥匙串 / 本地 data-key vault）。TUI 通过 IPC 写入，
    /// 同时作为 `VaultResolver` 的后端供 SSH 认证取值。
    creds: Option<Arc<CredentialStore>>,
    /// 最近一次请求时间：daemon 空闲自退出的依据（TUI 会定期 ping 保活）
    last_request: std::sync::Mutex<Instant>,
    /// 正在处理中的请求数：长时间 exec 期间不能被空闲回收掐断
    in_flight: AtomicUsize,
}

/// `call` 的 RAII 计数：函数从任一路径返回都会减一
struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl DaemonState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<Store>,
        cfg: AppConfig,
        hub: EventHub,
        factory: Arc<dyn TransportFactory>,
        engine: Arc<RiskEngine>,
        audit: Option<Arc<AuditDb>>,
        creds: Option<Arc<CredentialStore>>,
    ) -> (Arc<Self>, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let budget = if cfg.memory_budget_mb == 0 {
            None
        } else {
            Some(MemoryBudget::new(cfg.memory_budget_mb * 1024 * 1024))
        };
        let state = Arc::new(Self {
            sessions: Mutex::new(HashMap::new()),
            recent: Mutex::new(VecDeque::new()),
            hub,
            store,
            cfg: RwLock::new(cfg),
            factory,
            budget,
            shutdown: Mutex::new(Some(tx)),
            engine: RwLock::new(engine),
            audit,
            confirms: ConfirmStore::new(),
            rate: RateLimiter::new(),
            broadcast: Mutex::new(Broadcast::default()),
            creds,
            last_request: std::sync::Mutex::new(Instant::now()),
            in_flight: AtomicUsize::new(0),
        });
        (state, rx)
    }

    /// 空闲时长（最近一次 IPC 请求距今）
    pub fn idle_for(&self) -> Duration {
        self.last_request.lock().unwrap().elapsed()
    }

    /// 当前活跃会话数（空闲回收要看它）
    pub async fn session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    /// 正在处理中的请求数
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// 请求优雅退出（空闲回收 / 隐藏的 daemon stop 都走这里）
    pub async fn request_shutdown(&self) {
        if let Some(tx) = self.shutdown.lock().await.take() {
            let _ = tx.send(());
        }
    }

    fn session_config(&self, cols: u16, rows: u16) -> SessionConfig {
        // 配置可能被热重载过，这里取一份快照（AppConfig 很小，克隆成本可忽略）
        let cfg = self.cfg.read().unwrap().clone();
        let r = &cfg.reconnect;
        SessionConfig {
            cols,
            rows,
            scrollback_lines: cfg.scrollback_lines,
            reconnect: crate::core::session::ReconnectPolicy {
                base: Duration::from_millis(r.base_ms),
                max_delay: Duration::from_millis(r.max_delay_ms),
                max_attempts: r.max_attempts,
                jitter: r.jitter,
            },
            budget: self.budget.clone(),
            mark_reconnect: r.mark,
        }
    }

    async fn open(
        &self,
        selector: &str,
        cols: u16,
        rows: u16,
    ) -> std::result::Result<SessionHandle, ErrorBody> {
        let host = self.store.find_host(selector).map_err(|e| ErrorBody {
            code: "host_not_found".into(),
            message: e.to_string(),
            data: None,
        })?;

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let cfg = self.session_config(cols, rows);
        let handle = spawn_session(host.clone(), self.factory.clone(), cfg, ev_tx);
        let id = handle.id.clone();

        // 会话事件 → IPC 广播
        let hub = self.hub.clone();
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                let msg = match ev {
                    SessionEvent::Output { session, data } => {
                        ServerMsg::event(events::OUTPUT, Some(session), json!({ "data": data }))
                    }
                    SessionEvent::StateChanged { session, state } => ServerMsg::event(
                        events::STATE,
                        Some(session),
                        json!({ "state": state.as_str() }),
                    ),
                    SessionEvent::Reconnected { session, attempt } => ServerMsg::event(
                        events::RECONNECTED,
                        Some(session),
                        json!({ "attempt": attempt }),
                    ),
                    SessionEvent::Closed { session, reason } => {
                        ServerMsg::event(events::CLOSED, Some(session), json!({ "reason": reason }))
                    }
                };
                hub.emit(msg);
            }
        });

        self.sessions
            .lock()
            .await
            .insert(id.clone(), handle.clone());
        Ok(handle)
    }

    async fn close(&self, selector: &str) -> std::result::Result<Value, ErrorBody> {
        let mut sessions = self.sessions.lock().await;

        if selector == "*" {
            let n = sessions.len();
            for (id, h) in sessions.drain() {
                let _ = h.close().await;
                self.hub.emit(ServerMsg::event(
                    events::CLOSED,
                    Some(id),
                    json!({ "reason": "closed by request" }),
                ));
            }
            return Ok(json!({ "closed": n }));
        }

        let h = sessions.remove(selector).ok_or_else(|| ErrorBody {
            code: "session_unavailable".into(),
            message: format!("会话 {selector} 不存在"),
            data: None,
        })?;
        let _ = h.close().await;
        // 与 reap_closed 一样留一份快照，否则关闭之后就再也查不到它了
        let mut recent = self.recent.lock().await;
        if recent.len() >= RECENT_LIMIT {
            recent.pop_front();
        }
        recent.push_back(h.snapshot().await);
        self.hub.emit(ServerMsg::event(
            events::CLOSED,
            Some(h.id.clone()),
            json!({ "reason": "closed by request" }),
        ));
        Ok(json!({ "closed": 1 }))
    }

    /// 会话结束（Closed）后从表里摘掉，避免列表里堆积僵尸条目。
    ///
    /// 摘掉前把快照转存到 `recent`：会话一旦消失，`session status` 就无从
    /// 回答"它为什么没了"，而这是 AI 调用时最常见的疑问。
    async fn reap_closed(&self) {
        let mut sessions = self.sessions.lock().await;
        let mut gone = Vec::new();
        for (id, h) in sessions.iter() {
            if h.state().await == SessionState::Closed {
                gone.push(id.clone());
            }
        }
        for id in gone {
            let Some(h) = sessions.remove(&id) else {
                continue;
            };
            let mut recent = self.recent.lock().await;
            if recent.len() >= RECENT_LIMIT {
                recent.pop_front();
            }
            recent.push_back(h.snapshot().await);
        }
    }

    async fn snapshot_list(&self) -> Vec<SessionSnapshot> {
        // 已结束的会话不再出现在列表里，否则 TUI 的标签栏会越积越多
        self.reap_closed().await;
        let sessions = self.sessions.lock().await;
        let mut out = Vec::with_capacity(sessions.len());
        for h in sessions.values() {
            out.push(h.snapshot().await);
        }
        out
    }

    // -----------------------------------------------------------------------
    // 审计（FR-8）
    // -----------------------------------------------------------------------

    /// 写一条审计记录。库没开时静默跳过（tracing 仍在）。
    fn audit(&self, rec: AuditRecord) {
        let Some(db) = &self.audit else {
            return;
        };
        if let Err(e) = db.record(&rec) {
            tracing::warn!("审计写入失败: {e}");
        }
    }

    // -----------------------------------------------------------------------
    // SFTP（FR-4.x / FR-6.6，M4）
    // -----------------------------------------------------------------------

    /// 取一个 SFTP 客户端：给了会话就**复用它的连接**，否则按主机一键式建连。
    ///
    /// 复用连接是 FR-4.1 的硬要求——同一条 TCP 上另开一个 channel，
    /// 而不是为一次 `ls` 再握手一遍。
    async fn sftp_for(
        &self,
        params: &Value,
    ) -> std::result::Result<(Box<dyn SftpClient>, String, Option<String>), ErrorBody> {
        let session = params
            .get("session")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let host = params
            .get("host")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        match (session, host) {
            (Some(sid), _) => {
                let h = {
                    let sessions = self.sessions.lock().await;
                    sessions.get(sid).cloned().ok_or_else(|| ErrorBody {
                        code: "session_unavailable".into(),
                        message: format!("会话 {sid} 不存在"),
                        data: None,
                    })?
                };
                // 会话侧的错误只有"会话没了"与"能力不支持"两种，都归到
                // 会话不可用：对调用方来说两条路一样——换条路或先连上。
                let c = h.sftp().await.map_err(|e| ErrorBody {
                    code: "session_unavailable".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                Ok((c, h.host.name.clone(), Some(sid.to_string())))
            }
            (None, Some(sel)) => {
                let h = self.store.find_host(sel).map_err(|e| ErrorBody {
                    code: "host_not_found".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                let c = self.factory.open_sftp(&h).await.map_err(|e| ErrorBody {
                    code: sftp_transport_code(&e).into(),
                    message: e.to_string(),
                    data: None,
                })?;
                Ok((c, h.name.clone(), None))
            }
            _ => Err(ErrorBody {
                code: "invalid_args".into(),
                message: "需要 session 或 host 之一".into(),
                data: None,
            }),
        }
    }

    /// 每个 file.* 分支的收口：审计 + 错误映射。
    ///
    /// 集中在一个地方是为了不漏审计——文件操作同样要能回溯"谁改了哪个文件"。
    fn file_done<T>(
        &self,
        params: &Value,
        action: &str,
        detail: &str,
        host: &str,
        sid: Option<&str>,
        r: SftpResult<T>,
    ) -> std::result::Result<T, ErrorBody> {
        match r {
            Ok(v) => {
                self.audit_file(params, action, detail, host, sid, None);
                Ok(v)
            }
            Err(e) => {
                let msg = e.to_string();
                self.audit_file(params, action, detail, host, sid, Some(&msg));
                Err(sftp_err(e))
            }
        }
    }

    fn audit_file(
        &self,
        params: &Value,
        action: &str,
        detail: &str,
        host: &str,
        sid: Option<&str>,
        error: Option<&str>,
    ) {
        self.audit(AuditRecord {
            ts: now_rfc3339(),
            trace_id: params
                .get("trace_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            session_id: sid.map(str::to_string),
            host_name: Some(host.to_string()),
            actor: params
                .get("actor")
                .and_then(|v| v.as_str())
                .unwrap_or("tui")
                .to_string(),
            action: action.to_string(),
            // 路径记在 command 列：审计只有一个"目标"列，单开一列反而难检索
            command: Some(detail.to_string()),
            risk: None,
            decision: Some(
                if error.is_some() {
                    "failed"
                } else {
                    "executed"
                }
                .into(),
            ),
            exit_code: None,
            duration_ms: None,
            truncated: false,
            error: error.map(str::to_string),
            stdout: None,
            stderr: None,
        });
    }

    // -----------------------------------------------------------------------
    // exec（FR-6.4 / FR-6.8 / FR-7）
    // -----------------------------------------------------------------------

    /// exec.run 的参数解析与校验（不执行）
    fn parse_exec_request(&self, params: &Value) -> std::result::Result<ExecRequest, ErrorBody> {
        // 配置可能被热重载过，这里取一份快照（AppConfig 很小，克隆成本可忽略）
        let cfg = self.cfg.read().unwrap().clone();
        let session = params
            .get("session")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let host = params
            .get("host")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if session.is_none() && host.is_none() {
            return Err(ErrorBody {
                code: "invalid_args".into(),
                message: "需要 --session <id> 或 --host <选择器>".into(),
                data: None,
            });
        }
        let cmd = params
            .get("cmd")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if cmd.trim().is_empty() {
            return Err(ErrorBody {
                code: "invalid_args".into(),
                message: "命令不能为空".into(),
                data: None,
            });
        }
        let mode = match params.get("mode").and_then(|v| v.as_str()) {
            Some(m) => ExecMode::parse(m).ok_or_else(|| ErrorBody {
                code: "invalid_args".into(),
                message: format!("未知 mode: {m}（可选 shell / exec）"),
                data: None,
            })?,
            None => ExecMode::Shell,
        };
        let timeout_secs = params
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .map(|ms| ms / 1000)
            .unwrap_or(cfg.limits.exec_timeout_secs)
            .clamp(1, 3600);
        let max_output_bytes = params
            .get("max_output_bytes")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or(cfg.limits.max_output_bytes)
            .clamp(1024, 16 * 1024 * 1024);

        Ok(ExecRequest {
            session,
            host,
            cmd,
            timeout: Duration::from_secs(timeout_secs),
            max_output_bytes,
            mode,
            actor: params
                .get("actor")
                .and_then(|v| v.as_str())
                .unwrap_or("ai")
                .to_string(),
            trace_id: params
                .get("trace_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        })
    }

    /// exec.run 主入口。返回 Ok(data) 或带错误码的失败。
    ///
    /// 注意 `timeout` 走 Ok(data) 返回——AI 需要看到部分输出，
    /// 退出码由 `sh0-ai` 依据 data 内容映射（架构文档 §6.3）。
    async fn exec_run(&self, params: &Value) -> std::result::Result<ExecData, ErrorBody> {
        let dry_run = params
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let yes = params.get("yes").and_then(|v| v.as_bool()).unwrap_or(false);
        let token = params
            .get("confirm_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let req = self.parse_exec_request(params)?;

        // 1) 风险判定（在一切之前：deny 的命令连会话都不该建）
        let host = match (&req.session, &req.host) {
            (Some(sid), _) => self
                .sessions
                .lock()
                .await
                .get(sid)
                .map(|h| h.host.clone())
                .ok_or_else(|| ErrorBody {
                    code: "session_unavailable".into(),
                    message: format!("会话 {sid} 不存在"),
                    data: None,
                })?,
            (None, Some(sel)) => self.store.find_host(sel).map_err(|e| ErrorBody {
                code: "host_not_found".into(),
                message: e.to_string(),
                data: None,
            })?,
            _ => unreachable!("parse_exec_request 已保证二者其一存在"),
        };
        let assessment = self.engine.read().unwrap().assess(&req.cmd).capped(host.risk_cap);

        // 2) dry-run：只判定不执行（AI 自检用）
        if dry_run {
            return Ok(ExecData {
                session_id: req.session.clone(),
                host: host.name.clone(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 0,
                truncated: false,
                mode: req.mode,
                risk: assessment.level,
                timeout: false,
            });
        }

        // 3) 三档分流
        match assessment.level {
            RiskLevel::Deny => {
                self.audit(AuditRecord {
                    ts: now_rfc3339(),
                    trace_id: req.trace_id.clone(),
                    session_id: req.session.clone(),
                    host_name: Some(host.name.clone()),
                    actor: req.actor.clone(),
                    action: "exec.run".into(),
                    command: Some(req.cmd.clone()),
                    risk: Some("deny".into()),
                    decision: Some("denied".into()),
                    exit_code: None,
                    duration_ms: None,
                    truncated: false,
                    error: assessment.reason.clone(),
                    stdout: None,
                    stderr: None,
                });
                Err(ErrorBody {
                    code: "risk_denied".into(),
                    message: format!(
                        "命令命中禁止规则: {}",
                        assessment.reason.as_deref().unwrap_or("未说明")
                    ),
                    data: None,
                })
            }
            RiskLevel::Confirm => {
                if let Some(t) = token {
                    // 带令牌：一次性消费；令牌与调用不匹配时拒绝（防挪用）
                    match self.confirms.take(&t) {
                        Some(p) if p.req.session == req.session && p.req.cmd == req.cmd => {
                            self.exec_after_risk(&req, &host.name, assessment.level, true)
                                .await
                        }
                        Some(_) => Err(ErrorBody {
                            code: "invalid_args".into(),
                            message: "确认令牌与本次调用不匹配（会话或命令不同）".into(),
                            data: None,
                        }),
                        None => Err(ErrorBody {
                            code: "invalid_args".into(),
                            message: "确认令牌无效或已过期，请重新发起调用".into(),
                            data: None,
                        }),
                    }
                } else if yes {
                    self.exec_after_risk(&req, &host.name, assessment.level, true)
                        .await
                } else {
                    // 无人值守：签发令牌并广播给可能在场的 TUI（FR-7.4）
                    let t = format!("cf_{}", new_session_id());
                    self.confirms.insert(
                        t.clone(),
                        PendingConfirm {
                            req: req.clone(),
                            host_name: host.name.clone(),
                            risk: RiskLevel::Confirm,
                            reason: assessment.reason.clone(),
                            expires_at: Instant::now() + Duration::from_secs(CONFIRM_TTL_SECS),
                            batch: None,
                        },
                    );
                    self.audit(AuditRecord {
                        ts: now_rfc3339(),
                        trace_id: req.trace_id.clone(),
                        session_id: req.session.clone(),
                        host_name: Some(host.name.clone()),
                        actor: req.actor.clone(),
                        action: "exec.run".into(),
                        command: Some(req.cmd.clone()),
                        risk: Some("confirm".into()),
                        decision: Some("needs_confirmation".into()),
                        exit_code: None,
                        duration_ms: None,
                        truncated: false,
                        error: assessment.reason.clone(),
                        stdout: None,
                        stderr: None,
                    });
                    self.hub.emit(ServerMsg::event(
                        events::CONFIRM_REQUESTED,
                        req.session.clone(),
                        json!({
                            "token": t,
                            "host": host.name,
                            "command": req.cmd,
                            "risk": "confirm",
                            "reason": assessment.reason,
                        }),
                    ));
                    // 无人值守：错误信封里必须带回令牌（AC-6）——
                    // `sh0 ai` 是一次性进程，收不到广播事件，拿不到令牌就永远无法二次确认
                    Err(ErrorBody {
                        code: "needs_confirmation".into(),
                        message: format!(
                            "命令需确认后执行: {}",
                            assessment.reason.as_deref().unwrap_or("命中确认规则")
                        ),
                        data: Some(json!({
                            "confirm_token": t,
                            "host": host.name,
                            "command": req.cmd,
                            "risk": "confirm",
                            "reason": assessment.reason,
                            "expires_in_secs": CONFIRM_TTL_SECS,
                        })),
                    })
                }
            }
            RiskLevel::Auto => {
                self.exec_after_risk(&req, &host.name, assessment.level, false)
                    .await
            }
        }
    }

    /// 风险已放行后的公共路径：限速 → 执行 → 审计
    async fn exec_after_risk(
        &self,
        req: &ExecRequest,
        host_name: &str,
        risk: RiskLevel,
        // 是否经人工放行（令牌确认或 `--yes`）：审计要能区分"判定就放行"与"人拍板过"
        confirmed: bool,
    ) -> std::result::Result<ExecData, ErrorBody> {
        // 配置可能被热重载过，这里取一份快照（AppConfig 很小，克隆成本可忽略）
        let cfg = self.cfg.read().unwrap().clone();
        // 速率限制（FR-7.7）：超限的调用不执行、不审计（避免刷屏）
        let limit = cfg.limits.rate_limit_per_min;
        if !self.rate.check(&req.actor, limit) {
            return Err(ErrorBody {
                code: "rate_limited".into(),
                message: format!(
                    "actor {actor} 超出每分钟 {limit} 次的上限",
                    actor = req.actor
                ),
                data: None,
            });
        }

        let started = Instant::now();
        let result = self.exec_execute(req, host_name).await;
        let duration_ms = started.elapsed().as_millis() as i64;

        match result {
            Ok(mut data) => {
                data.risk = risk;
                self.audit(AuditRecord {
                    ts: now_rfc3339(),
                    trace_id: req.trace_id.clone(),
                    session_id: data.session_id.clone(),
                    host_name: Some(data.host.clone()),
                    actor: req.actor.clone(),
                    action: "exec.run".into(),
                    command: Some(req.cmd.clone()),
                    risk: Some(risk_str(risk)),
                    decision: Some(if data.timeout {
                        "timeout".into()
                    } else if confirmed {
                        "confirmed".into()
                    } else {
                        "executed".into()
                    }),
                    exit_code: data.exit_code,
                    duration_ms: Some(duration_ms),
                    truncated: data.truncated,
                    error: None,
                    stdout: Some(data.stdout.clone()),
                    stderr: Some(data.stderr.clone()),
                });
                Ok(data)
            }
            Err(e) => {
                self.audit(AuditRecord {
                    ts: now_rfc3339(),
                    trace_id: req.trace_id.clone(),
                    session_id: req.session.clone(),
                    host_name: Some(host_name.to_string()),
                    actor: req.actor.clone(),
                    action: "exec.run".into(),
                    command: Some(req.cmd.clone()),
                    risk: Some(risk_str(risk)),
                    decision: Some("failed".into()),
                    exit_code: None,
                    duration_ms: Some(duration_ms),
                    truncated: false,
                    error: Some(e.message.clone()),
                    stdout: None,
                    stderr: None,
                });
                Err(e)
            }
        }
    }

    /// 真正把命令跑起来。`Err` 只用于"根本没跑成"（会话不可用、建连失败）；
    /// 跑成了但结果不理想（非零退出码、超时截断）走 Ok(data)。
    async fn exec_execute(
        &self,
        req: &ExecRequest,
        host_name: &str,
    ) -> std::result::Result<ExecData, ErrorBody> {
        match req.mode {
            ExecMode::Exec => self.exec_via_channel(req).await,
            ExecMode::Shell => self.exec_via_shell(req, host_name).await,
        }
    }

    /// exec channel 模式：一次连接一条命令，不碰会话表
    async fn exec_via_channel(
        &self,
        req: &ExecRequest,
    ) -> std::result::Result<ExecData, ErrorBody> {
        let host = match &req.host {
            Some(sel) => self.store.find_host(sel).map_err(|e| ErrorBody {
                code: "host_not_found".into(),
                message: e.to_string(),
                data: None,
            })?,
            None => {
                // 只给了 session：从会话里反查主机
                let sid = req.session.clone().unwrap_or_default();
                let sessions = self.sessions.lock().await;
                sessions
                    .get(&sid)
                    .map(|h| h.host.clone())
                    .ok_or_else(|| ErrorBody {
                        code: "session_unavailable".into(),
                        message: format!("会话 {sid} 不存在"),
                        data: None,
                    })?
            }
        };
        let started = Instant::now();
        let out = self
            .factory
            .exec(&host, &req.cmd, req.timeout)
            .await
            .map_err(|e| ErrorBody {
                code: "internal".into(),
                message: format!("exec channel 失败: {e}"),
                data: None,
            })?;
        let (stdout, stderr, truncated) =
            truncate_output(out.stdout, out.stderr, req.max_output_bytes);
        let timed_out = started.elapsed() >= req.timeout && out.exit_code.is_none();
        Ok(ExecData {
            session_id: req.session.clone(),
            host: host.name,
            exit_code: out.exit_code,
            stdout,
            stderr,
            duration_ms: started.elapsed().as_millis() as i64,
            truncated,
            mode: ExecMode::Exec,
            risk: RiskLevel::Auto,
            timeout: timed_out,
        })
    }

    /// shell 哨兵模式：在会话的交互 shell 上跑命令，靠哨兵行判断结束
    async fn exec_via_shell(
        &self,
        req: &ExecRequest,
        host_name: &str,
    ) -> std::result::Result<ExecData, ErrorBody> {
        // 配置可能被热重载过，这里取一份快照（AppConfig 很小，克隆成本可忽略）
        let cfg = self.cfg.read().unwrap().clone();
        // 1) 找到（或临时建立）会话
        let (handle, oneshot) = match &req.session {
            Some(sid) => {
                let sessions = self.sessions.lock().await;
                let h = sessions.get(sid).cloned().ok_or_else(|| ErrorBody {
                    code: "session_unavailable".into(),
                    message: format!("会话 {sid} 不存在"),
                    data: None,
                })?;
                drop(sessions);
                // 重连期间不排队执行——命令会在恢复后延迟跑，语义全错
                // （架构文档 §9：返回 session_unavailable，让调用方决定重试）
                if h.state().await != SessionState::Ready {
                    return Err(ErrorBody {
                        code: "session_unavailable".into(),
                        message: format!(
                            "会话 {sid} 当前状态为 {}，不能执行命令",
                            h.state().await.as_str()
                        ),
                        data: None,
                    });
                }
                (h, false)
            }
            None => {
                // 一键式调用（FR-6.8）：自动建连 → 执行 → 关闭
                let sel = req.host.clone().unwrap_or_default();
                let h = self.open(&sel, cfg.cols, cfg.rows).await?;
                (h, true)
            }
        };

        let result = self.exec_sentinel(&handle, req, host_name).await;
        if oneshot {
            // 一次性会话执行完就关，别在表里堆积
            let _ = self.close(&handle.id).await;
        }
        result
    }

    /// 哨兵回显法本体：纯逻辑在 `exec.rs::exec_sentinel_on`
    /// （批量执行要在并发任务里复用它，那里拿不到 `&self`）
    async fn exec_sentinel(
        &self,
        handle: &SessionHandle,
        req: &ExecRequest,
        host_name: &str,
    ) -> std::result::Result<ExecData, ErrorBody> {
        exec_sentinel_on(handle, &req.cmd, req.timeout, req.max_output_bytes, host_name)
            .await
            .map_err(|e| ErrorBody {
                code: e.code,
                message: e.message,
                data: None,
            })
    }

    /// exec.confirm：有人值守时 TUI 弹窗的应答入口（FR-7.4）
    async fn exec_confirm(&self, params: &Value) -> std::result::Result<Value, ErrorBody> {
        let token = params
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let approve = params
            .get("approve")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let Some(pending) = self.confirms.take(&token) else {
            return Err(ErrorBody {
                code: "invalid_args".into(),
                message: "确认令牌无效或已过期".into(),
                data: None,
            });
        };

        if !approve {
            self.hub.emit(ServerMsg::event(
                events::CONFIRM_RESOLVED,
                pending.req.session.clone(),
                json!({ "token": token, "approved": false, "summary": "用户拒绝了该命令" }),
            ));
            return Ok(json!({ "approved": false }));
        }

        // 批准 → 用令牌里存的原始请求直接执行
        let req = pending.req.clone();
        let started = Instant::now();
        let result = self.exec_execute(&req, &pending.host_name).await;
        let duration_ms = started.elapsed().as_millis() as i64;

        let (summary, ok) = match &result {
            Ok(data) => (
                format!(
                    "exit {:?} · {}ms{}",
                    data.exit_code,
                    duration_ms,
                    if data.truncated { " · 已截断" } else { "" }
                ),
                true,
            ),
            Err(e) => (e.message.clone(), false),
        };
        // 审计：确认决策与执行结果落在同一条流水上
        {
            let (exit_code, truncated, error, decision) = match &result {
                Ok(d) => (
                    d.exit_code,
                    d.truncated,
                    None,
                    if d.timeout { "timeout" } else { "confirmed" },
                ),
                Err(e) => (None, false, Some(e.message.clone()), "failed"),
            };
            self.audit(AuditRecord {
                ts: now_rfc3339(),
                trace_id: req.trace_id.clone(),
                session_id: req.session.clone(),
                host_name: Some(pending.host_name.clone()),
                actor: req.actor.clone(),
                action: "exec.confirm".into(),
                command: Some(req.cmd.clone()),
                risk: Some(risk_str(pending.risk)),
                decision: Some(decision.into()),
                exit_code,
                duration_ms: Some(duration_ms),
                truncated,
                error,
                stdout: result.as_ref().ok().map(|d| d.stdout.clone()),
                stderr: result.as_ref().ok().map(|d| d.stderr.clone()),
            });
        }
        self.hub.emit(ServerMsg::event(
            events::CONFIRM_RESOLVED,
            req.session.clone(),
            json!({ "token": token, "approved": true, "ok": ok, "summary": summary }),
        ));

        match result {
            Ok(data) => Ok(json!(data)),
            Err(e) => Err(e),
        }
    }

    /// log.query（FR-8.4）
    async fn log_query(&self, params: &Value) -> std::result::Result<Value, ErrorBody> {
        let Some(db) = &self.audit else {
            return Err(ErrorBody {
                code: "internal".into(),
                message: "审计未启用（config.toml 的 audit.enabled = false）".into(),
                data: None,
            });
        };
        let filter = AuditFilter {
            host: params
                .get("host")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            session: params
                .get("session")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            actor: params
                .get("actor")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            risk: params
                .get("risk")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            since: params
                .get("since")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            limit: params
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize),
        };
        let records = db.query(&filter).map_err(|e| ErrorBody {
            code: "internal".into(),
            message: e.to_string(),
            data: None,
        })?;
        Ok(json!({ "records": records, "count": records.len() }))
    }

    // ---- M3 · 广播（FR-5.1）----

    /// broadcast.set：改开关与参与名单。
    ///
    /// 只给 `enabled` 就只改开关；给了 `sessions` 就整体覆盖名单
    /// （空数组 = 回到"全部会话"）。两者都不给等价于查询。
    async fn broadcast_set(&self, params: &Value) -> std::result::Result<Value, ErrorBody> {
        let mut b = self.broadcast.lock().await;
        if let Some(v) = params.get("enabled").and_then(|v| v.as_bool()) {
            b.enabled = v;
        }
        if let Some(list) = params.get("sessions").and_then(|v| v.as_array()) {
            b.targets = list
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        Ok(b.json())
    }

    /// 重新读取 config.toml / risk.toml（FR-9.3 配置热重载）。
    ///
    /// hosts.toml 不用管——`find_host` / `select_hosts` 每次都现读文件，改完即生效。
    /// 返回 `(是否有变化, 给人看的提示)`。
    ///
    /// 有意不放宽的部分：`keepalive`、`term`、`cols/rows`、`memory_budget`、
    /// `audit` 开关都是建连接时就已经用掉的，改了只能等下次建会话 / 重启 daemon。
    pub fn reload_config(&self) -> std::result::Result<(bool, String), ErrorBody> {
        let fresh = self
            .store
            .load_config()
            .map_err(|e| ErrorBody {
                code: "config_invalid".into(),
                message: format!("config.toml 解析失败，已保留旧配置：{e}"),
                data: None,
            })?;
        let old = self.cfg.read().unwrap().clone();
        let old_v = serde_json::to_value(&old).unwrap_or_default();
        let new_v = serde_json::to_value(&fresh).unwrap_or_default();
        if old_v == new_v {
            return Ok((false, "配置无变化".into()));
        }

        // 规则文件跟着重载：risk.toml 是"改一条就能拦住下一句"的东西，
        // 让它等重启等于没拦住
        let user_rules = self
            .store
            .load_risk_rules(&fresh.risk.rules_file)
            .unwrap_or_else(|e| {
                tracing::warn!("风险规则文件解析失败（{e}），沿用内置规则");
                Vec::new()
            });
        let mut engine = RiskEngine::builtin().with_user_rules(&user_rules);
        engine.default_level = fresh.risk.unmatched;
        *self.engine.write().unwrap() = Arc::new(engine);

        *self.cfg.write().unwrap() = fresh.clone();

        let mut note: Vec<&str> = Vec::new();
        for (k, msg) in RESTART_ONLY_KEYS {
            if old_v.pointer(&format!("/{}", k.replace('.', "/")))
                != new_v.pointer(&format!("/{}", k.replace('.', "/")))
            {
                note.push(msg);
            }
        }
        let note = if note.is_empty() {
            "已热重载：配置与风险规则即时生效".to_string()
        } else {
            format!(
                "已热重载，但 {} 需重启 daemon 才生效",
                note.join("、")
            )
        };
        tracing::info!("配置热重载：{note}");
        Ok((true, note))
    }

    async fn broadcast_status(&self) -> Value {
        self.broadcast.lock().await.json()
    }

    /// broadcast.send：对参与会话各发一份同样的输入。
    ///
    /// 目标三选一：显式 `sessions` > 已开启的广播名单 > 报错。
    /// 未开启广播就必须显式指定——免得 AI 误按一次键打进所有会话。
    async fn broadcast_send(&self, params: &Value) -> std::result::Result<Value, ErrorBody> {
        let data = params.get("data").and_then(|v| v.as_str()).unwrap_or("");
        if data.is_empty() {
            return Err(ErrorBody {
                code: "invalid_args".into(),
                message: "广播内容为空".into(),
                data: None,
            });
        }
        let explicit = params
            .get("sessions")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<BTreeSet<_>>()
            });
        let (enabled, targets) = {
            let b = self.broadcast.lock().await;
            (b.enabled, b.targets.clone())
        };
        let chosen = match explicit {
            Some(s) => Some(s),
            None if enabled => Some(targets),
            None => None,
        };
        let Some(set) = chosen else {
            return Err(ErrorBody {
                code: "invalid_args".into(),
                message: "广播未开启：先用 broadcast.set 打开，或用 sessions 显式指定目标".into(),
                data: None,
            });
        };

        // 先把句柄取出来再发：发送期间不该一直占着会话表锁
        let targets: Vec<(String, Option<SessionHandle>)> = {
            let sessions = self.sessions.lock().await;
            if set.is_empty() {
                sessions
                    .iter()
                    .map(|(k, v)| (k.clone(), Some(v.clone())))
                    .collect()
            } else {
                set.iter()
                    .map(|sid| (sid.clone(), sessions.get(sid).cloned()))
                    .collect()
            }
        };

        let mut sent = Vec::new();
        let mut failed = Vec::new();
        for (sid, maybe) in targets {
            match maybe {
                Some(h) => match h.send(data.as_bytes()).await {
                    Ok(()) => sent.push(sid),
                    Err(e) => failed.push(json!({ "session": sid, "error": e.to_string() })),
                },
                None => failed.push(json!({ "session": sid, "error": "会话不存在" })),
            }
        }

        let actor = params
            .get("actor")
            .and_then(|v| v.as_str())
            .unwrap_or("ai")
            .to_string();
        // 只记一条汇总：TUI 广播时每次按键都会走到这里，
        // 逐台落审计会把审计表刷爆（FR-8 的"可追溯"不该以写放大为代价）。
        self.audit(AuditRecord {
            ts: now_rfc3339(),
            trace_id: params
                .get("trace_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            session_id: None,
            host_name: Some(format!("broadcast×{}", sent.len())),
            actor,
            action: "broadcast.send".into(),
            command: Some(data.chars().take(512).collect()),
            risk: None,
            decision: Some(if failed.is_empty() {
                "sent".into()
            } else {
                "partial".into()
            }),
            exit_code: None,
            duration_ms: None,
            truncated: false,
            error: if failed.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&failed).unwrap_or_default())
            },
            stdout: None,
            stderr: None,
        });

        Ok(json!({
            "sent": sent.len(),
            "sessions": sent,
            "failed": failed,
        }))
    }

    // ---- M3 · 批量执行（FR-5.2 / FR-5.4 / FR-5.5）----

    /// batch.run：一组主机跑同一条命令。
    ///
    /// 与 exec.run 的差别：目标是一组主机、并发执行、逐台超时，
    /// 而风险判定与速率配额**整批只算一次**（FR-5.5）——
    /// 30 台各扣一次配额等于把批量直接判死。
    async fn batch_run(&self, params: &Value) -> std::result::Result<Value, ErrorBody> {
        // 配置可能被热重载过，这里取一份快照（AppConfig 很小，克隆成本可忽略）
        let cfg = self.cfg.read().unwrap().clone();
        let dry_run = params
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let yes = params.get("yes").and_then(|v| v.as_bool()).unwrap_or(false);
        let token = params
            .get("confirm_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let default_concurrency = if cfg.limits.batch_concurrency == 0 {
            16
        } else {
            cfg.limits.batch_concurrency
        };
        let req = parse_batch_request(
            params,
            cfg.limits.exec_timeout_secs,
            cfg.limits.max_output_bytes,
            default_concurrency,
        )
        .map_err(|e| ErrorBody {
            code: e.code,
            message: e.message,
            data: None,
        })?;

        let hosts = self.store.select_hosts(&req.selector).map_err(|e| ErrorBody {
            code: "host_not_found".into(),
            message: e.to_string(),
            data: None,
        })?;

        // 风险整批判一次：多台主机的 risk_cap 取最严（cap 越小越严，None 视为不限制）
        let cap: Option<RiskLevel> = hosts
            .iter()
            .map(|h| h.risk_cap.unwrap_or(RiskLevel::Deny))
            .min();
        let assessment = self.engine.read().unwrap().assess(&req.cmd).capped(cap);

        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "command": req.cmd,
                "risk": risk_str(assessment.level),
                "reason": assessment.reason,
                "total": hosts.len(),
                "concurrency": req.concurrency,
                "hosts": hosts.iter().map(|h| h.name.clone()).collect::<Vec<_>>(),
            }));
        }

        match assessment.level {
            RiskLevel::Deny => {
                self.audit(AuditRecord {
                    ts: now_rfc3339(),
                    trace_id: req.trace_id.clone(),
                    session_id: None,
                    host_name: Some(format!("batch×{}", hosts.len())),
                    actor: req.actor.clone(),
                    action: "batch.run".into(),
                    command: Some(req.cmd.clone()),
                    risk: Some("deny".into()),
                    decision: Some("denied".into()),
                    exit_code: None,
                    duration_ms: None,
                    truncated: false,
                    error: assessment.reason.clone(),
                    stdout: None,
                    stderr: None,
                });
                Err(ErrorBody {
                    code: "risk_denied".into(),
                    message: format!(
                        "命令命中禁止规则，整批拒绝: {}",
                        assessment.reason.as_deref().unwrap_or("未说明")
                    ),
                    data: None,
                })
            }
            RiskLevel::Confirm => {
                let mut approved = yes;
                if let Some(t) = token.as_deref() {
                    approved = match self.confirms.take(t) {
                        // 令牌里的批量请求必须与本次命令一致，防止令牌挪用
                        Some(p) if p.batch.as_ref().is_some_and(|b| b.cmd == req.cmd) => true,
                        Some(_) => {
                            return Err(ErrorBody {
                                code: "invalid_args".into(),
                                message: "确认令牌与本次调用不匹配（命令不同或不是批量请求）".into(),
                                data: None,
                            })
                        }
                        None => {
                            return Err(ErrorBody {
                                code: "invalid_args".into(),
                                message: "确认令牌无效或已过期，请重新发起调用".into(),
                                data: None,
                            })
                        }
                    };
                }
                if !approved {
                    let t = format!("cf_{}", new_session_id());
                    self.confirms.insert(
                        t.clone(),
                        PendingConfirm {
                            req: req.as_exec_request(),
                            host_name: format!("batch×{}", hosts.len()),
                            risk: RiskLevel::Confirm,
                            reason: assessment.reason.clone(),
                            expires_at: Instant::now() + Duration::from_secs(CONFIRM_TTL_SECS),
                            batch: Some(req.clone()),
                        },
                    );
                    self.audit(AuditRecord {
                        ts: now_rfc3339(),
                        trace_id: req.trace_id.clone(),
                        session_id: None,
                        host_name: Some(format!("batch×{}", hosts.len())),
                        actor: req.actor.clone(),
                        action: "batch.run".into(),
                        command: Some(req.cmd.clone()),
                        risk: Some("confirm".into()),
                        decision: Some("needs_confirmation".into()),
                        exit_code: None,
                        duration_ms: None,
                        truncated: false,
                        error: assessment.reason.clone(),
                        stdout: None,
                        stderr: None,
                    });
                    let host_names: Vec<String> = hosts.iter().map(|h| h.name.clone()).collect();
                    self.hub.emit(ServerMsg::event(
                        events::CONFIRM_REQUESTED,
                        None,
                        json!({
                            "token": t,
                            "host": format!("batch×{}", hosts.len()),
                            "command": req.cmd,
                            "risk": "confirm",
                            "reason": assessment.reason,
                        }),
                    ));
                    return Err(ErrorBody {
                        code: "needs_confirmation".into(),
                        message: format!(
                            "批量命令需确认后执行（{} 台）: {}",
                            hosts.len(),
                            assessment.reason.as_deref().unwrap_or("命中确认规则")
                        ),
                        data: Some(json!({
                            "confirm_token": t,
                            "hosts": host_names,
                            "command": req.cmd,
                            "risk": "confirm",
                            "reason": assessment.reason,
                            "expires_in_secs": CONFIRM_TTL_SECS,
                        })),
                    });
                }
                self.batch_execute(&req, &hosts, assessment.level, true)
                    .await
            }
            RiskLevel::Auto => {
                self.batch_execute(&req, &hosts, assessment.level, false)
                    .await
            }
        }
    }

    /// 风险放行后的并发执行：并发池 + 逐台超时 + 汇总
    async fn batch_execute(
        &self,
        req: &BatchRequest,
        hosts: &[Host],
        risk: RiskLevel,
        confirmed: bool,
    ) -> std::result::Result<Value, ErrorBody> {
        // 配置可能被热重载过，这里取一份快照（AppConfig 很小，克隆成本可忽略）
        let cfg = self.cfg.read().unwrap().clone();
        // 速率：整批算一次（FR-5.5）
        let limit = cfg.limits.rate_limit_per_min;
        if !self.rate.check(&req.actor, limit) {
            return Err(ErrorBody {
                code: "rate_limited".into(),
                message: format!(
                    "actor {actor} 超出每分钟 {limit} 次的上限",
                    actor = req.actor
                ),
                data: None,
            });
        }

        let started = Instant::now();
        let run_id = format!("br_{}", new_session_id());
        let concurrency = req.concurrency.max(1);
        let sem = Arc::new(Semaphore::new(concurrency));
        let cancelled = Arc::new(AtomicBool::new(false));

        let mut set: JoinSet<(usize, BatchOutcome)> = JoinSet::new();
        for (idx, host) in hosts.iter().enumerate() {
            let factory = self.factory.clone();
            let host = host.clone();
            let cmd = req.cmd.clone();
            let mode = req.mode;
            let timeout = req.timeout;
            let max_bytes = req.max_output_bytes;
            let fail_fast = req.fail_fast;
            let sem = sem.clone();
            let cancelled = cancelled.clone();
            let scfg = self.session_config(cfg.cols, cfg.rows);
            set.spawn(async move {
                // 并发闸门：信号量决定"同时在跑几台"（FR-5.4）
                let _permit = sem.acquire().await;
                if cancelled.load(Ordering::Relaxed) {
                    return (idx, BatchOutcome::Skipped);
                }
                let t0 = Instant::now();
                let r = match mode {
                    ExecMode::Exec => match factory.exec(&host, &cmd, timeout).await {
                        Ok(out) => {
                            let (stdout, stderr, truncated) =
                                truncate_output(out.stdout, out.stderr, max_bytes);
                            let timed_out = t0.elapsed() >= timeout && out.exit_code.is_none();
                            Ok(ExecData {
                                session_id: None,
                                host: host.name.clone(),
                                exit_code: out.exit_code,
                                stdout,
                                stderr,
                                duration_ms: t0.elapsed().as_millis() as i64,
                                truncated,
                                mode,
                                risk: RiskLevel::Auto,
                                timeout: timed_out,
                            })
                        }
                        Err(e) => Err(format!("{e}")),
                    },
                    ExecMode::Shell => {
                        // 一次性会话：不进会话表（批量不该污染 session.list）
                        let handle = spawn_oneshot_session(host.clone(), factory.clone(), scfg);
                        let r = exec_sentinel_on(&handle, &cmd, timeout, max_bytes, &host.name).await;
                        let _ = handle.close().await;
                        r.map_err(|e| e.message)
                    }
                };
                let outcome = match r {
                    Ok(d) => BatchOutcome::Done {
                        ok: d.exit_code.unwrap_or(0) == 0 && !d.timeout,
                        exit_code: d.exit_code,
                        stdout: d.stdout,
                        stderr: d.stderr,
                        duration_ms: d.duration_ms,
                        truncated: d.truncated,
                        timeout: d.timeout,
                        error: None,
                    },
                    Err(msg) => BatchOutcome::Done {
                        ok: false,
                        exit_code: None,
                        stdout: String::new(),
                        stderr: String::new(),
                        duration_ms: t0.elapsed().as_millis() as i64,
                        truncated: false,
                        timeout: false,
                        error: Some(msg),
                    },
                };
                // fail_fast：第一台失败就把其余还在排队的标记为跳过
                if fail_fast && !outcome.is_ok() {
                    cancelled.store(true, Ordering::Relaxed);
                }
                (idx, outcome)
            });
        }

        let mut slots: Vec<Option<BatchOutcome>> = (0..hosts.len()).map(|_| None).collect();
        let mut panicked = 0usize;
        while let Some(res) = set.join_next().await {
            match res {
                Ok((idx, o)) => slots[idx] = Some(o),
                Err(_) => panicked += 1,
            }
        }

        let results: Vec<Value> = hosts
            .iter()
            .zip(slots)
            .map(|(h, o)| o.unwrap_or(BatchOutcome::Skipped).to_json(&h.name))
            .collect();
        let ok_n = results
            .iter()
            .filter(|r| r["status"] == "ok")
            .count();
        let skipped_n = results
            .iter()
            .filter(|r| r["status"] == "skipped")
            .count();
        let failed_n = results.len() - ok_n - skipped_n;
        let duration_ms = started.elapsed().as_millis() as i64;

        let summary = if failed_n == 0 && panicked == 0 {
            None
        } else {
            let names: Vec<String> = results
                .iter()
                .filter(|r| r["status"] != "ok")
                .filter_map(|r| r["host"].as_str().map(str::to_string))
                .collect();
            Some(format!("{} 台未成功: {}", names.len(), names.join(", ")))
        };

        let decision = if failed_n > 0 || panicked > 0 {
            "partial"
        } else if confirmed {
            "confirmed"
        } else {
            "executed"
        };
        self.audit(AuditRecord {
            ts: now_rfc3339(),
            trace_id: req.trace_id.clone(),
            session_id: None,
            host_name: Some(format!("batch×{}", hosts.len())),
            actor: req.actor.clone(),
            action: "batch.run".into(),
            command: Some(req.cmd.clone()),
            risk: Some(risk_str(risk)),
            decision: Some(decision.into()),
            exit_code: None,
            duration_ms: Some(duration_ms),
            truncated: false,
            error: summary,
            stdout: None,
            stderr: None,
        });

        // 历史回看（OQ-5）：run_id 让"上次那批到底跑成什么样"可复查。
        // 落库失败只告警——批量已经跑完了，不该因为存档问题让调用方以为失败。
        if let Some(db) = &self.audit {
            let rec = BatchRunRecord {
                run_id: run_id.clone(),
                ts: now_rfc3339(),
                trace_id: req.trace_id.clone(),
                actor: req.actor.clone(),
                command: req.cmd.clone(),
                mode: req.mode.as_str().to_string(),
                risk: risk_str(risk),
                decision: decision.into(),
                concurrency,
                total: hosts.len(),
                ok: ok_n,
                failed: failed_n,
                skipped: skipped_n,
                duration_ms,
                results: results
                    .iter()
                    .map(|r| BatchResultRow {
                        host: r["host"].as_str().unwrap_or("").to_string(),
                        status: r["status"].as_str().unwrap_or("").to_string(),
                        exit_code: r["exit_code"].as_i64().map(|v| v as i32),
                        duration_ms: r["duration_ms"].as_i64().unwrap_or(0),
                        truncated: r["truncated"].as_bool().unwrap_or(false),
                        timeout: r["timeout"].as_bool().unwrap_or(false),
                        stdout: r["stdout"].as_str().unwrap_or("").to_string(),
                        error: r["error"].as_str().map(str::to_string),
                    })
                    .collect(),
            };
            if let Err(e) = db.record_batch(&rec) {
                tracing::warn!("批量历史落库失败（不影响本次结果）: {e}");
            }
        }

        Ok(json!({
            "run_id": run_id,
            "command": req.cmd,
            "mode": req.mode.as_str(),
            "risk": risk_str(risk),
            "concurrency": concurrency,
            "total": hosts.len(),
            "ok": ok_n,
            "failed": failed_n,
            "skipped": skipped_n,
            "duration_ms": duration_ms,
            "results": results,
        }))
    }

    /// batch.list：最近 N 次批量执行（OQ-5）
    async fn batch_list(&self, params: &Value) -> std::result::Result<Value, ErrorBody> {
        let Some(db) = &self.audit else {
            return Err(ErrorBody {
                code: "internal".into(),
                message: "批量历史未启用（config.toml 的 audit.enabled = false）".into(),
                data: None,
            });
        };
        let limit = params
            .get("limit")
            .and_then(|v| v.as_u64())
            .map(|n| (n as usize).clamp(1, 500))
            .unwrap_or(20);
        let runs = db.list_batch(limit).map_err(|e| ErrorBody {
            code: "internal".into(),
            message: e.to_string(),
            data: None,
        })?;
        Ok(json!({ "runs": runs, "count": runs.len() }))
    }

    /// batch.show：按 run_id 取完整明细
    async fn batch_show(&self, params: &Value) -> std::result::Result<Value, ErrorBody> {
        let Some(db) = &self.audit else {
            return Err(ErrorBody {
                code: "internal".into(),
                message: "批量历史未启用（config.toml 的 audit.enabled = false）".into(),
                data: None,
            });
        };
        let run_id = params
            .get("run_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ErrorBody {
                code: "invalid_args".into(),
                message: "缺少 run_id".into(),
                data: None,
            })?;
        let detail = db.get_batch(run_id).map_err(|e| ErrorBody {
            code: "internal".into(),
            message: e.to_string(),
            data: None,
        })?;
        match detail {
            Some(d) => Ok(json!(d)),
            None => Err(ErrorBody {
                code: "not_found".into(),
                message: format!("没有这次批量执行: {run_id}"),
                data: None,
            }),
        }
    }
}

/// 一台主机的批量结果
enum BatchOutcome {
    /// fail_fast 之后被跳过的
    Skipped,
    Done {
        ok: bool,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
        duration_ms: i64,
        truncated: bool,
        timeout: bool,
        error: Option<String>,
    },
}

impl BatchOutcome {
    fn is_ok(&self) -> bool {
        matches!(self, BatchOutcome::Done { ok: true, .. })
    }

    fn to_json(&self, host: &str) -> Value {
        match self {
            BatchOutcome::Skipped => json!({
                "host": host,
                "status": "skipped",
                "ok": false,
                "exit_code": Value::Null,
                "stdout": "",
                "stderr": "",
                "duration_ms": 0,
                "truncated": false,
                "timeout": false,
                "error": "fail_fast：前面的主机已失败，未执行",
            }),
            BatchOutcome::Done {
                ok,
                exit_code,
                stdout,
                stderr,
                duration_ms,
                truncated,
                timeout,
                error,
            } => {
                let status = if *timeout {
                    "timeout"
                } else if error.is_some() {
                    "error"
                } else if *ok {
                    "ok"
                } else {
                    "failed"
                };
                json!({
                    "host": host,
                    "status": status,
                    "ok": ok,
                    "exit_code": exit_code,
                    "stdout": stdout,
                    "stderr": stderr,
                    "duration_ms": duration_ms,
                    "truncated": truncated,
                    "timeout": timeout,
                    "error": error,
                })
            }
        }
    }
}

/// 不在会话表登记的一次性会话（批量 shell 模式用）。
///
/// 批量一次建几十条连接，若都塞进 `sessions`，`session.list` 会被临时会话淹没；
/// 事件无人订阅，但接收端必须有人读，否则 channel 会一直堆积。
fn spawn_oneshot_session(
    host: Host,
    factory: Arc<dyn TransportFactory>,
    cfg: SessionConfig,
) -> SessionHandle {
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let handle = spawn_session(host, factory, cfg, ev_tx);
    tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
    handle
}
fn risk_str(level: RiskLevel) -> String {
    match level {
        RiskLevel::Auto => "auto",
        RiskLevel::Confirm => "confirm",
        RiskLevel::Deny => "deny",
    }
    .to_string()
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// 取 file.* 的目标路径（必填）
fn file_path(params: &Value) -> std::result::Result<String, ErrorBody> {
    params
        .get("path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ErrorBody {
            code: "invalid_args".into(),
            message: "缺少 path 参数".into(),
            data: None,
        })
}

/// SFTP 错误 → IPC 错误码。能分的都分开：
/// "路径不存在"与"权限不足"对 AI 的下一步决策完全不同。
fn sftp_err(e: SftpError) -> ErrorBody {
    let code = match &e {
        SftpError::NotFound(_) => "not_found",
        SftpError::PermissionDenied(_) => "permission_denied",
        SftpError::TooLarge(_) => "too_large",
        SftpError::Disconnected(_) => "session_unavailable",
        // "能力缺失"不是调用方用错参数：让 AI 知道重试也没用
        SftpError::NotImplemented(_) => "not_implemented",
        _ => "internal",
    };
    ErrorBody {
        code: code.into(),
        message: e.to_string(),
        data: None,
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// `file.write` 的反向路径：把 base64 还原成字节（二进制上传用）
fn base64_decode(s: &str) -> std::result::Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| e.to_string())
}

/// 把 `GridView` 序列化成 JSON 值（`screen read --mode grid`）
fn grid_view_json(v: &GridView) -> Value {
    json!({
        "cols": v.cols,
        "rows": v.rows,
        "cursor": v.cursor,
        "lines": v.lines,
    })
}

/// 凭据类 IPC 的字符串参数校验
fn cred_arg(params: &Value, key: &str) -> std::result::Result<String, ErrorBody> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| ErrorBody {
            code: "invalid_args".into(),
            message: format!("缺少 {key} 参数"),
            data: None,
        })
}

#[async_trait]
impl Handler for DaemonState {
    async fn call(
        &self,
        method: &str,
        params: Value,
        _hub: &EventHub,
    ) -> std::result::Result<Value, ErrorBody> {
        // 任何请求都算「daemon 还有人用」——空闲回收靠它，TUI 会定期 ping。
        // in_flight 兜住长时间的 exec：请求没结束就绝不自动退出。
        *self.last_request.lock().unwrap() = Instant::now();
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        let _in_flight = InFlight(&self.in_flight);
        match method {
            methods::PING => Ok(json!({ "pong": true, "pid": std::process::id() })),

            // ---- TUI 凭据写入（AI 侧不暴露）----
            methods::CREDENTIAL_SET => {
                let service = cred_arg(&params, "service")?;
                let account = cred_arg(&params, "account")?;
                let value = cred_arg(&params, "value")?;
                let creds = self.creds.as_ref().ok_or_else(|| ErrorBody {
                    code: "credential_unavailable".into(),
                    message: "凭据存储不可用（钥匙串与 vault 都没打开）".into(),
                    data: None,
                })?;
                creds.set(&service, &account, &value).map_err(|e| ErrorBody {
                    code: "credential_unavailable".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                // 只回后端名，绝不回显 value
                Ok(json!({ "backend": creds.backend() }))
            }

            methods::CREDENTIAL_DELETE => {
                let service = cred_arg(&params, "service")?;
                let account = cred_arg(&params, "account")?;
                let creds = self.creds.as_ref().ok_or_else(|| ErrorBody {
                    code: "credential_unavailable".into(),
                    message: "凭据存储不可用".into(),
                    data: None,
                })?;
                let removed = creds.delete(&service, &account).map_err(|e| ErrorBody {
                    code: "credential_unavailable".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                Ok(json!({ "removed": removed }))
            }

            methods::CREDENTIAL_STATUS => {
                let st = self.creds.as_ref().map(|c| c.status());
                Ok(json!({
                    "available": st.is_some(),
                    "keyring_available": st.map(|s| s.keyring_available).unwrap_or(false),
                    "vault_ready": st.map(|s| s.vault_ready).unwrap_or(false),
                    "backend": st.map(|s| s.backend).unwrap_or("none"),
                }))
            }

            methods::SESSION_LIST => {
                let sessions = self.snapshot_list().await;
                Ok(json!({ "sessions": sessions }))
            }

            methods::SESSION_OPEN => {
                let host =
                    params
                        .get("host")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| ErrorBody {
                            code: "invalid_args".into(),
                            message: "缺少 host 参数".into(),
                            data: None,
                        })?;
                let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(120) as u16;
                let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(32) as u16;
                let handle = self.open(host, cols, rows).await?;
                let actor = params
                    .get("actor")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tui")
                    .to_string();
                self.audit(AuditRecord {
                    ts: now_rfc3339(),
                    trace_id: params
                        .get("trace_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    session_id: Some(handle.id.clone()),
                    host_name: Some(handle.host.name.clone()),
                    actor,
                    action: "session.open".into(),
                    command: None,
                    risk: None,
                    decision: Some("opened".into()),
                    exit_code: None,
                    duration_ms: None,
                    truncated: false,
                    error: None,
                    stdout: None,
                    stderr: None,
                });
                Ok(json!({
                    "id": handle.id,
                    "state": SessionState::Connecting.as_str(),
                    "host": handle.host.name,
                    "host_id": handle.host.id,
                }))
            }

            methods::SESSION_CLOSE => {
                let sid = params
                    .get("session")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| ErrorBody {
                        code: "invalid_args".into(),
                        message: "缺少 session 参数".into(),
                        data: None,
                    })?;
                let data = self.close(sid).await?;
                let actor = params
                    .get("actor")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tui")
                    .to_string();
                self.audit(AuditRecord {
                    ts: now_rfc3339(),
                    trace_id: params
                        .get("trace_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    session_id: Some(sid.to_string()),
                    host_name: None,
                    actor,
                    action: "session.close".into(),
                    command: None,
                    risk: None,
                    decision: Some("closed".into()),
                    exit_code: None,
                    duration_ms: None,
                    truncated: false,
                    error: None,
                    stdout: None,
                    stderr: None,
                });
                Ok(data)
            }

            methods::SESSION_STATUS => {
                let sid = params.get("session").and_then(|v| v.as_str()).unwrap_or("");
                let sessions = self.snapshot_list().await;
                if let Some(s) = sessions.into_iter().find(|s| s.id == sid) {
                    return Ok(json!(s));
                }
                // 活跃列表里没有：可能是已结束的会话（结束原因在 last_error 里）
                let recent = self.recent.lock().await;
                match recent.iter().rev().find(|s| s.id == sid) {
                    Some(s) => Ok(json!(s)),
                    None => Err(ErrorBody {
                        code: "session_unavailable".into(),
                        message: format!("会话 {sid} 不存在"),
                        data: None,
                    }),
                }
            }

            methods::SESSION_RECONNECT => {
                let sid = params.get("session").and_then(|v| v.as_str()).unwrap_or("");
                let sessions = self.sessions.lock().await;
                let h = sessions.get(sid).ok_or_else(|| ErrorBody {
                    code: "session_unavailable".into(),
                    message: format!("会话 {sid} 不存在"),
                    data: None,
                })?;
                h.reconnect().await.map_err(|e| ErrorBody {
                    code: "internal".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                Ok(json!({ "reconnecting": true }))
            }

            methods::SESSION_CLEAR => {
                let sid = params.get("session").and_then(|v| v.as_str()).unwrap_or("");
                let sessions = self.sessions.lock().await;
                let h = sessions.get(sid).ok_or_else(|| ErrorBody {
                    code: "session_unavailable".into(),
                    message: format!("会话 {sid} 不存在"),
                    data: None,
                })?;
                h.clear().await.map_err(|e| ErrorBody {
                    code: "internal".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                Ok(json!({ "cleared": true }))
            }

            methods::SCREEN_READ => {
                let sid = params.get("session").and_then(|v| v.as_str()).unwrap_or("");
                let with_scrollback = params
                    .get("scrollback")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let mode = params
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("plain");
                let lines_limit = params
                    .get("lines")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);

                let sessions = self.sessions.lock().await;
                let h = sessions.get(sid).ok_or_else(|| ErrorBody {
                    code: "session_unavailable".into(),
                    message: format!("会话 {sid} 不存在"),
                    data: None,
                })?;
                let screen = h.screen();
                let s = screen.lock().await;
                let data = match mode {
                    "grid" => {
                        let mut v = s.grid_view();
                        if let Some(n) = lines_limit
                            && v.lines.len() > n
                        {
                            v.lines = v.lines.split_off(v.lines.len() - n);
                        }
                        grid_view_json(&v)
                    }
                    _ => {
                        let text = s.plain_text(with_scrollback);
                        let text = match lines_limit {
                            Some(n) => {
                                let all: Vec<&str> = text.lines().collect();
                                let start = all.len().saturating_sub(n);
                                all[start..].join("\n")
                            }
                            None => text,
                        };
                        json!({ "text": text, "scrollback": with_scrollback })
                    }
                };
                Ok(data)
            }

            methods::INPUT_SEND => {
                let sid = params.get("session").and_then(|v| v.as_str()).unwrap_or("");
                let data = params.get("data").and_then(|v| v.as_str()).unwrap_or("");
                let (h, host_name) = {
                    let sessions = self.sessions.lock().await;
                    let h = sessions.get(sid).cloned().ok_or_else(|| ErrorBody {
                        code: "session_unavailable".into(),
                        message: format!("会话 {sid} 不存在"),
                        data: None,
                    })?;
                    (h.clone(), h.host.name.clone())
                };
                h.send(data.as_bytes()).await.map_err(|e| ErrorBody {
                    code: "internal".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                let actor = params
                    .get("actor")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tui")
                    .to_string();
                self.audit(AuditRecord {
                    ts: now_rfc3339(),
                    trace_id: params
                        .get("trace_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    session_id: Some(sid.to_string()),
                    host_name: Some(host_name),
                    actor,
                    action: "input.send".into(),
                    command: None,
                    risk: None,
                    decision: Some("sent".into()),
                    exit_code: None,
                    duration_ms: None,
                    truncated: false,
                    error: None,
                    stdout: None,
                    stderr: None,
                });
                Ok(json!({ "sent": data.len() }))
            }

            methods::RESIZE => {
                let sid = params.get("session").and_then(|v| v.as_str()).unwrap_or("");
                let cols = params.get("cols").and_then(|v| v.as_u64()).unwrap_or(120) as u16;
                let rows = params.get("rows").and_then(|v| v.as_u64()).unwrap_or(32) as u16;
                let sessions = self.sessions.lock().await;
                let h = sessions.get(sid).ok_or_else(|| ErrorBody {
                    code: "session_unavailable".into(),
                    message: format!("会话 {sid} 不存在"),
                    data: None,
                })?;
                h.resize(cols, rows).await.map_err(|e| ErrorBody {
                    code: "internal".into(),
                    message: e.to_string(),
                    data: None,
                })?;
                Ok(json!({ "cols": cols, "rows": rows }))
            }

            methods::EXEC_RUN => self.exec_run(&params).await.map(|d| json!(d)),

            methods::EXEC_CONFIRM => self.exec_confirm(&params).await,

            methods::LOG_QUERY => self.log_query(&params).await,

            // ---- M3 · 广播（FR-5.1）----
            methods::BROADCAST_SET => self.broadcast_set(&params).await,
            methods::BROADCAST_STATUS => Ok(self.broadcast_status().await),
            methods::BROADCAST_SEND => self.broadcast_send(&params).await,
            methods::BATCH_RUN => self.batch_run(&params).await,
            methods::BATCH_LIST => self.batch_list(&params).await,
            methods::BATCH_SHOW => self.batch_show(&params).await,

            // ---- M5 · 配置热重载（FR-9.3）----
            methods::CONFIG_RELOAD => {
                let (changed, note) = self.reload_config()?;
                Ok(json!({ "changed": changed, "note": note }))
            }
            methods::CONFIG_GET => {
                let cfg = self.cfg.read().unwrap().clone();
                Ok(json!({ "config": cfg }))
            }

            // ---- M4 · SFTP（FR-4.x / FR-6.6）----
            methods::FILE_LIST => {
                let path = file_path(&params)?;
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                // 先规范化：让返回的路径（以及条目里的 path）是绝对路径。
                // 否则 UI 用 `.` 起步会得到 `./foo/./bar`，审计里也跟着糊掉。
                // 规范化失败不该挡下列目录（比如权限不足），退回原路径。
                let resolved = sftp
                    .canonicalize(&path)
                    .await
                    .unwrap_or_else(|_| path.clone());
                let r = sftp.list(&resolved).await;
                let _ = sftp.close().await;
                let entries = self.file_done(
                    &params,
                    "file.list",
                    &resolved,
                    &host_name,
                    sid.as_deref(),
                    r,
                )?;
                Ok(json!({ "path": resolved, "host": host_name, "entries": entries }))
            }

            methods::FILE_STAT => {
                let path = file_path(&params)?;
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let r = sftp.stat(&path).await;
                let _ = sftp.close().await;
                let entry =
                    self.file_done(&params, "file.stat", &path, &host_name, sid.as_deref(), r)?;
                Ok(json!({ "path": path, "host": host_name, "entry": entry }))
            }

            methods::FILE_READ => {
                let path = file_path(&params)?;
                let max_bytes = params
                    .get("max_bytes")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1024 * 1024) as usize;
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let r = sftp.read(&path, max_bytes).await;
                let _ = sftp.close().await;
                let bytes =
                    self.file_done(&params, "file.read", &path, &host_name, sid.as_deref(), r)?;
                let size = bytes.len();
                // 文本直接给内容，二进制给 base64：AI 拿乱码当文本会静默出错
                Ok(match String::from_utf8(bytes) {
                    Ok(s) => json!({
                        "path": path, "host": host_name, "size": size,
                        "encoding": "utf8", "content": s,
                    }),
                    Err(e) => json!({
                        "path": path, "host": host_name, "size": size,
                        "encoding": "base64",
                        "content": base64_encode(&e.into_bytes()),
                    }),
                })
            }

            methods::FILE_WRITE => {
                let path = file_path(&params)?;
                // 文本可以直接给；二进制走 base64，否则 JSON 里塞不下也没法校验
                let encoding = params
                    .get("encoding")
                    .and_then(|v| v.as_str())
                    .unwrap_or("utf8");
                let data = params.get("data").and_then(|v| v.as_str()).unwrap_or("");
                let bytes = match encoding {
                    "utf8" => data.as_bytes().to_vec(),
                    "base64" => base64_decode(data).map_err(|e| ErrorBody {
                        code: "invalid_args".into(),
                        message: format!("data 不是合法 base64：{e}"),
                        data: None,
                    })?,
                    other => {
                        return Err(ErrorBody {
                            code: "invalid_args".into(),
                            message: format!("未知 encoding `{other}`，可选 utf8 / base64"),
                            data: None,
                        })
                    }
                };
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let n = bytes.len();
                let r = sftp.write(&path, &bytes).await;
                let _ = sftp.close().await;
                self.file_done(&params, "file.write", &path, &host_name, sid.as_deref(), r)?;
                Ok(json!({ "path": path, "host": host_name, "bytes": n, "encoding": encoding }))
            }

            // 分块读：传输队列按块拉，UI 才有字节级进度可显示。
            // 审计只在第一块落一条——每块都记会把审计表刷爆，
            // 而"谁读了哪个文件"这件事第一块就已经说清楚了。
            methods::FILE_READ_RANGE => {
                let path = file_path(&params)?;
                let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
                let len = params.get("len").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let r = sftp.read_range(&path, offset, len).await;
                let _ = sftp.close().await;
                let bytes = if offset == 0 {
                    self.file_done(&params, "file.read", &path, &host_name, sid.as_deref(), r)?
                } else {
                    r.map_err(sftp_err)?
                };
                let size = bytes.len();
                // 与 file.read 一致：文本给内容，二进制给 base64
                Ok(match String::from_utf8(bytes) {
                    Ok(s) => json!({
                        "path": path, "host": host_name, "size": size,
                        "encoding": "utf8", "content": s,
                    }),
                    Err(e) => json!({
                        "path": path, "host": host_name, "size": size,
                        "encoding": "base64",
                        "content": base64_encode(&e.into_bytes()),
                    }),
                })
            }

            methods::FILE_WRITE_AT => {
                let path = file_path(&params)?;
                let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
                let encoding = params
                    .get("encoding")
                    .and_then(|v| v.as_str())
                    .unwrap_or("utf8");
                let data = params.get("data").and_then(|v| v.as_str()).unwrap_or("");
                let bytes = match encoding {
                    "utf8" => data.as_bytes().to_vec(),
                    "base64" => base64_decode(data).map_err(|e| ErrorBody {
                        code: "invalid_args".into(),
                        message: format!("data 不是合法 base64：{e}"),
                        data: None,
                    })?,
                    other => {
                        return Err(ErrorBody {
                            code: "invalid_args".into(),
                            message: format!("未知 encoding `{other}`，可选 utf8 / base64"),
                            data: None,
                        })
                    }
                };
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let n = bytes.len();
                let r = sftp.write_at(&path, offset, &bytes).await;
                let _ = sftp.close().await;
                if offset == 0 {
                    // 首块：记"要写这个文件"；后续块不再重复记
                    self.file_done(&params, "file.write", &path, &host_name, sid.as_deref(), r)?;
                } else {
                    r.map_err(sftp_err)?;
                }
                Ok(json!({
                    "path": path, "host": host_name, "bytes": n,
                    "offset": offset, "encoding": encoding,
                }))
            }

            methods::FILE_MKDIR => {
                let path = file_path(&params)?;
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let r = sftp.mkdir(&path).await;
                let _ = sftp.close().await;
                self.file_done(&params, "file.mkdir", &path, &host_name, sid.as_deref(), r)?;
                Ok(json!({ "path": path, "host": host_name }))
            }

            methods::FILE_REMOVE => {
                let path = file_path(&params)?;
                let is_dir = params.get("dir").and_then(|v| v.as_bool()).unwrap_or(false);
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let r = if is_dir {
                    sftp.remove_dir(&path).await
                } else {
                    sftp.remove_file(&path).await
                };
                let _ = sftp.close().await;
                self.file_done(&params, "file.remove", &path, &host_name, sid.as_deref(), r)?;
                Ok(json!({ "path": path, "host": host_name, "dir": is_dir }))
            }

            methods::FILE_RENAME => {
                let from = params
                    .get("from")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorBody {
                        code: "invalid_args".into(),
                        message: "缺少 from 参数".into(),
                        data: None,
                    })?
                    .to_string();
                let to = params
                    .get("to")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ErrorBody {
                        code: "invalid_args".into(),
                        message: "缺少 to 参数".into(),
                        data: None,
                    })?
                    .to_string();
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let r = sftp.rename(&from, &to).await;
                let _ = sftp.close().await;
                self.file_done(
                    &params,
                    "file.rename",
                    &format!("{from} -> {to}"),
                    &host_name,
                    sid.as_deref(),
                    r,
                )?;
                Ok(json!({ "from": from, "to": to, "host": host_name }))
            }

            methods::FILE_CHMOD => {
                let path = file_path(&params)?;
                let mode = params
                    .get("mode")
                    .and_then(|v| v.as_u64())
                    .ok_or_else(|| ErrorBody {
                        code: "invalid_args".into(),
                        message: "缺少 mode 参数".into(),
                        data: None,
                    })? as u32;
                let (sftp, host_name, sid) = self.sftp_for(&params).await?;
                let r = sftp.chmod(&path, mode).await;
                let _ = sftp.close().await;
                self.file_done(&params, "file.chmod", &path, &host_name, sid.as_deref(), r)?;
                Ok(json!({ "path": path, "host": host_name, "mode": mode }))
            }

            methods::SHUTDOWN => {
                // 先优雅关闭所有会话，再退出
                self.close("*").await?;
                self.reap_closed().await;
                if let Some(tx) = self.shutdown.lock().await.take() {
                    let _ = tx.send(());
                }
                Ok(json!({ "ok": true }))
            }

            other => Err(ErrorBody {
                code: "invalid_args".into(),
                message: format!("未知方法 {other}"),
                data: None,
            }),
        }
    }
}

/// 传输层错误 → IPC 错误码。
///
/// "服务端不支持 SFTP"与"连接断了"对 AI 的下一步完全不同：
/// 前者重试一万次也没用，后者值得重连一次。
fn sftp_transport_code(e: &crate::core::transport::TransportError) -> &'static str {
    match e {
        crate::core::transport::TransportError::NotImplemented(_) => "not_implemented",
        _ => "session_unavailable",
    }
}

/// 改了必须重启才生效的配置项（热重载提示用）
const RESTART_ONLY_KEYS: [(&str, &str); 6] = [
    ("term", "term"),
    ("keepalive_secs", "keepalive_secs"),
    ("cols", "cols"),
    ("rows", "rows"),
    ("memory_budget_mb", "memory_budget_mb"),
    ("audit.enabled", "audit.enabled"),
];

/// M2 组件装配：风险引擎 + 审计库。run_foreground 与契约测试共用，
/// 保证测试验的就是生产装配（而不是另起一套宽松配置）。
fn assemble_m2(store: &Store, cfg: &AppConfig) -> (Arc<RiskEngine>, Option<Arc<AuditDb>>) {
    let user_rules = store
        .load_risk_rules(&cfg.risk.rules_file)
        .unwrap_or_else(|e| {
            tracing::warn!("风险规则文件解析失败（{e}），本次使用内置规则");
            Vec::new()
        });
    let mut engine = RiskEngine::builtin().with_user_rules(&user_rules);
    engine.default_level = cfg.risk.unmatched;
    let audit = if cfg.audit.enabled {
        match AuditDb::open(
            &store.paths().audit_db(),
            cfg.audit.archive_output,
            cfg.audit.retention_days,
            cfg.audit.max_db_mb,
        ) {
            Ok(db) => Some(Arc::new(db)),
            Err(e) => {
                tracing::warn!(
                    "审计库打开失败（{}），AI 动作将不落库: {e}",
                    store.paths().audit_db().display()
                );
                None
            }
        }
    } else {
        None
    };
    (Arc::new(engine), audit)
}

/// 前台运行 daemon，直到收到 shutdown 或 Ctrl+C
pub async fn run_foreground(
    store: Arc<Store>,
    cfg: AppConfig,
    background: bool,
) -> anyhow::Result<()> {
    let paths = store.paths().clone();
    let known_hosts = paths.known_hosts();

    // 先探一个空闲端口，写 daemon.json 后再正式监听
    let probe = TcpListener::bind("127.0.0.1:0").await?;
    let addr: SocketAddr = probe.local_addr()?;
    drop(probe);

    let token = new_session_id();
    let info = DaemonInfo {
        pid: std::process::id(),
        addr: addr.to_string(),
        token: token.clone(),
        started_at: chrono::Utc::now().to_rfc3339(),
    };
    // daemon.json 里有 IPC 令牌；M6 起它还能触发凭据写入，必须仅本用户可读
    write_runtime_file(&paths.daemon_info(), &serde_json::to_string_pretty(&info)?)?;
    write_runtime_file(&paths.pid_file(), &info.pid.to_string())?;

    tracing::info!("daemon 已启动 pid={} addr={}", info.pid, info.addr);

    let hub = EventHub::new();

    // ---- M2 组件装配 ----
    // 1) 凭据存储（钥匙串 / vault）→ SSH 工厂的秘密解析后端
    let creds = match CredentialStore::open(&paths) {
        Ok(c) => Some(Arc::new(c)),
        Err(e) => {
            tracing::warn!("凭据存储打开失败，钥匙串/vault 不可用: {e}");
            None
        }
    };
    let mut factory = RusshFactory::new(&known_hosts, cfg.keepalive_secs, cfg.term.clone());
    if let Some(c) = &creds {
        factory = factory.with_resolver(Arc::new(crate::cli::creds_bridge::VaultResolver {
            store: c.clone(),
        }));
    }
    let factory: Arc<dyn TransportFactory> = Arc::new(factory);

    // 2) 风险引擎 + 3) 审计库
    let (engine, audit) = assemble_m2(&store, &cfg);

    let (state, shutdown_rx) =
        DaemonState::new(store, cfg, hub.clone(), factory, engine, audit, creds);

    // 配置文件监视：改完 config.toml 不必重启（FR-9.3）。
    // 用 mtime 轮询而不是 inotify——跨平台要三套实现，而这里 2 秒一次
    // 的 stat 开销可以忽略，换来的是零额外依赖。
    let watcher = {
        let state = state.clone();
        tokio::spawn(async move {
            let mut last = state.store.config_mtime();
            let mut tick = tokio::time::interval(Duration::from_secs(2));
            loop {
                tick.tick().await;
                let now = state.store.config_mtime();
                if now == last {
                    continue;
                }
                last = now;
                match state.reload_config() {
                    Ok((true, note)) => tracing::info!("检测到配置变更：{note}"),
                    Ok((false, _)) => {}
                    Err(e) => tracing::warn!("配置重载失败：{}", e.message),
                }
            }
        })
    };

    // 空闲自退出（M6）：TUI 每 30s ping 一次保活；TUI 退出后若既没有会话、
    // 也没有新请求，5 分钟后 daemon 自己收工，用户不再需要 `daemon stop`。
    let idle = {
        let state = state.clone();
        tokio::spawn(async move {
            const IDLE_EXIT_SECS: u64 = 300;
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tick.tick().await;
                if state.session_count().await == 0
                    && state.in_flight() == 0
                    && state.idle_for() >= Duration::from_secs(IDLE_EXIT_SECS)
                {
                    tracing::info!("daemon 空闲超过 {IDLE_EXIT_SECS}s，自动退出");
                    state.request_shutdown().await;
                    break;
                }
            }
        })
    };

    // 后台模式下进程没有控制台，注册 ctrl_c 会立即就绪、导致 daemon 启动即退出。
    // 因此只在手动前台运行时才监听 Ctrl+C；后台一律通过 shutdown 方法优雅停止。
    if background {
        tokio::select! {
            res = serve(addr, token, state, hub) => {
                res?;
            }
            _ = shutdown_rx => {
                tracing::info!("收到 shutdown 指令，正在退出");
            }
        }
    } else {
        tokio::select! {
            res = serve(addr, token, state, hub) => {
                res?;
            }
            _ = shutdown_rx => {
                tracing::info!("收到 shutdown 指令，正在退出");
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("收到 Ctrl+C，正在退出");
            }
        }
    }
    idle.abort();
    watcher.abort();

    let _ = std::fs::remove_file(paths.daemon_info());
    let _ = std::fs::remove_file(paths.pid_file());
    Ok(())
}

/// 写运行时文件并收紧权限（daemon.json 含 IPC 令牌）
fn write_runtime_file(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    std::fs::write(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// 契约测试入口：注入 MockFactory，在随机回环端口起一个**完整装配**的 daemon。
///
/// 与 run_foreground 共用 assemble_m2，区别只有两点：传输层是假的、
/// 不写 daemon.json/pid 文件（测试用临时目录，避免和真实 daemon 的发现机制互相干扰）。
/// 返回监听地址、鉴权令牌和停止开关——调用方 drop/触发 stop_tx 即收线。
pub async fn run_for_test(
    store: Arc<Store>,
    cfg: AppConfig,
    factory: Arc<dyn TransportFactory>,
) -> anyhow::Result<(SocketAddr, String, oneshot::Sender<()>)> {
    run_for_test_with_creds(store, cfg, factory, None).await
}

/// 带凭据存储的测试入口（`credential.*` 契约测试用）。
pub async fn run_for_test_with_creds(
    store: Arc<Store>,
    cfg: AppConfig,
    factory: Arc<dyn TransportFactory>,
    creds: Option<Arc<CredentialStore>>,
) -> anyhow::Result<(SocketAddr, String, oneshot::Sender<()>)> {
    let (engine, audit) = assemble_m2(&store, &cfg);
    let hub = EventHub::new();
    let (state, shutdown_rx) =
        DaemonState::new(store, cfg, hub.clone(), factory, engine, audit, creds);

    let probe = TcpListener::bind("127.0.0.1:0").await?;
    let addr: SocketAddr = probe.local_addr()?;
    drop(probe);
    let token = new_session_id();
    let client_token = token.clone();

    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        tokio::select! {
            res = serve(addr, token, state, hub) => {
                if let Err(e) = res {
                    tracing::warn!("测试 daemon 退出: {e}");
                }
            }
            _ = shutdown_rx => {}
            _ = stop_rx => {}
        }
    });

    // 让 serve 任务先跑到 bind/accept：connect 对已关闭的回环端口会在首次 poll
    // 就返回 ECONNREFUSED，若这里不让出调度点，客户端会抢在监听之前失败。
    tokio::task::yield_now().await;

    Ok((addr, client_token, stop_tx))
}
