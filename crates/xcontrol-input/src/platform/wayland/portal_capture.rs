//! Wayland InputCapture portal 捕获源（ashpd + reis EIS 接收端）。

use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use xcontrol_proto::input::{Axis, InputEvent, KeyState, Mods, MouseButton, ScreenEdge};
use xcontrol_proto::xkey::XKey;

use super::uinput::{evdev_to_mouse_button, evdev_to_xkey};
use super::{PortalInitError, portal_block_on, race_timeout};

// ============================================================
// §7 InputCapture portal 捕获源（docs/05 §4.1 首选捕获；InputSource 实现）
// ============================================================

/// 捕获会话控制命令（调用方 → 控制线程；非阻塞投递）。
#[derive(Debug, Clone, Copy)]
pub enum CaptureCmd {
    /// 释放控制（`edge` = 撞入方向；回位坐标按该方向自屏障**内侧偏 1px**，
    /// docs/05 §4.1 release 行）。
    Release {
        /// 撞入的边缘（决定回位偏移方向）。
        edge: ScreenEdge,
    },
    /// 暂停捕获（disable；GNOME 46 disable 后不可 re-enable 的坑位见 docs/05
    /// §8——恢复用新会话，控制线程对 re-enable 返回错误）。
    Disable,
    /// 恢复捕获（enable；GNOME 旧版可能失败——错误经日志留痕）。
    Enable,
}

/// InputCapture portal 捕获源。
///
/// 线程模型（与 [`PortalHotkeys`] 同骨架）：
/// - **控制线程**（`portal_block_on` 泵动）：会话建立（create_session →
///   connect_to_eis → zones → set_pointer_barriers → enable，全程受 `timeout`
///   管理授权对话框等待）→ 就绪握手 → select 循环（Activated/Deactivated/
///   Disabled 信号 + 控制命令）；
/// - **EIS 工作线程**（纯同步）：`ei_handshake_blocking(Receiver)` →
///   `SeatAdded` 时 bind 能力 → 事件转换（见下）→ `std::mpsc` 投递。
///
/// EIS 事件转换表（docs/05 §4.1 "cursor 位置流 → proto InputEvent"）：
///
/// | EiEvent | proto InputEvent |
/// | --- | --- |
/// | `PointerMotion{dx,dy}` | `MouseMoveRel` |
/// | `PointerMotionAbsolute{dx_absolute,dy_absolute}` | `MouseMoveAbs`（主 zone 归一化） |
/// | `KeyboardKey{key,state}`（key = Linux evdev 码） | `Key`（`evdev_to_xkey` 反查）|
/// | `Button{button,state}`（BTN 码） | `MouseButton` |
/// | `ScrollDiscrete{discrete_dx,discrete_dy}` | `Wheel`（整数格直通） |
/// | `ScrollDelta{dx,dy}` | `Wheel`（连续量近似格；docs/05 §4.1 注记） |
/// | `KeyboardModifiers` | mods 快照原子更新（键事件同源维护） |
///
/// # 已知限制（M5 范围）
///
/// - 绝对位置按 EIS `DeviceAdded.dimensions()` 归一化（缺席时 1920×1080 兜底）；
///   多 zone 屏幕布局协商（M5 布局收口）后由会话层映射。
/// - wlroots 无 portal → 构造失败即上层降级提示（[`CapabilityTable`] 是决策
///   入口，docs/06 §4）。
#[derive(Debug)]
pub struct PortalCaptureSource {
    rx: Receiver<InputEvent>,
    mods: std::sync::Arc<AtomicU8>,
    ctrl_tx: Option<tokio::sync::mpsc::UnboundedSender<CaptureCmd>>,
    stop: std::sync::Arc<AtomicBool>,
    control: Option<JoinHandle<()>>,
    eis: Option<JoinHandle<()>>,
}

impl PortalCaptureSource {
    /// 建立捕获会话（`timeout` = 授权等待上限）。
    ///
    /// Barriers：对每个 zone 的四条边缘各建一条（M5 单屏语义；多屏邻居边
    /// 筛选随布局协商收口——docs/05 §4.1 barrier 行）。被 compositor 拒绝的
    /// barrier 记日志不致命。
    ///
    /// # Errors
    /// [`PortalInitError`]：portal 失败 / 授权超时。
    pub fn start(timeout: Duration) -> Result<Self, PortalInitError> {
        let (event_tx, event_rx) = channel();
        let (fd_tx, fd_rx) = channel::<std::os::fd::OwnedFd>();
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<CaptureCmd>();
        let mut ctrl_rx = ctrl_rx;
        let (ready_tx, ready_rx) = channel::<Result<(), PortalInitError>>();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let mods = std::sync::Arc::new(AtomicU8::new(0));

        // —— EIS 工作线程（纯同步；先起，fd 由控制线程就绪后投递）——
        let stop_for_eis = std::sync::Arc::clone(&stop);
        let mods_for_eis = std::sync::Arc::clone(&mods);
        let eis = std::thread::Builder::new()
            .name("wayland-capture-eis".into())
            .spawn(move || {
                run_eis_receiver(fd_rx, &event_tx, &mods_for_eis, &stop_for_eis);
            })
            .map_err(|error| PortalInitError::portal("thread", error.to_string()))?;

        // —— 控制线程（portal DBus）——
        let stop_for_ctrl = std::sync::Arc::clone(&stop);
        let control = std::thread::Builder::new()
            .name("wayland-capture-portal".into())
            .spawn(move || {
                portal_block_on(async move {
                    use futures_util::{FutureExt, StreamExt};
                    // —— 会话建立（受 timeout 管）：async 块只跨边界返回**自有
                    //    值**（portal/session/fd）；信号流在同一外层 future 内
                    //    创建（borrow portal 不跨界——async future 的局部借用
                    //    跨 await 合法，跨函数边界才违规）。——
                    let setup = async {
                        let portal = ashpd::desktop::input_capture::InputCapture::new()
                            .await
                            .map_err(|error| ("proxy", error.to_string()))?;
                        let (session, _caps) = portal
                            .create_session(
                                None,
                                ashpd::desktop::input_capture::CreateSessionOptions::default()
                                    .set_capabilities(
                                        ashpd::desktop::input_capture::Capabilities::Keyboard
                                            | ashpd::desktop::input_capture::Capabilities::Pointer,
                                    ),
                            )
                            .await
                            .map_err(|error| ("create-session", error.to_string()))?;
                        let eis_fd = portal
                            .connect_to_eis(&session, Default::default())
                            .await
                            .map_err(|error| ("connect-to-eis", error.to_string()))?;
                        let zones = portal
                            .zones(&session, Default::default())
                            .await
                            .map_err(|error| ("zones", error.to_string()))?
                            .response()
                            .map_err(|error| ("zones-response", error.to_string()))?;
                        tracing::debug!(
                            target: "input::wayland",
                            zones = zones.regions().len(),
                            zone_set = zones.zone_set(),
                            "InputCapture zones received"
                        );
                        // 四边 barriers（每 zone 一组；BarrierID 从 1 起且非零）。
                        let mut barriers = Vec::new();
                        for region in zones.regions() {
                            let (x, y) = (region.x_offset(), region.y_offset());
                            let (w, h) = (
                                i32::try_from(region.width()).unwrap_or(i32::MAX),
                                i32::try_from(region.height()).unwrap_or(i32::MAX),
                            );
                            for position in [
                                ashpd::desktop::input_capture::BarrierPosition::new(x, y, x, y + h - 1),
                                ashpd::desktop::input_capture::BarrierPosition::new(x + w, y, x + w, y + h - 1),
                                ashpd::desktop::input_capture::BarrierPosition::new(x, y, x + w - 1, y),
                                ashpd::desktop::input_capture::BarrierPosition::new(x, y + h, x + w - 1, y + h),
                            ] {
                                let id = ashpd::desktop::input_capture::BarrierID::new(
                                    barriers.len() as u32 + 1,
                                )
                                .ok_or_else(|| ("barrier-id", "id 为零".to_owned()))?;
                                barriers.push(ashpd::desktop::input_capture::Barrier::new(id, position));
                            }
                        }
                        let set = portal
                            .set_pointer_barriers(&session, &barriers, zones.zone_set(), Default::default())
                            .await
                            .map_err(|error| ("set-pointer-barriers", error.to_string()))?
                            .response()
                            .map_err(|error| ("set-pointer-barriers-response", error.to_string()))?;
                        let failed = set.failed_barriers();
                        if !failed.is_empty() {
                            tracing::warn!(
                                target: "input::wayland",
                                failed = failed.len(),
                                "some InputCapture barriers rejected by compositor"
                            );
                        }
                        portal
                            .enable(&session, Default::default())
                            .await
                            .map_err(|error| ("enable", error.to_string()))?;
                        Ok::<_, (&'static str, String)>((portal, session, eis_fd))
                    };
                    let (portal, session, eis_fd) = match race_timeout(timeout, setup).await {
                        Ok(Ok(triple)) => triple,
                        Ok(Err((action, reason))) => {
                            let _ = ready_tx.send(Err(PortalInitError::portal(action, reason)));
                            stop_for_ctrl.store(true, Ordering::Release);
                            return;
                        }
                        Err(_) => {
                            let _ = ready_tx
                                .send(Err(PortalInitError::Timeout(timeout.as_secs_f64())));
                            stop_for_ctrl.store(true, Ordering::Release);
                            return;
                        }
                    };
                    // —— 信号流（同一 future 内创建；失败时关闭 session 防泄漏）——
                    let activated = match portal.receive_activated().await {
                        Ok(stream) => stream,
                        Err(error) => {
                            let _ = session.close().await;
                            let _ = ready_tx.send(Err(PortalInitError::portal(
                                "receive-activated",
                                error.to_string(),
                            )));
                            stop_for_ctrl.store(true, Ordering::Release);
                            return;
                        }
                    };
                    let deactivated = match portal.receive_deactivated().await {
                        Ok(stream) => stream,
                        Err(error) => {
                            let _ = session.close().await;
                            let _ = ready_tx.send(Err(PortalInitError::portal(
                                "receive-deactivated",
                                error.to_string(),
                            )));
                            stop_for_ctrl.store(true, Ordering::Release);
                            return;
                        }
                    };
                    let disabled = match portal.receive_disabled().await {
                        Ok(stream) => stream,
                        Err(error) => {
                            let _ = session.close().await;
                            let _ = ready_tx.send(Err(PortalInitError::portal(
                                "receive-disabled",
                                error.to_string(),
                            )));
                            stop_for_ctrl.store(true, Ordering::Release);
                            return;
                        }
                    };
                    if fd_tx.send(eis_fd).is_err() {
                        let _ = session.close().await;
                        let _ = ready_tx.send(Err(PortalInitError::portal(
                            "eis-thread",
                            "线程提前退出",
                        )));
                        stop_for_ctrl.store(true, Ordering::Release);
                        return;
                    }
                    if ready_tx.send(Ok(())).is_err() {
                        let _ = session.close().await;
                        stop_for_ctrl.store(true, Ordering::Release);
                        return;
                    }
                    // 最近一次激活（release 回位坐标来源；docs/05 §4.1）。
                    let mut last_activation: Option<(u32, (f32, f32))> = None;
                    let mut pinned_activated = std::pin::pin!(activated);
                    let mut pinned_deactivated = std::pin::pin!(deactivated);
                    let mut pinned_disabled = std::pin::pin!(disabled);
                    loop {
                        futures_util::select! {
                            item = pinned_activated.next().fuse() => match item {
                                Some(event) => {
                                    let id = event.activation_id().unwrap_or_default();
                                    let pos = event.cursor_position().unwrap_or((0.0, 0.0));
                                    tracing::debug!(
                                        target: "input::wayland",
                                        activation_id = id, cursor = ?pos,
                                        "InputCapture activated"
                                    );
                                    last_activation = Some((id, pos));
                                }
                                None => break,
                            },
                            item = pinned_deactivated.next().fuse() => match item {
                                Some(_) => {
                                    tracing::debug!(target: "input::wayland", "InputCapture deactivated");
                                    last_activation = None;
                                }
                                None => break,
                            },
                            item = pinned_disabled.next().fuse() => match item {
                                Some(_) => {
                                    tracing::warn!(target: "input::wayland", "InputCapture disabled by user or compositor");
                                }
                                None => break,
                            },
                            cmd = ctrl_rx.recv().fuse() => match cmd {
                                Some(CaptureCmd::Release { edge }) => {
                                    let Some((id, (x, y))) = last_activation else {
                                        tracing::debug!(target: "input::wayland", "ignoring InputCapture release with no active session");
                                        continue;
                                    };
                                    // 回位坐标：屏障内侧偏 1px（Wayland Y 轴向下递增：Top 内侧 = y+1，Bottom 内侧 = y-1）。
                                    let (rx, ry) = match edge {
                                        ScreenEdge::Left => (x + 1.0, y),
                                        ScreenEdge::Right => (x - 1.0, y),
                                        ScreenEdge::Top => (x, y + 1.0),
                                        ScreenEdge::Bottom => (x, y - 1.0),
                                    };
                                    let options = ashpd::desktop::input_capture::ReleaseOptions::default()
                                        .set_activation_id(id)
                                        .set_cursor_position((f64::from(rx), f64::from(ry)));
                                    if let Err(error) = portal.release(&session, options).await {
                                        tracing::warn!(target: "input::wayland", %error, "InputCapture release failed");
                                    }
                                    last_activation = None;
                                }
                                Some(CaptureCmd::Disable) => {
                                    if let Err(error) = portal.disable(&session, Default::default()).await {
                                        tracing::warn!(target: "input::wayland", %error, "InputCapture disable failed");
                                    }
                                }
                                Some(CaptureCmd::Enable) => {
                                    // GNOME 46 disable 后 re-enable 失败的坑位
                                    // （docs/05 §8）——KDE 6.7 支持，失败留日志。
                                    if let Err(error) = portal.enable(&session, Default::default()).await {
                                        tracing::warn!(target: "input::wayland", %error, "InputCapture re-enable failed");
                                    }
                                }
                                None => break,
                            },
                        }
                    }
                    stop_for_ctrl.store(true, Ordering::Release);
                    let _ = portal.disable(&session, Default::default()).await;
                    let _ = session.close().await;
                });
            })
            .map_err(|error| PortalInitError::portal("thread", error.to_string()))?;
        // 就绪握手。
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                rx: event_rx,
                mods,
                ctrl_tx: Some(ctrl_tx),
                stop,
                control: Some(control),
                eis: Some(eis),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::Release);
                let _ = control.join();
                let _ = eis.join();
                Err(error)
            }
            Err(recv_error) => Err(PortalInitError::portal(
                "thread",
                format!("捕获控制线程崩溃：{recv_error}"),
            )),
        }
    }

    /// 发送控制命令（非阻塞；满/关闭即丢弃并留日志）。
    fn send_cmd(&self, cmd: CaptureCmd) {
        if let Some(Err(error)) = self.ctrl_tx.as_ref().map(|tx| tx.send(cmd)) {
            tracing::debug!(target: "input::wayland", %error, "failed to send InputCapture control command");
        }
    }

    /// 释放控制回主控（受控侧边缘反向移动时由会话层调用）。
    pub fn release(&self, edge: ScreenEdge) {
        self.send_cmd(CaptureCmd::Release { edge });
    }

    /// 暂停捕获。
    pub fn disable(&self) {
        self.send_cmd(CaptureCmd::Disable);
    }

    /// 恢复捕获（GNOME 46 失败已文档化）。
    pub fn enable(&self) {
        self.send_cmd(CaptureCmd::Enable);
    }

    /// 停止（disable + close + 双线程 join）。
    ///
    /// # Errors
    /// [`PortalInitError::Portal`]：线程 join 失败。
    pub fn stop(mut self) -> Result<(), PortalInitError> {
        self.stop.store(true, Ordering::Release);
        self.ctrl_tx = None;
        let control_result = match self.control.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| PortalInitError::portal("join", "捕获控制线程 panic".to_owned())),
            None => Ok(()),
        };
        let eis_result = match self.eis.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| PortalInitError::portal("join", "EIS 工作线程 panic".to_owned())),
            None => Ok(()),
        };
        control_result.and(eis_result)
    }
}

impl Drop for PortalCaptureSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.ctrl_tx = None;
    }
}

impl crate::InputSource for PortalCaptureSource {
    fn poll(&mut self, out: &mut Vec<InputEvent>) {
        while let Ok(event) = self.rx.try_recv() {
            out.push(event);
        }
    }

    fn mods(&self) -> Mods {
        Mods::from_bits(u32::from(self.mods.load(Ordering::Acquire)))
    }
}

/// EIS 接收线程主循环（纯同步；fd 到达 → 握手 → 事件转换 → mpsc）。
fn run_eis_receiver(
    fd_rx: Receiver<std::os::fd::OwnedFd>,
    event_tx: &Sender<InputEvent>,
    mods: &AtomicU8,
    stop: &AtomicBool,
) {
    // 读超时 = 停机轮询节拍（50ms）：SO_RCVTIMEO 超时以 WouldBlock 冒出，
    // 每拍检查 stop 标志——不引入 rustix/libc 轮询面。
    let Ok(fd) = fd_rx.recv() else { return };
    let stream = std::os::unix::net::UnixStream::from(fd);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let context = match reis::ei::Context::new(stream) {
        Ok(context) => context,
        Err(error) => {
            tracing::error!(target: "input::wayland", %error, "failed to create EIS context");
            return;
        }
    };
    if context.flush().is_err() {
        tracing::error!(target: "input::wayland", "initial EIS flush failed");
        return;
    }
    let resp = match reis::handshake::ei_handshake_blocking(
        &context,
        "xcontrol-input",
        reis::ei::handshake::ContextType::Receiver,
    ) {
        Ok(resp) => resp,
        Err(error) => {
            tracing::error!(target: "input::wayland", %error, "EIS handshake failed");
            return;
        }
    };
    let mut converter = reis::event::EiEventConverter::new(&context, resp);
    loop {
        match context.read() {
            Ok(_read) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                continue;
            }
            Err(error) => {
                tracing::debug!(target: "input::wayland", %error, "EIS capture connection closed");
                break;
            }
        }
        let mut protocol_error = false;
        while let Some(result) = context.pending_event() {
            match result {
                reis::PendingRequestResult::Request(event) => {
                    if let Err(error) = converter.handle_event(event) {
                        tracing::warn!(target: "input::wayland", %error, "EIS event handling error");
                        protocol_error = true;
                        break;
                    }
                }
                reis::PendingRequestResult::ParseError(error) => {
                    tracing::warn!(target: "input::wayland", %error, "EIS protocol parse error");
                    protocol_error = true;
                    break;
                }
                reis::PendingRequestResult::InvalidObject(id) => {
                    tracing::warn!(target: "input::wayland", object = id, "EIS unknown object");
                    protocol_error = true;
                    break;
                }
            }
        }
        if protocol_error {
            break;
        }
        // 产出的事件逐条转换（回调纪律：查静态表 + 位运算 + mpsc）。
        let mut disconnect = false;
        while let Some(event) = converter.next_event() {
            match event {
                reis::event::EiEvent::SeatAdded(seat) => {
                    seat.seat.bind_capabilities(
                        reis::event::DeviceCapability::Pointer
                            | reis::event::DeviceCapability::PointerAbsolute
                            | reis::event::DeviceCapability::Keyboard
                            | reis::event::DeviceCapability::Scroll
                            | reis::event::DeviceCapability::Button,
                    );
                    if context.flush().is_err() {
                        disconnect = true;
                        break;
                    }
                }
                reis::event::EiEvent::DeviceAdded(device) => {
                    let dev = &device.device;
                    tracing::debug!(
                        target: "input::wayland",
                        name = dev.name().unwrap_or("?"),
                        dims = ?dev.dimensions(),
                        "EIS capture device ready"
                    );
                }
                reis::event::EiEvent::KeyboardKey(key_event) => {
                    let Some(xkey) = evdev_to_xkey(key_event.key) else {
                        tracing::debug!(
                            target: "input::wayland",
                            key = key_event.key,
                            "unmapped evdev keycode; skipping"
                        );
                        continue;
                    };
                    if let Some(mod_bit) = Mods::from_key(xkey) {
                        match key_event.state {
                            reis::ei::keyboard::KeyState::Press => {
                                mods.fetch_or(mod_bit.bits() as u8, Ordering::AcqRel);
                            }
                            reis::ei::keyboard::KeyState::Released => {
                                mods.fetch_and(!mod_bit.bits() as u8, Ordering::AcqRel);
                            }
                        }
                    }
                    let _ = event_tx.send(InputEvent::Key {
                        code: xkey,
                        state: match key_event.state {
                            reis::ei::keyboard::KeyState::Press => KeyState::Down,
                            reis::ei::keyboard::KeyState::Released => KeyState::Up,
                        },
                    });
                }
                reis::event::EiEvent::Button(button_event) => {
                    let Some(button) = evdev_to_mouse_button(button_event.button) else {
                        tracing::debug!(target: "input::wayland", btn = button_event.button, "unmapped evdev button; skipping");
                        continue;
                    };
                    let _ = event_tx.send(InputEvent::MouseButton {
                        button,
                        state: match button_event.state {
                            reis::ei::button::ButtonState::Press => KeyState::Down,
                            reis::ei::button::ButtonState::Released => KeyState::Up,
                        },
                    });
                }
                reis::event::EiEvent::PointerMotion(motion) => {
                    let _ = event_tx.send(InputEvent::MouseMoveRel {
                        dx: motion.dx,
                        dy: motion.dy,
                    });
                }
                reis::event::EiEvent::PointerMotionAbsolute(motion) => {
                    // 归一化：EIS 绝对坐标空间 = 设备 dimensions（缺席 1080p
                    // 兜底；M5 布局协商后由会话层修正映射）。
                    let (w, h) = dims_of(&motion.device);
                    let _ = event_tx.send(InputEvent::MouseMoveAbs {
                        screen: 0,
                        x: motion.dx_absolute / w,
                        y: motion.dy_absolute / h,
                    });
                }
                reis::event::EiEvent::ScrollDiscrete(scroll) => {
                    // 垂直轴：discrete_dy 正 = 上（wire 语义同向）。
                    if scroll.discrete_dy != 0 {
                        let _ = event_tx.send(InputEvent::Wheel {
                            axis: Axis::Vertical,
                            delta: scroll.discrete_dy as f32,
                        });
                    }
                    if scroll.discrete_dx != 0 {
                        let _ = event_tx.send(InputEvent::Wheel {
                            axis: Axis::Horizontal,
                            delta: scroll.discrete_dx as f32,
                        });
                    }
                }
                reis::event::EiEvent::ScrollDelta(scroll) => {
                    // 连续滚动量近似格（KWin 以像素值投递；docs/02 delta 允许
                    // 小数，直通保真）。
                    if scroll.dy.abs() > f32::EPSILON {
                        let _ = event_tx.send(InputEvent::Wheel {
                            axis: Axis::Vertical,
                            delta: scroll.dy,
                        });
                    }
                    if scroll.dx.abs() > f32::EPSILON {
                        let _ = event_tx.send(InputEvent::Wheel {
                            axis: Axis::Horizontal,
                            delta: scroll.dx,
                        });
                    }
                }
                reis::event::EiEvent::KeyboardModifiers(_) => {
                    // mods 快照由键事件流维护（x11 后端同语义）；xkb 全量对齐
                    // 属 ModifierSync 周期（1s，docs/02 §4.2），M5 不引入 xkb。
                }
                reis::event::EiEvent::Disconnected(disconnected) => {
                    tracing::debug!(
                        target: "input::wayland",
                        reason = ?disconnected.reason,
                        "EIS disconnected"
                    );
                    disconnect = true;
                    break;
                }
                reis::event::EiEvent::Frame(_)
                | reis::event::EiEvent::DeviceRemoved(_)
                | reis::event::EiEvent::DevicePaused(_)
                | reis::event::EiEvent::DeviceResumed(_)
                | reis::event::EiEvent::SeatRemoved(_)
                | reis::event::EiEvent::DeviceStartEmulating(_)
                | reis::event::EiEvent::DeviceStopEmulating(_)
                | reis::event::EiEvent::ScrollStop(_)
                | reis::event::EiEvent::ScrollCancel(_)
                | reis::event::EiEvent::TouchDown(_)
                | reis::event::EiEvent::TouchUp(_)
                | reis::event::EiEvent::TouchMotion(_)
                | reis::event::EiEvent::TouchCancel(_)
                | reis::event::EiEvent::TextKeysym(_)
                | reis::event::EiEvent::TextUtf8(_) => {
                    // 触控/文本/帧事件 M5 不消费（能力协商不含 Touch）。
                }
            }
        }
        if disconnect || stop.load(Ordering::Acquire) {
            break;
        }
    }
}

/// EIS 设备的绝对坐标空间尺寸（缺席 1080p 兜底；除零防护）。
fn dims_of(device: &reis::event::Device) -> (f32, f32) {
    match device.dimensions() {
        Some((w, h)) if w > 0 && h > 0 => (w as f32, h as f32),
        _ => (1920.0, 1080.0),
    }
}
