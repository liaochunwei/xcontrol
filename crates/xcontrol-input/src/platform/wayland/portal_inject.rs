//! Wayland RemoteDesktop portal 注入器（ashpd + reis EIS 发送端；uinput 备选）。

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use xcontrol_core::sink::{InputSink, SinkError};
use xcontrol_proto::input::{Axis, InputEvent, KeyState, MouseButton, ScreenId};

use super::uinput::{mouse_button_to_evdev, xkey_to_evdev};
use super::{PortalInitError, portal_block_on, race_timeout};

// ============================================================
// §8 RemoteDesktop portal 注入器（docs/05 §4.1 备选；InputSink 实现）
// ============================================================

/// 注入命令（调用方 → EIS 工作线程；非阻塞投递）。
#[derive(Debug)]
enum InjectCmd {
    /// 注入一条事件（已映射到 evdev/BTN 语义）。
    Event(InjectEvent),
    /// 绝对定位（warp；zone 像素坐标）。
    Warp { x: f32, y: f32 },
    /// 结束（断开 EIS）。
    Stop,
}

/// EIS 发送侧的语义事件（键码已翻译为 Linux evdev/BTN 码）。
#[derive(Debug)]
enum InjectEvent {
    /// 键（evdev 码）。
    Key { code: u32, down: bool },
    /// 鼠标键（BTN 码）。
    Button { code: u32, down: bool },
    /// 相对移动。
    Motion { dx: f32, dy: f32 },
    /// 滚轮（离散格；[水平, 垂直]）。
    Wheel { horizontal: i32, vertical: i32 },
    /// Unicode 直发（EIS Text 接口；docs/05 §0 portal 注入行 CAP_UNICODE ✅）。
    Text { utf8: String },
}

/// RemoteDesktop portal 注入器（[`InputSink`]）。
///
/// 与 [`UinputInjector`] 的分工：portal 路径需要**用户在场授权一次**
/// （select_devices/start 弹对话框）+ restore token 免重复授权（docs/05 §6
/// wayland 从机行）；换来的是**不走 compositor 安全模型之外**的通道 + EIS
/// Text 接口的 Unicode 直发。授权后与 uinput 注入器同一 [`InputSink`] 面供
/// 会话层无感切换（docs/05 §4.1 注入行）。
///
/// 线程模型：控制线程（tokio）建立会话（受 `timeout` 管）→ fd 交 EIS 工作线程
/// （同步 Sender 握手：bind 能力 → `request_device` → 等 `DeviceAdded`）→
/// 命令循环（`blocking_recv`）逐条发送 + `frame()` 批次语义（每条注入 =
/// start_emulating → 事件 → frame → stop_emulating——libei 的逻辑批次约定，
/// compositor 端聚合处理）。
#[derive(Debug)]
pub struct PortalInjector {
    cmd_tx: Option<tokio::sync::mpsc::UnboundedSender<InjectCmd>>,
    screen_w: f64,
    screen_h: f64,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u16>,
    wheel_accum: [f32; 2],
    /// EIS Text 接口可用性（工作线程在设备协商后置位；初值 unknown=true，
    /// 已知不可用后 `Text` 注入直接返回 `Unsupported` 不排队）。
    text_supported: std::sync::Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    control: Option<JoinHandle<()>>,
    stop: std::sync::Arc<AtomicBool>,
}

impl PortalInjector {
    /// 建立 RemoteDesktop 注入会话（`timeout` = 授权等待上限；无人值守探测
    /// 传小值——授权对话框需用户在场）。
    ///
    /// # Errors
    /// [`PortalInitError`]：portal 失败 / 授权超时。
    pub fn start(screen_size: (u32, u32), timeout: Duration) -> Result<Self, PortalInitError> {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<InjectCmd>();
        let (fd_tx, fd_rx) = channel::<std::os::fd::OwnedFd>();
        let (ready_tx, ready_rx) = channel::<Result<(), PortalInitError>>();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let text_supported = std::sync::Arc::new(AtomicBool::new(true));

        // —— EIS 工作线程（同步 Sender）——
        let stop_for_eis = std::sync::Arc::clone(&stop);
        let text_for_eis = std::sync::Arc::clone(&text_supported);
        let worker = std::thread::Builder::new()
            .name("wayland-inject-eis".into())
            .spawn(move || {
                run_eis_sender(fd_rx, cmd_rx, &stop_for_eis, &text_for_eis);
            })
            .map_err(|error| PortalInitError::portal("thread", error.to_string()))?;

        // —— 控制线程（portal DBus）——
        let stop_for_ctrl = std::sync::Arc::clone(&stop);
        let control = std::thread::Builder::new()
            .name("wayland-inject-portal".into())
            .spawn(move || {
                portal_block_on(async move {
                    let setup = async {
                        let portal = ashpd::desktop::remote_desktop::RemoteDesktop::new()
                            .await
                            .map_err(|error| ("proxy", error.to_string()))?;
                        let devices = portal
                            .available_device_types()
                            .await
                            .map_err(|error| ("available-device-types", error.to_string()))?;
                        tracing::debug!(
                            target: "input::wayland",
                            portal_version = portal.version(),
                            devices = %devices,
                            "RemoteDesktop portal capabilities queried"
                        );
                        let session = portal
                            .create_session(Default::default())
                            .await
                            .map_err(|error| ("create-session", error.to_string()))?;
                        portal
                            .select_devices(
                                &session,
                                ashpd::desktop::remote_desktop::SelectDevicesOptions::default()
                                    .set_devices(
                                        ashpd::desktop::remote_desktop::DeviceType::Keyboard
                                            | ashpd::desktop::remote_desktop::DeviceType::Pointer,
                                    ),
                            )
                            .await
                            .map_err(|error| ("select-devices", error.to_string()))?
                            .response()
                            .map_err(|error| ("select-devices-response", error.to_string()))?;
                        // start = 授权对话框挂起点（无人值守超时处）。
                        portal
                            .start(&session, None, Default::default())
                            .await
                            .map_err(|error| ("start", error.to_string()))?
                            .response()
                            .map_err(|error| ("start-response", error.to_string()))?;
                        let eis_fd = portal
                            .connect_to_eis(&session, Default::default())
                            .await
                            .map_err(|error| ("connect-to-eis", error.to_string()))?;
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
                            let _ =
                                ready_tx.send(Err(PortalInitError::Timeout(timeout.as_secs_f64())));
                            stop_for_ctrl.store(true, Ordering::Release);
                            return;
                        }
                    };
                    if fd_tx.send(eis_fd).is_err() || ready_tx.send(Ok(())).is_err() {
                        let _ = session.close().await;
                        stop_for_ctrl.store(true, Ordering::Release);
                        return;
                    }
                    // 控制线程驻留会话生命周期（连接存活 = runtime 存活），
                    // Stop 时清理。
                    while !stop_for_ctrl.load(Ordering::Acquire) {
                        async_io::Timer::after(Duration::from_millis(200)).await;
                    }
                    let _ = session.close().await;
                    drop(portal);
                });
            })
            .map_err(|error| PortalInitError::portal("thread", error.to_string()))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                cmd_tx: Some(cmd_tx),
                screen_w: f64::from(screen_size.0.max(1)),
                screen_h: f64::from(screen_size.1.max(1)),
                pressed_keys: BTreeSet::new(),
                pressed_buttons: BTreeSet::new(),
                wheel_accum: [0.0; 2],
                text_supported,
                worker: Some(worker),
                control: Some(control),
                stop,
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                let _ = control.join();
                Err(error)
            }
            Err(recv_error) => Err(PortalInitError::portal(
                "thread",
                format!("注入控制线程崩溃：{recv_error}"),
            )),
        }
    }

    /// 投递命令（非阻塞；队列关闭即丢弃留日志——热路径背压策略）。
    fn queue(&self, cmd: InjectCmd) {
        if let Some(Err(error)) = self.cmd_tx.as_ref().map(|tx| tx.send(cmd)) {
            tracing::debug!(target: "input::wayland", %error, "failed to send RemoteDesktop inject command");
        }
    }
}

impl InputSink for PortalInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), SinkError> {
        match *event {
            InputEvent::Key { code, state } => {
                let Some(evdev_code) = xkey_to_evdev(code) else {
                    return Err(SinkError::Unsupported(
                        "键位无 evdev 翻译（portal 注入路径）",
                    ));
                };
                match state == KeyState::Down {
                    true => self.pressed_keys.insert(evdev_code),
                    false => self.pressed_keys.remove(&evdev_code),
                };
                self.queue(InjectCmd::Event(InjectEvent::Key {
                    code: u32::from(evdev_code),
                    down: state == KeyState::Down,
                }));
                Ok(())
            }
            InputEvent::KeyRepeat { code } => {
                let Some(evdev_code) = xkey_to_evdev(code) else {
                    return Err(SinkError::Unsupported(
                        "键位无 evdev 翻译（portal 注入路径）",
                    ));
                };
                self.pressed_keys.insert(evdev_code);
                self.queue(InjectCmd::Event(InjectEvent::Key {
                    code: u32::from(evdev_code),
                    down: true,
                }));
                Ok(())
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                self.queue(InjectCmd::Event(InjectEvent::Motion { dx, dy }));
                Ok(())
            }
            InputEvent::MouseMoveAbs { x, y, .. } => {
                self.queue(InjectCmd::Warp {
                    x: (f64::from(x) * self.screen_w) as f32,
                    y: (f64::from(y) * self.screen_h) as f32,
                });
                Ok(())
            }
            InputEvent::MouseButton { button, state } => {
                let btn = u32::from(mouse_button_to_evdev(button));
                match state == KeyState::Down {
                    true => self.pressed_buttons.insert(mouse_button_to_evdev(button)),
                    false => self.pressed_buttons.remove(&mouse_button_to_evdev(button)),
                };
                self.queue(InjectCmd::Event(InjectEvent::Button {
                    code: btn,
                    down: state == KeyState::Down,
                }));
                Ok(())
            }
            InputEvent::Wheel { axis, delta } => {
                let slot = match axis {
                    Axis::Vertical => 1,
                    Axis::Horizontal => 0,
                };
                self.wheel_accum[slot] += delta;
                let steps = self.wheel_accum[slot].trunc();
                if steps != 0.0 {
                    self.wheel_accum[slot] -= steps;
                    let (horizontal, vertical) = match axis {
                        Axis::Vertical => (0, steps as i32),
                        Axis::Horizontal => (steps as i32, 0),
                    };
                    self.queue(InjectCmd::Event(InjectEvent::Wheel {
                        horizontal,
                        vertical,
                    }));
                }
                Ok(())
            }
            InputEvent::Text { ref utf8 } => {
                if !self.text_supported.load(Ordering::Acquire) {
                    return Err(SinkError::Unsupported(
                        "RemoteDesktop 会话无 EIS Text 接口（Unicode 直发不可用）",
                    ));
                }
                self.queue(InjectCmd::Event(InjectEvent::Text { utf8: utf8.clone() }));
                Ok(())
            }
            InputEvent::EnterScreen { .. }
            | InputEvent::LeaveScreen { .. }
            | InputEvent::ModifierSync { .. }
            | InputEvent::SwitchRequest { .. }
            | InputEvent::SwitchAck { .. } => {
                Err(SinkError::Unsupported("会话控制事件不进入注入路径"))
            }
        }
    }

    fn warp(&mut self, screen: ScreenId, x: f32, y: f32) -> Result<(), SinkError> {
        let _ = screen; // 单 zone 语义（M5；多屏协商后由会话层换算）
        self.queue(InjectCmd::Warp {
            x: (f64::from(x) * self.screen_w) as f32,
            y: (f64::from(y) * self.screen_h) as f32,
        });
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), SinkError> {
        for code in std::mem::take(&mut self.pressed_keys) {
            self.queue(InjectCmd::Event(InjectEvent::Key {
                code: u32::from(code),
                down: false,
            }));
        }
        for code in std::mem::take(&mut self.pressed_buttons) {
            self.queue(InjectCmd::Event(InjectEvent::Button {
                code: u32::from(code),
                down: false,
            }));
        }
        Ok(())
    }
}

impl PortalInjector {
    /// 停止会话（断 EIS + 关会话 + 双线程 join）。
    ///
    /// # Errors
    /// [`PortalInitError::Portal`]：线程 join 失败。
    pub fn stop(mut self) -> Result<(), PortalInitError> {
        self.stop.store(true, Ordering::Release);
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(InjectCmd::Stop);
        }
        let worker_result = match self.worker.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| PortalInitError::portal("join", "注入 EIS 线程 panic".to_owned())),
            None => Ok(()),
        };
        let control_result = match self.control.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| PortalInitError::portal("join", "注入控制线程 panic".to_owned())),
            None => Ok(()),
        };
        worker_result.and(control_result)
    }
}

impl Drop for PortalInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
        self.stop.store(true, Ordering::Release);
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(InjectCmd::Stop);
        }
    }
}

/// EIS 发送线程（同步）：Sender 握手 → 设备协商 → 命令循环。
///
/// Sender 侧设备协商（协议语义，源码核实 reis 0.7.1）：`ei_seat.capability`
/// 事件给出 (interface, mask) 映射 → Done 后 `bind(mask 并集)` +
/// `request_device(mask 并集)` → 设备经 `ei_seat.device` 事件到达（高层
/// `EiEvent::DeviceAdded`）。高层 `Seat` 封装只暴露 `bind_capabilities`（其
/// capability_map 由 Capability 事件建立），**`request_device` 仅存在于裸
/// `ei::Seat` 代理**——本线程拦截 `ei::Event::Seat` 原样事件记录 (cap → mask)
/// 与 proto seat，bind/request_device 走裸代理（语义同高层 bind，文档化裁定）。
fn run_eis_sender(
    fd_rx: Receiver<std::os::fd::OwnedFd>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<InjectCmd>,
    stop: &AtomicBool,
    text_supported: &AtomicBool,
) {
    use reis::event::DeviceCapability;
    // 发送侧声明的能力集（含 Text 以在 compositor 支持时启用 Unicode 直发）。
    const WANTED: [DeviceCapability; 6] = [
        DeviceCapability::Keyboard,
        DeviceCapability::Pointer,
        DeviceCapability::PointerAbsolute,
        DeviceCapability::Scroll,
        DeviceCapability::Button,
        DeviceCapability::Text,
    ];
    let Ok(fd) = fd_rx.recv() else { return };
    let stream = std::os::unix::net::UnixStream::from(fd);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let context = match reis::ei::Context::new(stream) {
        Ok(context) => context,
        Err(error) => {
            tracing::error!(target: "input::wayland", %error, "failed to create EIS sender context");
            return;
        }
    };
    if context.flush().is_err() {
        return;
    }
    let resp = match reis::handshake::ei_handshake_blocking(
        &context,
        "xcontrol-input",
        reis::ei::handshake::ContextType::Sender,
    ) {
        Ok(resp) => resp,
        Err(error) => {
            tracing::error!(target: "input::wayland", %error, "EIS sender handshake failed");
            return;
        }
    };
    let last_serial = resp.serial;
    let mut converter = reis::event::EiEventConverter::new(&context, resp);
    // —— 设备协商循环：capability 映射 → bind + request_device → DeviceAdded ——
    let mut cap_masks: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut proto_seat: Option<reis::ei::Seat> = None;
    let mut device: Option<reis::event::Device> = None;
    let mut bound = false;
    let mut serial = last_serial;
    while device.is_none() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match context.read() {
            Ok(_) => {}
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(_) => {
                tracing::debug!(target: "input::wayland", "EIS sender disconnected during negotiation");
                return;
            }
        }
        let mut protocol_error = false;
        while let Some(result) = context.pending_event() {
            let event = match result {
                reis::PendingRequestResult::Request(event) => event,
                reis::PendingRequestResult::ParseError(error) => {
                    tracing::error!(target: "input::wayland", %error, "EIS sender protocol parse error");
                    protocol_error = true;
                    break;
                }
                reis::PendingRequestResult::InvalidObject(id) => {
                    tracing::error!(target: "input::wayland", object = id, "EIS sender unknown object");
                    protocol_error = true;
                    break;
                }
            };
            // 拦截 Seat 原始事件：记录 proto seat 与 (interface → mask)。
            if let reis::ei::Event::Seat(seat_proto, seat_event) = &event {
                proto_seat = Some(seat_proto.clone());
                if let reis::ei::seat::Event::Capability { mask, interface } = seat_event {
                    cap_masks.insert(interface.clone(), *mask);
                }
            }
            if let Err(error) = converter.handle_event(event) {
                tracing::error!(target: "input::wayland", %error, "EIS sender event handling error");
                protocol_error = true;
                break;
            }
        }
        if protocol_error {
            return;
        }
        while let Some(event) = converter.next_event() {
            match event {
                reis::event::EiEvent::SeatAdded(_) => {
                    // SeatAdded（= seat Done）：bind + request_device（裸代理）。
                    let Some(seat) = proto_seat.clone() else {
                        continue;
                    };
                    let mut union_mask = 0u64;
                    for cap in WANTED {
                        // reis 的 interface_name() 是 pub(crate)——按接口名常量
                        // 自行映射（ei.xml 固定命名，源码核实）。
                        let name = match cap {
                            DeviceCapability::Pointer => "ei_pointer",
                            DeviceCapability::PointerAbsolute => "ei_pointer_absolute",
                            DeviceCapability::Keyboard => "ei_keyboard",
                            DeviceCapability::Scroll => "ei_scroll",
                            DeviceCapability::Button => "ei_button",
                            DeviceCapability::Touch => "ei_touchscreen",
                            DeviceCapability::Text => "ei_text",
                        };
                        if let Some(mask) = cap_masks.get(name) {
                            union_mask |= mask;
                        }
                    }
                    if union_mask == 0 {
                        tracing::error!(target: "input::wayland", "EIS seat has no usable capabilities");
                        return;
                    }
                    seat.bind(union_mask);
                    seat.request_device(union_mask);
                    if context.flush().is_err() {
                        tracing::warn!(target: "input::wayland", "EIS sender flush failed during negotiation");
                        return;
                    }
                    bound = true;
                }
                reis::event::EiEvent::DeviceAdded(added) => {
                    let dev = &added.device;
                    tracing::debug!(
                        target: "input::wayland",
                        name = dev.name().unwrap_or("?"),
                        has_text = dev.has_capability(DeviceCapability::Text),
                        "EIS injection device ready"
                    );
                    device = Some(dev.clone());
                }
                reis::event::EiEvent::DeviceResumed(resumed) => {
                    serial = resumed.serial;
                }
                reis::event::EiEvent::Disconnected(_) => {
                    tracing::debug!(target: "input::wayland", "EIS sender disconnected during negotiation");
                    return;
                }
                _ => {}
            }
        }
    }
    let Some(device) = device else { return };
    let _ = bound;
    // Text 接口可用性上报（KWin 是否暴露 ei_text 为实测项）。
    let has_text = device.interface::<reis::ei::Text>().is_some();
    text_supported.store(has_text, Ordering::Release);
    tracing::debug!(target: "input::wayland", has_text, "EIS text capability checked");
    let proto = device.device();
    // 持续仿真会话：会话开始时 start_emulating 一次、收尾时 stop_emulating，避免每条键事件后
    // 立即 stop_emulating 导致 compositor 提前释放按住的修饰键（Shift/Ctrl/Meta）。
    let mut emulating = false;
    let mut sequence: u32 = 1;
    // —— 注入命令循环 ——
    while let Some(cmd) = cmd_rx.blocking_recv() {
        if matches!(cmd, InjectCmd::Stop) || stop.load(Ordering::Acquire) {
            break;
        }
        if !emulating {
            proto.start_emulating(serial, sequence);
            sequence = sequence.wrapping_add(1);
            emulating = true;
        }
        match cmd {
            InjectCmd::Event(InjectEvent::Key { code, down }) => {
                let Some(keyboard) = device.interface::<reis::ei::Keyboard>() else {
                    continue;
                };
                keyboard.key(
                    code,
                    match down {
                        true => reis::ei::keyboard::KeyState::Press,
                        false => reis::ei::keyboard::KeyState::Released,
                    },
                );
                proto.frame(serial, now_micros());
            }
            InjectCmd::Event(InjectEvent::Button { code, down }) => {
                let Some(button) = device.interface::<reis::ei::Button>() else {
                    continue;
                };
                button.button(
                    code,
                    match down {
                        true => reis::ei::button::ButtonState::Press,
                        false => reis::ei::button::ButtonState::Released,
                    },
                );
                proto.frame(serial, now_micros());
            }
            InjectCmd::Event(InjectEvent::Motion { dx, dy }) => {
                let Some(pointer) = device.interface::<reis::ei::Pointer>() else {
                    continue;
                };
                pointer.motion_relative(dx, dy);
                proto.frame(serial, now_micros());
            }
            InjectCmd::Event(InjectEvent::Wheel {
                horizontal,
                vertical,
            }) => {
                let Some(scroll) = device.interface::<reis::ei::Scroll>() else {
                    continue;
                };
                if vertical != 0 {
                    scroll.scroll_discrete(0, vertical);
                }
                if horizontal != 0 {
                    scroll.scroll_discrete(horizontal, 0);
                }
                proto.frame(serial, now_micros());
            }
            InjectCmd::Event(InjectEvent::Text { ref utf8 }) => {
                let Some(text) = device.interface::<reis::ei::Text>() else {
                    continue;
                };
                text.utf8(utf8);
                proto.frame(serial, now_micros());
            }
            InjectCmd::Warp { x, y } => {
                let Some(pointer) = device.interface::<reis::ei::PointerAbsolute>() else {
                    continue;
                };
                pointer.motion_absolute(x, y);
                proto.frame(serial, now_micros());
            }
            InjectCmd::Stop => break,
        }
        if context.flush().is_err() {
            tracing::debug!(target: "input::wayland", "EIS sender flush failed; disconnecting");
            break;
        }
    }
    if emulating {
        proto.stop_emulating(serial);
        let _ = context.flush();
    }
}

/// 当前时刻（微秒；EIS frame 时间戳单位）。
fn now_micros() -> u64 {
    use std::time::SystemTime;
    match SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_micros() as u64,
        Err(_) => 0,
    }
}
