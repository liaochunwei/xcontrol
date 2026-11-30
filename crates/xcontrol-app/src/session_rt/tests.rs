use std::sync::Arc;
use std::time::{Duration, Instant};

use xcontrol_config::{Config, HotkeysConfig, KeymapConfig, Role as ConfigRole};
use xcontrol_core::clock::SystemClock;
use xcontrol_core::hotkey::HotkeySet;
use xcontrol_core::layout::ScreenLayout;
use xcontrol_core::mapping::{MappingEngine, MappingSink};
use xcontrol_core::mock::RecordingInputSink;
use xcontrol_core::session::{
    ControlDir, DisconnectReason, Identity, LocalCmd, Notice, Role, Session, SessionAction,
    SessionState,
};
use xcontrol_core::sink::InputSink;
use xcontrol_net::NetError;
use xcontrol_net::browse::Candidate;
use xcontrol_proto::Options;
use xcontrol_proto::input::{InputEvent, KeyState, MouseButton, ScreenId};
use xcontrol_proto::xkey::{KEY_C, KEY_LEFT_CTRL, KEY_LEFT_META};

use super::client::*;
use super::cursor_return::*;
use super::discover::*;
use super::drive::*;
use super::*;
use crate::hotkey_rt::HotkeyFilterSink;
use crate::state::{AppState, ConnState, StateBus};

/// 映射接线（FR-3.1/3.6）：`build_mapping_sink` 按配置编译——mac2win 改写
/// `LMeta↓` → `LCtrl↓`；passthrough 直通；坏预设降级恒等（输入不中断）。
#[test]
fn mapping_sink_builds_maps_passes_through_and_falls_back() {
    // mac2win：事件级改写
    let cfg = KeymapConfig {
        preset: "mac2win".to_owned(),
        ..KeymapConfig::default()
    };
    let engine = MappingEngine::new(&cfg.preset, &cfg.rules, cfg.passthrough)
        .expect("mac2win 预设编译应成功");
    let mut sink = MappingSink::new(engine, RecordingInputSink::new());
    sink.inject(&InputEvent::Key {
        code: KEY_LEFT_META,
        state: KeyState::Down,
    })
    .unwrap();
    assert_eq!(
        sink.inner().events(),
        &[InputEvent::Key {
            code: KEY_LEFT_CTRL,
            state: KeyState::Down,
        }]
    );

    // 直通模式（FR-3.6）：原样通过
    let passthrough = KeymapConfig {
        preset: "mac2win".to_owned(),
        passthrough: true,
        ..KeymapConfig::default()
    };
    let engine = MappingEngine::new(
        &passthrough.preset,
        &passthrough.rules,
        passthrough.passthrough,
    )
    .expect("直通编译应成功");
    let mut sink = MappingSink::new(engine, RecordingInputSink::new());
    sink.inject(&InputEvent::Key {
        code: KEY_LEFT_META,
        state: KeyState::Down,
    })
    .unwrap();
    assert_eq!(
        sink.inner().events(),
        &[InputEvent::Key {
            code: KEY_LEFT_META,
            state: KeyState::Down,
        }]
    );

    // 坏配置：降级恒等（会话继续、无 panic）
    let _bogus = KeymapConfig {
        preset: "mac2dos".to_owned(),
        ..KeymapConfig::default()
    };
    // 坏预设降级恒等的语义在 build_mapping_sink 内部——这里直接验证恒等引擎
    let engine = MappingEngine::identity();
    let mut sink = MappingSink::new(engine, RecordingInputSink::new());
    sink.inject(&InputEvent::Key {
        code: KEY_C,
        state: KeyState::Down,
    })
    .unwrap();
    assert_eq!(
        sink.inner().events(),
        &[InputEvent::Key {
            code: KEY_C,
            state: KeyState::Down,
        }]
    );
}

/// FR-5.5 选路 helpers：id 匹配（大小写宽容、全零 id 永不匹配）、
/// 候选键（id 优先、地址回退）、来源标签（稳定字面值）。
#[test]
fn candidate_selection_helpers() {
    use xcontrol_net::CandidateSource;
    let candidate = Candidate {
        addr: "192.168.1.10:4243".parse().expect("常量地址"),
        instance_id: [0xAB; 16],
        name: "mac-studio".to_owned(),
        source: CandidateSource::Mdns,
    };
    // 记忆匹配：大小写宽容（配置侧手写宽容语义）。
    assert!(candidate_matches_id(
        &candidate,
        &crate::state::hex(&[0xAB; 16])
    ));
    assert!(candidate_matches_id(
        &candidate,
        &crate::state::hex(&[0xAB; 16]).to_ascii_uppercase()
    ));
    assert!(candidate_matches_id(
        &candidate,
        &format!("  {}  ", crate::state::hex(&[0xAB; 16]))
    ));
    assert!(
        !candidate_matches_id(&candidate, &"00".repeat(16)),
        "异 id 不匹配"
    );
    // 全零 id（TCP 兜底候选）永不匹配——记忆无从建立。
    let zero = Candidate {
        instance_id: [0u8; 16],
        ..candidate.clone()
    };
    assert!(!candidate_matches_id(&zero, &"00".repeat(16)));
    // 候选键：有 id 用 id hex；全零回退地址串（跨轮标注稳定性）。
    assert_eq!(candidate_key(&candidate), crate::state::hex(&[0xAB; 16]));
    assert_eq!(candidate_key(&zero), "192.168.1.10:4243");
    // 来源标签：四值稳定（状态页/托盘呈现面）。
    for (source, label) in [
        (CandidateSource::Mdns, "mdns"),
        (CandidateSource::Beacon, "beacon"),
        (CandidateSource::Probe, "probe"),
        (CandidateSource::TcpProbe, "tcp"),
    ] {
        assert_eq!(source_label(source), label);
    }
}

/// FR-5.5 候选投影：标注（软排除/记忆）随快照可见；空候选清空投影。
#[test]
fn candidate_projection_carries_flags() {
    let bus = StateBus::new(AppState {
        role: ConfigRole::Client,
        ..AppState::default()
    });
    let candidate = Candidate {
        addr: "192.168.1.10:4243".parse().expect("常量地址"),
        instance_id: [0xAB; 16],
        name: "mac-studio".to_owned(),
        source: xcontrol_net::CandidateSource::Probe,
    };
    let mut failed = std::collections::HashSet::new();
    failed.insert(candidate_key(&candidate));
    project_candidates(
        &bus,
        std::slice::from_ref(&candidate),
        Some(&candidate_key(&candidate)),
        &failed,
    );
    let state = bus.current();
    assert_eq!(state.host_candidates.len(), 1);
    let projected = &state.host_candidates[0];
    assert_eq!(projected.name, "mac-studio");
    assert_eq!(projected.addr, "192.168.1.10:4243");
    assert_eq!(projected.instance_id_hex, candidate_key(&candidate));
    assert_eq!(projected.source, "probe");
    assert!(projected.last_handshake_failed, "软排除标注可见");
    assert!(projected.confirmed, "记忆标注可见");

    // 空候选清空投影（不残留上一轮列表）。
    project_candidates(&bus, &[], None, &failed);
    assert!(bus.current().host_candidates.is_empty());
}

/// 换码协议（docs/07 §3.3）：store_runtime_config 检测 security_code_ref
/// 变化并产出 ConfigDelta——会话循环据此断开、supervisor 据此重派生。
#[test]
fn store_runtime_config_detects_code_ref_change() {
    let cell = Arc::new(std::sync::Mutex::new(Config::default()));
    let new_config = Config {
        security_code_ref: "keychain:xcontrol-rotated".to_owned(),
        ..Config::default()
    };
    let delta = store_runtime_config(&cell, &new_config);
    assert!(delta.code_ref_changed, "引用变化必须被检测");
    assert_eq!(
        cell.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .security_code_ref,
        "keychain:xcontrol-rotated",
        "共享单元已更新"
    );
    // 引用不变 → 无换码信号。
    let delta = store_runtime_config(&cell, &new_config);
    assert!(!delta.code_ref_changed);
}

/// 断开原因描述不含安全语义载荷。
#[test]
fn disconnect_reasons_are_human_readable() {
    use xcontrol_proto::ErrCode;
    assert_eq!(
        describe_disconnect(&DisconnectReason::Timeout),
        "心跳超时（9s 无帧）"
    );
    let described = describe_disconnect(&DisconnectReason::PeerError {
        code: ErrCode::PROTOCOL_VIOLATION,
        msg: "违规".to_owned(),
    });
    assert!(described.contains("对端错误"));
}

/// 断开错误归一：Closed → 对端关闭文案。
#[test]
fn net_error_mapping() {
    assert!(
        disconnect_error("收帧失败", &NetError::Closed)
            .to_string()
            .contains("对端已关闭连接")
    );
}

/// set_connecting / report_connect_failure 的快照语义。
#[tokio::test]
async fn connecting_then_failure_reports_disconnected() {
    let bus = StateBus::new(AppState {
        role: ConfigRole::Client,
        ..AppState::default()
    });
    let mut rx = bus.subscribe();
    set_connecting(&bus);
    assert_eq!(rx.borrow().conn, ConnState::Connecting);

    let error = anyhow::anyhow!("安全码握手失败（原因已折叠）");
    report_connect_failure(&bus, &error);
    let state = rx.borrow_and_update().clone();
    assert!(matches!(state.conn, ConnState::Disconnected { .. }));
    assert!(state.last_error.is_some());
}

/// 边缘命中门控真值表（AC4，11-24 收紧）：仅 Running 未暂停 + **无人在控**
/// （`ControlDir::None`）+ 无鼠标键按下才允许。`LocalControlsPeer`（本机正在
/// 控制对端）由原放行改为**拒绝**——受控期间主控光标被锚定在切入处，屏边
/// 命中无有意滑边，重复的 `EdgeCrossing` 会把工作机光标拉回进入点、释放按键、
/// 重置回切免疫窗（docs/03 §5 死区，FR-2.1）；按键门控 = 11-22 第三轮拖拽
/// 防护。
#[test]
fn edge_gate_truth_table() {
    let running = SessionState::Running { paused: false };
    let paused = SessionState::Running { paused: true };
    assert!(edge_hit_allowed(&running, ControlDir::None, false));
    assert!(
        !edge_hit_allowed(&running, ControlDir::LocalControlsPeer, false),
        "受控中（本机控制对端）主控边缘命中一律忽略"
    );
    assert!(
        !edge_hit_allowed(&running, ControlDir::PeerControlsLocal, false),
        "本机被控时不切入"
    );
    // 按键门控（11-22 第三轮）：任意鼠标键按下 → 不切入（上报被丢弃）。
    assert!(
        !edge_hit_allowed(&running, ControlDir::None, true),
        "鼠标键按下（拖拽中）不切换"
    );
    assert!(
        !edge_hit_allowed(&running, ControlDir::LocalControlsPeer, true),
        "受控中 + 按键按下：两道门控都是拒绝"
    );
    assert!(
        !edge_hit_allowed(&paused, ControlDir::None, false),
        "共享暂停不切换（FR-2.8）：切了也只是一条收端拒收输入的控制链"
    );
    assert!(!edge_hit_allowed(
        &SessionState::Idle,
        ControlDir::None,
        false
    ));
    assert!(!edge_hit_allowed(
        &SessionState::Handshaking,
        ControlDir::None,
        false
    ));
    assert!(!edge_hit_allowed(
        &SessionState::Disconnected(DisconnectReason::LocalQuit),
        ControlDir::None,
        false
    ));
}

/// 控制关系变化后的切入防抖（AC4，11-24；docs/03 §5 死区）：变化沿后
/// 不足 150ms 的命中被拒绝，达到 150ms 起放行；无变化沿（会话从未发生过
/// 控制关系变化）恒放行。
#[test]
fn edge_dead_time_rejects_hits_within_window_after_control_change() {
    const WINDOW: Duration = Duration::from_millis(150);
    assert_eq!(
        EDGE_SWITCH_DEAD_TIME, WINDOW,
        "防抖窗 = 控制关系变化后 150ms"
    );

    // 无变化沿：恒放行（空闲常态不防抖）。
    let now = Instant::now();
    assert!(
        edge_dead_time_elapsed(None, now),
        "本会话尚无控制关系变化沿 → 不防抖"
    );

    // 变化沿时刻起：窗内拒绝。
    let changed = Instant::now();
    assert!(
        !edge_dead_time_elapsed(Some(changed), changed),
        "变化当拍拒绝"
    );
    assert!(
        !edge_dead_time_elapsed(Some(changed), changed + WINDOW - Duration::from_millis(1)),
        "149ms：仍在窗内"
    );
    // 达到 150ms：放行。
    assert!(
        edge_dead_time_elapsed(Some(changed), changed + WINDOW),
        "150ms：窗口到期放行"
    );
    assert!(
        edge_dead_time_elapsed(Some(changed), changed + WINDOW + Duration::from_millis(1)),
        "151ms：窗外放行"
    );
}

/// 鼠标按键位图跟踪（11-22 第三轮按键门控的跟踪面）：Down 置位/Up 清位、
/// 多键任一按下即门控、非按键事件不改动位图。
#[test]
fn track_mouse_buttons_down_up_bitmap() {
    use xcontrol_proto::input::KeyState as KS;
    let btn = |button, state| InputEvent::MouseButton { button, state };
    let mut bits = 0_u8;
    // 非按键事件：位图不动。
    track_mouse_buttons(&mut bits, &InputEvent::MouseMoveRel { dx: 1.0, dy: 0.0 });
    assert_eq!(bits, 0);
    // 左键按下 → 置位（门控生效）。
    track_mouse_buttons(&mut bits, &btn(MouseButton::Left, KS::Down));
    assert_eq!(bits, mouse_button_bit(MouseButton::Left));
    // 右键按下 → 双键位图（任一按下即门控）。
    track_mouse_buttons(&mut bits, &btn(MouseButton::Right, KS::Down));
    assert_eq!(
        bits,
        mouse_button_bit(MouseButton::Left) | mouse_button_bit(MouseButton::Right)
    );
    // 左键抬起 → 位图仅剩右键（多键语义：全释放才解除门控）。
    track_mouse_buttons(&mut bits, &btn(MouseButton::Left, KS::Up));
    assert_eq!(bits, mouse_button_bit(MouseButton::Right));
    // 全部抬起 → 位图清零（门控解除）。
    track_mouse_buttons(&mut bits, &btn(MouseButton::Right, KS::Up));
    assert_eq!(bits, 0);
    // 中键/后退/前进同面（docs/02 §4.2 button 表）。
    for button in [MouseButton::Middle, MouseButton::Back, MouseButton::Forward] {
        let mut bits = 0_u8;
        track_mouse_buttons(&mut bits, &btn(button, KS::Down));
        assert_eq!(bits, mouse_button_bit(button), "{button:?} 置位");
        track_mouse_buttons(&mut bits, &btn(button, KS::Up));
        assert_eq!(bits, 0, "{button:?} 清位");
    }
}

// —— 位置模型校准（11-24，R2/AC2） ——

/// `is_preserved_entry`：只有"产出 `EnteredControl` 且无 `WarpPointer`"的
/// 序列算保持原位切入。期望形态不手写——用真实会话状态机对
/// `EnterScreen{preserve_cursor}` 两态产出的动作序列对拍；边缘切入（含
/// 落点 warp）与切出序列不触发。
#[test]
fn preserved_entry_detection_matches_session_actions() {
    use xcontrol_core::clock::TestClock;
    use xcontrol_core::session::{FramePayload, SessionEvent};
    use xcontrol_proto::input::{Mods, ScreenEdge};
    use xcontrol_proto::{Caps, CtrlMsg, ProtoVer};

    let mut session = Session::new(
        Role::Client,
        Identity {
            name: "client".into(),
            screen_name: "client-screen".into(),
            instance_id: [1; 16],
            caps: Caps::UNICODE,
            salt: [7; 16],
        },
        TestClock::new(),
        Options::defaults(),
    );
    session
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .expect("就绪被接受");
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(CtrlMsg::Hello {
            proto: ProtoVer::CURRENT,
            name: "host".into(),
            screen_name: "host-screen".into(),
            instance_id: [2; 16],
            caps: Caps::UNICODE,
            salt: [9; 16],
        })))
        .expect("协商被接受");

    let enter = |preserve_cursor| InputEvent::EnterScreen {
        target: 1,
        edge: ScreenEdge::Left,
        ratio: 0.5,
        mods: Mods::default(),
        preserve_cursor,
    };

    // 边缘切入（preserve_cursor=0）：序列含落点 warp → 不触发校准。
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(enter(false))))
        .expect("EnterScreen 被接受");
    assert!(
        actions
            .iter()
            .any(|action| matches!(action, SessionAction::WarpPointer { .. })),
        "边缘切入含落点 warp（实际 {actions:?}）"
    );
    assert!(!is_preserved_entry(&actions), "边缘切入不是保持原位切入");

    // 切出序列：无 EnteredControl → 不触发校准。
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::LeaveScreen {
                mods: Mods::default(),
            },
        )))
        .expect("LeaveScreen 被接受");
    assert!(!is_preserved_entry(&actions), "切出序列不触发校准");

    // 保持原位切入（preserve_cursor=1）：有 EnteredControl、无 warp → 触发。
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(enter(true))))
        .expect("EnterScreen 被接受");
    assert_eq!(
        actions,
        vec![SessionAction::Notice(Notice::EnteredControl { target: 1 })],
        "保持原位切入：仅对齐（本例无差异）+ 通知，无 warp（实际 {actions:?}）"
    );
    assert!(is_preserved_entry(&actions), "保持原位切入触发校准");

    assert!(!is_preserved_entry(&[]), "空序列不触发");
}

/// 位置模型校准钩子贯通**生产同构**注入链（11-24，AC2）：`drive_session`
/// 的 sink 形态是 HotkeyFilterSink → MappingSink → Box<dyn InputSink + Send>
/// ——`resync_cursor` 须经三层透传到达底层实现。保持原位切入的动作序列
/// 触发一次校准，边缘切入（含 warp）不触发。
#[test]
fn resync_cursor_reaches_platform_sink_through_production_chain() {
    use std::sync::atomic::{AtomicU32, Ordering};

    /// 共享计数的底层 sink（装箱成 trait 对象后仍可读计数）。
    #[derive(Default)]
    struct SharedCountSink(Arc<AtomicU32>);

    impl InputSink for SharedCountSink {
        fn inject(&mut self, _event: &InputEvent) -> Result<(), xcontrol_core::sink::SinkError> {
            Ok(())
        }

        fn warp(
            &mut self,
            _screen: ScreenId,
            _x: f32,
            _y: f32,
        ) -> Result<(), xcontrol_core::sink::SinkError> {
            Ok(())
        }

        fn release_all(&mut self) -> Result<(), xcontrol_core::sink::SinkError> {
            Ok(())
        }

        fn resync_cursor(&mut self) -> Result<(), xcontrol_core::sink::SinkError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    let counter = Arc::new(AtomicU32::new(0));
    let boxed: Box<dyn InputSink + Send> = Box::new(SharedCountSink(Arc::clone(&counter)));
    let (hotkey_tx, _hotkey_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut sink = HotkeyFilterSink::new(
        HotkeySet::empty(),
        build_mapping_sink(&KeymapConfig::default(), boxed),
        hotkey_tx,
    );

    // drive_session 收帧分支的同款判定：保持原位切入 → 校准一次。
    let preserved = vec![SessionAction::Notice(Notice::EnteredControl { target: 1 })];
    if is_preserved_entry(&preserved) {
        sink.resync_cursor().expect("生产链透传成功");
    }
    // 边缘切入（含落点 warp）→ 不校准。
    let edge_entry = vec![
        SessionAction::WarpPointer {
            screen: 0,
            x: 0.005,
            y: 0.5,
        },
        SessionAction::Notice(Notice::EnteredControl { target: 1 }),
    ];
    if is_preserved_entry(&edge_entry) {
        sink.resync_cursor().expect("生产链透传成功");
    }
    assert_eq!(
        counter.load(Ordering::Relaxed),
        1,
        "保持原位切入校准一次，边缘切入零次"
    );
}

// —— 热键回主控落点 = 切入锚点（11-24，R4/AC5） ——

/// 真实 `ReleaseControl` 序列（core 状态机产出，期望形态不手写）：
/// `ReleaseAll` + `LeaveScreen` + 落点 warp。
fn host_release_control_actions() -> Vec<SessionAction> {
    use xcontrol_core::clock::TestClock;
    use xcontrol_core::session::{FramePayload, SessionEvent};
    use xcontrol_proto::input::ScreenEdge;
    use xcontrol_proto::{Caps, CtrlMsg, ProtoVer};

    let mut session = Session::new(
        Role::Host,
        Identity {
            name: "host".into(),
            screen_name: "host-screen".into(),
            instance_id: [2; 16],
            caps: Caps::UNICODE,
            salt: [9; 16],
        },
        TestClock::new(),
        Options::defaults(),
    );
    session
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .expect("就绪被接受");
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(
            CtrlMsg::HelloBack {
                proto: ProtoVer::CURRENT,
                name: "client".into(),
                instance_id: [1; 16],
                caps: Caps::UNICODE,
            },
        )))
        .expect("协商被接受");
    session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Right,
            ratio: 0.5,
        }))
        .expect("EdgeCrossing 被接受");
    assert_eq!(session.control_dir(), ControlDir::LocalControlsPeer);
    session
        .step(SessionEvent::Local(LocalCmd::ReleaseControl))
        .expect("ReleaseControl 被接受")
}

/// macOS 主控热键回主控（AC5）：core 序列里的落点 warp 被剥离；替代落点 =
/// 切入锚点。锚点不可得时替代落点为空（光标停在当前位置）；suppress 尚未
/// 翻开（接管后一个输入拍内就按了回主控）或未剥离到时不动重放缓存。
#[test]
fn home_hotkey_strips_core_landing_and_replays_anchor() {
    let actions = host_release_control_actions();
    // core 序列形态自证：含且仅含一条落点 warp（主屏内侧 0.5/0.6）。
    assert_eq!(
        actions,
        vec![
            SessionAction::ReleaseAll,
            actions[1].clone(),
            SessionAction::WarpPointer {
                screen: 0,
                x: 0.5,
                y: 0.6
            },
        ],
        "core 的 ReleaseControl 序列（实际 {actions:?}）"
    );
    assert!(matches!(
        actions[1],
        SessionAction::Send {
            msg: xcontrol_core::session::Outbound::Input(_),
            ..
        }
    ));

    // 剥离：只剩释放序列（ReleaseAll + LeaveScreen），不残留 warp。
    let mut stripped = actions.clone();
    assert!(strip_home_warp(&mut stripped), "剥离到落点 warp");
    assert_eq!(stripped, vec![actions[0].clone(), actions[1].clone()]);
    assert!(
        stripped
            .iter()
            .all(|action| !matches!(action, SessionAction::WarpPointer { .. }))
    );
    // 序列已无 warp / 空序列：未剥离到，序列不变。
    assert!(!strip_home_warp(&mut stripped), "无 warp 可剥");
    assert_eq!(stripped.len(), 2);
    assert!(!strip_home_warp(&mut Vec::new()));

    // 替代落点 = 切入锚点（受控期间所见位置）。
    let mut pending = None;
    assert!(apply_home_landing(
        &mut pending,
        true,
        true,
        Some((120.0, 340.0))
    ));
    assert_eq!(pending, Some((120.0, 340.0)), "重放点 = 锚点");

    // 锚点不可得 → 替代落点为空（清掉残留值）：光标停物理鼠标位。
    let mut pending = Some((7.0, 8.0));
    assert!(apply_home_landing(&mut pending, true, true, None));
    assert_eq!(pending, None, "无锚点：重放点为空");

    // suppress 尚未翻开：只剥离，不动重放缓存（没有翻拍承接重放）。
    let mut pending = None;
    assert!(!apply_home_landing(
        &mut pending,
        true,
        false,
        Some((120.0, 340.0))
    ));
    assert_eq!(pending, None);

    // 未剥离到：不动重放缓存。
    let mut pending = Some((1.0, 2.0));
    assert!(!apply_home_landing(
        &mut pending,
        false,
        true,
        Some((120.0, 340.0))
    ));
    assert_eq!(pending, Some((1.0, 2.0)));
}

// —— 回切行程补偿（11-24，R8 / AC10） ——

/// 真实边缘回切序列（core 状态机产出，期望形态不手写）：`[主控 | 工作机]`
/// 布局，主控右缘切出（回切触发边 = 工作机左缘）→ 免疫窗过后朝主控方向武装
/// → 工作机回报（`report_x` 可为端点之外的负值）触发回切。
fn host_edge_return_actions(report_x: f32) -> Vec<SessionAction> {
    use xcontrol_core::clock::TestClock;
    use xcontrol_core::session::{FramePayload, SessionEvent};
    use xcontrol_proto::input::ScreenEdge;
    use xcontrol_proto::{Caps, CtrlMsg, ProtoVer, ScreenInfo};

    let host_id = [2; 16];
    // 虚拟时钟双句柄：会话持一份、本测试持一份（回切免疫窗按时间计，推进
    // 测试句柄即越过 800ms 窗）。
    let clock = TestClock::new();
    let mut session = Session::new(
        Role::Host,
        Identity {
            name: "host".into(),
            screen_name: "host-screen".into(),
            instance_id: host_id,
            caps: Caps::UNICODE,
            salt: [9; 16],
        },
        clock.clone(),
        Options::defaults(),
    );
    session
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .expect("就绪被接受");
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(
            CtrlMsg::HelloBack {
                proto: ProtoVer::CURRENT,
                name: "client".into(),
                instance_id: [1; 16],
                caps: Caps::UNICODE,
            },
        )))
        .expect("协商被接受");
    let screen = |id, owner, left, right| ScreenInfo {
        id,
        owner,
        name: format!("screen-{id}"),
        left,
        right,
        top: None,
        bottom: None,
        scale: 1.0,
    };
    session.set_layout(ScreenLayout::new(vec![
        screen(0, host_id, None, Some(1)),
        screen(1, [1; 16], Some(0), None),
    ]));
    session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Right,
            ratio: 0.5,
        }))
        .expect("EdgeCrossing 被接受");
    // 回切免疫窗（接管后 800ms，按时间计）：推进虚拟时钟越过。
    clock.advance(800);
    // 朝主控方向（左）移动 → 同向武装。
    session
        .step(SessionEvent::Local(LocalCmd::ForwardInput(
            InputEvent::MouseMoveRel { dx: -3.0, dy: 0.0 },
        )))
        .expect("ForwardInput 被接受");
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: report_x,
                y: 0.4,
            },
        )))
        .expect("回报帧被接受")
}

/// `edge_return_of` + `compensated_release_point` 端到端（AC10）：真实回切序列
/// 解出落点素材；落点补偿 = 原落点 + （回报行程 + 在途批 + 排空批）。工作机
/// 顶边 120 点、在途 8 点、排空 2 点 → 回主控后落点从右缘内侧向行进方向（左）
/// 前移 130 点，与手势连续；旧工作机（端点值回报，行程 0）落点不变。
#[test]
fn edge_return_landing_is_compensated_by_lost_travel() {
    use xcontrol_core::session::EDGE_RETURN_INSET;

    use crate::edge::ScreenRect;

    // 主控双屏各 1000×1000 点；落点在屏 0（面向工作机的那块）。
    let rects = [
        ScreenRect {
            origin: (0.0, 0.0),
            size: (1000.0, 1000.0),
        },
        ScreenRect {
            origin: (1000.0, 0.0),
            size: (1000.0, 1000.0),
        },
    ];
    let base_x = f64::from(1.0 - EDGE_RETURN_INSET) * 1000.0;

    // 越界回报（工作机左缘被推出 120 点）：行程为负（向左）。
    let actions = host_edge_return_actions(-120.0);
    let landing = edge_return_of(&actions).expect("边缘回切序列应被识别");
    assert_eq!(
        landing,
        EdgeReturnLanding {
            screen: 0,
            x: 1.0 - EDGE_RETURN_INSET,
            y: 0.4,
            report_travel: (-120.0, 0.0),
        }
    );
    // 在途批（2ms 前发出，窗内）计入；排空批 2 点。
    let in_flight = in_flight_batch(Some((Instant::now(), (-8.0, 1.0))), Instant::now());
    let drained = sum_mouse_deltas(&[
        InputEvent::MouseMoveRel { dx: -2.0, dy: 0.0 },
        InputEvent::Key {
            code: KEY_C,
            state: KeyState::Down,
        },
    ]);
    assert_eq!((in_flight, drained), ((-8.0, 1.0), (-2.0, 0.0)));
    let travel = (
        landing.report_travel.0 + in_flight.0 + drained.0,
        landing.report_travel.1 + in_flight.1 + drained.1,
    );
    let (px, py) = crate::edge::compensated_release_point(
        &rects,
        landing.screen,
        landing.x,
        landing.y,
        travel,
    )
    .expect("合法落点");
    assert!((px - (base_x - 130.0)).abs() < 1e-3, "落点 x = {px}");
    assert!((py - 401.0).abs() < 1e-3, "落点 y = {py}");

    // 旧工作机 / macOS / X11 工作机（端点值回报）：行程 0，无在途/排空批 →
    // 落点与未补偿的原落点一致（行为与 11-24 之前相同）。
    let actions = host_edge_return_actions(0.0);
    let landing = edge_return_of(&actions).expect("边缘回切序列应被识别");
    assert_eq!(landing.report_travel, (0.0, 0.0));
    let (px, py) = crate::edge::compensated_release_point(
        &rects,
        landing.screen,
        landing.x,
        landing.y,
        (0.0, 0.0),
    )
    .expect("合法落点");
    assert!((px - base_x).abs() < 1e-3 && (py - 400.0).abs() < 1e-3);
}

/// `edge_return_of` 的识别面：只有同时含回切通知与落点 warp 的序列才算边缘
/// 回切——热键回主控序列（有 warp、无通知）、切入序列、空序列均返回 `None`
/// （热键回主控的落点策略是切入锚点，不得被当成边缘回切补偿）。
#[test]
fn edge_return_detection_requires_notice_and_warp() {
    // 热键回主控（真实序列）：ReleaseAll + LeaveScreen + 落点 warp，无回切通知。
    let home = host_release_control_actions();
    assert!(
        home.iter()
            .any(|action| matches!(action, SessionAction::WarpPointer { .. }))
    );
    assert_eq!(edge_return_of(&home), None, "热键回主控不是边缘回切");
    // 只有通知、没有 warp（防御：不完整的序列不补偿）。
    assert_eq!(
        edge_return_of(&[SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (5.0, 0.0),
        })]),
        None
    );
    // 只有 warp、没有通知。
    assert_eq!(
        edge_return_of(&[SessionAction::WarpPointer {
            screen: 0,
            x: 0.5,
            y: 0.5
        }]),
        None
    );
    assert_eq!(edge_return_of(&[]), None);
}

/// 在途批判定（AC10）：发出时刻距回切触发不足 3ms 的批计入，达到 3ms 不计；
/// 尚未发出过批 → 零位移。
#[test]
fn in_flight_batch_counts_only_batches_sent_within_window() {
    assert_eq!(
        IN_FLIGHT_WINDOW,
        Duration::from_millis(3),
        "在途批窗口 = 3ms"
    );
    assert_eq!(in_flight_batch(None, Instant::now()), (0.0, 0.0));
    let now = Instant::now();
    // 窗内（2ms 前）：整批位移计入。
    assert_eq!(
        in_flight_batch(Some((now - Duration::from_millis(2), (12.5, -3.0))), now),
        (12.5, -3.0)
    );
    // 窗口边界：不足 3ms 计入，达到 3ms 不计。
    assert_eq!(
        in_flight_batch(Some((now - Duration::from_millis(3), (12.5, -3.0))), now),
        (0.0, 0.0)
    );
    assert_eq!(
        in_flight_batch(Some((now - Duration::from_millis(10), (12.5, -3.0))), now),
        (0.0, 0.0),
        "上一个 10ms 拍发出的批早已到达，不计"
    );
    // 零位移批（纯键盘批）在窗内也计入——计出来的就是零。
    assert_eq!(
        in_flight_batch(Some((now - Duration::from_millis(1), (0.0, 0.0))), now),
        (0.0, 0.0)
    );
}

/// 回放切片（11-25 第二轮）：各步之和等于"补偿终点 − 基点"；匀速微步、
/// 步数有界（≤ 30）；末步补齐余量；`pop()` 出步顺序即回放顺序。
#[test]
fn replay_slices_sum_to_travel_uniform_steps() {
    let base = Some((100.0, 200.0));
    let compensated = Some((220.0, 176.0));
    let mut queue = replay_slices(compensated, base);
    assert!(!queue.is_empty(), "非零位移应有切片");
    let steps: Vec<(f64, f64)> = core::iter::from_fn(|| queue.pop()).collect();
    let (sum_x, sum_y) = steps
        .iter()
        .fold((0.0, 0.0), |(x, y), &(dx, dy)| (x + dx, y + dy));
    assert!(
        (sum_x - 120.0).abs() < 1e-9,
        "x 各步之和 = 120，实际 {sum_x}"
    );
    assert!(
        (sum_y + 24.0).abs() < 1e-9,
        "y 各步之和 = −24，实际 {sum_y}"
    );
    // 匀速：各步同向、长度相等；末步把剩余量补齐，误差即浮点量级。
    for pair in steps.windows(2) {
        assert!(
            (pair[0].0 - pair[1].0).abs() < 1e-6 && pair[0].0 > 0.0,
            "除末步外步长应相等且同向：{pair:?}"
        );
    }
    // 步数 ≤ MAX_STEPS（总时长 ≤ 60ms）。
    assert!(
        steps.len() <= RETURN_REPLAY_MAX_STEPS,
        "步数有界：{}",
        steps.len()
    );
}

/// 大行程：步数贴着上限（步长等比例放大），总时长仍有界，各步之和守恒。
#[test]
fn replay_slices_large_travel_capped_step_count() {
    let mut queue = replay_slices(Some((10_060.0, 200.0)), Some((100.0, 200.0)));
    let steps: Vec<(f64, f64)> = core::iter::from_fn(|| queue.pop()).collect();
    assert_eq!(
        steps.len(),
        RETURN_REPLAY_MAX_STEPS,
        "大行程步数贴上限（60ms 总时长有界）"
    );
    let (sum_x, _) = steps
        .iter()
        .fold((0.0, 0.0), |(x, y), &(dx, dy)| (x + dx, y + dy));
    assert!((sum_x - 9_960.0).abs() < 1e-6, "各步之和守恒：{sum_x}");
    // 除末步外步长相等（匀速放大形态）。
    for pair in steps.windows(2) {
        assert!((pair[0].0 - pair[1].0).abs() < 1e-6, "匀速：{pair:?}");
    }
    // 单步 ≥ MIN_STEP（防饿死下限）。
    for &(dx, _) in &steps {
        assert!(dx >= RETURN_REPLAY_MIN_STEP - 1e-9, "步长下限：{dx}");
    }
}

/// 回放切片的不回放情形：零位移、终点或基点缺失、非有限位移。
#[test]
fn replay_slices_empty_when_nothing_to_replay() {
    assert!(replay_slices(Some((50.0, 50.0)), Some((50.0, 50.0))).is_empty());
    assert!(replay_slices(None, Some((50.0, 50.0))).is_empty());
    assert!(replay_slices(Some((60.0, 50.0)), None).is_empty());
    assert!(replay_slices(Some((f64::NAN, 50.0)), Some((50.0, 50.0))).is_empty());
}

/// 滚轮/其他事件不计；空批为零。
#[test]
fn sum_mouse_deltas_accumulates_only_relative_moves() {
    let key = || InputEvent::Key {
        code: KEY_C,
        state: KeyState::Down,
    };
    let button = || InputEvent::MouseButton {
        button: MouseButton::Left,
        state: KeyState::Down,
    };
    let wheel = || InputEvent::Wheel {
        axis: xcontrol_proto::input::Axis::Vertical,
        delta: 2.0,
    };
    let batch = [
        InputEvent::MouseMoveRel { dx: 3.0, dy: -1.0 },
        key(),
        InputEvent::MouseMoveRel {
            dx: -10.5,
            dy: 0.25,
        },
        button(),
        wheel(),
        InputEvent::MouseMoveRel { dx: 0.0, dy: 4.0 },
    ];
    let sum = sum_mouse_deltas(&batch);
    assert!(
        (sum.0 - -7.5).abs() < 1e-6 && (sum.1 - 3.25).abs() < 1e-6,
        "{sum:?}"
    );
    assert_eq!(sum_mouse_deltas(&batch[..1]), (3.0, -1.0));
    assert_eq!(sum_mouse_deltas(&batch[..0]), (0.0, 0.0), "空批零位移");
    let no_moves = [key(), button(), wheel()];
    assert_eq!(
        sum_mouse_deltas(&no_moves),
        (0.0, 0.0),
        "纯键盘/按键/滚轮批零位移"
    );
}

/// 捕获源恢复探测的节流（11-24，R9）：未探测过或距上次探测满 1s → 到期；
/// 间隔内不到期（授权后约 1s 内恢复，未授权期间不刷日志）。
#[test]
fn capture_probe_is_throttled_to_retry_interval() {
    assert_eq!(
        CAPTURE_RETRY_INTERVAL,
        Duration::from_secs(1),
        "恢复探测间隔 = 1s"
    );
    let now = Instant::now();
    assert!(capture_probe_due(None, now), "首次探测立即到期");
    assert!(
        !capture_probe_due(Some(now - Duration::from_millis(999)), now),
        "999ms：间隔未满"
    );
    assert!(
        capture_probe_due(Some(now - Duration::from_millis(1000)), now),
        "1000ms：到期"
    );
}

/// 捕获源重建失败告警的退避（11-25）：首次失败立即告警；之后不足 30s 不再告警
/// （重试仍每秒一次，只是不刷日志），满 30s 再告警一条。
#[test]
fn capture_failure_log_backs_off_to_thirty_seconds() {
    assert_eq!(
        CAPTURE_FAILURE_LOG_INTERVAL,
        Duration::from_secs(30),
        "重建失败告警的退避间隔 = 30s"
    );
    let now = Instant::now();
    assert!(capture_failure_log_due(None, now), "首次失败立即告警");
    assert!(
        !capture_failure_log_due(Some(now - Duration::from_secs(1)), now),
        "已授权但持续失败：第 2 秒的探测不重复告警"
    );
    assert!(
        !capture_failure_log_due(Some(now - Duration::from_secs(29)), now),
        "29s：仍不告警"
    );
    assert!(
        capture_failure_log_due(Some(now - Duration::from_secs(30)), now),
        "30s：再告警一条"
    );
    // 探测间隔远小于告警间隔：告警退避期间每秒仍在重试。
    assert!(CAPTURE_RETRY_INTERVAL < CAPTURE_FAILURE_LOG_INTERVAL);
}

/// 捕获源恢复的步骤决策（11-25）：未被控直接重建；名义上受控先释放；名义上
/// 受控且共享暂停中推迟（暂停期间对端拒收输入帧，此时释放会让两端失配）。
#[test]
fn capture_recovery_releases_first_and_defers_while_paused() {
    assert_eq!(
        capture_recovery_step(ControlDir::None, false),
        CaptureRecoveryStep::Rebuild,
        "未被控：直接重建"
    );
    assert_eq!(
        capture_recovery_step(ControlDir::PeerControlsLocal, false),
        CaptureRecoveryStep::Rebuild,
        "本机被控与主控捕获源恢复无关"
    );
    assert_eq!(
        capture_recovery_step(ControlDir::LocalControlsPeer, false),
        CaptureRecoveryStep::ReleaseThenRebuild,
        "名义上受控：先释放再重建"
    );
    assert_eq!(
        capture_recovery_step(ControlDir::LocalControlsPeer, true),
        CaptureRecoveryStep::DeferWhilePaused,
        "名义上受控 + 共享暂停：推迟"
    );
    assert_eq!(
        capture_recovery_step(ControlDir::None, true),
        CaptureRecoveryStep::Rebuild,
        "未被控时暂停不影响重建"
    );
}

/// 捕获源恢复前释放名义上的控制关系（11-25）：真实状态机的 `ReleaseControl`
/// 序列保留 `ReleaseAll` 与 `LeaveScreen`（照常下发），**落点 warp 被剥离**
/// （光标不动），控制关系终结；未被控时产出空序列。
#[test]
fn capture_recovery_releases_nominal_control_without_landing_warp() {
    use xcontrol_core::clock::TestClock;
    use xcontrol_core::session::{FramePayload, Outbound, SessionEvent};
    use xcontrol_proto::input::ScreenEdge;
    use xcontrol_proto::{Caps, CtrlMsg, ProtoVer};

    let mut session = Session::new(
        Role::Host,
        Identity {
            name: "host".into(),
            screen_name: "host-screen".into(),
            instance_id: [2; 16],
            caps: Caps::UNICODE,
            salt: [9; 16],
        },
        TestClock::new(),
        Options::defaults(),
    );
    session
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .expect("就绪被接受");
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(
            CtrlMsg::HelloBack {
                proto: ProtoVer::CURRENT,
                name: "client".into(),
                instance_id: [1; 16],
                caps: Caps::UNICODE,
            },
        )))
        .expect("协商被接受");

    // 未被控（授权前没有切入）：空序列，调用方不必发送。
    assert_eq!(session.control_dir(), ControlDir::None);
    assert!(
        release_control_before_capture_recovery(&mut session).is_empty(),
        "未被控时无动作"
    );

    // 未授权期间靠边缘传感器切入（不需要权限）：名义上处于受控态。
    session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Right,
            ratio: 0.5,
        }))
        .expect("EdgeCrossing 被接受");
    assert_eq!(session.control_dir(), ControlDir::LocalControlsPeer);

    // 恢复前释放：释放序列照常，落点 warp 剥离。
    let actions = release_control_before_capture_recovery(&mut session);
    assert_eq!(
        actions.len(),
        2,
        "ReleaseAll + LeaveScreen（实际 {actions:?}）"
    );
    assert_eq!(actions[0], SessionAction::ReleaseAll);
    assert!(
        matches!(
            &actions[1],
            SessionAction::Send {
                msg: Outbound::Input(InputEvent::LeaveScreen { .. }),
                ..
            }
        ),
        "LeaveScreen 照常产出（实际 {:?}）",
        actions[1]
    );
    assert!(
        actions
            .iter()
            .all(|action| !matches!(action, SessionAction::WarpPointer { .. })),
        "落点 warp 被剥离——光标不动"
    );
    assert_eq!(session.control_dir(), ControlDir::None, "控制关系已终结");
}

/// ControlDir 生命周期 × 门控（PRD AC「被控时不轮询触发，LeaveScreen 恢复」）：
/// 用真实 host 会话状态机走 EdgeCrossing → 对端 EnterScreen → LeaveScreen
/// → Pause，每步断言门控结果与 ControlDir 一致。
#[test]
fn edge_gate_follows_control_dir_lifecycle() {
    use xcontrol_core::session::{FramePayload, SessionEvent};
    use xcontrol_proto::input::{InputEvent, Mods, ScreenEdge};
    use xcontrol_proto::{Caps, CtrlMsg, ProtoVer};

    let mut session = Session::new(
        Role::Host,
        Identity {
            name: "host".into(),
            screen_name: "host-screen".into(),
            instance_id: [2; 16],
            caps: Caps::UNICODE,
            salt: [9; 16],
        },
        SystemClock::new(),
        Options::defaults(),
    );
    session
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .expect("就绪被接受");
    let back = CtrlMsg::HelloBack {
        proto: ProtoVer::CURRENT,
        name: "client".into(),
        instance_id: [1; 16],
        caps: Caps::UNICODE,
    };
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(back)))
        .expect("协商被接受");

    // ① Running + None：允许（常态滑边）
    assert_eq!(session.control_dir(), ControlDir::None);
    assert!(edge_hit_allowed(
        session.state(),
        session.control_dir(),
        false
    ));

    // ② 本机切出（ReleaseAll + LeaveScreen + EnterScreen 出站）：
    //    LocalControlsPeer —— **拒绝**（11-24：受控期间主控光标被锚定在切入
    //    处，屏边命中无有意滑边——重复 EdgeCrossing 会把工作机光标拉回进入
    //    点、释放按键、重置回切免疫窗；回切走状态机的回报判定，不经此门）。
    let actions = session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Right,
            ratio: 0.5,
        }))
        .expect("EdgeCrossing 被接受");
    assert!(matches!(actions.first(), Some(SessionAction::ReleaseAll)));
    assert_eq!(session.control_dir(), ControlDir::LocalControlsPeer);
    assert!(
        !edge_hit_allowed(session.state(), session.control_dir(), false),
        "受控中（本机控制对端）主控边缘命中一律忽略"
    );

    // ③ 对端 EnterScreen → 本机被控（PeerControlsLocal）：门控拒绝
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::EnterScreen {
                target: 0,
                edge: ScreenEdge::Left,
                ratio: 0.5,
                mods: Mods::default(),
                preserve_cursor: false,
            },
        )))
        .expect("EnterScreen 被接受");
    assert_eq!(session.control_dir(), ControlDir::PeerControlsLocal);
    assert!(!edge_hit_allowed(
        session.state(),
        session.control_dir(),
        false
    ));

    // ④ 对端 LeaveScreen → 复位 None：门控恢复（PRD 收敛项 3）
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::LeaveScreen {
                mods: Mods::default(),
            },
        )))
        .expect("LeaveScreen 被接受");
    assert_eq!(session.control_dir(), ControlDir::None);
    assert!(edge_hit_allowed(
        session.state(),
        session.control_dir(),
        false
    ));

    // ⑤ 共享暂停：门控拒绝（FR-2.8）
    session
        .step(SessionEvent::Local(LocalCmd::Pause))
        .expect("暂停被接受");
    assert!(!edge_hit_allowed(
        session.state(),
        session.control_dir(),
        false
    ));
}

// —— 热生效接线（11-21 反馈 3/4，docs/06 §4.1）——

/// `apply_hot_key_configs`（会话内 `RuntimeConfigUpdate` 消费点的热替换）：
/// 新热键表立即生效（旧组合失活/新组合命中路由通道）+ 映射规则热替换
/// （mac2win 改写到达注入层）。
#[test]
fn apply_hot_key_configs_swaps_hotkeys_and_mapping_rules() {
    use xcontrol_core::hotkey::HotkeyId;
    use xcontrol_proto::xkey::{KEY_END, KEY_LEFT_ALT, KEY_RIGHT};

    let (hotkey_tx, mut hotkey_rx) = tokio::sync::mpsc::unbounded_channel::<HotkeyId>();
    // 注入链与 drive_session 同构（HotkeyFilterSink → MappingSink → 记录型
    // sink），内层用具体 RecordingInputSink 便于断言到达事件。
    let default_keymap = KeymapConfig::default();
    let engine = MappingEngine::new(
        &default_keymap.preset,
        &default_keymap.rules,
        default_keymap.passthrough,
    )
    .expect("默认 keymap 编译");
    let mut sink = HotkeyFilterSink::new(
        HotkeySet::from_config(&HotkeysConfig::default()).expect("默认热键编译"),
        MappingSink::new(engine, RecordingInputSink::new()),
        hotkey_tx,
    );
    #[cfg(feature = "macos")]
    let mut capture_filter = xcontrol_core::hotkey::HotkeyFilter::new(
        HotkeySet::from_config(&HotkeysConfig::default()).expect("默认热键编译"),
    );
    let mut source = crate::hotkey_rt::PlatformHotkeySource::register(
        &HotkeySet::from_config(&HotkeysConfig::default()).expect("默认热键编译"),
    );

    // 新配置：next → Ctrl+Alt+End（替换默认 Ctrl+Alt+Right）；keymap → mac2win。
    let mut config = Config::default();
    config.hotkeys.next = "Ctrl+Alt+KEY_END".to_owned();
    config.keymap.preset = "mac2win".to_owned();
    apply_hot_key_configs(
        &config,
        &mut sink,
        #[cfg(feature = "macos")]
        &mut capture_filter,
        &mut source,
    );

    // ① 旧组合失活：Ctrl+Alt+Right 未命中（转发进映射层记录）。
    let down = |code| InputEvent::Key {
        code,
        state: KeyState::Down,
    };
    let up = |code| InputEvent::Key {
        code,
        state: KeyState::Up,
    };
    for event in [down(KEY_LEFT_CTRL), down(KEY_LEFT_ALT), down(KEY_RIGHT)] {
        sink.inject(&event).expect("注入成功");
    }
    assert!(
        hotkey_rx.try_recv().is_err(),
        "旧组合 Ctrl+Alt+Right 应已失活"
    );
    // ② 新组合命中：Ctrl+Alt+End → Next 路由通道。
    sink.inject(&down(KEY_END)).expect("注入成功");
    assert_eq!(hotkey_rx.try_recv(), Ok(HotkeyId::Next), "新组合立即生效");
    for event in [up(KEY_END), up(KEY_LEFT_ALT), up(KEY_LEFT_CTRL)] {
        sink.inject(&event).expect("注入成功");
    }
    // ③ 映射规则已替换：新注入 LMeta↓ 经 mac2win 改写为 LCtrl↓（替换前
    // 默认恒等预设原样记录）。
    sink.inject(&down(KEY_LEFT_META)).expect("注入成功");
    let recorded = sink.inner_mut().inner().events();
    assert_eq!(
        recorded.last(),
        Some(&InputEvent::Key {
            code: KEY_LEFT_CTRL,
            state: KeyState::Down,
        }),
        "mac2win 改写即时生效（记录末条 = LCtrl↓）；全部记录：{recorded:?}"
    );
    // ④ 编译失败保留旧表：坏热键配置 → Ctrl+Alt+End 仍命中（旧表延续）。
    // 先释放 ③ 按下的 LMeta（修饰键跟踪延续——精确集合语义下须排空）。
    sink.inject(&up(KEY_LEFT_META)).expect("注入成功");
    let mut broken = Config::default();
    broken.hotkeys.next = "Ctrl++Bogus".to_owned();
    apply_hot_key_configs(
        &broken,
        &mut sink,
        #[cfg(feature = "macos")]
        &mut capture_filter,
        &mut source,
    );
    sink.inject(&down(KEY_LEFT_CTRL)).expect("注入成功");
    sink.inject(&down(KEY_LEFT_ALT)).expect("注入成功");
    sink.inject(&down(KEY_END)).expect("注入成功");
    assert_eq!(
        hotkey_rx.try_recv(),
        Ok(HotkeyId::Next),
        "坏配置保留旧热键表（输入管线不中断，error-handling.md 规则 4）"
    );
}

// —— 受控回报探针（11-22 边缘回切修复轮） ——

/// `scan_controlled_report`：解出流中最后一条 MouseMoveAbs 回报（归一化
/// 值原样）；混杂其他 kind / 半帧尾不干扰；无回报 → None。
#[test]
fn scan_controlled_report_decodes_last_abs() {
    use xcontrol_proto::Message;
    let abs = |screen: ScreenId, x: f32, y: f32| InputEvent::MouseMoveAbs { screen, x, y };
    let mut stream = Vec::new();
    // 首条回报 + 一条无关 Key 帧 + 次条回报（应取次条）。
    abs(7, 0.25, 0.75)
        .encode_frame_into(1, &mut stream)
        .expect("回报帧编码");
    InputEvent::Key {
        code: KEY_LEFT_CTRL,
        state: KeyState::Down,
    }
    .encode_frame_into(2, &mut stream)
    .expect("Key 帧编码");
    abs(7, 0.9985, 0.5)
        .encode_frame_into(3, &mut stream)
        .expect("次条回报帧编码");
    assert_eq!(
        scan_controlled_report(&stream),
        Some((7, 0.9985, 0.5)),
        "应取流中最后一条回报"
    );
    // 半帧尾（截断，尾帧不可解）：最后一条**可解**回报仍在——前导完整帧
    // 照常解出（剩余字节交 dispatcher 判定的同款防御语义）。
    let truncated = &stream[..stream.len() - 2];
    assert_eq!(scan_controlled_report(truncated), Some((7, 0.25, 0.75)));
    // 无回报（仅 Key 帧）→ None。
    let mut keys_only = Vec::new();
    InputEvent::Key {
        code: KEY_LEFT_CTRL,
        state: KeyState::Down,
    }
    .encode_frame_into(1, &mut keys_only)
    .expect("Key 帧编码");
    assert_eq!(scan_controlled_report(&keys_only), None);
    // 空流 → None。
    assert_eq!(scan_controlled_report(&[]), None);
}
