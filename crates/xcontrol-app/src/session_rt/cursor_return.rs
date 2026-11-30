//! 主控边缘穿越防抖、受控端光标采样、回切落点补偿与捕获源恢复辅助。

#[cfg(feature = "macos")]
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "macos")]
use tokio::sync::mpsc;
#[cfg(feature = "macos")]
use xcontrol_core::clock::SystemClock;
#[cfg(feature = "macos")]
use xcontrol_core::hotkey::{FilterOutcome, HotkeyFilter, HotkeyId};
#[cfg(feature = "macos")]
use xcontrol_core::route::Dispatcher;
use xcontrol_core::session::{ControlDir, LocalCmd, Notice, Session, SessionAction, SessionState};
use xcontrol_proto::input::{InputEvent, KeyState, MouseButton, ScreenId};

use super::drive::run_local;
use crate::edge::{EdgeHit, EdgeSensor};

/// 识别"保持原位切入"（11-24，R2；docs/03 §5 热键闭环，纯函数）：动作序列产出
/// [`Notice::EnteredControl`]（本机进入受控）且**不含**落点 warp——即
/// `EnterScreen{preserve_cursor=1}` 路径（热键/托盘切换：被控端光标留在切出时
/// 的位置）。边缘切入的序列含 `WarpPointer`（定位到进入点），不属此类。
///
/// 消费面：`drive_session` 收帧分支在动作应用成功后据此调用一次
/// [`InputSink::resync_cursor`]（位置模型校准）。
#[must_use]
pub(super) fn is_preserved_entry(actions: &[SessionAction]) -> bool {
    let entered = actions
        .iter()
        .any(|action| matches!(action, SessionAction::Notice(Notice::EnteredControl { .. })));
    let warped = actions
        .iter()
        .any(|action| matches!(action, SessionAction::WarpPointer { .. }));
    entered && !warped
}

/// 剥离动作序列里的落点 warp（11-24，R4 / design D8；纯函数）：热键回主控
/// （`ReleaseControl`）序列 = `ReleaseAll` + `LeaveScreen` + core 的落点 warp
/// （主屏内侧 0.5/0.6）。macOS 主控以切入锚点替换该落点——先剥离（否则下方
/// `apply_and_send` 会立即把光标从锚点拽到屏幕中央），锚点留到 suppress=false
/// 拍重放。返回是否剥离到（序列不含 warp = 状态机未产出回主控序列）。
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn strip_home_warp(actions: &mut Vec<SessionAction>) -> bool {
    let before = actions.len();
    actions.retain(|action| !matches!(action, SessionAction::WarpPointer { .. }));
    actions.len() != before
}

/// 热键回主控的落点重放判定（11-24，纯函数；[`strip_home_warp`] 的配套）：决定
/// 是否改写 suppress=false 拍的重放缓存 `pending`，以及改写成什么。
///
/// - 未剥离到（动作序列不含落点 warp）→ 不动；
/// - suppress 尚未翻开（`suppress_open == false`：接管后一个输入拍内就按了回
///   主控，没有翻拍可承接重放）→ 不动——只剥离，光标原地不动；
/// - 其余 → `pending` 置为 `anchor`：`Some` = 切入锚点（重关联后重放，光标
///   停在受控期间所见位置）；`None` = 锚点不可得（切入时光标查询失败）——
///   缓存清空，光标停物理鼠标位。
///
/// 返回是否改写了缓存。
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn apply_home_landing(
    pending: &mut Option<(f64, f64)>,
    stripped: bool,
    suppress_open: bool,
    anchor: Option<(f64, f64)>,
) -> bool {
    if !stripped || !suppress_open {
        return false;
    }
    *pending = anchor;
    true
}

// —— 回切行程补偿（11-24，R8 / AC10；design D13） ——

/// 边缘回切的落点素材（收帧动作序列解出）。
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) struct EdgeReturnLanding {
    /// core 落点 warp 的屏（本机 rects 下标）。
    pub(super) screen: ScreenId,
    /// core 落点 warp 的归一化 X（未含补偿）。
    pub(super) x: f32,
    /// core 落点 warp 的归一化 Y（未含补偿）。
    pub(super) y: f32,
    /// 回报段行程（[`Notice::EdgeReturnedToHost`] 的 `overflow`，主控点）。
    pub(super) report_travel: (f32, f32),
}

/// 从收帧动作序列识别**边缘回切**并取出落点素材（纯函数）：序列须同时含
/// [`Notice::EdgeReturnedToHost`]（回切的确凿标志——同批的 `WarpPointer` 就是它的
/// 环绕落点）与 `WarpPointer`；缺一不算（热键回主控的落点 warp 已在热键分支
/// 剥离，不会误入）。消费面：`drive_session` 收帧分支的落点补偿与立即翻拍。
#[must_use]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn edge_return_of(actions: &[SessionAction]) -> Option<EdgeReturnLanding> {
    let report_travel = actions.iter().find_map(|action| match action {
        SessionAction::Notice(Notice::EdgeReturnedToHost { overflow, .. }) => Some(*overflow),
        _ => None,
    })?;
    let (screen, x, y) = actions.iter().find_map(|action| match action {
        SessionAction::WarpPointer { screen, x, y } => Some((*screen, *x, *y)),
        _ => None,
    })?;
    Some(EdgeReturnLanding {
        screen,
        x,
        y,
        report_travel,
    })
}

/// 在途批窗口（design D13）：主控每 10ms 转发一批，工作机每 10ms 采样一次并回报。
/// 回切触发时（回报到达主控的时刻），距发出不足本窗口的那一批可能是在工作机
/// 采样**之后**才到并注入的——没算进触发回切的那条回报。窗口取往返时延量级
/// （局域网单程约 1ms，3ms 覆盖到约 1.5ms 单程）；一批之内至多一批落窗（批间隔
/// 10ms 远大于窗口）。宁多补不漏补：实际已计入的那批最多让落点多走一批的位移
/// （10ms 的移动量），漏补则落点停在中途。
pub(super) const IN_FLIGHT_WINDOW: Duration = Duration::from_millis(3);

/// 在途批判定（11-24，纯函数）：最近一次成功发出的批（发出时刻，批内鼠标位移
/// 和）中，发出时刻距 `now` 不足 [`IN_FLIGHT_WINDOW`] 的计入补偿，否则不计。
/// `None`（本会话尚未发出过批）→ `(0.0, 0.0)`。发出时刻晚于 `now`（不应出现）
/// 时 `Instant::duration_since` 饱和为零，不 panic。
#[must_use]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn in_flight_batch(last: Option<(Instant, (f32, f32))>, now: Instant) -> (f32, f32) {
    match last {
        Some((sent_at, sum)) if now.duration_since(sent_at) < IN_FLIGHT_WINDOW => sum,
        _ => (0.0, 0.0),
    }
}

/// 一批捕获/转发事件里的鼠标位移求和（11-24，纯函数）：逐条累加 `MouseMoveRel`
/// 的 `(dx, dy)`（主控点，符号与屏幕坐标轴同向），其余事件不计。
#[must_use]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn sum_mouse_deltas<'a>(events: impl IntoIterator<Item = &'a InputEvent>) -> (f32, f32) {
    let (mut dx, mut dy) = (0.0_f32, 0.0_f32);
    for event in events {
        if let InputEvent::MouseMoveRel {
            dx: event_dx,
            dy: event_dy,
        } = event
        {
            dx += *event_dx;
            dy += *event_dy;
        }
    }
    (dx, dy)
}

/// 高频微步回放（11-25 第二轮，R11；用户实测"6 步低频回放仍不顺滑"后改为
/// 惯性滑动式）：每步 2ms、匀速——积压行程是"被钳住之前正在发生的运动"，
/// 恢复交付时按原始速度分小步，每步只有 1 点上下，视觉上是连续运动而非跳变。
const RETURN_REPLAY_STEP: Duration = Duration::from_millis(2);

/// 单步的位移下限（点，防饿死）：行程极小时步长不至于小到无法感知；
/// 上限由总步数封顶推出（`RETURN_REPLAY_MAX_STEPS` × 步长 ≥ 行程）。
pub(super) const RETURN_REPLAY_MIN_STEP: f64 = 1.0;

/// 回放总步数上限（11-25 第二轮，R11）：总时长 = 步数 × [`RETURN_REPLAY_STEP`] ≤
/// 60ms。行程超出"原始速度 × 总时长"时，步长等比例放大（仍匀速——位移越大
/// 说明被钳住之前甩得越快，恢复交付也越快，方向一致）。
pub(super) const RETURN_REPLAY_MAX_STEPS: usize = 30;

/// 回放总时长（11-25 第二轮）：回放在这个量级内完成——原始速度由
/// "总位移 ÷ 本时长"定义，时长越长、回放越慢、越像惯性。
const RETURN_REPLAY_DURATION: Duration = Duration::from_millis(60);

/// 回切行程的回放切片（11-25；纯函数）：把"补偿终点 − 贴缘基点"的位移按
/// **匀速**切成微步（速度 = 总位移 ÷ [`RETURN_REPLAY_DURATION`]，即"被钳住之前
/// 那一下"的平均速度——快甩快回，慢推慢回）。三个约束同时成立：步数 ≤
/// [`RETURN_REPLAY_MAX_STEPS`]（总时长 ≤ 60ms）、单步 ≥ [`RETURN_REPLAY_MIN_STEP`]、
/// 各步之和恒等于总位移（望远镜求和，无舍入漂移）。
/// **逆序存放**——队列以 `pop()` 出步，弹出顺序即回放顺序。
///
/// 返回空队列（不回放）：终点或基点缺失（屏下标越界 / 非有限坐标）、总位移为零
/// 或非有限。
#[must_use]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn replay_slices(
    compensated: Option<(f64, f64)>,
    base: Option<(f64, f64)>,
) -> Vec<(f64, f64)> {
    let (Some((end_x, end_y)), Some((base_x, base_y))) = (compensated, base) else {
        return Vec::new();
    };
    let (total_x, total_y) = (end_x - base_x, end_y - base_y);
    if !total_x.is_finite() || !total_y.is_finite() || (total_x == 0.0 && total_y == 0.0) {
        return Vec::new();
    }
    let magnitude = (total_x * total_x + total_y * total_y).sqrt();
    if magnitude <= 0.0 {
        return Vec::new();
    }
    // 名义步长 = 原始速度 × 单步时长（快甩大步、慢推小步）；夹进 [MIN_STEP,
    // 行程/最大步数]——下限防饿死，上限同时封住步数（≤ MAX_STEPS）与总时长。
    let step_len = ((magnitude / RETURN_REPLAY_DURATION.as_secs_f64())
        * RETURN_REPLAY_STEP.as_secs_f64())
    .clamp(
        RETURN_REPLAY_MIN_STEP,
        (magnitude / RETURN_REPLAY_MAX_STEPS as f64).max(RETURN_REPLAY_MIN_STEP),
    );
    let steps = ((magnitude / step_len).ceil() as usize).clamp(1, RETURN_REPLAY_MAX_STEPS);
    let mut slices = Vec::with_capacity(steps);
    let mut reached = 0.0;
    for step in 1..=steps {
        let now = (step as f64 / steps as f64 * magnitude).min(magnitude);
        let t = now - reached;
        slices.push((total_x * (t / magnitude), total_y * (t / magnitude)));
        reached = now;
    }
    slices.reverse();
    slices
}

/// 回放消费线程（11-25 第二轮，R11）：每 [`RETURN_REPLAY_STEP`] 相对 warp 一步，
/// 队列空或收到取消信号即退出（生命周期 ≤ 60ms）。
/// 注意：`replay_slices` 逆序产出（原为 `pop()` 设计），故迭代时 `.rev()` 按正序回放。
#[cfg(feature = "macos")]
pub(super) fn spawn_cursor_replay(
    replay: Vec<(f64, f64)>,
) -> Option<Arc<std::sync::atomic::AtomicBool>> {
    if replay.is_empty() {
        return None;
    }
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_thread = Arc::clone(&cancel);
    let _ = std::thread::Builder::new()
        .name("xcontrol-return-replay".into())
        .spawn(move || {
            for (dx, dy) in replay.into_iter().rev() {
                if cancel_thread.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                if let Err(error) = xcontrol_input::shift_cursor(dx, dy) {
                    tracing::warn!(target: "app::edge", %error,
                        "cursor return replay aborted");
                    break;
                }
                std::thread::sleep(RETURN_REPLAY_STEP);
            }
        });
    Some(cancel)
}

/// 本地输入拦截开关对账 + 释放落点重放（11-24 自输入拍抽出，纯接线函数；边缘
/// 回切的"排空后立即翻拍"与输入拍两处共用——翻拍语义单一出处）。
///
/// `want_suppress`（= 当前是否受控中）与 `last_suppress`（tap 的现态）不同才动作：
///
/// - 翻到受控（`true`）：开本地输入拦截（`CaptureSource` 内部捕获锚点、解关联）；
/// - 翻回本地（`false`）：**释放落点重放**（11-22 回切落点覆盖修复）——重关联会把
///   光标拉到物理鼠标当前位置、覆盖此前执行的落点 warp，所以把缓存的落点
///   （`pending_release_warp`，边缘回切 = 补偿后的落点 / 热键回主控 = 切入锚点）
///   交给 `set_suppress_local_input` 在重关联**之后**重放；缓存为空 = 不做落点
///   定位，光标停物理鼠标位。
///
/// 状态一致时不动（幂等）：输入拍每 10ms 调一次，只有控制关系变化的那一拍翻拍。
#[cfg(feature = "macos")]
pub(super) fn reconcile_local_input_suppress(
    capture: &xcontrol_input::CaptureSource,
    pending_release_warp: &mut Option<(f64, f64)>,
    last_suppress: &mut bool,
    want_suppress: bool,
) {
    if want_suppress == *last_suppress {
        return;
    }
    let release_point = if want_suppress {
        None
    } else {
        pending_release_warp.take()
    };
    capture.set_suppress_local_input(want_suppress, release_point);
    tracing::debug!(target: "session::rt", suppress = want_suppress,
        "local input suppression updated");
    *last_suppress = want_suppress;
}

/// 回切触发后排空的那批捕获事件的善后（11-24，design D13；macOS 主控）：这些
/// 事件在翻拍前已被 tap 本地拦截（Drop），而控制关系已终结——**不转发**，但照常
/// 过两道与转发无关的面，语义与输入拍一致：
///
/// - 鼠标按键位图（切入门控读数 + 状态机回切门控的 `LocalCmd::MouseButtons`
///   镜像，变化沿才发）——位图不因排空而漏记一次按下/抬起；
/// - 捕获流热键过滤（命中 → 投路由通道；尾巴吞）——与不排空、留到下一输入拍
///   处理的结果相同（那时同样不转发），只是提前。
///
/// 鼠标位移之和由调用方经 [`sum_mouse_deltas`] 计入落点补偿，这里不消费。
#[cfg(feature = "macos")]
pub(super) fn absorb_unforwarded_events(
    events: &[InputEvent],
    capture_filter: &mut HotkeyFilter,
    hotkey_tx: &mpsc::UnboundedSender<HotkeyId>,
    mouse_buttons: &mut u8,
    mouse_buttons_down: &mut bool,
    session: &mut Session<SystemClock>,
) {
    for event in events {
        track_mouse_buttons(mouse_buttons, event);
    }
    let now_mouse_down = *mouse_buttons != 0;
    if now_mouse_down != *mouse_buttons_down {
        *mouse_buttons_down = now_mouse_down;
        let mut dispatcher = Dispatcher::new(session);
        if let Err(error) = dispatcher.on_local(LocalCmd::MouseButtons {
            any_down: now_mouse_down,
        }) {
            tracing::warn!(target: "session::rt", %error,
                "MouseButtons rejected by session state");
        }
    }
    for event in events {
        match capture_filter.feed(event) {
            FilterOutcome::Hit(id) => {
                tracing::debug!(target: "app::hotkey", hotkey = id.label(),
                    source = "capture", "hotkey triggered during drained capture batch");
                let _ = hotkey_tx.send(id);
            }
            FilterOutcome::HitTail => {}
            FilterOutcome::Forward => {}
        }
    }
}

/// 捕获源自动恢复的探测间隔（11-24，R9；design D15）：未授权期间每秒静默查询
/// 一次授权状态，授权后约 1s 内恢复。
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) const CAPTURE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// 捕获源恢复探测是否到期（11-24，纯函数）：距上次探测满
/// [`CAPTURE_RETRY_INTERVAL`]（或本会话尚未探测过）→ 到期。
#[must_use]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn capture_probe_due(last_probe: Option<Instant>, now: Instant) -> bool {
    last_probe.is_none_or(|at| now.duration_since(at) >= CAPTURE_RETRY_INTERVAL)
}

/// 捕获源重建失败告警的退避间隔（11-25）：**重试本身仍每秒一次**（恢复要快，
/// 未授权 → 已授权的转换、或一次性的启动失败都要尽快接上），只让**告警**退避
/// ——已授权但捕获源启动持续失败时，否则每个探测间隔一条。
pub(super) const CAPTURE_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// 捕获源重建失败是否该留一条告警（11-25，纯函数）：首次失败立即告警；此后距上次
/// 告警满 [`CAPTURE_FAILURE_LOG_INTERVAL`] 才再告警一次。`None` = 尚未告警过（或
/// 上次恢复成功后已复位）→ 到期。
#[must_use]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn capture_failure_log_due(last_logged: Option<Instant>, now: Instant) -> bool {
    last_logged.is_none_or(|at| now.duration_since(at) >= CAPTURE_FAILURE_LOG_INTERVAL)
}

/// 捕获源恢复前释放名义上的控制关系（11-25；macOS 主控，`drive_session` 输入拍的
/// 捕获源自动恢复调用）。未授权期间没有捕获源，但边缘传感器不需要权限——主控
/// 仍可靠它切入（`LocalControlsPeer`，本地输入照常、只是不转发）。授权后捕获源
/// 一恢复，同一拍的本地输入拦截与转发立即生效，键鼠被送到工作机，而用户并没有
/// 在此刻发起切换——所以恢复前先经 `ReleaseControl` 释放：`ReleaseAll` 与
/// `LeaveScreen` 照常产出，**落点 warp 剥离**（光标不动，做法同热键回主控的
/// [`strip_home_warp`]）。未被控（或状态机拒绝）时产出空序列，调用方不必发送。
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn release_control_before_capture_recovery<C: xcontrol_core::clock::Clock>(
    session: &mut Session<C>,
) -> Vec<SessionAction> {
    let mut actions = run_local(session, LocalCmd::ReleaseControl);
    strip_home_warp(&mut actions);
    actions
}

/// 捕获源自动恢复在重建之前要做的事（11-25；纯决策
/// [`capture_recovery_step`] 的结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) enum CaptureRecoveryStep {
    /// 未被控：直接重建。
    Rebuild,
    /// 名义上处于受控态：先释放控制关系（[`release_control_before_capture_recovery`]），
    /// 再重建。
    ReleaseThenRebuild,
    /// 名义上受控且**共享暂停中**：本拍不重建，推迟到恢复之后——暂停期间对端拒收
    /// 全部输入帧（`LeaveScreen` 会被丢弃，core `PausedReject`：拒帧不断连），
    /// 此时释放只会让两端控制状态失配；而捕获源仍缺席，暂停期间本就什么都不转发。
    DeferWhilePaused,
}

/// 捕获源自动恢复在重建之前要做的事（11-25，纯函数）：未被控直接重建；名义上受控
/// 先释放；名义上受控且共享暂停中推迟。
#[must_use]
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn capture_recovery_step(control_dir: ControlDir, paused: bool) -> CaptureRecoveryStep {
    match (control_dir == ControlDir::LocalControlsPeer, paused) {
        (false, _) => CaptureRecoveryStep::Rebuild,
        (true, false) => CaptureRecoveryStep::ReleaseThenRebuild,
        (true, true) => CaptureRecoveryStep::DeferWhilePaused,
    }
}

/// 重建主控捕获源并留痕（11-25；捕获源自动恢复用——调用方已确认辅助功能已授权、
/// 且名义上的受控态已解除或已推迟）：成功 → `info!` 一次、失败告警的退避复位；
/// 失败 → 告警按 [`capture_failure_log_due`] 退避（重试仍每个探测间隔一次）。
#[cfg(feature = "macos")]
pub(super) fn rebuild_capture_source(
    capture: &mut Option<xcontrol_input::CaptureSource>,
    failure_logged_at: &mut Option<Instant>,
) {
    match crate::hotkey_rt::try_host_capture_source() {
        Ok(source) => {
            *capture = Some(source);
            *failure_logged_at = None;
            tracing::info!(target: "session::rt",
                "host capture source recovered");
        }
        Err(error) => {
            if capture_failure_log_due(*failure_logged_at, Instant::now()) {
                *failure_logged_at = Some(Instant::now());
                tracing::warn!(
                    target: "session::rt",
                    %error,
                    "failed to rebuild host capture source; retrying silently"
                );
            }
        }
    }
}

/// 边缘命中是否允许上报（ControlDir 门控 + 暂停语义 + 按键门控，FR-2.1 + PRD
/// 收敛项 3 + 11-22 第三轮 + 11-24 死区落地）：仅 **Running 且未共享暂停、且
/// 无人在控、且无鼠标键按下**时允许。
///
/// - `control_dir == None`（11-24 收紧：原为 `!= PeerControlsLocal`，对
///   `LocalControlsPeer` 放行）：
///   - `PeerControlsLocal`（收到对端 `EnterScreen`，本机被控）→ 拒绝：被控中
///     本机光标不驱动切换；对端 `LeaveScreen` 复位 `ControlDir::None` 后恢复；
///   - `LocalControlsPeer`（本机已切出、正在控制对端）→ **拒绝**：受控期间
///     主控光标被锚定在切入处（macOS，docs/05 §1.2），不存在有意滑边；两次
///     锚定回拉之间光标会冲到屏边，被传感器命中后重复发出的 `EdgeCrossing`
///     会让状态机重发 `LeaveScreen` + `EnterScreen`——工作机光标被拉回进入
///     点、按键被释放、回切免疫窗被重置。原放行的理由是"受控中链式滑边"
///     （FR-2.2 的 M3 路由基础），链式切换尚未实现；将来若实现，应走显式
///     意图（热键/托盘），或只在光标能被真正冻结的平台上另开入口；
/// - `mouse_buttons_down`（11-22 第三轮，docs/03 §5）→ 拒绝：拖文件/拖滚动条
///   时滑到边缘被切换会中断拖拽——任意鼠标键按下不切入（上报被丢弃，传感
///   器已闩锁：松开后须回内侧再推，防按键释放瞬间残留贴边误触发）。热键切换
///   不经此判定面（用户明确意图不受限）；
/// - 共享暂停（FR-2.8）/非 Running（协商中/已断开）→ 拒绝：暂停下切换会
///   建立一条收端拒收输入帧的控制链，无意义。
#[must_use]
pub(super) fn edge_hit_allowed(
    state: &SessionState,
    control_dir: ControlDir,
    mouse_buttons_down: bool,
) -> bool {
    matches!(state, SessionState::Running { paused: false })
        && control_dir == ControlDir::None
        && !mouse_buttons_down
}

/// 控制关系变化后的切入防抖窗（11-24，docs/03 §5"死区"条款落地）：任意变化沿
/// （切入/回切/热键回主控/对端 LeaveScreen）之后本窗内的主控边缘命中一律忽略。
///
/// 背景：回切落点贴着主控屏缘（内缩 0.5%，mac 约 7.5pt），回切瞬间用户仍在朝
/// 同方向快速甩动——落点再一次触边会把刚回到的主控立即切回工作机（回弹）。
/// 传感器的去抖闩锁覆盖不了这一段（落点在严格内侧，闩锁已重新武装）。
pub(super) const EDGE_SWITCH_DEAD_TIME: Duration = Duration::from_millis(150);

/// 防抖窗是否已过（11-24，纯函数）：`control_changed_at` 为最近一次控制关系
/// 变化沿的时刻；距该沿不足 [`EDGE_SWITCH_DEAD_TIME`] → 未过（命中忽略），
/// 达到即过。`None` = 本会话尚未观测到变化沿（空闲常态）→ 恒过。
#[must_use]
pub(super) fn edge_dead_time_elapsed(control_changed_at: Option<Instant>, now: Instant) -> bool {
    control_changed_at.is_none_or(|changed| now.duration_since(changed) >= EDGE_SWITCH_DEAD_TIME)
}

/// 鼠标按键位图位（11-22 第三轮按键门控的跟踪面，docs/03 §5）：协议按钮
/// 枚举 → 位图位（任意键按下 = 位图非零）。位序与 docs/02 §4.2 button 表
/// wire 值同构（0=左、1=中、2=右、3=后退、4=前进——位图只用相对序，不传
/// 线）。runtime 调用点在 macos 门控块内（捕获源仅 mac Host）——非 macos
/// 编译面仅测试消费，豁免 dead_code。
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
#[must_use]
pub(super) fn mouse_button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1 << 0,
        MouseButton::Right => 1 << 1,
        MouseButton::Middle => 1 << 2,
        MouseButton::Back => 1 << 3,
        MouseButton::Forward => 1 << 4,
    }
}

/// 捕获流事件的鼠标按键位图推进（纯函数）：Down 置位 / Up 清位，多键任一
/// 按下即门控；非按键事件不改动位图。跟踪位置 = capture poll 消费处（tap
/// 全态透传——受控与未受控的事件都在此路过，同一位图覆盖切入〔未受控态
/// 判定〕与回切〔受控态判定〕两个门控面）。dead_code 豁免理由同上。
#[cfg_attr(not(feature = "macos"), allow(dead_code))]
pub(super) fn track_mouse_buttons(bits: &mut u8, event: &InputEvent) {
    if let InputEvent::MouseButton { button, state } = event {
        let bit = mouse_button_bit(*button);
        match state {
            KeyState::Down => *bits |= bit,
            KeyState::Up => *bits &= !bit,
        }
    }
}

/// 边缘轮询未来（select 分支体）：有传感器 → 等下一拍 → 读光标 + 判定；
/// 无传感器 → 永挂起（select 零唤醒）。
///
/// 每次循环重建该未来，ticker 状态在 `&mut Interval` 内跨拍保持（节奏稳定）；
/// 光标读取是 CG 快速查询（微秒级、非阻塞 I/O），无需 spawn_blocking。
pub(super) async fn poll_edge_sensor(
    sensor: Option<&mut EdgeSensor>,
    ticker: &mut tokio::time::Interval,
) -> Option<EdgeHit> {
    match sensor {
        Some(sensor) => {
            ticker.tick().await;
            sensor.poll_cursor()
        }
        None => std::future::pending().await,
    }
}

/// 受控光标采样（select 回报分支体，macos——采样面矩阵与主控边缘轮询一致，
/// docs/03 §5）：受控目标（全局 id）经映射表反查本机屏 → 平台光标查询 →
/// 容差带归一化。任一环节缺失（非被控 / 目标未映射 / 查询失败 / 光标不在
/// 受控屏）→ `None` 跳过本拍。
///
/// # Platform
///
/// - `macos`：[`xcontrol_input::cursor_location`]（CG 快速查询，无需辅助功能
///   权限）+ 会话启动时快照的本机显示矩形（`local_display_rects`）。
/// - 其余平台：本函数不编译——回报分支直接走注入 sink 查询
///   （[`InputSink::cursor_normalized`]，uinput ABS 域 / XQueryPointer，
///   11-22 边缘回切修复轮起；此前非 macos 恒 None = Linux 从机从不回报的
///   根因）。
#[must_use]
#[cfg(feature = "macos")]
pub(super) fn sample_controlled_cursor(
    session: &Session<SystemClock>,
    rects: Option<&[crate::edge::ScreenRect]>,
) -> Option<(f32, f32)> {
    let rects = rects?;
    let target = session.controlled_target()?;
    let local = session
        .screen_map()
        .iter()
        .find(|(global, _)| *global == target)
        .map(|&(_, local)| local)?;
    let point = xcontrol_input::cursor_location().ok()?;
    crate::edge::controlled_cursor_normalized(rects, local, point)
}
