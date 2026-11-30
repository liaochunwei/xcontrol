//! XCP 会话状态机转移表（纯函数，与 I/O 与负载解耦，供全组合枚举单测覆盖）。

use xcontrol_proto::CtrlMsg;

use super::{FramePayload, LocalCmd, SessionEvent};

/// 转移表纯函数的结果（接受时的粗粒度效果，供全组合枚举测试断言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// 忽略（仅计活性/快照更新）。
    Ignore,
    /// Idle → Handshaking（Host 另发 `Hello`）。
    EnterHandshake,
    /// Handshaking → Running（Client 回 `HelloBack`）。
    EnterRunning,
    /// 对端 `Error` 帧 → 断开（PeerError）。
    PeerFatal,
    /// Running 内透传处理（输入/配置帧）。
    Passthrough,
    /// 心跳应答。
    Ping,
    /// 暂停/恢复翻转。
    SetPaused(bool),
    /// Timer 心跳判定（判死 → Ping → ModifierSync）。
    Heartbeat,
    /// 本地切换请求。
    Switch,
    /// 本地边缘穿越。
    EdgeCrossing,
    /// 本地回主控（释放受控从机，FR-2.5 Home）。
    ReleaseControl,
    /// 主控捕获事件转发。
    ForwardInput,
    /// 本地退出。
    Quit,
}

/// 转移拒绝（`transition_table` 的 Err 形态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reject {
    /// 事件在该状态无意义（协议违规）。
    Unexpected,
    /// Paused 拒绝输入帧（可容忍：拒帧不断连）。
    PausedInput,
    /// 终态拒绝。
    Disconnected,
}

/// 转移表键：事件大类（payload 无关，可全组合枚举）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventKind {
    HandshakeReady,
    Frame(FrameClass),
    Timer,
    Local(LocalKind),
}

/// 转移表键：帧大类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameClass {
    Input,
    Ctrl(CtrlKind),
    Clip,
    Unknown,
}

/// 转移表键：控制消息分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CtrlKind {
    Hello,
    HelloBack,
    Layout,
    SetOptions,
    Error,
    Ping,
    Pong,
    Pause,
    Resume,
}

impl From<&CtrlMsg> for CtrlKind {
    fn from(msg: &CtrlMsg) -> Self {
        match msg {
            CtrlMsg::Hello { .. } => Self::Hello,
            CtrlMsg::HelloBack { .. } => Self::HelloBack,
            CtrlMsg::Layout { .. } => Self::Layout,
            CtrlMsg::SetOptions { .. } => Self::SetOptions,
            CtrlMsg::Error { .. } => Self::Error,
            CtrlMsg::Ping { .. } => Self::Ping,
            CtrlMsg::Pong { .. } => Self::Pong,
            CtrlMsg::Pause => Self::Pause,
            CtrlMsg::Resume => Self::Resume,
        }
    }
}

/// 转移表键：本地命令分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalKind {
    Pause,
    Resume,
    Switch,
    Quit,
    EdgeCrossing,
    LocalMods,
    MouseButtons,
    ReleaseControl,
    ForwardInput,
    ReportControlledCursor,
    PublishLayout,
}

impl From<&LocalCmd> for LocalKind {
    fn from(cmd: &LocalCmd) -> Self {
        match cmd {
            LocalCmd::Pause => Self::Pause,
            LocalCmd::Resume => Self::Resume,
            LocalCmd::Switch { .. } => Self::Switch,
            LocalCmd::Quit => Self::Quit,
            LocalCmd::EdgeCrossing { .. } => Self::EdgeCrossing,
            LocalCmd::LocalMods(_) => Self::LocalMods,
            LocalCmd::MouseButtons { .. } => Self::MouseButtons,
            LocalCmd::ReleaseControl => Self::ReleaseControl,
            LocalCmd::ForwardInput(_) => Self::ForwardInput,
            LocalCmd::ReportControlledCursor { .. } => Self::ReportControlledCursor,
            LocalCmd::PublishLayout => Self::PublishLayout,
        }
    }
}

/// 转移表键：状态大类（`Running` 的 paused 单独作维度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StateTag {
    Idle,
    Handshaking,
    Running,
    Disconnected,
}

impl StateTag {
    pub(super) const fn label(self, paused: bool) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Handshaking => "Handshaking",
            Self::Running => {
                if paused {
                    "Running(Paused)"
                } else {
                    "Running"
                }
            }
            Self::Disconnected => "Disconnected",
        }
    }
}

impl EventKind {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::HandshakeReady => "HandshakeReady",
            Self::Timer => "Timer",
            Self::Frame(class) => match class {
                FrameClass::Input => "Frame(Input)",
                FrameClass::Clip => "Frame(Clip)",
                FrameClass::Unknown => "Frame(Unknown)",
                FrameClass::Ctrl(kind) => match kind {
                    CtrlKind::Hello => "Frame(Ctrl(Hello))",
                    CtrlKind::HelloBack => "Frame(Ctrl(HelloBack))",
                    CtrlKind::Layout => "Frame(Ctrl(Layout))",
                    CtrlKind::SetOptions => "Frame(Ctrl(SetOptions))",
                    CtrlKind::Error => "Frame(Ctrl(Error))",
                    CtrlKind::Ping => "Frame(Ctrl(Ping))",
                    CtrlKind::Pong => "Frame(Ctrl(Pong))",
                    CtrlKind::Pause => "Frame(Ctrl(Pause))",
                    CtrlKind::Resume => "Frame(Ctrl(Resume))",
                },
            },
            Self::Local(kind) => match kind {
                LocalKind::Pause => "Local(Pause)",
                LocalKind::Resume => "Local(Resume)",
                LocalKind::Switch => "Local(Switch)",
                LocalKind::Quit => "Local(Quit)",
                LocalKind::EdgeCrossing => "Local(EdgeCrossing)",
                LocalKind::LocalMods => "Local(LocalMods)",
                LocalKind::MouseButtons => "Local(MouseButtons)",
                LocalKind::ReleaseControl => "Local(ReleaseControl)",
                LocalKind::ForwardInput => "Local(ForwardInput)",
                LocalKind::ReportControlledCursor => "Local(ReportControlledCursor)",
                LocalKind::PublishLayout => "Local(PublishLayout)",
            },
        }
    }
}

impl SessionEvent {
    /// 转移表键提取（payload 无关）。
    pub(super) fn classify(&self) -> EventKind {
        match self {
            Self::HandshakeReady { .. } => EventKind::HandshakeReady,
            Self::Frame(payload) => EventKind::Frame(match payload {
                FramePayload::Input(_) => FrameClass::Input,
                FramePayload::Ctrl(msg) => FrameClass::Ctrl(CtrlKind::from(msg)),
                FramePayload::Clip { .. } => FrameClass::Clip,
                FramePayload::Unknown { .. } => FrameClass::Unknown,
            }),
            Self::Timer => EventKind::Timer,
            Self::Local(cmd) => EventKind::Local(LocalKind::from(cmd)),
        }
    }
}
