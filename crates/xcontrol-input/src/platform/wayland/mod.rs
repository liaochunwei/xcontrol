//! Linux Wayland 输入实现（docs/05 §4 三路径、ADR-0003）：portal 捕获（ashpd
//! InputCapture + reis）+ uinput 注入（evdev 兜底）+ RemoteDesktop portal 注入
//! 备选 + GlobalShortcuts portal 热键 + 边缘手势回退（纯逻辑）+ C-2 能力探测表。
//!
//! # 平台纪律（platform-code.md 红线）
//!
//! - **Wayland 一律运行时探测后端**：本模块零编译期路径绑定——`CapabilityTable::
//!   probe()` 是唯一的后端决策入口（portal → uinput opt-in，UI 按 docs/06 §4
//!   降级提示），禁止调用方按编译期 cfg 假设某条路径可用。
//! - **回调线程纪律**：portal DBus 调用只发生在模块内控制线程（async_io::block_on
//!   runtime 的**控制线程**（mdns-sd 自带守护线程先例；docs/01 §2 网络执行域待遇）；
//!   事件路径是**同步零 async**——reis 同步核心 API（`ei_handshake_blocking` +
//!   `Context::read/pending_event`）+ `std::sync::mpsc` 投递。控制线程与事件
//!   线程职责分离：DBus 生命周期归控制线程，EIS 字节流归工作线程。
//! - **零 unsafe**：ashpd/reis/evdev 均为纯 Rust 实现且自带 unsafe 封装，本模块
//!   无 FFI（workspace `unsafe_code = deny` 直接生效，x11.rs 先例同款）。
//!
//! # 注入方案裁定（PRD 要求 2 的裁决记录）
//!
//! 1. **主路径 = uinput（evdev 0.13）**：`/dev/uinput` 节点建虚拟键鼠，compositor
//!    视为真实硬件（docs/05 §4.3 docs 指定 crate）。PRD 提到的 "rei crate" 经
//!    docs.rs/crates.io 查证**不存在对应 uinput 能力**（docs/01 §6 基线行的
//!    "rei" 系 "reis" 之误——reis 是 libei 协议实现，需 portal 会话才能用，不是
//!    uinput 封装），故兜底路径按 docs/05 §4.3 取 `evdev`。XKey→evdev 码翻译
//!    复用 `crate::x11keymap::EVDEV_TABLE`（同源全表，keycode = evdev + 8），
//!    不建第二张表。**限制**：uinput 无 Unicode 直发（`Text` → `Unsupported`，
//!    docs/05 §0 能力矩阵 Wayland(uinput) 行）。
//! 2. **备选 = RemoteDesktop portal（ashpd + reis Sender）**：交互授权一次 +
//!    restore token 免重复（docs/05 §6）；EIS Text 接口可 Unicode 直发。授权
//!    对话框需用户在场——实现 + 探测级测试 + 移交（见模块尾部测试）。
//!
//! # 热键方案（docs/05 §5 优先级 1/3 的 Wayland 落点）
//!
//! - **GlobalShortcuts portal**（优先级 1）：`bind_shortcuts` 注册四热键，
//!   trigger 串沿用 config 的 `Ctrl+Alt+Right` 便携格式（与
//!   `xcontrol_config::DEFAULT_HOTKEY_*` 同形；KDE 按 `QKeySequence::PortableText`
//!   解析——GNOME 的 gtk_accelerator_parse 格式差异为已知兼容项，见移交清单）。
//! - **边缘手势回退**（优先级 3，docs/06 §4 设置项"Wayland 回退手势开关"）：
//!   [`GestureSensor`] 纯
//!   逻辑——边缘双击（500ms 时间窗）+ 角落悬停（700ms 位置窗），时间由调用方
//!   注入（`feed(elapsed, point)`），零 I/O 可全量单测（edge.rs 思路：判定与
//!   轮询解耦）。
//!
//! # 远端环境探测报告（2026-11-19，lsdark-eos，写实现前的实测依据）
//!
//! ```text
//! SSH:  ssh -i ~/.ssh/gitssh lsdark@xwork.leopon-corn.ts.net
//! 会话: KDE Plasma Wayland（kwin_wayland --version → kwin 6.7.4；plasma-desktop
//!       6.7.4-1）；内核 7.2.3-arch1-3；rustup 1.99 工具链在位（rust-toolchain.toml
//!       自动选择）
//! uinput: /dev/uinput = crw-rw----+ root:root，getfacl 实测 ACL
//!         `user:lsdark:rw-` → **本用户直接可写**（uinput 注入冒烟可实测）。
//!         注意 groups 无 input 组（ACL 来自 udev 规则附加，40-kdeconnect/
//!         90-brltty-uinput.rules 在场）——通用机器不能假设 ACL，权限检测
//!         [`uinput_status`] 按 docs/06 §4 给 `usermod -aG input`/udev 文案。
//! portals: xdg-desktop-portal 1.22.1 + xdg-desktop-portal-kde 6.7.4-2 + gtk
//!         1.15.3 在运行（pgrep 实测）；kde.portal 声明
//!         org.freedesktop.impl.portal.{InputCapture, GlobalShortcuts,
//!         RemoteDesktop, Clipboard} 四接口齐备；libei 1.6.0-1。
//! busctl 实测（org.freedesktop.portal.Desktop）：
//!         InputCapture: CreateSession/CreateSession2/ConnectToEIS/Enable/
//!         Disable/Release/SetPointerBarriers/GetZones + Disabled 信号；
//!         GlobalShortcuts: CreateSession/BindShortcuts/ListShortcuts +
//!         Activated/Deactivated 信号。
//! ```
//!
//! # 模块清单（PRD 五需求的落点）
//!
//! | 需求 | 落点 |
//! | --- | --- |
//! | 捕获 | [`PortalCaptureSource`]（InputCapture 会话 + barriers + EIS 事件转换） |
//! | 注入 | [`UinputInjector`]（主）+ [`PortalInjector`]（RemoteDesktop 备选） |
//! | 热键 | [`PortalHotkeys`]（GlobalShortcuts）+ [`GestureSensor`]（回退） |
//! | 探测 | [`uinput_status`] + [`CapabilityTable`]（C-2 三 compositor 行） |
//!
//! # 远端实测配方（本机非 Linux 时的验证路径）
//!
//! ```bash
//! KEY=~/.ssh/gitssh; H=lsdark@xwork.leopon-corn.ts.net
//! R=/media/lsdark/gns/sources/com.aixhc/XControl
//! rsync -a --exclude target --exclude .git --exclude .trellis ./ $H:$R/
//! # 默认套件（纯逻辑 + 权限探测，无交互）：
//! ssh -i $KEY $H "export PATH=\$HOME/.cargo/bin:\$PATH; cd $R && cargo test \
//!   -p xcontrol-input --features wayland"
//! # uinput 注入冒烟（ACL 允许时实测；写 F15 键事件）：
//! ssh -i $KEY $H "cd $R && cargo test -p xcontrol-input --features wayland \
//!   -- --ignored --nocapture"
//! # 交互授权项（对话框需用户在场；无人值守时超时返回 PortalInitError::Timeout
//! # = 移交证据）。XDG_CURRENT_DESKTOP 必须显式给（SSH 非交互 shell 不继承桌面
//! # env，compositor 识别退化为 Unknown）；三交互项并行会互相挤占 portal 对话框
//! # 通道——串行跑（--test-threads=1）：
//! ssh -i $KEY $H "export PATH=\$HOME/.cargo/bin:\$PATH XDG_CURRENT_DESKTOP=KDE \
//!   WAYLAND_DISPLAY=wayland-0 XDG_RUNTIME_DIR=/run/user/1000; cd $R && \
//!   cargo test -p xcontrol-input --features wayland -- --ignored --nocapture \
//!   --test-threads=1"
//! ```
//!
//! # 远端实测结论（2026-11-19，lsdark-eos 原生运行；docs/05 §4.5 同录）
//!
//! - **默认套件 70 项全绿**（纯逻辑 + 权限探测；`cargo test -p xcontrol-input
//!   --features wayland`）。
//! - **uinput 注入冒烟 PASS**：`/dev/uinput`（ACL 授权）创建虚拟键鼠 + F15
//!   down/up + 相对移动 + 滚轮 + release_all 全链路无错；`Text` 干净拒绝
//!   （`Unsupported`）。
//! - **C-2 能力探测表实测**：KDE 行全 `Available`——InputCapture portal **v2**
//!   （caps: Keyboard|Pointer|Touchscreen）、RemoteDesktop portal **v2**、
//!   GlobalShortcuts portal **v2**、Clipboard portal **v1**、uinput 可写。
//! - **GlobalShortcuts 注册 = 应用身份硬门槛（实测发现）**：无人值守绑定被
//!   portal 拒绝——`org.freedesktop.portal.Error.NotAllowed: An app id is
//!   required`。KDE 的 GlobalShortcuts 要求调用方有桌面身份（进程名匹配的
//!   `.desktop` 文件；打包/安装路径交付，docs/10 安装面）——非代码缺陷，
//!   属部署前置项；授权对话框流程（用户在场）随桌面身份安装后一并移交。
//! - **InputCapture 会话 = 授权对话框交互**：无人值守 create_session 3s 超时
//!   （`authorize` 超时即对话框等待的取证）——授权后全链路（激活→EIS 事件
//!   →release 回位）移交用户在场实测。
//! - **RemoteDesktop 会话 = 授权对话框交互（check 复跑修订）**：首测曾记录
//!   "create_session → select_devices → start → connect_to_eis 无人值守 3s 内
//!   全通"，check 复跑两次（并行/串行）均卡授权 3s 超时——按超时取证口径归
//!   移交项（不阻断结论不可复现，或系首测时用户在场点击）；授权后 fd 交 EIS
//!   sender 线程（reis 握手 + 设备协商）与实际注入落屏验证移交用户在场。
//!   **无人值守三 portal 项的统一形态**：`PortalInitError::Timeout`（复跑确认，
//!   契约类型）。

mod hotkeys;
mod portal_capture;
mod portal_inject;
mod uinput;

#[cfg(test)]
mod tests;

use std::future::Future;
use std::time::Duration;

pub use hotkeys::{GestureConfig, GestureCorner, GestureHit, GestureSensor, PortalHotkeys};
pub use portal_capture::{CaptureCmd, PortalCaptureSource};
pub use portal_inject::PortalInjector;
pub use uinput::{
    UinputInjector, UinputStatus, evdev_to_mouse_button, evdev_to_xkey, mouse_button_to_evdev,
    probe_screen_pixels, uinput_available, uinput_status, xkey_to_evdev,
};
use xcontrol_config::HotkeysConfig;
use xcontrol_core::hotkey::{HotkeyId, HotkeySet};

use crate::InputError;

// ============================================================
// §3 C-2 能力探测表（docs/05 §0 矩阵行 → 运行时结构化输出）
// ============================================================

/// Compositor 家族（C-2 三行；docs/05 §0 能力矩阵按 GNOME/KDE/wlroots 分列）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compositor {
    /// KDE Plasma（portal 路径全支持，docs/05 §4.1）。
    Kde,
    /// GNOME（portal 路径，InputCapture v1 限制见 docs/05 §8）。
    Gnome,
    /// wlroots 系（sway/Hyprland 等，docs/05 §4.2 非 portal 路径）。
    Wlroots,
    /// 未识别（探测表按 Unknown 行降级提示）。
    Unknown,
}

impl Compositor {
    /// 按会话环境变量识别（`XDG_CURRENT_DESKTOP` 冒号分隔列表）。
    #[must_use]
    pub fn detect() -> Self {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let desktop = desktop.to_ascii_uppercase();
        if desktop.contains("KDE") {
            Self::Kde
        } else if desktop.contains("GNOME") {
            Self::Gnome
        } else if desktop.split(':').any(|token| {
            matches!(
                token,
                "SWAY" | "HYPRLAND" | "WAYFIRE" | "LABWC" | "RIVER" | "WLROOTS"
            )
        }) {
            Self::Wlroots
        } else {
            Self::Unknown
        }
    }

    /// 行序（C-2 表固定三行 + Unknown 行冗余展示）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Kde => "KDE",
            Self::Gnome => "GNOME",
            Self::Wlroots => "wlroots",
            Self::Unknown => "unknown",
        }
    }
}

/// 单项能力状态（诚实三态：实测可用 / 实测不可用 / 未实测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapState {
    /// 三态。
    pub status: CapStatus,
    /// 判定依据（探测错误摘要或文档行引用；不含敏感信息）。
    pub detail: String,
}

/// 能力三态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapStatus {
    /// 探测确认可用。
    Available,
    /// 探测确认不可用（detail 说明原因）。
    Unavailable,
    /// 本机未实测（detail 引用 docs/05 §0/§4 文档预期，UI 提示"未实测"）。
    Untested,
}

impl CapState {
    const AVAILABLE: Self = Self {
        status: CapStatus::Available,
        detail: String::new(),
    };

    fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            status: CapStatus::Unavailable,
            detail: detail.into(),
        }
    }

    /// 是否可用（严格三态语义：Untested 不算可用）。
    #[must_use]
    pub const fn is_available(&self) -> bool {
        matches!(self.status, CapStatus::Available)
    }
}

/// 单 compositor 行（capture/inject/hotkey/clipboard 四列，docs/05 §0 行拆解）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositorCaps {
    /// 行标识。
    pub compositor: Compositor,
    /// 捕获：InputCapture portal 可用性（wlroots 行为 layer-shell 路径，portal
    /// 探测不可代表——M5 wlroots 实现为移交项，行恒 Untested）。
    pub capture: CapState,
    /// 注入（uinput 兜底）：`/dev/uinput` 写权限。
    pub inject_uinput: CapState,
    /// 注入（portal 备选）：RemoteDesktop portal 接口在场。
    pub inject_portal: CapState,
    /// 热键：GlobalShortcuts portal 接口在场（实际绑定还需授权，探测不含）。
    pub hotkey_portal: CapState,
    /// 剪贴板：Clipboard portal 接口在场（data-control 探测在 xcontrol-clipboard
    /// 的 wayland 后端，docs/05 §4.4——两探测合并成完整行）。
    pub clipboard_portal: CapState,
}

/// C-2 支持矩阵（KDE/GNOME/wlroots 三行；docs/05 §0）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityTable {
    /// 三行（顺序 = KDE、GNOME、wlroots）。
    pub rows: [CompositorCaps; 3],
}

impl CapabilityTable {
    /// 本机实测行填充：portal 代理探测 + uinput 权限探测。
    ///
    /// 探测是**非交互**的：代理创建 + version/属性读取不触发授权对话框
    /// （对话框只在 CreateSession/BindShortcuts 等会话级调用出现）；接口缺席
    /// 时 zbus 返回错误 → `Unavailable` + 错误摘要。
    ///
    /// # Errors
    /// 运行时（DBUS session bus 连接失败等）——探测表构造失败时 UI 走"未知"
    /// 降级提示，不阻塞主流程。
    pub async fn probe_async() -> Result<Self, String> {
        let detect = Compositor::detect();
        let mut rows = [
            Self::reference_row(Compositor::Kde),
            Self::reference_row(Compositor::Gnome),
            Self::reference_row(Compositor::Wlroots),
        ];
        // 本机实测行（检出行覆盖为实测值；未检出行保持文档预期）。
        let idx = match detect {
            Compositor::Kde => 0,
            Compositor::Gnome => 1,
            Compositor::Wlroots => 2,
            // Unknown 行：三行全不覆盖（检出行不存在的环境逐行 Untested）。
            Compositor::Unknown => usize::MAX,
        };
        let uinput = uinput_status();
        let inject_uinput = match &uinput {
            UinputStatus::Available => CapState::AVAILABLE,
            other => CapState::unavailable(other.guidance().unwrap_or("uinput 不可用")),
        };
        let probe = live_portal_probe().await;
        if let Some(row) = rows.get_mut(idx) {
            row.capture = probe.capture;
            row.inject_uinput = inject_uinput;
            row.inject_portal = probe.inject_portal;
            row.hotkey_portal = probe.hotkey_portal;
            row.clipboard_portal = probe.clipboard_portal;
        }
        Ok(Self { rows })
    }

    /// [`Self::probe_async`] 的阻塞封装（async_io::block_on——UI/CLI 同步调用
    /// 入口；app 的 tokio 域内请用 async 版。执行器选择依据见
    /// [`portal_block_on`] 文档）。
    #[must_use]
    pub fn probe() -> Self {
        async_io::block_on(Self::probe_async()).unwrap_or_else(|error| {
            tracing::warn!(target: "input::wayland", %error, "Wayland capability probe failed");
            Self {
                rows: [
                    Self::reference_row(Compositor::Kde),
                    Self::reference_row(Compositor::Gnome),
                    Self::reference_row(Compositor::Wlroots),
                ],
            }
        })
    }

    /// 文档预期行（未实测环境的降级展示：docs/05 §0/§4 静态预期 + Untested）。
    fn reference_row(compositor: Compositor) -> CompositorCaps {
        let untested = |detail: &'static str| CapState {
            status: CapStatus::Untested,
            detail: detail.to_owned(),
        };
        match compositor {
            Compositor::Kde => CompositorCaps {
                compositor,
                capture: untested("InputCapture portal（KDE ≥6.1 预期可用，docs/05 §4.1）"),
                inject_uinput: untested("/dev/uinput 权限待探测"),
                inject_portal: untested("RemoteDesktop portal（KDE 预期可用）"),
                hotkey_portal: untested("GlobalShortcuts portal（KDE ✅，docs/05 §4.1）"),
                clipboard_portal: untested("Clipboard portal + data-control（docs/05 §4.4）"),
            },
            Compositor::Gnome => CompositorCaps {
                compositor,
                capture: untested("InputCapture portal（GNOME ≥46；barrier 更新限制 docs/05 §8）"),
                inject_uinput: untested("/dev/uinput 权限待探测"),
                inject_portal: untested("RemoteDesktop portal（GNOME ≥46）"),
                hotkey_portal: untested("GlobalShortcuts portal（GNOME ≥47 ✅）"),
                clipboard_portal: untested("data-control 存疑（docs/05 §8；portal 降级移交 P2）"),
            },
            Compositor::Wlroots => CompositorCaps {
                compositor,
                capture: untested("layer-shell 边缘窗口路径（M5 未实现，docs/05 §4.2）"),
                inject_uinput: untested("/dev/uinput 权限待探测"),
                inject_portal: untested("portal 一般缺席（wlroots 无 xdg-desktop-portal 后端时）"),
                hotkey_portal: untested("GlobalShortcuts 多数不支持（docs/05 §4.2）"),
                clipboard_portal: untested("data-control（wl-clipboard-rs，docs/05 §4.4）"),
            },
            // Unknown 行不在 C-2 三行内（probe 不构造；match 完备性要求）。
            Compositor::Unknown => CompositorCaps {
                compositor,
                capture: untested("compositor 未识别（运行时探测为准）"),
                inject_uinput: untested("/dev/uinput 权限待探测"),
                inject_portal: untested("portal 存在性未知"),
                hotkey_portal: untested("热键路径未知（docs/05 §5 回退链）"),
                clipboard_portal: untested("剪贴板路径未知（docs/04 §4）"),
            },
        }
    }
}

/// 本机 portal 接口探测（异步；非交互——仅代理创建与属性读取）。
struct LivePortalProbe {
    capture: CapState,
    inject_portal: CapState,
    hotkey_portal: CapState,
    clipboard_portal: CapState,
}

async fn live_portal_probe() -> LivePortalProbe {
    let capture = match ashpd::desktop::input_capture::InputCapture::new().await {
        Ok(portal) => match portal.supported_capabilities().await {
            Ok(caps) => CapState {
                status: CapStatus::Available,
                detail: format!("InputCapture portal v{}（caps: {caps}）", portal.version()),
            },
            Err(error) => {
                CapState::unavailable(format!("supported_capabilities 查询失败：{error}"))
            }
        },
        Err(error) => CapState::unavailable(format!("InputCapture 代理创建失败：{error}")),
    };
    let inject_portal = match ashpd::desktop::remote_desktop::RemoteDesktop::new().await {
        Ok(portal) => match portal.available_device_types().await {
            Ok(types) => CapState {
                status: CapStatus::Available,
                detail: format!(
                    "RemoteDesktop portal v{}（devices: {types}）",
                    portal.version()
                ),
            },
            Err(error) => {
                CapState::unavailable(format!("available_device_types 查询失败：{error}"))
            }
        },
        Err(error) => CapState::unavailable(format!("RemoteDesktop 代理创建失败：{error}")),
    };
    let hotkey_portal = match ashpd::desktop::global_shortcuts::GlobalShortcuts::new().await {
        Ok(portal) => CapState {
            status: CapStatus::Available,
            detail: format!("GlobalShortcuts portal v{}", portal.version()),
        },
        Err(error) => CapState::unavailable(format!("GlobalShortcuts 代理创建失败：{error}")),
    };
    let clipboard_portal = match ashpd::desktop::clipboard::Clipboard::new().await {
        Ok(portal) => CapState {
            status: CapStatus::Available,
            detail: format!("Clipboard portal v{}", portal.version()),
        },
        Err(error) => CapState::unavailable(format!("Clipboard 代理创建失败：{error}")),
    };
    LivePortalProbe {
        capture,
        inject_portal,
        hotkey_portal,
        clipboard_portal,
    }
}

// ============================================================
// §5 portal 公共件（错误类型 + 触发串映射 + 线程骨架）
// ============================================================

/// portal 会话构建错误（start 类入口共用；文案不含安全码）。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PortalInitError {
    /// portal DBus 调用失败（接口缺席/拒绝/响应错误）。
    #[error("portal 会话失败（{action}）：{reason}")]
    Portal {
        /// 失败的调用（create-session/bind-shortcuts/connect-eis 等）。
        action: &'static str,
        /// portal 侧原因（诊断用）。
        reason: String,
    },
    /// 授权对话框等待超时（无人值守的必然结果；重试需用户在场）。
    #[error("portal 授权等待超时（{0:.0}s）——对话框需用户在场确认")]
    Timeout(f64),
    /// 平台不支持（非 Linux / feature 未开等编译期不可能到达的运行时桩）。
    #[error("平台不支持：{0}")]
    Unsupported(&'static str),
}

impl PortalInitError {
    pub(super) fn portal(action: &'static str, reason: impl Into<String>) -> Self {
        Self::Portal {
            action,
            reason: reason.into(),
        }
    }
}

/// 四热键 → GlobalShortcuts 触发串映射（config 直通 + core 解析校验）。
///
/// config 组合串（`Ctrl+Alt+Right` 便携格式）与 GlobalShortcuts 规范的
/// preferred_trigger 同形——先经 [`HotkeySet::from_config`] 全量校验（保证
/// 四条都能被核心解析，portal 侧拒绝留给实测），再按
/// [`HotkeyId::label()`] 对应 config 字段产出 `(id, 描述, trigger)`。
///
/// # Errors
/// [`InputError::Platform`]：任一组合串非法（core 解析失败）。
pub fn portal_trigger_map(
    config: &HotkeysConfig,
) -> Result<[(HotkeyId, &'static str, String); 5], InputError> {
    let _set = HotkeySet::from_config(config).map_err(|error| InputError::Platform {
        action: "hotkey-parse",
        reason: error.to_string(),
    })?;
    Ok([
        (HotkeyId::Next, "xcontrol: Switch next", config.next.clone()),
        (
            HotkeyId::Prev,
            "xcontrol: Switch previous",
            config.prev.clone(),
        ),
        (
            HotkeyId::BackToHost,
            "xcontrol: Back to host",
            config.back_to_host.clone(),
        ),
        (
            HotkeyId::Pause,
            "xcontrol: Pause/Resume",
            config.pause.clone(),
        ),
        (
            HotkeyId::ReceiveFiles,
            "xcontrol: Receive files",
            config.receive_files.clone(),
        ),
    ])
}

/// portal 控制线程的阻塞执行器（`async_io::block_on`——portal futures 全链路
/// 挂在 ashpd/zbus 的 async-io 面上，reactor 在 block_on 泵动期间被调度）。
///
/// 执行器裁定（11-19-m6-release）：原实现为 tokio current-thread runtime +
/// ashpd "tokio" feature；gpui-base（gpui-pre-linux）自身启用 ashpd
/// "async-io"，feature 统一后两执行器并存触发 ashpd `compile_error!`——
/// app 构建（打包面）首次把两者拉进同一依赖图而暴露。portal 调用面相应整体
/// 切换 async-io 执行器（超时竞速 = [`race_timeout`]、多路事件选择 =
/// `futures_util::select!`，均为 tokio 同款 API 的执行器无关对位替换）。
pub(super) fn portal_block_on<F: Future>(fut: F) -> F::Output {
    async_io::block_on(fut)
}

/// 超时竞速的"到点"标记（对位 tokio Elapsed；Zero-sized）。
pub(super) mod race_timeout {
    /// 超时到点（仅作类型标记）。
    #[derive(Debug)]
    pub(super) struct Elapsed;
}

/// portal 调用的超时竞速（tokio::time::timeout 的对位替换——授权对话框等待
/// 上限，超时 = [`PortalInitError::Timeout`] 契约的执行器无关承载）。
pub(super) async fn race_timeout<F: Future>(
    timeout: Duration,
    fut: F,
) -> Result<F::Output, race_timeout::Elapsed> {
    let fut = std::pin::pin!(fut);
    let timer = async_io::Timer::after(timeout);
    match futures_util::future::select(fut, timer).await {
        futures_util::future::Either::Left((output, _)) => Ok(output),
        futures_util::future::Either::Right(_) => Err(race_timeout::Elapsed),
    }
}
