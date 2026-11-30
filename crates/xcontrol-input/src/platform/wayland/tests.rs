use std::time::Duration;

use xcontrol_config::HotkeysConfig;
use xcontrol_core::hotkey::HotkeyId;
use xcontrol_core::sink::{InputSink, SinkError};
use xcontrol_proto::input::{Axis, InputEvent, KeyState, MouseButton, ScreenEdge};
use xcontrol_proto::xkey::{
    KEY_A, KEY_F15, KEY_LEFT_ALT, KEY_LEFT_CTRL, KEY_LEFT_SHIFT, KEY_RIGHT,
};

use super::uinput::{
    OutputGeometry, abs_normalized, advance_axis, axis_report, calibration_size,
    outputs_union_pixels,
};
use super::*;

/// KDE 触发角机制实验（#[ignore]，KDE Wayland 实机 + **人工观察**）：
/// REL 相对移动把光标推向**左上角**并驻留 3s。判据：kwin 触发角（左上
/// 角动作）在 REL 路径下触发 = kwin 边缘判定对 REL 响应、对受控 ABS
/// 注入路径不响应（修法定向：受控移动注入改 REL/混合双设备）；不触发
/// = kwin 触发角另有条件（回 0.1.x 池）。
///
/// ssh 会话可跑（uinput 写内核无需桌面环境）；观察在用户桌面。
/// 运行：`cargo test -p xcontrol-input --features wayland -- --ignored
/// kwin_corner_rel_probe --nocapture`
#[test]
#[ignore = "KDE 触发角实验：需实机人工观察 kwin 触发角"]
fn kwin_corner_rel_probe() {
    let mut inj = super::UinputInjector::auto().expect("uinput 设备");
    std::thread::sleep(Duration::from_millis(300));
    // 先大步长推向右下（远离角落，制造"从内侧接近"的轨迹）。
    for _ in 0..40 {
        let _ = inj.probe_rel(60, 60);
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500));
    // 渐进加大负推左上角（REL 过 kwin 加速曲线，递增步长保底穿出）。
    for i in 0..60u32 {
        let step = -(100i32 + (i as i32) * 80);
        let _ = inj.probe_rel(step, step);
        std::thread::sleep(Duration::from_millis(30));
    }
    println!("已推向左上角，驻留 3s——请观察 kwin 触发角是否触发");
    std::thread::sleep(Duration::from_secs(3));
    println!("实验结束");
}

// —— §1 权限探测 ——

/// 权限探测不 panic 且三态语义自洽（可用 ⇔ 无引导文案；本机非 Linux 时
/// 节点缺失 → NodeMissing 是合法结果）。
#[test]
fn uinput_status_trichotomy() {
    let status = uinput_status();
    match &status {
        UinputStatus::Available => assert!(status.guidance().is_none()),
        UinputStatus::NodeMissing | UinputStatus::Denied => {
            assert!(status.guidance().is_some());
        }
    }
    assert_eq!(
        status.is_available(),
        matches!(status, UinputStatus::Available)
    );
}

/// 引导文案不含安全码/密钥（docs/07 红线；文案可读）。
#[test]
fn guidance_has_no_secrets() {
    for status in [UinputStatus::NodeMissing, UinputStatus::Denied] {
        let text = status.guidance().expect("不可用状态必有引导");
        assert!(!text.to_lowercase().contains("password"));
        assert!(!text.contains("secret"));
    }
}

// —— §2 键码/按键映射（纯函数） ——

/// XKey → evdev 全表抽样：字母/修饰键/功能键（x11keymap 同源）。
#[test]
fn xkey_to_evdev_table_samples() {
    assert_eq!(xkey_to_evdev(KEY_A), Some(30)); // evdev KEY_A = 30
    assert_eq!(xkey_to_evdev(KEY_LEFT_CTRL), Some(29));
    assert_eq!(xkey_to_evdev(KEY_LEFT_ALT), Some(56));
    assert_eq!(xkey_to_evdev(KEY_F15), Some(185)); // EVDEV_TABLE：F13=183 → F15=185
    // 反查回环（捕获方向）。
    assert_eq!(evdev_to_xkey(30), Some(KEY_A));
    assert_eq!(evdev_to_xkey(0xFFFF), None); // 超出 u8 → None
}

/// 鼠标键映射：协议 wire 序（Left=0, Middle=1, Right=2…）→ BTN 码。
#[test]
fn mouse_button_maps() {
    assert_eq!(mouse_button_to_evdev(MouseButton::Left), 0x110);
    assert_eq!(mouse_button_to_evdev(MouseButton::Right), 0x111);
    assert_eq!(mouse_button_to_evdev(MouseButton::Middle), 0x112);
    assert_eq!(mouse_button_to_evdev(MouseButton::Back), 0x113);
    assert_eq!(mouse_button_to_evdev(MouseButton::Forward), 0x114);
    // 反查全回环。
    for button in [
        MouseButton::Left,
        MouseButton::Middle,
        MouseButton::Right,
        MouseButton::Back,
        MouseButton::Forward,
    ] {
        assert_eq!(
            evdev_to_mouse_button(u32::from(mouse_button_to_evdev(button))),
            Some(button)
        );
    }
    assert_eq!(evdev_to_mouse_button(0x118), None);
}

// —— §2.1 屏幕像素探测（11-22 边缘回切修复轮） ——

/// ABS 域归一化：端点容差带收敛（±1 单位 → 0.0/1.0）+ 中段比例换算。
/// uinput `cursor_normalized` 的域换算契约（与 edge.rs
/// `EDGE_TOLERANCE_POINTS` 同型——1 ABS 单位 = 1 像素）。
#[test]
fn abs_normalization_snaps_endpoints_and_scales() {
    // 端点与 ±1 单位容差带。
    assert_eq!(abs_normalized(0, 1919), 0.0);
    assert_eq!(abs_normalized(1, 1919), 0.0);
    assert_eq!(abs_normalized(1919, 1919), 1.0);
    assert_eq!(abs_normalized(1918, 1919), 1.0);
    // 中段：精确比例换算、不触发容差带（4K 域 max = 3839：1920 ≈ 0.50013）。
    assert!((abs_normalized(1920, 3839) - 1920.0 / 3839.0).abs() < 1e-6);
    assert!((abs_normalized(960, 1919) - 960.0 / 1919.0).abs() < 1e-6);
    // 1 单位 = 1 像素：max-2 不收敛（容差带内边界精确）。
    assert!((abs_normalized(1917, 1919) - 1917.0 / 1919.0).abs() < 1e-6);
    // warp 可把 virt 推过域上界（x=1.0 → px = w > max）：clamp 到 1.0。
    assert_eq!(abs_normalized(1920, 1919), 1.0);
    assert_eq!(abs_normalized(-5, 1919), 0.0);
}

/// 顶边行程推进（11-24 回切行程补偿，docs/02 §4.2 反向回报取值范围扩展）：
/// 屏内推进不累计；恰好到边行程为 0；越过上界累加超出量、越过下界累加负量
/// （多拍累加）；贴边且本轴无位移时保留；严格回到屏内清零。
#[test]
fn advance_axis_accumulates_beyond_edges_and_clears_inside() {
    // 屏内推进：位置前移，行程恒 0。
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(500, 30, 1919, &mut overflow), 530);
    assert_eq!(overflow, 0.0);
    // 恰好到边：无越界，行程 0。
    assert_eq!(advance_axis(1889, 30, 1919, &mut overflow), 1919);
    assert_eq!(overflow, 0.0, "恰好到边不算越界");

    // 越过上界：超出量累加（正值 = 推出右/下边界），位置钳在 max。
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(1910, 50, 1919, &mut overflow), 1919);
    assert_eq!(overflow, 41.0, "一步越过：仅超出边界的 41 格计入行程");
    assert_eq!(advance_axis(1919, 25, 1919, &mut overflow), 1919);
    assert_eq!(overflow, 66.0, "多拍累加");
    // 贴边且本轴无位移：行程保留（这一拍只沿另一轴移动）。
    assert_eq!(advance_axis(1919, 0, 1919, &mut overflow), 1919);
    assert_eq!(overflow, 66.0, "贴边无位移时行程保留");
    // 严格回到屏内：行程清零。
    assert_eq!(advance_axis(1919, -1, 1919, &mut overflow), 1918);
    assert_eq!(overflow, 0.0, "严格回到屏内即清零");
    // 回到屏内后无位移：仍为 0。
    assert_eq!(advance_axis(1918, 0, 1919, &mut overflow), 1918);
    assert_eq!(overflow, 0.0);

    // 越过下界：累加负量（= 推出左/上边界），位置钳在 0。
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(5, -12, 1919, &mut overflow), 0);
    assert_eq!(overflow, -7.0, "一步越过：仅超出边界的 7 格计入");
    assert_eq!(advance_axis(0, -5, 1919, &mut overflow), 0);
    assert_eq!(overflow, -12.0);
    // 贴边无位移保留；回屏内清零。
    assert_eq!(advance_axis(0, 0, 1919, &mut overflow), 0);
    assert_eq!(overflow, -12.0);
    assert_eq!(advance_axis(0, 3, 1919, &mut overflow), 3);
    assert_eq!(overflow, 0.0);
}

/// 顶边行程推进的防御面：起点在域外（warp 取 x=1.0 → virt = w = max + 1）时
/// 越出域的 1 格不计入行程；极大步长不溢出（饱和加法）。
#[test]
fn advance_axis_ignores_overshoot_from_warp_and_never_overflows() {
    // 起点在域外：先按边界起算。
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(1920, 0, 1919, &mut overflow), 1919);
    assert_eq!(overflow, 0.0, "无位移：域外起点收敛到边界，行程仍为 0");
    assert_eq!(advance_axis(1920, 3, 1919, &mut overflow), 1919);
    assert_eq!(overflow, 3.0, "只计本次推进的 3 格（不是 4）");
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(1920, -3, 1919, &mut overflow), 1916);
    assert_eq!(overflow, 0.0);
    // 负侧域外起点对称。
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(-2, 0, 1919, &mut overflow), 0);
    assert_eq!(overflow, 0.0);
    // 极大步长：不 panic（饱和加法），超出量按 f32 计。
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(0, i32::MAX, 1919, &mut overflow), 1919);
    assert_eq!(overflow, (i32::MAX - 1919) as f32);
    assert!(overflow.is_finite(), "行程恒有限（wire 解码只校验有限性）");
}

/// 回报值映射（11-24）：有行程时回报端点之外的值——推出右/下边界回报
/// `1.0 + 行程`，推出左/上边界回报负值；无行程时维持端点收敛值（取值仍在
/// [0, 1]，与 11-22 契约一致）。
#[test]
fn axis_report_extends_beyond_endpoints_only_with_overflow() {
    // 无行程：原值不变（端点与中段）。
    assert_eq!(axis_report(1.0, 0.0), 1.0);
    assert_eq!(axis_report(0.0, 0.0), 0.0);
    assert_eq!(
        axis_report(abs_normalized(960, 1919), 0.0),
        abs_normalized(960, 1919)
    );
    // 推出右/下边界：1.0 + 行程。
    assert_eq!(axis_report(1.0, 37.0), 38.0);
    assert_eq!(axis_report(0.5, 0.25), 1.25, "只看行程符号，不依赖归一化值");
    // 推出左/上边界：直接回报负值。
    assert_eq!(axis_report(0.0, -12.5), -12.5);
    assert_eq!(axis_report(0.5, -3.0), -3.0);
    // 端到端：推进函数的行程经映射即 wire 取值。
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(1919, 120, 1919, &mut overflow), 1919);
    assert_eq!(axis_report(abs_normalized(1919, 1919), overflow), 121.0);
    let mut overflow = 0.0_f32;
    assert_eq!(advance_axis(0, -80, 1919, &mut overflow), 0);
    assert_eq!(axis_report(abs_normalized(0, 1919), overflow), -80.0);
}

/// 兜底标定决策：探针 None → 1920×1080（无 wayland 环境的 fallback 路径
/// ——CI 无 GUI / SSH 非交互 shell；探针 Some 原样透传）。
#[test]
fn calibration_size_falls_back_without_probe() {
    assert_eq!(calibration_size(None), (1920, 1080));
    assert_eq!(calibration_size(Some((3840, 2160))), (3840, 2160));
}

/// 多输出并集：单输出原样、双输出包围盒、负坐标（左挂副屏）包围盒、
/// 零尺寸输出跳过、空/全零输出 → None（fallback 入口）。
#[test]
fn outputs_union_pixels_bounding_box() {
    let geo = |x: i32, y: i32, w: u32, h: u32| OutputGeometry {
        position: (x, y),
        size: (w, h),
    };
    // 单输出（4K 实机）原样。
    assert_eq!(
        outputs_union_pixels(&[geo(0, 0, 3840, 2160)]),
        Some((3840, 2160))
    );
    // 双输出横排（主屏右侧副屏）：并集宽 = 3840 + 1920。
    assert_eq!(
        outputs_union_pixels(&[geo(0, 0, 3840, 2160), geo(3840, 0, 1920, 1080)]),
        Some((5760, 2160))
    );
    // 负坐标（主屏左侧副屏）：包围盒含负区间。
    assert_eq!(
        outputs_union_pixels(&[geo(-1920, 108, 1920, 1080), geo(0, 0, 2560, 1440)]),
        Some((4480, 1440))
    );
    // 垂直堆叠。
    assert_eq!(
        outputs_union_pixels(&[geo(0, 0, 1920, 1080), geo(0, 1080, 1920, 1080)]),
        Some((1920, 2160))
    );
    // 零尺寸输出跳过（几何异常防御）。
    assert_eq!(
        outputs_union_pixels(&[geo(0, 0, 0, 1080), geo(0, 0, 1920, 1080)]),
        Some((1920, 1080))
    );
    // 空 / 全零 → None（调用方走兜底标定）。
    assert_eq!(outputs_union_pixels(&[]), None);
    assert_eq!(outputs_union_pixels(&[geo(0, 0, 0, 0)]), None);
}

// —— §3 能力探测表 ——

/// 探测表结构恒三行（KDE/GNOME/wlroots，C-2）；本机非 Wayland 时全行
/// Untested（探测失败走降级——不 panic）。
#[test]
fn capability_table_shape() {
    let table = CapabilityTable::probe();
    assert_eq!(table.rows.len(), 3);
    assert_eq!(table.rows[0].compositor, Compositor::Kde);
    assert_eq!(table.rows[1].compositor, Compositor::Gnome);
    assert_eq!(table.rows[2].compositor, Compositor::Wlroots);
    // 未实测行必须是 Untested（诚实三态；docs/06 §4 降级提示依据）。
    for row in &table.rows {
        if row.compositor != Compositor::detect() {
            assert_eq!(row.capture.status, CapStatus::Untested);
        }
    }
}

/// compositor 识别（env 注入不安全——只测 Unknown 兜底与 label 映射）。
#[test]
fn compositor_labels() {
    assert_eq!(Compositor::Kde.label(), "KDE");
    assert_eq!(Compositor::Wlroots.label(), "wlroots");
}

// —— §4 边缘手势（纯逻辑全量） ——

/// 1000×1000 屏 + 默认参数的传感器。
fn sensor() -> GestureSensor {
    GestureSensor::new((1000, 1000), GestureConfig::default()).expect("合法几何")
}

/// 边缘双击：同边 500ms 内两击触发一次，重置后需再来一轮。
#[test]
fn edge_double_tap_within_window() {
    let mut s = sensor();
    let t = |ms: u64| Duration::from_millis(ms);
    // 第一击：进带沿（右缘带 12px：x ≥ 988）。
    assert_eq!(s.feed(t(0), (995.0, 500.0)), None);
    // 带内继续移动：不推进。
    assert_eq!(s.feed(t(50), (999.0, 500.0)), None);
    // 出带重新武装。
    assert_eq!(s.feed(t(100), (500.0, 500.0)), None);
    // 第二击（同边，间隔 300ms ≤ 500ms）：触发。
    assert_eq!(
        s.feed(t(400), (993.0, 500.0)),
        Some(GestureHit::EdgeDoubleTap {
            edge: ScreenEdge::Right
        })
    );
    // 命中后序列重置：新一轮双击照常触发（进带→出带→进带）。
    assert_eq!(s.feed(t(450), (500.0, 500.0)), None);
    assert_eq!(s.feed(t(500), (999.0, 500.0)), None); // 新基线
    assert_eq!(s.feed(t(550), (500.0, 500.0)), None);
    assert_eq!(
        s.feed(t(600), (993.0, 500.0)),
        Some(GestureHit::EdgeDoubleTap {
            edge: ScreenEdge::Right
        }) // 间隔 100ms
    );
}

/// 双击窗口过期：间隔 > 500ms → 第二击只重置基线，不触发。
#[test]
fn edge_double_tap_window_expires() {
    let mut s = sensor();
    let t = |ms: u64| Duration::from_millis(ms);
    assert_eq!(s.feed(t(0), (999.0, 500.0)), None);
    assert_eq!(s.feed(t(100), (500.0, 500.0)), None);
    assert_eq!(s.feed(t(700), (995.0, 500.0)), None); // 700ms > 500ms：过期，重置基线
    assert_eq!(s.feed(t(750), (500.0, 500.0)), None);
    assert_eq!(
        s.feed(t(800), (995.0, 500.0)),
        Some(GestureHit::EdgeDoubleTap {
            edge: ScreenEdge::Right
        }) // 新基线 + 100ms 第二击
    );
}

/// 异边不链：左击后换右击，双击不触发（换边重置序列）。
#[test]
fn edge_double_tap_requires_same_edge() {
    let mut s = sensor();
    let t = |ms: u64| Duration::from_millis(ms);
    assert_eq!(s.feed(t(0), (5.0, 500.0)), None); // 左缘一击（基线 = Left）
    assert_eq!(s.feed(t(100), (500.0, 500.0)), None); // 出带
    assert_eq!(s.feed(t(200), (995.0, 500.0)), None); // 右缘击：异边 → 重置基线为 Right，不触发
    assert_eq!(s.feed(t(250), (500.0, 500.0)), None); // 出带
    assert_eq!(
        s.feed(t(300), (995.0, 500.0)),
        Some(GestureHit::EdgeDoubleTap {
            edge: ScreenEdge::Right
        }) // 同边（Right）窗口内第二击
    );
}

/// 角落悬停：驻留 ≥700ms 触发一次；驻留期内不重复；离开重置。
#[test]
fn corner_hover_hold_and_rearm() {
    let mut s = sensor();
    let t = |ms: u64| Duration::from_millis(ms);
    // 左上角（半径 16px）内驻留。
    assert_eq!(s.feed(t(0), (3.0, 4.0)), None); // 进入
    assert_eq!(s.feed(t(300), (5.0, 5.0)), None); // 未达 hold
    assert_eq!(
        s.feed(t(700), (2.0, 8.0)),
        Some(GestureHit::CornerHover {
            corner: GestureCorner::TopLeft
        })
    );
    // 驻留继续：不再触发（corner_fired 闩锁）。
    assert_eq!(s.feed(t(1000), (1.0, 1.0)), None);
    // 离开角落重置 → 重新驻留可再触发。
    assert_eq!(s.feed(t(1100), (500.0, 500.0)), None);
    assert_eq!(s.feed(t(1200), (4.0, 4.0)), None);
    assert_eq!(
        s.feed(t(1900), (4.0, 4.0)),
        Some(GestureHit::CornerHover {
            corner: GestureCorner::TopLeft
        })
    );
}

/// 角落四象限各自命中；角落优先于边缘带（角落样本不推进撞边序列）。
#[test]
fn corner_quadrants_take_precedence() {
    let mut s = sensor();
    let t = |ms: u64| Duration::from_millis(ms);
    // 右下角。
    assert_eq!(s.feed(t(0), (995.0, 997.0)), None);
    assert_eq!(
        s.feed(t(700), (999.0, 995.0)),
        Some(GestureHit::CornerHover {
            corner: GestureCorner::BottomRight
        })
    );
    // 角落样本不推进撞边序列：角落进出不影响撞边基线的准确性。
    let mut s = sensor();
    assert_eq!(s.feed(t(0), (995.0, 995.0)), None); // 右下角进入（角落优先）
    assert_eq!(s.feed(t(100), (999.0, 500.0)), None); // 出角落 → 右缘一击（基线 R,100）
    assert_eq!(s.feed(t(200), (995.0, 997.0)), None); // 回右下角（角落优先，不推进边）
    assert_eq!(
        s.feed(t(300), (999.0, 500.0)),
        Some(GestureHit::EdgeDoubleTap {
            edge: ScreenEdge::Right
        }) // 出角落进带 = 第二击（间隔 200ms）
    );
    assert_eq!(s.feed(t(400), (500.0, 500.0)), None); // 出带（命中后基线已重置）
    assert_eq!(s.feed(t(450), (999.0, 500.0)), None); // 新基线第一击
}

/// 异常样本：非有限值/越界屏外忽略且状态保持。
#[test]
fn gesture_ignores_invalid_samples() {
    let mut s = sensor();
    let t = |ms: u64| Duration::from_millis(ms);
    // 先制造一击。
    assert_eq!(s.feed(t(0), (999.0, 500.0)), None);
    // 非有限值。
    assert_eq!(s.feed(t(100), (f64::NAN, 500.0)), None);
    assert_eq!(s.feed(t(100), (f64::INFINITY, 500.0)), None);
    // 越界（屏外远点）。
    assert_eq!(s.feed(t(100), (5000.0, 500.0)), None);
    // 回内 + 再击（时间窗内）→ 仍触发（状态未被异常样本破坏）。
    assert_eq!(s.feed(t(150), (500.0, 500.0)), None);
    assert_eq!(
        s.feed(t(200), (995.0, 500.0)),
        Some(GestureHit::EdgeDoubleTap {
            edge: ScreenEdge::Right
        })
    );
}

/// 零/负尺寸几何拒绝。
#[test]
fn gesture_rejects_bad_geometry() {
    assert!(GestureSensor::new((0, 100), GestureConfig::default()).is_none());
    assert!(GestureSensor::new((100, 0), GestureConfig::default()).is_none());
}

// —— §5 触发串映射 ——

/// 默认 config → 四热键映射（label 与 core HotkeyId::label 同源）。
#[test]
fn trigger_map_defaults() {
    let config = HotkeysConfig::default();
    let map = portal_trigger_map(&config).expect("默认热键必过解析");
    assert_eq!(map.len(), 5);
    assert_eq!(map[0].0, HotkeyId::Next);
    assert_eq!(map[0].2, "Ctrl+Alt+Right");
    assert_eq!(map[1].0, HotkeyId::Prev);
    assert_eq!(map[2].0, HotkeyId::BackToHost);
    assert_eq!(map[3].0, HotkeyId::Pause);
    assert_eq!(map[3].2, "Ctrl+Alt+P");
    assert_eq!(map[4].0, HotkeyId::ReceiveFiles);
    assert_eq!(map[4].2, "Ctrl+Alt+V");
}

/// 非法组合串 → core 解析校验拦截（错误可读）。
#[test]
fn trigger_map_rejects_invalid() {
    let config = HotkeysConfig {
        pause: "Ctrl+".into(), // 空段
        ..HotkeysConfig::default()
    };
    let error = portal_trigger_map(&config).expect_err("非法串必拒");
    assert!(error.to_string().contains("hotkey-parse") || error.to_string().contains("热键"));
}

/// KeyState 语义对齐（EIS Press/Released ↔ wire Down/Up 的映射依据）。
#[test]
fn key_state_wire_semantics() {
    assert_ne!(KeyState::Down, KeyState::Up);
    assert_eq!(xkey_to_evdev(KEY_RIGHT), Some(106)); // evdev KEY_RIGHT = 106
    assert_eq!(xkey_to_evdev(KEY_LEFT_SHIFT), Some(42));
}

// —— 实机/交互项（#[ignore]；远端配方见模块文档） ——

/// uinput 注入冒烟：权限允许时创建设备 + 注入 F15 down/up + release_all。
///
/// 运行（lsdark-eos 实测，ACL `user:lsdark:rw-`）：
/// `cargo test -p xcontrol-input --features wayland -- --ignored --nocapture`
#[test]
#[ignore = "uinput 实机冒烟（写真实虚拟设备事件）"]
fn uinput_inject_smoke() {
    let status = uinput_status();
    assert_eq!(
        status,
        UinputStatus::Available,
        "uinput 不可用：{:?}",
        status.guidance()
    );
    let mut injector = UinputInjector::new((1920, 1080)).expect("设备创建");
    injector
        .inject(&InputEvent::Key {
            code: KEY_F15,
            state: KeyState::Down,
        })
        .expect("F15 down 注入");
    injector
        .inject(&InputEvent::Key {
            code: KEY_F15,
            state: KeyState::Up,
        })
        .expect("F15 up 注入");
    injector
        .inject(&InputEvent::MouseMoveRel { dx: 5.0, dy: -3.0 })
        .expect("相对移动注入");
    injector
        .inject(&InputEvent::Wheel {
            axis: Axis::Vertical,
            delta: 1.0,
        })
        .expect("滚轮注入");
    // 鼠标键（BTN_* 码位声明回归——check 11-19：EVDEV_TABLE 无 BTN 码，
    // 未声明时内核按 keybit 过滤注入，按钮必然无效）。
    injector
        .inject(&InputEvent::MouseButton {
            button: MouseButton::Left,
            state: KeyState::Down,
        })
        .expect("左键 down 注入");
    injector
        .inject(&InputEvent::MouseButton {
            button: MouseButton::Left,
            state: KeyState::Up,
        })
        .expect("左键 up 注入");
    injector.release_all().expect("release_all");
    println!("uinput 注入冒烟完成（F15 + 相对移动 + 滚轮 + 左键；KDE 侧应为无感事件）");
}

/// Text 事件在 uinput 路径必须干净拒绝（CAP_UNICODE ❌ 能力协商依据）。
#[test]
#[ignore = "依赖 uinput 实机（同冒烟环境）"]
fn uinput_text_rejected() {
    let mut injector = UinputInjector::new((1920, 1080)).expect("设备创建");
    let error = injector
        .inject(&InputEvent::Text {
            utf8: "汉字".into(),
        })
        .expect_err("Text 必拒");
    assert!(matches!(error, SinkError::Unsupported(_)));
}

/// 能力探测表实机（KDE 会话内运行）：KDE 行回填实测值。
#[test]
#[ignore = "DBus 会话内实机探测（Wayland 会话）"]
fn capability_probe_live_kde() {
    let table = CapabilityTable::probe();
    let row = &table.rows[0];
    println!("KDE 行：{row:?}");
    println!("GNOME 行：{:?}", table.rows[1]);
    println!("wlroots 行：{:?}", table.rows[2]);
    assert_eq!(Compositor::detect(), Compositor::Kde, "非 KDE 会话环境");
    assert!(row.inject_uinput.is_available(), "uinput 权限探测");
    assert!(row.capture.is_available(), "InputCapture portal 探测");
    assert!(
        row.hotkey_portal.is_available(),
        "GlobalShortcuts portal 探测"
    );
}

/// uinput 自动标定构造实机（Wayland 会话 + `/dev/uinput` 可写；11-22 修复
/// 轮）：ABS 域 = wl_output 真实分辨率并集；`cursor_normalized` 端点换算
/// 冒烟（右缘 warp → 1.0、上缘 warp → 0.0——主控极值判定的回报契约）。
#[test]
#[ignore = "uinput 实机（Wayland 会话 + /dev/uinput 可写）"]
fn uinput_auto_calibration_live() {
    let mut injector = UinputInjector::auto().expect("auto 构造（探测 + 设备创建）");
    injector.warp(0, 0.5, 0.5).expect("中心 warp");
    let (cx, cy) = injector.cursor_normalized().expect("中心采样");
    println!("中心采样：({cx}, {cy})（域 4K 时 ≈ 0.5001）");
    injector.warp(0, 1.0, 0.0).expect("右缘 warp");
    let (x, y) = injector.cursor_normalized().expect("端点采样");
    assert_eq!(x, 1.0, "右缘 warp 后归一化 x = 1.0（端点契约）");
    assert_eq!(y, 0.0, "上缘 warp 后归一化 y = 0.0（端点契约）");
    injector.release_all().expect("release_all");
    println!("uinput 自动标定冒烟完成（真实分辨率 ABS 域 + 端点采样）");
}

/// wl_output 枚举实机（Wayland 会话内运行；11-22 修复轮）：真实分辨率
/// 并集打印——uinput ABS 域标定事实源的实测取证（4K 屏预期 (3840, 2160)）。
#[test]
#[ignore = "wl_output 实机探测（Wayland 会话；WAYLAND_DISPLAY/XDG_RUNTIME_DIR 在位）"]
fn screen_probe_live_wayland() {
    let size = probe_screen_pixels();
    println!("wl_output 枚举结果：{size:?}");
    assert!(
        size.is_some(),
        "Wayland 会话内应枚举成功（SSH 非交互 shell 需显式导出 WAYLAND_DISPLAY/XDG_RUNTIME_DIR）"
    );
}

/// GlobalShortcuts 注册实测：KDE 弹授权对话框（在场即点；无人值守超时）。
///
/// 实测配方见模块文档；`--ignored --nocapture`。
#[test]
#[ignore = "交互授权（对话框需用户在场）——无人值守传 3s 超时取证"]
fn portal_hotkeys_bind_smoke() {
    let config = HotkeysConfig::default();
    match PortalHotkeys::start(&config, Duration::from_secs(3)) {
        Ok(mut hotkeys) => {
            println!("四热键注册成功（授权完成）；等待 5s 观察触发…");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if let Some(id) = hotkeys.poll() {
                    println!("热键触发：{id:?}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            hotkeys.stop().expect("停止");
        }
        Err(error @ PortalInitError::Timeout(_)) => {
            println!("授权超时（无人值守预期）——对话框移交用户在场测试：{error}");
        }
        Err(error) => panic!("portal 失败：{error}"),
    }
}

/// InputCapture 会话实测：zones + barriers + enable（授权对话框移交项）。
#[test]
#[ignore = "交互授权（对话框需用户在场）——无人值守传 3s 超时取证"]
fn portal_capture_probe() {
    match PortalCaptureSource::start(Duration::from_secs(3)) {
        Ok(mut source) => {
            println!("捕获会话就绪（zones/barriers/enable 完成）；空转 1s 观察事件…");
            std::thread::sleep(Duration::from_millis(1000));
            let mut out = Vec::new();
            crate::InputSource::poll(&mut source, &mut out);
            println!("捕获事件数（空转应为 0）：{}", out.len());
            println!("mods 快照：{:?}", crate::InputSource::mods(&source));
            source.release(ScreenEdge::Right);
            source.stop().expect("停止");
        }
        Err(error @ PortalInitError::Timeout(_)) => {
            println!("授权超时（无人值守预期）：{error}");
        }
        Err(error) => panic!("portal 失败：{error}"),
    }
}

/// RemoteDesktop 注入实测：select_devices/start/connect_to_eis（授权移交）。
#[test]
#[ignore = "交互授权（对话框需用户在场）——无人值守传 3s 超时取证"]
fn remote_desktop_probe() {
    match PortalInjector::start((1920, 1080), Duration::from_secs(3)) {
        Ok(mut injector) => {
            println!("注入会话就绪（授权完成）；释放资源…");
            injector.release_all().expect("release_all");
            injector.stop().expect("停止");
        }
        Err(error @ PortalInitError::Timeout(_)) => {
            println!("授权超时（无人值守预期）：{error}");
        }
        Err(error) => panic!("portal 失败：{error}"),
    }
}
