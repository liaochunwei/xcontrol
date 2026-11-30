//! Wayland 边缘手势回退（纯逻辑 [`GestureSensor`]）与 GlobalShortcuts portal 热键源。

use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use xcontrol_config::HotkeysConfig;
use xcontrol_core::hotkey::HotkeyId;
use xcontrol_proto::input::ScreenEdge;

use super::{PortalInitError, portal_block_on, portal_trigger_map, race_timeout};

// ============================================================
// §4 边缘手势回退（docs/05 §5 优先级 3、docs/06 §4 设置开关；纯逻辑）
// ============================================================

/// 手势判定参数（时间窗 + 位置窗；默认值 = docs/05 §5 的 Synergy 语义量级）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GestureConfig {
    /// 边缘双击判定窗（同边两次撞边的时间上限；docs/05 §5：500ms）。
    pub double_tap_window: Duration,
    /// 角落悬停保持时长（持续驻留才触发；docs/05 §5 死角量级 700ms）。
    pub corner_hold: Duration,
    /// 边缘判定带宽度（px；贴边多少像素算"撞边"）。
    pub edge_band_px: f64,
    /// 角落判定半径（px；角落双轴邻域）。
    pub corner_radius_px: f64,
}

impl Default for GestureConfig {
    fn default() -> Self {
        Self {
            double_tap_window: Duration::from_millis(500),
            corner_hold: Duration::from_millis(700),
            edge_band_px: 12.0,
            corner_radius_px: 16.0,
        }
    }
}

/// 四角（角落悬停命中；docs/05 §5 死角悬停 = 锁定/解锁语义，动作映射归
/// 上层——本模块只报事件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureCorner {
    /// 左上。
    TopLeft,
    /// 右上。
    TopRight,
    /// 左下。
    BottomLeft,
    /// 右下。
    BottomRight,
}

/// 手势命中。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureHit {
    /// 边缘双击（500ms 内两次撞同一边缘；docs/05 §5 切换语义）。
    EdgeDoubleTap {
        /// 命中的边缘。
        edge: ScreenEdge,
    },
    /// 角落悬停（死角驻留 hold 时长后触发一次）。
    CornerHover {
        /// 命中的角落。
        corner: GestureCorner,
    },
}

/// 边缘手势传感器（纯状态机，edge.rs 思路：判定与轮询/平台读取解耦）。
///
/// 时间由调用方注入（`feed(elapsed, point)` 的 `elapsed` = 传感器启动起的
/// 单调时长）——零时钟依赖，时间窗全量单测（无需 sleep）。
///
/// 语义：
/// - **撞边** = 样本进入边缘带（距边 ≤ [`GestureConfig::edge_band_px`]）；
///   进入带沿即"一击"，离开带重新武装；
/// - **双击** = 同边两击间隔 ≤ [`GestureConfig::double_tap_window`]；异边
///   不链（换边重置序列）；窗口过期重置；
/// - **角落** = 距角点 ≤ [`GestureConfig::corner_radius_px`]（角落优先于
///   边缘带——角落必然同时在边缘带内）；驻留 hold 触发一次，离开重置；
/// - 样本越界/非有限值忽略并保持状态（与 edge.rs 的容错一致）。
#[derive(Debug)]
pub struct GestureSensor {
    screen_w: f64,
    screen_h: f64,
    config: GestureConfig,
    /// 上一次撞边：(边缘, 时刻)；与 in_band 配合构成双击序列。
    last_tap: Option<(ScreenEdge, Duration)>,
    /// 当前是否在某边缘带内（进入沿记一击，重复样本不记）。
    in_band: Option<ScreenEdge>,
    /// 角落驻留状态：(角落, 进入时刻)。
    corner_enter: Option<(GestureCorner, Duration)>,
    /// 角落已触发（驻留期内只报一次）。
    corner_fired: bool,
}

impl GestureSensor {
    /// 构建传感器（单屏几何 px；Wayland 手势回退作用于主控单屏语义）。
    ///
    /// 几何非法（零/负尺寸）→ `None`。
    #[must_use]
    pub fn new(screen_size: (u32, u32), config: GestureConfig) -> Option<Self> {
        let (w, h) = (f64::from(screen_size.0), f64::from(screen_size.1));
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        Some(Self {
            screen_w: w,
            screen_h: h,
            config,
            last_tap: None,
            in_band: None,
            corner_enter: None,
            corner_fired: false,
        })
    }

    /// 喂入一个光标样本 → 去抖后的手势命中。
    ///
    /// 单拍最多产出一条命中（角落优先）；无命中返回 `None`。
    #[must_use]
    pub fn feed(&mut self, elapsed: Duration, point: (f64, f64)) -> Option<GestureHit> {
        let (px, py) = point;
        // 非有限值忽略（协议浮点拒绝语义；状态保持）。
        if !px.is_finite() || !py.is_finite() {
            return None;
        }
        // 角落判定（优先于边缘带）。
        let r = self.config.corner_radius_px;
        let (w, h) = (self.screen_w, self.screen_h);
        let corner = if px <= r && py <= r {
            Some((GestureCorner::TopLeft, (0.0, 0.0)))
        } else if px >= w - r && py <= r {
            Some((GestureCorner::TopRight, (w, 0.0)))
        } else if px <= r && py >= h - r {
            Some((GestureCorner::BottomLeft, (0.0, h)))
        } else if px >= w - r && py >= h - r {
            Some((GestureCorner::BottomRight, (w, h)))
        } else {
            None
        };
        if let Some((which, _)) = corner {
            let hit = match self.corner_enter {
                // 驻留到达 hold 且未触发过 → 触发一次。
                Some((entered, at))
                    if entered == which
                        && !self.corner_fired
                        && elapsed.saturating_sub(at) >= self.config.corner_hold =>
                {
                    self.corner_fired = true;
                    Some(GestureHit::CornerHover { corner: which })
                }
                Some(_) => None,
                None => {
                    self.corner_enter = Some((which, elapsed));
                    self.corner_fired = false;
                    None
                }
            };
            // 角落驻留同时在边缘带内——按语义角落优先，撞边序列不推进。
            self.in_band = None;
            return hit;
        }
        // 离开角落：重置驻留。
        self.corner_enter = None;
        self.corner_fired = false;
        // 边缘带判定。
        let band = self.config.edge_band_px;
        let edge = if px <= band {
            Some(ScreenEdge::Left)
        } else if px >= w - band {
            Some(ScreenEdge::Right)
        } else if py <= band {
            Some(ScreenEdge::Top)
        } else if py >= h - band {
            Some(ScreenEdge::Bottom)
        } else {
            None
        };
        match (edge, self.in_band) {
            (Some(which), None) => {
                // 进入带沿 = 一击（进入沿记，重复样本不重复记）。
                self.in_band = Some(which);
                match self.last_tap {
                    Some((same, at))
                        if same == which
                            && elapsed.saturating_sub(at) <= self.config.double_tap_window =>
                    {
                        self.last_tap = None; // 命中后重置序列（三击不连环）
                        Some(GestureHit::EdgeDoubleTap { edge: which })
                    }
                    _ => {
                        self.last_tap = Some((which, elapsed));
                        None
                    }
                }
            }
            (Some(_), Some(_)) => None, // 带内继续移动：不推进
            (None, Some(_)) => {
                self.in_band = None; // 离带重新武装（双击序列保持——带外逗号
                None // 不清 window，快速来回仍算双击的合法路径）
            }
            (None, None) => None,
        }
    }
}

// ============================================================
// §6 GlobalShortcuts portal 热键源（docs/05 §5 优先级 1）
// ============================================================

/// GlobalShortcuts portal 热键源：注册四热键 + Activated 事件轮询。
///
/// 线程模型：[`PortalHotkeys::start`] 起一个控制线程（`portal_block_on` 泵动，
/// 11-19-m6-release 执行器裁定）完成会话建立（**受 `timeout` 约束**——BindShortcuts 会弹一次性
/// 授权对话框，无人值守时超时返回 [`PortalInitError::Timeout`]），就绪握手
/// 后进入 select 事件循环；会话循环经 [`PortalHotkeys::poll`] 非阻塞拉取
/// [`HotkeyId`]（回调纪律：DBus 归控制线程，路由侧零 async）。
#[derive(Debug)]
pub struct PortalHotkeys {
    rx: Receiver<HotkeyId>,
    ctrl_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    control: Option<JoinHandle<()>>,
}

impl PortalHotkeys {
    /// 注册四热键（`timeout` = 授权对话框等待上限；无人值守探测传小值）。
    ///
    /// start 会**阻塞至就绪握手**（绑定确认或超时）——与 x11 后端 start 等
    /// StartOfData 凭证同款纪律（start 后立即 stop 不悬空会话）。
    ///
    /// # Errors
    /// [`PortalInitError`]：portal 失败 / 解析失败 / 授权超时。
    pub fn start(config: &HotkeysConfig, timeout: Duration) -> Result<Self, PortalInitError> {
        let triggers = portal_trigger_map(config).map_err(|error| PortalInitError::Portal {
            action: "hotkey-parse",
            reason: error.to_string(),
        })?;
        let (event_tx, event_rx) = channel();
        let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (ready_tx, ready_rx) = channel::<Result<(), PortalInitError>>();
        let mut ctrl_rx = ctrl_rx;
        let control = std::thread::Builder::new()
            .name("wayland-hotkey-portal".into())
            .spawn(move || {
                portal_block_on(async move {
                    // —— 会话建立（受 timeout 管：BindShortcuts 的授权对话框
                    //    在无人值守时永远不来，必须能超时脱身）——
                    let setup = async {
                        let portal = ashpd::desktop::global_shortcuts::GlobalShortcuts::new()
                            .await
                            .map_err(|error| ("proxy", error.to_string()))?;
                        let session = portal
                            .create_session(ashpd::desktop::CreateSessionOptions::default())
                            .await
                            .map_err(|error| ("create-session", error.to_string()))?;
                        let shortcuts: Vec<ashpd::desktop::global_shortcuts::NewShortcut> =
                            triggers
                                .iter()
                                .map(|(id, description, trigger)| {
                                    ashpd::desktop::global_shortcuts::NewShortcut::new(
                                        id.label(),
                                        *description,
                                    )
                                    .preferred_trigger(trigger.as_str())
                                })
                                .collect();
                        let bound = portal
                            .bind_shortcuts(
                                &session,
                                &shortcuts,
                                None,
                                ashpd::desktop::global_shortcuts::BindShortcutsOptions::default(),
                            )
                            .await
                            .map_err(|error| ("bind-shortcuts", error.to_string()))?;
                        let bound = bound
                            .response()
                            .map_err(|error| ("bind-shortcuts-response", error.to_string()))?;
                        // 回读平台实际解释的绑定（trigger_description = 实测
                        // 凭证；preferred_trigger 与平台解析差异在此显形）。
                        for shortcut in bound.shortcuts() {
                            tracing::debug!(
                                target: "input::wayland",
                                id = shortcut.id(),
                                trigger = shortcut.trigger_description(),
                                "Wayland GlobalShortcuts registered"
                            );
                        }
                        // portal 持活必须（信号流借用其连接）——随外层 future。
                        Ok::<_, (&'static str, String)>((portal, session))
                    };
                    use futures_util::{FutureExt, StreamExt};
                    let (portal, session) = match race_timeout(timeout, setup).await {
                        Ok(Ok(ready)) => ready,
                        Ok(Err((action, reason))) => {
                            let _ = ready_tx.send(Err(PortalInitError::portal(action, reason)));
                            return;
                        }
                        // 超时 = 授权对话框等待上限——契约类型 Timeout（无人值守
                        // 移交语义，调用方按此分支识别"需用户在场"）。
                        Err(_elapsed) => {
                            let _ =
                                ready_tx.send(Err(PortalInitError::Timeout(timeout.as_secs_f64())));
                            return;
                        }
                    };
                    // 信号流在同一外层 future 内创建（borrow portal 不跨边界）。
                    let mut activated = match portal.receive_activated().await {
                        Ok(stream) => std::pin::pin!(stream),
                        Err(error) => {
                            let _ = ready_tx.send(Err(PortalInitError::portal(
                                "receive-activated",
                                error.to_string(),
                            )));
                            return;
                        }
                    };
                    if ready_tx.send(Ok(())).is_err() {
                        // 调用方已放弃（start 的握手 recv 出错）——收尾退出。
                        let _ = session.close().await;
                        return;
                    }
                    // —— 事件循环（不受 timeout 管；Stop 或流终止退出；
                    //    futures_util::select! 对位 tokio::select!——宏内部
                    //    自行 stack-pin，借用流可跨迭代轮询）——
                    loop {
                        futures_util::select! {
                            item = activated.next().fuse() => match item {
                                Some(event) => {
                                    let id = match event.shortcut_id() {
                                        "next" => Some(HotkeyId::Next),
                                        "prev" => Some(HotkeyId::Prev),
                                        "back_to_host" => Some(HotkeyId::BackToHost),
                                        "pause" => Some(HotkeyId::Pause),
                                        "receive_files" => Some(HotkeyId::ReceiveFiles),
                                        _ => None,
                                    };
                                    if let Some(id) = id {
                                        // 满即丢弃（热路径背压策略；动作仍由
                                        // 下一拍重复触发补偿）。
                                        let _ = event_tx.send(id);
                                    } else {
                                        tracing::debug!(
                                            target: "input::wayland",
                                            id = event.shortcut_id(),
                                            "ignoring unknown Wayland shortcut id"
                                        );
                                    }
                                }
                                None => break, // 信号流终止（portal 断开）
                            },
                            _ = ctrl_rx.recv().fuse() => break, // Stop（发送端全丢弃）
                        }
                    }
                    let _ = session.close().await;
                });
            })
            .map_err(|error| PortalInitError::portal("thread", error.to_string()))?;
        // 就绪握手（绑定确认或失败原因；此处阻塞是有界的——线程侧有 timeout）。
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                rx: event_rx,
                ctrl_tx: Some(ctrl_tx),
                control: Some(control),
            }),
            Ok(Err(error)) => {
                let _ = control.join();
                Err(error)
            }
            Err(recv_error) => Err(PortalInitError::portal(
                "thread",
                format!("热键控制线程崩溃：{recv_error}"),
            )),
        }
    }

    /// 拉取一个已激活的热键（非阻塞；无事件返回 `None`）。
    #[must_use]
    pub fn poll(&mut self) -> Option<HotkeyId> {
        self.rx.try_recv().ok()
    }

    /// 停止会话（close + join 控制线程）。
    ///
    /// # Errors
    /// [`PortalInitError::Portal`]：控制线程 join 失败（panic 传播）。
    pub fn stop(mut self) -> Result<(), PortalInitError> {
        self.stop_impl();
        match self.control.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| PortalInitError::portal("join", "热键控制线程 panic".to_owned())),
            None => Ok(()),
        }
    }

    /// 停止信号（Drop 与 stop 共用；丢发送端 → 控制线程 recv None → 退出）。
    fn stop_impl(&mut self) {
        self.ctrl_tx = None;
    }
}

impl Drop for PortalHotkeys {
    fn drop(&mut self) {
        // 尽力停止：丢发送端触发线程退出（不 join——Drop 不阻塞；显式 stop()
        // 才等待）。
        self.stop_impl();
    }
}
