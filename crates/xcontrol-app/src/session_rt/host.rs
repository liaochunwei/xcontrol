//! 主控（Host）监听与串行 accept 会话循环。

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::sync::mpsc;
use xcontrol_config::{DiscoveryMethod, HotkeysConfig, KeymapConfig};
use xcontrol_core::session::{Identity, Role};
use xcontrol_net::{Connection, Server, ServerOptions, serve};

use super::drive::{drive_session, set_connecting};
use super::{
    SessionConfigs, SessionEnd, locked_layout, refresh_session_configs, store_runtime_config,
};
use crate::edge::{DEFAULT_POLL_INTERVAL, host_edge_sensor};
use crate::state::{CoreCommand, SharedConfig, StateBus};

/// 主控侧配置（[`host_listen`] 入参）。
#[derive(Debug, Clone)]
pub struct HostOptions {
    /// 监听地址（生产 = `0.0.0.0:配置端口`；测试 = `127.0.0.1:0`）。
    pub bind: SocketAddr,
    /// PSK（安全码派生；由调用方经 `derive_psk` 得到，不在本模块持有明文码）。
    pub psk: [u8; 32],
    /// 本端身份（`Hello` 载荷来源）。
    pub identity: Identity,
    /// 主控侧限速参数（docs/02 §3.2；生产用 [`Default`]，测试可缩小）。
    pub throttle: xcontrol_net::ThrottleConfig,
    /// keymap 配置（FR-3.x 映射引擎；本端被控时——多主控链式场景——注入同样
    /// 经过映射，docs/03 §4）。
    pub keymap: KeymapConfig,
    /// 热键配置（FR-2.5，docs/03 §4.6：两端本地注册，命中不转发）。
    pub hotkeys: HotkeysConfig,
    /// 主控接入白名单（FR-5.4）：config `net.allowlist` 直传 serve 层——accept
    /// 后、握手前按来源 IP 匹配（docs/07 §6）；空 = 不启用。
    pub allowlist: Vec<String>,
    /// 发现层开关基线（11-18-m4-ui check 补：docs/06 §4.1 net 段空闲重建判定的
    /// 对照基线——主控侧消费 mdns/beacon 两层（scan 属从机扫描层），基线取
    /// 启动通告器时的 config `net.discovery` 原表；显式 `--no-discover` 时通告
    /// 不启动，此基线比较仅造成一次无害重建）。supervisor 侧入参 = 装配本轮
    /// HostOptions 时的 config 快照，与本轮通告器开关同源。
    pub discovery: Vec<DiscoveryMethod>,
}

/// 已绑定监听的主控端（[`host_listen`] 产出；测试据此取随机端口）。
#[derive(Debug)]
pub struct BoundHost {
    /// 实际监听地址（`bind` 端口为 0 时为内核分配端口）。
    pub local_addr: SocketAddr,
    server: Server,
    identity: Identity,
    keymap: KeymapConfig,
    hotkeys: HotkeysConfig,
    discovery_baseline: Vec<DiscoveryMethod>,
    /// 白名单基线（FR-5.4 空闲重建判定：allowlist 变化需重新绑定——serve 层
    /// 白名单表在 listen 时解析固定）。
    allowlist_baseline: Vec<String>,
}

impl BoundHost {
    /// 逐条接受完成握手的连接并驱动会话（M3：会话结束后回到 accept 继续
    /// ——从机断线重连（FR-5.3）与新从机接入都由本循环承接）。
    ///
    /// `announcer` = 主控通告器（可选）：会话运行期间上报"满配对"（beacon
    /// 周期 5s→60s 切换，docs/02 §2.1），会话结束回未满（回到密集通告）。
    ///
    /// # Errors
    /// 监听已停止（无连接可交付 = [`Server`] 已 drop）或会话循环内部错误
    /// （单条会话失败不终止 accept 循环——规则 4，主控保持在线）。
    ///
    /// `rx_cmd` 所有权随调用移入、随返回值交还（M4 运行时 supervisor 跨角色
    /// 重建复用同一命令通道——UI/托盘的 `CoreHandle` 恒指向同一发送端）。
    ///
    /// `config` = 共享配置单元（11-18-m4-ui 生效框架）：accept 循环每轮在
    /// `SessionConfigs` 构造点读最新 keymap/hotkeys（无活动会话期间的下一次
    /// 会话生效；运行中会话另有热更新路径，docs/06 §4.1）；空闲分支消费
    /// `RuntimeConfigUpdate`——端口或发现层开关变化时上抛
    /// [`SessionEnd::ConfigReload`] 让 supervisor 重新绑定/重启通告器。
    pub async fn run_session(
        self,
        bus: Arc<StateBus>,
        mut rx_cmd: mpsc::Receiver<CoreCommand>,
        announcer: Option<Arc<xcontrol_net::Announcer>>,
        config: SharedConfig,
    ) -> anyhow::Result<(SessionEnd, mpsc::Receiver<CoreCommand>)> {
        let Self {
            mut server,
            identity,
            local_addr,
            mut keymap,
            mut hotkeys,
            discovery_baseline,
            allowlist_baseline,
        } = self;
        // FR-1.4 主控侧日志落点（NFR-8，11-17-m3-status）：错码/非法报文的握手
        // 在 net 层折叠断开（docs/02 §0 无原因反馈），折叠事件经观测面上抛——
        // app 顶层逐条告警，主控操作者可见"有人拿错码尝试配对"这一安全信号。
        let mut handshake_failures = server.subscribe_handshake_failures();
        // 会话期间到达的控制连接（drive_session 窥探后暂存）：本会话结束后
        // 优先驱动——串行 accept 语义保留（控制连接排队、不并发多控制会话，
        // 11-21 双连接裁定：剪贴板连接在会话内分派，控制连接仍走本排队面）。
        let mut pending: Option<Connection> = None;
        loop {
            // SessionConfigs 构造点读最新（docs/06 §4.1：映射/热键改动在无活动会话
            // 时下一次从机接入即按新配置编译引擎；运行中会话走热更新路径）。
            let _ = refresh_session_configs(&config, &mut keymap, &mut hotkeys);
            set_connecting(&bus);
            // 三路等待：成功握手连接交付 / 折叠失败通知 / 空闲期命令（三个
            // future 均 cancel-safe，docs/02 §3.2；会话期间到达的失败进缓冲，
            // 下轮取走）。空闲期命令分支为 M4 托盘角色切换新增——无从机接入时
            // accept 循环是唯一命令消费者（drive_session 仅在会话内运行，二者
            // 不并发轮询同一通道）：角色切换立即生效；其余命令（暂停/切换/断开）
            // 在无从机时无作用语义，留痕忽略。
            let connection = if let Some(connection) = pending.take() {
                // 上一会话期间暂存的控制连接优先驱动（重连风暴残余——客户端
                // 已在等待 Hello，立即续上；暂存连接失活则本轮驱动即失败，
                // 回环继续 accept，无害）。
                tracing::debug!(target: "session::rt", peer = %connection.peer,
                    "serving queued control connection");
                connection
            } else {
                tokio::select! {
                    connection = server.next_connection() => {
                        let Some(connection) = connection else {
                            // 服务已停止（Server drop / 进程退出路径）：正常收尾。
                            return Ok((SessionEnd::SessionClosed, rx_cmd));
                        };
                        tracing::info!(target: "net::serve", peer = %connection.peer, listener = %local_addr, "client connected");
                        connection
                    }
                    failure = handshake_failures.recv() => {
                        match failure {
                            Ok(event) => match event.reason {
                                // 握手失败：原因折叠不外泄（docs/02 §0），来源已计入限速。
                                xcontrol_net::HandshakeFailureReason::Handshake => {
                                    tracing::warn!(target: "net::serve", peer = %event.peer,
                                        "client handshake failed");
                                }
                                // 白名单策略拒绝（FR-5.4，docs/07 §6）：非握手失败，
                                // 未进握手未计限速——日志按 reason 区分（观测面语义）。
                                xcontrol_net::HandshakeFailureReason::NotInAllowlist => {
                                    tracing::warn!(target: "net::serve", peer = %event.peer,
                                        reason = event.reason.as_str(),
                                        "connection rejected by allowlist");
                                }
                            },
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                // 观测面滞后：丢条不失效，告警一条滞后说明。
                                tracing::warn!(target: "net::serve", skipped,
                                    "handshake failure notifications lagged; some dropped");
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                // Sender 由 Server 持有，run_session 存活期内不可达；兜底收尾。
                                return Ok((SessionEnd::SessionClosed, rx_cmd));
                            }
                        }
                        continue;
                    }
                    command = rx_cmd.recv() => match command {
                        // 空闲期角色切换：立即让位给 supervisor 翻转重建（FR-1.1）。
                        Some(CoreCommand::SwitchRole) => return Ok((SessionEnd::RoleSwitch, rx_cmd)),
                        // 空闲期安全码原地轮换（docs/07 §3.3）：让位 supervisor 重派生 PSK 并重新绑定。
                        Some(CoreCommand::SecurityCodeRotated) => {
                            return Ok((SessionEnd::ConfigReload, rx_cmd));
                        }
                        // 空闲期显式退出应用：立即收尾。
                        Some(CoreCommand::QuitApp) => return Ok((SessionEnd::Quit, rx_cmd)),
                        // 空闲期配置更新（docs/06 §4.1）：写入共享单元 + 日志级别立即；
                        // 端口/白名单变化需重新绑定、发现层开关变化需重启通告器、
                        // 安全码引用变化需重派生 PSK → ConfigReload 让位 supervisor
                        // （其余 net 字段随下轮重建自然生效，无需打断监听；CIDR 主控侧
                        // 不消费，随从机发现循环判定）。
                        Some(CoreCommand::RuntimeConfigUpdate(new_config)) => {
                            let delta = store_runtime_config(&config, &new_config);
                            if delta.code_ref_changed
                                || new_config.net.port != local_addr.port()
                                || new_config.net.discovery != discovery_baseline
                                || new_config.net.allowlist != allowlist_baseline
                            {
                                tracing::info!(target: "session::rt",
                                    old_port = local_addr.port(), new_port = new_config.net.port,
                                    discovery_changed = new_config.net.discovery != discovery_baseline,
                                    allowlist_changed = new_config.net.allowlist != allowlist_baseline,
                                    code_ref_changed = delta.code_ref_changed,
                                    "host config changed; rebinding listener");
                                return Ok((SessionEnd::ConfigReload, rx_cmd));
                            }
                            continue;
                        }
                        // 通道关闭（UI 已退出）：accept 循环一并收尾。
                        None => return Ok((SessionEnd::SessionClosed, rx_cmd)),
                        Some(other) => {
                            tracing::debug!(target: "session::rt", ?other,
                                "ignoring command while host is idle");
                            continue;
                        }
                    },
                }
            };
            // 同步主控侧文件传输限额到 FileHub（与 client_session / client_discover 对齐；
            // 先读 config 锁再取 hub 锁，严守锁序）。
            let file_limits = {
                let cfg = config
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                crate::file_channel::Limits {
                    enabled: cfg.file_transfer.enabled,
                    max_bytes: cfg.file_transfer.max_bytes,
                    confirm_threshold_bytes: cfg.file_transfer.confirm_threshold_bytes,
                }
            };
            crate::file_channel::lock_hub().set_limits(file_limits);
            // 边缘传感器每会话重建（去抖闩锁随会话复位；macos feature 下查询
            // 真实几何，失败/无屏 → None——轮询分支永挂起，零开销跳过）。
            // 合并布局（本机 + config 外接从机屏）——传感器邻接图含从机
            // 才能触发 FR-2.1 边缘切换（11-20 实测接线缺口）。
            let edge = host_edge_sensor(DEFAULT_POLL_INTERVAL, &locked_layout(&config).screens);
            // 满配对上报（beacon 5s→60s 降噪，docs/02 §2.1）。
            if let Some(announcer) = &announcer {
                announcer.set_all_paired(true);
            }
            // 单条会话驱动至断开；错误只记日志不退出 accept 循环
            // （NFR-5 故障隔离：从机崩溃/掉线不影响主控在线）。
            // host 侧传入 accept 通道源：会话期间到达的剪贴板连接在会话内
            // 分派（docs/02 §4.4），控制连接窥探后随返回值暂存。
            let mut end = drive_session(
                Role::Host,
                identity.clone(),
                connection,
                Arc::clone(&bus),
                &mut rx_cmd,
                edge,
                SessionConfigs {
                    keymap: &keymap,
                    hotkeys: &hotkeys,
                },
                &config,
                Some(&mut server),
            )
            .await;
            pending = match &mut end {
                Ok((_, session_pending)) => session_pending.take(),
                Err(_) => None,
            };
            if let Err(error) = &end {
                tracing::warn!(target: "session::rt", %error, "host session ended; waiting for next client");
            }
            if let Some(announcer) = &announcer {
                announcer.set_all_paired(false);
            }
            if matches!(end, Ok((SessionEnd::Quit, _))) {
                return Ok((SessionEnd::Quit, rx_cmd));
            }
            if matches!(end, Ok((SessionEnd::RoleSwitch, _))) {
                // 托盘角色切换：会话已优雅断开，accept 循环让位给
                // supervisor 重建（run_session 返回后 server 随之 drop，
                // 监听端口释放供重建复用）。命令通道交还 supervisor。
                return Ok((SessionEnd::RoleSwitch, rx_cmd));
            }
            if matches!(end, Ok((SessionEnd::ConfigReload, _))) {
                // 换码协议（docs/07 §3.3）：会话内安全码引用变更 → 全部
                // 会话断开。server 内嵌旧 PSK，accept 循环不得带着旧监听
                // 继续接客——让位 supervisor 重建（新码派生 + 重新绑定）。
                return Ok((SessionEnd::ConfigReload, rx_cmd));
            }
            if rx_cmd.is_closed() {
                // 命令通道关闭（UI 已退出）：accept 循环一并收尾。
                return Ok((SessionEnd::SessionClosed, rx_cmd));
            }
        }
    }
}

/// 主控侧入口①：绑定监听并启动 accept 循环（每连接 responder 握手）。
///
/// 握手成功连接经 [`BoundHost::run_session`] 交付；错码连接被静默丢弃
/// （docs/02 §0），来源 IP 计入限速。
///
/// # Errors
/// 端口绑定失败（占用/权限）。
pub async fn host_listen(opts: HostOptions) -> anyhow::Result<BoundHost> {
    let server_opts = ServerOptions {
        bind: opts.bind,
        throttle: opts.throttle,
        allowlist: opts.allowlist.clone(),
    };
    let server = serve::serve(server_opts, &opts.psk)
        .await
        .map_err(|error| anyhow::anyhow!("监听 {} 失败：{error}", opts.bind))?;
    let local_addr = server.local_addr();
    tracing::info!(target: "net::serve", %local_addr, "host listening");
    Ok(BoundHost {
        local_addr,
        server,
        identity: opts.identity,
        keymap: opts.keymap,
        hotkeys: opts.hotkeys,
        discovery_baseline: opts.discovery,
        allowlist_baseline: opts.allowlist,
    })
}

/// 会话期间的新连接轮询（host）：[`Server::next_connection`] cancel-safe
/// （mpsc recv）；client（无 server）永挂起——select 分支零唤醒。
pub(super) async fn poll_incoming(server: Option<&mut Server>) -> Option<Connection> {
    match server {
        Some(server) => server.next_connection().await,
        None => std::future::pending().await,
    }
}
