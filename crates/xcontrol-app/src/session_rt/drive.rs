//! 双端共用的核心会话事件循环（`drive_session`）与帧/注入/通知驱动辅助。

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use xcontrol_config::{Config, KeymapConfig};
use xcontrol_core::clock::SystemClock;
#[cfg(feature = "macos")]
use xcontrol_core::hotkey::{FilterOutcome, HotkeyFilter};
use xcontrol_core::hotkey::{HotkeyId, HotkeySet};
use xcontrol_core::layout::ScreenLayout;
use xcontrol_core::mapping::{MappingEngine, MappingSink};
use xcontrol_core::mock::RecordingInputSink;
use xcontrol_core::route::{Dispatcher, apply_actions};
use xcontrol_core::session::{
    ControlDir, DisconnectReason, Identity, LocalCmd, Notice, Role, Session, SessionAction,
    SessionState, StateError,
};
use xcontrol_core::sink::InputSink;
use xcontrol_net::transport::TcpTransport;
use xcontrol_net::{Connection, NetError, Server};
use xcontrol_proto::Options;
#[cfg(feature = "macos")]
use xcontrol_proto::input::Mods;
use xcontrol_proto::input::{InputEvent, ScreenId};

use super::client::report_session_error;
#[cfg(feature = "macos")]
use super::cursor_return::{
    CaptureRecoveryStep, absorb_unforwarded_events, apply_home_landing, capture_probe_due,
    capture_recovery_step, edge_return_of, in_flight_batch, rebuild_capture_source,
    reconcile_local_input_suppress, release_control_before_capture_recovery, replay_slices,
    sample_controlled_cursor, spawn_cursor_replay, strip_home_warp, sum_mouse_deltas,
    track_mouse_buttons,
};
use super::cursor_return::{
    edge_dead_time_elapsed, edge_hit_allowed, is_preserved_entry, poll_edge_sensor,
};
use super::host::poll_incoming;
use super::{SessionConfigs, SessionEnd, TIMER_PERIOD, locked_layout, store_runtime_config};
use crate::edge::{DEFAULT_POLL_INTERVAL, EdgeSensor, host_edge_sensor};
use crate::hotkey_rt::{HotkeyAction, HotkeyFilterSink};
use crate::state::{ConnState, CoreCommand, SharedConfig, StateBus};

/// 会话循环（双端共用）：握手摘要就绪 → select 收帧/心跳/命令/边缘轮询 → 断开收尾。
///
/// `edge` = 主控侧边缘传感器（Host 传 [`host_edge_sensor`] 产出，Client 传
/// `None`）：并入本 select 循环而非独立任务——ControlDir/暂停门控需要会话
/// 状态机的当前值（`session.control_dir()` 就在手边，免共享原子/watch 桥接），
/// 且循环退出（断开）时轮询自然停止，无任务泄漏面。
///
/// `keymap` = 映射配置（FR-3.x，docs/03 §4）：每会话编译一次 [`MappingEngine`]
/// （会话重建/重连生效；运行中改动经 `apply_hot_key_configs` 热替换即时生效，
/// docs/06 §4.1）。注入管线：
///
/// ```text
/// Dispatcher 产出 SessionAction::InjectInput → MappingSink（规则改写）→ 注入 sink
/// ```
///
/// 集成方式（design.md 裁定）：引擎包在 sink 适配层（[`MappingSink`] 包装
/// [`RecordingInputSink`]），`apply_actions` 只见 `&mut dyn InputSink`——client/host
/// 双端共用本循环无需分支，未来平台 sink（M5）同样只换内层。
///
/// EnterScreen 对齐语义（模块内裁定，docs/03 §4 修订记录）：对齐合成 Key 事件与
/// wire Key 事件在 sink 边界同为 `InjectInput(Key)` 不可区分，且两者承载的都是
/// 主控**原始（raw）语义**（Session `injected_mods` 与快照均在 raw 空间）——统一
/// 过映射才是"对端语义平移"（非恒等预设下绕过映射会注入 raw 键 = 欠映射）。
/// reset 时机与 ReleaseAll 原子绑定（`MappingSink::release_all` 同时重置引擎）：
/// 切出/暂停/断开/违规路径都产出 ReleaseAll，无需逐点挂钩；EnterScreen 不做额外
/// reset——此时引擎态应已为空（上次切出已 reset），若此时清表反而丢失活 origin
/// 使随后的修饰键 ↑ 查不到映射（卡键）。
///
/// 热键接线（FR-2.5，M4-hotkeys；检测路径矩阵见 hotkey_rt 模块文档）：
///
/// ```text
/// 注入管线（从机）：SessionAction::InjectInput → HotkeyFilterSink（命中吞 + 投路由）
///                  → MappingSink（规则改写）→ 注入 sink          ← 热键在映射之前（docs/03 §4.1）
/// 主控识别（mac）：CaptureSource.poll → HotkeyFilter（命中 → 路由通道）
///                  → 未命中 + 门控 → LocalCmd::ForwardInput → 出站  ← FR-2.x 主控链路
/// 平台注册（win/x11）：RegisterHotKey / grab_key drain → 路由通道（两端注册）
/// ```
///
/// 命中的 [`HotkeyId`] 统一经 `hotkey_rx` 通道进入路由分支（host/client 各自
/// 语义，hotkey_rt::route_host/route_slave）；`hotkeys` 为 config `[hotkeys]`
/// 节（编译失败降级空集合 + 告警——输入管线不因热键配置错误中断）。
#[allow(clippy::too_many_arguments)]
// 会话驱动入参矩阵（双端共用循环）——refactor 成
// 参数结构体的收益在 M5 布局/剪贴板注入时一并做（此处先收敛 lint）。
///
/// `incoming` = host 侧 accept 通道源（[`Server`]）：11-21 双连接裁定下剪贴板
/// 通道只在控制会话存活期存在，客户端的剪贴板拨入必须随会话循环接受——host
/// 在 select 循环内轮询新连接并按首帧分派（[`crate::clip_channel::classify_incoming`]）；
/// 会话期间到达的**控制**连接（重连风暴残余/第二从机）窥探后暂存于返回值，
/// 由 accept 循环在本会话结束后优先驱动（串行 accept 语义保留）。client 侧
/// 传 `None`（该分支零唤醒）。
///
/// 返回 `(会话收束, 会话期间暂存的控制连接)`——client 侧恒为 `None`。
pub(super) async fn drive_session(
    role: Role,
    identity: Identity,
    connection: Connection,
    bus: Arc<StateBus>,
    rx_cmd: &mut mpsc::Receiver<CoreCommand>,
    mut edge: Option<EdgeSensor>,
    configs: SessionConfigs<'_>,
    config: &SharedConfig,
    mut incoming: Option<&mut Server>,
) -> anyhow::Result<(SessionEnd, Option<Connection>)> {
    let Connection {
        mut transport,
        session_id,
        peer,
    } = connection;

    // M5 布局协商（docs/02 §4.2）的执行层素材：本机身份副本（从机映射表归属
    // 判定）与本机布局快照（主控装配锚点，会话启动时一次）。
    // 11-22 幻影屏修复：装配锚点必须是**纯本机图**（rects 几何直接建图）——
    // `sensor.layout()` 是 merge 过 externals 的合并图（传感器判定用），拿它
    // 当装配输入会**二次 merge**：Linux 条目重复入图（幻影屏，screens=1+1+1
    // 的第三块）+ 邻接污染（幻影条目挂真实条目的对侧边）——从机映射表越界
    // 告警与回切落点解析的污染源。
    let identity_for_layout = identity.clone();
    let local_layout: Option<ScreenLayout> = edge
        .as_ref()
        .map(|sensor| crate::edge::screen_layout_from_rects(sensor.rects()));
    // 外接（从机）屏全局 id 序（热键/托盘切换目标空间；协商完成后由布局装配填充）。
    let mut slave_targets: Vec<ScreenId> = Vec::new();
    // 受控光标回报采样面（双向边缘回切，11-21 反馈 5；docs/03 §5）：从机侧
    // （Client）按节拍采样本机光标、归一化后回报主控（判定/回切决策全在对端
    // 状态机）。11-22 修复轮起双路径共存：
    // - macos：本机显示矩形快照 + CG 光标查询（现行实测正常，路径不动）；
    // - Linux/其他平台：注入 sink 查询（`InputSink::cursor_normalized`——
    //   uinput ABS 域换算 / X11 QueryPointer。此前非 macos 恒 None = Linux
    //   从机从不回报、主控回切判定永远等不到数据的根因）。
    // Host 恒不回报（被控回报是从机语义）。
    #[cfg(feature = "macos")]
    let controlled_rects: Option<Vec<crate::edge::ScreenRect>> = if role == Role::Client {
        crate::edge::local_display_rects()
    } else {
        None
    };

    // 剪贴板出站上限（FR-4.5）：config `[clipboard].max_bytes` 与协议 16MiB
    // 取小（0=禁用）。11-21 双连接裁定：剪贴板运行时不再驻留会话循环——移交
    // 独立剪贴板通道（[`crate::clip_channel`] 泵任务，通道建立时构造，
    // EchoFilter 进程级共享基线跨重建存活）；本值仅用于会话期间接入的
    // 剪贴板通道分派。
    let clip_max_bytes = crate::clip_channel::clip_max_bytes(config);
    // 独立剪贴板通道句柄（host）：会话期间接入的剪贴板连接（首帧 ChannelBind）
    // 泵任务——会话收尾 / 新通道替换时关闭（新连接优先，防堆积）。
    let mut clip_channel: Option<crate::clip_channel::ClipChannelGuard> = None;
    // 独立文件通道 guard（FR-7.3，docs/02 §4.6；生命周期同剪贴板通道）。
    let mut file_channel: Option<crate::file_channel::FileChannelGuard> = None;
    // 会话期间到达的控制连接（重连风暴残余/第二从机）：窥探后暂存，本会话
    // 结束后随返回值交还 accept 循环优先驱动（串行 accept 语义保留）。
    let mut pending_control: Option<Connection> = None;
    // 异步首帧分类通道：避免 300ms 窥探窗口阻塞 drive_session 控制/输入热路径。
    let (classified_tx, mut classified_rx) = mpsc::channel::<crate::clip_channel::IncomingClass>(8);
    // 回切微步回放线程的取消令牌（重新进入受控态或会话退出时立刻中止旧回放）。
    #[cfg(feature = "macos")]
    let mut replay_cancel: Option<Arc<std::sync::atomic::AtomicBool>> = None;
    // 当主控处于受控态时，ReceiveFiles 热键需要转发给当前受控从机执行拉取；
    // 记录被放行的主键码，确保对应的 HitTail（抬起/重复）一并转发不留孤键。
    #[cfg(feature = "macos")]
    let mut forwarded_receive_key: Option<xcontrol_proto::xkey::XKey> = None;

    bus.report(|state| {
        state.conn = ConnState::Handshaking;
        state.session_id_hex = Some(crate::state::hex(&session_id));
        // 本机屏幕快照（FR-1.3 布局页只读列表；与主控装配同源——edge 传感器
        // 几何图，缺省单锚 = screen_name，与 build_host_layout 兜底一致）。
        state.local_screens = local_layout.as_ref().map_or_else(
            || vec![identity_for_layout.screen_name.clone()],
            |layout| layout.screens().iter().map(|s| s.name.clone()).collect(),
        );
    });
    bus.flush();

    let mut session = Session::new(role, identity, SystemClock::new(), Options::defaults());
    // —— 热键装配（FR-2.5）——
    // 配置编译：加载期校验兜底，失败降级空集合 + 告警（恒直通过滤器，输入管线
    // 不因热键配置错误中断，error-handling.md 规则 4）。
    let hotkey_set = match HotkeySet::from_config(configs.hotkeys) {
        Ok(set) => set,
        Err(error) => {
            tracing::warn!(target: "app::hotkey", %error,
                "failed to compile hotkey config; hotkeys disabled");
            HotkeySet::empty()
        }
    };
    // 命中路由通道（捕获 filter / sink filter / 平台注册源三路汇入）。
    let (hotkey_tx, mut hotkey_rx) = mpsc::unbounded_channel::<HotkeyId>();
    // 透明文件粘贴拦截【已停用，2026-11-27 方案切换】：合成按键回注在 KDE
    // 按键语义上边角过多（Meta 单按判定/回注时序/启动器触发——双机实测两轮
    // 修复仍不完备）。切换为**托盘驱动**：托盘「接收文件」点击 = 直接入队
    // 拉取（CoreCommand::TransferFiles → request_pull_all_pending），不碰
    // 粘贴键；文件挂板后用户正常 Meta+V（真实本地板内容，无合成键）。paste_
    // intercept 类型/测试面保留（回注修复已完成，未来如需重启用一句话）。
    // 注入管线：HotkeyFilterSink（热键在映射之前，docs/03 §4.1）→ MappingSink
    // → 平台注入 sink（11-20 生产接线：真实 OS 注入，mock 仅编译面回退）。
    let mut sink = HotkeyFilterSink::new(
        hotkey_set.clone(),
        build_mapping_sink(configs.keymap, build_platform_sink()),
        hotkey_tx.clone(),
    );
    // 平台注册源（win RegisterHotKey / x11 grab_key，两端同型注册；mac 无独立源）。
    let mut hotkey_source = crate::hotkey_rt::PlatformHotkeySource::register(&hotkey_set);
    // 主控捕获源（macos + Host：捕获流热键识别 + FR-2.x 转发链）。
    #[cfg(feature = "macos")]
    let mut capture: Option<xcontrol_input::CaptureSource> = if role == Role::Host {
        crate::hotkey_rt::host_capture_source()
    } else {
        None
    };
    #[cfg(feature = "macos")]
    let mut capture_filter = HotkeyFilter::new(hotkey_set.clone());
    #[cfg(feature = "macos")]
    let mut last_local_mods = Mods::default();
    #[cfg(feature = "macos")]
    let mut last_suppress = false;
    // 释放落点缓存（11-22 回切落点覆盖修复）：受控态的回主控落点先缓存，
    // `suppress=false` 重关联**之后**重放——
    // `CGAssociateMouseAndMouseCursorPosition(true)` 会把光标拉到物理鼠标
    // 当前位置，覆盖 warp 落点（用户实测：回切落点跳到屏幕右侧）；重关联后
    // 重放即最终生效。异常收尾不消费（光标停物理鼠标位，语义自然）。
    // 来源两路（11-24）：边缘回切 = core `WarpPointer` 换算的全局点**加上回切
    // 行程补偿**（收帧分支，`compensated_release_point`——回切触发处排空捕获队列
    // 后立即翻拍重放）；热键回主控 = 切入锚点（热键分支 `apply_home_landing`——
    // core 的落点 warp 已被 `strip_home_warp` 剥离，不进本缓存的换算）。
    #[cfg(feature = "macos")]
    let mut pending_release_warp: Option<(f64, f64)> = None;
    // 在途批（11-24 回切行程补偿，R8；docs/03 §5 回切第 3 条）：输入拍每成功发出
    // 一批，记下发出时刻与批内 `MouseMoveRel` 之和。回切触发时距发出不足
    // `IN_FLIGHT_WINDOW` 的那一批可能在工作机采样**之后**才到——没算进触发回切的
    // 那条回报，由主控补到落点上（纯函数 `in_flight_batch`）。
    #[cfg(feature = "macos")]
    let mut last_sent_batch: Option<(Instant, (f32, f32))> = None;
    // 捕获源自动恢复的最近一次探测时刻（11-24，R9）：主控捕获源缺席时每
    // `CAPTURE_RETRY_INTERVAL` 静默查询一次辅助功能授权，已授权即重建捕获源。
    #[cfg(feature = "macos")]
    let mut capture_probe_at: Option<Instant> = None;
    // 捕获源重建失败告警的退避（11-25）：已授权但捕获源启动持续失败时重试仍每秒
    // 一次，告警首次立即、之后至多 `CAPTURE_FAILURE_LOG_INTERVAL` 一条；恢复成功
    // 复位（下次再失败时重新立即告警）。
    #[cfg(feature = "macos")]
    let mut capture_failure_logged_at: Option<Instant> = None;
    // 回切行程的平滑回放队列（11-25 第二轮，R11；macOS 主控）：边缘回切时三段
    // 丢失行程不再一次性加到落点——快速甩动时一百多点的瞬移，用户实测"直接跳跃"
    //（第一轮的"10ms 节拍 × 6 大步"也不行：每步 20 点仍是跳）。改为光标先落在
    // 未补偿的贴缘基点（与它刚才在工作机屏边的位置连续），补偿量经
    // [`replay_slices`] 切成 2ms 微步（匀速），回切触发处直接交给
    // [`spawn_cursor_replay`] 专用线程高频回放；期间物理鼠标位移照常叠加。
    // 回切行程的平滑回放队列（11-25 第二轮，R11；macOS 主控）：边缘回切时三段
    // 丢失行程不再一次性加到落点——快速甩动时一百多点的瞬移，用户实测"直接跳跃"
    //（第一轮的"10ms 节拍 × 6 大步"也不行：每步 20 点仍是跳）。改为光标先落在
    // 未补偿的贴缘基点（与它刚才在工作机屏边的位置连续），补偿量经
    // [`replay_slices`] 切成 2ms 微步（匀速），回切触发处直接交给
    // [`spawn_cursor_replay`] 专用线程高频回放；期间物理鼠标位移照常叠加。
    #[cfg(feature = "macos")]
    #[allow(unused_assignments)]
    // 初始值仅在触发分支被覆盖前存在（clippy 无法跨分支看到 `take()` 消费）
    let mut cursor_replay: Vec<(f64, f64)> = Vec::new();
    // 本机矩形快照（释放落点换算：`WarpPointer` 全局 id → 全局点；sensor 同
    // 源同序，见 edge.rs release_warp_point）。
    #[cfg(feature = "macos")]
    let local_rects: Vec<crate::edge::ScreenRect> = edge
        .as_ref()
        .map(|sensor| sensor.rects().to_vec())
        .unwrap_or_default();
    // 受控回报探针的节流时刻（11-22；主控侧 1/s info，见 observe_controlled_reports）。
    let mut report_probe_logged: Option<Instant> = None;
    // 鼠标按键门控状态（11-22 第三轮，docs/03 §5）：`mouse_buttons` = 捕获流
    // 位图（Down 置位/Up 清位，macos Host 才有捕获源）；`mouse_buttons_down`
    // = 任意键按下（切入门控读数 + 状态机回切门控的 LocalCmd 镜像——变化沿
    // 才发，全态跟踪含 Paused）。跟踪位置 = input 抽头分支的 capture poll
    // 消费处（tap 全态透传：受控/未受控事件都路过）。非 macos 无捕获源恒
    // false——门控判定面与 host_edge_sensor 平台矩阵一致（边缘轮询本就不建）。
    #[cfg(feature = "macos")]
    let mut mouse_buttons: u8 = 0;
    #[cfg(feature = "macos")]
    let mut mouse_buttons_down = false;
    #[cfg(not(feature = "macos"))]
    let mouse_buttons_down = false;
    let mut wire_buf = Vec::new();
    let mut out_buf = Vec::new();

    // 就绪：携带握手摘要进入版本协商（host 侧产出 Hello，client 侧无出站）。
    // 预备段与循环内同一错误纪律：显式走「停传输 + 断开投影 + 上抛」，
    // 禁止 `?` 早退——早退会跳过收尾，UI 快照冻结在旧状态（见下方循环注释）。
    let ready_actions = {
        let mut dispatcher = Dispatcher::new(&mut session);
        match dispatcher
            .on_handshake_ready(transport.handshake_hash())
            .map_err(|error| state_error("HandshakeReady 事件被会话状态机拒绝", error))
        {
            Ok(actions) => actions,
            Err(error) => {
                transport.shutdown().await;
                report_session_error(&bus, &error);
                return Err(error);
            }
        }
    };
    if let Err(error) = apply_and_send(
        &mut transport,
        &mut sink,
        &ready_actions,
        &mut out_buf,
        &bus,
    )
    .await
    {
        transport.shutdown().await;
        report_session_error(&bus, &error);
        return Err(error);
    }

    // 状态跃迁 + 对端名在协商帧往返后经 Notice 更新（下方循环内处理）。
    let mut ticker = tokio::time::interval(TIMER_PERIOD);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // 边缘轮询节拍（FR-2.1：传感器自带可配间隔，默认 10ms——11-24 起由 50ms
    // 提速，最坏切换延迟约 50–60ms → 约 10ms；无传感器时 ticker 空转——轮询
    // 分支在 poll_edge_sensor 内永挂起）。
    let mut edge_ticker = tokio::time::interval(
        edge.as_ref()
            .map_or(DEFAULT_POLL_INTERVAL, EdgeSensor::poll_interval),
    );
    edge_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // 受控光标回报节拍（双向边缘回切，11-21 反馈 5；docs/03 §5）：与主控边缘
    // 轮询共用 DEFAULT_POLL_INTERVAL（10ms，11-24）；分支条件含采样面存在性——
    // 零唤醒。11-22 修复轮：
    // mac = rects 快照在位（路径不变）；非 macos = sink 查询恒在位（无实现的
    // 后端 cursor_normalized 返回默认 None，查询零动作但节拍照走——uinput/
    // X11 有实现）。
    let mut report_ticker = tokio::time::interval(DEFAULT_POLL_INTERVAL);
    report_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    #[cfg(feature = "macos")]
    let controlled_sampling = role == Role::Client && controlled_rects.is_some();
    #[cfg(not(feature = "macos"))]
    let controlled_sampling = role == Role::Client;

    // 会话输入抽头节拍（FR-2.5/2.x：捕获流 poll + 平台热键源 drain，10ms/100Hz；
    // 全部非阻塞——poll/drain 无事件即返回，无 I/O 等待）。
    let mut input_ticker = tokio::time::interval(crate::hotkey_rt::INPUT_POLL_INTERVAL);
    input_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // 控制关系变化沿（11-24，切入防抖的输入，docs/03 §5 死区）：每轮循环顶部
    // 比对 `session.control_dir()` 与上一轮的值，变化即记 `Instant::now()`。
    // 放在循环顶部而非各分支内——select 的任一分支（收帧/边缘/热键/托盘/命令）
    // 引起的变化，以及分支内 `continue` 跳到下一轮的情形，都会在下一轮顶部被
    // 记到；边缘分支读到的恒是最新值。None = 尚无变化沿（空闲常态，不防抖）。
    let mut last_control_dir = session.control_dir();
    let mut control_changed_at: Option<Instant> = None;

    // 循环内错误一律 `break Err` 收敛到循环尾部（shutdown + 断开投影上报），
    // 禁止 `?` 早退——早退会跳过传输收尾与 Disconnected 投影，UI 将冻结在
    // 旧状态（如 TCP 写坏后仍显示 Running）。
    let result = loop {
        // —— 循环顶部：控制关系变化沿（见上）——同步快路径，无 await ——
        let control_dir_now = session.control_dir();
        if control_dir_now != last_control_dir {
            last_control_dir = control_dir_now;
            control_changed_at = Some(Instant::now());
        }
        tokio::select! {
            // 收帧：解密 → 喂 Dispatcher（可含多帧）。
            received = transport.recv(&mut wire_buf) => match received {
                Ok(()) => {
                    bus.report(|state| state.packets_in += 1);
                    // 受控光标回报探针（11-22 修复轮验证面）：主控在控时收到的
                    // MouseMoveAbs 反向回报在 core 层被消化为回切判定输入（无
                    // 注入、无动作产出）——app 层扫帧观察、1/s 节流 info 打印
                    // 归一化值，"回报到达但回切不触发"与"回报根本没来"的实测
                    // 分辨入口。
                    if session.control_dir() == ControlDir::LocalControlsPeer {
                        observe_controlled_reports(&wire_buf, &mut report_probe_logged);
                    }
                    let prev_paused = session.is_paused();
                    let outcome = {
                        // 热路径快判：绝大多数控制帧仅为输入/心跳/控制帧，无需分配临时缓冲区；
                        // 仅当扫描到异常的 clip/file 域帧时才走剥离防御路径。
                        if has_clip_or_file_frame(&wire_buf) {
                            let (rest_stream, clips) = crate::clip_rt::split_clip_frames(&wire_buf);
                            if !clips.is_empty() {
                                tracing::warn!(target: crate::clip_rt::TARGET, count = clips.len(),
                                    "dropping unexpected clipboard frame on control connection");
                            }
                            let (rest_stream, file_kinds) =
                                crate::file_channel::split_file_frames(&rest_stream);
                            if !file_kinds.is_empty() {
                                tracing::warn!(target: crate::file_channel::TARGET, count = file_kinds.len(),
                                    "dropping unexpected file frame on control connection");
                            }
                            let mut dispatcher = Dispatcher::new(&mut session);
                            dispatcher.feed(&rest_stream)
                        } else {
                            let mut dispatcher = Dispatcher::new(&mut session);
                            dispatcher.feed(&wire_buf)
                        }
                    };
                    // 对端发来 CtrlMsg::Pause / Resume 时同步投影到 StateBus（UI/托盘可见）。
                    let now_paused = session.is_paused();
                    if now_paused != prev_paused {
                        bus.report(|state| {
                            if matches!(state.conn, ConnState::Running { .. }) {
                                state.conn = ConnState::Running { paused: now_paused };
                            }
                        });
                        bus.flush();
                    }
                    if let Some(fatal) = &outcome.fatal {
                        break Err(anyhow::anyhow!("协议违规断开：{fatal}"));
                    }
                    if let Err(error) = apply_and_send(
                        &mut transport,
                        &mut sink,
                        &outcome.actions,
                        &mut out_buf,
                        &bus,
                    )
                    .await
                    {
                        break Err(error);
                    }
                    // 位置模型校准（11-24，R2）：保持原位切入（`preserve_cursor=1`，
                    // 无落点 warp）后，位置模型为虚拟的后端（uinput）把真实光标
                    // 定位回其虚拟位置——否则回切判定基于一个与真实光标无关的
                    // 虚构位置。上方动作已应用完毕（`SwitchRequest` 的 ReleaseAll
                    // 在前一帧、EnterScreen 在本帧，分两次循环迭代），校准时序
                    // 正确。位置模型即真实光标的后端默认无操作；失败只告警，不
                    // 打断会话（error-handling.md 规则 4）。
                    if is_preserved_entry(&outcome.actions)
                        && let Err(error) = sink.resync_cursor()
                    {
                        tracing::warn!(target: "session::rt", %error,
                            "cursor resync failed on preserved entry");
                    }
                    // 释放落点缓存（11-22）：受控态产出的 WarpPointer（收帧
                    // 路径上只有边缘回切——热键回主控的落点在热键分支剥离并
                    // 改写为切入锚点，11-24）换算成全局点缓存，suppress=false
                    // 拍在重关联后重放（重关联会覆盖落点，见
                    // pending_release_warp）。
                    //
                    // 回切行程补偿（11-24，R8；docs/03 §5 回切第 3 条）：三段位移在
                    // 回切时本来会丢失，全部加到落点上——① 工作机顶边期间被屏幕
                    // 边界截掉的推进量（随回报带回，`Notice::EdgeReturnedToHost`）；
                    // ② 最后转发的一批若在工作机采样之后才到，没算进触发回切的
                    // 那条回报（在途批）；③ 触发后到本地输入恢复之间被本地拦截的
                    // 位移（下方排空的尾批）。落点夹回屏内（四周留
                    // `EDGE_RETURN_INSET`）。
                    //
                    // 排空后立即翻拍：关闭本地输入拦截不再等下一个输入拍（≤10ms）
                    // ——先把捕获队列里翻拍前被本地拦截的事件排空（位移计入③；
                    // 事件仍过按键位图与热键过滤，只是不转发），随即翻拍并在
                    // 重关联之后重放贴缘基点，补偿量由回放队列在后续输入拍
                    // 逐拍补入（平滑回放）。翻拍之后的新事件原生送达本机。
                    #[cfg(feature = "macos")]
                    if last_suppress
                        && let Some(landing) = edge_return_of(&outcome.actions)
                    {
                        let in_flight = in_flight_batch(last_sent_batch.take(), Instant::now());
                        let mut drained_sum = (0.0, 0.0);
                        if let Some(capture) = capture.as_mut() {
                            use xcontrol_core::sink::InputSource as _;
                            let mut drained = Vec::new();
                            capture.poll(&mut drained);
                            drained_sum = sum_mouse_deltas(&drained);
                            absorb_unforwarded_events(
                                &drained,
                                &mut capture_filter,
                                &hotkey_tx,
                                &mut mouse_buttons,
                                &mut mouse_buttons_down,
                                &mut session,
                            );
                        }
                        let travel = (
                            landing.report_travel.0 + in_flight.0 + drained_sum.0,
                            landing.report_travel.1 + in_flight.1 + drained_sum.1,
                        );
                        // 平滑回放（11-25 第二轮，R11）：落点取**未补偿**的贴缘基点
                        // （翻拍后重放的就是它），补偿量（夹取后的终点 − 基点）切成
                        // 2ms 微步，交给专用线程高频回放——不等输入拍（10ms 一拍
                        // 的"6 大步"实测仍不顺滑：每步 20 点依然是跳）。失败只告警
                        // ——回放是观感优化，不打断输入路径。
                        let base_release = crate::edge::release_warp_point(
                            &local_rects,
                            landing.screen,
                            landing.x,
                            landing.y,
                        );
                        pending_release_warp = base_release;
                        cursor_replay = replay_slices(
                            crate::edge::compensated_release_point(
                                &local_rects,
                                landing.screen,
                                landing.x,
                                landing.y,
                                travel,
                            ),
                            base_release,
                        );
                        tracing::debug!(target: "app::edge",
                            report = ?landing.report_travel,
                            in_flight = ?in_flight,
                            drained = ?drained_sum,
                            landing = ?pending_release_warp,
                            replay_steps = cursor_replay.len(),
                            replay_total = ?cursor_replay
                                .iter()
                                .fold((0.0, 0.0), |(x, y), &(dx, dy)| (x + dx, y + dy)),
                            "edge return landing compensated");
                        if let Some(capture) = capture.as_ref() {
                            // 控制关系已终结 → want = false：翻拍并以补偿落点重放。
                            // 正常路径下 control_dir 已是 None；万一同一批动作里
                            // 又建立了新的控制关系，这里按其现值对账（不翻拍）。
                            reconcile_local_input_suppress(
                                capture,
                                &mut pending_release_warp,
                                &mut last_suppress,
                                session.control_dir() == ControlDir::LocalControlsPeer,
                            );
                        }
                        if last_suppress {
                            // 未翻拍（仍在受控）：本次的释放落点作废，不留给下一次
                            // 释放重放；回放队列同理清空。
                            pending_release_warp = None;
                            cursor_replay.clear();
                        } else {
                            // 已翻拍（正常路径）：取消旧回放后交给专用线程高频回放。
                            if let Some(prev) = replay_cancel.take() {
                                prev.store(true, std::sync::atomic::Ordering::Release);
                            }
                            replay_cancel = spawn_cursor_replay(std::mem::take(&mut cursor_replay));
                        }
                    }
                    consume_notices(&session, &outcome.actions, &bus);
                    // M5 布局协商接线（docs/02 §4.2）：布局类通知只随帧到达——
                    // Host 协商完成 → 装配 + 下发（出站动作立即发送）；Client 收
                    // Layout → 安装 ScreenId → 本机屏映射表。
                    let (followups, targets) = {
                        let cfg = locked_layout(config);
                        crate::layout_rt::handle_layout_notices(
                            &mut session,
                            &outcome.actions,
                            &identity_for_layout,
                            local_layout.as_ref(),
                            &cfg,
                        )
                    };
                    if !targets.is_empty() {
                        slave_targets = targets;
                    }
                    if !followups.is_empty()
                        && let Err(error) = apply_and_send(
                            &mut transport,
                            &mut sink,
                            &followups,
                            &mut out_buf,
                            &bus,
                        )
                        .await
                    {
                        break Err(error);
                    }
                }
                Err(error) => {
                    // net 层错误（流错位/解密失败）：快照投影由循环尾部
                    // report_session_error 承载，tracing 留痕由调用方循环尾部
                    // warn 承载（主控 accept 循环 / 从机两条客户端循环）——
                    // 逐帧【观测】dump 已移除（11-21 实测反馈）。
                    break Err(disconnect_error("收帧失败", &error));
                }
            },

            // 心跳判定（会话内部按 SystemClock 判定 ping/判死）。
            _ = ticker.tick() => {
                let actions = {
                    let mut dispatcher = Dispatcher::new(&mut session);
                    match dispatcher.on_timer() {
                        Ok(actions) => actions,
                        Err(error) => break Err(anyhow::anyhow!("Timer 事件被拒：{error}")),
                    }
                };
                if let Err(error) =
                    apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus).await
                {
                    break Err(error);
                }
                consume_notices(&session, &actions, &bus);
            },

            // UI / 托盘命令。
            command = rx_cmd.recv() => match command {
                Some(CoreCommand::Pause) | Some(CoreCommand::Resume) => {
                    let paused = matches!(command, Some(CoreCommand::Pause));
                    let actions = run_local(
                        &mut session,
                        if paused { LocalCmd::Pause } else { LocalCmd::Resume },
                    );
                    if let Err(error) =
                        apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus)
                            .await
                    {
                        break Err(error);
                    }
                    let actual_paused = session.is_paused();
                    bus.report(|state| {
                        if matches!(state.conn, ConnState::Running { .. }) {
                            state.conn = ConnState::Running { paused: actual_paused };
                        }
                    });
                    bus.flush();
                }
                Some(CoreCommand::Disconnect) => {
                    let actions = run_local(&mut session, LocalCmd::Quit);
                    if let Err(error) =
                        apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus)
                            .await
                    {
                        break Err(error);
                    }
                    consume_notices(&session, &actions, &bus);
                }
                Some(CoreCommand::QuitApp) => {
                    let actions = run_local(&mut session, LocalCmd::Quit);
                    if let Err(error) =
                        apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus)
                            .await
                    {
                        tracing::warn!(target: "session::rt", %error,
                            "failed to send Quit frame on shutdown");
                    }
                    consume_notices(&session, &actions, &bus);
                    break Ok(SessionEnd::Quit);
                }
                Some(CoreCommand::SecurityCodeRotated) => {
                    tracing::info!(target: "session::rt",
                        "security code rotated; closing session to reconnect");
                    let actions = run_local(&mut session, LocalCmd::Quit);
                    if let Err(error) =
                        apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus)
                            .await
                    {
                        tracing::warn!(target: "session::rt", %error,
                            "failed to send Quit frame on security code rotation");
                    }
                    consume_notices(&session, &actions, &bus);
                    break Ok(SessionEnd::ConfigReload);
                }
                // 运行时配置更新（11-18-m4-ui，docs/06 §4.1）：会话内到达 → 写
                // 共享单元 + 日志级别立即；会话不中断。
                // 11-21 实测反馈（反馈 3/4）：热键/映射**即时热更新**——编译新表
                // 原位替换（热键匹配表/映射规则，被动捕获架构无 OS 重注册；win/
                // x11 平台注册源重建），失败保留旧表留痕。
                // M5 例外（docs/06 §4.1 layout 行）：`[layout]` 段 Host 会话内
                // 即时重装配 + 重新下发（协商完成后才可执行；未协商时空动作，
                // 握手时按会话快照装配）。
                Some(CoreCommand::RuntimeConfigUpdate(new_config)) => {
                    let delta = store_runtime_config(config, &new_config);
                    if delta.code_ref_changed {
                        // 换码协议（docs/07 §3.3）：会话内改码 → 本会话立即断开
                        //（对端收 Quit 信令；supervisor 收 ConfigReload 后按新码
                        // 重派生 PSK 重建运行时——旧会话一律不延续）。
                        tracing::info!(target: "session::rt",
                            "security code changed; closing session to reconnect");
                        let actions = run_local(&mut session, LocalCmd::Quit);
                        if let Err(error) = apply_and_send(
                            &mut transport,
                            &mut sink,
                            &actions,
                            &mut out_buf,
                            &bus,
                        )
                        .await
                        {
                            tracing::warn!(target: "session::rt", %error,
                                "failed to send Quit frame on security code rotation");
                        }
                        consume_notices(&session, &actions, &bus);
                        break Ok(SessionEnd::ConfigReload);
                    }
                    // 热键/映射即时生效（11-21 反馈 3/4，docs/06 §4.1）：编译新
                    // 配置并原位替换运行中的匹配表/规则（详见 apply_hot_key_configs）。
                    apply_hot_key_configs(
                        &new_config,
                        &mut sink,
                        #[cfg(feature = "macos")]
                        &mut capture_filter,
                        &mut hotkey_source,
                    );
                    let updated_layout = locked_layout(config);
                    // 主控侧同步重建边缘传感器（布局改动会话内即时生效，docs/06 §4.1）。
                    if role == Role::Host {
                        edge = host_edge_sensor(DEFAULT_POLL_INTERVAL, &updated_layout.screens);
                    }
                    let (followups, targets) = crate::layout_rt::rebuild_and_publish(
                        &mut session,
                        &identity_for_layout,
                        local_layout.as_ref(),
                        &updated_layout,
                    );
                    if !targets.is_empty() {
                        slave_targets = targets;
                    }
                    if !followups.is_empty()
                        && let Err(error) = apply_and_send(
                            &mut transport,
                            &mut sink,
                            &followups,
                            &mut out_buf,
                            &bus,
                        )
                        .await
                    {
                        break Err(error);
                    }
                }
                // 托盘「切换角色」（FR-1.1）：优雅断开当前会话并上抛 RoleSwitch
                // ——accept/重连/发现循环各自让位，main.rs supervisor 翻转角色重建。
                Some(CoreCommand::ConfirmHost { instance_id }) => {
                    // 候选确认（FR-5.5）在会话内到达：会话已建立，确认语义属
                    // 发现循环——留痕忽略；持久化效果经 RuntimeConfigUpdate
                    // 的共享单元传播（下一轮发现循环读最新 confirmed_host）。
                    tracing::debug!(target: "session::rt", instance_id = %instance_id,
                        "ignoring host confirmation while session is active");
                }
                Some(CoreCommand::SwitchRole) => {
                    let actions = {
                        let mut dispatcher = Dispatcher::new(&mut session);
                        match dispatcher.on_local(LocalCmd::Quit) {
                            Ok(actions) => actions,
                            // 会话已断开（被拒）时无出站动作——切换继续（目标态
                            // 本就是"当前会话不存在"）。
                            Err(error) => {
                                tracing::warn!(target: "session::rt", %error,
                                    "Quit rejected during role switch");
                                Vec::new()
                            }
                        }
                    };
                    if let Err(error) =
                        apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus)
                            .await
                    {
                        tracing::warn!(target: "session::rt", %error,
                            "failed to send Quit frame during role switch");
                    }
                    break Ok(SessionEnd::RoleSwitch);
                }
                // 托盘在线从机子菜单「直接切换」（FR-2.5）：与热键 Next 的 Switch
                // 动作同门控语义（hotkey_rt::switch_allowed）。target = 在线从机序
                // 下标（托盘 M4 拓扑投影），经布局装配的全局 id 解析（docs/02 §4.2；
                // 越界回退原值 = 1.0 语义兼容）。
                Some(CoreCommand::TransferFiles) => {
                    trigger_transfer_files(config, &bus);
                }
                Some(CoreCommand::CancelFileTransfer) => {
                    crate::file_channel::lock_hub().request_cancel();
                }
                Some(CoreCommand::SwitchToSlave { target }) => {
                    let actions = if crate::hotkey_rt::switch_allowed(
                        session.state(),
                        session.control_dir(),
                    ) {
                        let target =
                            crate::layout_rt::resolve_slave_target(&slave_targets, target);
                        tracing::debug!(target: "app::hotkey", target,
                            "switching to client via tray");
                        run_local(&mut session, LocalCmd::Switch { target })
                    } else {
                        tracing::debug!(target: "app::hotkey", target,
                            "tray switch rejected by session gate");
                        Vec::new()
                    };
                    if let Err(error) =
                        apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus)
                            .await
                    {
                        break Err(error);
                    }
                    consume_notices(&session, &actions, &bus);
                }
                None => {
                    // 命令通道关闭（UI 侧已退出）：尽力优雅断开。Quit 被状态机
                    // 拒绝（会话已断开）则动作留空并记日志，不吞错。
                    let actions = {
                        let mut dispatcher = Dispatcher::new(&mut session);
                        match dispatcher.on_local(LocalCmd::Quit) {
                            Ok(actions) => actions,
                            Err(error) => {
                                tracing::warn!(target: "session::rt", %error, "Quit rejected by session state");
                                Vec::new()
                            }
                        }
                    };
                    if let Err(error) =
                        apply_and_send(&mut transport, &mut sink, &actions, &mut out_buf, &bus)
                            .await
                    {
                        break Err(error);
                    }
                    break Err(anyhow::anyhow!("命令通道关闭，会话退出"));
                }
            },

            // 边缘轮询（FR-2.1/2.2）：读光标 → 判定（含去抖）→ ControlDir/暂停
            // 门控 → 控制关系变化后 150ms 防抖（11-24）→ LocalCmd::EdgeCrossing。
            // 无传感器（非 macos/无屏/从机）时该分支永挂起（poll_edge_sensor 内
            // pending），零唤醒开销。
            hit = poll_edge_sensor(edge.as_mut(), &mut edge_ticker) => {
                if let Some(hit) = hit {
                    // 本机物理屏间移动 ≠ 切换（11-20 策略分层）：传感器机制层
                    // 返回一切邻居命中，本机屏（id < 本机屏数）的命中在此忽略
                    // ——正常多屏行为，只有外接从机屏（id ≥ 本机屏数）触发切换。
                    if usize::from(hit.target) < edge.as_ref().map_or(0, |sensor| sensor.local_screen_count()) {
                        continue;
                    }
                    // 判定顺序（11-24）：本机屏过滤 → 门控 → 防抖 → EdgeCrossing；
                    // 两类拒绝都走 debug 留痕（被拒命中不重发：传感器已闩锁，须回
                    // 内侧再推）。
                    if !edge_hit_allowed(session.state(), session.control_dir(), mouse_buttons_down) {
                        // 门控拒绝属常态（暂停/受控中贴边/鼠标键按下）：debug——
                        // 状态页/托盘已表达暂停态，info 级会在悬停边缘时刷屏
                        //（11-21 实测反馈）；按键门控 11-22 第三轮（拖拽中不切换）；
                        // 受控中一律拒绝 11-24（主控光标被锚定，受控期命中无有意
                        // 滑边——见 edge_hit_allowed 文档）。
                        tracing::debug!(target: "app::edge", target = hit.target,
                            edge = ?hit.edge, control_dir = ?session.control_dir(), mouse_buttons_down,
                            "edge hit ignored by gate");
                    } else if !edge_dead_time_elapsed(control_changed_at, Instant::now()) {
                        // 防抖窗内（控制关系变化后不足 150ms）：防回切落点贴缘时
                        // 快速甩动造成的回弹（docs/03 §5 死区）。
                        tracing::debug!(target: "app::edge", target = hit.target,
                            edge = ?hit.edge, "edge hit debounced");
                    } else {
                        tracing::debug!(target: "app::edge", target = hit.target,
                            edge = ?hit.edge, ratio = hit.ratio, "edge crossing triggered");
                        let actions = {
                            let mut dispatcher = Dispatcher::new(&mut session);
                            // 门控已保证 Running 才进入；被拒属防御分支：记日志
                            // 跳过不断连（error-handling.md 规则 4，不打断实时路径）。
                            match dispatcher.on_local(LocalCmd::EdgeCrossing {
                                target: hit.target,
                                edge: hit.edge,
                                ratio: hit.ratio,
                            }) {
                                Ok(actions) => actions,
                                Err(error) => {
                                    tracing::warn!(target: "app::edge", %error,
                                        "EdgeCrossing rejected by session state");
                                    Vec::new()
                                }
                            }
                        };
                        if let Err(error) = apply_and_send(
                            &mut transport,
                            &mut sink,
                            &actions,
                            &mut out_buf,
                            &bus,
                        )
                        .await
                        {
                            break Err(error);
                        }
                    }
                }
            },

            // 受控光标回报（双向边缘回切，11-21 反馈 5；docs/03 §5）：被控方按
            // 10ms 节拍（11-24 起，原 50ms）采样本机光标 → 归一化 → MouseMoveAbs
            // 出站回报——判定
            // （外侧边极值 + 同向武装）与回切决策全在主控状态机。采样双路径
            // （11-22 修复轮）：mac 走 rects 快照 + CG 查询（现行路径不动），
            // Linux/其他平台走注入 sink 查询（cursor_normalized——此前 Linux
            // 被控从不回报、主控回切等不到数据的根因）。未受控/采样失败 →
            // 本拍跳过（回报是纯观测面，任何失败不打断会话，error-handling.md
            // 规则 4）。
            _ = report_ticker.tick(), if controlled_sampling => {
                if session.control_dir() == ControlDir::PeerControlsLocal {
                    #[cfg(feature = "macos")]
                    let sampled = sample_controlled_cursor(&session, controlled_rects.as_deref());
                    // 非 macos：sink 链只读查询（无实现的实现返回默认 None →
                    // 本拍跳过——回报分支零动作）。
                    #[cfg(not(feature = "macos"))]
                    let sampled = sink.cursor_normalized();
                    if let Some((x, y)) = sampled {
                        let actions =
                            run_local(&mut session, LocalCmd::ReportControlledCursor { x, y });
                        if !actions.is_empty()
                            && let Err(error) = apply_and_send(
                                &mut transport,
                                &mut sink,
                                &actions,
                                &mut out_buf,
                                &bus,
                            )
                            .await
                        {
                            break Err(error);
                        }
                    }
                }
            },

            // 会话输入抽头（FR-2.5/2.x）：平台热键源 drain + mac 主控捕获流
            // 热键识别/转发。全非阻塞（poll/drain 无事件即返回）。
            _ = input_ticker.tick() => {
                // 捕获源自动恢复（11-24，R9；docs/05 §1.3）：macOS 主控的捕获源只在
                // 会话装配时创建一次，未授权辅助功能时创建失败（热键识别与捕获
                // 转发停用）——此前授权后必须重启应用或重建会话。此处每
                // `CAPTURE_RETRY_INTERVAL` 静默查询一次授权状态（`prompt=false`，
                // 不弹系统框），已授权即重建捕获源，后续输入拍照常消费。仅 Host
                // （从机不建捕获源）且 `capture` 缺席时探测。
                //
                // 恢复前先解除名义上的受控态（11-25）：未授权期间没有捕获源，但
                // 边缘传感器不需要权限——主控仍可靠它切入（`LocalControlsPeer`，
                // 本地输入照常、只是不转发）。捕获源一恢复，本拍随后的对账就会
                // 打开本地输入拦截并把键鼠转发给工作机，而用户并没有在此刻发起
                // 切换。所以先经 `ReleaseControl` 释放（`ReleaseAll` 与
                // `LeaveScreen` 照常下发，落点 warp 剥离、光标不动），再重建
                // （纯决策 `capture_recovery_step`：共享暂停中推迟到恢复之后）。
                //
                // 重建失败的告警退避（11-25）：已授权但启动持续失败时每秒重试
                // 一次，告警首次立即、之后至多 `CAPTURE_FAILURE_LOG_INTERVAL` 一条
                // （纯函数 `capture_failure_log_due`）；恢复成功 `info!` 一次。
                #[cfg(feature = "macos")]
                if role == Role::Host
                    && capture.is_none()
                    && capture_probe_due(capture_probe_at, Instant::now())
                {
                    capture_probe_at = Some(Instant::now());
                    // 未授权：静默返回（每秒一条"仍未授权"只是噪音，启动引导已
                    // 留痕）。已授权才往下走。
                    if xcontrol_input::check_accessibility(false).is_granted() {
                        match capture_recovery_step(session.control_dir(), session.is_paused()) {
                            // 共享暂停中且名义上受控：对端此刻拒收全部输入帧
                            // （LeaveScreen 会被丢弃，控制关系在两端失配）——本拍
                            // 不重建，恢复之后的下个探测间隔再走"释放 + 重建"。
                            // 暂停期间捕获源缺席，本就什么都不转发。
                            CaptureRecoveryStep::DeferWhilePaused => {
                                tracing::debug!(target: "session::rt",
                                    "deferring capture rebuild until session resumes");
                            }
                            step => {
                                if step == CaptureRecoveryStep::ReleaseThenRebuild {
                                    let actions =
                                        release_control_before_capture_recovery(&mut session);
                                    if !actions.is_empty() {
                                        if let Err(error) = apply_and_send(
                                            &mut transport,
                                            &mut sink,
                                            &actions,
                                            &mut out_buf,
                                            &bus,
                                        )
                                        .await
                                        {
                                            break Err(error);
                                        }
                                        consume_notices(&session, &actions, &bus);
                                        tracing::debug!(target: "session::rt",
                                            "released control before rebuilding capture source");
                                    }
                                }
                                rebuild_capture_source(&mut capture, &mut capture_failure_logged_at);
                            }
                        }
                    }
                }

                // 平台注册源（win/x11）→ 路由通道。
                let mut hits = Vec::new();
                hotkey_source.drain(&mut hits);
                for id in hits {
                    tracing::debug!(target: "app::hotkey", hotkey = id.label(),
                        source = "platform", "platform hotkey triggered");
                    let _ = hotkey_tx.send(id);
                }

                // mac 主控捕获流（FR-2.5 捕获层识别 + FR-2.x 转发链）。
                #[cfg(feature = "macos")]
                if let Some(capture) = capture.as_mut() {
                    use xcontrol_core::sink::InputSource as _;
                    // 修饰键快照对齐（EnterScreen/LeaveScreen/ModifierSync 载荷
                    // 来源；仅变化时上报，Idle 状态恒被宽容忽略——转移表 Ignore）。
                    let mods_now = capture.mods();
                    if mods_now != last_local_mods {
                        last_local_mods = mods_now;
                        let mut dispatcher = Dispatcher::new(&mut session);
                        if let Err(error) = dispatcher.on_local(LocalCmd::LocalMods(mods_now)) {
                            tracing::warn!(target: "app::hotkey", %error, "LocalMods rejected by session state");
                        }
                    }
                    // 捕获 poll → 热键 filter → 命中路由 / 未命中转发（门控）。
                    let mut events = Vec::new();
                    capture.poll(&mut events);
                    // 鼠标按键位图跟踪（11-22 第三轮按键门控，docs/03 §5）：全部
                    // 事件先过位图（热键命中/丢弃的分支不影响物理按键观测——
                    // Down 置位/Up 清位，受控与未受控同一位图），任意键按下即
                    // 门控切入（edge 分支读 `mouse_buttons_down`）与回切
                    // （`LocalCmd::MouseButtons` 镜像进状态机，变化沿才发；
                    // Paused 照常更新——恢复后状态正确）。
                    for event in &events {
                        track_mouse_buttons(&mut mouse_buttons, event);
                    }
                    let now_mouse_down = mouse_buttons != 0;
                    if now_mouse_down != mouse_buttons_down {
                        mouse_buttons_down = now_mouse_down;
                        let mut dispatcher = Dispatcher::new(&mut session);
                        if let Err(error) =
                            dispatcher.on_local(LocalCmd::MouseButtons { any_down: now_mouse_down })
                        {
                            tracing::warn!(target: "session::rt", %error,
                                "MouseButtons rejected by session state");
                        }
                    }
                    let forward_ok = crate::hotkey_rt::capture_forward_allowed(
                        session.state(),
                        session.control_dir(),
                    );
                    // 受控吞本地输入（KVM 重定向语义，docs/06 §2）：ControlDir 变化
                    // 即同步 tap 的 suppress 开关（受控 Drop 本地执行；已转换仍转发）。
                    // 翻拍与释放落点重放的判定抽在 reconcile_local_input_suppress
                    // （11-24：边缘回切在收帧分支排空后立即翻拍，与本拍共用）。
                    let want_suppress =
                        session.control_dir() == ControlDir::LocalControlsPeer;
                    if want_suppress && let Some(prev) = replay_cancel.take() {
                        // 重新切入受控态：立即取消尚未结束的回切微步回放，防止干扰受控锚定。
                        prev.store(true, std::sync::atomic::Ordering::Release);
                    }
                    reconcile_local_input_suppress(
                        capture,
                        &mut pending_release_warp,
                        &mut last_suppress,
                        want_suppress,
                    );
                    // 回切行程回放（11-25，R11）：队列非空时每拍相对 warp 一步。
                    // 放在对账之后——已翻到受控（want_suppress）即停止回放：光标
                    // 已交还给受控锚定，回放不得再推动它。
                    // 回切行程回放（11-25 第二轮）：回切触发处已把队列交给专用
                    // 线程高频回放（spawn_cursor_replay），输入拍不再参与——
                    // 10ms 节拍的"6 大步"实测仍不顺滑。
                    // 受控光标维护（11-20 切入锚定；11-22 撞缘回锚**删除**）：
                    // 每拍 warp 回切入锚点——mac 光标冻结在切入处（macOS 指针
                    // 合成在 HID 层，Session tap 吞事件防不住光标移动；锚定
                    // warp 是"光标冻结"唯一可达实现——11-22 对照实验裁定）。
                    // 回锚的前提（受控 delta 随系统钳位断流）经实验证伪——
                    // 解关联后 HID 事件 delta 为硬件增量，无钳位无断供，回锚
                    // 与其可见跳变一并删除。物理位移全部转发从机。
                    if want_suppress {
                        capture.pin_cursor_to_anchor();
                    }
                    // 整拍合帧：批内所有出站事件一次 send（docs/02 §4.1 合帧精神，
                    // 防 10ms ticker 逐事件一包）。
                    let mut outbound: Vec<SessionAction> = Vec::new();
                    {
                        let mut dispatcher = Dispatcher::new(&mut session);
                        for event in events {
                            match capture_filter.feed(&event) {
                                FilterOutcome::Hit(id) => {
                                    if id == HotkeyId::ReceiveFiles && forward_ok {
                                        if let InputEvent::Key { code, .. } = event {
                                            forwarded_receive_key = Some(code);
                                        }
                                        tracing::debug!(
                                            target: "app::hotkey",
                                            hotkey = id.label(),
                                            "forwarding receive_files hotkey to controlled peer"
                                        );
                                        match dispatcher.on_local(LocalCmd::ForwardInput(event)) {
                                            Ok(actions) => outbound.extend(actions),
                                            Err(error) => tracing::warn!(
                                                target: "session::rt",
                                                %error,
                                                "ForwardInput rejected by session state"
                                            ),
                                        }
                                    } else {
                                        forwarded_receive_key = None;
                                        tracing::debug!(
                                            target: "app::hotkey",
                                            hotkey = id.label(),
                                            source = "capture",
                                            "hotkey triggered locally"
                                        );
                                        let _ = hotkey_tx.send(id);
                                    }
                                }
                                // 命中键尾巴：若刚放行了受控态的 receive_files，同步放行其抬起/重复事件。
                                FilterOutcome::HitTail => {
                                    if forward_ok
                                        && let Some(expected) = forwarded_receive_key
                                    {
                                        let matches_key = match event {
                                            InputEvent::Key { code, state } => {
                                                if code == expected
                                                    && state == xcontrol_proto::input::KeyState::Up
                                                {
                                                    forwarded_receive_key = None;
                                                }
                                                code == expected
                                            }
                                            InputEvent::KeyRepeat { code } => code == expected,
                                            _ => false,
                                        };
                                        if matches_key {
                                            match dispatcher.on_local(LocalCmd::ForwardInput(event))
                                            {
                                                Ok(actions) => outbound.extend(actions),
                                                Err(error) => tracing::warn!(
                                                    target: "session::rt",
                                                    %error,
                                                    "ForwardInput rejected by session state"
                                                ),
                                            }
                                        }
                                    }
                                }
                                // 未命中：门控放行 → 转发；门控拒绝（无人在控/
                                // 暂停）→ 丢弃（本机打字不外发）。
                                FilterOutcome::Forward => {
                                    if forward_ok {
                                        match dispatcher.on_local(LocalCmd::ForwardInput(event)) {
                                            Ok(actions) => outbound.extend(actions),
                                            Err(error) => tracing::warn!(
                                                target: "session::rt", %error,
                                                "ForwardInput rejected by session state"),
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // 在途批（11-24 回切行程补偿）：本批实际发出的 `MouseMoveRel`
                    // 之和——发出成功后连同发出时刻记下（下方 await 语句原样保留，
                    // 失败即 break，记录只发生在成功之后）。
                    let batch_move_sum = sum_mouse_deltas(outbound.iter().filter_map(|action| {
                        match action {
                            SessionAction::Send {
                                msg: xcontrol_core::session::Outbound::Input(event),
                                ..
                            } => Some(event),
                            _ => None,
                        }
                    }));
                    if !outbound.is_empty()
                        && let Err(error) = apply_and_send(
                            &mut transport,
                            &mut sink,
                            &outbound,
                            &mut out_buf,
                            &bus,
                        )
                        .await
                    {
                        break Err(error);
                    }
                    if !outbound.is_empty() {
                        last_sent_batch = Some((Instant::now(), batch_move_sum));
                    }
                }
            },

            // 会话期间新连接分派（host，docs/02 §0/§4.4 双连接）：异步 spawn 首帧窥探，
            // 绝不阻塞控制/输入热路径（300ms 窥探窗口完全脱离 select 循环），且在已有
            // pending_control 时仍持续接受剪贴板/文件通道重连。
            connection = poll_incoming(incoming.as_deref_mut()),
                if incoming.is_some() =>
            {
                let Some(connection) = connection else {
                    // Server 已停止（进程收尾路径）：本会话照常运行至自然断开。
                    continue;
                };
                let tx = classified_tx.clone();
                tokio::spawn(async move {
                    let class = crate::clip_channel::classify_incoming(
                        connection,
                        session_id,
                        clip_max_bytes,
                        crate::clip_channel::CLIP_BIND_PEEK_WINDOW,
                    )
                    .await;
                    if let Err(mpsc::error::SendError(dropped)) = tx.send(class).await {
                        match dropped {
                            crate::clip_channel::IncomingClass::ClipChannel(guard) => guard.close(),
                            crate::clip_channel::IncomingClass::FileChannel(guard) => guard.close(),
                            crate::clip_channel::IncomingClass::Control(mut conn) => {
                                conn.transport.shutdown().await;
                            }
                            crate::clip_channel::IncomingClass::Rejected => {}
                        }
                    }
                });
            },
            Some(class) = classified_rx.recv() => {
                match class {
                    crate::clip_channel::IncomingClass::ClipChannel(guard) => {
                        // 新通道优先：关闭旧通道（绑定唯一，docs/02 §4.4）。
                        if let Some(old) = clip_channel.replace(guard) {
                            old.close();
                        }
                    }
                    crate::clip_channel::IncomingClass::FileChannel(guard) => {
                        // 新文件通道优先：关闭旧通道（绑定唯一，docs/02 §4.6）。
                        if let Some(old) = file_channel.replace(guard) {
                            old.close();
                        }
                    }
                    crate::clip_channel::IncomingClass::Control(conn) => {
                        if pending_control.is_none() {
                            tracing::debug!(target: "session::rt", peer = %conn.peer,
                                "queued incoming control connection");
                            pending_control = Some(*conn);
                        } else {
                            tracing::debug!(target: "session::rt", peer = %conn.peer,
                                "dropping extra concurrent control connection");
                            let mut extra = *conn;
                            tokio::spawn(async move {
                                extra.transport.shutdown().await;
                            });
                        }
                    }
                    crate::clip_channel::IncomingClass::Rejected => {}
                }
            },

            // 热键路由（FR-2.5）：命中 → 角色语义 → 会话动作。主控切换目标 =
            // 布局装配的从机屏全局 id 序（M5，docs/02 §4.2；协商完成后非空——
            // 默认拓扑保证至少一条，空表 = 未协商，门控即拒绝）。
            Some(id) = hotkey_rx.recv() => {
                let action = match role {
                    Role::Host => crate::hotkey_rt::route_host(
                        id,
                        session.state(),
                        session.control_dir(),
                        &slave_targets,
                    ),
                    Role::Client => crate::hotkey_rt::route_slave(id, session.state()),
                };
                #[cfg_attr(not(feature = "macos"), allow(unused_mut))]
                let mut actions = match action {
                    HotkeyAction::Switch { target } => {
                        tracing::debug!(target: "app::hotkey", hotkey = id.label(), target,
                            "hotkey switch requested");
                        run_local(&mut session, LocalCmd::Switch { target })
                    }
                    HotkeyAction::ReleaseControl => {
                        tracing::debug!(target: "app::hotkey", hotkey = id.label(),
                            "hotkey returning control to host");
                        run_local(&mut session, LocalCmd::ReleaseControl)
                    }
                    HotkeyAction::SetPaused { paused } => {
                        tracing::info!(
                            target: "app::hotkey",
                            hotkey = id.label(),
                            paused,
                            "session pause toggled via hotkey"
                        );
                        run_local(
                            &mut session,
                            if paused {
                                LocalCmd::Pause
                            } else {
                                LocalCmd::Resume
                            },
                        )
                    }
                    HotkeyAction::TransferFiles => {
                        tracing::info!(
                            target: "app::hotkey",
                            hotkey = id.label(),
                            "file transfer triggered via hotkey"
                        );
                        trigger_transfer_files(config, &bus);
                        Vec::new()
                    }
                    HotkeyAction::None(reason) => {
                        tracing::debug!(
                            target: "app::hotkey",
                            hotkey = id.label(),
                            reason,
                            "hotkey ignored"
                        );
                        Vec::new()
                    }
                };
                // 热键回主控的落点 = 切入锚点（11-24，R4；docs/03 §4.6）：macOS
                // 主控受控期间光标锚定在切入处，core 序列里的落点 warp（主屏内侧
                // 0.5/0.6）会把光标从锚点拽到屏幕中央——有捕获源即剥离；suppress
                // 尚未翻开（`last_suppress`）时把锚点交给 suppress=false 拍，在
                // 重关联**之后**重放（重关联会把光标拉到物理鼠标位、覆盖此前执行
                // 的 warp——11-22 回切落点覆盖修复已验证的路径）。锚点不可得 →
                // 重放点为空，光标停物理鼠标位；suppress 尚未翻开 → 只剥离不重放。
                #[cfg(feature = "macos")]
                if matches!(action, HotkeyAction::ReleaseControl)
                    && let Some(capture) = capture.as_ref()
                {
                    let stripped = strip_home_warp(&mut actions);
                    apply_home_landing(
                        &mut pending_release_warp,
                        stripped,
                        last_suppress,
                        capture.anchor_point(),
                    );
                }
                if let Err(error) = apply_and_send(
                    &mut transport,
                    &mut sink,
                    &actions,
                    &mut out_buf,
                    &bus,
                )
                .await
                {
                    break Err(error);
                }
                if let HotkeyAction::SetPaused { paused } = action {
                    bus.report(|state| {
                        if matches!(state.conn, ConnState::Running { .. }) {
                            state.conn = ConnState::Running { paused };
                        }
                    });
                    bus.flush();
                }
                consume_notices(&session, &actions, &bus);
            },
        }

        // 终态检测：Notice::Disconnected 落地即收尾（ReleaseAll 已由动作应用执行）。
        if let SessionState::Disconnected(reason) = session.state() {
            let reason = describe_disconnect(reason);
            tracing::warn!(target: "session::rt", peer = %peer, "session disconnected: {reason}");
            bus.report(|state| {
                state.conn = ConnState::Disconnected {
                    reason: reason.clone(),
                }
            });
            bus.flush();
            break Ok(SessionEnd::SessionClosed);
        }
    };

    // 取消任何仍在运行的回切微步回放线程。
    #[cfg(feature = "macos")]
    if let Some(cancel) = replay_cancel.take() {
        cancel.store(true, std::sync::atomic::Ordering::Release);
    }
    // 受控态收尾复位（11-20）：会话以任何方式结束（断开/切换/换码/退出）都
    // 必须恢复本地输入与光标——否则断开后 mac 键鼠永久被吞、光标永久隐藏。
    // last_suppress=true = 会话内曾进入受控态（10ms 拍内跟随 ControlDir）。
    #[cfg(feature = "macos")]
    if last_suppress && let Some(capture) = capture.as_ref() {
        // 收尾传 None：异常断开时光标停物理鼠标位（用户手在哪就在哪，语义
        // 自然）——释放落点重放仅用于回切/热键回主控的正常路径。
        capture.set_suppress_local_input(false, None);
        tracing::debug!(target: "session::rt", "session teardown restored local input");
    }

    // 剪贴板通道收尾（11-21 双连接）：通道生命周期锚定控制会话——会话以任何
    // 方式结束都关闭通道（stop 信号 + abort；泵任务内未完成出站传输随运行时
    // drop 丢弃，watcher 线程随 Drop 退出）。暂存的控制连接交还 accept 循环。
    if let Some(guard) = file_channel.take() {
        guard.close();
    }
    crate::file_channel::lock_hub().reset_for_new_session();
    if let Some(guard) = clip_channel.take() {
        guard.close();
    }

    transport.shutdown().await;
    match result {
        Ok(end) => Ok((end, pending_control)),
        Err(error) => {
            report_session_error(&bus, &error);
            Err(error)
        }
    }
}

/// 平台注入 sink 工厂（11-20 生产接线修复：生产运行时曾恒用 RecordingInputSink——
/// 端到端测试断言到 mock 收到为止，最后一步从不落地 OS，FR-2.x 实机"没反应"根因）。
///
/// 优先级：wayland（uinput 内核级注入，KDE Wayland 实测）→ x11（XTEST）→
/// macos（CGEvent）→ windows（SendInput）；构造失败逐级回退，全败 → 记录型
/// sink + warn（输入管线不因平台错误中断，error-handling.md 规则 4）。
/// uinput ABS 轴标定 = [`UinputInjector::auto`]（wl_output 枚举真实分辨率，
/// 11-22 边缘回切修复轮替换 (1920,1080) 硬编码——实机 4K 屏下硬编码使
/// delta 粒度粗一倍；探测不可用走 1920×1080 兜底 + warn）。相对移动
/// 与边缘进入（ratio 0/1）不受标定值影响。
#[must_use]
pub(super) fn build_platform_sink() -> Box<dyn InputSink + Send> {
    #[cfg(feature = "wayland")]
    if let Ok(sink) = xcontrol_input::UinputInjector::auto() {
        tracing::debug!(target: "session::rt", backend = "uinput", "platform input injector ready");
        return Box::new(sink);
    } else {
        tracing::warn!(target: "session::rt", "uinput injector unavailable (check /dev/uinput permissions); falling back");
    }
    #[cfg(feature = "x11")]
    if let Ok(sink) = xcontrol_input::X11Injector::new() {
        tracing::debug!(target: "session::rt", backend = "xtest", "platform input injector ready");
        return Box::new(sink);
    }
    #[cfg(feature = "macos")]
    if let Ok(sink) = xcontrol_input::MacInjector::new() {
        tracing::debug!(target: "session::rt", backend = "cgevent", "platform input injector ready");
        return Box::new(sink);
    } else {
        tracing::warn!(target: "session::rt", "macOS injector unavailable (check Accessibility permission); falling back");
    }
    #[cfg(feature = "windows")]
    if let Ok(sink) = xcontrol_input::WinInjector::new() {
        tracing::debug!(target: "session::rt", backend = "sendinput", "platform input injector ready");
        return Box::new(sink);
    }
    tracing::warn!(target: "session::rt",
        "no platform input injector available; falling back to recording sink");
    Box::new(RecordingInputSink::new())
}

/// keymap 配置 → 会话注入 sink（映射引擎 + 平台 sink 包装；FR-3.x 接线点）。
///
/// 规则编译失败降级恒等并告警——config 校验应已拦截坏规则名，此处防御
/// （输入管线不因映射配置错误中断，error-handling.md 规则 4）。
pub(super) fn build_mapping_sink(
    keymap: &KeymapConfig,
    inner: Box<dyn InputSink + Send>,
) -> MappingSink<Box<dyn InputSink + Send>> {
    let engine = match MappingEngine::new(&keymap.preset, &keymap.rules, keymap.passthrough) {
        Ok(engine) => engine,
        Err(error) => {
            tracing::warn!(target: "session::rt", %error,
                "failed to compile keymap rules; falling back to identity");
            MappingEngine::identity()
        }
    };
    MappingSink::new(engine, inner)
}

/// 热键/映射即时生效（11-21 实测反馈 3/4，docs/06 §4.1 生效时点表热键/keymap
/// 行）：会话内收到 `RuntimeConfigUpdate` 后把新配置编译并**原位替换**运行中
/// 的检测面——
///
/// ```text
/// 新 [hotkeys] ─编译→ HotkeySet ─┬→ HotkeyFilterSink（从机注入前过滤，全平台）
///                                ├→ HotkeyFilter（mac 主控捕获流识别）
///                                └→ PlatformHotkeySource::update（win/x11
///                                   OS 注册路径——重建注册；mac 无注册源）
/// 新 [keymap]  ─编译→ set_rules → MappingSink（注入改写规则热替换）
/// ```
///
/// 编译失败语义：热键 = 保留旧表 + 告警（下会话构造点会重试新配置）；映射 =
/// `set_rules` 内部保证旧规则原样 + 告警。任一路径都不中断输入管线
/// （error-handling.md 规则 4）。被动捕获架构（mac CGEventTap ListenOnly /
/// Linux XRecord 全量捕获 + core 层匹配）无 grab 重注册需求——替换匹配表即生效。
pub(super) fn apply_hot_key_configs<S: InputSink>(
    config: &Config,
    sink: &mut HotkeyFilterSink<MappingSink<S>>,
    #[cfg(feature = "macos")] capture_filter: &mut HotkeyFilter,
    hotkey_source: &mut crate::hotkey_rt::PlatformHotkeySource,
) {
    // 热键表（FR-2.5）。
    match HotkeySet::from_config(&config.hotkeys) {
        Ok(set) => {
            sink.set_hotkeys(set.clone());
            #[cfg(feature = "macos")]
            capture_filter.set_hotkeys(set.clone());
            hotkey_source.update(&set);
            tracing::debug!(target: "app::hotkey",
                next = %config.hotkeys.next, prev = %config.hotkeys.prev,
                back_to_host = %config.hotkeys.back_to_host, pause = %config.hotkeys.pause,
                "hotkeys hot-reloaded");
        }
        Err(error) => {
            tracing::warn!(target: "app::hotkey", %error,
                "failed to hot-reload hotkeys; keeping previous bindings");
        }
    }
    // 映射规则（FR-3.x；编译失败由 set_rules 保持旧规则原样）。
    if let Err(error) = sink.inner_mut().set_rules(
        &config.keymap.preset,
        &config.keymap.rules,
        config.keymap.passthrough,
    ) {
        tracing::warn!(target: "session::rt", %error,
            "failed to hot-reload keymap; keeping previous rules");
    } else {
        tracing::debug!(target: "session::rt", preset = %config.keymap.preset,
            passthrough = config.keymap.passthrough,
            "keymap hot-reloaded");
    }
}

/// 触发接收对端挂起的文件清单（托盘与全局热键共用同一入口与确认阈值门控）。
fn trigger_transfer_files(config: &SharedConfig, bus: &Arc<StateBus>) {
    // 严守锁序：先读 config 锁再获取 FileHub 锁，杜绝 ABBA 死锁。
    let fallback_threshold = {
        let cfg = config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cfg.file_transfer.confirm_threshold_bytes
    };
    let mut hub = crate::file_channel::lock_hub();
    let total = hub.pending().map_or(0, |slot| slot.total_bytes);
    let threshold = hub
        .limits()
        .map_or(fallback_threshold, |l| l.confirm_threshold_bytes);
    if total > threshold && !hub.confirm_armed() {
        hub.arm_confirm();
        drop(hub);
        bus.report(|state| {
            state.last_error = Some(xcontrol_i18n::tr("file.confirm_threshold_hint").to_owned());
        });
        bus.flush();
    } else {
        hub.disarm_confirm();
        hub.request_pull_all_pending();
    }
}

/// 本地命令执行（实时路径容错形态，error-handling.md 规则 4）：被状态机拒绝
/// 记日志跳过（返回空动作），不中断会话循环——与 edge 分支的拒绝处理同构。
pub(super) fn run_local<C: xcontrol_core::clock::Clock>(
    session: &mut Session<C>,
    cmd: LocalCmd,
) -> Vec<SessionAction> {
    let mut dispatcher = Dispatcher::new(session);
    match dispatcher.on_local(cmd) {
        Ok(actions) => actions,
        Err(error) => {
            tracing::warn!(target: "session::rt", %error, "local command rejected by session state");
            Vec::new()
        }
    }
}

/// 受控光标回报观察（探针，11-22 修复轮）：扫描解密明文流的完整帧，解出
/// `MouseMoveAbs`（kind 0x04）反向回报，按 1/s 节流 info 打印归一化值。
/// 回报在 core 层被消化为回切判定输入（无注入、无动作产出）——本函数是
/// 唯一的到达观测面；回报只进不出的"静默面"此前无法从日志分辨"没来"与
/// "来了但判定不触发"。解析面 [`scan_controlled_report`] 纯函数可单测。
///
/// 防御：帧解析失败/半帧 → 停止扫描（后续字节仍照常喂 dispatcher——本函数
/// 只读观察，不影响喂入流）；`last_logged` 节流 1/s 防刷屏。
pub(super) fn observe_controlled_reports(stream: &[u8], last_logged: &mut Option<Instant>) {
    let Some((screen, x, y)) = scan_controlled_report(stream) else {
        return;
    };
    let now = Instant::now();
    if last_logged.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1)) {
        *last_logged = Some(now);
        tracing::debug!(target: "app::edge", screen, x, y,
            "controlled cursor position sample");
    }
}

/// 扫描明文流中**最后一条** `MouseMoveAbs` 回报（纯函数；观察探针的解析面）。
///
/// 帧边界解析失败/半帧/未知 kind → 该处停止（与 split_clip_frames 同款防御：
/// 收到的是完整报文，解析失败属不可能事件，剩余字节交 dispatcher 判定）。
#[must_use]
pub(super) fn scan_controlled_report(stream: &[u8]) -> Option<(ScreenId, f32, f32)> {
    use xcontrol_proto::frame::{FRAME_HEADER_LEN, decode_frame};
    let mut rest = stream;
    let mut latest: Option<(ScreenId, f32, f32)> = None;
    while rest.len() >= FRAME_HEADER_LEN {
        let Ok(frame) = decode_frame(rest) else {
            break;
        };
        let total = frame.total_len();
        if total == 0 {
            break; // 解析器防御：零长度不推进（防死循环；不可能事件）
        }
        if let Ok(Some(InputEvent::MouseMoveAbs { screen, x, y })) =
            InputEvent::decode(frame.header.kind, frame.payload)
        {
            latest = Some((screen, x, y));
        }
        rest = &rest[total..];
    }
    latest
}

/// 零分配快速扫描明文帧流：检查是否包含任何剪贴板域或文件域帧。
/// 正常控制/输入流量不含这两类帧，可直接零拷贝传入 `Dispatcher::feed`。
pub(super) fn has_clip_or_file_frame(stream: &[u8]) -> bool {
    use xcontrol_proto::frame::{FRAME_HEADER_LEN, decode_frame, is_clip_kind, is_file_kind};
    let mut rest = stream;
    while rest.len() >= FRAME_HEADER_LEN {
        let Ok(frame) = decode_frame(rest) else {
            return false;
        };
        if is_clip_kind(frame.header.kind) || is_file_kind(frame.header.kind) {
            return true;
        }
        let total = frame.total_len();
        if total == 0 || total > rest.len() {
            return false;
        }
        rest = &rest[total..];
    }
    false
}

/// 出站动作应用 + 发送（逐帧独立发送，复用 `out_buf` 消除逐帧堆分配）。
///
/// `sink` 泛型接收（[`MappingSink`] 包装后仍是同一 trait 实现链——映射改写在
/// sink 边界内完成，调用方无感知；泛型而非 `dyn` 是因为 sink 持有跨 `.await`，
/// tokio 多线程执行域要求 `Send`）。
pub(super) async fn apply_and_send<S: InputSink>(
    transport: &mut TcpTransport,
    sink: &mut S,
    actions: &[SessionAction],
    out_buf: &mut Vec<u8>,
    bus: &Arc<StateBus>,
) -> anyhow::Result<()> {
    out_buf.clear();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut input_sent: u64 = 0;
    let report = apply_actions(actions, sink, &mut |seq, msg| {
        if matches!(msg, xcontrol_core::session::Outbound::Input(_)) {
            input_sent += 1;
        }
        let start = out_buf.len();
        if let Err(error) = msg.encode_frame_into(seq, out_buf) {
            out_buf.truncate(start);
            tracing::warn!(target: "session::rt", %error, "failed to encode outbound frame");
            return;
        }
        ranges.push((start, out_buf.len()));
    });
    if report.injected > 0 || input_sent > 0 {
        bus.report(|state| {
            state.events_in += report.injected as u64;
            state.events_out += input_sent;
        });
    }
    for (start, end) in ranges {
        if let Err(error) = transport.send(&out_buf[start..end]).await {
            return Err(disconnect_error("发送失败", &error));
        }
        bus.report(|state| state.packets_out += 1);
    }
    Ok(())
}

/// Notice 消费：协商完成上报快照 + 切换信令日志（Sink/Send 之外的对外可见
/// 事件）。切换通知（FR-2.5 热键信令握手）仅日志留痕——控制转移完成（Ack 后
/// 的 EnterScreen 选点）属 M5 布局语义，见 hotkey_rt 模块文档。
pub(super) fn consume_notices(
    session: &Session<SystemClock>,
    actions: &[SessionAction],
    bus: &Arc<StateBus>,
) {
    for action in actions {
        match action {
            SessionAction::Notice(Notice::HandshakeComplete { minor, .. }) => {
                let peer_name = session.peer_name().map(str::to_owned);
                // 文件域协商门控基线（docs/02 §4.6）：minor ≥ 2 才允许文件通道。
                crate::file_channel::lock_hub().set_session_minor(*minor);
                tracing::info!(target: "session::rt", minor, "protocol negotiated; session running");
                bus.report(|state| {
                    state.conn = ConnState::Running { paused: false };
                    state.last_error = None;
                    state.host_candidates.clear();
                    if let Some(peer_name) = peer_name {
                        state.peer_name = Some(peer_name);
                    }
                });
                bus.flush();
            }
            SessionAction::Notice(Notice::SwitchRequested { target }) => {
                tracing::debug!(target: "app::hotkey", target,
                    "peer requested switch to local screen");
            }
            SessionAction::Notice(Notice::SwitchResult { target, ok }) => {
                tracing::debug!(target: "app::hotkey", target, ok,
                    "received SwitchAck from peer");
            }
            SessionAction::Notice(Notice::EdgeReturnedToHost { target, overflow }) => {
                tracing::debug!(target: "app::edge", target, ?overflow,
                    "edge return to host triggered");
            }
            _ => {}
        }
    }
}

/// 断开错误归一（文案不含安全码/派生值）。
pub(super) fn disconnect_error(context: &str, error: &NetError) -> anyhow::Error {
    match error {
        NetError::Closed => anyhow::anyhow!("{context}：对端已关闭连接"),
        NetError::DecryptFailed => anyhow::anyhow!("{context}：解密失败（流错位，协议违规）"),
        NetError::FrameInvalid => anyhow::anyhow!("{context}：帧格式违规"),
        NetError::IoFailed => anyhow::anyhow!("{context}：网络 I/O 错误"),
        NetError::HandshakeFailed => anyhow::anyhow!("{context}：安全码握手失败"),
        other => anyhow::anyhow!("{context}：{other}"),
    }
}

/// 断开原因的人类可读描述。
pub(super) fn describe_disconnect(reason: &DisconnectReason) -> String {
    match reason {
        DisconnectReason::Timeout => "心跳超时（9s 无帧）".to_owned(),
        DisconnectReason::VersionIncompatible => "协议版本不兼容".to_owned(),
        DisconnectReason::ProtocolViolation => "协议违规".to_owned(),
        DisconnectReason::PeerError { code, msg } => format!("对端错误（{code:?}）：{msg}"),
        DisconnectReason::LocalQuit => "本端主动退出".to_owned(),
    }
}

/// 连接建立中快照（两入口共用）：清空旧会话的 peer_name / session_id_hex。
pub(super) fn set_connecting(bus: &Arc<StateBus>) {
    bus.report(|state| {
        state.conn = ConnState::Connecting;
        state.peer_name = None;
        state.session_id_hex = None;
    });
    bus.flush();
}

/// StateError → anyhow（本地命令/Timer 拒绝路径）。
pub(super) fn state_error(context: &str, error: StateError) -> anyhow::Error {
    anyhow::anyhow!("{context}：{error}")
}
