//! `session_rt` — TCP 会话运行时（tokio 执行域，docs/01 §2）。
//!
//! ```text
//! host: serve(opts, psk) → 逐条接受 Server::next_connection() → Connection（循环）
//! client(手动): connect(addr, psk, throttle) → Connection → 断开后退避重连（FR-5.3）
//! client(发现): Browser::scan_once → 候选逐个 connect → 断开/失败后退避 + 刷新候选
//! 双端: Dispatcher::on_handshake_ready(hs_hash) → select! {
//!   transport.recv → 解密明文喂 Dispatcher → SessionAction
//!   interval.tick  → Dispatcher::on_timer（3s ping / 9s 判死）
//!   rx_cmd.recv    → LocalCmd（Pause/Resume/Quit）
//!   edge 轮询(10ms, host+macos) → EdgeSensor::feed → 门控（暂停/受控中/鼠标键
//!   按下，11-22 第三轮；控制关系变化后 150ms 防抖，11-24）→ LocalCmd::EdgeCrossing
//!   受控光标回报(10ms, client) → 归一化采样（mac=rects 快照；其余=sink 查询，
//!   11-22）→ LocalCmd::ReportControlledCursor
//! } → SessionAction::Send 编码 → transport.send（Noise 加密 + 分帧）
//! ```
//!
//! - 核心状态机在 tokio 侧驱动（[`Session`] + [`SystemClock`]），与
//!   `loopback.rs` 共享同一套 core 语义；状态经 [`StateBus`] 推 UI 快照，
//!   命令经 `mpsc::Receiver` 消费——UI 不感知 TCP 细节（docs/06 §6 纯投影）；
//! - 握手语义（FR-1.4）：serve/connect 全部复用 M2-TCP 交付的
//!   [`xcontrol_net::serve`]——错码折叠 [`NetError::HandshakeFailed`]、
//!   per-来源 IP 限速，本模块只做会话层组装与状态上报；
//! - 重连语义（FR-5.3，11-17-m3-discovery）：M2"直连失败即退出"升级为
//!   [`ReconnectPlanner`] 退避循环（1s→2s→…→30s 封顶、成功重置）；发现模式
//!   每轮退避醒来先刷新候选（docs/02 §2.2"重连期间每轮都先刷新候选"）；
//!   节流（每候选每轮至多 1 次握手）由循环结构 + connect 侧 throttle 承担；
//! - 发现模式 PSK：候选携带主控 instance id（公开，docs/02 §3.1 盐输入），
//!   逐候选 `PskCache` 派生（同码同 id 只派生一次）；id 全零的 TCP 兜底候选
//!   回退手动派生（browse.rs"决策记录"）；
//! - 泄露纪律：错误文案不含安全码/派生中间值；对端只见连接消失。

mod client;
mod cursor_return;
mod discover;
mod drive;
mod host;

#[cfg(test)]
mod tests;

use std::time::Duration;

pub use client::{ClientOptions, client_dial_once, client_session};
pub use discover::{DiscoverOptions, client_discover};
pub use host::{BoundHost, HostOptions, host_listen};
use xcontrol_config::{Config, HotkeysConfig, KeymapConfig, LayoutConfig};

use crate::state::SharedConfig;

/// 会话循环的 Timer 步进周期（会话内部按 Options 自行判定 ping/判死时刻）。
pub(super) const TIMER_PERIOD: Duration = Duration::from_millis(500);

/// `RuntimeConfigUpdate` 的统一消费点（11-18-m4-ui 生效框架，docs/06 §4.1）：
/// 新配置写入共享单元 + 日志级别立即重建（`logging::set_level`）+ 观测日志。
///
/// 返回变化摘要（[`ConfigDelta`]）：换码协议（docs/07 §3.3）消费方据此断开
/// 全部会话——旧 PSK 派生的会话在换码后必须终止重握手；net 段是否需要重建
/// 由调用方按自身基线判定（accept 循环只关心端口、发现循环关心整段 net）。
pub(super) fn store_runtime_config(cell: &SharedConfig, config: &Config) -> ConfigDelta {
    let code_ref_changed = {
        let mut cell = cell
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = cell.security_code_ref != config.security_code_ref;
        *cell = config.clone();
        changed
    };
    // 日志级别立即生效（docs/06 §4.1 生效时点表第一行）。
    crate::logging::set_level(config.general.log_level);
    // 界面语言立即生效（FR-6.5，11-19-m6-release）：与 log_level 同消费点——
    // tr() 读进程全局语言，UI 下一次渲染 / 托盘下一轮投影即新语言。
    xcontrol_i18n::set_language(
        xcontrol_i18n::Lang::parse(&config.general.language).unwrap_or(xcontrol_i18n::Lang::ZhCn),
    );
    // 剪贴板允许格式立即更新（FR-4.4）。
    crate::clip_rt::set_allowed_formats(&config.clipboard.formats);
    // 文件传输限额同步写入 FileHub（无嵌套锁：config 已由调用方借用）。
    crate::file_channel::lock_hub().set_limits(crate::file_channel::Limits {
        enabled: config.file_transfer.enabled,
        max_bytes: config.file_transfer.max_bytes,
        confirm_threshold_bytes: config.file_transfer.confirm_threshold_bytes,
    });
    if code_ref_changed {
        // 换码协议（docs/07 §3.3）：全部会话断开 + PSK 重建——调用方消费
        // [`ConfigDelta::code_ref_changed`]；PskCache 属发现循环局部（重建即
        // 失效，psk.rs `psk_cache_hits_and_invalidation` 钉死换码新键新派生）。
        tracing::info!(
            target: "app::settings",
            "security code ref changed; sessions will reconnect with new PSK"
        );
    }
    tracing::debug!(target: "app::settings", "runtime config stored");
    ConfigDelta { code_ref_changed }
}

/// `store_runtime_config` 的变化摘要（消费方按需反应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ConfigDelta {
    /// 安全码引用变化（docs/07 §3.3 换码协议）：消费方断开会话/上抛重建，
    /// supervisor 侧按新引用重新解析安全码并派生 PSK。
    pub(super) code_ref_changed: bool,
}

/// 布局配置读取（M5 布局协商随帧路径，docs/06 §4.1 `[layout]` 生效时点）：
/// 锁定共享单元后克隆 `[layout]` 段——锁粒度只覆盖克隆本身，会话循环
/// `select` 分支内不长时间持锁。
pub(super) fn locked_layout(cell: &SharedConfig) -> LayoutConfig {
    let config = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    config.layout.clone()
}

/// 会话级配置刷新（`SessionConfigs` 构造点读最新值，docs/06 §4.1）：cell 与本地
/// 副本不同则整体替换 keymap/hotkeys。返回是否刷新（观测日志用）。
///
/// 11-21 起运行中会话的热键/映射改动走热更新路径即时生效（`drive_session` 的
/// `RuntimeConfigUpdate` 分支）——本函数只承担**无活动会话**期间的构造点取值
/// （下一次会话按新值编译）。
pub(super) fn refresh_session_configs(
    cell: &SharedConfig,
    keymap: &mut KeymapConfig,
    hotkeys: &mut HotkeysConfig,
) -> bool {
    let latest = cell
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if latest.keymap != *keymap || latest.hotkeys != *hotkeys {
        *keymap = latest.keymap;
        *hotkeys = latest.hotkeys;
        tracing::debug!(
            target: "app::settings",
            "session config refreshed for next connection"
        );
        true
    } else {
        false
    }
}

/// 会话运行体（accept 循环 / 重连循环 / 发现循环）的收束信号（M4 托盘角色切换
/// 的传播通道；main.rs 运行时 supervisor 据此重建或收尾）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// 循环按自身语义正常收束（命令通道关闭 / 监听停止）：accept 循环退出、
    /// 从机循环退出、supervisor 收尾——不含角色切换语义。
    SessionClosed,
    /// 托盘请求角色切换（FR-1.1，docs/06 §5.2）：会话已优雅断开，调用方必须
    /// **停止自身循环并原样上抛**——supervisor 收到后翻转角色重建运行时。
    RoleSwitch,
    /// 空闲期收到 `RuntimeConfigUpdate` 且 net 段变化（11-18-m4-ui 生效框架，
    /// docs/06 §4.1）：调用方让位给 supervisor 按新配置重建（端口/CIDR/发现层
    /// 需重新绑定——keymap/hotkeys 等会话级配置已入共享单元，重建后自然生效；
    /// 11-21 起运行中会话另有热更新路径即时生效）。
    /// 会话内到达的更新**不**产生此信号（设计裁定：会话不中断；net 段外的
    /// 改动在会话内即时生效或按 §4.1 时点表落地）。
    ConfigReload,
    /// 显式退出应用（[`CoreCommand::QuitApp`]）：调用方不再自动重连或继续 accept，
    /// 直接收束 supervisor。
    Quit,
}

/// 会话级配置集（每会话编译一次；会话重建/重连生效。运行中会话的改动走
/// `apply_hot_key_configs` 热更新即时生效——11-21 反馈 3/4，docs/06 §4.1）。
#[derive(Debug, Clone, Copy)]
pub struct SessionConfigs<'a> {
    /// keymap 配置（FR-3.x 映射引擎；docs/03 §4）。
    pub keymap: &'a KeymapConfig,
    /// 热键配置（FR-2.5；docs/03 §4.6：两端本地注册，命中不转发）。
    pub hotkeys: &'a HotkeysConfig,
}
