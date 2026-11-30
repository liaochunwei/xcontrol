//! `file_channel` — 独立文件 TCP 通道（FR-7.3，docs/02 §4.6，XCP 1.2+，
//! [ADR-0004](../../../docs/adr/0004-file-transfer-channel-and-materialization.md)）。
//!
//! ```text
//! 客户端（从机）                                     主控（host）
//!   控制连接 + 剪贴板通道（已有，clip_channel）
//!   再拨一条 TCP（同端口）→ 独立 Noise 握手（独立 nonce 流）
//!     → 首帧 FileBind{session_id} ──────────────────► 分派器：会话校验
//!     ►► 通道泵（双向）：元数据面 announce ⇄ 拉流面 ◄◄
//!   通道任何失败 → 3s 退避独立重连（控制会话/剪贴板通道不受影响）
//! ```
//!
//! - **协商门控（docs/02 §4.6）**：会话 minor < 2 不拨号、不发送文件域帧——
//!   协商 minor 由 session_rt 写入 [`FileHub`]（HandshakeComplete 处理点），
//!   泵发送侧与客户端拨号循环共用该门控；
//! - **域隔离（docs/02 §4.6）**：文件域 kind 仅出现在文件连接——剪贴板通道
//!   收到文件域帧 = 剥出丢弃告警（`clip_channel` 解码剥离）；控制连接上由
//!   [`split_file_frames`] 在分派前剥离；
//! - **hub 状态跨重连存活**（同 clip 的 EchoFilter 进程级共享先例）：pending
//!   槽/在途拉取不随通道重建丢失；`FileRefRx` 去重防跨重连重复通知；
//! - **b-net 阶段边界**：announce/pending/拉取请求/软失败全链路已通；源端
//!   文件字节读取未接线（入站 `FilePullReq` 回 `FileError{SOURCE_GONE}`，
//!   待 b-app 落盘与读取面）；拉取触发面（托盘/粘贴拦截）同样待 b-app。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::watch;
#[cfg(any(feature = "macos", feature = "wayland"))]
use xcontrol_clipboard::{ClipboardError, ClipboardWatch, PlatformClipboard};
use xcontrol_core::clip_plan::WIRE_CHUNK_LEN;
use xcontrol_core::clock::{Clock, SystemClock};
use xcontrol_core::file_ref::{
    FileRefRx, FileRefRxConfig, FileRefVerdict, build_manifest, manifest_fingerprint,
};
use xcontrol_core::file_rx::{FileRx, FileRxAction, FileRxConfig};
use xcontrol_core::file_serve::{FileServe, ServeVerdict};
use xcontrol_core::file_tx::FileTx;
use xcontrol_net::transport::TcpTransport;
use xcontrol_net::{HandshakeThrottle, NetError, serve};
use xcontrol_proto::file::{
    FileAck, FileBind, FileChunk, FileEnd, FileErrCode, FileError, FileMsg, FilePullReq,
};
use xcontrol_proto::{FileEntry, FileEntryKind, FileRefAnnounce, Message as _, frame};

/// 观测日志 target（文件域独立命名，诊断可分辨于剪贴板流量）。
pub const TARGET: &str = "session::file";

/// 文件通道独立重连退避：固定 3s（同剪贴板通道——通道失败只影响文件域）。
pub const FILE_CHANNEL_RECONNECT_INTERVAL: Duration = Duration::from_secs(3);

/// 文件域所需的会话 minor（docs/02 §4.6：XCP 1.2 引入，随文件域 kind 门控）。
pub const FILE_MIN_MINOR: u8 = 2;

// ============================================================
// hub：跨重连/双端共享的文件域状态（进程级单例）
// ============================================================

/// 拉取会话记账（进度/部分成功/取消判定面）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullSession {
    /// 会话所属传输。
    pub transfer_id: u32,
    /// 清单条目总数。
    pub total: usize,
    /// 已校验成功条目数。
    pub ok: usize,
    /// 已失败条目数。
    pub failed: usize,
    /// 已成功条目的暂存路径（挂板顺序 = pending 顺序；失败条目不入列）。
    pub staged: Vec<PathBuf>,
    /// 已接收字节（chunk 落盘记账——进度条分子；失败不回退，进度保守单调）。
    pub received_bytes: u64,
    /// 清单总字节（pending 槽；进度条分母；0 = 未知——按条目数折算百分比）。
    pub total_bytes: u64,
}

/// 文件域配置上限（config `[file_transfer]` → hub 装配面）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// 单清单总字节上限（发送端不发布超限清单；接收端超限拒绝）。
    pub max_bytes: u64,
    /// 确认阈值（超过需二次点击；0 = 恒需确认关闭面）。
    pub confirm_threshold_bytes: u64,
    /// 文件传输启用面（关闭 = 不发布/不拉取）。
    pub enabled: bool,
}

/// 文件域共享状态（进程级单例，[`file_hub`] 取用；同 clip 的 shared_echo 先例）。
#[derive(Debug, Default)]
pub struct FileHub {
    /// 当前会话协商 minor（session_rt 在 HandshakeComplete 写入；None = 未协商）。
    session_minor: Option<u8>,
    /// 本机文件清单（b-app 在本机剪贴板出现文件引用时发布；泵发送后登记指纹节流）。
    outbound: Option<FileRefAnnounce>,
    outbound_fp: Option<[u8; 16]>,
    /// 对端最近通告的 pending 槽（代次失效/去重在泵内 [`FileRefRx`] 承接，
    /// docs/04 §8.2；本字段是托盘投影源，b-app 消费）。
    pending: Option<xcontrol_core::file_ref::PendingSlot>,
    /// 待发拉取请求（单条兼容面：测试/单条目路径；泵优先消费）。
    pull_request: Option<(u32, u32)>,
    /// 拉取队列（托盘「接收文件」整单入队；泵在接收端空闲时逐条消费——
    /// 顺序拉流、全条目完成后统一挂板）。
    pull_queue: Vec<(u32, u32)>,
    /// 本机清单对应的实际路径（与 outbound.entries 同序；b-平台：serve 分块
    /// 发送按此打开文件——路径不出 wire、仅本机持有，docs/07 §9 元数据最小化）。
    outbound_paths: Vec<PathBuf>,
    /// 展开后子条目的本机路径（按全局下标；Expand 时追加——源端枚举/读取面；
    /// 顶层/未展开下标为 None，读取回退 outbound_paths）。
    outbound_child_paths: Vec<Option<PathBuf>>,
    /// 接收端相对路径表（按全局下标；顶层 = 条目名，子条目 = 父相对路径/子名
    /// ——暂存树与挂板树的还原依据）。
    rel_paths: Vec<String>,
    /// 传输 id 分配器（每进程单调；拉取/通告双方独立命名空间）。
    next_transfer_id: u32,
    /// 本机通告代次（每进程单调递增；接收端 (origin_id, origin_seq) 去重键——
    /// 见 LOCAL_ORIGIN_ID 注释）。
    origin_seq: u32,
    /// 拉取会话（切片 d：进度/部分成功/取消的记账面；None = 空闲）。
    pub session: Option<PullSession>,
    /// 取消请求（托盘「取消文件传输」入口；泵消费后本地收尾 + 对端 Cancel 帧）。
    cancel_requested: bool,
    /// 确认武装（超阈值二次点击语义：第一次点击置位，第二次点击执行拉取）。
    confirm_armed: bool,
    /// 配置上限（session_rt 装配点写入；None = 协议默认）。
    limits: Option<Limits>,
    /// 文件检测器隔离开关（测试专用；生产恒 false）。置位 = 泵不接驳共享
    /// 剪贴板（防集成测试读宿主机真实剪贴板——见 run_file_pump 检测器注释）。
    file_detector_disabled: bool,
    /// 挂板回环防线（docs/04 §8.2 写入自标记的文件域等价）：物化挂板后的清单
    /// 指纹 + 时刻——本机检测在 2s 窗口内命中同指纹不重新通告（防 B 物化 →
    /// B 检测 → 回传 A 的回环）。跨会话保留（防线不随会话失效）。
    mounted_fp: Option<[u8; 16]>,
    mounted_at_ms: u64,
    /// 已校验完成的条目（transfer_id, entry；有界保留最近 256 条）。
    pub verified: Vec<(u32, u32)>,
    /// 条目级软失败记录（可重试语义，docs/02 §4.6 防护规则 6；有界保留最近 256 条）。
    pub failures: Vec<String>,
}

const MAX_HUB_HISTORY: usize = 256;

fn push_bounded<T>(vec: &mut Vec<T>, item: T) {
    if vec.len() >= MAX_HUB_HISTORY {
        vec.remove(0);
    }
    vec.push(item);
}

impl FileHub {
    /// 当前会话协商 minor。
    #[must_use]
    pub fn session_minor(&self) -> Option<u8> {
        self.session_minor
    }

    /// 会话协商完成（session_rt 写入；新会话覆盖旧值）。
    pub fn set_session_minor(&mut self, minor: u8) {
        self.session_minor = Some(minor);
    }

    /// 协商门控（docs/02 §4.6：minor ≥ 2 才允许文件域）。
    #[must_use]
    pub fn file_capable(&self) -> bool {
        self.session_minor
            .is_some_and(|minor| minor >= FILE_MIN_MINOR)
    }

    /// 配置启用门控（`[file_transfer].enabled`，未配置默认开启）。
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.limits.is_none_or(|limits| limits.enabled)
    }

    /// 本机清单（泵读取发送）。
    #[must_use]
    pub fn outbound(&self) -> Option<&FileRefAnnounce> {
        self.outbound.as_ref()
    }

    /// 发布本机清单（b-app 调用；指纹节流基线重置——新清单必发）。
    pub fn publish_manifest(&mut self, announce: FileRefAnnounce) {
        self.outbound_fp = None;
        self.outbound = Some(announce);
    }

    /// 发送指纹登记（泵发送后写，防每拍重发）。
    pub fn mark_outbound_sent(&mut self, fingerprint: [u8; 16]) {
        self.outbound_fp = Some(fingerprint);
    }

    /// 已发送指纹（泵节流判定）。
    #[must_use]
    pub fn outbound_sent_fp(&self) -> Option<[u8; 16]> {
        self.outbound_fp
    }

    /// 对端 pending 槽（托盘投影源）。
    #[must_use]
    pub fn pending(&self) -> Option<&xcontrol_core::file_ref::PendingSlot> {
        self.pending.as_ref()
    }

    /// pending 槽写入（泵在合法 announce 应用后调用）。同步初始化接收端
    /// rel_paths 表（根因 #6：接收端无 publish 面.rel_paths 恒空 → 暂存/
    /// 挂板文件名走 entry-N 占位——2026-11-27 双机实测暴露）。子树展开经
    /// append_pending_entries 追加。
    pub fn set_pending(&mut self, slot: xcontrol_core::file_ref::PendingSlot) {
        self.rel_paths = slot
            .entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        self.outbound_child_paths.clear();
        // 最后复制者赢（用户语义：多次复制只待最后一次——前面的复制不一定
        // 是想做远程粘贴）：新清单到达即作废旧拉取意图（队列/待发请求）；
        // 进行中条目由源端清单换代自然 FileError 收敛，不强行中断。
        self.pull_queue.clear();
        self.pull_request = None;
        self.pending = Some(slot);
    }

    /// 请求拉取一条目（b-app 粘贴动作/测试入口；offset 恒 0——断点续传切片 d）。
    pub fn request_pull(&mut self, transfer_id: u32, entry: u32) {
        self.pull_request = Some((transfer_id, entry));
    }

    /// 整单入队（托盘「接收文件」）：pending 槽全部条目按序排队。
    pub fn request_pull_all_pending(&mut self) {
        if let Some(slot) = &self.pending {
            let ids: Vec<(u32, u32)> = (0..slot.entries.len() as u32)
                .map(|entry| (slot.transfer_id, entry))
                .collect();
            self.pull_queue.extend(ids);
        }
    }

    /// 拉取队列批量入队（Expand 后文件子条目续拉；排序 = 下标序）。
    pub fn extend_pull_queue(&mut self, ids: Vec<(u32, u32)>) {
        self.pull_queue.extend(ids);
    }

    /// 取走待发拉取请求（泵消费：单条优先，其次队列首条）。
    pub fn take_pull_request(&mut self) -> Option<(u32, u32)> {
        if self.pull_request.is_some() {
            return self.pull_request.take();
        }
        if !self.pull_queue.is_empty() {
            return Some(self.pull_queue.remove(0));
        }
        None
    }

    /// 拉取面是否仍有待发请求（收敛判定用）。
    #[must_use]
    pub fn pull_pending(&self) -> bool {
        self.pull_request.is_some() || !self.pull_queue.is_empty()
    }

    /// 目录展开登记（接收端）：父目录壳建立并入挂板面（目录树随顶层目录
    /// 带出——Finder 粘贴目录即整树）；进度 ok 计数同步（显示面）。
    pub fn note_expanded_parent(&mut self, transfer_id: u32, parent: u32, shell: PathBuf) {
        self.record_progress(transfer_id, true, Some(shell));
        let _ = parent;
    }

    /// 拉取队列长度（诊断/测试面）。
    #[must_use]
    pub fn pull_queue_len(&self) -> usize {
        self.pull_queue.len()
    }

    /// 本机清单路径（serve 读取面）。
    #[must_use]
    pub fn outbound_paths(&self) -> &[PathBuf] {
        &self.outbound_paths
    }

    /// 全局下标 → 本机路径（子条目经 outbound_child_paths；越界 → None）。
    #[must_use]
    pub fn path_at(&self, index: usize) -> Option<PathBuf> {
        match self.outbound_child_paths.get(index) {
            // 子条目下标：Some(Some(path)) = 展开登记路径；Some(None) = 无路径
            Some(child) => child.clone(),
            // 顶层下标（子表未覆盖）：回退顶层路径表
            None => self.outbound_paths.get(index).cloned(),
        }
    }

    /// Expand 子条目路径登记（源端：与下标空间同步追加——base 前补 None 占位，
    /// 防子表下标错位）。
    pub fn push_child_paths(&mut self, base: usize, paths: Vec<Option<PathBuf>>) {
        while self.outbound_child_paths.len() < base {
            self.outbound_child_paths.push(None);
        }
        self.outbound_child_paths.extend(paths);
    }

    /// 接收端：Expand 子条目追加进 pending 槽 + 相对路径表（返回新条目区间
    /// `[base, base+len)`；无 pending → None）。
    pub fn append_pending_entries(
        &mut self,
        base: usize,
        entries: Vec<FileEntry>,
        rel_prefix: &str,
    ) -> Option<(usize, usize)> {
        let slot = self.pending.as_mut()?;
        if base != slot.entries.len() {
            return None;
        }
        // rel 表按全局下标对齐（base 前占位，防子表下标错位——同 child_paths）
        while self.rel_paths.len() < base {
            self.rel_paths
                .push(format!("entry-{}", self.rel_paths.len()));
        }
        for entry in &entries {
            self.rel_paths.push(format!("{rel_prefix}/{}", entry.name));
        }
        slot.entries.extend(entries);
        slot.total_bytes = slot.entries.iter().map(|e| e.size).sum();
        Some((base, slot.entries.len()))
    }

    /// 全局下标 → 相对路径（落盘树/挂板树还原；越界 → 条目名兜底）。
    #[must_use]
    pub fn rel_path_at(&self, index: usize) -> String {
        self.rel_paths
            .get(index)
            .cloned()
            .unwrap_or_else(|| format!("entry-{index}"))
    }

    /// 分配下一传输 id（单调）。
    pub fn take_next_transfer_id(&mut self) -> u32 {
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1);
        self.next_transfer_id
    }

    /// 本机剪贴板文件引用发布（b-平台检测面：manifest + 实际路径同记；挂板
    /// 回环防线——2s 窗口内命中 mounted 指纹不发布）。
    pub fn publish_local_manifest(
        &mut self,
        entries: Vec<FileEntry>,
        paths: Vec<PathBuf>,
        now_ms: u64,
    ) {
        if !self.is_enabled() {
            return;
        }
        let fingerprint = manifest_fingerprint(&entries);
        if self.mounted_fp == Some(fingerprint)
            && now_ms.saturating_sub(self.mounted_at_ms) <= MOUNT_ECHO_WINDOW_MS
        {
            tracing::debug!(target: TARGET,
                "ignoring file clipboard echo within 2s window");
            return;
        }
        // 配置面（切片 d R4）：总字节超上限 → 不发布（发送端自律）
        let max_bytes = self
            .limits
            .map_or(FileRefAnnounce::DEFAULT_MAX_TOTAL_BYTES, |l| l.max_bytes);
        let total: u64 = entries
            .iter()
            .fold(0u64, |acc, entry| acc.saturating_add(entry.size));
        if total > max_bytes {
            tracing::warn!(target: TARGET, total, max_bytes,
                "local file manifest exceeds max_bytes; skipping");
            return;
        }
        let transfer_id = self.take_next_transfer_id();
        let copied_at_ms = now_ms;
        // 代次递增（接收端去重键的一半；进程内单调——不随会话 reset 回退，
        // 重连后接收端 FileRefRx 重建、last_seen 清零，无 seq 落差问题）
        self.origin_seq = self.origin_seq.wrapping_add(1);
        match build_manifest(
            transfer_id,
            LOCAL_ORIGIN_ID,
            self.origin_seq,
            entries.clone(),
            copied_at_ms,
        ) {
            Ok(Some(announce)) => {
                tracing::debug!(target: TARGET, transfer_id, entries = entries.len(),
                    "local file manifest published");
                self.outbound_paths = paths.clone();
                self.outbound_child_paths.clear();
                self.rel_paths = paths
                    .iter()
                    .map(|path| {
                        path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    })
                    .collect();
                self.publish_manifest(announce);
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(target: TARGET, %error, "failed to build local file manifest");
            }
        }
    }

    /// 挂板回环防线指纹（诊断/测试）。
    #[must_use]
    pub fn mounted_fp(&self) -> Option<[u8; 16]> {
        self.mounted_fp
    }

    /// 物化挂板登记（EntryVerified → write_file_urls 成功后调用）。
    pub fn set_mounted(&mut self, fingerprint: [u8; 16], now_ms: u64) {
        self.mounted_fp = Some(fingerprint);
        self.mounted_at_ms = now_ms;
    }

    /// 消费 pending 槽（切片 c 一次性语义：物化挂板成功后清空 pending 与
    /// 拉取队列——托盘「接收文件」随之消失，随后粘贴组合因无货放行）。
    pub fn consume_pending(&mut self) {
        self.pending = None;
        self.pull_queue.clear();
        self.pull_request = None;
    }

    /// 拉取会话记账面（None = 空闲；托盘进度投影源）。
    #[must_use]
    pub fn session(&self) -> Option<&PullSession> {
        self.session.as_ref()
    }

    /// 会话建立（泵发起首条拉取时；幂等——同 transfer 重复调用不动）。
    /// `total_bytes` 取 pending 槽清单聚合（进度条分母；未知传 0）。
    pub fn ensure_session(&mut self, transfer_id: u32, total: usize, total_bytes: u64) {
        if self.session.is_none() {
            self.session = Some(PullSession {
                transfer_id,
                total,
                ok: 0,
                failed: 0,
                staged: Vec::new(),
                received_bytes: 0,
                total_bytes,
            });
        }
    }

    /// 拉取请求取消（托盘「取消文件传输」入口；泵消费）。
    pub fn request_cancel(&mut self) {
        self.cancel_requested = true;
    }

    /// chunk 字节记账（进度条分子；transfer 不匹配不串账，失败不回退）。
    pub fn record_chunk_bytes(&mut self, transfer_id: u32, len: usize) {
        if let Some(session) = self.session.as_mut()
            && session.transfer_id == transfer_id
        {
            session.received_bytes = session.received_bytes.saturating_add(len as u64);
        }
    }

    /// 取走取消请求。
    pub fn take_cancel(&mut self) -> bool {
        std::mem::take(&mut self.cancel_requested)
    }

    /// 会话进度记账（ok/failed 各计一次；返回是否达成完成判定）。
    pub fn record_progress(
        &mut self,
        transfer_id: u32,
        ok: bool,
        staged_path: Option<PathBuf>,
    ) -> bool {
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        if session.transfer_id != transfer_id {
            return false;
        }
        if ok {
            session.ok += 1;
            if let Some(path) = staged_path {
                session.staged.push(path);
            }
        } else {
            session.failed += 1;
        }
        session.ok + session.failed >= session.total
    }

    /// 会话收尾（完成判定达成后调用）：返回待挂板路径（空 = 无成功条目——
    /// pending 保留供重试）；会话与队列随之清理。
    pub fn finalize_session(&mut self) -> Vec<PathBuf> {
        let staged = self
            .session
            .take()
            .map(|session| session.staged)
            .unwrap_or_default();
        self.pull_queue.clear();
        self.pull_request = None;
        staged
    }

    /// 配置上限装配（session_rt 装配点写入）。
    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = Some(limits);
    }

    /// 文件检测器隔离开关（集成测试置位；`reset_for_new_session` 不重置——
    /// 测试在 reset 后置位，泵 spawn 前生效）。
    pub fn set_file_detector_disabled(&mut self) {
        self.file_detector_disabled = true;
    }

    /// 检测器隔离开关读取（泵 spawn 点）。
    #[must_use]
    pub fn file_detector_disabled(&self) -> bool {
        self.file_detector_disabled
    }

    /// 配置上限（None = 协议默认，调用方兜底）。
    #[must_use]
    pub fn limits(&self) -> Option<Limits> {
        self.limits
    }

    /// 超阈值确认武装（第一次点击置位）。
    pub fn arm_confirm(&mut self) {
        self.confirm_armed = true;
    }

    /// 确认武装状态（托盘标签「需确认」投影 + 拉取放行判定）。
    #[must_use]
    pub fn confirm_armed(&self) -> bool {
        self.confirm_armed
    }

    /// 清确认武装（拉取执行后）。
    pub fn disarm_confirm(&mut self) {
        self.confirm_armed = false;
    }

    /// 清空会话期状态（控制会话结束随行清理；跨会话不得残留旧对端清单）。
    pub fn reset_for_new_session(&mut self) {
        self.pending = None;
        self.pull_request = None;
        self.pull_queue.clear();
        self.verified.clear();
        self.failures.clear();
        self.outbound = None;
        self.outbound_fp = None;
        self.outbound_paths.clear();
        self.outbound_child_paths.clear();
        self.rel_paths.clear();
        self.session = None;
        self.cancel_requested = false;
        self.confirm_armed = false;
        self.session_minor = None;
    }
}

/// 挂板回声抑制窗口：2s（docs/04 §5 防线 1 时间窗的文件域等价）。
const MOUNT_ECHO_WINDOW_MS: u64 = 2_000;
/// 暂存目录过期清理窗口：24 小时（避免临时文件无限堆积占满磁盘）。
const STAGING_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// 目录展开响应超时：10 秒（与 chunk 空闲超时同量级）。
const EXPAND_TIMEOUT: Duration = Duration::from_secs(10);
/// 本机通告的 origin 身份（wire 字段必填；单会话拓扑 M4 至多一个对端，固定值
/// 足够）。**seq 不再是常量**：接收端以 `(origin_id, origin_seq)` 代次去重
/// （docs/04 §8.2），常量 seq 会让同机第二次起的复制被判 Duplicate 丢弃——
/// "最后一次复制赢"失效（2026-11-28 双机实测暴露）；现按发布次序进程内单调递增。
const LOCAL_ORIGIN_ID: [u8; 16] = [0xA1; 16];
/// 暂存目录：按用户隔离的系统临时子目录（docs/07 §9 专用暂存面）。
fn staging_dir() -> PathBuf {
    let suffix = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".to_owned());
    let safe_suffix: String = suffix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect();
    let dir = std::env::temp_dir().join(format!(
        "xcontrol-file-transfer-{}",
        if safe_suffix.is_empty() {
            "user"
        } else {
            &safe_suffix
        }
    ));
    ensure_private_dir(&dir);
    dir
}

fn ensure_private_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

/// 清理超过 [`STAGING_TTL`] 的过期暂存子目录（启动/建连期调用一次，fail-soft）。
pub fn cleanup_stale_staging_dirs() {
    let root = staging_dir();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let expired = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > STAGING_TTL);
        if expired {
            let path = entry.path();
            if meta.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// 暂存目录（集成测试可见性；生产代码用内部私有路径）。
#[doc(hidden)]
#[must_use]
pub fn staging_dir_for_test() -> PathBuf {
    staging_dir()
}

/// 进程级 hub 单例（同 [`crate::clip_rt::shared_echo`] 的 OnceLock 先例——
/// 跨通道重连/跨会话重建存活，防重连后状态丢失）。
pub fn file_hub() -> &'static Mutex<FileHub> {
    static HUB: OnceLock<Mutex<FileHub>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(FileHub::default()))
}

/// hub 锁取用（poison 视为不可恢复——同仓库 `unwrap_or_else(PoisonError)` 惯例）。
pub fn lock_hub() -> std::sync::MutexGuard<'static, FileHub> {
    file_hub()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ============================================================
// host 侧：新连接首帧分派（FileBind）——由 clip_channel::classify_incoming 调用
// ============================================================

/// host 侧文件通道接入（`FileBind` 会话校验通过后由分派器调用）：spawn 泵任务，
/// 返回 guard（调用方持有；新通道替换旧通道时 close）。
pub fn accept_file_channel(
    transport: TcpTransport,
    control_session_id: [u8; 16],
    peer: SocketAddr,
) -> FileChannelGuard {
    tracing::debug!(target: TARGET, peer = %peer,
        "file channel accepted");
    let (stop_tx, stop_rx) = watch::channel(false);
    let handle = tokio::spawn(run_file_pump(transport, control_session_id, stop_rx));
    FileChannelGuard { stop_tx, handle }
}

/// 文件通道泵任务的句柄（host 侧持有；客户端循环内泵直接 await 无需 guard）。
#[derive(Debug)]
pub struct FileChannelGuard {
    stop_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl FileChannelGuard {
    /// 关闭通道：stop 信号 + abort 兜底（同 [`crate::clip_channel::ClipChannelGuard::close`]）。
    pub fn close(self) {
        let _ = self.stop_tx.send(true);
        self.handle.abort();
    }
}

// ============================================================
// 通道泵（双端共用）
// ============================================================

/// 通道明文流 → `FileMsg` 序列（通道上只允许文件域帧，docs/02 §4.6 域隔离）。
fn decode_file_channel_frames(stream: &[u8]) -> Result<Vec<FileMsg>, String> {
    use xcontrol_proto::frame::{FRAME_HEADER_LEN, decode_frame};
    let mut msgs = Vec::new();
    let mut rest = stream;
    while !rest.is_empty() {
        if rest.len() < FRAME_HEADER_LEN {
            return Err(format!("半帧头（{} 字节，违反一帧一报文契约）", rest.len()));
        }
        let frame = decode_frame(rest).map_err(|error| format!("帧解析失败：{error}"))?;
        let total = frame.total_len();
        match xcontrol_proto::file::decode_file(frame.header.kind, frame.payload) {
            Ok(Some(msg)) => msgs.push(msg),
            // kind 不在文件表：控制/剪贴板帧出现在文件通道 = 误路由（违规）。
            Ok(None) => {
                return Err(format!(
                    "非文件域帧 kind=0x{:02X}（误路由或违规，docs/02 §4.6）",
                    frame.header.kind
                ));
            }
            Err(error) => return Err(format!("文件域帧解码失败：{error}")),
        }
        rest = &rest[total..];
    }
    Ok(msgs)
}

/// 源端服务流（真实分块发送，b-app 接线）：按 serve Grant 打开的文件 +
/// 信用窗口驱动的读块面。
struct ServingEntry {
    transfer_id: u32,
    entry: u32,
    file: std::fs::File,
    /// 剩余字节（Grant.remaining；读满即 FileEnd）。
    remaining: u64,
}

/// 接收端暂存流（落盘面）：begin_pull 时建暂存文件，WriteChunk 顺序写入，
/// EntryVerified 收尾挂板。
struct StagingEntry {
    file: std::fs::File,
    path: PathBuf,
}

/// 单条已建立文件通道的泵循环（双端共用）：入站（announce → pending 槽 /
/// PullReq → serve 校验 → 服务流 / Chunk → 暂存落盘）+ 出站拍（200ms：本机
/// 清单推送、待发拉取、服务分块、超时判定、本机文件引用检测）+ 停止信号。
///
/// 任何通道失败 → 泵退出（客户端 3s 退避重连，host 等客户端重拨）；hub 状态
/// 跨重连存活（pending 槽与去重基线不随重建丢失）。
async fn run_file_pump(
    mut transport: TcpTransport,
    session_id: [u8; 16],
    mut stop: watch::Receiver<bool>,
) {
    // 通道级出站节流标记（根因 #4：原 hub 级指纹跨泵共享——双泵并存时
    // announce 只发一次且发进死通道。每泵本地 fp + 泵退出清 hub 标记。）
    let mut channel_sent_fp: Option<[u8; 16]> = None;
    if *stop.borrow_and_update() {
        return; // 通道建立即被要求停止（控制会话已收尾）
    }
    let _ = session_id; // 绑定由分派器首帧校验承接（同 clip 的本地预绑定语义）
    let mut serve = FileServe::new();
    let mut tx = FileTx::new();
    let mut rx = FileRx::new(FileRxConfig::default(), SystemClock::new());
    let mut ref_rx = FileRefRx::new(FileRefRxConfig::default());
    let mut serving: Option<ServingEntry> = None;
    let mut staging: Option<StagingEntry> = None;
    // 等待对端 Expand（Dir 拉取已发 PullReq；10s 无响应按条目失败收敛）
    let mut awaiting_expand: Option<(u32, tokio::time::Instant)> = None;
    // 本机文件引用检测器（b-平台；mac/wayland 面实装——wayland 为 mime 直通
    // 同构路径；x11/win 按 docs/05 §0.2 随平台实机实装补齐）。
    // 测试隔离（[`FileHub::set_file_detector_disabled`]）：hub 开关置位时
    // 不接驳共享剪贴板——集成测试进程的检测器会读**真实系统剪贴板**（共享
    // 实例懒初始化），把宿主机此刻的文件引用卷进测试（实测：宿主剪贴板残留
    // 的 chrome_crashpad_handler 被 announce/拉取，transfer_id 与暂存树被
    // 污染，并行时序放大为断言失败）。
    #[cfg(any(feature = "macos", feature = "wayland"))]
    let mut detector = if lock_hub().file_detector_disabled() {
        None
    } else {
        LocalFileRefDetector::new()
    };
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut wire_buf = Vec::new();
    // 帧序号（独立连接独立计数，帧层 seq 仅诊断语义，docs/02 §4.1）。
    let mut wire_seq: u32 = 0;
    let peer = transport.peer();
    cleanup_stale_staging_dirs();
    tracing::info!(target: TARGET, %peer, "file channel ready");
    loop {
        tokio::select! {
            // 停止信号（控制会话收尾 / host 换新通道）。
            _ = stop.changed() => break,

            // 入站：解密 → 全量解帧（通道上只允许文件域帧）→ 状态机。
            received = transport.recv(&mut wire_buf) => match received {
                Ok(()) => match decode_file_channel_frames(&wire_buf) {
                    Ok(msgs) => {
                        let mut out = Vec::new();
                        let mut violated = false;
                        for msg in msgs {
                            violated |= on_file_msg(
                                msg, &mut serve, &mut tx, &mut rx, &mut ref_rx,
                                &mut serving, &mut staging, &mut awaiting_expand,
                                &mut out,
                            );
                        }
                        if violated {
                            // 违规断开文件通道（独立连接语义；控制/剪贴板不受影响）。
                            break;
                        }
                        if !out.is_empty()
                            && send_file_frames(&mut transport, out, &mut wire_seq)
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    Err(reason) => {
                        tracing::warn!(target: TARGET, reason, %peer,
                            "file channel frame violation; disconnecting");
                        break;
                    }
                },
                Err(error) => {
                    tracing::debug!(target: TARGET, %error, %peer,
                        "file channel read ended");
                    break;
                }
            },

            // 出站拍：本机检测 / 清单推送 / 待发拉取 / 服务分块 / 超时判定。
            _ = ticker.tick() => {
                let mut out = Vec::new();
                let mut violated = false;

                // ⑤ 本机文件引用检测（mac 实测路径；变化触发 → 清单发布）
                #[cfg(any(feature = "macos", feature = "wayland"))]
                {
                    let now_ms = SystemClock::new().now_ms();
                    if let Some(detector) = detector.as_mut() {
                        detector.poll(now_ms);
                    }
                }

                // ② 本机清单推送（协商门控 + 指纹节流；announce 与 serve 注册
                // 同拍——后续 PullReq 校验依据；hub 清单保留，重连后按指纹不重发，
                // 新会话 reset 后重发）
                let announce = {
                    let hub = lock_hub();
                    hub.outbound()
                        .cloned()
                        .filter(|_| hub.file_capable() && hub.is_enabled())
                };
                if let Some(announce) = announce {
                    let fingerprint = manifest_fingerprint(&announce.entries);
                    // 根因 #4：节流改通道级（原 hub 级跨泵共享——双泵并存时
                    // announce 只发一次且发进死通道）
                    let already_sent = channel_sent_fp == Some(fingerprint);
                    if !already_sent {
                        serve.register(&announce);
                        channel_sent_fp = Some(fingerprint);
                        tracing::debug!(target: TARGET, transfer_id = announce.transfer_id,
                            entries = announce.entries.len(), "sent FileRefAnnounce");
                        out.push(FileMsg::RefAnnounce(announce));
                    }
                }

                // 取消消费（切片 d）：对端 Cancel 帧 + 立即本地收尾（已成功条目
                // 照常挂板，重置 rx/staging/awaiting，避免多文件取消永不收敛）
                if lock_hub().take_cancel() {
                    let tid = lock_hub().session().map(|session| session.transfer_id);
                    if let Some(transfer_id) = tid {
                        let cancel = xcontrol_proto::file::FileCancel { transfer_id };
                        let _ = rx.on_cancel(&cancel);
                        out.push(FileMsg::Cancel(cancel));
                        staging = None;
                        awaiting_expand = None;
                        let staged = lock_hub().finalize_session();
                        if !staged.is_empty() {
                            mount_list(&staged, "已取消");
                        }
                    }
                }
                // Expand 等待超时判定（10s 无响应 → 软失败释放等待，允许会话收敛）
                if let Some((transfer_id, started)) = awaiting_expand
                    && started.elapsed() >= EXPAND_TIMEOUT
                {
                    tracing::warn!(target: TARGET, transfer_id, "directory FileExpand timed out after 10s");
                    let mut hub = lock_hub();
                    push_bounded(
                        &mut hub.failures,
                        format!("transfer {transfer_id}：目录展开超时（10s）"),
                    );
                    hub.record_progress(transfer_id, false, None);
                    drop(hub);
                    awaiting_expand = None;
                }
                // ③ 待发拉取请求（size 取自 pending 槽清单；暂存文件同拍建立）。
                // 接收端空闲门控：上一条目组装或目录展开等待中不取下一条。
                let pull = {
                    let mut hub = lock_hub();
                    let idle = rx.active().is_none() && awaiting_expand.is_none();
                    if hub.file_capable() && hub.is_enabled() && idle {
                        hub.take_pull_request()
                    } else {
                        None
                    }
                };
                if let Some((transfer_id, entry)) = pull {
                    tracing::debug!(target: TARGET, transfer_id, entry, "sent FilePullReq");
                    let (size, is_dir, total, total_bytes) = {
                        let hub = lock_hub();
                        let pending = hub.pending();
                        let size = pending
                            .and_then(|slot| slot.entries.get(entry as usize))
                            .map(|e| e.size);
                        let is_dir = pending
                            .and_then(|slot| slot.entries.get(entry as usize))
                            .is_some_and(|e| e.kind == FileEntryKind::Dir);
                        let (total, total_bytes) =
                            pending.map_or((0usize, 0u64), |slot| (slot.entries.len(), slot.total_bytes));
                        (size, is_dir, total, total_bytes)
                    };
                    match size {
                        // 目录条目（prd R1）：建立拉取会话 + PullReq 触发对端 Expand
                        Some(_size) if is_dir => {
                            lock_hub().ensure_session(transfer_id, total, total_bytes);
                            awaiting_expand =
                                Some((transfer_id, tokio::time::Instant::now()));
                            out.push(FileMsg::PullReq(FilePullReq {
                                transfer_id,
                                entry,
                                offset: 0,
                            }));
                        }
                        Some(size) => {
                            lock_hub().ensure_session(transfer_id, total, total_bytes);
                            rx.begin_pull(transfer_id, entry, size);
                            // 暂存文件建立（树形 staging/{tid}/{rel}；名字经 proto
                            // 纯名校验——路径拼接无穿越分量）
                            let rel = lock_hub().rel_path_at(entry as usize);
                            let tree_root = staging_dir().join(transfer_id.to_string());
                            let path = tree_root.join(&rel);
                            if let Some(parent) = path.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            match std::fs::File::create(&path) {
                                Ok(file) => {
                                    staging = Some(StagingEntry { file, path });
                                }
                                Err(error) => {
                                    tracing::warn!(target: TARGET, %error,
                                        "failed to create staging file");
                                }
                            }
                            out.push(FileMsg::PullReq(FilePullReq {
                                transfer_id,
                                entry,
                                offset: 0,
                            }));
                        }
                        None => push_bounded(
                            &mut lock_hub().failures,
                            format!(
                                "拉取请求越界：transfer {transfer_id} entry {entry}（pending 槽无此条目）"
                            ),
                        ),
                    }
                }

                // ④ 源端服务分块泵（信用窗口内逐块读文件 → blake3 → 出站；
                // 发满即 FileEnd；Ack 在后续入站拍归还信用，窗口空则本拍停发）
                while serving.is_some() && tx.can_send() {
                    let Some(stream) = serving.as_mut() else {
                        unreachable!("循环条件已保证");
                    };
                    if stream.remaining == 0 {
                        // 0 字节文件无需读块，直接发空摘要 FileEnd 收尾
                        let transfer_id = stream.transfer_id;
                        let entry = stream.entry;
                        out.push(FileMsg::End(FileEnd {
                            transfer_id,
                            entry,
                            blake3: tx.end_digest(),
                        }));
                        let _ = tx.take_stream();
                        serve.release(transfer_id);
                        serving = None;
                        break;
                    }
                    use std::io::Read as _;
                    let read_to = stream.remaining.min(WIRE_CHUNK_LEN as u64) as usize;
                    let mut data = vec![0u8; read_to];
                    match stream.file.read(&mut data) {
                        Ok(0) => {
                            // 文件提前 EOF（拉取后文件被截断）：条目级软失败
                            push_bounded(
                                &mut lock_hub().failures,
                                format!(
                                    "transfer {} entry {}：源文件提前 EOF（可能已被修改），可重试",
                                    stream.transfer_id, stream.entry
                                ),
                            );
                            let transfer_id = stream.transfer_id;
                            let entry = stream.entry;
                            out.push(FileMsg::Error(FileError {
                                transfer_id,
                                entry: Some(entry),
                                code: FileErrCode::SIZE_MISMATCH,
                            }));
                            serving = None;
                            serve.release(transfer_id);
                            tx.reset();
                            break;
                        }
                        Ok(read_len) => {
                            data.truncate(read_len);
                            stream.remaining -= read_len as u64;
                            // next_seq/on_chunk_sent 在「流活跃 + 窗口有余」前置下
                            // 不可失败；失败即内部不变量破坏 → 按违规断通道。
                            let Some(seq) = tx.next_seq() else {
                                tracing::warn!(target: TARGET,
                                    "file serve stream missing seq; disconnecting");
                                violated = true;
                                break;
                            };
                            if let Err(error) = tx.on_chunk_sent(seq, &data) {
                                tracing::warn!(target: TARGET, %error,
                                    "file serve stream accounting error; disconnecting");
                                violated = true;
                                break;
                            }
                            let transfer_id = stream.transfer_id;
                            let entry = stream.entry;
                            tracing::trace!(target: TARGET, transfer_id, seq,
                                len = data.len(), "sent FileChunk");
                            out.push(FileMsg::Chunk(FileChunk {
                                transfer_id,
                                seq,
                                data,
                            }));
                            if stream.remaining == 0 {
                                out.push(FileMsg::End(FileEnd {
                                    transfer_id,
                                    entry,
                                    blake3: tx.end_digest(),
                                }));
                                let _ = tx.take_stream();
                                serve.release(transfer_id);
                                serving = None;
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(target: TARGET, %error, "failed to read source file");
                            let transfer_id = stream.transfer_id;
                            let entry = stream.entry;
                            out.push(FileMsg::Error(FileError {
                                transfer_id,
                                entry: Some(entry),
                                code: FileErrCode::NOT_FOUND,
                            }));
                            serving = None;
                            serve.release(transfer_id);
                            tx.reset();
                            break;
                        }
                    }
                }

                // ① 接收端超时判定（空闲 10s / 总时长 30min → 条目软失败；
                // on_tick 不产 Violation——记录面即可）
                for action in rx.on_tick() {
                    violated |= record_rx_action(action, &mut out, &mut staging);
                }

                // 会话收敛判定（切片 d R1 目录面：事件驱动收敛替代计数完成）——
                // 队列/请求/接收/等待全空 = 全部接收条目处理完毕 → 收尾挂板（不与源端 serving 耦合）。
                let converged = {
                    let hub = lock_hub();
                    hub.session().is_some()
                        && !hub.pull_pending()
                        && rx.active().is_none()
                        && awaiting_expand.is_none()
                };
                if converged {
                    let staged = lock_hub().finalize_session();
                    if staged.is_empty() {
                        tracing::warn!(target: TARGET,
                            "file pull finished with no verified entries");
                    } else {
                        mount_list(&staged, "完成");
                    }
                }

                // 违规断开文件通道（独立连接语义；控制/剪贴板不受影响）
                if violated {
                    break;
                }
                if !out.is_empty()
                    && send_file_frames(&mut transport, out, &mut wire_seq)
                        .await
                        .is_err()
                {
                    break;
                }
            },
        }
    }
    transport.shutdown().await;
    // 通道死亡：清 hub 出站指纹（同清单经新通道重发）
    lock_hub().outbound_fp = None;
    tracing::debug!(target: TARGET, %peer, "file channel closed");
}

/// 单条入站文件域消息处理（返回违规标志：true = 断开文件通道）。
#[allow(clippy::too_many_arguments)]
fn on_file_msg(
    msg: FileMsg,
    serve: &mut FileServe,
    tx: &mut FileTx,
    rx: &mut FileRx<SystemClock>,
    ref_rx: &mut FileRefRx,
    serving: &mut Option<ServingEntry>,
    staging: &mut Option<StagingEntry>,
    awaiting: &mut Option<(u32, tokio::time::Instant)>,
    out: &mut Vec<FileMsg>,
) -> bool {
    match msg {
        // 元数据面：入 pending 槽（代次失效/去重在 FileRefRx 内承接，docs/04 §8.2）。
        FileMsg::RefAnnounce(announce) => {
            if !lock_hub().is_enabled() {
                return false;
            }
            match ref_rx.on_announce(announce.clone()) {
                FileRefVerdict::Applied { .. } => {
                    tracing::debug!(target: TARGET, transfer_id = announce.transfer_id,
                        entries = announce.entries.len(), "received remote file manifest");
                    // 配置面（切片 d R4）：对**刚到达的 slot** 做上限检查，超限 → Quota 退回且不入 pending。
                    let incoming_slot = ref_rx.slot().cloned();
                    let exceed = incoming_slot.as_ref().is_some_and(|slot| {
                        let hub = lock_hub();
                        hub.limits()
                            .is_some_and(|limits| slot.total_bytes > limits.max_bytes)
                    });
                    if exceed {
                        let transfer_id = incoming_slot.map(|slot| slot.transfer_id);
                        let _ = ref_rx.invalidate();
                        if let Some(transfer_id) = transfer_id {
                            out.push(FileMsg::Error(FileError {
                                transfer_id,
                                entry: None,
                                code: FileErrCode::QUOTA,
                            }));
                        }
                        tracing::warn!(target: TARGET, "remote file manifest exceeds quota");
                        return false;
                    }
                    if let Some(slot) = incoming_slot {
                        lock_hub().set_pending(slot);
                    }
                    false
                }
                FileRefVerdict::Duplicate => false,
                FileRefVerdict::Rejected { reason } => {
                    tracing::warn!(target: TARGET, reason, "remote file manifest rejected by policy");
                    false
                }
            }
        }
        // 拉流面（源端角色）：PullReq 校验 → 服务流建立（真实文件读取，b-app
        // 接线）。路径在本端 hub（docs/07 §9：路径不出 wire、源端私有映射）。
        FileMsg::PullReq(req) => {
            tracing::debug!(target: TARGET, transfer_id = req.transfer_id, entry = req.entry,
                offset = req.offset, "received FilePullReq");
            match serve.on_pull(&req) {
                ServeVerdict::Grant {
                    transfer_id,
                    entry,
                    offset,
                    remaining,
                } => {
                    // 目录条目（prd R1）：有界枚举 → FileExpand（无字节流；子条目
                    // 入接收端下标空间后由其续拉，子目录经再展开递归）
                    if serve.entry_is_dir(transfer_id, entry) == Some(true) {
                        let base = serve.index_space_len(transfer_id);
                        let Some(root) = lock_hub().path_at(entry as usize) else {
                            out.push(FileMsg::Error(FileError {
                                transfer_id,
                                entry: Some(entry),
                                code: FileErrCode::NOT_FOUND,
                            }));
                            serve.release(transfer_id);
                            return false;
                        };
                        let (entries, child_paths) =
                            enumerate_dir(&root, 1, DIR_MAX_ENTRIES_PER_BATCH);
                        let expand = xcontrol_proto::file::FileExpand {
                            transfer_id,
                            parent: entry,
                            base,
                            entries,
                        };
                        if let Err(reason) = serve.register_expand(&expand) {
                            tracing::warn!(target: TARGET, reason, "failed to register FileExpand on source; disconnecting");
                            return true;
                        }
                        lock_hub().push_child_paths(base as usize, child_paths);
                        out.push(FileMsg::Expand(expand));
                        serve.release(transfer_id);
                        return false;
                    }
                    match open_serving(transfer_id, entry, offset, remaining) {
                        Ok(stream) => {
                            // 源端条目流开账（切片 b-core 遗漏——原 begin_entry
                            // 只在接收端发 PullReq 拍误调，源端从未开账 →
                            // FileTx.stream()=None → can_send() 恒 false →
                            // 分块泵一拍不跑 → Chunk 永不发出（2026-11-27 双机
                            // 实测根因 #3）。
                            if let Err(error) = tx.begin_entry(transfer_id, entry, remaining) {
                                tracing::warn!(target: TARGET, %error,
                                    "failed to start source file entry stream");
                                tx.reset();
                                let _ = tx.begin_entry(transfer_id, entry, remaining);
                            }
                            tracing::debug!(target: TARGET, transfer_id, entry,
                                remaining, "serving file entry stream");
                            *serving = Some(stream);
                            false
                        }
                        Err(code) => {
                            // 路径查无/打开失败：条目级软错误（可重试，不断连）
                            out.push(FileMsg::Error(FileError {
                                transfer_id,
                                entry: Some(entry),
                                code,
                            }));
                            serve.release(transfer_id);
                            false
                        }
                    }
                }
                ServeVerdict::Violation { reason } => {
                    tracing::warn!(target: TARGET, reason,
                    "FilePullReq violation; closing file channel");
                    true
                }
            }
        }
        // 拉流面（接收端角色）：组装/校验/软失败。
        FileMsg::Chunk(chunk) => {
            tracing::trace!(target: TARGET, transfer_id = chunk.transfer_id, seq = chunk.seq,
                len = chunk.data.len(), "received FileChunk");
            let mut violated = false;
            for action in rx.on_chunk(chunk) {
                violated |= record_rx_action(action, out, staging);
            }
            violated
        }
        FileMsg::End(end) => {
            tracing::debug!(target: TARGET, transfer_id = end.transfer_id, entry = end.entry,
                "received FileEnd");
            let mut violated = false;
            for action in rx.on_end(&end) {
                violated |= record_rx_action(action, out, staging);
            }
            violated
        }
        FileMsg::Error(error) => {
            if awaiting.is_some_and(|(tid, _)| tid == error.transfer_id) {
                *awaiting = None;
                let mut hub = lock_hub();
                push_bounded(
                    &mut hub.failures,
                    format!(
                        "transfer {}：目录展开失败（code {}）",
                        error.transfer_id, error.code.0
                    ),
                );
                hub.record_progress(error.transfer_id, false, None);
            }
            let mut violated = false;
            for action in rx.on_error(&error) {
                violated |= record_rx_action(action, out, staging);
            }
            violated
        }
        FileMsg::Cancel(cancel) => {
            // 源端角色收尾：取消的 transfer 若在本端服务流中 → 停止读取/释放
            //（对端已放弃，继续读无意义；tx 记账随之重置）。
            if let Some(stream) = serving
                .as_ref()
                .filter(|stream| stream.transfer_id == cancel.transfer_id)
            {
                let transfer_id = stream.transfer_id;
                *serving = None;
                serve.release(transfer_id);
                tx.reset();
            }
            if awaiting.is_some_and(|(tid, _)| tid == cancel.transfer_id) {
                *awaiting = None;
            }
            let mut violated = false;
            for action in rx.on_cancel(&cancel) {
                violated |= record_rx_action(action, out, staging);
            }
            violated
        }
        // FileBind：连接首帧由分派器消费，泵内再现 = 违规（绑定唯一）。
        FileMsg::Bind(_) => {
            tracing::warn!(target: TARGET, "duplicate FileBind on file channel");
            true
        }
        // Expand：子树展开（切片 d 目录面，prd R1）——基于接收端 pending 槽校验
        // transfer_id/parent/base 连续性（不再误调源端 serve.register_expand）。
        FileMsg::Expand(expand) => {
            let validation = {
                let hub = lock_hub();
                match hub.pending() {
                    None => Err("无活动 pending 槽却收到 FileExpand".to_owned()),
                    Some(slot) if slot.transfer_id != expand.transfer_id => Err(format!(
                        "Expand transfer_id {} 与 pending {} 不匹配",
                        expand.transfer_id, slot.transfer_id
                    )),
                    Some(slot)
                        if slot
                            .entries
                            .get(expand.parent as usize)
                            .is_none_or(|e| e.kind != FileEntryKind::Dir) =>
                    {
                        Err(format!(
                            "Expand parent {} 非 pending 目录条目",
                            expand.parent
                        ))
                    }
                    Some(slot) if expand.base as usize != slot.entries.len() => Err(format!(
                        "Expand base {} 不等于 pending 下标空间上界 {}",
                        expand.base,
                        slot.entries.len()
                    )),
                    Some(slot)
                        if slot.entries.len().saturating_add(expand.entries.len())
                            > xcontrol_core::file_serve::MAX_MANIFEST_ENTRIES =>
                    {
                        Err("Expand 后总条目数超上限".to_owned())
                    }
                    Some(_) => Ok(hub.rel_path_at(expand.parent as usize)),
                }
            };
            let rel_prefix = match validation {
                Ok(prefix) => prefix,
                Err(reason) => {
                    tracing::warn!(target: TARGET, reason, "FileExpand validation failed");
                    return true;
                }
            };
            let depth = rel_prefix.split('/').count();
            let base_usize = expand.base as usize;
            let appended =
                lock_hub().append_pending_entries(base_usize, expand.entries.clone(), &rel_prefix);
            if let Some((base, new_len)) = appended {
                // 暂存树根 + 父目录壳（mkdir -p；顶层父入挂板面）
                let tree_root = staging_dir().join(expand.transfer_id.to_string());
                let parent_shell = tree_root.join(&rel_prefix);
                let _ = std::fs::create_dir_all(&parent_shell);
                // 子目录壳（空子目录也落地）
                for entry in &expand.entries {
                    if entry.kind == FileEntryKind::Dir {
                        let rel = format!("{rel_prefix}/{}", entry.name);
                        let _ = std::fs::create_dir_all(tree_root.join(rel));
                    }
                }
                // 顶层父：壳路径入挂板面（子树随目录带出）
                if !rel_prefix.contains('/') {
                    let transfer_id = expand.transfer_id;
                    lock_hub().note_expanded_parent(transfer_id, expand.parent, parent_shell);
                }
                // 子条目续拉（下标序；超过 DIR_MAX_DEPTH 的子目录不再递归展开）
                let ids: Vec<(u32, u32)> = (base..new_len)
                    .enumerate()
                    .filter(|(offset, _)| {
                        let is_dir = expand
                            .entries
                            .get(*offset)
                            .is_some_and(|e| e.kind == FileEntryKind::Dir);
                        !is_dir || depth < DIR_MAX_DEPTH
                    })
                    .map(|(_, index)| (expand.transfer_id, index as u32))
                    .collect();
                lock_hub().extend_pull_queue(ids);
            }
            *awaiting = None;
            false
        }
        // 信用归还（源端角色）：窗口放行下一批分块（tick ④ 消化）。
        FileMsg::Ack(ack) => {
            let _ = tx.on_ack(ack.seq);
            false
        }
    }
}

/// 目录有界枚举上限：最大深度（父目录 = 第 1 层；docs/02 §4.6 防护规则 2）。
pub const DIR_MAX_DEPTH: usize = 4;
/// 单批 Expand 条目上限（同清单单帧承载约束，docs/02 §4.6 防护规则 2）。
pub const DIR_MAX_ENTRIES_PER_BATCH: usize = 512;

/// 目录直接子条目有界枚举（源端，prd R1）：单层枚举（子目录由接收端按需再发
/// PullReq 递归展开，避免扁平化破坏目录层级与重复展开），单批 ≤
/// [`DIR_MAX_ENTRIES_PER_BATCH`]；不可读或非法名条目跳过（fail-soft）。
fn enumerate_dir(
    root: &PathBuf,
    depth_used: usize,
    remaining: usize,
) -> (Vec<FileEntry>, Vec<Option<PathBuf>>) {
    let mut entries = Vec::new();
    let mut paths: Vec<Option<PathBuf>> = Vec::new();
    if depth_used > DIR_MAX_DEPTH {
        return (entries, paths);
    }
    let budget = remaining.min(DIR_MAX_ENTRIES_PER_BATCH);
    let Ok(reader) = std::fs::read_dir(root) else {
        return (entries, paths); // 不可读目录：fail-soft
    };
    for item in reader.flatten() {
        if entries.len() >= budget {
            break;
        }
        let Ok(meta) = item.metadata() else {
            continue;
        };
        let Ok(name) = item.file_name().into_string() else {
            continue; // 非 UTF-8 名：跳过（wire name 要求 UTF-8 纯名）
        };
        if !FileEntry::is_valid_name(&name) {
            continue; // 含非法字符的名跳过，防止破坏协议编码
        }
        let is_dir = meta.is_dir();
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
        // 目录 size 记 0（聚合估计不参与拉流判定——目录经 Expand 展开无字节流）
        let size = if is_dir { 0 } else { meta.len() };
        entries.push(FileEntry {
            name,
            size,
            mtime_ms,
            kind: if is_dir {
                FileEntryKind::Dir
            } else {
                FileEntryKind::File
            },
            children: 0,
        });
        paths.push(Some(item.path()));
    }
    (entries, paths)
}

/// 服务流建立：按 hub 本机清单路径（含目录展开后的子路径 `path_at`）打开文件；
/// offset 定位。失败返回条目级错误码（`FileError` 载荷）。
fn open_serving(
    transfer_id: u32,
    entry: u32,
    offset: u64,
    remaining: u64,
) -> Result<ServingEntry, FileErrCode> {
    let hub = lock_hub();
    let matches_current = hub
        .outbound()
        .is_some_and(|announce| announce.transfer_id == transfer_id);
    let path = if matches_current {
        hub.path_at(entry as usize)
    } else {
        None
    };
    drop(hub);
    let Some(path) = path else {
        return Err(FileErrCode::NOT_FOUND);
    };
    let Ok(mut file) = std::fs::File::open(&path) else {
        return Err(FileErrCode::NOT_FOUND);
    };
    // 拉取时 re-stat（docs/04 §8.4：源文件消失/截断 → 条目级错误）
    let Ok(meta) = file.metadata() else {
        return Err(FileErrCode::NOT_FOUND);
    };
    let size = meta.len();
    if offset.saturating_add(remaining) > size {
        return Err(FileErrCode::SIZE_MISMATCH);
    }
    use std::io::Seek;
    if file.seek(std::io::SeekFrom::Start(offset)).is_err() {
        return Err(FileErrCode::NOT_FOUND);
    }
    Ok(ServingEntry {
        transfer_id,
        entry,
        file,
        remaining,
    })
}

/// 接收端动作落位（仅操作接收端状态，不干扰并发的源端 `serve`/`tx`）：
/// Ack → 出站；WriteChunk → 暂存落盘；Verified → 记账落盘；Failed → 记录；
/// Violation → 返回 true（调用方断开文件通道）。
fn record_rx_action(
    action: FileRxAction,
    out: &mut Vec<FileMsg>,
    staging: &mut Option<StagingEntry>,
) -> bool {
    match action {
        FileRxAction::SendAck { seq } => {
            out.push(FileMsg::Ack(FileAck { seq }));
            false
        }
        FileRxAction::WriteChunk {
            transfer_id, data, ..
        } => {
            // 进度记账（FR-7.3 进度条投影源；失败不回退——保守单调）。
            lock_hub().record_chunk_bytes(transfer_id, data.len());
            match staging.as_mut() {
                Some(entry) => {
                    use std::io::Write;
                    if let Err(error) = entry.file.write_all(&data) {
                        tracing::warn!(target: TARGET, %error,
                            "failed to write staging file");
                    }
                }
                None => {
                    tracing::warn!(target: TARGET, "received file chunk without active staging file");
                }
            }
            false
        }
        FileRxAction::EntryVerified { transfer_id, entry } => {
            let staged_path = staging.as_ref().map(|s| s.path.clone());
            let complete = {
                let mut hub = lock_hub();
                push_bounded(&mut hub.verified, (transfer_id, entry));
                hub.record_progress(transfer_id, true, staged_path)
            };
            if let Some(staged) = staging.take() {
                drop(staged.file); // 落盘句柄收尾（write_all 已刷入 OS 页缓存）
            }
            let _ = complete; // 完成判定 = tick 收敛式（队列/接收/等待全空）
            false
        }
        FileRxAction::EntryFailed {
            transfer_id,
            reason,
            ..
        } => {
            let mut hub = lock_hub();
            push_bounded(
                &mut hub.failures,
                format!("transfer {transfer_id}：{reason}"),
            );
            hub.record_progress(transfer_id, false, None);
            drop(hub);
            *staging = None; // 暂存流随条目失败废弃（失败条目不入挂板面）
            false
        }
        FileRxAction::Violation { reason } => {
            tracing::warn!(target: TARGET, reason, "file channel receiver violation; disconnecting");
            true
        }
    }
}

/// 挂板（b-平台写路径，mac/wayland 实测；其余平台暂存路径提示）：
/// 仅在平台挂板成功时消费 pending，挂板失败保留 pending 供用户重试。
fn mount_list(paths: &[PathBuf], why: &str) {
    let fingerprint = lock_hub()
        .pending()
        .map_or([0; 16], |slot| slot.fingerprint);
    let now_ms = SystemClock::new().now_ms();
    tracing::debug!(target: TARGET, count = paths.len(), why, "mounting pulled files to clipboard");
    let _ = mount_paths(paths, fingerprint, now_ms);
}

/// 平台挂板（docs/05 §0.2「挂板」列；mac = NSURL 实测路径，wayland =
/// text/uri-list mime 直通；x11/win 待实装）。返回是否成功挂上系统剪贴板。
#[cfg(any(feature = "macos", feature = "wayland"))]
fn mount_paths(paths: &[PathBuf], fingerprint: [u8; 16], now_ms: u64) -> bool {
    // 存在性过滤（暂存面写失败的条目剔除，防把空壳路径挂上剪贴板）
    let existing: Vec<PathBuf> = paths.iter().filter(|path| path.exists()).cloned().collect();
    if existing.is_empty() {
        tracing::warn!(target: TARGET, "staged files missing on disk; skipping clipboard mount");
        return false;
    }
    let mount_result = match crate::clip_rt::shared_clipboard() {
        Some(shared) => shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write_file_urls(&existing),
        None => Err(ClipboardError::Platform {
            action: "clipboard-mount",
            reason: "共享剪贴板实例不可用".into(),
        }),
    };
    match mount_result {
        Ok(_) => {
            let mut hub = lock_hub();
            hub.set_mounted(fingerprint, now_ms);
            // 一次性消费（切片 c：托盘条目随之消失；回环防线指纹已登记）
            hub.consume_pending();
            drop(hub);
            tracing::info!(target: TARGET, count = existing.len(),
                "files received and mounted to clipboard");
            true
        }
        Err(error) => {
            tracing::warn!(target: TARGET, %error, "failed to mount staged files to clipboard");
            false
        }
    }
}

/// 非 mac/wayland 平台：挂板路径未实装（docs/05 §0.2 挂板列 pending——
/// win CF_HDROP / x11 uri-list 随平台实机实装补齐）；文件已暂存，路径留提示。
#[cfg(not(any(feature = "macos", feature = "wayland")))]
fn mount_paths(paths: &[PathBuf], _fingerprint: [u8; 16], _now_ms: u64) -> bool {
    tracing::warn!(target: TARGET,
        paths = ?paths,
        "file clipboard mount unsupported on this platform; files staged at {:?}",
        staging_dir());
    false
}

// ============================================================
// 本机文件引用检测器（b-平台检测面，mac 实测路径；其余平台随实装补齐）
// ============================================================

/// changeCount 基线 + 按变化读 file URLs → 清单发布（挂板回环防线在
/// hub.publish_local_manifest 内）。
#[cfg(any(feature = "macos", feature = "wayland"))]
struct LocalFileRefDetector {
    clipboard: std::sync::Arc<std::sync::Mutex<PlatformClipboard>>,
    seen: u64,
}

#[cfg(any(feature = "macos", feature = "wayland"))]
impl LocalFileRefDetector {
    fn new() -> Option<Self> {
        // 根因 #5 终极修复：detector 复用 clip 泵的共享剪贴板实例（同一
        // wayland 连接 / 同一 counter / 同一 watcher）——独立实例 = 第二条
        // data-control 连接，KWin 上互锁（实测卡死 file 泵 → 心跳死）。
        let clipboard = crate::clip_rt::shared_clipboard()?;
        let seen = clipboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .change_count();
        tracing::debug!(target: TARGET, seen, "file clipboard detector ready");
        Some(Self {
            clipboard: clipboard.clone(),
            seen,
        })
    }

    fn poll(&mut self, now_ms: u64) {
        // 持锁临界区仅覆盖剪贴板读取，随后立即释放 SHARED_CLIPBOARD，避免在持锁期做
        // 磁盘 std::fs::metadata 或再获取 FILE_HUB 锁（防锁嵌套与主线程阻塞）。
        let paths = {
            let mut clipboard = self
                .clipboard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !clipboard.has_changes_since(self.seen) {
                return;
            }
            self.seen = clipboard.change_count();
            tracing::debug!(target: TARGET, change_count = self.seen, "file detector observed clipboard change");
            match clipboard.read_file_urls(FileRefAnnounce::MAX_ENTRIES) {
                Ok(Some(paths)) if !paths.is_empty() => paths,
                _ => {
                    tracing::debug!(target: TARGET, "file detector: clipboard has no file URLs");
                    return;
                }
            }
        };
        tracing::debug!(target: TARGET, count = paths.len(), "file detector matched local file URLs");
        // stat → 清单条目（不存在/读取失败/非法名的条目剔除——发送面只服务可得文件）
        let mut entries: Vec<FileEntry> = Vec::new();
        let mut valid: Vec<PathBuf> = Vec::new();
        for path in paths {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !FileEntry::is_valid_name(name) {
                continue;
            }
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
            let is_dir = meta.is_dir();
            entries.push(FileEntry {
                name: name.to_owned(),
                size: if is_dir { 0 } else { meta.len() },
                mtime_ms,
                kind: if is_dir {
                    FileEntryKind::Dir
                } else {
                    FileEntryKind::File
                },
                children: 0,
            });
            valid.push(path);
        }
        if entries.is_empty() {
            return;
        }
        lock_hub().publish_local_manifest(entries, valid, now_ms);
    }
}

/// 文件域帧编码 + 逐帧独立发送（每帧一个 Noise 报文——11-20 帧粘包修复语义；
/// 背压让步同 clip 通道：每 4 帧让 TCP 缓冲排空一拍）。
async fn send_file_frames(
    transport: &mut TcpTransport,
    msgs: Vec<FileMsg>,
    wire_seq: &mut u32,
) -> Result<(), NetError> {
    let mut count = 0usize;
    for msg in msgs {
        let kind = msg.as_message().kind();
        let mut single = Vec::new();
        if let Err(error) = msg.as_message().encode_frame_into(*wire_seq, &mut single) {
            tracing::warn!(target: TARGET, kind, %error, "failed to encode outbound file frame");
            continue;
        }
        tracing::debug!(target: TARGET, kind, len = single.len(), "outbound file frame");
        *wire_seq = wire_seq.wrapping_add(1);
        if let Err(error) = transport.send(&single).await {
            tracing::warn!(target: TARGET, %error, "failed to send file frame");
            return Err(error);
        }
        count += 1;
        if count.is_multiple_of(4) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    Ok(())
}

// ============================================================
// 客户端侧：通道拨号 + 独立重连循环
// ============================================================

/// 客户端侧文件通道循环：控制会话存活期间独立维持一条文件 TCP（docs/02 §4.6）。
/// 协商 minor < 2 时不拨号（静默等 stop / 等 minor 就绪）；任何失败 → 3s 退避
/// 独立重连；控制会话结束 → 退出。
pub async fn client_file_channel_loop(
    addr: SocketAddr,
    psk: [u8; 32],
    throttle_config: xcontrol_net::ThrottleConfig,
    session_id: [u8; 16],
    mut stop: watch::Receiver<bool>,
) {
    if *stop.borrow_and_update() {
        return;
    }
    // 独立限速实例：通道拨号的成败不与控制拨号互记（同 clip 通道纪律）。
    let mut throttle = HandshakeThrottle::<SocketAddr>::with_config(throttle_config);
    loop {
        if *stop.borrow_and_update() {
            break;
        }
        // 协商门控（docs/02 §4.6）：minor 未就绪或 < 2 或配置禁用 → 等待（200ms 拍），
        // 不拨号（1.0/1.1 对端不建文件连接）。
        let can_dial = {
            let hub = lock_hub();
            hub.file_capable() && hub.is_enabled()
        };
        if !can_dial {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(200)) => continue,
                _ = stop.changed() => break,
            }
        }
        match dial_file_channel(addr, psk, &mut throttle, session_id).await {
            Ok(transport) => {
                run_file_pump(transport, session_id, stop.clone()).await;
                if *stop.borrow_and_update() {
                    break;
                }
                tracing::debug!(target: TARGET, addr = %addr,
                    "file channel disconnected; retrying in 3s");
            }
            Err(error) => {
                tracing::warn!(target: TARGET, addr = %addr, %error,
                    "file channel dial failed; retrying in 3s");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(FILE_CHANNEL_RECONNECT_INTERVAL) => {}
            _ = stop.changed() => break,
        }
    }
    tracing::debug!(target: TARGET, addr = %addr, "file channel loop exited");
}

/// 单次文件通道拨号：TCP + 独立 Noise 握手 → 首帧 `FileBind{session_id}`
/// （host 校验会话一致后静默——单工绑定确认，同 ChannelBind）。
async fn dial_file_channel(
    addr: SocketAddr,
    psk: [u8; 32],
    throttle: &mut HandshakeThrottle<SocketAddr>,
    session_id: [u8; 16],
) -> anyhow::Result<TcpTransport> {
    let mut connection = serve::connect(addr, &psk, throttle)
        .await
        .map_err(|error| anyhow::anyhow!("文件通道握手失败：{error}"))?;
    let bind = FileBind { session_id };
    let frame = bind
        .encode_frame(0)
        .map_err(|error| anyhow::anyhow!("FileBind 编码失败：{error}"))?;
    connection
        .transport
        .send(&frame)
        .await
        .map_err(|error| anyhow::anyhow!("FileBind 发送失败：{error}"))?;
    Ok(connection.transport)
}

// ============================================================
// 控制连接防御面：文件域帧剥离（docs/02 §4.6 域隔离）
// ============================================================

/// 控制连接明文流中的文件域帧剥离（出现即对端误路由/残留——剥出丢弃告警，
/// **不断连**；同 [`crate::clip_rt::split_clip_frames`] 防御面）。返回剥离
/// 文件域帧后的流（原样交会话分派器）与剥离帧 kind 列表（告警用）。
#[must_use]
pub fn split_file_frames(stream: &[u8]) -> (Vec<u8>, Vec<u8>) {
    use xcontrol_proto::frame::{FRAME_HEADER_LEN, decode_frame};
    let mut rest_stream = Vec::with_capacity(stream.len());
    let mut dropped = Vec::new();
    let mut rest = stream;
    while !rest.is_empty() {
        if rest.len() < FRAME_HEADER_LEN {
            rest_stream.extend_from_slice(rest);
            break;
        }
        let Ok(frame) = decode_frame(rest) else {
            rest_stream.extend_from_slice(rest);
            break;
        };
        let total = frame.total_len();
        if total > rest.len() {
            rest_stream.extend_from_slice(rest);
            break;
        }
        if frame::is_file_kind(frame.header.kind) {
            dropped.push(frame.header.kind);
        } else {
            rest_stream.extend_from_slice(&rest[..total]);
        }
        rest = &rest[total..];
    }
    (rest_stream, dropped)
}

// ============================================================
// 单测（纯逻辑面：通道帧解码 / 控制连接剥离）
// ============================================================

#[cfg(test)]
mod tests {
    use xcontrol_proto::FileRefAnnounce;

    use super::*;

    fn announce() -> FileRefAnnounce {
        FileRefAnnounce {
            transfer_id: 7,
            origin_id: [1; 16],
            origin_seq: 1,
            entries: vec![xcontrol_proto::FileEntry {
                name: "a.bin".to_owned(),
                size: 10,
                mtime_ms: 0,
                kind: xcontrol_proto::FileEntryKind::File,
                children: 0,
            }],
            total_bytes: 10,
            copied_at_ms: 0,
        }
    }

    /// 通道帧解码：合法文件域序列全解出（保序）。
    #[test]
    fn decode_channel_frames_accepts_file_sequence() {
        let bind = FileBind {
            session_id: [1; 16],
        }
        .encode_frame(0)
        .expect("bind 编码");
        let announce = announce().encode_frame(1).expect("announce 编码");
        let req = FilePullReq {
            transfer_id: 7,
            entry: 0,
            offset: 0,
        }
        .encode_frame(2)
        .expect("pull 编码");
        let ack = FileAck { seq: 0 }.encode_frame(3).expect("ack 编码");
        let mut stream = bind;
        stream.extend_from_slice(&announce);
        stream.extend_from_slice(&req);
        stream.extend_from_slice(&ack);
        let msgs = decode_file_channel_frames(&stream).expect("合法序列");
        assert_eq!(msgs.len(), 4, "四帧全解出");
        assert!(matches!(msgs[0], FileMsg::Bind(_)));
        assert!(matches!(msgs[1], FileMsg::RefAnnounce(_)));
        assert!(matches!(msgs[2], FileMsg::PullReq(_)));
        assert!(matches!(msgs[3], FileMsg::Ack(_)));
    }

    /// 通道帧解码：剪贴板/控制帧 = 误路由违规（文件通道只收文件域）。
    #[test]
    fn decode_channel_frames_rejects_non_file_frame() {
        use xcontrol_proto::frame::encode_frame;
        let clip_ack = xcontrol_proto::ClipAck { seq: 1 }
            .encode_frame(1)
            .expect("clip ack 编码");
        let error = decode_file_channel_frames(&clip_ack).expect_err("剪贴板帧必须违规");
        assert!(error.contains("非文件域帧"), "{error}");
        let ping =
            encode_frame(1, xcontrol_proto::frame::kind::CTRL_PING, &[0x00]).expect("ping 编码");
        assert!(decode_file_channel_frames(&ping).is_err(), "控制帧违规");
    }

    /// 通道帧解码：半帧 / 垃圾字节 = 违规。
    #[test]
    fn decode_channel_frames_rejects_malformed_stream() {
        assert!(decode_file_channel_frames(&[0x00, 0x01]).is_err(), "半帧头");
        assert!(
            decode_file_channel_frames(b"garbage!!").is_err(),
            "垃圾字节"
        );
    }

    /// 控制连接剥离（域隔离防御面）：文件域帧剥出、其余帧原样保留、
    /// 半帧/垃圾尾部原样交回（分派器自有防御面处理）。
    #[test]
    fn split_file_frames_strips_file_domain_only() {
        let key = xcontrol_proto::InputEvent::Key {
            code: xcontrol_proto::xkey::KEY_A,
            state: xcontrol_proto::KeyState::Down,
        }
        .encode_frame(1)
        .expect("key 编码");
        let announce = announce().encode_frame(2).expect("announce 编码");
        let ping =
            xcontrol_proto::frame::encode_frame(3, xcontrol_proto::frame::kind::CTRL_PING, &[0])
                .expect("ping 编码");
        let mut mixed = key.clone();
        mixed.extend_from_slice(&announce);
        mixed.extend_from_slice(&ping);
        let (rest, dropped) = split_file_frames(&mixed);
        let _ = &key;
        assert_eq!(
            dropped,
            vec![xcontrol_proto::frame::kind::FILE_REF_ANNOUNCE]
        );
        let mut expected = key.clone();
        expected.extend_from_slice(&ping);
        assert_eq!(rest, expected, "非文件域帧原样保留");
        // 半帧尾：原样交回
        let mut truncated = key;
        truncated.extend_from_slice(&[0x01, 0x02]);
        let (rest, dropped) = split_file_frames(&truncated);
        assert!(dropped.is_empty());
        assert_eq!(rest, truncated);
    }

    /// 会话字节记账生命周期（FR-7.3 进度条投影源）：建立幂等 → chunk 累加
    /// （别 transfer 不串账）→ 完成收尾清空。
    #[test]
    fn pull_session_byte_accounting_lifecycle() {
        let mut hub = FileHub::default();
        hub.set_session_minor(FILE_MIN_MINOR);
        hub.ensure_session(7, 2, 1000);
        hub.ensure_session(7, 2, 1000); // 幂等：重复建立不动
        hub.record_chunk_bytes(7, 600);
        hub.record_chunk_bytes(9, 999); // 别的 transfer 不串账
        hub.record_chunk_bytes(7, 400);
        let session = hub.session().expect("会话在");
        assert_eq!(session.received_bytes, 1000, "chunk 字节累加");
        assert_eq!(session.total_bytes, 1000, "分母取清单聚合");
        assert_eq!(session.total, 2);

        // 完成判定（ok+failed >= total）→ 收尾清空（进度归零）
        assert!(!hub.record_progress(7, true, None), "首条目未达完成判定");
        assert!(hub.record_progress(7, true, None), "次条目达成完成判定");
        let _ = hub.finalize_session();
        assert!(hub.session().is_none(), "收尾即清（进度投影归零）");
        assert!(hub.pull_queue.is_empty(), "收尾清队列");
    }

    /// 通告代次递增（2026-11-28 双机根因）：同机连续两次复制 → origin_seq
    /// 递增——接收端 (origin_id, origin_seq) 去重不再把后续复制判 Duplicate
    ///（修复前 seq 恒 1，第二次复制起全被丢弃，"最后一次复制赢"失效）。
    #[test]
    fn origin_seq_increments_per_publish() {
        let mut hub = FileHub::default();
        hub.set_session_minor(FILE_MIN_MINOR);
        let paths = vec![std::env::temp_dir().join("xcontrol-seq-test.txt")];
        std::fs::write(&paths[0], b"seq").expect("临时文件");
        let entries = |name: String| {
            vec![xcontrol_proto::FileEntry {
                name,
                size: 3,
                mtime_ms: 0,
                kind: xcontrol_proto::FileEntryKind::File,
                children: 0,
            }]
        };
        hub.publish_local_manifest(entries("a.txt".to_owned()), paths.clone(), 0);
        let seq1 = hub
            .outbound()
            .map(|announce| announce.origin_seq)
            .expect("首次发布");
        hub.publish_local_manifest(entries("b.txt".to_owned()), paths, 0);
        let seq2 = hub
            .outbound()
            .map(|announce| announce.origin_seq)
            .expect("二次发布");
        assert_eq!((seq1, seq2), (1, 2), "同机连续复制代次必须递增");
        let _ = std::fs::remove_file(std::env::temp_dir().join("xcontrol-seq-test.txt"));

        // 接收端语义对拍：seq1 应用、seq2 覆盖（不再 Duplicate）
        let mut rx = xcontrol_core::file_ref::FileRefRx::new(
            xcontrol_core::file_ref::FileRefRxConfig::default(),
        );
        let announce1 = hub
            .outbound()
            .map(|announce| {
                let mut clone = announce.clone();
                clone.origin_seq = seq1;
                clone
            })
            .expect("清单");
        assert!(matches!(
            rx.on_announce(announce1),
            xcontrol_core::file_ref::FileRefVerdict::Applied { .. }
        ));
    }

    /// 最后复制者赢（用户语义）：新 pending 槽覆盖时作废旧拉取意图
    ///（队列/待发请求）——前面的复制不一定是想做远程粘贴的。
    #[test]
    fn newer_pending_discards_stale_pull_intents() {
        let mut hub = FileHub::default();
        hub.set_session_minor(FILE_MIN_MINOR);
        let slot_for = |seq: u32, transfer_id: u32| xcontrol_core::file_ref::PendingSlot {
            transfer_id,
            origin_id: [1; 16],
            origin_seq: seq,
            entries: vec![xcontrol_proto::FileEntry {
                name: format!("f-{seq}.bin"),
                size: 10,
                mtime_ms: 0,
                kind: xcontrol_proto::FileEntryKind::File,
                children: 0,
            }],
            total_bytes: 10,
            copied_at_ms: 0,
            fingerprint: [0; 16],
        };
        hub.set_pending(slot_for(1, 7));
        hub.request_pull(7, 0);
        hub.extend_pull_queue(vec![(7, 0)]);
        assert!(hub.pull_request.is_some() && !hub.pull_queue.is_empty());

        // 第二次复制到达（同源换代）：旧意图全部作废
        hub.set_pending(slot_for(2, 8));
        assert!(hub.pull_request.is_none(), "旧待发请求作废");
        assert!(hub.pull_queue.is_empty(), "旧队列作废");
        assert_eq!(
            hub.pending().map(|slot| slot.transfer_id),
            Some(8),
            "待接收 = 最后一次复制"
        );
    }
}
