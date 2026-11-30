//! 从机（Client）自动发现循环：mDNS / UDP beacon / TCP 兜底扫描与候选过滤。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;
use xcontrol_config::{DiscoveryMethod, HotkeysConfig, KeymapConfig, NetConfig};
use xcontrol_core::session::{Identity, Role};
use xcontrol_net::browse::{Browser, BrowserOptions, Candidate};
use xcontrol_net::reconnect::{ReconnectConfig, ReconnectPlanner};
use xcontrol_net::{HandshakeThrottle, NetError, PskCache, serve};

use super::client::{BackoffOutcome, backoff_wait, connect_error};
use super::drive::{drive_session, set_connecting};
use super::{SessionConfigs, SessionEnd, refresh_session_configs};
use crate::state::{ConnState, CoreCommand, SharedConfig, StateBus};

/// 发现模式选项（[`client_discover`] 入参；`--client` 无显式地址时启用）。
#[derive(Debug, Clone)]
pub struct DiscoverOptions {
    /// UDP 发现端口（= config `net.port`，docs/02 §2.1 同端口）。
    pub discovery_port: u16,
    /// 显式 CIDR（`net.cidrs`；空 = 各接口真实前缀，docs/02 §2.2）。
    pub cidrs: Vec<String>,
    /// 接口 allowlist（接口过滤覆盖）。
    pub allowlist: Vec<String>,
    /// mDNS browse 层开关（config `net.discovery` 含 "mdns"，docs/01 §5）。
    pub mdns: bool,
    /// UDP 发现层开关（被动 beacon 监听 + 主动 `XCP1?` 探测；config 含
    /// "beacon"——两层同属 UDP 发现层，一起开关）。
    pub udp: bool,
    /// 兜底 TCP connect 扫描（config 含 "scan"；默认关，docs/02 §2.2 第 3 层；
    /// "scan-off" 为显式关闭写法，不含 "scan" 即关）。
    pub tcp_fallback: bool,
    /// 手动派生 PSK（PSK 盐回退路径：TCP 兜底候选 id 未知 → 按 M2 演示
    /// UUID 派生；browse.rs"决策记录"）。
    pub fallback_psk: [u8; 32],
    /// 从机侧限速参数（docs/02 §3.2；生产默认，测试可缩小）。
    pub throttle: xcontrol_net::ThrottleConfig,
    /// 本端身份（会话协商 `Hello` 载荷）。
    pub identity: Identity,
    /// keymap 配置（FR-3.x：映射引擎每会话从本配置编译，docs/03 §4）。
    pub keymap: KeymapConfig,
    /// 热键配置（FR-2.5：两端本地注册，命中不转发；docs/03 §4.6）。
    pub hotkeys: HotkeysConfig,
    /// 已记忆主控基线（FR-5.5）：config `net.confirmed_host`（32 位 hex）。发现
    /// 循环每轮另从共享配置单元读最新值（`RuntimeConfigUpdate` 传播持久化确认）
    /// ——本字段只是装配时的初值快照（重建语义），非每轮事实源。
    pub confirmed_host: Option<String>,
}

/// 从机侧入口（自动发现，FR-5.1/5.2/5.3/5.5 全链路）：
///
/// ```text
/// loop {
///     候选 = Browser::scan_once()          // mDNS + UDP 探测 + beacon 监听
///     选路（FR-5.5）：
///       confirmed_host 命中候选   → 只连它（已记忆主控优先直连）
///       候选恰 1 台               → 直连（单一主控无歧义）
///       候选 >1 台且无记忆        → 不自动选：候选投影到状态页/托盘子菜单
///                                   等用户确认（ConfirmHost），本轮退避重扫
///     逐选中候选: PskCache 派生(id) → connect（throttle 门控）
///             成功 → 会话；错码失败 → "上次握手失败"标注（软排除可见面）
///             断开后回环 → 重新扫描（刷新候选，docs/02 §2.2）
///     整轮未建立 → 退避 1s→30s → 下一轮刷新候选
/// }
/// ```
///
/// 发现层任何失败（mDNS 不可用/绑定失败）降级空候选不中断循环（规则 4）；
/// 命令通道关闭（UI 退出）时收尾。
///
/// # Errors
/// 仅命令通道关闭时收尾返回（[`SessionEnd::SessionClosed`]）；发现/连接失败均
/// 转退避重连；托盘角色切换（[`SessionEnd::RoleSwitch`]）原样上抛；空闲期
/// `RuntimeConfigUpdate` 且 net 段或安全码引用变化时上抛
/// [`SessionEnd::ConfigReload`]（docs/06 §4.1：端口/CIDR/发现层变更需重建
/// Browser 与层开关；换码需重派生 PSK——docs/07 §3.3）。
pub async fn client_discover(
    mut opts: DiscoverOptions,
    code: xcontrol_config::SecretCode,
    bus: Arc<StateBus>,
    mut rx_cmd: mpsc::Receiver<CoreCommand>,
    config: SharedConfig,
) -> anyhow::Result<(SessionEnd, mpsc::Receiver<CoreCommand>)> {
    let browser = Browser::new(BrowserOptions {
        discovery_port: opts.discovery_port,
        cidrs: opts.cidrs.clone(),
        mdns: opts.mdns,
        beacon_listen: opts.udp,
        udp_probe: opts.udp,
        allowlist: opts.allowlist.clone(),
        tcp_fallback: opts.tcp_fallback,
        ..BrowserOptions::default()
    });
    // net 段基线（docs/06 §4.1 ConfigReload 判定）：本循环由这组发现参数构建。
    let net_baseline = NetConfig {
        port: opts.discovery_port,
        cidrs: opts.cidrs.clone(),
        discovery: net_discovery_flags(opts.mdns, opts.udp, opts.tcp_fallback),
        allowlist: Vec::new(),
        confirmed_host: opts.confirmed_host.clone(),
    };
    // 换码基线（docs/07 §3.3）：本循环的 PSK 由装配时的码派生——引用变化即
    // 上抛 ConfigReload（supervisor 重解析 + 重派生）。
    let code_ref_baseline = config
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .security_code_ref
        .clone();
    let mut planner = ReconnectPlanner::new(ReconnectConfig::default());
    let mut throttle = HandshakeThrottle::<SocketAddr>::with_config(opts.throttle);
    let psk_cache = Arc::new(PskCache::new());
    // FR-5.5：进程内确认（`ConfirmHost` 命令，即时生效——持久化走
    // `RuntimeConfigUpdate` 的 config 落盘传播）。
    let mut confirmed_override: Option<String> = None;
    // FR-5.5 软排除标注集：错码握手失败的候选键（id hex / 地址）——"上次握手
    // 失败"标注的数据源；候选握手成功即撤销（`handshake_failed.remove`）。
    let mut handshake_failed: std::collections::HashSet<String> = std::collections::HashSet::new();
    tracing::debug!(target: "session::rt", port = opts.discovery_port,
        mdns = opts.mdns, udp = opts.udp, tcp_fallback = opts.tcp_fallback,
        confirmed = ?opts.confirmed_host,
        "discovery loop started");

    loop {
        if rx_cmd.is_closed() {
            return Ok((SessionEnd::SessionClosed, rx_cmd)); // UI 已退出：不再扫描
        }
        // SessionConfigs 构造点读最新（docs/06 §4.1：映射/热键改动于下次会话生效；
        // 运行中会话另有热更新路径即时生效）。
        let _ = refresh_session_configs(&config, &mut opts.keymap, &mut opts.hotkeys);
        let candidates = browser.scan_once().await;
        if candidates.is_empty() {
            tracing::debug!(target: "session::rt", "no host candidates discovered");
        }

        // —— FR-5.5 选路（docs/00 FR-5.5：多主控候选让用户选择，可记住选择）——
        let confirmed_now = confirmed_override.clone().or_else(|| {
            config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .net
                .confirmed_host
                .clone()
        });
        let confirmed_candidate = confirmed_now.as_ref().and_then(|id| {
            candidates
                .iter()
                .find(|candidate| candidate_matches_id(candidate, id))
        });
        project_candidates(
            &bus,
            &candidates,
            confirmed_now.as_deref(),
            &failed_keys(&candidates, &handshake_failed),
        );
        let selected: Option<&xcontrol_net::Candidate> = match confirmed_candidate {
            // 已记忆主控在线：只连它（其余候选忽略——记忆语义优先直连）。
            Some(candidate) => Some(candidate),
            None if candidates.len() > 1 => {
                // 多主控无记忆：**不自动选第一个**（FR-5.5）——候选列表已投影，
                // 等用户确认（状态页按钮 / 托盘子菜单），本轮退避重扫保持列表新鲜。
                tracing::info!(target: "session::rt", count = candidates.len(),
                    "multiple hosts found; waiting for user confirmation");
                bus.report(|state| {
                    state.conn = ConnState::Disconnected {
                        reason: format!(
                            "发现 {} 台候选主控：请在状态页或托盘选择（FR-5.5）",
                            candidates.len()
                        ),
                    };
                });
                bus.flush();
                None
            }
            None => candidates.first(),
        };

        if let Some(candidate) = selected {
            tracing::debug!(target: "session::rt",
                addr = %candidate.addr, name = %candidate.name,
                source = ?candidate.source, id = %crate::state::hex(&candidate.instance_id),
                confirmed = confirmed_candidate.is_some(),
                "selected host candidate");
            let psk = candidate_psk_async(candidate, &code, &opts.fallback_psk, &psk_cache).await?;
            set_connecting(&bus);
            match serve::connect(candidate.addr, &psk, &mut throttle).await {
                Ok(connection) => {
                    tracing::info!(target: "net::connect", addr = %candidate.addr, "connected to discovered host");
                    planner.reset();
                    // 错码软排除撤销：该候选握手成功（此前标注不再误导用户）。
                    handshake_failed.remove(&candidate_key(candidate));
                    // 独立剪贴板通道（11-21 双连接裁定，docs/02 §0/§4.4）：与
                    // client_session 同构——控制会话建立后另拨一条 TCP（独立
                    // 握手 + ChannelBind 首帧），通道失败 3s 独立重连，控制会话
                    // 结束随行关闭。PSK = 该候选的派生值（与控制连接同源）。
                    let clip_session_id = connection.session_id;
                    let (clip_stop_tx, clip_stop_rx) = tokio::sync::watch::channel(false);
                    let clip_task = tokio::spawn(crate::clip_channel::client_clip_channel_loop(
                        candidate.addr,
                        psk,
                        opts.throttle,
                        clip_session_id,
                        crate::clip_channel::clip_max_bytes(&config),
                        clip_stop_rx,
                    ));
                    // 独立文件通道（FR-7.3，docs/02 §4.6）：与 client_session 同构。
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
                        candidate.addr,
                        psk,
                        opts.throttle,
                        clip_session_id,
                        file_stop_rx,
                    ));
                    // 会话结束（干净断开/错误断开均在函数内投影+日志）→ 下一轮
                    // 重新扫描（刷新候选，docs/02 §2.2）。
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
                    // 控制会话结束：剪贴板/文件通道随行关闭（stop 信号 + abort 兜底）。
                    let _ = clip_stop_tx.send(true);
                    clip_task.abort();
                    let _ = clip_task.await;
                    let _ = file_stop_tx.send(true);
                    file_task.abort();
                    let _ = file_task.await;
                    crate::file_channel::lock_hub().reset_for_new_session();
                    // 错误断开的 tracing 留痕（同 client_session 手动路径——
                    // 快照 last_error 之外仍有日志可查）。干净断开不告警。
                    if let Err(error) = &end {
                        tracing::warn!(target: "session::rt", addr = %candidate.addr, %error,
                            "client session ended; rescanning hosts");
                    }
                    if matches!(end, Ok(SessionEnd::Quit)) {
                        return Ok((SessionEnd::Quit, rx_cmd));
                    }
                    if matches!(end, Ok(SessionEnd::RoleSwitch)) {
                        // 托盘角色切换：不再扫描，命令通道交还 supervisor 重建运行时。
                        return Ok((SessionEnd::RoleSwitch, rx_cmd));
                    }
                    if matches!(end, Ok(SessionEnd::ConfigReload)) {
                        // 换码协议（docs/07 §3.3）：不再用旧码继续发现，交还 supervisor 重建。
                        return Ok((SessionEnd::ConfigReload, rx_cmd));
                    }
                }
                // 本地限速（该候选上一轮刚失败）：跳过，本轮试下一候选。
                Err(NetError::RateLimited) => {
                    tracing::debug!(target: "net::connect", addr = %candidate.addr, "skipping rate-limited host candidate");
                    bus.report(|state| {
                        state.conn = ConnState::Disconnected {
                            reason: "候选限速退避中".to_owned(),
                        };
                    });
                    bus.flush();
                }
                Err(error) => {
                    // 错码软排除的用户可见标注（FR-5.5）：安全码不匹配或不可达
                    // 都折叠 HandshakeFailed（docs/02 §0）——统一标注"上次握手
                    // 失败"，候选列表/托盘子菜单可见。
                    if matches!(error, NetError::HandshakeFailed) {
                        handshake_failed.insert(candidate_key(candidate));
                    }
                    let error = connect_error(candidate.addr, error);
                    tracing::warn!(target: "net::connect", addr = %candidate.addr, %error, "host candidate handshake failed");
                }
            }
            if rx_cmd.is_closed() {
                return Ok((SessionEnd::SessionClosed, rx_cmd));
            }
        }
        let wait = planner.record_failure(Instant::now());
        // 退避进度是搜索态常规节奏（非关键节点）：debug——避免无主控时按轮刷屏
        //（连接建立/断开等关键节点仍为 info，docs/06 §6 噪音纪律，11-21 实测反馈）。
        tracing::debug!(target: "session::rt", wait_ms = wait.as_millis() as u64,
            attempts = planner.attempts(), "no session established; rescanning in {wait:?}");
        match backoff_wait(&mut rx_cmd, wait, &config).await {
            BackoffOutcome::RoleSwitch => return Ok((SessionEnd::RoleSwitch, rx_cmd)),
            BackoffOutcome::CodeRotated => return Ok((SessionEnd::ConfigReload, rx_cmd)),
            BackoffOutcome::QuitApp => return Ok((SessionEnd::Quit, rx_cmd)),
            // 仅比较发现循环实际消费的字段（port / cidrs / discovery）以及安全码引用；
            // allowlist 属主控侧、confirmed_host 每轮实时从共享单元读取，二者变化不触发
            // 无谓的重连抖动。
            BackoffOutcome::ConfigUpdated => {
                let latest = config
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let discover_net_changed = latest.net.port != net_baseline.port
                    || latest.net.cidrs != net_baseline.cidrs
                    || latest.net.discovery != net_baseline.discovery;
                if discover_net_changed || latest.security_code_ref != code_ref_baseline {
                    tracing::info!(target: "session::rt", old_port = net_baseline.port,
                        new_port = latest.net.port,
                        code_ref_changed = latest.security_code_ref != code_ref_baseline,
                        "network or security config changed; reloading discovery loop");
                    return Ok((SessionEnd::ConfigReload, rx_cmd));
                }
            }
            // 用户确认候选（FR-5.5）：跳过剩余退避立即重扫——下一轮按
            // confirmed_override 直连目标。
            BackoffOutcome::HostConfirmed { instance_id } => {
                confirmed_override = Some(instance_id);
                planner.reset();
            }
            BackoffOutcome::Elapsed => {}
        }
    }
}

/// 候选实例 id 与记忆 hex 是否匹配（FR-5.5；大小写不敏感——配置侧手写宽容）。
/// 全零 id（TCP 兜底候选）永不匹配记忆（id 未知，记忆无从建立）。
pub(super) fn candidate_matches_id(candidate: &xcontrol_net::Candidate, confirmed: &str) -> bool {
    candidate.instance_id != [0u8; 16]
        && crate::state::hex(&candidate.instance_id).eq_ignore_ascii_case(confirmed.trim())
}

/// 候选的记忆/软排除键（FR-5.5）：有 id 用 id hex；全零 id（TCP 兜底）退回
/// 地址串——同一主控跨轮的失败标注保持稳定。
pub(super) fn candidate_key(candidate: &xcontrol_net::Candidate) -> String {
    if candidate.instance_id == [0u8; 16] {
        candidate.addr.to_string()
    } else {
        crate::state::hex(&candidate.instance_id)
    }
}

/// 软排除集合中被 `candidates` 命中的键（投影辅助；集合可能积累历史地址键，
/// 只投影本轮可见候选的标注）。
pub(super) fn failed_keys(
    candidates: &[xcontrol_net::Candidate],
    failed: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    candidates
        .iter()
        .map(candidate_key)
        .filter(|key| failed.contains(key))
        .collect()
}

/// 候选列表投影（FR-5.5）：全部候选进快照（含软排除/记忆标注），状态页与
/// 托盘子菜单共用。空候选清空投影（不残留上一轮列表）。
pub(super) fn project_candidates(
    bus: &Arc<StateBus>,
    candidates: &[xcontrol_net::Candidate],
    confirmed: Option<&str>,
    failed: &std::collections::HashSet<String>,
) {
    let projected: Vec<crate::state::HostCandidate> = candidates
        .iter()
        .map(|candidate| {
            let key = candidate_key(candidate);
            crate::state::HostCandidate {
                name: candidate.name.clone(),
                addr: candidate.addr.to_string(),
                instance_id_hex: crate::state::hex(&candidate.instance_id),
                source: source_label(candidate.source),
                last_handshake_failed: failed.contains(&key),
                confirmed: confirmed.is_some_and(|id| candidate_matches_id(candidate, id)),
            }
        })
        .collect();
    bus.report(|state| state.host_candidates = projected);
}

/// 候选来源的状态页/托盘标签（[`CandidateSource`] 的稳定字面值）。
pub(super) fn source_label(source: xcontrol_net::CandidateSource) -> &'static str {
    match source {
        xcontrol_net::CandidateSource::Mdns => "mdns",
        xcontrol_net::CandidateSource::Beacon => "beacon",
        xcontrol_net::CandidateSource::Probe => "probe",
        xcontrol_net::CandidateSource::TcpProbe => "tcp",
    }
}

/// 发现循环基线的 `net.discovery` 复原（层开关 → 枚举列表，与 main.rs 的
/// DiscoverOptions 装配同构；仅用于 [`SessionEnd::ConfigReload`] 判定）。
pub(super) fn net_discovery_flags(
    mdns: bool,
    udp: bool,
    tcp_fallback: bool,
) -> Vec<DiscoveryMethod> {
    let mut flags = Vec::new();
    if mdns {
        flags.push(DiscoveryMethod::Mdns);
    }
    if udp {
        flags.push(DiscoveryMethod::Beacon);
    }
    if tcp_fallback {
        flags.push(DiscoveryMethod::Scan);
    }
    flags
}

/// 候选 → PSK（异步，避免 Argon2id 阻塞 tokio 工作线程）：有 id 走逐候选派生缓存
/// （docs/02 §3.1 盐 = 公开 instance id，同 (码,id) 只 argon2 一次）；id 全零
/// （TCP 兜底）回退手动派生路径。
pub(super) async fn candidate_psk_async(
    candidate: &Candidate,
    code: &xcontrol_config::SecretCode,
    fallback_psk: &[u8; 32],
    cache: &Arc<PskCache>,
) -> anyhow::Result<[u8; 32]> {
    if candidate.instance_id == [0u8; 16] {
        return Ok(*fallback_psk);
    }
    cache
        .get_or_derive_async(code.expose(), candidate.instance_id)
        .await
        .map_err(|error| anyhow::anyhow!("PSK 派生失败：{error}"))
}
