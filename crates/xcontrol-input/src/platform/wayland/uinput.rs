//! Wayland uinput 权限探测、虚拟键鼠注入（evdev）与 `wl_output` 屏幕像素探测。

use std::collections::BTreeSet;
use std::io::ErrorKind;

use wayland_client::{Connection, Proxy as _, WEnum};
use xcontrol_core::sink::{InputSink, SinkError};
use xcontrol_proto::input::{Axis, InputEvent, KeyState, MouseButton, ScreenId};
use xcontrol_proto::xkey::XKey;

use crate::x11keymap::{keycode_to_xkey, xkey_to_keycode};

// ============================================================
// §1 权限探测（docs/05 §6 "wayland 兜底 uinput" 行 / docs/06 §4 引导语义）
// ============================================================

/// `/dev/uinput` 节点路径。
const UINPUT_NODE: &str = "/dev/uinput";

/// uinput 权限状态（docs/06 §4：权限缺失 → 可点击的修复指引文案）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UinputStatus {
    /// `/dev/uinput` 可写——uinput 注入器可创建。
    Available,
    /// 节点不存在（内核无 CONFIG_UINPUT / uinput 模块未加载）。
    ///
    /// 引导：`sudo modprobe uinput` + 开机自动加载（/etc/modules-load.d/uinput.conf）。
    NodeMissing,
    /// 节点存在但无写权限（未入 `input` 组且无 udev/ACL 授权）。
    ///
    /// 引导文案（[`UinputStatus::guidance`]）：`usermod -aG input` + 重新登录，
    /// 或 udev 规则（docs/05 §4.3 安装器职责）。
    Denied,
}

impl UinputStatus {
    /// 是否可用（探测表与 UI 降级判断用）。
    #[must_use]
    pub const fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }

    /// 修复指引文案（docs/06 §4 "权限缺失显示可点击的修复指引"；不含安全码）。
    #[must_use]
    pub fn guidance(&self) -> Option<&'static str> {
        match self {
            Self::Available => None,
            Self::NodeMissing => Some(
                "未找到 /dev/uinput：执行 `sudo modprobe uinput`，并创建 \
                 /etc/modules-load.d/uinput.conf（内容 `uinput`）开机自动加载",
            ),
            Self::Denied => Some(
                "无 /dev/uinput 写权限：`sudo usermod -aG input $USER` 后重新登录，\
                 或按安装文档添加 udev 规则（SUBSYSTEM==\"uinput\", MODE=\"0660\", \
                 GROUP=\"input\"）",
            ),
        }
    }
}

/// uinput 权限探测（非破坏性：以只写打开 `/dev/uinput` 后立即关闭——与真实
/// 创建设备所需的同一权限面）。
///
/// 开节点失败的 `PermissionDenied` → [`UinputStatus::Denied`]；`NotFound` →
/// [`UinputStatus::NodeMissing`]；其余 I/O 错误按 Denied 处理（错误文案保守：
/// 权限面问题按不可用引导，不中断）。
#[must_use]
pub fn uinput_status() -> UinputStatus {
    match std::fs::OpenOptions::new().write(true).open(UINPUT_NODE) {
        // SAFETY 无涉：文件句柄随 Drop 关闭（RAII）。
        Ok(_file) => UinputStatus::Available,
        Err(error) if error.kind() == ErrorKind::NotFound => UinputStatus::NodeMissing,
        Err(_) => UinputStatus::Denied,
    }
}

/// [`uinput_status`] 的布尔便捷封装。
#[must_use]
pub fn uinput_available() -> bool {
    uinput_status().is_available()
}

// ============================================================
// §2 uinput 注入器（docs/05 §4.3 兜底；InputSink 实现）
// ============================================================

/// 协议鼠标键 → evdev BTN 码（uinput 与 EIS Button 事件共用；Linux
/// input-event-codes.h：BTN_LEFT=0x110 … BTN_EXTRA=0x114）。
#[must_use]
pub const fn mouse_button_to_evdev(button: MouseButton) -> u16 {
    match button {
        MouseButton::Left => 0x110,    // BTN_LEFT
        MouseButton::Middle => 0x112,  // BTN_MIDDLE
        MouseButton::Right => 0x111,   // BTN_RIGHT
        MouseButton::Back => 0x113,    // BTN_SIDE
        MouseButton::Forward => 0x114, // BTN_EXTRA
    }
}

/// evdev BTN 码 → 协议鼠标键（捕获/EIS 事件方向的反查；未知码 → `None`）。
#[must_use]
pub const fn evdev_to_mouse_button(code: u32) -> Option<MouseButton> {
    match code {
        0x110 => Some(MouseButton::Left),
        0x111 => Some(MouseButton::Right),
        0x112 => Some(MouseButton::Middle),
        0x113 => Some(MouseButton::Back),
        0x114 => Some(MouseButton::Forward),
        _ => None,
    }
}

/// XKey → evdev 键码（复用 `x11keymap` 全表：X keycode = evdev + 8）。
///
/// 全量无例外（docs/03 §2：内核 hid-input.c 逐项核对表）；不在表内的键
/// （`None`）由调用方报 `Unsupported`。
#[must_use]
pub fn xkey_to_evdev(key: XKey) -> Option<u16> {
    xkey_to_keycode(key).map(|keycode| u16::from(keycode - crate::x11keymap::MIN_KEYCODE))
}

/// evdev 键码 → XKey（捕获方向反查）。
#[must_use]
pub fn evdev_to_xkey(code: u32) -> Option<XKey> {
    let code = u8::try_from(code).ok()?;
    keycode_to_xkey(code.saturating_add(crate::x11keymap::MIN_KEYCODE))
}

/// uinput 虚拟设备注入器（[`InputSink`]）。
///
/// - 键盘：XKey 全表（[`xkey_to_evdev`]）；
/// - 指针：相对移动（REL_X/REL_Y）+ 滚轮（REL_WHEEL/REL_HWHEEL）+ 五键
///   （BTN_*）+ 绝对定位（ABS_X/ABS_Y，[`UinputInjector::warp`] 用——uinput
///   的绝对轴覆盖构造时声明的单屏几何）；
/// - `release_all`：重放已按下集合的 Release（切出/暂停防卡键，docs/03 §3）；
///   按下集合在本对象内跟踪（uinput 设备无内核侧可查询状态）。
///
/// # 已知限制（文档化）
///
/// - 单屏几何：绝对轴按构造时 `screen_size` 标定（KDE 单 zone 会话即整桌面）；
///   多屏 union 几何协商（M5 布局收口）后由调用方传 union 尺寸。
/// - `Text` 无注入路径（docs/05 §0 能力矩阵 Wayland(uinput) 行 CAP_UNICODE ❌）
///   → `SinkError::Unsupported`（上层按能力协商上报，协议不静默失败）。
pub struct UinputInjector {
    device: evdev::uinput::VirtualDevice,
    /// 虚拟光标位置（ABS 轴坐标，单位 = ABS 声明域；warp/采样回报的定位
    /// 与判定语义源）。11-22 受控**移动**注入改回 REL（kwin 边缘/角落判定
    /// 对 ABS 注入路径不响应——REL 路径实验确认响应，物理鼠标同源）；加速
    /// 由 libinput quirks 对本设备单独关闭（flat，手感 = ABS 直通等价），
    /// 原 11-20 的"REL 跳数百像素"前提（compositor 加速）随 quirks 消除。
    /// `warp`/`MouseMoveAbs` 仍走 ABS 绝对定位（落点语义不经加速曲线）。
    ///
    /// **位置模型纪律（11-24，docs/05 §4.5）**：uinput 无"查询真实光标"入口，
    /// 本字段就是位置模型的唯一事实源——回报（`cursor_normalized`）与下一条
    /// MoveRel 的起算点都取自它，必须与真实光标保持一致：`warp` 同步 virt
    /// （注意 `inject` 的 `MouseMoveAbs` 分支只发 ABS、**不写** virt——与 `warp`
    /// 不对称，属既有行为，11-24 未改）；`release_all` **保留** virt（切出时
    /// 真实光标原地不动）；保持原位切入（不 warp）后由 `resync_cursor` 把真实
    /// 光标 ABS 定位回 virt。
    virt_x: i32,
    virt_y: i32,
    /// 顶边行程（回切行程补偿，11-24 / R8；docs/02 §4.2「反向回报取值范围扩展到
    /// 端点之外」、docs/05 §4.5）：光标被推出屏幕边界期间，被边界截掉的位移量
    /// （单位 = `MouseMoveRel` delta 单位，即控制方转发的点）。符号 = 推出方向：
    /// `> 0` 推出右/下边界，`< 0` 推出左/上边界，`0` = 无越界。
    ///
    /// 背景：受控光标到达屏边后，控制方继续转发的 `MouseMoveRel` 在注入时被屏幕
    /// 边界截掉（virt 被钳在边界）——此前回报坐标恒钳在端点值 0.0/1.0，这段推进
    /// 量没有任何回报渠道，回切后丢失（快速甩动时几十到上百点，落点停在中途）。
    /// 维护纪律：`inject(MouseMoveRel)` 两轴都经 [`advance_axis`] 推进（越界累加、
    /// 严格回到屏内清零、贴边且该轴无位移保留）；`warp` 与 `release_all` 清零
    /// （重新定位/切出后旧行程作废——切出后光标停在边上，行程不应带到下一次受控）；
    /// 回报见 [`UinputInjector::cursor_normalized`]。
    overflow_x: f32,
    /// 垂直轴顶边行程（语义同 `overflow_x`）。
    overflow_y: f32,
    /// 受控移动 REL 小数格累积器（[水平, 垂直]；uinput REL 轴只收整数格，
    /// 协议 delta 可含小数——余量滚存防丢步，语义同 wheel_accum）。
    move_accum: [f32; 2],
    screen_w: f64,
    screen_h: f64,
    pressed_keys: BTreeSet<u16>,
    pressed_buttons: BTreeSet<u16>,
    /// 滚轮小数格累积器（[水平, 垂直]；docs/02 wheel delta 单位 = 格，可含
    /// 小数——uinput REL_WHEEL 只收整数格，余量滚存）。
    wheel_accum: [f32; 2],
}

impl UinputInjector {
    /// 创建虚拟键鼠设备（需要 `/dev/uinput` 可写——先探 [`uinput_status`]）。
    ///
    /// # Errors
    /// [`SinkError::Failed`]：设备创建（open/uinput ioctl）失败——权限面问题
    /// 建议先调 [`uinput_status`] 走引导。
    pub fn new(screen_size: (u32, u32)) -> Result<Self, SinkError> {
        let mut keys = evdev::AttributeSet::<evdev::KeyCode>::new();
        for &(evdev_code, xkey) in crate::x11keymap::EVDEV_TABLE {
            // 表内 (evdev, XKey) 对已核对（x11keymap 模块测试）；逐项注册键位。
            let _ = xkey;
            keys.insert(evdev::KeyCode::new(u16::from(evdev_code)));
        }
        // 鼠标键 BTN_*（EV_KEY 域 0x110-0x114）：uinput 只能注入**已声明**的
        // 码位（input_inject_event 按设备 keybit 过滤未声明码——静默丢弃或写
        // 入报错，内核版本而异），EVDEV_TABLE 不含 BTN 码（那是纯键盘表），
        // 必须在此单独声明（11-19-m5-wayland check 补修；冒烟含鼠标键注入回归）。
        for button in [
            MouseButton::Left,
            MouseButton::Middle,
            MouseButton::Right,
            MouseButton::Back,
            MouseButton::Forward,
        ] {
            keys.insert(evdev::KeyCode::new(mouse_button_to_evdev(button)));
        }
        let mut rel = evdev::AttributeSet::<evdev::RelativeAxisCode>::new();
        rel.insert(evdev::RelativeAxisCode::REL_X);
        rel.insert(evdev::RelativeAxisCode::REL_Y);
        rel.insert(evdev::RelativeAxisCode::REL_WHEEL);
        rel.insert(evdev::RelativeAxisCode::REL_HWHEEL);
        let (w, h) = (
            i32::try_from(screen_size.0).unwrap_or(i32::MAX).max(1),
            i32::try_from(screen_size.1).unwrap_or(i32::MAX).max(1),
        );
        let device = evdev::uinput::VirtualDevice::builder()
            .and_then(|builder| {
                let name = "xcontrol uinput bridge";
                let builder = builder
                    .name(name)
                    .with_keys(&keys)?
                    .with_relative_axes(&rel)?;
                // 绝对轴（warp + 受控 ABS 注入）：resolution 必填（11-20 实测
                // 修复——resolution=0 时 libinput 把设备分类为触屏类，compositor
                // 不喂触发角/边缘手势管线；1000 units/mm 是 libinput 对指针设备
                // 的标准分辨率惯例，让 KDE 把虚拟设备当"真实鼠标"对待）。
                // 1000 units/mm → 屏幕 mm 数 ≈ 逻辑分辨率/4（96dpi 惯例）。
                let res_x = (w / 4).max(1);
                let res_y = (h / 4).max(1);
                let builder = builder.with_absolute_axis(&evdev::UinputAbsSetup::new(
                    evdev::AbsoluteAxisCode::ABS_X,
                    evdev::AbsInfo::new(0, 0, w, 0, 0, res_x),
                ))?;
                builder.with_absolute_axis(&evdev::UinputAbsSetup::new(
                    evdev::AbsoluteAxisCode::ABS_Y,
                    evdev::AbsInfo::new(0, 0, h, 0, 0, res_y),
                ))
            })
            .and_then(evdev::uinput::VirtualDeviceBuilder::build)
            .map_err(|error| SinkError::Failed {
                action: "inject",
                reason: format!("uinput 设备创建失败：{error}"),
            })?;
        Ok(Self {
            device,
            virt_x: w / 2,
            virt_y: h / 2,
            overflow_x: 0.0,
            overflow_y: 0.0,
            screen_w: f64::from(w),
            screen_h: f64::from(h),
            pressed_keys: BTreeSet::new(),
            pressed_buttons: BTreeSet::new(),
            wheel_accum: [0.0; 2],
            move_accum: [0.0; 2],
        })
    }

    /// ABS 轴声明域上界（与构造 `AbsInfo` max 一致；虚拟光标 clamp 用）。
    fn abs_max(&self) -> (i32, i32) {
        (
            Self::f64_to_i32_floor(self.screen_w) - 1,
            Self::f64_to_i32_floor(self.screen_h) - 1,
        )
    }

    /// f64 → i32 下取整（负值安全；NaN → 0。ABS 轴 clamp 域计算用）。
    fn f64_to_i32_floor(v: f64) -> i32 {
        if v.is_finite() { v.floor() as i32 } else { 0 }
    }

    /// 单条 evdev 事件 + SYN（[`evdev::VirtualDevice::emit`] 自动补 SYN_REPORT）。
    fn emit(&mut self, kind: u16, code: u16, value: i32) -> Result<(), SinkError> {
        let event = evdev::InputEvent::new(kind, code, value);
        self.device
            .emit(&[event])
            .map_err(|error| SinkError::Failed {
                action: "inject",
                reason: format!("uinput 写入失败：{error}"),
            })
    }

    /// 原子发射多个事件（同一次 `SYN_REPORT`，避免双轴移动被拆成两次折线跳动）。
    fn emit_batch(&mut self, events: &[evdev::InputEvent]) -> Result<(), SinkError> {
        if events.is_empty() {
            return Ok(());
        }
        self.device.emit(events).map_err(|error| SinkError::Failed {
            action: "inject",
            reason: format!("uinput 批量写入失败：{error}"),
        })
    }

    /// REL 相对移动（11-22 KDE 触发角机制实验专用；生产移动注入走 ABS——
    /// docs/05 §2）。实验判据：REL 路径推到角落若 kwin 触发角响应 = 边缘
    /// 判定对 ABS 注入路径不响应（修法定向：移动注入改 REL/混合设备）。
    ///
    /// # Errors
    /// [`SinkError::Failed`]：uinput 写入失败。
    pub fn probe_rel(&mut self, dx: i32, dy: i32) -> Result<(), SinkError> {
        self.emit(
            evdev::EventType::RELATIVE.0,
            evdev::RelativeAxisCode::REL_X.0,
            dx,
        )?;
        self.emit(
            evdev::EventType::RELATIVE.0,
            evdev::RelativeAxisCode::REL_Y.0,
            dy,
        )
    }

    /// 自动标定构造（11-22 边缘回切修复轮）：wl_output 枚举真实分辨率作 ABS
    /// 域上界（[`probe_screen_pixels`]），不可用时回退 1920×1080 兜底标定。
    ///
    /// 背景：此前 `build_platform_sink` 硬编码 (1920,1080)，实机 4K 屏
    /// （3840×2160）下 ABS 域仅为真实像素一半——kwin 域缩放映射虽仍可达缘，
    /// 但 1 delta = 2px 粒度、边缘驻留换算不精确。本构造在会话装配点自查。
    ///
    /// # Errors
    /// 同 [`UinputInjector::new`]。
    pub fn auto() -> Result<Self, SinkError> {
        Self::with_calibration(calibration_size(probe_screen_pixels()))
    }

    /// 显式标定尺寸构造（[`Self::auto`] 的探测注入面；测试不依赖运行环境）。
    fn with_calibration(size: (u32, u32)) -> Result<Self, SinkError> {
        Self::new(size)
    }
}

impl InputSink for UinputInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), SinkError> {
        match *event {
            InputEvent::Key { code, state } => {
                let Some(evdev_code) = xkey_to_evdev(code) else {
                    return Err(SinkError::Unsupported("键位无 evdev 翻译（uinput 路径）"));
                };
                let down = state == KeyState::Down;
                match down {
                    true => self.pressed_keys.insert(evdev_code),
                    false => self.pressed_keys.remove(&evdev_code),
                };
                self.emit(evdev::EventType::KEY.0, evdev_code, i32::from(down))
            }
            // X11/后端捕获层不发 KeyRepeat（x11.rs 已知限制同语义）；收到按
            // Key Down 处理（compositor 自行做长按重复，libinput 语义）。
            InputEvent::KeyRepeat { code } => {
                let Some(evdev_code) = xkey_to_evdev(code) else {
                    return Err(SinkError::Unsupported("键位无 evdev 翻译（uinput 路径）"));
                };
                self.pressed_keys.insert(evdev_code);
                self.emit(evdev::EventType::KEY.0, evdev_code, 1)
            }
            InputEvent::MouseMoveRel { dx, dy } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Err(SinkError::Failed {
                        action: "inject",
                        reason: "相对移动 delta 非有限值（NaN 会沿累加器扩散）".into(),
                    });
                }
                self.move_accum[0] += dx;
                self.move_accum[1] += dy;
                let step_x = self.move_accum[0].trunc() as i32;
                let step_y = self.move_accum[1].trunc() as i32;
                self.move_accum[0] -= step_x as f32;
                self.move_accum[1] -= step_y as f32;
                let (x_max, y_max) = self.abs_max();
                self.virt_x = advance_axis(self.virt_x, step_x, x_max, &mut self.overflow_x);
                self.virt_y = advance_axis(self.virt_y, step_y, y_max, &mut self.overflow_y);
                match (step_x != 0, step_y != 0) {
                    (true, true) => self.emit_batch(&[
                        evdev::InputEvent::new(
                            evdev::EventType::RELATIVE.0,
                            evdev::RelativeAxisCode::REL_X.0,
                            step_x,
                        ),
                        evdev::InputEvent::new(
                            evdev::EventType::RELATIVE.0,
                            evdev::RelativeAxisCode::REL_Y.0,
                            step_y,
                        ),
                    ]),
                    (true, false) => self.emit(
                        evdev::EventType::RELATIVE.0,
                        evdev::RelativeAxisCode::REL_X.0,
                        step_x,
                    ),
                    (false, true) => self.emit(
                        evdev::EventType::RELATIVE.0,
                        evdev::RelativeAxisCode::REL_Y.0,
                        step_y,
                    ),
                    (false, false) => Ok(()),
                }
            }
            InputEvent::MouseMoveAbs { x, y, .. } => {
                if !x.is_finite() || !y.is_finite() {
                    return Err(SinkError::Failed {
                        action: "inject",
                        reason: "绝对坐标非有限值".into(),
                    });
                }
                let px = (f64::from(x.clamp(0.0, 1.0)) * self.screen_w).round() as i32;
                let py = (f64::from(y.clamp(0.0, 1.0)) * self.screen_h).round() as i32;
                self.emit_batch(&[
                    evdev::InputEvent::new(
                        evdev::EventType::ABSOLUTE.0,
                        evdev::AbsoluteAxisCode::ABS_X.0,
                        px,
                    ),
                    evdev::InputEvent::new(
                        evdev::EventType::ABSOLUTE.0,
                        evdev::AbsoluteAxisCode::ABS_Y.0,
                        py,
                    ),
                ])
            }
            InputEvent::MouseButton { button, state } => {
                let btn = mouse_button_to_evdev(button);
                let down = state == KeyState::Down;
                match down {
                    true => self.pressed_buttons.insert(btn),
                    false => self.pressed_buttons.remove(&btn),
                };
                self.emit(evdev::EventType::KEY.0, btn, i32::from(down))
            }
            InputEvent::Wheel { axis, delta } => {
                if !delta.is_finite() {
                    return Err(SinkError::Failed {
                        action: "inject",
                        reason: "滚轮 delta 非有限值".into(),
                    });
                }
                let slot = match axis {
                    Axis::Vertical => 1,
                    Axis::Horizontal => 0,
                };
                self.wheel_accum[slot] += delta;
                let steps = self.wheel_accum[slot].trunc();
                if steps != 0.0 {
                    self.wheel_accum[slot] -= steps;
                    let code = match axis {
                        Axis::Vertical => evdev::RelativeAxisCode::REL_WHEEL,
                        Axis::Horizontal => evdev::RelativeAxisCode::REL_HWHEEL,
                    };
                    self.emit(evdev::EventType::RELATIVE.0, code.0, steps as i32)?;
                }
                Ok(())
            }
            // Unicode 直发无路径（docs/03 §4.5；能力协商上报，不静默近似）。
            InputEvent::Text { .. } => Err(SinkError::Unsupported(
                "uinput 路径无 Unicode 直发（CAP_UNICODE ❌，docs/05 §0）",
            )),
            // 会话层事件（EnterScreen/LeaveScreen/ModifierSync/Switch*）不是
            // 注入载荷——route 层不会下发（core::route::apply_actions 只转
            // 注入类事件）；防御性拒绝并说明。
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
        let _ = screen;
        if !x.is_finite() || !y.is_finite() {
            return Err(SinkError::Failed {
                action: "warp",
                reason: "warp 坐标非有限值".into(),
            });
        }
        let px = (f64::from(x.clamp(0.0, 1.0)) * self.screen_w).round() as i32;
        let py = (f64::from(y.clamp(0.0, 1.0)) * self.screen_h).round() as i32;
        self.virt_x = px;
        self.virt_y = py;
        self.overflow_x = 0.0;
        self.overflow_y = 0.0;
        self.emit_batch(&[
            evdev::InputEvent::new(
                evdev::EventType::ABSOLUTE.0,
                evdev::AbsoluteAxisCode::ABS_X.0,
                px,
            ),
            evdev::InputEvent::new(
                evdev::EventType::ABSOLUTE.0,
                evdev::AbsoluteAxisCode::ABS_Y.0,
                py,
            ),
        ])
    }

    fn release_all(&mut self) -> Result<(), SinkError> {
        self.overflow_x = 0.0;
        self.overflow_y = 0.0;
        self.move_accum = [0.0; 2];
        self.wheel_accum = [0.0; 2];
        let mut first_error = None;
        let keys = std::mem::take(&mut self.pressed_keys);
        for code in keys {
            if let Err(error) = self.emit(evdev::EventType::KEY.0, code, 0) {
                first_error.get_or_insert(error);
            }
        }
        let buttons = std::mem::take(&mut self.pressed_buttons);
        for code in buttons {
            if let Err(error) = self.emit(evdev::EventType::KEY.0, code, 0) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn resync_cursor(&mut self) -> Result<(), SinkError> {
        self.emit_batch(&[
            evdev::InputEvent::new(
                evdev::EventType::ABSOLUTE.0,
                evdev::AbsoluteAxisCode::ABS_X.0,
                self.virt_x,
            ),
            evdev::InputEvent::new(
                evdev::EventType::ABSOLUTE.0,
                evdev::AbsoluteAxisCode::ABS_Y.0,
                self.virt_y,
            ),
        ])
    }

    fn cursor_normalized(&self) -> Option<(f32, f32)> {
        // 双向边缘回切的被控采样面（11-22 修复轮；docs/03 §5）：虚拟光标 ABS
        // 域值 → 归一化。uinput 无"查询真实光标"入口——ABS 设备即域缩放映射
        // （kwin/libinput：[min,max] → [0,屏宽]），注入的 ABS 值就是光标位置
        // 的唯一事实源，`virt / max`（max = 末像素坐标）即归一化坐标；端点
        // 容差带收敛与 edge.rs EDGE_TOLERANCE_POINTS 同型（1 ABS 单位 = 1 像素）。
        let (x_max, y_max) = self.abs_max();
        if x_max <= 0 || y_max <= 0 {
            return None;
        }
        // 顶边行程随回报带出（回切行程补偿，11-24；docs/02 §4.2「反向回报取值范围
        // 扩展到端点之外」）：有行程时回报端点之外的值（幅值 = 行程，单位 = 控制
        // 方转发的 delta 单位），无行程时维持端点收敛逻辑（取值仍在 [0, 1]，与
        // 11-22 契约一致）。
        let x = axis_report(abs_normalized(self.virt_x, x_max), self.overflow_x);
        let y = axis_report(abs_normalized(self.virt_y, y_max), self.overflow_y);
        // 探针（验证面）：原始域值与顶边行程随行——回切"差一点不到缘"与"行程是否
        // 随回报带出"的实测分辨入口。
        tracing::debug!(target: "input::wayland",
            x = self.virt_x, y = self.virt_y, x_max, y_max, nx = x, ny = y,
            overflow_x = self.overflow_x, overflow_y = self.overflow_y,
            "controlled cursor sample (uinput)");
        Some((x, y))
    }
}

impl Drop for UinputInjector {
    fn drop(&mut self) {
        // 防卡键兜底：虚拟设备销毁前尽力释放已按下键位。
        let _ = self.release_all();
    }
}

// ============================================================
// §2.1 屏幕像素探测（uinput ABS 域标定；11-22 边缘回切修复轮）
// ============================================================

/// 探测失败时的兜底标定尺寸（CI 无 GUI / SSH 非交互 shell 无
/// `WAYLAND_DISPLAY` 的必然路径；warn 由 [`UinputInjector::auto`] 留痕）。
const FALLBACK_SCREEN_SIZE: (u32, u32) = (1920, 1080);

/// 探针结果 → 标定尺寸（纯函数）：`None` → 兜底 1920×1080（fallback 决策面，
/// 单测覆盖；真实构造仍需 `/dev/uinput`，故决策与设备创建分离）。
pub(super) fn calibration_size(probe: Option<(u32, u32)>) -> (u32, u32) {
    probe.unwrap_or(FALLBACK_SCREEN_SIZE)
}

/// ABS 域值 → 归一化坐标（纯函数）：`virt / max`（max = 末像素坐标，与
/// [`UinputInjector::abs_max`] 同源），±1 单位容差带收敛到端点 0.0/1.0——
/// 与 edge.rs `EDGE_TOLERANCE_POINTS` 同型（1 ABS 单位 = 1 像素），主控
/// 极值判定的回报契约（边缘驻留回报恰 0.0/1.0）。
pub(super) fn abs_normalized(virt: i32, max: i32) -> f32 {
    if virt <= 1 {
        0.0
    } else if virt >= max - 1 {
        1.0
    } else {
        (f64::from(virt) / f64::from(max)) as f32
    }
}

/// 单轴虚拟位置推进（纯函数，回切行程补偿，11-24 / R8；docs/02 §4.2「反向回报取值
/// 范围扩展到端点之外」）：`virt` 推进 `step` 格后钳在 `[0, max]`，被边界截掉的
/// 推进量累进 `overflow`（顶边行程，单位与 `step` 相同）。
///
/// - 越过上界：累加超出量（正值，= 推出右/下边界的行程），位置钳在 `max`；
/// - 越过下界：累加负量（= 推出左/上边界的行程），位置钳在 0；
/// - 落在域内且本轴有位移：行程清零（光标已严格回到屏内，旧行程作废）；
/// - 落在域内且本轴无位移（`step == 0`）：行程**保留**——光标贴边、这一拍只沿
///   另一轴移动时，顶边行程必须继续随每条回报带出（否则回报退回端点值，主控
///   误判行程归零）。
///
/// 起点若已在域外（`warp` 取 x=1.0 时 `virt = w = max + 1`）先按边界起算：越出
/// 域的那 1 格是 warp 取整的产物而非顶边行程，不计入。`max < 0`（几何异常，
/// 构造已保证不出现）时各分支仍不 panic。
pub(super) fn advance_axis(virt: i32, step: i32, max: i32, overflow: &mut f32) -> i32 {
    let start = if virt < 0 {
        0
    } else if virt > max {
        max
    } else {
        virt
    };
    let candidate = start.saturating_add(step);
    // i32 → f32 直接 cast（无 From/TryFrom 实现；大值有精度损失，行程量级下可忽略，
    // 写法与本文件既有换算一致）。
    if candidate > max {
        *overflow += (candidate - max) as f32;
        max
    } else if candidate < 0 {
        *overflow += candidate as f32;
        0
    } else {
        if step != 0 {
            *overflow = 0.0;
        }
        candidate
    }
}

/// 单轴回报值（纯函数，[`advance_axis`] 的配套）：归一化坐标 + 顶边行程 →
/// 受控光标回报取值（docs/02 §4.2 反向回报契约）。
///
/// - `overflow < 0`（推出左/上边界）：直接回报该负值（`|值|` = 行程）；
/// - `overflow > 0`（推出右/下边界）：回报 `1.0 + overflow`（超出 1 的部分 = 行程）；
/// - `overflow == 0`：维持原端点收敛值（取值在 [0, 1]）。
pub(super) fn axis_report(normalized: f32, overflow: f32) -> f32 {
    if overflow < 0.0 {
        overflow
    } else if overflow > 0.0 {
        1.0 + overflow
    } else {
        normalized
    }
}

/// 单输出几何快照（wl_output `geometry` + 当前 `mode`；并集计算输入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OutputGeometry {
    /// 输出左上角在全局桌面布局中的位置（`wl_output.geometry` 的 x/y）。
    pub(super) position: (i32, i32),
    /// 当前模式的像素尺寸（`wl_output.mode` current 位；物理像素）。
    pub(super) size: (u32, u32),
}

/// 多输出像素尺寸并集（纯函数，mock 数据单测面）：全部输出矩形的包围盒
/// 尺寸（多屏 = 桌面 union——uinput ABS 域覆盖整桌面语义）。零尺寸输出
/// 跳过（几何异常防御）；无有效输出/任一维度 ≤ 0 → `None`（调用方走兜底）。
pub(super) fn outputs_union_pixels(outputs: &[OutputGeometry]) -> Option<(u32, u32)> {
    let mut bounds: Option<(i32, i32, i32, i32)> = None; // (min_x, min_y, max_x, max_y)
    for output in outputs {
        let (w, h) = (
            i32::try_from(output.size.0).unwrap_or(0),
            i32::try_from(output.size.1).unwrap_or(0),
        );
        if w <= 0 || h <= 0 {
            continue;
        }
        let (ox, oy) = output.position;
        let (max_x, max_y) = (ox.saturating_add(w), oy.saturating_add(h));
        bounds = Some(match bounds {
            None => (ox, oy, max_x, max_y),
            Some((bx0, by0, bx1, by1)) => {
                (bx0.min(ox), by0.min(oy), bx1.max(max_x), by1.max(max_y))
            }
        });
    }
    let (bx0, by0, bx1, by1) = bounds?;
    let (w, h) = (bx1.saturating_sub(bx0), by1.saturating_sub(by0));
    let size = (u32::try_from(w).ok()?, u32::try_from(h).ok()?);
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// wl_output 枚举状态（一次性查询；connection 随函数返回断开，无生命周期负担）。
#[derive(Default)]
struct OutputProbeState {
    /// 逐输出几何（key = 输出对象 id；geometry 与 mode 事件分两拍到达）。
    outputs: std::collections::HashMap<wayland_client::backend::ObjectId, ProbeOutput>,
}

/// 单输出的分片收集态（geometry 与 mode 事件先后到达后拼装）。
#[derive(Default)]
struct ProbeOutput {
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
}

impl wayland_client::Dispatch<wayland_client::protocol::wl_registry::WlRegistry, ()>
    for OutputProbeState
{
    fn event(
        _state: &mut Self,
        registry: &wayland_client::protocol::wl_registry::WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &wayland_client::QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == "wl_output"
        {
            // 绑定 v1 面（geometry/mode 均为 v1 事件；更高版本的 scale/done
            // 本查询不需要——绑定低版本永远是合法的，compositor 按绑定版本发事件）。
            let _ = registry.bind::<wayland_client::protocol::wl_output::WlOutput, (), Self>(
                name,
                version.min(1),
                qh,
                (),
            );
        }
    }
}

impl wayland_client::Dispatch<wayland_client::protocol::wl_output::WlOutput, ()>
    for OutputProbeState
{
    fn event(
        state: &mut Self,
        output: &wayland_client::protocol::wl_output::WlOutput,
        event: wayland_client::protocol::wl_output::Event,
        _: &(),
        _: &Connection,
        _: &wayland_client::QueueHandle<Self>,
    ) {
        use wayland_client::protocol::wl_output::Event as OutputEvent;
        let entry = state.outputs.entry(output.id()).or_default();
        match event {
            OutputEvent::Geometry { x, y, .. } => {
                entry.position = Some((x, y));
            }
            // current 位过滤并入模式分支（wl_output.mode 的 flags 是位掩码，
            // 非 current 模式（备选分辨率）不参与标定）。
            OutputEvent::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wayland_client::protocol::wl_output::Mode::Current) => {
                // 协议面 width/height 为 i32（负值 = 几何异常，并集层防御跳过）。
                entry.size = Some((
                    u32::try_from(width).unwrap_or(0),
                    u32::try_from(height).unwrap_or(0),
                ));
            }
            _ => {}
        }
    }
}

/// 真实分辨率探测（wl_output 枚举；uinput ABS 域标定的事实源，11-22 修复轮）。
///
/// 连接-枚举-断开的一次性阻塞查询（构造点调用，非事件热路径）：两次
/// roundtrip 收齐 registry globals（触发输出绑定）与 geometry/mode 事件，
/// 尺寸 = 全部输出当前模式的并集包围盒。无 wayland 环境（CI / SSH 无
/// `WAYLAND_DISPLAY`）/ 连接失败 / 零有效输出 → `None`（调用方兜底
/// 1920×1080 + warn，[`UinputInjector::auto`]）。
#[must_use]
pub fn probe_screen_pixels() -> Option<(u32, u32)> {
    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue::<OutputProbeState>();
    let qh = queue.handle();
    let mut state = OutputProbeState::default();
    // 注册表绑定（第一拍收 globals 并发出 bind 请求）。
    conn.display().get_registry(&qh, ());
    queue.roundtrip(&mut state).ok()?;
    // 输出几何（bind 已随第一拍发出，第二拍收 geometry/mode 事件）。
    queue.roundtrip(&mut state).ok()?;
    let outputs: Vec<OutputGeometry> = state
        .outputs
        .values()
        .filter_map(|output| {
            Some(OutputGeometry {
                position: output.position?,
                size: output.size?,
            })
        })
        .collect();
    let size = outputs_union_pixels(&outputs);
    if let Some((w, h)) = size {
        tracing::debug!(target: "input::wayland", outputs = outputs.len(), w, h,
            "wl_output calibration succeeded");
    }
    size
}
