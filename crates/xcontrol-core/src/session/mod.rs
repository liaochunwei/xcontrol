//! 会话状态机（docs/02 §4.5 心跳/§5 版本协商/§3.3 会话标识，docs/03 §3 修饰键不变量）。
//!
//! # 状态模型
//!
//! ```text
//! Idle ──HandshakeReady──► Handshaking ──Hello/HelloBack(协商成功)──► Running{paused}
//!                             │                                          │
//!                             ├─ Hello(major 不等) ─► Disconnected(VersionIncompatible)
//!                             └─ Error(对端) ───────► Disconnected(PeerError)
//! Running ──9s 无帧/Local(Quit)/协议违规──► Disconnected(reason)
//! ```
//!
//! - **转移表集中在 [`Session::transition_table`] 单函数**（纯、无 payload 依赖，
//!   测试对 角色×状态×暂停×事件 做全组合枚举）；`step` 只负责按表执行 payload。
//! - 心跳：进入 Running 时计时基准归零；任何收帧刷新活性（含未知 kind/被拒绝帧）；
//!   Timer 先判死（`dead_after_ms`，默认 9s）再按 `ping_interval_ms`（默认 3s）发
//!   `Ping`；周期 1s 的 `ModifierSync` 快照**单向**（[`ControlDir`]，docs/03 §3
//!   「快照由控制方发给被控方」）：仅本机控制对端（`LocalControlsPeer`）时外发，
//!   仅对端控制本机（`PeerControlsLocal`，即收到过 `EnterScreen`）时应用对齐——
//!   其余方向忽略（宽容处理，不违规断开）。时钟经 [`Clock`] 注入，
//!   测试用 [`TestClock`](crate::clock::TestClock)。
//! - 版本协商：复用 proto [`negotiate`]；major 不等 → 发
//!   `Error{UnsupportedVersion}` 后断开（docs/02 §5.2）。
//! - 会话标识：`HandshakeReady` 携带 Noise 握手摘要，[`derive_session_id`]
//!   计算 `BLAKE3(hs_hash)[0..16]`（docs/02 §3.3），断开后保留供日志/审计。
//! - 与 net 边界：net 管 Noise 传输与字节流；core 管握手成功后的会话语义
//!   （本模块只见已解密的 [`SessionEvent`]，产出 [`SessionAction`] 交执行层）。
//!
//! # 语义裁定（docs 未逐字定义处，本模块钉死并测试）
//!
//! - [`LocalCmd::EdgeCrossing`]（本侧光标穿越边缘，宿主侧检测后上报）：
//!   先 `ReleaseAll`（释放本机按键防卡键，docs/03 §5），再发
//!   `LeaveScreen{mods}` + `EnterScreen{target, edge, ratio, mods}`；同时置
//!   [`ControlDir::LocalControlsPeer`]（本机成为控制方）。
//! - 收到 `EnterScreen`：无条件快照对齐（受控开始语义）+ 置
//!   [`ControlDir::PeerControlsLocal`]；收到 `LeaveScreen`：释放全部已注入按键
//!   （`ReleaseAll`）+ 控制方向复位为 [`ControlDir::None`]。
//! - 收到 `CtrlMsg::Pause`：置暂停 + 释放已注入按键；Paused 期间收输入帧 =
//!   [`StateError::PausedReject`]（拒该帧、连接保持）；控制帧/心跳照常处理。
//! - `CtrlMsg::SetOptions` 的 0 值字段 = 「字段缺失」，保持现值（对端不可用
//!   0 关闭心跳——否则 0ms 判死会立即断连）。
//! - `SwitchRequest` 回 `ReleaseAll` + `SwitchAck{ok=true}`（M1 无能力否决逻辑，
//!   FR-2.5；能力校验随 Caps 位在后续里程碑补充。M4-hotkeys 补 ReleaseAll：
//!   热键切换路径没有 EdgeCrossing 前置的 LeaveScreen 兜底，受控切换前先清
//!   本机已注入按键防叠加卡键，PRD 要求 6）。
//! - `LocalCmd::ReleaseControl`（FR-2.5 Home，M4-hotkeys）：仅
//!   `LocalControlsPeer` 时生效——`ReleaseAll` + `LeaveScreen{mods}` + 控制方向
//!   复位；无受控为无操作。`LocalCmd::ForwardInput`（主控捕获转发）：Running
//!   未暂停才接受（Paused 下对端拒收输入帧）；control_dir 门控由调用方承担。
//! - **布局协商与 ScreenId 全局语义**（M5，docs/02 §4.2/§4.3 修订）：
//!   [`LocalCmd::PublishLayout`]（仅 Host、Running）按会话 minor 门控下发
//!   `CtrlMsg::Layout{screens}`（`ScreenInfo.owner` 属 1.1 wire 形态——协商
//!   minor < 1 不发，1.0 对端按旧结构解码会违规断开，docs/02 §5.3）；对端收
//!   `Layout` → 缓存 [`ScreenLayout`] + `Notice::LayoutReceived`。跨机 id 映射：
//!   [`Session::map_peer_screen`] 由执行层按「owner == 本机条目序 → 本机屏」
//!   注入（docs/02 §4.2 从机映射表）；`EnterScreen.target` / `MouseMoveAbs.screen`
//!   在产出注入/warp 动作前先查映射，未映射回退直通（1.0 语义兼容）。
//! - **切换闭环**（FR-2.5，docs/03 §5 热键闭环）：Host 收 `SwitchAck{ok=true}`
//!   → 立即执行 EdgeCrossing 同型接管（`ReleaseAll` + `LeaveScreen{mods}` +
//!   `EnterScreen{target, edge, ratio}`）：进入边从布局图推导
//!   （[`crate::layout::entry_edge_into`]，无邻边回退 target 左缘 = Next 语义），
//!   ratio 取 [`crate::layout::SWITCH_ENTRY_RATIO`]（0.5 居中）。被控中
//!   （`PeerControlsLocal`）不接管（切换门控的镜像防御）。**切入后的回切触发边
//!   = 进入边**（受控屏面向主控的边，11-24 更正）——与边缘路径同一定义
//!   （`ControllingContext.outer_edge`），任何新增接管路径都必须产出相同的
//!   `outer_edge`。
//! - **双向边缘回切**（11-21 两机联调反馈 5，docs/03 §5）：受控屏光标位置由
//!   被控方经 `MouseMoveAbs`（kind 0x04 反向语义，docs/02 §4.2 修订）回报；
//!   控制方（`LocalControlsPeer`）收到回报**消化为判定输入而非注入**（注入会
//!   破坏受控锚定光标）。判定全在本状态机：受控屏**面向主控的边**（= 主控
//!   切出边的对侧，11-22 语义改判）极值回报（对端容差带收敛契约：边缘驻留
//!   回报恰 0.0/1.0）**且**上次回报以来仍转发过同方向 `MouseMoveRel`（同向
//!   武装）→ 触发回切 = ReleaseControl 同型释放（`ReleaseAll` +
//!   `LeaveScreen{mods}`）+ 环绕落点 warp（主控面向受控屏的那条边内侧内缩
//!   [`EDGE_RETURN_INSET`]，ratio 保持）。**回切免疫窗按时间计**
//!   （[`RETURN_IMMUNITY_MS`]，接管后 800ms；11-24 起与回报频率解耦——原按
//!   回报条数计，节拍一变窗口跟着变）。**角落排除**（11-22 第三轮；11-24 改为
//!   角落区）：正交轴回报落在角落带（[`crate::layout::in_corner_band`]）不触发
//!   ——角落留给系统热区（KDE 触发角专用），与
//!   [`crate::layout::edge_crossing`] 的切入侧排除共用同一比例。**按键门控**
//!   （11-22 第三轮）：任意鼠标键按下（[`LocalCmd::MouseButtons`] 位图直通）
//!   不触发——拖拽中不切换；热键回切不经此判定面。本轮范围裁定：**单跳**
//!   （受控屏面向主控边 → 主控）；多屏链回邻屏移交后续里程碑（当前部署 2 屏）。
//!   **回切行程补偿**（11-24，R8）：受控屏回报的取值可到端点之外（docs/02 §4.2
//!   「反向回报取值范围扩展」）——被控光标顶边期间被屏幕边界截掉的位移；触发
//!   回切时这段行程经 [`Notice::EdgeReturnedToHost`] 的 `overflow` 字段随通知带出
//!   （[`beyond_edge`]），序列里的落点 warp 不含补偿，加到落点上由执行层完成
//!   （主控侧另补在途/丢弃的两段位移，docs/03 §5 回切第 3 条）。
//! - **Home 的落点**（[`LocalCmd::ReleaseControl`]）：core 产出主屏内侧落点
//!   warp；macOS 主控在 app 层以切入锚点替换此落点（11-24，docs/03 §4.6）。
//! - 任何进入 `Disconnected` 的转移统一产出 `ReleaseAll` + 断开通知：断开即
//!   控制关系终结，已注入按键必须释放（docs/03 §3 防卡键不变量的断开分支）。

use xcontrol_proto::input::{InputEvent, Mods, ScreenEdge, ScreenId};
use xcontrol_proto::{Caps, CtrlMsg, ErrCode, Options, ProtoVer, negotiate};

use crate::clock::Clock;
use crate::layout::ScreenLayout;
use crate::mods::ModifierTracker;

/// ModifierSync 周期：1s（docs/03 §3「心跳内周期性（1s）校验状态一致」）。
pub const MODIFIER_SYNC_INTERVAL_MS: u64 = 1000;

/// `Layout` 下发所需的会话 minor（docs/02 §4.3 修订 2026-11-19：`ScreenInfo.owner`
/// 属 1.1 wire 形态）。**特性级版本门控常量，不得用 [`xcontrol_proto::PROTO_MINOR`]**
/// ——后者随文件域（1.2）提升，会误停 1.1 对端的布局下发（11-26-file-ref-announce
/// 实装时自查发现并修正）。
pub const LAYOUT_MIN_MINOR: u8 = 1;

/// 会话角色（docs/01：Host = 主控，Client = 从机；决定 Hello 方向）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// 主控：握手完成后先发 `Hello`，等待 `HelloBack`。
    Host,
    /// 从机：等待 `Hello`，回 `HelloBack`。
    Client,
}

/// 控制方向（docs/03 §3：修饰键快照**由控制方发给被控方**——单向语义，
/// 防止无人在控时周期快照在对端制造幻按键注入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ControlDir {
    /// 无人在控（常态）：不外发周期快照，收到 `ModifierSync` 宽容忽略。
    #[default]
    None,
    /// 本机控制对端（本机侧 `EdgeCrossing` 切出）：周期 1s 外发本地快照。
    LocalControlsPeer,
    /// 对端控制本机（收到 `EnterScreen`）：周期快照应用对齐。
    PeerControlsLocal,
}

/// 本端身份（`Hello`/`HelloBack` 载荷来源；来自配置/平台枚举，由上层填充）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// 显示名（`Hello.name` / `HelloBack.name`）。
    pub name: String,
    /// 本机屏幕显示名（仅 `Hello.screen_name`）。
    pub screen_name: String,
    /// 实例 UUID（16B；发现层通告的同一 id）。
    pub instance_id: [u8; 16],
    /// 能力掩码。
    pub caps: Caps,
    /// PSK 派生盐（16B，docs/02 §3.1；公开值，非机密）。
    pub salt: [u8; 16],
}

/// 断开原因（`Disconnected` 子态的载荷；日志与重连策略的输入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    /// 9s（`dead_after_ms`）无任何帧判死（docs/02 §4.5）。
    Timeout,
    /// 版本协商 major 不等（docs/02 §5.2）。
    VersionIncompatible,
    /// 帧解码/非法转移等协议违规（docs/02 §7 code 0x04）。
    ProtocolViolation,
    /// 对端发来 `Error` 帧后断开。
    PeerError {
        /// 对端给出的错误码（docs/02 §7）。
        code: ErrCode,
        /// 对端给出的人类可读说明。
        msg: String,
    },
    /// 本地主动退出。
    LocalQuit,
}

/// 会话状态（`Running` 的 `paused` 为共享暂停子态，FR-2.8）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// 初始态（Noise 握手未完成）。
    Idle,
    /// 握手摘要已就绪、等待版本协商帧。
    Handshaking,
    /// 会话运行中；`paused` = 共享暂停。
    Running {
        /// 是否共享暂停。
        paused: bool,
    },
    /// 已断开（终态；任何事件被拒绝）。
    Disconnected(DisconnectReason),
}

/// 本地命令（`SessionEvent::Local`）。
#[derive(Debug, Clone, PartialEq)]
pub enum LocalCmd {
    /// 本地共享暂停（FR-2.8；通知对端 + 释放本机已注入按键）。
    Pause,
    /// 本地共享恢复。
    Resume,
    /// 热键/托盘切换控制权（FR-2.5；发 `SwitchRequest`）。
    Switch {
        /// 目标屏幕。
        target: ScreenId,
    },
    /// 本地退出。
    Quit,
    /// 本侧光标穿越屏幕边缘（宿主侧经
    /// [`edge_crossing`](crate::layout::edge_crossing) 检测后上报）。
    EdgeCrossing {
        /// 目标屏幕。
        target: ScreenId,
        /// 命中边缘。
        edge: ScreenEdge,
        /// 命中点沿边归一化比例。
        ratio: f32,
    },
    /// 本地修饰键快照更新（捕获侧 [`ModifierTracker`] 的输出直通）。
    LocalMods(Mods),
    /// 本地鼠标按键状态更新（11-22 第三轮按键门控，docs/03 §5）：任意鼠标键
    /// 按下 = true、全部释放 = false（跟踪面 = 主控捕获流 MouseDown/Up 位图，
    /// 受控与未受控都过捕获回调——同一位图）。消费面：被控回切门控
    /// （[`Session`] `edge_return_actions` 判定前过滤——回报照常消化）；主控
    /// 切入门控在 app 层（drive_session 丢弃 EdgeCrossing 上报，不经状态机）。
    /// 全状态可接受（Idle/Handshaking/Running/Paused 跟踪照常——恢复后状态
    /// 正确）。
    MouseButtons {
        /// 任意鼠标键按下。
        any_down: bool,
    },
    /// 回主控（FR-2.5 热键「Home」；主控侧自切）：释放当前受控的从机——
    /// 仅 `ControlDir::LocalControlsPeer` 时生效（`ReleaseAll` + `LeaveScreen{mods}`
    /// + 控制方向复位）；无受控时为无操作（调用方记日志）。
    ReleaseControl,
    /// 主控捕获事件转发（FR-2.x 主控链路，M4 接线）：捕获层过滤热键后的
    /// 未命中事件经会话状态机出站（seq 计数/暂停判定统一在此收口）。
    /// 调用方门控：仅 Running 且未共享暂停（Paused 下出站输入帧会被对端拒绝）。
    ForwardInput(InputEvent),
    /// 受控屏光标位置回报（双向边缘回切，11-21 反馈 5；docs/02 §4.2 kind 0x04
    /// 反向语义）：被控方把受控屏光标归一化位置（容差带收敛端点值契约；光标
    /// 被推出屏边时为**端点之外**的值，幅值 = 顶边行程——docs/02 §4.2「反向回报
    /// 取值范围扩展」，11-24）回报控制方——判定/回切决策全在对端状态机。内部
    /// 门控：仅 `PeerControlsLocal` 且受控目标已知时出站 `MouseMoveAbs{screen:
    /// 目标}`，其余无操作；非有限坐标防御丢弃。
    ReportControlledCursor {
        /// 受控屏光标归一化 X（对端受控屏空间 0..1）。
        x: f32,
        /// 受控屏光标归一化 Y。
        y: f32,
    },
    /// 主控下发当前布局（FR-1.3 协商，M5；`Session::set_layout` 预装后由执行层
    /// 在握手完成/布局配置变更时触发）：出站 `CtrlMsg::Layout{screens}`。
    /// 内部门控：仅 Host、布局非空、协商 minor ≥ [`LAYOUT_MIN_MINOR`]（1.1，
    /// `ScreenInfo.owner` 属 1.1 wire 形态，docs/02 §4.3 修订记录/§5.3 版本门控）
    /// ——不满足时无动作。
    PublishLayout,
}

/// 帧载荷（已按 kind 大类解码；[`crate::route::Dispatcher`] 的产出）。
#[derive(Debug, Clone, PartialEq)]
pub enum FramePayload {
    /// 输入事件（docs/02 §4.2）。
    Input(InputEvent),
    /// 控制消息（docs/02 §4.3）。
    Ctrl(CtrlMsg),
    /// 剪贴板通道 kind 出现在输入/控制连接（错误通道 → 非法转移拒绝）。
    Clip {
        /// 帧 kind。
        kind: u8,
    },
    /// 未知 kind（前向兼容：按 len 跳过，仅计活性，docs/02 §4.1）。
    Unknown {
        /// 帧 kind。
        kind: u8,
    },
}

/// 会话事件（`step` 的输入；net 层解密后构造）。
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    /// Noise 握手完成，携带握手摘要（docs/02 §3.3 的 hs_hash）。
    HandshakeReady {
        /// 握手摘要（32B）。
        hs_hash: [u8; 32],
    },
    /// 收到一帧（已解码分类）。
    Frame(FramePayload),
    /// 定时器滴答（心跳判定内部读 [`Clock`]）。
    Timer,
    /// 本地命令。
    Local(LocalCmd),
}

/// 状态机错误（`step` 拒绝事件的全部形态）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StateError {
    /// Paused 子态拒绝输入帧（拒该帧、连接保持；控制帧不受影响）。
    #[error("Paused 状态拒绝输入帧（kind 0x{kind:02X}）")]
    PausedReject {
        /// 被拒帧的 kind。
        kind: u8,
    },
    /// 当前状态不接受该事件（协议违规，调用方断开）。
    #[error("状态 {state} 不接受事件 {event}")]
    UnexpectedEvent {
        /// 当前状态标签。
        state: &'static str,
        /// 事件标签。
        event: &'static str,
    },
    /// 会话已断开（终态，任何事件被拒绝）。
    #[error("会话已断开")]
    AlreadyDisconnected,
}

/// 出站消息（core 产出的待编码帧载荷；net 层负责密封与加密）。
#[derive(Debug, Clone, PartialEq)]
pub enum Outbound {
    /// 控制消息。
    Ctrl(CtrlMsg),
    /// 输入事件。
    Input(InputEvent),
}

impl Outbound {
    /// 帧 kind（docs/02 §4.2/§4.3 表）。
    #[must_use]
    pub const fn kind(&self) -> u8 {
        match self {
            Self::Ctrl(msg) => msg.kind(),
            Self::Input(event) => event.kind(),
        }
    }

    /// 编码完整帧（帧头 + payload）追加到 `out`。
    ///
    /// # Errors
    /// proto 编码约束违规（如 `Text` 超长）。
    pub fn encode_frame_into(
        &self,
        seq: u32,
        out: &mut Vec<u8>,
    ) -> Result<(), xcontrol_proto::ProtoError> {
        match self {
            Self::Ctrl(msg) => xcontrol_proto::Message::encode_frame_into(msg, seq, out),
            Self::Input(event) => xcontrol_proto::Message::encode_frame_into(event, seq, out),
        }
    }
}

/// 会话通知（状态迁移的对外可见事件；UI/日志/重连策略消费）。
///
/// 只派生 `PartialEq`：[`Notice::EdgeReturnedToHost`] 的回切行程是浮点字段
/// （11-24），浮点不满足 `Eq`；全仓没有以 `Notice` 作集合键或要求 `Eq` 的用法。
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    /// 版本协商完成（含会话 id 与协商 minor）。
    HandshakeComplete {
        /// 会话标识（`BLAKE3(hs_hash)[0..16]`）。
        session_id: [u8; 16],
        /// 会话 minor（双方 min）。
        minor: u8,
    },
    /// 会话断开。
    Disconnected(DisconnectReason),
    /// 本机进入受控态（收到 `EnterScreen`）。
    EnteredControl {
        /// 本机屏幕 id（`EnterScreen.target`，对端布局中指向本机的目标屏）。
        target: ScreenId,
    },
    /// 本机退出受控态（收到 `LeaveScreen`）。
    LeftControl,
    /// 控制方经受控屏外侧边缘滑出回切主控（双向边缘回切触发，11-21 反馈 5；
    /// docs/03 §5）——对端 `LeaveScreen` 已随行发出，环绕落点 warp 已产出。
    EdgeReturnedToHost {
        /// 被释放的受控屏（全局 id）。
        target: ScreenId,
        /// 回切行程补偿的**回报段**（11-24，R8；docs/02 §4.2「反向回报取值范围
        /// 扩展到端点之外」、docs/03 §5 回切第 3 条）：触发回切的那条回报里端点
        /// 之外的行程 `(dx, dy)`——光标顶在受控屏边期间被屏幕边界截掉的位移，
        /// 单位 = 本机转发的 `MouseMoveRel` delta 单位（主控的点），符号 = 推出
        /// 方向（右/下为正，与本机屏幕坐标轴同向）。无越界、或被控端不度量行程
        /// （macOS / X11）时为 `(0.0, 0.0)`。序列里的落点 warp **不含**这段补偿
        /// ——执行层把它（连同主控侧另补的在途位移）加到落点上。
        overflow: (f32, f32),
    },
    /// 对端请求切换到本机（FR-2.5）。
    SwitchRequested {
        /// 发起方屏幕。
        target: ScreenId,
    },
    /// 切换请求的结果（对端 `SwitchAck`）。
    SwitchResult {
        /// 确认方屏幕。
        target: ScreenId,
        /// 是否可受控。
        ok: bool,
    },
    /// 收到 `CtrlMsg::Layout`（M5 布局协商）：布局已缓存为 [`ScreenLayout`]。
    /// 执行层据此构建 ScreenId → 本机屏映射表（[`Session::map_peer_screen`]，
    /// docs/02 §4.2「ScreenId 跨机语义」）。
    LayoutReceived {
        /// 布局条目数。
        screens: usize,
    },
}

/// 会话动作（`step` 的产出；执行层按序应用到 sink / 出站发送 / 通知）。
#[derive(Debug, Clone, PartialEq)]
pub enum SessionAction {
    /// 发送出站帧（`seq` 由会话内单调计数器分配）。
    Send {
        /// 帧序号（诊断/延迟统计）。
        seq: u32,
        /// 出站消息。
        msg: Outbound,
    },
    /// 注入一条输入事件（合成修饰键事件也走此通道）。
    InjectInput(InputEvent),
    /// 指针 warp 到目标屏幕归一化坐标（`EnterScreen` 到达边位置）。
    WarpPointer {
        /// 目标屏幕。
        screen: ScreenId,
        /// 归一化 X。
        x: f32,
        /// 归一化 Y。
        y: f32,
    },
    /// 释放全部已注入按键/按钮（切出/暂停防卡键）。
    ReleaseAll,
    /// 会话通知。
    Notice(Notice),
}

/// 会话标识派生：`BLAKE3(hs_hash)[0..16]`（docs/02 §3.3）。
///
/// `hs_hash` 为 Noise 握手完成后的通道绑定摘要（net 层提供）。
#[must_use]
pub fn derive_session_id(hs_hash: &[u8; 32]) -> [u8; 16] {
    let digest = blake3::hash(hs_hash);
    let bytes = digest.as_bytes();
    let mut id = [0u8; 16];
    id.copy_from_slice(&bytes[..16]);
    id
}

mod edge_return;
mod transition;

pub use edge_return::EDGE_RETURN_INSET;
use edge_return::{
    at_outer_extreme, beyond_edge, edge_point, is_outward, opposite_edge,
    orthogonal_in_corner_band, sanitize_ratio,
};
use transition::{CtrlKind, EventKind, FrameClass, LocalKind, Outcome, Reject, StateTag};

/// 受控屏上下文（控制方视角；双向边缘回切判定输入，11-21 反馈 5）。
///
/// 随 `EdgeCrossing` / `SwitchAck` 接管建立（边缘/热键两条路径都汇于此），随
/// 释放（回切/Home/断开/对端 LeaveScreen）清除。`outer_edge` = **受控屏面向
/// 主控的边**：
/// - 边缘路径 = 主控滑出边的对侧（`opposite_edge(切出边)`）；
/// - 热键/托盘路径 = 进入边本身（`entry_edge_into` 返回的已是受控屏的进入边，
///   11-24 更正：原再取一次对侧，得到的是远离主控的边——热键切入后推回面向
///   主控的边无效、推远离主控的边反而回切的根因）。
///
/// 几何语义（11-22 用户实测改判）：回切走空间连续穿行——主控左缘滑出（向左
/// 移动）进入受控屏后，用户在其**右缘**（面向主控侧）向右滑出即穿回主控，与
/// "来时方向相反、同一条边界穿越"的桌面连续直觉一致；原"外侧边绕回"模型
/// （滑出远离主控的边）与直觉相悖，废弃。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ControllingContext {
    /// 受控屏（全局 id，`EdgeCrossing.target` / `SwitchAck.target`）。
    target: ScreenId,
    /// 受控屏面向主控的边（极值判定与环绕落点共用）。
    outer_edge: ScreenEdge,
    /// 接管时刻（会话时钟毫秒；回切免疫窗的计时起点，11-24 按时间计）。
    taken_over_ms: u64,
}

/// 回切免疫窗（按时间：接管后 800ms；11-24 起与回报频率解耦——原为 16 条
/// 回报 × 50ms 采样的等价换算，节拍一变窗口跟着变）：接管后窗内的受控屏回报
/// 不触发回切——**死区减半历程下的慢速切入回弹修复**（11-22 用户实测；第三轮
/// 1%→0.5% 后切入惯性行程更短，本窗是防"切入即回切"的主防线）：切入惯性
/// 只需 1% 行程（2-3 帧 delta）即达极值，慢速切入的持续同向动量直接触发
/// "切入即回切"。免疫窗内动量自然消散；刻意回切在稳定期后推缘即可（手感
/// 代价 = 切入后短暂稳定期，与切换防抖 150ms 的放大版同语义）。
///
/// 判定用回报**到达时刻**（[`Session::step`] 读时钟）与 `taken_over_ms` 之差
/// （饱和）：差值 < 本常量 = 窗内，≥ 本常量 = 窗外可触发。
const RETURN_IMMUNITY_MS: u64 = 800;

/// XCP 会话状态机（角色感知；零 I/O，时钟注入，全部产出 [`SessionAction`]）。
pub struct Session<C: Clock> {
    role: Role,
    identity: Identity,
    clock: C,
    options: Options,
    state: SessionState,
    session_id: Option<[u8; 16]>,
    negotiated: Option<ProtoVer>,
    peer_name: Option<String>,
    peer_instance_id: Option<[u8; 16]>,
    peer_caps: Option<Caps>,
    last_frame_ms: Option<u64>,
    last_ping_ms: Option<u64>,
    last_modsync_ms: Option<u64>,
    /// 本地物理修饰键快照（出站 LeaveScreen/EnterScreen/ModifierSync 载荷）。
    local_mods: ModifierTracker,
    /// 本地任意鼠标键按下（11-22 第三轮按键门控：拖拽中不切入/不回切，
    /// docs/03 §5）。跟踪面 = `LocalCmd::MouseButtons`（主控捕获流位图直通，
    /// 受控/未受控/暂停全态更新）。
    local_mouse_down: bool,
    /// 已注入修饰键基准（入站对齐防卡键）。
    injected_mods: ModifierTracker,
    /// 控制方向（周期 ModifierSync 单向收发的依据，docs/03 §3）。
    control_dir: ControlDir,
    /// 受控屏上下文（本机为控制方时；双向边缘回切判定，见 [`ControllingContext`]）。
    controlling: Option<ControllingContext>,
    /// 受控目标屏（本机被控时 `EnterScreen.target` 全局 id；受控光标回报的出站
    /// 屏 id 来源，docs/02 §4.2 kind 0x04 反向语义）。随控制关系建立/清除。
    controlled_target: Option<ScreenId>,
    /// 同向武装：上次回报以来仍转发过受控屏滑出方向的 `MouseMoveRel`
    /// （「仍有同方向移动事件」判定输入；随每条受控屏回报复位）。
    return_armed: bool,
    layout: ScreenLayout,
    /// ScreenId 全局 → 本机屏映射表（docs/02 §4.2「ScreenId 跨机语义」；执行层
    /// 收 Layout 后按 `owner == 本机` 条目序注入，[`Session::map_peer_screen`]）。
    /// 查不到的 id 回退直通（1.0 语义兼容）。
    screen_map: Vec<(ScreenId, ScreenId)>,
    next_seq: u32,
}

impl<C: Clock> std::fmt::Debug for Session<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 手写 Debug：clock 实现不进日志。
        f.debug_struct("Session")
            .field("role", &self.role)
            .field("state", &self.state)
            .field("session_id", &self.session_id)
            .field("negotiated", &self.negotiated)
            .field("options", &self.options)
            .field("next_seq", &self.next_seq)
            .finish_non_exhaustive()
    }
}

impl<C: Clock> Session<C> {
    /// 构造 Idle 会话（`options` 一般取 [`Options::defaults()`]，对端
    /// `SetOptions` 到达后覆盖）。
    #[must_use]
    pub fn new(role: Role, identity: Identity, clock: C, options: Options) -> Self {
        Self {
            role,
            identity,
            clock,
            options,
            state: SessionState::Idle,
            session_id: None,
            negotiated: None,
            peer_name: None,
            peer_instance_id: None,
            peer_caps: None,
            last_frame_ms: None,
            last_ping_ms: None,
            last_modsync_ms: None,
            local_mods: ModifierTracker::new(),
            local_mouse_down: false,
            injected_mods: ModifierTracker::new(),
            control_dir: ControlDir::None,
            controlling: None,
            controlled_target: None,
            return_armed: false,
            layout: ScreenLayout::empty(),
            screen_map: Vec::new(),
            next_seq: 0,
        }
    }

    // —— 只读访问器 ——

    /// 角色。
    #[must_use]
    pub const fn role(&self) -> Role {
        self.role
    }

    /// 当前状态。
    #[must_use]
    pub const fn state(&self) -> &SessionState {
        &self.state
    }

    /// 会话标识（`HandshakeReady` 后为 `Some`；断开保留）。
    #[must_use]
    pub const fn session_id(&self) -> Option<[u8; 16]> {
        self.session_id
    }

    /// 协商结果（major 同、minor 取 min；docs/02 §5.2）。
    #[must_use]
    pub const fn negotiated(&self) -> Option<ProtoVer> {
        self.negotiated
    }

    /// 是否处于暂停子态（非 Running 恒 false）。
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        match self.state {
            SessionState::Running { paused } => paused,
            _ => false,
        }
    }

    /// 当前连接参数（`SetOptions` 更新后可见）。
    #[must_use]
    pub const fn options(&self) -> Options {
        self.options
    }

    /// 屏幕布局缓存（`CtrlMsg::Layout` / [`Session::set_layout`] 更新）。
    #[must_use]
    pub const fn layout(&self) -> &ScreenLayout {
        &self.layout
    }

    /// 主控侧直接安装布局（Host 上线时本地配置优先，后续仍可被对端 `Layout` 覆盖）。
    pub fn set_layout(&mut self, layout: ScreenLayout) {
        self.layout = layout;
    }

    /// 注入 ScreenId 全局 → 本机屏映射条目（docs/02 §4.2「ScreenId 跨机语义」）。
    ///
    /// 执行层收到 [`Notice::LayoutReceived`] 后按「`owner == 本机 instance_id`
    /// 条目序 → 本机显示枚举序」逐条调用；同 id 重复注入以最新为准（布局更新
    /// 重灌）。`EnterScreen.target` / `MouseMoveAbs.screen` 在产出注入/warp 动作
    /// 前查表换算，未命中回退直通。
    pub fn map_peer_screen(&mut self, peer: ScreenId, local: ScreenId) {
        match self.screen_map.iter_mut().find(|(id, _)| *id == peer) {
            Some(entry) => entry.1 = local,
            None => self.screen_map.push((peer, local)),
        }
    }

    /// 清空 ScreenId 全局 → 本机屏映射表（布局更新重灌前置——映射表语义是
    /// 「本次 `Layout` 的全量换算」，重装必须替换而非合并，否则已从布局摘除的
    /// 旧 id 残留旧映射，越界帧被错误换算；docs/02 §4.2「从机映射表」）。
    pub fn clear_screen_map(&mut self) {
        self.screen_map.clear();
    }

    /// ScreenId 全局 → 本机屏映射表（诊断/测试；条目序即注入序）。
    #[must_use]
    pub fn screen_map(&self) -> &[(ScreenId, ScreenId)] {
        &self.screen_map
    }

    /// 映射解析（未命中回退原值——1.0 无 Layout 会话与本机屏 id 直通）。
    fn resolve_local(&self, peer: ScreenId) -> ScreenId {
        self.screen_map
            .iter()
            .find(|(id, _)| *id == peer)
            .map_or(peer, |&(_, local)| local)
    }

    /// 本地修饰键快照（出站快照载荷来源）。
    #[must_use]
    pub const fn local_mods(&self) -> Mods {
        self.local_mods.pressed()
    }

    /// 已注入修饰键基准（入站对齐结果）。
    #[must_use]
    pub const fn injected_mods(&self) -> Mods {
        self.injected_mods.pressed()
    }

    /// 控制方向（决定周期 ModifierSync 的收发；见 [`ControlDir`]）。
    #[must_use]
    pub const fn control_dir(&self) -> ControlDir {
        self.control_dir
    }

    /// 受控目标屏（本机被控时为 `Some`，`EnterScreen.target` 全局 id）。
    /// 执行层据此把本机屏换算回全局 id 采样回报（双向边缘回切，docs/03 §5）。
    #[must_use]
    pub const fn controlled_target(&self) -> Option<ScreenId> {
        self.controlled_target
    }

    /// 对端显示名（协商成功后为 `Some`）。
    #[must_use]
    pub fn peer_name(&self) -> Option<&str> {
        self.peer_name.as_deref()
    }

    /// 对端实例 id（协商成功后为 `Some`）。
    #[must_use]
    pub const fn peer_instance_id(&self) -> Option<[u8; 16]> {
        self.peer_instance_id
    }

    /// 对端能力掩码（协商成功后为 `Some`）。
    #[must_use]
    pub const fn peer_caps(&self) -> Option<Caps> {
        self.peer_caps
    }

    // —— 事件入口 ——

    /// 处理一个会话事件：先按转移表判定，合法则执行 payload 并产出动作。
    ///
    /// # Errors
    /// [`StateError::PausedReject`]（拒帧不断连）/
    /// [`StateError::UnexpectedEvent`]（协议违规，调用方断开并可用
    /// [`Session::violation_actions`] 生成断开序列）/ [`StateError::AlreadyDisconnected`]。
    pub fn step(&mut self, event: SessionEvent) -> Result<Vec<SessionAction>, StateError> {
        let now = self.clock.now_ms();
        let kind = event.classify();
        // 活性：任何收到的帧都刷新基准（docs/02 §4.5「9s 无任何帧判死」——
        // 含未知 kind 与被 Paused 拒绝的帧；终态不刷新）。
        if matches!(event, SessionEvent::Frame(_)) && self.tag() != StateTag::Disconnected {
            self.last_frame_ms = Some(now);
        }
        let paused = self.is_paused();
        let tag = self.tag();
        match Self::transition_table(self.role, tag, paused, kind) {
            Ok(Outcome::Ignore)
                if !matches!(
                    event,
                    SessionEvent::Local(LocalCmd::LocalMods(_) | LocalCmd::MouseButtons { .. })
                ) =>
            {
                Ok(Vec::new())
            }
            Ok(_outcome) => Ok(self.execute(event, now)),
            Err(Reject::PausedInput) => Err(StateError::PausedReject {
                kind: input_frame_kind(&event),
            }),
            Err(Reject::Disconnected) => Err(StateError::AlreadyDisconnected),
            Err(Reject::Unexpected) => Err(StateError::UnexpectedEvent {
                state: tag.label(paused),
                event: kind.label(),
            }),
        }
    }

    /// 协议违规断开序列（帧解码失败 / 非法转移时由上层调用）：发
    /// `Error{ProtocolViolation}` + 断开 + 通知。已断开则为空。
    pub fn violation_actions(&mut self, reason: &str) -> Vec<SessionAction> {
        if self.tag() == StateTag::Disconnected {
            return Vec::new();
        }
        let mut actions = vec![self.send_ctrl(CtrlMsg::Error {
            code: ErrCode::PROTOCOL_VIOLATION,
            msg: reason.to_string(),
        })];
        actions.extend(self.disconnect_actions(DisconnectReason::ProtocolViolation));
        actions
    }

    // —— 转移表（全部合法转移集中于此，测试全组合枚举） ——

    fn transition_table(
        role: Role,
        tag: StateTag,
        paused: bool,
        kind: EventKind,
    ) -> Result<Outcome, Reject> {
        use CtrlKind as CK;
        use EventKind as EK;
        use FrameClass as FC;
        use LocalKind as LK;
        use Outcome as O;
        use Reject as R;
        use Role as RO;
        use StateTag as ST;
        match (tag, kind) {
            // —— 终态：拒绝一切 ——
            (ST::Disconnected, _) => Err(R::Disconnected),
            // —— Idle：仅握手启动/心跳驱动/退出/修饰键快照 ——
            (ST::Idle, EK::HandshakeReady) => Ok(O::EnterHandshake),
            (ST::Idle, EK::Timer) => Ok(O::Ignore),
            (ST::Idle, EK::Local(LK::Quit)) => Ok(O::Quit),
            (ST::Idle, EK::Local(LK::LocalMods)) => Ok(O::Ignore),
            (ST::Idle, EK::Local(LK::MouseButtons)) => Ok(O::Ignore),
            // —— Handshaking：版本协商 + 宽容的早期控制帧 ——
            (ST::Handshaking, EK::Frame(FC::Ctrl(CK::Hello))) if role == RO::Client => {
                Ok(O::EnterRunning)
            }
            (ST::Handshaking, EK::Frame(FC::Ctrl(CK::HelloBack))) if role == RO::Host => {
                Ok(O::EnterRunning)
            }
            (ST::Handshaking, EK::Frame(FC::Ctrl(CK::Error))) => Ok(O::PeerFatal),
            (ST::Handshaking, EK::Frame(FC::Unknown))
            | (
                ST::Handshaking,
                EK::Frame(FC::Ctrl(CK::Ping | CK::Pong | CK::Layout | CK::SetOptions)),
            ) => Ok(O::Ignore),
            (ST::Handshaking, EK::Timer) => Ok(O::Ignore),
            (ST::Handshaking, EK::Local(LK::Quit)) => Ok(O::Quit),
            (ST::Handshaking, EK::Local(LK::LocalMods)) => Ok(O::Ignore),
            (ST::Handshaking, EK::Local(LK::MouseButtons)) => Ok(O::Ignore),
            // —— Running：Paused 只拒输入帧，控制帧照常 ——
            (ST::Running, EK::Frame(FC::Input)) if paused => Err(R::PausedInput),
            (ST::Running, EK::Frame(FC::Input)) => Ok(O::Passthrough),
            (ST::Running, EK::Frame(FC::Unknown)) => Ok(O::Ignore),
            (ST::Running, EK::Frame(FC::Ctrl(CK::Error))) => Ok(O::PeerFatal),
            (ST::Running, EK::Frame(FC::Ctrl(CK::Ping))) => Ok(O::Ping),
            (ST::Running, EK::Frame(FC::Ctrl(CK::Pong))) => Ok(O::Ignore),
            (ST::Running, EK::Frame(FC::Ctrl(CK::Layout | CK::SetOptions))) => Ok(O::Passthrough),
            (ST::Running, EK::Frame(FC::Ctrl(CK::Pause))) => Ok(O::SetPaused(true)),
            (ST::Running, EK::Frame(FC::Ctrl(CK::Resume))) => Ok(O::SetPaused(false)),
            (ST::Running, EK::Timer) => Ok(O::Heartbeat),
            (ST::Running, EK::Local(LK::Pause)) => Ok(O::SetPaused(true)),
            (ST::Running, EK::Local(LK::Resume)) => Ok(O::SetPaused(false)),
            (ST::Running, EK::Local(LK::Switch)) => Ok(O::Switch),
            (ST::Running, EK::Local(LK::EdgeCrossing)) => Ok(O::EdgeCrossing),
            // 回主控（FR-2.5 Home）：仅 LocalControlsPeer 时产生动作（execute 层判定），
            // 无受控 = 无操作；paused 下调用方门控拦截，表内仍放行（防御性无操作）。
            (ST::Running, EK::Local(LK::ReleaseControl)) => Ok(O::ReleaseControl),
            // 捕获转发：仅未暂停（Paused 下对端拒收输入帧，docs/02 §4.5）；
            // control_dir 门控（仅 LocalControlsPeer 转发）由调用方承担。
            (ST::Running, EK::Local(LK::ForwardInput)) if !paused => Ok(O::ForwardInput),
            // 受控光标位置回报（双向边缘回切，docs/02 §4.2 kind 0x04 反向语义）：
            // Running 内均可（Paused 下对端对回报宽容消化——共享暂停不打断观测
            // 面）；被控方向与目标门控在 execute 层判定（非被控 = 无操作）。
            (ST::Running, EK::Local(LK::ReportControlledCursor)) => Ok(O::Passthrough),
            // 布局下发（M5）：Running 内均可（控制帧，Paused 不拒；角色/门控在
            // execute 层判定——非 Host/空布局/协商 minor < 1 为无操作）。
            (ST::Running, EK::Local(LK::PublishLayout)) => Ok(O::Passthrough),
            (ST::Running, EK::Local(LK::Quit)) => Ok(O::Quit),
            (ST::Running, EK::Local(LK::LocalMods)) => Ok(O::Ignore),
            // 鼠标按键门控状态（11-22 第三轮）：Running 内均可（Paused 照常
            // 跟踪——恢复后状态正确）；纯本地观测更新，无动作产出。
            (ST::Running, EK::Local(LK::MouseButtons)) => Ok(O::Ignore),
            // —— 其余全部非法（含：未握手收帧、重复 HandshakeReady、
            //    Running 中 Hello/HelloBack、Handshaking 中输入帧、Clip 错通道等） ——
            _ => Err(R::Unexpected),
        }
    }

    // —— payload 执行层 ——

    fn execute(&mut self, event: SessionEvent, now: u64) -> Vec<SessionAction> {
        match event {
            SessionEvent::HandshakeReady { hs_hash } => self.execute_handshake_ready(hs_hash, now),
            SessionEvent::Frame(payload) => self.execute_frame(payload, now),
            SessionEvent::Timer => self.execute_timer(now),
            SessionEvent::Local(cmd) => self.execute_local(cmd, now),
        }
    }

    fn execute_handshake_ready(&mut self, hs_hash: [u8; 32], now: u64) -> Vec<SessionAction> {
        self.session_id = Some(derive_session_id(&hs_hash));
        self.state = SessionState::Handshaking;
        self.last_frame_ms = Some(now);
        match self.role {
            Role::Host => vec![self.send_ctrl(CtrlMsg::Hello {
                proto: ProtoVer::CURRENT,
                name: self.identity.name.clone(),
                screen_name: self.identity.screen_name.clone(),
                instance_id: self.identity.instance_id,
                caps: self.identity.caps,
                salt: self.identity.salt,
            })],
            Role::Client => Vec::new(),
        }
    }

    fn execute_frame(&mut self, payload: FramePayload, now: u64) -> Vec<SessionAction> {
        match payload {
            // 未知 kind：仅计活性（已在 step 记录），按 len 跳过（docs/02 §4.1）。
            FramePayload::Unknown { .. } => Vec::new(),
            // 不达：transition 拒绝 Clip；防御性空。
            FramePayload::Clip { .. } => Vec::new(),
            FramePayload::Input(event) => self.execute_input(event, now),
            FramePayload::Ctrl(msg) => self.execute_ctrl(msg, now),
        }
    }

    fn execute_input(&mut self, event: InputEvent, now: u64) -> Vec<SessionAction> {
        match event {
            InputEvent::Key { code, state } => {
                self.injected_mods.apply_key(code, state);
                vec![SessionAction::InjectInput(InputEvent::Key { code, state })]
            }
            InputEvent::MouseMoveAbs { screen, x, y } => {
                // 受控光标位置回报（11-21 反馈 5 双向边缘，docs/02 §4.2 kind 0x04
                // 反向语义）：本机为控制方时，对端把受控屏光标归一化位置以本帧
                // 回报——消化为回切判定输入，**不注入**（注入外来 ABS 会破坏受控
                // 锚定光标）。判定命中 → 回切动作；未命中按回报消化（同向武装随
                // 受控屏回报复位——「仍有同向移动」窗口 = 上一回报以来）；不匹配
                // 屏的回报静默消化（武装不动，非受控屏不参与判定）。
                if self.control_dir == ControlDir::LocalControlsPeer {
                    // 回切免疫窗按时间计（11-24）：判定取回报到达时刻（`now`）
                    // 与接管时刻之差，回报本身不再计数（foreign 屏回报不参与判定）。
                    return match self.edge_return_actions(screen, x, y, now) {
                        Some(actions) => actions,
                        None => {
                            if self.controlling.is_some_and(|ctx| ctx.target == screen) {
                                self.return_armed = false;
                            }
                            Vec::new()
                        }
                    };
                }
                // 控制方向之外：既有 ABS 注入语义不变——ScreenId 全局 → 本机屏
                // 映射（docs/02 §4.2；未命中直通，FR-2.7 绝对坐标的跨机 id 收口
                // ——注入层只看本机屏）。
                let screen = self.resolve_local(screen);
                vec![SessionAction::InjectInput(InputEvent::MouseMoveAbs {
                    screen,
                    x,
                    y,
                })]
            }
            InputEvent::EnterScreen {
                target,
                edge,
                ratio,
                mods,
                preserve_cursor,
            } => {
                // 受控开始：快照对齐无条件保留（docs/03 §3），控制方向置为被控；
                // 受控目标屏记录（受控光标回报的出站屏 id 来源，docs/02 §4.2）。
                self.control_dir = ControlDir::PeerControlsLocal;
                self.controlled_target = Some(target);
                let mut actions = self.align_actions(mods);
                // 光标保持原位（11-23）：热键/托盘切换路径不定位——被控端光标
                // 留在切出时的位置（用户语义）。边缘切换路径（preserve=0）照常
                // 按 edge/ratio 定位到进入点（空间连续穿行必需）。
                if !preserve_cursor {
                    let ratio = sanitize_ratio(ratio);
                    let (x, y) = edge_point(edge, ratio);
                    // warp 目标屏经映射表换算（docs/02 §4.2；未命中直通）。
                    let screen = self.resolve_local(target);
                    actions.push(SessionAction::WarpPointer { screen, x, y });
                }
                actions.push(SessionAction::Notice(Notice::EnteredControl { target }));
                actions
            }
            InputEvent::LeaveScreen { .. } => {
                // 切出：释放全部已注入按键并回本地控制（docs/03 §3）；
                // 控制方向复位（周期快照随控制关系终止）+ 受控目标/回切上下文清除。
                self.injected_mods.clear();
                self.control_dir = ControlDir::None;
                self.controlled_target = None;
                self.controlling = None;
                self.return_armed = false;
                vec![
                    SessionAction::ReleaseAll,
                    SessionAction::Notice(Notice::LeftControl),
                ]
            }
            InputEvent::ModifierSync { mods } => {
                // 单向语义（docs/03 §3）：仅被控方应用周期快照；其余方向宽容忽略
                // （不违规断开）——无人在控时对端的 sync 不得制造幻按键注入。
                if self.control_dir == ControlDir::PeerControlsLocal {
                    self.align_actions(mods)
                } else {
                    Vec::new()
                }
            }
            InputEvent::SwitchRequest { target } => {
                // M4-hotkeys（FR-2.5 PRD 要求 6）：受控切换前先释放本机已注入按键
                // （防"旧会话残留 + 新会话注入"叠加卡键；M1 仅 Ack，释放由
                // LeaveScreen 承接——热键切换路径无 EdgeCrossing 前置，故在此补齐）。
                // M1 无能力否决逻辑，默认可受控即确认。
                self.injected_mods.clear();
                vec![
                    SessionAction::ReleaseAll,
                    self.send_input(InputEvent::SwitchAck { target, ok: true }),
                    SessionAction::Notice(Notice::SwitchRequested { target }),
                ]
            }
            InputEvent::SwitchAck { target, ok } => {
                let mut actions = vec![SessionAction::Notice(Notice::SwitchResult { target, ok })];
                // M5 切换闭环（FR-2.5，docs/03 §5 热键闭环）：Ack 确认可受控 →
                // 主控立即 EdgeCrossing 同型接管（ReleaseAll + LeaveScreen +
                // EnterScreen）；进入边从布局图推导（无邻边回退 target 左缘 =
                // Next 语义），ratio 居中。被控中不接管（切换门控的镜像防御）；
                // 非 Host（理论不可达：SwitchRequest 主控→从机单向）不接管。
                // 热键/托盘切换（11-23 用户语义）：被控端光标保持原位——不进
                // EdgeCrossing（那会走边缘落点定位），改为直接接管 + EnterScreen
                // preserve_cursor=true（被控端跳过 warp）。边缘切换路径不受影响。
                if ok
                    && self.role == Role::Host
                    && self.control_dir != ControlDir::PeerControlsLocal
                {
                    self.control_dir = ControlDir::LocalControlsPeer;
                    // 回切触发边 = 受控屏面向主控的边 = **进入边**（11-24 更正，
                    // docs/03 §5）：`entry_edge_into` 返回的已是受控屏的进入边，
                    // 即 `ControllingContext.outer_edge` 的定义，与边缘路径
                    // （`opposite_edge(主控滑出边)` 恰为进入边）同值——原再取一次
                    // 对侧得到的是远离主控的边，热键切入后推回面向主控的边无效。
                    let entry_edge = crate::layout::entry_edge_into(&self.layout, target)
                        .unwrap_or(ScreenEdge::Left);
                    self.controlling = Some(ControllingContext {
                        target,
                        outer_edge: entry_edge,
                        taken_over_ms: now,
                    });
                    self.return_armed = false;
                    let mods = self.local_mods.pressed();
                    actions.push(SessionAction::ReleaseAll);
                    actions.push(self.send_input(InputEvent::LeaveScreen { mods }));
                    actions.push(self.send_input(InputEvent::EnterScreen {
                        target,
                        edge: entry_edge,
                        ratio: crate::layout::SWITCH_ENTRY_RATIO,
                        mods,
                        // 热键切换：光标原地不动（11-23 用户定案）。
                        preserve_cursor: true,
                    }));
                }
                actions
            }
            other => vec![SessionAction::InjectInput(other)],
        }
    }

    fn execute_ctrl(&mut self, msg: CtrlMsg, now: u64) -> Vec<SessionAction> {
        match msg {
            CtrlMsg::Hello {
                proto,
                name,
                instance_id,
                caps,
                ..
            } => match negotiate(ProtoVer::CURRENT, proto) {
                Ok(ver) => {
                    self.complete_handshake(ver, Some(name), Some(instance_id), Some(caps), now);
                    let mut actions = match self.role {
                        Role::Client => vec![self.send_ctrl(CtrlMsg::HelloBack {
                            proto: ProtoVer::CURRENT,
                            name: self.identity.name.clone(),
                            instance_id: self.identity.instance_id,
                            caps: self.identity.caps,
                        })],
                        Role::Host => Vec::new(),
                    };
                    actions.push(self.handshake_complete_notice());
                    actions
                }
                Err(_) => self.fail_version(proto),
            },
            CtrlMsg::HelloBack {
                proto,
                name,
                instance_id,
                caps,
            } => match negotiate(ProtoVer::CURRENT, proto) {
                Ok(ver) => {
                    self.complete_handshake(ver, Some(name), Some(instance_id), Some(caps), now);
                    vec![self.handshake_complete_notice()]
                }
                Err(_) => self.fail_version(proto),
            },
            CtrlMsg::Layout { screens } => {
                // M5 布局协商（FR-1.3）：缓存 + 通知（执行层据此构建 ScreenId
                // → 本机屏映射表，docs/02 §4.2）。
                let count = screens.len();
                self.layout = ScreenLayout::new(screens);
                vec![SessionAction::Notice(Notice::LayoutReceived {
                    screens: count,
                })]
            }
            CtrlMsg::SetOptions { options } => {
                self.apply_options(options);
                Vec::new()
            }
            CtrlMsg::Error { code, msg } => {
                let reason = DisconnectReason::PeerError { code, msg };
                self.disconnect_actions(reason)
            }
            CtrlMsg::Ping { ts_ms } => vec![self.send_ctrl(CtrlMsg::Pong { ts_ms })],
            CtrlMsg::Pong { .. } => Vec::new(),
            CtrlMsg::Pause => {
                self.set_paused(true);
                self.injected_mods.clear();
                vec![SessionAction::ReleaseAll]
            }
            CtrlMsg::Resume => {
                self.set_paused(false);
                Vec::new()
            }
        }
    }

    fn execute_timer(&mut self, now: u64) -> Vec<SessionAction> {
        // 判死优先（docs/02 §4.5：9s 无任何帧 → 断开）。
        match self.last_frame_ms {
            None => return Vec::new(),
            Some(last_frame) => {
                if now.saturating_sub(last_frame) >= u64::from(self.options.dead_after_ms) {
                    return self.disconnect_actions(DisconnectReason::Timeout);
                }
            }
        }
        let mut actions = Vec::new();
        if now.saturating_sub(self.last_ping_ms.unwrap_or(now))
            >= u64::from(self.options.ping_interval_ms)
        {
            actions.push(self.send_ctrl(CtrlMsg::Ping { ts_ms: now }));
            self.last_ping_ms = Some(now);
        }
        // 周期快照单向（docs/03 §3）：仅本机控制对端且未暂停时外发，防止无人在控或
        // 暂停态下对端被注入幻按键或触发 PausedReject。
        if !self.is_paused()
            && self.control_dir == ControlDir::LocalControlsPeer
            && now.saturating_sub(self.last_modsync_ms.unwrap_or(now)) >= MODIFIER_SYNC_INTERVAL_MS
        {
            actions.push(self.send_input(InputEvent::ModifierSync {
                mods: self.local_mods.pressed(),
            }));
            self.last_modsync_ms = Some(now);
        }
        actions
    }

    fn execute_local(&mut self, cmd: LocalCmd, now: u64) -> Vec<SessionAction> {
        match cmd {
            LocalCmd::Pause => {
                self.set_paused(true);
                self.injected_mods.clear();
                // 先释放本机已注入按键，再通知对端（防卡键顺序，docs/03 §5）。
                vec![SessionAction::ReleaseAll, self.send_ctrl(CtrlMsg::Pause)]
            }
            LocalCmd::Resume => {
                self.set_paused(false);
                vec![self.send_ctrl(CtrlMsg::Resume)]
            }
            LocalCmd::Switch { target } => {
                vec![self.send_input(InputEvent::SwitchRequest { target })]
            }
            LocalCmd::Quit => self.disconnect_actions(DisconnectReason::LocalQuit),
            LocalCmd::EdgeCrossing {
                target,
                edge,
                ratio,
            } => {
                // docs/03 §5：主控释放本机按键（防卡键）→ 发 EnterScreen；
                // LeaveScreen{mods} 一并通知（对端释放/对齐依据，docs/02 §4.2 kind 0x11）。
                // 本机切出成为控制方：周期 ModifierSync 由此开启（docs/03 §3 单向语义）。
                //
                // edge 语义转换（11-20 实测修订，docs/02 §4.2 kind 0x10）：
                // 上游 `EdgeHit.edge`/热键闭环的 `entry_edge_into` 传的是**主控
                // 滑出边**（mac 右缘 = Right）；而 EnterScreen 的 edge 按 wire
                // 契约是**从机进入边**（从机左缘 = Left）——对侧转换在此收口，
                // 从机 warp 落点即正确（mac 右滑 → 从机左缘进入）。
                self.control_dir = ControlDir::LocalControlsPeer;
                // 双向边缘回切上下文（11-21 反馈 5 / 11-22 语义改判）：回切触发
                // 边 = 受控屏**面向主控的边** = 主控滑出边的对侧（空间连续穿行，
                // 见 ControllingContext 文档）；同向武装复位——免疫窗（慢速切入
                // 回弹修复，按时间计）自接管起计。
                self.controlling = Some(ControllingContext {
                    target,
                    outer_edge: opposite_edge(edge),
                    taken_over_ms: now,
                });
                self.return_armed = false;
                let mods = self.local_mods.pressed();
                vec![
                    SessionAction::ReleaseAll,
                    self.send_input(InputEvent::LeaveScreen { mods }),
                    self.send_input(InputEvent::EnterScreen {
                        target,
                        edge: opposite_edge(edge),
                        ratio: sanitize_ratio(ratio),
                        mods,
                        // 边缘切换：空间连续穿行，定位到进入边（11-23）。
                        preserve_cursor: false,
                    }),
                ]
            }
            LocalCmd::LocalMods(mods) => {
                self.local_mods.set(mods);
                Vec::new()
            }
            LocalCmd::MouseButtons { any_down } => {
                // 按键门控状态直通（11-22 第三轮，docs/03 §5）：全状态更新
                // （Paused 照常——恢复后状态正确），无动作产出。
                self.local_mouse_down = any_down;
                Vec::new()
            }
            LocalCmd::ReleaseControl => {
                // FR-2.5 Home（主控侧自切）：仅本机控制对端时生效——释放本机
                // 已注入按键（防卡键，docs/03 §5 顺序）+ 发 LeaveScreen（对端
                // 释放本机按键）+ 控制方向复位（周期 ModifierSync 随控制关系终止）。
                if self.control_dir != ControlDir::LocalControlsPeer {
                    return Vec::new(); // 无受控：无操作（调用方记日志）
                }
                self.control_dir = ControlDir::None;
                self.controlling = None;
                self.return_armed = false;
                let mods = self.local_mods.pressed();
                // 11-20 回切落点修复：Home 回主控时光标 warp 回主屏**内侧**
                // （0.5/0.6 略偏下，避开边缘容差带——与 edge_point 死区同源，
                // 防回切落点立即再触发边缘切换）。macOS 主控在 app 层以切入
                // 锚点替换此落点（11-24，docs/03 §4.6：受控期间光标锚定在切入
                // 处，回主控即原地解冻）。
                vec![
                    SessionAction::ReleaseAll,
                    self.send_input(InputEvent::LeaveScreen { mods }),
                    SessionAction::WarpPointer {
                        screen: 0,
                        x: 0.5,
                        y: 0.6,
                    },
                ]
            }
            LocalCmd::ForwardInput(event) => {
                // 主控捕获转发（FR-2.x 链路）：热键过滤后的未命中事件出站。
                // seq 计数与普通出站同源（Outbound::Input）。
                // 双向边缘回切同向武装（11-21 反馈 5，docs/03 §5）：转发受控屏
                // 滑出方向的相对移动 = 用户仍在向外推——与受控屏回报极值共同
                // 构成回切触发（驻留边缘无移动不触发）。
                if let (Some(ctx), InputEvent::MouseMoveRel { dx, dy }) = (self.controlling, &event)
                    && is_outward(ctx.outer_edge, *dx, *dy)
                {
                    self.return_armed = true;
                }
                vec![self.send_input(event)]
            }
            LocalCmd::ReportControlledCursor { x, y } => {
                // 受控光标位置回报（docs/02 §4.2 kind 0x04 反向语义）：仅被控方
                // 且受控目标已知时出站（屏 id = EnterScreen.target 全局空间）；
                // 非有限坐标防御丢弃（协议浮点拒绝语义，不违规断开——回报是
                // 观测面而非注入路径）。
                if self.is_paused() || self.control_dir != ControlDir::PeerControlsLocal {
                    return Vec::new();
                }
                let Some(target) = self.controlled_target else {
                    return Vec::new();
                };
                if !x.is_finite() || !y.is_finite() {
                    return Vec::new();
                }
                vec![self.send_input(InputEvent::MouseMoveAbs {
                    screen: target,
                    x,
                    y,
                })]
            }
            LocalCmd::PublishLayout => {
                // M5 布局下发（FR-1.3 协商）：仅 Host、布局非空、协商 minor ≥
                // Layout 特性自身版本（`LAYOUT_MIN_MINOR`——**不得**用
                // `PROTO_MINOR`：那是本实现 wire 级，随文件域（1.2）提升，
                // 门控会误伤 1.1 对端。ScreenInfo.owner 属 1.1 形态——1.0 对端
                // 按旧结构解码会违规断开，docs/02 §4.3 修订记录/§5.3 版本门控）。
                // negotiated minor = min(双方) ≤ 本端 minor：≥ 即两端同级。
                if self.role != Role::Host || self.layout.is_empty() {
                    return Vec::new();
                }
                if !self
                    .negotiated
                    .is_some_and(|ver| ver.minor >= LAYOUT_MIN_MINOR)
                {
                    return Vec::new();
                }
                vec![self.send_ctrl(CtrlMsg::Layout {
                    screens: self.layout.screens().clone(),
                })]
            }
        }
    }

    // —— 内部辅助 ——

    /// 受控屏外侧滑出回切判定（双向边缘回切，11-21 反馈 5，docs/03 §5）。
    ///
    /// 输入 = 被控方回报的受控屏光标位置（`MouseMoveAbs` 反向语义）与回报到达
    /// 时刻 `now`。触发条件（全部满足）：
    /// 1. 回报到达时刻已在回切免疫窗外（[`RETURN_IMMUNITY_MS`]，自接管起按
    ///    时间计——与回报频率解耦，11-24）；
    /// 2. 本机为控制方且回报屏 = 受控屏（上下文匹配）；
    /// 3. 坐标有限（协议浮点拒绝语义的防御面）；
    /// 4. 落在受控屏**外侧边**极值（对端容差带收敛契约：边缘驻留回报恰
    ///    0.0/1.0——内侧不触发，非极值不触发）；
    /// 5. **角落排除**（11-22 第三轮，docs/03 §5；11-24 改为 5% 角落区）：正交轴
    ///    回报落在角落带（[`crate::layout::in_corner_band`]，与切入侧共用同一
    ///    比例——光标在屏角的角落区内贴边）→ 不触发——角落留给系统热区（KDE
    ///    触发角专用），回报照常消化、武装照常复位；
    /// 6. **按键门控**（11-22 第三轮，docs/03 §5）：任意鼠标键按下（拖拽中）
    ///    → 不触发——回报照常消化；松开后的下一次同向移动再武装；
    /// 7. 同向武装（上次回报以来仍转发过滑出方向 `MouseMoveRel`——「仍有同
    ///    方向移动事件」；边缘驻留无移动不触发）。
    ///
    /// 触发产出 = ReleaseControl 同型释放序列（防卡键顺序 docs/03 §5：
    /// `ReleaseAll` → `LeaveScreen{mods}`）+ 环绕落点 warp + [`Notice::EdgeReturnedToHost`]
    /// （携带回报段回切行程，[`beyond_edge`]；11-24），并清除控制关系（周期快照
    /// 随控制关系终止）。**回切行程补偿不改变触发条件**：越界的回报值照常按
    /// `≤ 0` / `≥ 1` 判极值，角落带仍只看沿边坐标。
    ///
    /// 范围裁定（11-21）：**单跳**——外侧边即使有邻居（多屏链 [主控][受控][C]）
    /// 也回主控，链式回邻屏移交后续里程碑（当前部署 2 屏）。
    fn edge_return_actions(
        &mut self,
        screen: ScreenId,
        x: f32,
        y: f32,
        now: u64,
    ) -> Option<Vec<SessionAction>> {
        let ctx = self.controlling?;
        // 免疫窗（11-22 慢速切入回弹修复；11-24 改按时间）：接管后 800ms 内
        // 到达的回报不触发——判定基准 = 回报到达时刻（step 读时钟）− 接管时刻，
        // 与回报条数/采样频率无关。
        if now.saturating_sub(ctx.taken_over_ms) < RETURN_IMMUNITY_MS {
            return None;
        }
        if ctx.target != screen || !x.is_finite() || !y.is_finite() || !self.return_armed {
            return None;
        }
        if !at_outer_extreme(ctx.outer_edge, x, y) {
            return None;
        }
        // 角落排除（11-22 第三轮，docs/03 §5；11-24 改为 5% 角落区）：正交轴
        // 回报落在角落带 = 光标在屏角的角落区内贴边（用户明确意图：角落留给
        // 系统热区，边缘=切换）——回报照常消化（下方 None 路径随条复位武装，
        // 键松开/离角后的下一次同向移动再武装）。
        if orthogonal_in_corner_band(ctx.outer_edge, x, y) {
            return None;
        }
        // 按键门控（11-22 第三轮，docs/03 §5）：任意鼠标键按下（拖文件/拖滚动
        // 条）→ 不回切——回报照常消化；热键回切（ReleaseControl）不经此判定，
        // 不受门控限制。
        if self.local_mouse_down {
            return None;
        }
        // ratio = 滑出点沿边坐标（水平外侧边取 y、垂直取 x），环绕保持。
        let ratio = match ctx.outer_edge {
            ScreenEdge::Left | ScreenEdge::Right => sanitize_ratio(y),
            ScreenEdge::Top | ScreenEdge::Bottom => sanitize_ratio(x),
        };
        // 回切行程补偿（11-24，R8；docs/02 §4.2 反向回报取值范围扩展）：触发
        // 回切的回报里端点之外的值 = 被控方顶边期间被屏幕边界截掉的位移，解出
        // 后随通知带出（落点 warp 本身不含补偿，由执行层加到落点上）。上方的
        // 角落带与落点 ratio 判定不受越界值影响（前者带内即不触发，后者已钳回
        // [0,1]）；无越界（含被控端不度量行程的端点值回报）时行程为 0。
        let overflow = (beyond_edge(x), beyond_edge(y));
        let (landing_screen, landing_x, landing_y) = self.edge_return_landing(ctx, ratio);
        self.control_dir = ControlDir::None;
        self.controlling = None;
        self.return_armed = false;
        let mods = self.local_mods.pressed();
        Some(vec![
            SessionAction::ReleaseAll,
            self.send_input(InputEvent::LeaveScreen { mods }),
            SessionAction::WarpPointer {
                screen: landing_screen,
                x: landing_x,
                y: landing_y,
            },
            SessionAction::Notice(Notice::EdgeReturnedToHost {
                target: ctx.target,
                overflow,
            }),
        ])
    }

    /// 环绕落点（11-21 环绕闭合裁定）：受控屏外侧边滑出 → 主控**面向受控屏
    /// 的那条边**内侧内缩点（[受控][主控] 链：右缘滑出 → 主控左缘内侧
    /// [`EDGE_RETURN_INSET`]；[主控][受控] 链对称：左缘滑出 → 主控右缘内侧）。
    /// 落点死区与进入落点同源——内缩在边缘传感器容差带之外，回切后静置不可能
    /// 立即再触发；持续朝受控屏方向外推的再触发由 app 层切入防抖（session_rt
    /// `EDGE_SWITCH_DEAD_TIME`）与传感器闩锁承接。
    ///
    /// 落点屏解析：沿 `facing_edge`（= 主控的切出边，即 `outer_edge` 的反向）找
    /// 受控屏的邻居，且 `owner` = 本机 →
    /// 该屏；缺失回退任一条边的主控邻屏（L 形多邻接），再回退主屏 0（布局
    /// 缺失/热点 Next 语义无邻边的接管路径）。
    fn edge_return_landing(&self, ctx: ControllingContext, ratio: f32) -> (ScreenId, f32, f32) {
        let facing_edge = opposite_edge(ctx.outer_edge);
        // 主控屏与受控屏在受控屏的 `ctx.outer_edge` 侧相接（`facing_edge` 是主控屏
        // 面向受控屏的对侧边）。先沿 `ctx.outer_edge` 找主控邻屏，避免多屏主控回退错屏。
        let facing = self
            .layout
            .neighbor(ctx.target, ctx.outer_edge)
            .filter(|id| {
                self.layout
                    .screen(*id)
                    .is_some_and(|s| s.owner == self.identity.instance_id)
            })
            .or_else(|| {
                [
                    ScreenEdge::Left,
                    ScreenEdge::Right,
                    ScreenEdge::Top,
                    ScreenEdge::Bottom,
                ]
                .into_iter()
                .find_map(|edge| {
                    self.layout.neighbor(ctx.target, edge).filter(|id| {
                        self.layout
                            .screen(*id)
                            .is_some_and(|s| s.owner == self.identity.instance_id)
                    })
                })
            })
            .unwrap_or(0);
        // 落点内缩用**回切落点死区**（EDGE_RETURN_INSET = 0.5%，贴缘衔接）而非
        // 进入落点死区——两死区语义分离见 EDGE_ENTRY_INSET 文档。
        let inset = EDGE_RETURN_INSET;
        let (x, y) = match facing_edge {
            ScreenEdge::Left => (inset, ratio),
            ScreenEdge::Right => (1.0 - inset, ratio),
            ScreenEdge::Top => (ratio, inset),
            ScreenEdge::Bottom => (ratio, 1.0 - inset),
        };
        (facing, x, y)
    }

    /// 进入 `Disconnected` 的统一收尾（语义裁定：断开即控制关系终结，docs/03 §3
    /// 防卡键不变量的断开分支）：释放全部已注入按键 + 清基准 + 断开通知。
    fn disconnect_actions(&mut self, reason: DisconnectReason) -> Vec<SessionAction> {
        self.injected_mods.clear();
        // 双向边缘回切上下文随断开终结（control_dir 保留原值供诊断——终态后
        // 不再参与任何判定，docs/03 §3 断开即控制关系终结）。
        self.controlling = None;
        self.controlled_target = None;
        self.return_armed = false;
        self.state = SessionState::Disconnected(reason.clone());
        vec![
            SessionAction::ReleaseAll,
            SessionAction::Notice(Notice::Disconnected(reason)),
        ]
    }

    /// 转移表键：当前状态大类。
    const fn tag(&self) -> StateTag {
        match self.state {
            SessionState::Idle => StateTag::Idle,
            SessionState::Handshaking => StateTag::Handshaking,
            SessionState::Running { .. } => StateTag::Running,
            SessionState::Disconnected(_) => StateTag::Disconnected,
        }
    }

    fn complete_handshake(
        &mut self,
        ver: ProtoVer,
        peer_name: Option<String>,
        peer_instance_id: Option<[u8; 16]>,
        peer_caps: Option<Caps>,
        now: u64,
    ) {
        self.negotiated = Some(ver);
        self.peer_name = peer_name;
        self.peer_instance_id = peer_instance_id;
        self.peer_caps = peer_caps;
        self.state = SessionState::Running { paused: false };
        self.last_frame_ms = Some(now);
        self.last_ping_ms = Some(now);
        self.last_modsync_ms = Some(now);
        // 新会话从无人在控开始（控制方向由 EdgeCrossing/EnterScreen 重新建立；
        // 双向边缘回切上下文一并复位——新会话不带旧控制关系的判定状态）。
        self.control_dir = ControlDir::None;
        self.controlling = None;
        self.controlled_target = None;
        self.return_armed = false;
    }

    fn handshake_complete_notice(&self) -> SessionAction {
        SessionAction::Notice(Notice::HandshakeComplete {
            session_id: self.session_id.unwrap_or([0; 16]),
            minor: self.negotiated.map_or(0, |ver| ver.minor),
        })
    }

    fn fail_version(&mut self, remote: ProtoVer) -> Vec<SessionAction> {
        let mut actions = vec![self.send_ctrl(CtrlMsg::Error {
            code: ErrCode::UNSUPPORTED_VERSION,
            msg: format!(
                "版本不兼容：本地 {}.{}, 对端 {}.{}",
                ProtoVer::CURRENT.major,
                ProtoVer::CURRENT.minor,
                remote.major,
                remote.minor
            ),
        })];
        actions.extend(self.disconnect_actions(DisconnectReason::VersionIncompatible));
        actions
    }

    /// 快照对齐（切入/周期同步共用）：合成 Up(extra)/Down(missing) 注入事件，
    /// 基准更新为快照（docs/03 §3 防卡键）。
    fn align_actions(&mut self, snapshot: Mods) -> Vec<SessionAction> {
        let mut actions = Vec::new();
        for (code, state) in self.injected_mods.sync_actions(snapshot) {
            actions.push(SessionAction::InjectInput(InputEvent::Key { code, state }));
        }
        self.injected_mods.set(snapshot);
        actions
    }

    fn apply_options(&mut self, options: Options) {
        // 0 值视为「字段缺失」，保持现值；非零值夹在合理区间，防止异常对端设置
        // 1ms 心跳风暴或 49 天永不超时。
        if options.ping_interval_ms != 0 {
            self.options.ping_interval_ms = options.ping_interval_ms.clamp(500, 60_000);
        }
        if options.dead_after_ms != 0 {
            let min_dead = self.options.ping_interval_ms.saturating_mul(2).max(1_500);
            self.options.dead_after_ms = options.dead_after_ms.clamp(min_dead, 300_000);
        }
        if options.clipboard_max_bytes != 0 {
            self.options.clipboard_max_bytes = options
                .clipboard_max_bytes
                .min(xcontrol_proto::clip::ClipAnnounce::DEFAULT_MAX_TOTAL_LEN);
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if let SessionState::Running { .. } = self.state {
            self.state = SessionState::Running { paused };
        }
    }

    fn send_ctrl(&mut self, msg: CtrlMsg) -> SessionAction {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        SessionAction::Send {
            seq,
            msg: Outbound::Ctrl(msg),
        }
    }

    fn send_input(&mut self, event: InputEvent) -> SessionAction {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        SessionAction::Send {
            seq,
            msg: Outbound::Input(event),
        }
    }
}

/// Paused 拒绝错误所需的帧 kind（仅 Input 帧会触发；其余防御性 0）。
fn input_frame_kind(event: &SessionEvent) -> u8 {
    match event {
        SessionEvent::Frame(FramePayload::Input(input)) => input.kind(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests;
