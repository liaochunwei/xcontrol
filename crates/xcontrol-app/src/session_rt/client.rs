//! 从机（Client）直连会话循环、指数退避重连与握手错误上报。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;
use xcontrol_config::{HotkeysConfig, KeymapConfig};
use xcontrol_core::session::{Identity, Role};
use xcontrol_net::reconnect::{ReconnectConfig, ReconnectPlanner};
use xcontrol_net::{Connection, HandshakeThrottle, NetError, serve};

use super::drive::{drive_session, set_connecting};
use super::{SessionConfigs, SessionEnd, refresh_session_configs, store_runtime_config};
use crate::state::{ConnState, CoreCommand, SharedConfig, StateBus};

/// 从机侧配置（[`client_session`] 入参）。
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// 主控地址（`ip:port`）。
    pub addr: SocketAddr,
    /// PSK（安全码派生）。
    pub psk: [u8; 32],
    /// 本端身份。
    pub identity: Identity,
    /// 从机侧限速参数（docs/02 §3.2 同一套常量，键 = 拨号地址；测试可缩小）。
    pub throttle: xcontrol_net::ThrottleConfig,
    /// keymap 配置（FR-3.x：映射引擎每会话从本配置编译，docs/03 §4）。
    pub keymap: KeymapConfig,
    /// 热键配置（FR-2.5：两端本地注册，命中不转发；docs/03 §4.6）。
    pub hotkeys: HotkeysConfig,
}

/// 从机侧入口（手动地址，FR-5.2 手动路径）：拨号 + initiator 握手 + 会话循环；
/// 断线/失败后按 FR-5.3 退避自动重连（M2"失败即退出"升级为重连循环）。
///
/// 退避序列（[`ReconnectPlanner`]）：1s→2s→4s→…→30s 封顶，会话成功即重置；
/// 每轮重试走 connect 前置限速（docs/02 §3.2 从机自我限速，退避中的重试
/// 不触网）。命令通道关闭（UI 退出）时收尾退出。
///
/// `config` = 共享配置单元（docs/06 §4.1）：每轮重连前刷新 keymap/hotkeys
/// （无会话期间的下次会话生效）；手动路径不感知 net 段变化（地址来自 CLI），不上抛
/// ConfigReload。
///
/// # Errors
/// 仅命令通道关闭时收尾返回（[`SessionEnd::SessionClosed`]）；连接失败不向上抛
/// （转入退避重连，规则 4）；托盘角色切换（[`SessionEnd::RoleSwitch`]）原样上抛。
pub async fn client_session(
    mut opts: ClientOptions,
    bus: Arc<StateBus>,
    mut rx_cmd: mpsc::Receiver<CoreCommand>,
    config: SharedConfig,
) -> anyhow::Result<(SessionEnd, mpsc::Receiver<CoreCommand>)> {
    let mut planner = ReconnectPlanner::new(ReconnectConfig::default());
    let mut throttle = HandshakeThrottle::<SocketAddr>::with_config(opts.throttle);
    loop {
        if rx_cmd.is_closed() {
            return Ok((SessionEnd::SessionClosed, rx_cmd)); // UI 已退出：不再重连
        }
        // SessionConfigs 构造点读最新（docs/06 §4.1：映射/热键改动于每次重连生效；
        // 运行中会话另有热更新路径即时生效）。
        let _ = refresh_session_configs(&config, &mut opts.keymap, &mut opts.hotkeys);
        if let Some(connection) = dial_with_backoff(&opts, &mut throttle, &bus, &mut planner).await
        {
            tracing::info!(target: "net::connect", addr = %opts.addr, "connected to host");
            planner.reset(); // FR-5.3 成功重置：下次断线从 1s 重新爬坡
            // 独立剪贴板通道（11-21 双连接裁定，docs/02 §0/§4.4）：控制会话建立
            // 后另拨一条 TCP 到主控同端口（独立 Noise 握手 + ChannelBind 首帧），
            // 剪贴板大块流与键鼠/心跳帧不再队头阻塞；通道任何失败 3s 独立重连，
            // 控制会话结束时随行关闭（stop 信号）。
            let clip_session_id = connection.session_id;
            let (clip_stop_tx, clip_stop_rx) = tokio::sync::watch::channel(false);
            let clip_task = tokio::spawn(crate::clip_channel::client_clip_channel_loop(
                opts.addr,
                opts.psk,
                opts.throttle,
                clip_session_id,
                crate::clip_channel::clip_max_bytes(&config),
                clip_stop_rx,
            ));
            // 独立文件通道（FR-7.3，docs/02 §4.6，第三条 TCP）：协商 minor ≥ 2
            // 才拨号（泵内门控）；通道失败 3s 独立重连，控制会话结束随行关闭。
            {
                let cfg = config
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                crate::file_channel::lock_hub().set_limits(crate::file_channel::Limits {
                    enabled: cfg.file_transfer.enabled,
                    max_bytes: cfg.file_transfer.max_bytes,
                    confirm_threshold_bytes: cfg.file_transfer.confirm_threshold_bytes,
                });
            }
            let (file_stop_tx, file_stop_rx) = tokio::sync::watch::channel(false);
            let file_task = tokio::spawn(crate::file_channel::client_file_channel_loop(
                opts.addr,
                opts.psk,
                opts.throttle,
                clip_session_id,
                file_stop_rx,
            ));
            // 从机不轮询本机光标（边缘切换是主控侧语义，docs/03 §5；反向移出由
            // 对端 EnterScreen/LeaveScreen 路由，M3 布局协商收口）。
            // 会话结束（干净断开/错误断开均在函数内投影+日志）→ 回环退避重连。
            let identity = opts.identity.clone();
            let end = drive_session(
                Role::Client,
                identity,
                connection,
                Arc::clone(&bus),
                &mut rx_cmd,
                None,
                SessionConfigs {
                    keymap: &opts.keymap,
                    hotkeys: &opts.hotkeys,
                },
                &config,
                None,
            )
            .await
            .map(|(end, _pending)| end); // client 侧无暂存控制连接
            // 控制会话结束：剪贴板/文件通道随行关闭（独立通道生命周期锚定
            // 控制会话；stop 信号优雅退出 + abort 兜底，await 回收 watcher 线程）。
            let _ = clip_stop_tx.send(true);
            clip_task.abort();
            let _ = clip_task.await;
            let _ = file_stop_tx.send(true);
            file_task.abort();
            let _ = file_task.await;
            crate::file_channel::lock_hub().reset_for_new_session();
            // 错误断开的 tracing 留痕（与主控侧会话结束 warn 同纪律；11-21 观测
            // 日志瘦身移除逐帧【观测】后，错误详情由本条承载——快照 last_error
            // 之外仍有日志可查）。干净断开（Ok）不告警。
            if let Err(error) = &end {
                tracing::warn!(target: "session::rt", addr = %opts.addr, %error,
                    "client session ended; backing off before reconnect");
            }
            if matches!(end, Ok(SessionEnd::Quit)) {
                return Ok((SessionEnd::Quit, rx_cmd));
            }
            if matches!(end, Ok(SessionEnd::RoleSwitch)) {
                // 托盘角色切换：不再重连，命令通道交还 supervisor 重建运行时。
                return Ok((SessionEnd::RoleSwitch, rx_cmd));
            }
            if matches!(end, Ok(SessionEnd::ConfigReload)) {
                // 换码协议（docs/07 §3.3）：不再用旧 PSK 重连，交还 supervisor 重派生重建。
                return Ok((SessionEnd::ConfigReload, rx_cmd));
            }
        }
        if rx_cmd.is_closed() {
            return Ok((SessionEnd::SessionClosed, rx_cmd));
        }
        let wait = planner.record_failure(Instant::now());
        tracing::debug!(target: "session::rt", addr = %opts.addr, wait_ms = wait.as_millis() as u64,
            attempts = planner.attempts(), "reconnecting after {wait:?}");
        match backoff_wait(&mut rx_cmd, wait, &config).await {
            BackoffOutcome::RoleSwitch => return Ok((SessionEnd::RoleSwitch, rx_cmd)),
            BackoffOutcome::CodeRotated => return Ok((SessionEnd::ConfigReload, rx_cmd)),
            BackoffOutcome::QuitApp => return Ok((SessionEnd::Quit, rx_cmd)),
            BackoffOutcome::ConfigUpdated
            | BackoffOutcome::HostConfirmed { .. }
            | BackoffOutcome::Elapsed => {}
        }
    }
}

/// 退避等待的收束（M4 修订；11-18-m4-ui 增补配置更新语义）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BackoffOutcome {
    /// 等满退避时长（或通道关闭——循环首部 is_closed 收尾）。
    Elapsed,
    /// 退避期收到角色切换：调用方立即上抛 [`SessionEnd::RoleSwitch`]。
    RoleSwitch,
    /// 退避期收到安全码原地轮换或引用变化：调用方立即上抛 [`SessionEnd::ConfigReload`]。
    CodeRotated,
    /// 退避期收到显式退出：调用方立即上抛 [`SessionEnd::Quit`]。
    QuitApp,
    /// 退避期收到 `RuntimeConfigUpdate`（docs/06 §4.1）：已入共享单元 + 日志级别
    /// 立即。调用方按自身基线判定 net 段是否需要上抛 ConfigReload；会话级字段
    /// 随下次会话构造点自然生效。
    ConfigUpdated,
    /// 退避期收到候选主控确认（FR-5.5）：立即结束等待进入下一轮——发现循环
    /// 按携带的 instance id 直连。
    HostConfirmed {
        /// 被确认主控的 instance id（32 位 hex，命令原值）。
        instance_id: String,
    },
}

/// 退避等待（M4 修订）：sleep 与命令通道并行 select——角色切换（托盘）在退避
/// 期即可生效（11-18-m4-tray AX 实测发现：否则 SwitchRole 滞留缓冲直到下次
/// 会话建立才被消费，从机搜索期角色切换"失灵"）；其余命令在无会话的退避期
/// 无作用语义（暂停/切换需 Running 会话，断开已无连接），留痕忽略防滞留。
///
/// `config` = 共享配置单元（11-18-m4-ui）：退避期到达的 `RuntimeConfigUpdate`
/// 在此消费（写入 + 日志级别立即），不滞留到下个会话。
pub(super) async fn backoff_wait(
    rx_cmd: &mut mpsc::Receiver<CoreCommand>,
    wait: std::time::Duration,
    config: &SharedConfig,
) -> BackoffOutcome {
    tokio::select! {
        _ = tokio::time::sleep(wait) => BackoffOutcome::Elapsed,
        command = rx_cmd.recv() => match command {
            Some(CoreCommand::SwitchRole) => {
                tracing::debug!(target: "session::rt", "role switch requested during reconnect backoff");
                BackoffOutcome::RoleSwitch
            }
            Some(CoreCommand::SecurityCodeRotated) => {
                tracing::debug!(target: "session::rt", "security code rotated during reconnect backoff");
                BackoffOutcome::CodeRotated
            }
            Some(CoreCommand::QuitApp) => {
                tracing::debug!(target: "session::rt", "quit received during reconnect backoff");
                BackoffOutcome::QuitApp
            }
            Some(CoreCommand::RuntimeConfigUpdate(new_config)) => {
                let delta = store_runtime_config(config, &new_config);
                if delta.code_ref_changed {
                    BackoffOutcome::CodeRotated
                } else {
                    BackoffOutcome::ConfigUpdated
                }
            }
            Some(CoreCommand::ConfirmHost { instance_id }) => {
                // 确认候选主控（FR-5.5）：退避/等待期到达——立即唤醒下一轮
                // （Elapsed 即重扫/重连），由发现循环按 override 直连。
                tracing::debug!(target: "session::rt", instance_id = %instance_id,
                    "host confirmed during reconnect backoff");
                BackoffOutcome::HostConfirmed { instance_id }
            }
            None => BackoffOutcome::Elapsed, // 通道关闭：循环首部 is_closed 收尾
            Some(other) => {
                tracing::debug!(target: "session::rt", ?other, "ignoring command during reconnect backoff");
                BackoffOutcome::Elapsed
            }
        },
    }
}

/// 退避就绪时拨号一次（FR-5.3）；未就绪先补睡剩余时长。成功返回连接，
/// 失败记快照投影后返回 `None`（等待由调用方按 planner 落实）。
pub(super) async fn dial_with_backoff(
    opts: &ClientOptions,
    throttle: &mut HandshakeThrottle<SocketAddr>,
    bus: &Arc<StateBus>,
    planner: &mut ReconnectPlanner,
) -> Option<Connection> {
    let remaining = planner.wait_remaining(Instant::now());
    if !remaining.is_zero() {
        tokio::time::sleep(remaining).await;
    }
    set_connecting(bus);
    match client_dial_once(opts, throttle, bus).await {
        Ok(connection) => Some(connection),
        Err(error) => {
            tracing::warn!(target: "net::connect", addr = %opts.addr, %error, "host connection failed; backing off");
            None
        }
    }
}

/// 单次拨号 + 握手（重连循环的轮内原子操作；错误文案与快照投影集中于此）。
///
/// 公开锚点：错误码折叠语义（FR-1.4 唯一变体 [`NetError::HandshakeFailed`]）
/// 可在本层直接断言（tests/handshake_localhost.rs），不被 FR-5.3 重连循环
/// 包裹（循环只属于 [`client_session`]）。
///
/// # Errors
/// [`NetError::RateLimited`]（本地限速）、连接失败、握手失败（唯一折叠变体）
/// ——anyhow 包装的中文文案，根因保留 [`NetError`]（测试可 downcast）。
pub async fn client_dial_once(
    opts: &ClientOptions,
    throttle: &mut HandshakeThrottle<SocketAddr>,
    bus: &Arc<StateBus>,
) -> anyhow::Result<Connection> {
    connect(opts, throttle, bus).await
}

/// 连接失败 → 人类可读（不含安全码/派生值；FR-1.4 折叠语义保留）。
pub(super) fn connect_error(addr: SocketAddr, error: NetError) -> anyhow::Error {
    match error {
        NetError::RateLimited => anyhow::anyhow!("握手被本地限速拒绝（退避中）"),
        NetError::IoFailed => anyhow::anyhow!("无法连接主控 {addr}（端口不可达或超时）"),
        NetError::HandshakeFailed => anyhow::anyhow!("安全码握手失败（原因已折叠，docs/02 §0）"),
        other => anyhow::Error::new(other).context("连接主控失败"),
    }
}

/// 拨号 + 握手（错误文案与快照上报集中在这一处）。
pub(super) async fn connect(
    opts: &ClientOptions,
    throttle: &mut HandshakeThrottle<SocketAddr>,
    bus: &Arc<StateBus>,
) -> anyhow::Result<Connection> {
    match serve::connect(opts.addr, &opts.psk, throttle).await {
        Ok(connection) => Ok(connection),
        Err(NetError::RateLimited) => {
            let error = anyhow::anyhow!("握手被本地限速拒绝（退避中），请稍后重试");
            report_connect_failure(bus, &error);
            Err(error)
        }
        Err(NetError::IoFailed) => {
            let error =
                anyhow::anyhow!("无法连接主控 {addr}（端口不可达或超时）", addr = opts.addr);
            report_connect_failure(bus, &error);
            Err(error)
        }
        // 唯一折叠变体（docs/02 §0）：不区分码不匹配/超时/对端断开。
        Err(error @ NetError::HandshakeFailed) => {
            let error =
                anyhow::Error::new(error).context("安全码握手失败（原因已折叠，见 docs/02 §0）");
            report_connect_failure(bus, &error);
            Err(error)
        }
        Err(error) => {
            let error = anyhow::Error::new(error).context("连接主控失败");
            report_connect_failure(bus, &error);
            Err(error)
        }
    }
}

/// 会话异常收尾上报：快照落 Disconnected（已断开则保留原原因不覆盖）+
/// `last_error` 留痕。预备段/循环收尾共用，保证任何退出路径都有断开投影。
pub(super) fn report_session_error(bus: &Arc<StateBus>, error: &anyhow::Error) {
    bus.report(|state| {
        if !matches!(state.conn, ConnState::Disconnected { .. }) {
            state.conn = ConnState::Disconnected {
                reason: error.to_string(),
            };
        }
        state.last_error = Some(error.to_string());
    });
    bus.flush();
}

/// 连接失败上报：快照 Disconnected + warn 日志（FR-1.4 拒绝路径可观测）。
pub(super) fn report_connect_failure(bus: &Arc<StateBus>, error: &anyhow::Error) {
    tracing::warn!(target: "net::connect", %error, "connection failed");
    bus.report(|state| {
        state.conn = ConnState::Disconnected {
            reason: error.to_string(),
        };
        state.last_error = Some(error.to_string());
    });
    bus.flush();
}
