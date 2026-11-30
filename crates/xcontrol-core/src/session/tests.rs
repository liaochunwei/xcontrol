use xcontrol_proto::ScreenInfo;
use xcontrol_proto::input::{KeyState, ScreenEdge};
use xcontrol_proto::xkey::{KEY_A, KEY_LEFT_ALT, KEY_LEFT_CTRL, KEY_LEFT_META, KEY_LEFT_SHIFT};

use super::*;
use crate::clock::TestClock;

/// 公共夹具：Client 会话（虚拟时钟、默认心跳参数），返回（会话, 时钟句柄）。
fn client_session(clock: TestClock) -> Session<TestClock> {
    Session::new(
        Role::Client,
        Identity {
            name: "client".into(),
            screen_name: "client-screen".into(),
            instance_id: [1; 16],
            caps: Caps::UNICODE,
            salt: [7; 16],
        },
        clock,
        Options::defaults(),
    )
}

/// 公共夹具：Host 会话。
fn host_session(clock: TestClock) -> Session<TestClock> {
    Session::new(
        Role::Host,
        Identity {
            name: "host".into(),
            screen_name: "host-screen".into(),
            instance_id: [2; 16],
            caps: Caps::UNICODE.union(Caps::ABS_POINTER),
            salt: [9; 16],
        },
        clock,
        Options::defaults(),
    )
}

fn hello_msg(major: u8, minor: u8) -> CtrlMsg {
    CtrlMsg::Hello {
        proto: ProtoVer { major, minor },
        name: "peer".into(),
        screen_name: "peer-screen".into(),
        instance_id: [3; 16],
        caps: Caps::UNICODE,
        salt: [5; 16],
    }
}

/// 推进 Client 会话到 Running（握手完成于当前时刻），返回 HandshakeComplete 通知。
fn ready_running(session: &mut Session<TestClock>) -> Notice {
    let actions = session
        .step(SessionEvent::HandshakeReady {
            hs_hash: [0xAB; 32],
        })
        .unwrap();
    assert!(actions.is_empty(), "client 就绪无出站");
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(hello_msg(1, 0))))
        .unwrap();
    assert_eq!(actions.len(), 2, "HelloBack + HandshakeComplete");
    match &actions[1] {
        SessionAction::Notice(notice) => notice.clone(),
        other => panic!("期望 Notice，实际 {other:?}"),
    }
}

/// 推进 Host 会话到 Running（就绪发 Hello = seq0，回 HelloBack），返回通知。
fn ready_running_host(session: &mut Session<TestClock>) -> Notice {
    let actions = session
        .step(SessionEvent::HandshakeReady {
            hs_hash: [0xCD; 32],
        })
        .unwrap();
    assert_eq!(actions.len(), 1, "Host 就绪发 Hello");
    let back = CtrlMsg::HelloBack {
        proto: ProtoVer::CURRENT,
        name: "client".into(),
        instance_id: [1; 16],
        caps: Caps::UNICODE,
    };
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(back)))
        .unwrap();
    assert_eq!(actions.len(), 1, "仅 HandshakeComplete 通知");
    match &actions[0] {
        SessionAction::Notice(notice) => notice.clone(),
        other => panic!("期望 Notice，实际 {other:?}"),
    }
}

/// 收集动作里的 Send seq。
fn collect_seq(action: &SessionAction, out: &mut Vec<u32>) {
    if let SessionAction::Send { seq, .. } = action {
        out.push(*seq);
    }
}

/// warp 记录 sink（闭环用例断言 `EnterScreen` 到达点；mock 模块 feature 门控
/// 不可用，本地最小实现——route.rs tests 的 MockSink 同形）。
#[derive(Default)]
struct WarpRecorder {
    warps: Vec<(ScreenId, f32, f32)>,
}

impl crate::sink::InputSink for WarpRecorder {
    fn inject(&mut self, _event: &InputEvent) -> Result<(), crate::sink::SinkError> {
        Ok(())
    }

    fn warp(&mut self, screen: ScreenId, x: f32, y: f32) -> Result<(), crate::sink::SinkError> {
        self.warps.push((screen, x, y));
        Ok(())
    }

    fn release_all(&mut self) -> Result<(), crate::sink::SinkError> {
        Ok(())
    }
}

// —— session_id ——

/// docs/02 §3.3：派生确定性 + 16B + 输入敏感；生命周期 None→Some→断开保留。
#[test]
fn session_id_derivation_and_lifecycle() {
    let h1 = [1u8; 32];
    let h2 = [2u8; 32];
    assert_eq!(derive_session_id(&h1), derive_session_id(&h1));
    assert_ne!(derive_session_id(&h1), derive_session_id(&h2));
    let id = derive_session_id(&h1);
    assert_eq!(id.len(), 16);

    let mut session = client_session(TestClock::new());
    assert_eq!(session.session_id(), None);
    session
        .step(SessionEvent::HandshakeReady { hs_hash: h1 })
        .unwrap();
    assert_eq!(session.session_id(), Some(id));
    // 断开后保留（日志/审计）
    session.step(SessionEvent::Local(LocalCmd::Quit)).unwrap();
    assert_eq!(session.session_id(), Some(id));
}

// —— 转移表全组合 ——

/// 转移表键全集（25 种事件）。
fn all_event_kinds() -> Vec<EventKind> {
    use CtrlKind as CK;
    use FrameClass as FC;
    use LocalKind as LK;
    vec![
        EventKind::HandshakeReady,
        EventKind::Timer,
        EventKind::Frame(FC::Input),
        EventKind::Frame(FC::Clip),
        EventKind::Frame(FC::Unknown),
        EventKind::Frame(FC::Ctrl(CK::Hello)),
        EventKind::Frame(FC::Ctrl(CK::HelloBack)),
        EventKind::Frame(FC::Ctrl(CK::Layout)),
        EventKind::Frame(FC::Ctrl(CK::SetOptions)),
        EventKind::Frame(FC::Ctrl(CK::Error)),
        EventKind::Frame(FC::Ctrl(CK::Ping)),
        EventKind::Frame(FC::Ctrl(CK::Pong)),
        EventKind::Frame(FC::Ctrl(CK::Pause)),
        EventKind::Frame(FC::Ctrl(CK::Resume)),
        EventKind::Local(LK::Pause),
        EventKind::Local(LK::Resume),
        EventKind::Local(LK::Switch),
        EventKind::Local(LK::Quit),
        EventKind::Local(LK::EdgeCrossing),
        EventKind::Local(LK::LocalMods),
        EventKind::Local(LK::MouseButtons),
        EventKind::Local(LK::ReleaseControl),
        EventKind::Local(LK::ForwardInput),
        EventKind::Local(LK::ReportControlledCursor),
        EventKind::Local(LK::PublishLayout),
    ]
}

/// 全组合枚举（2 角色 × 5 态暂停组合 × 25 事件 = 250）：接受集 = 白名单
/// （逐条显式声明 + 期望 Outcome），其余必须拒绝。
#[test]
fn transition_table_full_matrix() {
    type Entry = (Role, StateTag, bool, EventKind, Outcome);

    fn accept(
        roles: &[Role],
        tag: StateTag,
        paused: bool,
        kind: EventKind,
        outcome: Outcome,
        out: &mut Vec<Entry>,
    ) {
        for &role in roles {
            out.push((role, tag, paused, kind, outcome));
        }
    }

    let both = [Role::Host, Role::Client];
    let mut whitelist: Vec<Entry> = Vec::new();

    // —— Idle（角色无关）——
    for (kind, outcome) in [
        (EventKind::HandshakeReady, Outcome::EnterHandshake),
        (EventKind::Timer, Outcome::Ignore),
        (EventKind::Local(LocalKind::Quit), Outcome::Quit),
        (EventKind::Local(LocalKind::LocalMods), Outcome::Ignore),
        (EventKind::Local(LocalKind::MouseButtons), Outcome::Ignore),
    ] {
        accept(&both, StateTag::Idle, false, kind, outcome, &mut whitelist);
    }
    // —— Handshaking（Hello 仅 Client、HelloBack 仅 Host；其余角色无关）——
    accept(
        &[Role::Client],
        StateTag::Handshaking,
        false,
        EventKind::Frame(FrameClass::Ctrl(CtrlKind::Hello)),
        Outcome::EnterRunning,
        &mut whitelist,
    );
    accept(
        &[Role::Host],
        StateTag::Handshaking,
        false,
        EventKind::Frame(FrameClass::Ctrl(CtrlKind::HelloBack)),
        Outcome::EnterRunning,
        &mut whitelist,
    );
    for (kind, outcome) in [
        (
            EventKind::Frame(FrameClass::Ctrl(CtrlKind::Error)),
            Outcome::PeerFatal,
        ),
        (EventKind::Frame(FrameClass::Unknown), Outcome::Ignore),
        (
            EventKind::Frame(FrameClass::Ctrl(CtrlKind::Ping)),
            Outcome::Ignore,
        ),
        (
            EventKind::Frame(FrameClass::Ctrl(CtrlKind::Pong)),
            Outcome::Ignore,
        ),
        (
            EventKind::Frame(FrameClass::Ctrl(CtrlKind::Layout)),
            Outcome::Ignore,
        ),
        (
            EventKind::Frame(FrameClass::Ctrl(CtrlKind::SetOptions)),
            Outcome::Ignore,
        ),
        (EventKind::Timer, Outcome::Ignore),
        (EventKind::Local(LocalKind::Quit), Outcome::Quit),
        (EventKind::Local(LocalKind::LocalMods), Outcome::Ignore),
        (EventKind::Local(LocalKind::MouseButtons), Outcome::Ignore),
    ] {
        accept(
            &both,
            StateTag::Handshaking,
            false,
            kind,
            outcome,
            &mut whitelist,
        );
    }
    // —— Running（paused 两态同白名单，唯 Frame(Input) 仅未暂停接受）——
    for paused in [false, true] {
        for (kind, outcome) in [
            (EventKind::Frame(FrameClass::Unknown), Outcome::Ignore),
            (
                EventKind::Frame(FrameClass::Ctrl(CtrlKind::Error)),
                Outcome::PeerFatal,
            ),
            (
                EventKind::Frame(FrameClass::Ctrl(CtrlKind::Ping)),
                Outcome::Ping,
            ),
            (
                EventKind::Frame(FrameClass::Ctrl(CtrlKind::Pong)),
                Outcome::Ignore,
            ),
            (
                EventKind::Frame(FrameClass::Ctrl(CtrlKind::Layout)),
                Outcome::Passthrough,
            ),
            (
                EventKind::Frame(FrameClass::Ctrl(CtrlKind::SetOptions)),
                Outcome::Passthrough,
            ),
            (
                EventKind::Frame(FrameClass::Ctrl(CtrlKind::Pause)),
                Outcome::SetPaused(true),
            ),
            (
                EventKind::Frame(FrameClass::Ctrl(CtrlKind::Resume)),
                Outcome::SetPaused(false),
            ),
            (EventKind::Timer, Outcome::Heartbeat),
            (EventKind::Local(LocalKind::Pause), Outcome::SetPaused(true)),
            (
                EventKind::Local(LocalKind::Resume),
                Outcome::SetPaused(false),
            ),
            (EventKind::Local(LocalKind::Switch), Outcome::Switch),
            (EventKind::Local(LocalKind::Quit), Outcome::Quit),
            (
                EventKind::Local(LocalKind::EdgeCrossing),
                Outcome::EdgeCrossing,
            ),
            (
                EventKind::Local(LocalKind::ReleaseControl),
                Outcome::ReleaseControl,
            ),
            // 受控光标回报（双向边缘回切）：Running 内均可（Paused 宽容），
            // 被控门控在 execute 层。
            (
                EventKind::Local(LocalKind::ReportControlledCursor),
                Outcome::Passthrough,
            ),
            // 布局下发（M5）：控制帧语义，Paused 下照常（execute 层门控）。
            (
                EventKind::Local(LocalKind::PublishLayout),
                Outcome::Passthrough,
            ),
            (EventKind::Local(LocalKind::LocalMods), Outcome::Ignore),
            // 鼠标按键门控状态（11-22 第三轮）：Running 内均可（Paused
            // 照常跟踪），纯本地观测更新。
            (EventKind::Local(LocalKind::MouseButtons), Outcome::Ignore),
        ] {
            accept(
                &both,
                StateTag::Running,
                paused,
                kind,
                outcome,
                &mut whitelist,
            );
        }
        if !paused {
            accept(
                &both,
                StateTag::Running,
                paused,
                EventKind::Frame(FrameClass::Input),
                Outcome::Passthrough,
                &mut whitelist,
            );
            // 捕获转发仅未暂停（Paused 下对端拒收输入帧）
            accept(
                &both,
                StateTag::Running,
                paused,
                EventKind::Local(LocalKind::ForwardInput),
                Outcome::ForwardInput,
                &mut whitelist,
            );
        }
    }

    // 全组合断言：接受集精确等于白名单。
    let mut accepted = 0;
    for role in [Role::Host, Role::Client] {
        for (tag, paused) in [
            (StateTag::Idle, false),
            (StateTag::Handshaking, false),
            (StateTag::Running, false),
            (StateTag::Running, true),
            (StateTag::Disconnected, false),
        ] {
            for kind in all_event_kinds() {
                let actual = Session::<TestClock>::transition_table(role, tag, paused, kind);
                match whitelist
                    .iter()
                    .find(|(r, t, p, k, _)| *r == role && *t == tag && *p == paused && *k == kind)
                {
                    Some((_, _, _, _, outcome)) => {
                        assert_eq!(
                            actual,
                            Ok(*outcome),
                            "{role:?} {tag:?} paused={paused} {kind:?}"
                        );
                        accepted += 1;
                    }
                    None => {
                        assert!(
                            actual.is_err(),
                            "意外接受：{role:?} {tag:?} paused={paused} {kind:?}"
                        );
                    }
                }
            }
        }
    }
    assert_eq!(
        accepted, 112,
        "白名单应精确覆盖接受集（250 组合中的合法 112 组：M4 ReleaseControl×4 + ForwardInput×2；M5 PublishLayout×4；11-21 ReportControlledCursor×4；11-22 MouseButtons×8〔Idle×2 + Handshaking×2 + Running 未暂停/暂停×2 角色×2〕）"
    );
}

/// 关键拒绝形态的具体错误变体。
#[test]
fn rejection_error_variants() {
    // Idle + 收帧 = 未握手违规
    let mut session = client_session(TestClock::new());
    let err = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(hello_msg(1, 0))))
        .unwrap_err();
    assert_eq!(
        err,
        StateError::UnexpectedEvent {
            state: "Idle",
            event: "Frame(Ctrl(Hello))"
        }
    );
    // Host 在 Handshaking 收到 Hello = 角色错位
    let mut host = host_session(TestClock::new());
    host.step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .unwrap();
    let err = host
        .step(SessionEvent::Frame(FramePayload::Ctrl(hello_msg(1, 0))))
        .unwrap_err();
    assert_eq!(
        err,
        StateError::UnexpectedEvent {
            state: "Handshaking",
            event: "Frame(Ctrl(Hello))"
        }
    );
    // Running + 重复 HandshakeReady
    let mut client = client_session(TestClock::new());
    ready_running(&mut client);
    let err = client
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .unwrap_err();
    assert_eq!(
        err,
        StateError::UnexpectedEvent {
            state: "Running",
            event: "HandshakeReady"
        }
    );
    // Running + Clip 帧（错误通道）
    let err = client
        .step(SessionEvent::Frame(FramePayload::Clip { kind: 0x50 }))
        .unwrap_err();
    assert_eq!(
        err,
        StateError::UnexpectedEvent {
            state: "Running",
            event: "Frame(Clip)"
        }
    );
    // 终态：一切拒绝为 AlreadyDisconnected
    client.step(SessionEvent::Local(LocalCmd::Quit)).unwrap();
    for event in [
        SessionEvent::Timer,
        SessionEvent::Local(LocalCmd::Resume),
        SessionEvent::Frame(FramePayload::Unknown { kind: 0x61 }),
    ] {
        assert_eq!(client.step(event), Err(StateError::AlreadyDisconnected));
    }
}

// —— 握手与版本协商 ——

/// Client 快路径：HandshakeReady 无出站 → Hello → HelloBack + 通知，minor 取 min。
#[test]
fn client_handshake_happy_path() {
    let mut session = client_session(TestClock::new());
    assert_eq!(session.state(), &SessionState::Idle);
    assert_eq!(session.session_id(), None);
    let actions = session
        .step(SessionEvent::HandshakeReady {
            hs_hash: [0xAB; 32],
        })
        .unwrap();
    assert!(actions.is_empty());
    assert_eq!(session.state(), &SessionState::Handshaking);
    assert_eq!(session.session_id(), Some(derive_session_id(&[0xAB; 32])));

    // minor 1.2（本端 CURRENT）↔ 1.7 → 会话 minor = 2
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(hello_msg(1, 7))))
        .unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(
        actions[0],
        SessionAction::Send {
            seq: 0,
            msg: Outbound::Ctrl(CtrlMsg::HelloBack {
                proto: ProtoVer::CURRENT,
                name: "client".into(),
                instance_id: [1; 16],
                caps: Caps::UNICODE,
            })
        }
    );
    assert_eq!(
        actions[1],
        SessionAction::Notice(Notice::HandshakeComplete {
            session_id: derive_session_id(&[0xAB; 32]),
            minor: 2, // min(本端 CURRENT=1.2, 对端 1.7)
        })
    );
    assert_eq!(session.state(), &SessionState::Running { paused: false });
    assert_eq!(session.negotiated(), Some(ProtoVer { major: 1, minor: 2 }));
    assert_eq!(session.peer_name(), Some("peer"));
    assert_eq!(session.peer_instance_id(), Some([3; 16]));
    assert_eq!(session.peer_caps(), Some(Caps::UNICODE));
}

/// Host 快路径：HandshakeReady 先发 Hello → HelloBack（1.7）→ Running，无回帧。
#[test]
fn host_handshake_happy_path() {
    let mut session = host_session(TestClock::new());
    let actions = session
        .step(SessionEvent::HandshakeReady {
            hs_hash: [0xCD; 32],
        })
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Send {
            seq: 0,
            msg: Outbound::Ctrl(CtrlMsg::Hello {
                proto: ProtoVer::CURRENT,
                name: "host".into(),
                screen_name: "host-screen".into(),
                instance_id: [2; 16],
                caps: Caps::UNICODE.union(Caps::ABS_POINTER),
                salt: [9; 16],
            })
        }]
    );
    let back = CtrlMsg::HelloBack {
        proto: ProtoVer { major: 1, minor: 7 },
        name: "peer".into(),
        instance_id: [3; 16],
        caps: Caps::UNICODE,
    };
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(back)))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Notice(Notice::HandshakeComplete {
            session_id: derive_session_id(&[0xCD; 32]),
            minor: 2, // min(本端 CURRENT=1.2, 对端 1.7)
        })]
    );
    assert_eq!(session.state(), &SessionState::Running { paused: false });
    assert_eq!(session.negotiated(), Some(ProtoVer { major: 1, minor: 2 }));
}

/// major 不等 → Error{UnsupportedVersion} + 断开（docs/02 §5.2）。
#[test]
fn version_mismatch_sends_error_and_disconnects() {
    let mut session = client_session(TestClock::new());
    session
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .unwrap();
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(hello_msg(2, 0))))
        .unwrap();
    assert_eq!(actions.len(), 3, "Error 帧 + ReleaseAll + 断开通知");
    assert_eq!(
        actions[0],
        SessionAction::Send {
            seq: 0,
            msg: Outbound::Ctrl(CtrlMsg::Error {
                code: ErrCode::UNSUPPORTED_VERSION,
                msg: "版本不兼容：本地 1.2, 对端 2.0".into(),
            })
        }
    );
    assert_eq!(actions[1], SessionAction::ReleaseAll);
    assert_eq!(
        actions[2],
        SessionAction::Notice(Notice::Disconnected(DisconnectReason::VersionIncompatible))
    );
    assert_eq!(
        session.state(),
        &SessionState::Disconnected(DisconnectReason::VersionIncompatible)
    );
}

// —— 心跳（虚拟时钟） ——

/// 3s Ping / 1s ModifierSync 周期（docs/02 §4.5 + docs/03 §3）。
/// 前置：本机为控制方（`EdgeCrossing` 切出，[`ControlDir::LocalControlsPeer`]）——
/// 单向语义下只有控制方才外发周期快照。
#[test]
fn heartbeat_ping_and_modifier_sync_periods() {
    let clock = TestClock::new();
    let mut session = host_session(clock.clone());
    ready_running_host(&mut session); // t=0：Hello = seq0
    session
        .step(SessionEvent::Local(LocalCmd::LocalMods(
            Mods::LCTRL.union(Mods::LMETA),
        )))
        .unwrap();
    // 本机切出 → 成为控制方（seq1 LeaveScreen + seq2 EnterScreen）
    session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Right,
            ratio: 0.5,
        }))
        .unwrap();

    // t=1000：仅 ModifierSync（未到 3s Ping）
    clock.advance(1000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Send {
            seq: 3,
            msg: Outbound::Input(InputEvent::ModifierSync {
                mods: Mods::LCTRL.union(Mods::LMETA),
            })
        }]
    );
    // t=3000：Ping + ModifierSync（上次 sync t=1000，间隔 2000 ≥ 1000）
    clock.advance(2000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[0],
        SessionAction::Send {
            seq: 4,
            msg: Outbound::Ctrl(CtrlMsg::Ping { ts_ms: 3000 })
        }
    ));
    assert!(matches!(
        &actions[1],
        SessionAction::Send {
            seq: 5,
            msg: Outbound::Input(InputEvent::ModifierSync { .. })
        }
    ));
    // t=6000：Ping 到期（上次 t=3000）+ ModifierSync（间隔 3000 ≥ 1000）
    clock.advance(3000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[0],
        SessionAction::Send {
            seq: 6,
            msg: Outbound::Ctrl(CtrlMsg::Ping { ts_ms: 6000 })
        }
    ));
}

/// 9s 无帧判死（docs/02 §4.5）；无人在控（None 方向）时周期快照静默。
#[test]
fn heartbeat_dead_after() {
    let clock = TestClock::new();
    let mut session = client_session(clock.clone());
    ready_running(&mut session); // last_frame = 0
    // t=8999：仍活，Ping 周期已到；None 方向 → 无 ModifierSync
    clock.advance(8999);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(actions.len(), 1, "仅 Ping，不断开");
    assert!(matches!(
        &actions[0],
        SessionAction::Send {
            msg: Outbound::Ctrl(CtrlMsg::Ping { ts_ms: 8999 }),
            ..
        }
    ));
    assert_eq!(session.state(), &SessionState::Running { paused: false });
    // t=9000：判死（ReleaseAll 兜底 + 通知）
    clock.advance(1);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(
        actions,
        vec![
            SessionAction::ReleaseAll,
            SessionAction::Notice(Notice::Disconnected(DisconnectReason::Timeout)),
        ]
    );
    assert_eq!(
        session.state(),
        &SessionState::Disconnected(DisconnectReason::Timeout)
    );
}

/// 对端 Ping 刷新活性：t=4000 收 Ping → t=12000 仍活（8000 < 9000）→ t=13000 判死。
#[test]
fn incoming_frame_resets_death_timer() {
    let clock = TestClock::new();
    let mut session = client_session(clock.clone());
    ready_running(&mut session);
    clock.advance(4000);
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(CtrlMsg::Ping {
            ts_ms: 4000,
        })))
        .unwrap();
    assert!(matches!(
        &actions[0],
        SessionAction::Send {
            msg: Outbound::Ctrl(CtrlMsg::Pong { ts_ms: 4000 }),
            ..
        }
    ));
    clock.advance(8000); // t=12000，距 last_frame=4000 有 8000
    session.step(SessionEvent::Timer).unwrap();
    assert!(!matches!(session.state(), SessionState::Disconnected(_)));
    clock.advance(1000); // t=13000，9000 达阈值
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert!(matches!(
        actions.last(),
        Some(SessionAction::Notice(Notice::Disconnected(
            DisconnectReason::Timeout
        )))
    ));
}

/// 未知 kind 计活性：t=8000 收未知帧 → 判死点推迟到 17000。
#[test]
fn unknown_kind_counts_as_liveness() {
    let clock = TestClock::new();
    let mut session = client_session(clock.clone());
    ready_running(&mut session);
    clock.advance(8000);
    session
        .step(SessionEvent::Frame(FramePayload::Unknown { kind: 0x61 }))
        .unwrap();
    clock.advance(8999); // t=16999
    session.step(SessionEvent::Timer).unwrap();
    assert!(!matches!(session.state(), SessionState::Disconnected(_)));
    clock.advance(1); // t=17000
    session.step(SessionEvent::Timer).unwrap();
    assert!(matches!(
        session.state(),
        SessionState::Disconnected(DisconnectReason::Timeout)
    ));
}

/// SetOptions 更新心跳周期；0 值字段忽略（对端不可用 0 关闭心跳）。
#[test]
fn set_options_updates_timers() {
    let clock = TestClock::new();
    let mut session = client_session(clock.clone());
    ready_running(&mut session);
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(
            CtrlMsg::SetOptions {
                options: Options {
                    ping_interval_ms: 15000,
                    dead_after_ms: 60000, // 放宽判死，聚焦 Ping 周期
                    clipboard_max_bytes: 1024,
                },
            },
        )))
        .unwrap();
    assert_eq!(
        session.options(),
        Options {
            ping_interval_ms: 15000,
            dead_after_ms: 60000,
            clipboard_max_bytes: 1024,
        }
    );
    // 0 值字段忽略（追加一条 SetOptions 验证）
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(
            CtrlMsg::SetOptions {
                options: Options {
                    ping_interval_ms: 0,
                    dead_after_ms: 0,
                    clipboard_max_bytes: 0,
                },
            },
        )))
        .unwrap();
    assert_eq!(
        session.options(),
        Options {
            ping_interval_ms: 15000,
            dead_after_ms: 60000,
            clipboard_max_bytes: 1024,
        }
    );
    // t=3000：默认周期已改 15s → 无 Ping；None 方向 → 无 ModifierSync
    clock.advance(3000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert!(actions.is_empty(), "None 方向周期快照静默");
    // t=15000：Ping 到期
    clock.advance(12000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(actions.len(), 1);
    assert!(matches!(
        &actions[0],
        SessionAction::Send {
            msg: Outbound::Ctrl(CtrlMsg::Ping { ts_ms: 15000 }),
            ..
        }
    ));
}

// —— 暂停语义 ——

/// Paused 拒绝输入帧（拒帧不断连）；控制帧/恢复照常。
#[test]
fn paused_rejects_input_frames() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(CtrlMsg::Pause)))
        .unwrap();
    assert_eq!(actions, vec![SessionAction::ReleaseAll]);
    assert_eq!(session.state(), &SessionState::Running { paused: true });

    let key = InputEvent::Key {
        code: KEY_A,
        state: KeyState::Down,
    };
    let err = session
        .step(SessionEvent::Frame(FramePayload::Input(key.clone())))
        .unwrap_err();
    assert_eq!(err, StateError::PausedReject { kind: 0x01 });
    assert_eq!(session.state(), &SessionState::Running { paused: true });

    // 恢复后同样事件被注入
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(CtrlMsg::Resume)))
        .unwrap();
    assert_eq!(session.state(), &SessionState::Running { paused: false });
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(key)))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::InjectInput(InputEvent::Key {
            code: KEY_A,
            state: KeyState::Down,
        })]
    );
}

/// 本地暂停：释放 + 发 Pause 帧；恢复对称。
#[test]
fn local_pause_sends_and_releases() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    let actions = session.step(SessionEvent::Local(LocalCmd::Pause)).unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0], SessionAction::ReleaseAll);
    assert!(matches!(
        &actions[1],
        SessionAction::Send {
            msg: Outbound::Ctrl(CtrlMsg::Pause),
            ..
        }
    ));
    assert_eq!(session.state(), &SessionState::Running { paused: true });
    let actions = session.step(SessionEvent::Local(LocalCmd::Resume)).unwrap();
    assert!(matches!(
        &actions[0],
        SessionAction::Send {
            msg: Outbound::Ctrl(CtrlMsg::Resume),
            ..
        }
    ));
    assert_eq!(session.state(), &SessionState::Running { paused: false });
}

// —— 修饰键三场景（docs/03 §3） ——

/// 场景 1（切入对齐）：残留 LALT，快照 LCTRL → 合成 Up/Down + warp + 通知。
#[test]
fn enter_screen_aligns_stale_mods_and_warps() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    // 先注入 LALT（残留）
    session
        .step(SessionEvent::Frame(FramePayload::Input(InputEvent::Key {
            code: KEY_LEFT_ALT,
            state: KeyState::Down,
        })))
        .unwrap();
    assert_eq!(session.injected_mods(), Mods::LALT);

    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::EnterScreen {
                target: 1,
                edge: ScreenEdge::Left,
                ratio: 0.6,
                mods: Mods::LCTRL,
                preserve_cursor: false,
            },
        )))
        .unwrap();
    assert_eq!(
        actions,
        vec![
            SessionAction::InjectInput(InputEvent::Key {
                code: KEY_LEFT_ALT,
                state: KeyState::Up,
            }),
            SessionAction::InjectInput(InputEvent::Key {
                code: KEY_LEFT_CTRL,
                state: KeyState::Down,
            }),
            SessionAction::WarpPointer {
                screen: 1,
                x: 0.005, // 进入落点死区 0.5%（11-22 第三轮，防弹回由免疫窗承接）——该测试喂 EnterScreen{Left}
                y: 0.6,
            },
            SessionAction::Notice(Notice::EnteredControl { target: 1 }),
        ]
    );
    assert_eq!(session.injected_mods(), Mods::LCTRL);
    assert_eq!(session.control_dir(), ControlDir::PeerControlsLocal);
}

/// 场景 2（切出释放）：LeaveScreen → ReleaseAll + 基准清空 + 控制方向复位。
#[test]
fn leave_screen_releases_everything() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    // 先建立被控方向
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::EnterScreen {
                target: 1,
                edge: ScreenEdge::Left,
                ratio: 0.5,
                mods: Mods::default(),
                preserve_cursor: false,
            },
        )))
        .unwrap();
    session
        .step(SessionEvent::Frame(FramePayload::Input(InputEvent::Key {
            code: KEY_LEFT_SHIFT,
            state: KeyState::Down,
        })))
        .unwrap();
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::LeaveScreen { mods: Mods::LSHIFT },
        )))
        .unwrap();
    assert_eq!(
        actions,
        vec![
            SessionAction::ReleaseAll,
            SessionAction::Notice(Notice::LeftControl),
        ]
    );
    assert_eq!(session.injected_mods(), Mods::default());
    assert_eq!(session.control_dir(), ControlDir::None);
}

/// 场景 3（周期同步）：被控方向（PeerControlsLocal）下 ModifierSync 全量校验，
/// 差异合成 Up。
#[test]
fn modifier_sync_periodic_validation() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    // 受控开始（EnterScreen 建立方向 + 对齐基准为 LSHIFT）
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::EnterScreen {
                target: 1,
                edge: ScreenEdge::Left,
                ratio: 0.5,
                mods: Mods::LSHIFT,
                preserve_cursor: false,
            },
        )))
        .unwrap();
    assert_eq!(session.control_dir(), ControlDir::PeerControlsLocal);
    for code in [KEY_LEFT_SHIFT, KEY_LEFT_META] {
        session
            .step(SessionEvent::Frame(FramePayload::Input(InputEvent::Key {
                code,
                state: KeyState::Down,
            })))
            .unwrap();
    }
    assert_eq!(session.injected_mods(), Mods::LSHIFT.union(Mods::LMETA));
    // 对端快照只剩 LSHIFT → 合成 LMETA Up
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::ModifierSync { mods: Mods::LSHIFT },
        )))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::InjectInput(InputEvent::Key {
            code: KEY_LEFT_META,
            state: KeyState::Up,
        })]
    );
    assert_eq!(session.injected_mods(), Mods::LSHIFT);
}

/// Host 边缘穿越：释放 + LeaveScreen/EnterScreen 成对发出（mods 快照随行；
/// 越界 ratio clamp）。
#[test]
fn host_edge_crossing_emits_release_and_pair() {
    let mut session = host_session(TestClock::new());
    ready_running_host(&mut session); // Hello = seq0
    session
        .step(SessionEvent::Local(LocalCmd::LocalMods(Mods::LCTRL)))
        .unwrap();
    let actions = session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Left,
            ratio: 0.4,
        }))
        .unwrap();
    assert_eq!(
        actions,
        vec![
            SessionAction::ReleaseAll,
            SessionAction::Send {
                seq: 1,
                msg: Outbound::Input(InputEvent::LeaveScreen { mods: Mods::LCTRL }),
            },
            SessionAction::Send {
                seq: 2,
                msg: Outbound::Input(InputEvent::EnterScreen {
                    target: 1,
                    edge: ScreenEdge::Right,
                    ratio: 0.4,
                    mods: Mods::LCTRL,
                    preserve_cursor: false,
                }),
            },
        ]
    );
    // 本机切出 → 成为控制方（周期快照外发的依据）
    assert_eq!(session.control_dir(), ControlDir::LocalControlsPeer);
    // 越界 ratio 清洗到 [0,1]
    let actions = session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Top,
            ratio: 2.5,
        }))
        .unwrap();
    assert!(matches!(
        actions.last(),
        Some(SessionAction::Send { msg: Outbound::Input(InputEvent::EnterScreen { ratio, .. }), .. }) if *ratio == 1.0
    ));
}

// —— 切换请求（FR-2.5） ——

/// Switch 本地命令 → SwitchRequest；对端「ReleaseAll + SwitchAck(ok=true)」
/// （M4-hotkeys 补释放，PRD 要求 6）；结果通知。
#[test]
fn switch_request_flow() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    let actions = host
        .step(SessionEvent::Local(LocalCmd::Switch { target: 1 }))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Send {
            seq: 1,
            msg: Outbound::Input(InputEvent::SwitchRequest { target: 1 }),
        }]
    );
    let mut client = client_session(TestClock::new());
    ready_running(&mut client);
    // 受控切换前先注入按键（模拟旧会话残留）→ SwitchRequest 到达必须先释放
    client
        .step(SessionEvent::Frame(FramePayload::Input(InputEvent::Key {
            code: KEY_LEFT_SHIFT,
            state: KeyState::Down,
        })))
        .unwrap();
    let actions = client
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::SwitchRequest { target: 1 },
        )))
        .unwrap();
    assert_eq!(actions.len(), 3, "ReleaseAll + SwitchAck + Notice");
    assert_eq!(actions[0], SessionAction::ReleaseAll);
    assert!(matches!(
        &actions[1],
        SessionAction::Send {
            msg: Outbound::Input(InputEvent::SwitchAck {
                target: 1,
                ok: true
            }),
            ..
        }
    ));
    assert_eq!(
        actions[2],
        SessionAction::Notice(Notice::SwitchRequested { target: 1 })
    );
    assert_eq!(
        client.injected_mods(),
        Mods::default(),
        "残留注入基准已清空"
    );
    // Host 收到确认（无布局：进入边回退 target 左缘 = Next 语义，docs/03 §5）
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::SwitchAck {
                target: 1,
                ok: true,
            },
        )))
        .unwrap();
    assert_eq!(actions.len(), 4, "通知 + 接管序列（ReleaseAll + 2×Send）");
    assert_eq!(
        actions[0],
        SessionAction::Notice(Notice::SwitchResult {
            target: 1,
            ok: true,
        })
    );
    assert_eq!(actions[1], SessionAction::ReleaseAll, "接管前置释放");
    assert!(matches!(
        &actions[2],
        SessionAction::Send {
            msg: Outbound::Input(InputEvent::LeaveScreen { .. }),
            ..
        }
    ));
    assert!(
        matches!(
            &actions[3],
            SessionAction::Send {
                msg: Outbound::Input(InputEvent::EnterScreen {
                    target: 1,
                    // 11-20 语义链：无布局回退 = 主控右滑（滑出边 Right）
                    // → EnterScreen 进入边 Left（对侧转换收口在 EdgeCrossing）。
                    edge: ScreenEdge::Left,
                    ratio,
                    .. }),
                ..
            }
            if *ratio == crate::layout::SWITCH_ENTRY_RATIO
        ),
        "无布局回退左缘 + 居中 ratio（实际 {actions:?}）"
    );
    assert_eq!(
        host.control_dir(),
        ControlDir::LocalControlsPeer,
        "接管后主控为控制方"
    );
}

/// 切换闭环（M5，docs/03 §5 热键闭环）全链路：Host 装布局（主屏右邻从机屏）
/// → PublishLayout 下发 → 从机映射注入 → Switch → Ack → 接管 EnterScreen
/// 进入边从布局推导（target 在主屏右侧 = 左缘进入）。
#[test]
fn switch_closed_loop_with_layout_and_entry_edge() {
    use xcontrol_config::LayoutScreen;

    use crate::layout::{ScreenLayout, merge_layout};

    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host.set_layout(merge_layout(
        &ScreenLayout::new(vec![ScreenInfo {
            id: 0,
            owner: [2; 16],
            name: "Display 0".into(),
            left: None,
            right: None,
            top: None,
            bottom: None,
            scale: 1.0,
        }]),
        [2; 16],
        [1; 16],
        &[LayoutScreen {
            id: "slave-main".into(),
            relative_to: None,
            direction: Some(xcontrol_config::Direction::Right),
        }],
    ));
    // 协商 1.1（两端 CURRENT）→ Layout 下发（Hello=seq0 后 seq1）
    let actions = host
        .step(SessionEvent::Local(LocalCmd::PublishLayout))
        .unwrap();
    assert_eq!(actions.len(), 1, "PublishLayout 单帧出站");
    let mut stream = Vec::new();
    let SessionAction::Send { seq, msg } = &actions[0] else {
        panic!("期望 Send，实际 {actions:?}");
    };
    msg.encode_frame_into(*seq, &mut stream).unwrap();

    // 从机收 Layout：缓存 + 通知（执行层据以建映射表）
    let mut client = client_session(TestClock::new());
    ready_running(&mut client);
    let outcome = {
        let mut dispatcher = crate::route::Dispatcher::new(&mut client);
        dispatcher.feed(&stream)
    };
    assert_eq!(outcome.fatal, None);
    assert_eq!(
        outcome.actions,
        vec![SessionAction::Notice(Notice::LayoutReceived { screens: 2 })],
        "{:?}",
        outcome.actions
    );
    assert_eq!(client.layout().len(), 2);
    // 从机映射注入（执行层按 owner 条目序：id1 → 本机屏 0）
    client.map_peer_screen(1, 0);

    // Host Switch → 从机 Ack（布局推导进入边：主屏右邻 slave-main → 左缘）
    host.step(SessionEvent::Local(LocalCmd::Switch { target: 1 }))
        .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::SwitchAck {
                target: 1,
                ok: true,
            },
        )))
        .unwrap();
    assert!(
        matches!(
            actions.last(),
            Some(SessionAction::Send {
                msg: Outbound::Input(InputEvent::EnterScreen {
                    target: 1,
                    edge: ScreenEdge::Left,
                    ratio: 0.5,
                    ..
                }),
                ..
            })
        ),
        "布局推导进入边 = target 左缘（实际 {actions:?}）"
    );

    // 把接管序列喂给从机：EnterScreen 的 warp 已映射到本机屏 0
    let mut wire = Vec::new();
    for action in &actions[2..] {
        if let SessionAction::Send { seq, msg } = action {
            msg.encode_frame_into(*seq, &mut wire).unwrap();
        }
    }
    let outcome = {
        let mut dispatcher = crate::route::Dispatcher::new(&mut client);
        dispatcher.feed(&wire)
    };
    assert_eq!(outcome.fatal, None);
    let mut sink = WarpRecorder::default();
    crate::route::apply_actions(&outcome.actions, &mut sink, &mut |_, _| {});
    // 热键切换（11-23 用户定案）：preserve_cursor=true → 被控端**不定位**
    // ——光标留在切出时的位置（无 warp 动作）。
    assert_eq!(
        sink.warps,
        Vec::<(u16, f32, f32)>::new(),
        "热键切换 preserve_cursor=true：被控端跳过落点定位（光标原地）"
    );
    assert!(outcome.actions.iter().any(|action| matches!(
        action,
        SessionAction::Notice(Notice::EnteredControl { target: 1 })
    )));
    // MouseMoveAbs 同样映射（FR-2.7）：全局屏 1 → 本机屏 0
    client.map_peer_screen(1, 0);
    let actions = client
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 0.25,
                y: 0.75,
            },
        )))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::InjectInput(InputEvent::MouseMoveAbs {
            screen: 0,
            x: 0.25,
            y: 0.75,
        })],
        "MouseMoveAbs.screen 经映射表换算（实际 {actions:?}）"
    );
}

// —— 双向边缘回切（11-21 反馈 5，docs/03 §5） ——

/// 2×1 布局 fixture（主控 [2;16] 屏 0 右邻从机屏 1，owner=[1;16]）：
/// 边缘回切全组用例的判定图（环绕落点查面向屏 owner）。
fn host_layout_2x1() -> crate::layout::ScreenLayout {
    crate::layout::ScreenLayout::new(vec![
        ScreenInfo {
            id: 0,
            owner: [2; 16],
            name: "host-main".into(),
            left: None,
            right: Some(1),
            top: None,
            bottom: None,
            scale: 1.0,
        },
        ScreenInfo {
            id: 1,
            owner: [1; 16],
            name: "slave-main".into(),
            left: Some(0),
            right: None,
            top: None,
            bottom: None,
            scale: 1.0,
        },
    ])
}

/// Host 接管（EdgeCrossing 切出）+ 同向武装的公共前置（含 2×1 布局）。
///
/// `exit_edge` = **主控切出边**（EdgeCrossing 语义；11-22 起回切触发边 =
/// 其对侧 = 受控屏面向主控的边）。
fn host_controlling_with_outward(
    session: &mut Session<TestClock>,
    exit_edge: ScreenEdge,
    dx: f32,
    dy: f32,
) {
    session.set_layout(host_layout_2x1());
    session_takeover(session, exit_edge);
    // 免疫窗预热（11-22 慢速切入回弹修复；11-24 按时间计）：时钟越过
    // RETURN_IMMUNITY_MS 后才可触发。
    pass_immunity(session);
    session
        .step(SessionEvent::Local(LocalCmd::ForwardInput(
            InputEvent::MouseMoveRel { dx, dy },
        )))
        .unwrap();
}

/// 免疫窗预热（11-24，`edge_return_actions` 按时间计）：推进会话时钟越过
/// [`RETURN_IMMUNITY_MS`]——接管后到达的极值回报自此可触发回切。直接推进
/// 会话持有的 [`TestClock`] 句柄（子模块可见私有字段），调用方无需另持句柄。
fn pass_immunity(session: &mut Session<TestClock>) {
    session.clock.advance(RETURN_IMMUNITY_MS);
}

/// Host 接管前置（无武装、无布局注入）：EdgeCrossing 切出建立控制方上下文。
fn session_takeover(session: &mut Session<TestClock>, exit_edge: ScreenEdge) {
    session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: exit_edge,
            ratio: 0.5,
        }))
        .unwrap();
}

/// 热键/托盘切换接管前置（11-24，R1）：`Switch` → `SwitchAck{ok}` 两步接管
/// （无布局注入；`[主控 | 工作机]` 布局由调用方先行 `set_layout`）。
fn switch_takeover(session: &mut Session<TestClock>) {
    session
        .step(SessionEvent::Local(LocalCmd::Switch { target: 1 }))
        .unwrap();
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::SwitchAck {
                target: 1,
                ok: true,
            },
        )))
        .unwrap();
    assert_eq!(
        session.control_dir(),
        ControlDir::LocalControlsPeer,
        "Ack 确认后主控接管"
    );
}

/// AC1（11-24，R1）：热键/托盘切入后的回切触发边 = 受控屏**面向主控的边**
/// （= 进入边），与边缘路径一致（docs/03 §5）。`[主控 | 工作机]` 布局经
/// `Switch` + `SwitchAck` 接管：工作机**左缘**（面向主控）极值回报 + 同向移动
/// → 回切，落主控右缘内侧 0.5%；**远离主控**的边（工作机右缘）极值回报不触发。
#[test]
fn switch_takeover_return_edge_faces_host() {
    // —— 面向主控的边（工作机左缘）：极值回报 + 朝主控方向移动 → 回切 ——
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host.set_layout(host_layout_2x1());
    switch_takeover(&mut host);
    // 免疫窗预热（11-24 按时间计）：接管后 800ms 内的回报不触发。
    pass_immunity(&mut host);
    // 朝主控方向（左）移动 → 同向武装。
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: -3.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 0.0,
                y: 0.4,
            },
        )))
        .unwrap();
    assert_eq!(
        actions.len(),
        4,
        "面向主控边（工作机左缘）极值回报应触发回切（实际 {actions:?}）"
    );
    assert_eq!(actions[0], SessionAction::ReleaseAll);
    assert!(matches!(
        &actions[1],
        SessionAction::Send {
            msg: Outbound::Input(InputEvent::LeaveScreen { .. }),
            ..
        }
    ));
    assert_eq!(
        actions[2],
        SessionAction::WarpPointer {
            screen: 0,
            x: 1.0 - EDGE_RETURN_INSET,
            y: 0.4
        },
        "落点 = 主控右缘内侧 EDGE_RETURN_INSET，ratio 保持"
    );
    assert_eq!(
        actions[3],
        SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (0.0, 0.0),
        })
    );
    assert_eq!(host.control_dir(), ControlDir::None, "控制关系已终结");

    // —— 远离主控的边（工作机右缘）：极值回报 + 同向移动 → 不触发 ——
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host.set_layout(host_layout_2x1());
    switch_takeover(&mut host);
    pass_immunity(&mut host);
    // 朝远离主控方向（右）移动 → 同向武装。
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 3.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.4,
            },
        )))
        .unwrap();
    assert!(
        actions.is_empty(),
        "远离主控的边（工作机右缘）极值回报不触发回切（实际 {actions:?}）"
    );
    assert_eq!(
        host.control_dir(),
        ControlDir::LocalControlsPeer,
        "控制关系保持"
    );
}

/// 面向主控边滑出触发回切：极值回报 + 同向武装 → ReleaseControl 同型释放 +
/// 环绕落点 warp（主控左缘切出 → 受控屏右缘（面向主控）滑出 → 主控左缘内侧
/// 0.005 落点，ratio 保持）+ 通知；控制方向复位。回报本身不注入。
#[test]
fn edge_return_triggers_release_and_wrap_landing() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
    assert_eq!(host.control_dir(), ControlDir::LocalControlsPeer);

    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.4,
            },
        )))
        .unwrap();
    assert_eq!(actions.len(), 4, "ReleaseAll + LeaveScreen + warp + 通知");
    assert_eq!(actions[0], SessionAction::ReleaseAll);
    assert!(matches!(
        &actions[1],
        SessionAction::Send {
            msg: Outbound::Input(InputEvent::LeaveScreen { .. }),
            ..
        }
    ));
    assert_eq!(
        actions[2],
        SessionAction::WarpPointer {
            screen: 0,
            x: 0.005,
            y: 0.4
        },
        "环绕落点：主控面向屏（屏 0）左缘内缩 EDGE_RETURN_INSET，ratio 保持"
    );
    assert_eq!(
        actions[3],
        SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (0.0, 0.0),
        })
    );
    assert_eq!(host.control_dir(), ControlDir::None, "控制关系已终结");
}

/// 边缘驻留不触发（死区防误触）：极值回报但无同向移动（未武装）→ 仅消化；
/// 随后同向移动到达 → 下一回报触发（「仍有同方向移动事件」语义）。
#[test]
fn edge_return_requires_outward_delta_since_last_report() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host.set_layout(host_layout_2x1());
    session_takeover(&mut host, ScreenEdge::Left);
    // 免疫窗预热（11-24 按时间计）：先越过免疫窗——本用例考察的是"未武装"
    // 这一条独立防线（窗内的极值回报本就因免疫窗不触发，分不清是谁挡的）。
    pass_immunity(&mut host);

    // 驻留极值（cursor 已在边缘但用户未再向外推）：仅消化，不注入不触发。
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(
        actions.is_empty(),
        "未武装的极值回报不触发（实际 {actions:?}）"
    );

    // 同向移动 → 武装 → 下一回报触发。
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 2.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert_eq!(actions.len(), 4, "武装后极值回报触发回切");
}

/// 非极值回报不触发（容差带外/内侧位置）：同向武装下的 0.97 回报仅消化
/// 并复位武装——随后极值回报需再次武装（武装窗口 = 上一回报以来）。
#[test]
fn edge_return_requires_extreme_position() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);

    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 0.97,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(
        actions.is_empty(),
        "近边非极值不触发（对端容差带收敛契约外）"
    );

    // 武装已被上一回报复位：极值回报不触发；再武装后才触发。
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(actions.is_empty(), "武装随回报复位（极值但未再武装）");
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 1.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert_eq!(actions.len(), 4, "再武装 + 极值 → 触发");
}

/// 回切免疫窗按时间（11-24，AC6）：接管后 **799ms** 到达的极值回报不触发，
/// **800ms** 起可触发；与回报条数无关（窗内到达多少条回报都不缩短窗口）。
#[test]
fn edge_return_immunity_window_is_time_based() {
    assert_eq!(RETURN_IMMUNITY_MS, 800, "免疫窗 = 接管后 800ms");
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host.set_layout(host_layout_2x1());
    session_takeover(&mut host, ScreenEdge::Left); // t=0 接管
    assert_eq!(host.clock.peek(), 0, "接管时刻 = 会话时钟零点");
    // 窗内灌 20 条非极值回报（超过原按条数计的 16 条窗）：窗口不随条数推进。
    for _ in 0..20 {
        host.step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 0.5,
                y: 0.5,
            },
        )))
        .unwrap();
    }
    assert_eq!(
        host.clock.peek(),
        0,
        "回报不推进会话时钟（判定基准 = 回报到达时刻）"
    );

    // t=799：窗内（799 < RETURN_IMMUNITY_MS）——已同向武装的极值回报不触发。
    host.clock.advance(RETURN_IMMUNITY_MS - 1);
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 3.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(actions.is_empty(), "799ms 仍在免疫窗内（实际 {actions:?}）");
    assert_eq!(
        host.control_dir(),
        ControlDir::LocalControlsPeer,
        "控制关系保持"
    );

    // t=800：窗外——上条回报已复位武装，再武装后极值回报触发。
    host.clock.advance(1);
    assert_eq!(host.clock.peek(), RETURN_IMMUNITY_MS);
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 3.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert_eq!(actions.len(), 4, "800ms 起免疫窗失效，回切触发");
    assert_eq!(host.control_dir(), ControlDir::None, "控制关系已终结");
}

/// 远离主控的边滑出不触发（11-22 语义改判：回切只认面向主控的边；原
/// "外侧边绕回"模型废弃——空间连续穿行才是用户直觉）：主控左缘切出 →
/// 触发边 = 受控屏右缘；左缘（远离主控）极值回报无动作。
#[test]
fn edge_return_far_edge_never_triggers() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);

    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 0.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(
        actions.is_empty(),
        "远离主控的左缘极值不触发回切（实际 {actions:?}）"
    );
    assert_eq!(
        host.control_dir(),
        ControlDir::LocalControlsPeer,
        "控制关系保持"
    );
}

/// 纵向 2×1 布局 fixture（主控 [2;16] 屏 0 下邻从机屏 1，owner=[1;16]）：
/// 水平外侧边回切用例的判定图。
fn host_layout_vertical() -> crate::layout::ScreenLayout {
    crate::layout::ScreenLayout::new(vec![
        ScreenInfo {
            id: 0,
            owner: [2; 16],
            name: "host-main".into(),
            left: None,
            right: None,
            top: None,
            bottom: Some(1),
            scale: 1.0,
        },
        ScreenInfo {
            id: 1,
            owner: [1; 16],
            name: "slave-main".into(),
            left: None,
            right: None,
            top: Some(0),
            bottom: None,
            scale: 1.0,
        },
    ])
}

/// 水平外侧边接管前置：主控下缘切出 → 触发边 = 受控屏上缘（面向主控）。
/// 含纵向布局、免疫窗预热与同向（上）武装。
fn host_controlling_upward(session: &mut Session<TestClock>) {
    session.set_layout(host_layout_vertical());
    session_takeover(session, ScreenEdge::Bottom);
    pass_immunity(session);
    session
        .step(SessionEvent::Local(LocalCmd::ForwardInput(
            InputEvent::MouseMoveRel { dx: 0.0, dy: -2.5 },
        )))
        .unwrap();
}

/// 受控屏（id 1）的一条回报 → 动作序列（空 = 仅消化）。
fn slave_report(session: &mut Session<TestClock>, x: f32, y: f32) -> Vec<SessionAction> {
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs { screen: 1, x, y },
        )))
        .unwrap()
}

/// 角落排除（11-22 第三轮，docs/03 §5；11-24 由"正交轴恰为端点"改为 5%
/// 角落区）：外侧边极值命中且**正交轴**回报落在角落带 → 不回切（角落留给
/// 系统热区——KDE 触发角专用，边缘=切换）；沿边坐标中段（角落区外）照常
/// 触发。四个角点、以及**角落带内的非角点**（旧实现下会触发）各验一遍；
/// 垂直与水平外侧边各一次。带边界见 `edge_return_corner_band_boundaries`。
#[test]
fn edge_return_corner_exclusion() {
    use crate::layout::CORNER_RATIO;
    let band_mid = CORNER_RATIO / 2.0;
    // (沿边坐标, 是否回切)：角点 → 否；带内非角点 → 否（11-24）；中段 → 是。
    for (along, returns) in [
        (0.0, false),
        (band_mid, false),
        (1.0 - band_mid, false),
        (1.0, false),
        (0.5, true),
    ] {
        // —— 垂直外侧边（主控左缘切出 → 触发边 = 受控屏右缘）：回报 (1.0, along) ——
        let mut host = host_session(TestClock::new());
        ready_running_host(&mut host);
        host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
        let actions = slave_report(&mut host, 1.0, along);
        assert_eq!(
            actions.len() == 4,
            returns,
            "垂直外侧边 沿边坐标 {along} 的回切判定（实际 {actions:?}）"
        );
        if returns {
            assert_eq!(
                actions[2],
                SessionAction::WarpPointer {
                    screen: 0,
                    x: EDGE_RETURN_INSET,
                    y: along
                },
                "落点 = 主控左缘内缩，ratio = 沿边坐标保持"
            );
            assert_eq!(host.control_dir(), ControlDir::None, "回切后控制关系终结");
        } else {
            assert_eq!(
                host.control_dir(),
                ControlDir::LocalControlsPeer,
                "角落驻留不回切，控制关系保持"
            );
        }

        // —— 水平外侧边（主控下缘切出 → 触发边 = 受控屏上缘）：回报 (along, 0.0) ——
        let mut host = host_session(TestClock::new());
        ready_running_host(&mut host);
        host_controlling_upward(&mut host);
        let actions = slave_report(&mut host, along, 0.0);
        assert_eq!(
            actions.len() == 4,
            returns,
            "水平外侧边 沿边坐标 {along} 的回切判定（实际 {actions:?}）"
        );
        if returns {
            assert_eq!(
                actions[2],
                SessionAction::WarpPointer {
                    screen: 0,
                    x: along,
                    y: 1.0 - EDGE_RETURN_INSET
                },
                "落点 = 主控下缘内缩，ratio = 沿边坐标保持"
            );
        }
    }
}

/// 角落带边界（11-24，AC9）——回切侧**垂直与水平外侧边各验**：沿边坐标落在
/// 角落带内（`CORNER_RATIO − 0.001`、`1 − CORNER_RATIO + 0.001`）的极值回报
/// 不回切；带外（`CORNER_RATIO + 0.001`、`1 − CORNER_RATIO − 0.001`）照常
/// 回切，落点 ratio = 沿边坐标原值。边界值相对常量书写，不测精确端点。
#[test]
fn edge_return_corner_band_boundaries() {
    use crate::layout::CORNER_RATIO;
    let (in_low, out_low) = (CORNER_RATIO - 0.001, CORNER_RATIO + 0.001);
    let (out_high, in_high) = (1.0 - CORNER_RATIO - 0.001, 1.0 - CORNER_RATIO + 0.001);
    for (along, returns) in [
        (in_low, false),
        (out_low, true),
        (out_high, true),
        (in_high, false),
    ] {
        // 垂直外侧边：回报 (1.0, along)。
        let mut host = host_session(TestClock::new());
        ready_running_host(&mut host);
        host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
        let actions = slave_report(&mut host, 1.0, along);
        assert_eq!(
            actions.len() == 4,
            returns,
            "垂直外侧边 沿边坐标 {along}（实际 {actions:?}）"
        );
        if returns {
            assert_eq!(
                actions[2],
                SessionAction::WarpPointer {
                    screen: 0,
                    x: EDGE_RETURN_INSET,
                    y: along
                }
            );
        }
        // 水平外侧边：回报 (along, 0.0)。
        let mut host = host_session(TestClock::new());
        ready_running_host(&mut host);
        host_controlling_upward(&mut host);
        let actions = slave_report(&mut host, along, 0.0);
        assert_eq!(
            actions.len() == 4,
            returns,
            "水平外侧边 沿边坐标 {along}（实际 {actions:?}）"
        );
        if returns {
            assert_eq!(
                actions[2],
                SessionAction::WarpPointer {
                    screen: 0,
                    x: along,
                    y: 1.0 - EDGE_RETURN_INSET
                }
            );
        }
    }
}

/// 按键门控（11-22 第三轮，docs/03 §5）：任意鼠标键按下（拖文件/拖滚动条）
/// → 极值回报不回切（回报照常消化——免疫窗计时/武装复位语义不变）；
/// 松开后再武装 → 恢复触发。热键回切（ReleaseControl）不经此判定面。
#[test]
fn edge_return_gated_while_mouse_button_down() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);

    // 左键按下（LocalCmd::MouseButtons 直通，无动作产出）。
    let actions = host
        .step(SessionEvent::Local(LocalCmd::MouseButtons {
            any_down: true,
        }))
        .unwrap();
    assert!(actions.is_empty(), "按键状态更新无动作产出");

    // 按键按下期间的极值回报：不回切（回报照常消化）。
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(actions.is_empty(), "鼠标键按下不回切（实际 {actions:?}）");
    assert_eq!(
        host.control_dir(),
        ControlDir::LocalControlsPeer,
        "控制关系保持"
    );

    // 松开（任意键全释放）→ 再武装（同向移动）→ 极值回报恢复触发。
    host.step(SessionEvent::Local(LocalCmd::MouseButtons {
        any_down: false,
    }))
    .unwrap();
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 2.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert_eq!(actions.len(), 4, "松开后恢复回切触发");
    assert_eq!(host.control_dir(), ControlDir::None, "控制关系已终结");
}

/// 按键门控全态跟踪（11-22 第三轮 Pause 语义交互）：暂停期 MouseButtons
/// 照常更新（恢复后状态正确——暂停中按下的按键在恢复后仍门控）。
#[test]
fn mouse_button_tracking_persists_through_pause() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    // 暂停期按下按键：状态更新被接受（Running+Paused → Ignore，不拒帧）。
    host.step(SessionEvent::Local(LocalCmd::Pause)).unwrap();
    host.step(SessionEvent::Local(LocalCmd::MouseButtons {
        any_down: true,
    }))
    .unwrap();
    host.step(SessionEvent::Local(LocalCmd::Resume)).unwrap();
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
    // 恢复后按键状态保持按下：极值回报不回切。
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(
        actions.is_empty(),
        "暂停期按下的按键在恢复后仍门控（实际 {actions:?}）"
    );
}

/// 垂直对称（主控下缘切出 → 受控屏上缘（面向主控）滑出 → 主控下缘内侧
/// 落点，沿边坐标 x = ratio 保持）。
#[test]
fn edge_return_vertical_wrap_landing() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    // 主控屏 0 下邻从机屏 1（B.top=0）：切出边 Bottom → 触发边 = 受控屏
    // 上缘（面向主控）。
    host.set_layout(crate::layout::ScreenLayout::new(vec![
        ScreenInfo {
            id: 0,
            owner: [2; 16],
            name: "host-main".into(),
            left: None,
            right: None,
            top: None,
            bottom: Some(1),
            scale: 1.0,
        },
        ScreenInfo {
            id: 1,
            owner: [1; 16],
            name: "slave-main".into(),
            left: None,
            right: None,
            top: Some(0),
            bottom: None,
            scale: 1.0,
        },
    ]));
    host.step(SessionEvent::Local(LocalCmd::EdgeCrossing {
        target: 1,
        edge: ScreenEdge::Bottom,
        ratio: 0.5,
    }))
    .unwrap();
    // 免疫窗预热（11-24 按时间计）。
    pass_immunity(&mut host);
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 0.0, dy: -2.5 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 0.3,
                y: 0.0,
            },
        )))
        .unwrap();
    assert_eq!(
        actions[2],
        SessionAction::WarpPointer {
            screen: 0,
            x: 0.3,
            y: 0.995
        },
        "上缘滑出 → 主控下缘内缩落点，ratio = x 保持"
    );
}

/// 无布局回退（热点 Next 语义接管路径）：面向屏解析失败 → 落主屏 0
/// 面向受控屏的那条边内侧内缩（语义与布局可用时一致，仅屏 id 兜底）。
#[test]
fn edge_return_landing_falls_back_to_main_screen_without_layout() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    session_takeover(&mut host, ScreenEdge::Left);
    // 免疫窗预热（11-24 按时间计）。
    pass_immunity(&mut host);
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 2.0, dy: 0.0 },
    )))
    .unwrap();
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.6,
            },
        )))
        .unwrap();
    assert_eq!(
        actions[2],
        SessionAction::WarpPointer {
            screen: 0,
            x: 0.005,
            y: 0.6
        },
        "无布局：主屏 0 + 左缘内缩落点（环绕方向不变）"
    );
}

/// 防御面：非有限回报坐标、不匹配屏的回报——均不触发；不匹配屏不消费
/// 武装（受控屏回报才参与判定）。
#[test]
fn edge_return_rejects_non_finite_and_foreign_screen_reports() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);

    // 非有限坐标：消化不触发（武装随受控屏回报复位——防御面吞武装可接受）。
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: f32::NAN,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(actions.is_empty(), "非有限回报不触发");
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 2.0, dy: 0.0 },
    )))
    .unwrap();
    // 不匹配屏（id 5 非受控屏）：静默消化且武装保持 → 随后受控屏极值触发。
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 5,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert!(actions.is_empty(), "非受控屏回报不触发");
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::MouseMoveAbs {
                screen: 1,
                x: 1.0,
                y: 0.5,
            },
        )))
        .unwrap();
    assert_eq!(actions.len(), 4, "武装保持 + 受控屏极值 → 触发");
}

/// 被控方回报出站（docs/02 §4.2 kind 0x04 反向语义）：EnterScreen 建立
/// 受控目标 → ReportControlledCursor 出站 MouseMoveAbs（屏 = 全局目标 id）；
/// 非被控/切出后为无操作。
#[test]
fn controlled_cursor_report_outbound_gating() {
    let mut client = client_session(TestClock::new());
    ready_running(&mut client);
    // 非被控：无操作。
    assert!(
        client
            .step(SessionEvent::Local(LocalCmd::ReportControlledCursor {
                x: 0.9,
                y: 0.4
            }))
            .unwrap()
            .is_empty()
    );
    // 收 EnterScreen → 受控目标记录（屏幕 id = 全局 target，未映射原值）。
    client
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::EnterScreen {
                target: 1,
                edge: ScreenEdge::Left,
                ratio: 0.5,
                mods: Mods::default(),
                preserve_cursor: false,
            },
        )))
        .unwrap();
    assert_eq!(client.controlled_target(), Some(1), "受控目标已记录");
    let seq_next = 1; // HelloBack(seq0)；EnterScreen 处理只产注入/warp/通知（不占 seq）
    let actions = client
        .step(SessionEvent::Local(LocalCmd::ReportControlledCursor {
            x: 0.9,
            y: 0.4,
        }))
        .unwrap();
    assert!(
        matches!(
            &actions[..],
            [SessionAction::Send {
                seq,
                msg: Outbound::Input(InputEvent::MouseMoveAbs { screen: 1, x: 0.9, y: 0.4 }),
            }] if *seq == seq_next
        ),
        "回报出站 MouseMoveAbs（全局屏 id，实际 {actions:?}）"
    );
    // 收 LeaveScreen → 受控目标清除 → 回报无操作。
    client
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::LeaveScreen {
                mods: Mods::default(),
            },
        )))
        .unwrap();
    assert_eq!(client.controlled_target(), None);
    assert!(
        client
            .step(SessionEvent::Local(LocalCmd::ReportControlledCursor {
                x: 0.9,
                y: 0.4
            }))
            .unwrap()
            .is_empty(),
        "切出后回报无操作"
    );
}

/// 回报帧 wire 级回环（mac 冒烟同链路口径）：被控方回报出站帧经真实帧编码
/// → 主控 `Dispatcher` 解码喂状态机 → 回切动作产出。证明 kind 0x04 反向
/// 语义在帧层闭环（编码/解码/状态机三方契约一致）。
#[test]
fn edge_return_wire_roundtrip_via_dispatcher() {
    // —— 被控方：收 EnterScreen → 受控目标 → 回报出站（编码成帧）——
    let mut client = client_session(TestClock::new());
    ready_running(&mut client);
    client
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::EnterScreen {
                target: 1,
                edge: ScreenEdge::Left,
                ratio: 0.5,
                mods: Mods::default(),
                preserve_cursor: false,
            },
        )))
        .unwrap();
    let actions = client
        .step(SessionEvent::Local(LocalCmd::ReportControlledCursor {
            x: 1.0,
            y: 0.4,
        }))
        .unwrap();
    let mut wire = Vec::new();
    let SessionAction::Send { seq, msg } = &actions[0] else {
        panic!("期望 Send，实际 {actions:?}");
    };
    msg.encode_frame_into(*seq, &mut wire).unwrap();

    // —— 主控：接管 + 同向武装（回切前置）→ Dispatcher 喂回报帧 ——
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
    let outcome = {
        let mut dispatcher = crate::route::Dispatcher::new(&mut host);
        dispatcher.feed(&wire)
    };
    assert_eq!(outcome.fatal, None);
    assert_eq!(
        outcome.actions.len(),
        4,
        "帧级回切：ReleaseAll + LeaveScreen + warp + 通知"
    );
    assert_eq!(outcome.actions[0], SessionAction::ReleaseAll);
    assert!(matches!(
        &outcome.actions[1],
        SessionAction::Send {
            msg: Outbound::Input(InputEvent::LeaveScreen { .. }),
            ..
        }
    ));
    assert_eq!(
        outcome.actions[2],
        SessionAction::WarpPointer {
            screen: 0,
            x: 0.005,
            y: 0.4
        },
        "环绕落点随帧级路径产出"
    );
    assert_eq!(
        outcome.actions[3],
        SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (0.0, 0.0),
        }),
        "端点值回报（无越界 / 被控端不度量行程）：行程为 0"
    );
}

/// `beyond_edge`（11-24，AC10）：端点之外的值解出行程（左/上为负、右/下为
/// 正且超出 1 的部分才是行程），`[0, 1]` 内（含端点值 0.0/1.0）恒 0。
#[test]
fn beyond_edge_extracts_travel_outside_unit_range() {
    assert_eq!(beyond_edge(-37.5), -37.5, "左/上边界：负值原样");
    assert_eq!(beyond_edge(1.25), 0.25, "右/下边界：超出 1 的部分");
    for inside in [0.0, 1.0, 0.5, 0.001, 0.999] {
        assert_eq!(beyond_edge(inside), 0.0, "{inside} 在 [0,1] 内无行程");
    }
    // 回报精度下的极小越界也是行程（不做容差收敛——收敛起被控端职责）。
    assert_eq!(beyond_edge(-0.001), -0.001);
    assert!((beyond_edge(1.001) - 0.001).abs() < 1e-6);
}

/// 回切行程补偿（11-24，AC10 / R8；docs/02 §4.2 反向回报取值范围扩展）：
/// 端点之外的回报照常触发回切，越界幅值解出行程并随
/// [`Notice::EdgeReturnedToHost`] 的 `overflow` 带出；**落点 warp 不含补偿**
/// （仍为主控面向受控屏那条边的内侧内缩点，ratio = 沿边坐标——补偿由执行层
/// 加到落点上）。四条外侧边各验一次；无越界的端点值回报行程为 0。
#[test]
fn edge_return_carries_reported_travel_in_notice() {
    // (主控切出边, 同向武装 delta, 回报 (x, y), 期望行程, 期望落点 (x, y))
    let cases = [
        // 受控屏右缘（面向主控）滑出：x 越过 1 → 行程 = x − 1。
        (
            ScreenEdge::Left,
            (3.0, 0.0),
            (1.25, 0.4),
            (0.25, 0.0),
            (EDGE_RETURN_INSET, 0.4),
        ),
        // 受控屏左缘滑出：x 越过 0 → 行程为负。
        (
            ScreenEdge::Right,
            (-3.0, 0.0),
            (-40.0, 0.6),
            (-40.0, 0.0),
            (1.0 - EDGE_RETURN_INSET, 0.6),
        ),
    ];
    for (exit_edge, (dx, dy), (x, y), travel, (landing_x, landing_y)) in cases {
        let mut host = host_session(TestClock::new());
        ready_running_host(&mut host);
        host_controlling_with_outward(&mut host, exit_edge, dx, dy);
        let actions = slave_report(&mut host, x, y);
        assert_eq!(actions.len(), 4, "越界回报照常触发回切（实际 {actions:?}）");
        assert_eq!(
            actions[2],
            SessionAction::WarpPointer {
                screen: 0,
                x: landing_x,
                y: landing_y
            },
            "落点 warp 不含补偿"
        );
        assert_eq!(
            actions[3],
            SessionAction::Notice(Notice::EdgeReturnedToHost {
                target: 1,
                overflow: travel,
            }),
            "回报段行程随通知带出"
        );
    }

    // 水平外侧边（主控下缘切出 → 受控屏上缘）：y 越过 0 → 行程在 y 轴。
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_upward(&mut host);
    let actions = slave_report(&mut host, 0.3, -0.125);
    assert_eq!(
        actions[3],
        SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (0.0, -0.125),
        }),
        "受控屏上缘滑出：行程在 y 轴（x 轴无越界为 0）"
    );
    // 受控屏下缘（主控上缘切出）：y 越过 1。
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host.set_layout(host_layout_vertical());
    session_takeover(&mut host, ScreenEdge::Top);
    pass_immunity(&mut host);
    host.step(SessionEvent::Local(LocalCmd::ForwardInput(
        InputEvent::MouseMoveRel { dx: 0.0, dy: 2.5 },
    )))
    .unwrap();
    let actions = slave_report(&mut host, 0.3, 1.5);
    assert_eq!(
        actions.len(),
        4,
        "受控屏下缘越界回报触发回切（实际 {actions:?}）"
    );
    assert_eq!(
        actions[3],
        SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (0.0, 0.5),
        })
    );

    // 无越界（端点值回报——旧工作机 / macOS / X11 被控端）：行程为 0。
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
    let actions = slave_report(&mut host, 1.0, 0.4);
    assert_eq!(
        actions[3],
        SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (0.0, 0.0),
        })
    );

    // 触发条件不因越界值放宽：角落带内的越界回报（沿边坐标 y=0.02）不触发，
    // 控制关系保持——角落带仍只看沿边坐标。
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
    let actions = slave_report(&mut host, 1.25, 0.02);
    assert!(
        actions.is_empty(),
        "角落带内的越界回报不回切（实际 {actions:?}）"
    );
    assert_eq!(
        host.control_dir(),
        ControlDir::LocalControlsPeer,
        "控制关系保持"
    );
}

/// 越界回报经真实帧编解码仍解出行程（11-24，AC10）：解码只校验有限性，
/// 端点之外的值原样通过——被控方回报 `x = 1.25` 的帧经 `Dispatcher` 喂入
/// 主控状态机，通知携带 0.25 的行程（兼容性依据：旧主控忽略幅值、新主控对
/// 旧工作机的端点值回报算出 0 行程）。
#[test]
fn edge_return_travel_survives_wire_roundtrip() {
    use xcontrol_proto::Message as _;
    let mut wire = Vec::new();
    InputEvent::MouseMoveAbs {
        screen: 1,
        x: 1.25,
        y: 0.4,
    }
    .encode_frame_into(7, &mut wire)
    .expect("越界回报帧可编码");

    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host_controlling_with_outward(&mut host, ScreenEdge::Left, 3.0, 0.0);
    let outcome = {
        let mut dispatcher = crate::route::Dispatcher::new(&mut host);
        dispatcher.feed(&wire)
    };
    assert_eq!(outcome.fatal, None, "越界值不构成协议违规");
    assert_eq!(outcome.actions.len(), 4, "帧级回切触发");
    assert_eq!(
        outcome.actions[3],
        SessionAction::Notice(Notice::EdgeReturnedToHost {
            target: 1,
            overflow: (0.25, 0.0),
        }),
        "行程经 wire 往返保持"
    );
}

/// PublishLayout 门控矩阵：非 Host / 空布局 / 协商 minor < 1 → 无动作。
#[test]
fn publish_layout_gating() {
    // 非 Host：无动作
    let mut client = client_session(TestClock::new());
    ready_running(&mut client);
    client.set_layout(crate::layout::ScreenLayout::new(vec![ScreenInfo {
        id: 0,
        owner: [1; 16],
        name: "A".into(),
        left: None,
        right: None,
        top: None,
        bottom: None,
        scale: 1.0,
    }]));
    assert!(
        client
            .step(SessionEvent::Local(LocalCmd::PublishLayout))
            .unwrap()
            .is_empty(),
        "从机不下发布局"
    );
    // Host + 布局 + minor < 1（对端 1.0）：无动作（wire 门控）
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    host.set_layout(crate::layout::ScreenLayout::new(vec![ScreenInfo {
        id: 0,
        owner: [2; 16],
        name: "A".into(),
        left: None,
        right: None,
        top: None,
        bottom: None,
        scale: 1.0,
    }]));
    // ready_running_host 走 CURRENT 握手（1.1）；重开会话用 1.0 对端模拟：
    let mut host10 = host_session(TestClock::new());
    host10
        .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .unwrap();
    host10
        .step(SessionEvent::Frame(FramePayload::Ctrl(
            CtrlMsg::HelloBack {
                proto: ProtoVer { major: 1, minor: 0 },
                name: "client".into(),
                instance_id: [1; 16],
                caps: Caps::UNICODE,
            },
        )))
        .unwrap();
    host10.set_layout(crate::layout::ScreenLayout::new(vec![ScreenInfo {
        id: 0,
        owner: [2; 16],
        name: "A".into(),
        left: None,
        right: None,
        top: None,
        bottom: None,
        scale: 1.0,
    }]));
    assert!(
        host10
            .step(SessionEvent::Local(LocalCmd::PublishLayout))
            .unwrap()
            .is_empty(),
        "协商 minor=0 不发 Layout（1.0 对端解码 1.1 wire 会违规断开）"
    );
    // Host + 布局 + 协商 1.1：出站 Layout（同 switch_closed_loop 用例）
    assert_eq!(
        host.step(SessionEvent::Local(LocalCmd::PublishLayout))
            .unwrap()
            .len(),
        1
    );
    // Host 空布局：无动作
    let mut host_empty = host_session(TestClock::new());
    ready_running_host(&mut host_empty);
    assert!(
        host_empty
            .step(SessionEvent::Local(LocalCmd::PublishLayout))
            .unwrap()
            .is_empty()
    );
}

/// SwitchAck ok=false / 被控中：不接管（闭环的否定分支）。
#[test]
fn switch_ack_negative_branches_do_not_take_over() {
    // ok=false：仅通知
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::SwitchAck {
                target: 1,
                ok: false,
            },
        )))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Notice(Notice::SwitchResult {
            target: 1,
            ok: false,
        })]
    );
    assert_eq!(host.control_dir(), ControlDir::None);
    // 被控中（PeerControlsLocal）：ok=true 也不接管
    host.step(SessionEvent::Frame(FramePayload::Input(
        InputEvent::EnterScreen {
            target: 0,
            edge: ScreenEdge::Left,
            ratio: 0.5,
            mods: Mods::default(),
            preserve_cursor: false,
        },
    )))
    .unwrap();
    assert_eq!(host.control_dir(), ControlDir::PeerControlsLocal);
    let actions = host
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::SwitchAck {
                target: 1,
                ok: true,
            },
        )))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Notice(Notice::SwitchResult {
            target: 1,
            ok: true,
        })]
    );
}

/// `LocalCmd::ReleaseControl`（FR-2.5 Home）：受控中 → ReleaseAll + LeaveScreen
/// + 控制方向复位；无受控 → 无操作。
#[test]
fn release_control_releases_peer_and_resets_direction() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    // 无受控：无操作
    let actions = host
        .step(SessionEvent::Local(LocalCmd::ReleaseControl))
        .unwrap();
    assert!(actions.is_empty(), "无受控时 Home 无操作");

    // 切出建立控制方向（mods 快照随行）
    host.step(SessionEvent::Local(LocalCmd::LocalMods(Mods::LCTRL)))
        .unwrap();
    host.step(SessionEvent::Local(LocalCmd::EdgeCrossing {
        target: 1,
        edge: ScreenEdge::Right,
        ratio: 0.5,
    }))
    .unwrap();
    assert_eq!(host.control_dir(), ControlDir::LocalControlsPeer);
    let actions = host
        .step(SessionEvent::Local(LocalCmd::ReleaseControl))
        .unwrap();
    assert_eq!(
        actions,
        vec![
            SessionAction::ReleaseAll,
            SessionAction::Send {
                seq: 3, // Hello(0) + LeaveScreen(1) + EnterScreen(2) 之后
                msg: Outbound::Input(InputEvent::LeaveScreen { mods: Mods::LCTRL }),
            },
            // 11-20 回切落点：warp 回主屏内侧（防边缘回弹）。
            SessionAction::WarpPointer {
                screen: 0,
                x: 0.5,
                y: 0.6
            },
        ]
    );
    assert_eq!(host.control_dir(), ControlDir::None);
    // 复位后周期 ModifierSync 静默（控制关系终止）
    let actions = host.step(SessionEvent::Timer).unwrap();
    assert!(
        !actions.iter().any(|action| matches!(
            action,
            SessionAction::Send {
                msg: Outbound::Input(InputEvent::ModifierSync { .. }),
                ..
            }
        )),
        "无受控方向不再外发周期快照"
    );
}

/// `LocalCmd::ForwardInput`：Running 未暂停 → 出站 Input 帧（seq 同源）；
/// Paused 下被转移表拒绝（调用方门控的防御兜底）。
#[test]
fn forward_input_outbound_and_paused_reject() {
    let mut host = host_session(TestClock::new());
    ready_running_host(&mut host);
    let key = InputEvent::Key {
        code: KEY_A,
        state: KeyState::Down,
    };
    let actions = host
        .step(SessionEvent::Local(LocalCmd::ForwardInput(key.clone())))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Send {
            seq: 1,
            msg: Outbound::Input(key.clone()),
        }]
    );
    // 暂停后拒绝（UnexpectedEvent——协议违规形态，调用方断开前有门控拦截）
    host.step(SessionEvent::Local(LocalCmd::Pause)).unwrap();
    let error = host
        .step(SessionEvent::Local(LocalCmd::ForwardInput(key)))
        .unwrap_err();
    assert_eq!(
        error,
        StateError::UnexpectedEvent {
            state: "Running(Paused)",
            event: "Local(ForwardInput)",
        }
    );
}

// —— 布局与退出 ——

/// Layout 帧更新缓存（Host 本地安装同样生效）+ LayoutReceived 通知 +
/// map_peer_screen 映射注入/查询。
#[test]
fn layout_update() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    assert!(session.layout().is_empty());
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(CtrlMsg::Layout {
            screens: vec![ScreenInfo {
                id: 1,
                owner: [1; 16],
                name: "B".into(),
                left: Some(0),
                right: None,
                top: None,
                bottom: None,
                scale: 1.0,
            }],
        })))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Notice(Notice::LayoutReceived { screens: 1 })],
        "布局缓存后通知（执行层据以建映射表）"
    );
    assert_eq!(session.layout().len(), 1);
    assert_eq!(session.layout().neighbor(1, ScreenEdge::Left), Some(0));
    assert_eq!(session.layout().ids_owned_by(&[1; 16]), vec![1]);
    // Host 本地安装
    let mut host = host_session(TestClock::new());
    host.set_layout(crate::layout::ScreenLayout::new(vec![ScreenInfo {
        id: 0,
        owner: [2; 16],
        name: "A".into(),
        left: None,
        right: Some(1),
        top: None,
        bottom: None,
        scale: 1.0,
    }]));
    assert_eq!(host.layout().neighbor(0, ScreenEdge::Right), Some(1));
    // 映射注入：同 id 覆盖、未命中直通；重灌前置清空（布局更新 = 替换语义）
    host.map_peer_screen(1, 3);
    host.map_peer_screen(1, 4);
    assert_eq!(host.screen_map(), &[(1, 4)], "同 id 重复注入以最新为准");
    host.clear_screen_map();
    assert!(host.screen_map().is_empty(), "重灌前置清空（docs/02 §4.2）");
}

/// 对端 Error 帧与本地 Quit 断开路径。
#[test]
fn peer_error_and_local_quit() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Ctrl(CtrlMsg::Error {
            code: ErrCode::SERVER_FULL,
            msg: "full".into(),
        })))
        .unwrap();
    assert_eq!(
        actions,
        vec![
            SessionAction::ReleaseAll,
            SessionAction::Notice(Notice::Disconnected(DisconnectReason::PeerError {
                code: ErrCode::SERVER_FULL,
                msg: "full".into(),
            })),
        ]
    );
    assert_eq!(
        session.state(),
        &SessionState::Disconnected(DisconnectReason::PeerError {
            code: ErrCode::SERVER_FULL,
            msg: "full".into(),
        })
    );
    // Local Quit
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    let actions = session.step(SessionEvent::Local(LocalCmd::Quit)).unwrap();
    assert_eq!(
        actions,
        vec![
            SessionAction::ReleaseAll,
            SessionAction::Notice(Notice::Disconnected(DisconnectReason::LocalQuit)),
        ]
    );
    assert_eq!(
        session.state(),
        &SessionState::Disconnected(DisconnectReason::LocalQuit)
    );
}

/// 断开即释放：受控中已注入的修饰键在任意断开路径（此处 LocalQuit）
/// 都被 ReleaseAll 兜底 + 基准清空（语义裁定：防卡键不变量的断开分支）。
#[test]
fn disconnect_releases_injected_keys() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    session
        .step(SessionEvent::Frame(FramePayload::Input(InputEvent::Key {
            code: KEY_LEFT_SHIFT,
            state: KeyState::Down,
        })))
        .unwrap();
    assert_eq!(session.injected_mods(), Mods::LSHIFT);
    let actions = session.step(SessionEvent::Local(LocalCmd::Quit)).unwrap();
    assert_eq!(actions[0], SessionAction::ReleaseAll);
    assert_eq!(
        session.injected_mods(),
        Mods::default(),
        "断开后注入基准清空"
    );
}

/// 出站 seq 单调递增（HelloBack/Ping/ModifierSync 共用计数器）。
#[test]
fn outbound_seq_monotonic() {
    let clock = TestClock::new();
    let mut session = client_session(clock.clone());
    let mut seqs = Vec::new();
    assert!(
        session
            .step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
            .unwrap()
            .is_empty()
    );
    session
        .step(SessionEvent::Frame(FramePayload::Ctrl(hello_msg(1, 0))))
        .unwrap()
        .iter()
        .for_each(|a| collect_seq(a, &mut seqs));
    clock.advance(3000);
    session
        .step(SessionEvent::Timer)
        .unwrap()
        .iter()
        .for_each(|a| collect_seq(a, &mut seqs));
    clock.advance(3000);
    session
        .step(SessionEvent::Timer)
        .unwrap()
        .iter()
        .for_each(|a| collect_seq(a, &mut seqs));
    assert_eq!(
        seqs,
        vec![0, 1, 2],
        "HelloBack + 两次 Ping（None 方向无 ModifierSync）"
    );
    // Host 侧从 Hello 起算
    let mut host = host_session(TestClock::new());
    let mut seqs = Vec::new();
    host.step(SessionEvent::HandshakeReady { hs_hash: [0; 32] })
        .unwrap()
        .iter()
        .for_each(|a| collect_seq(a, &mut seqs));
    assert_eq!(seqs, vec![0]);
}

// —— ModifierSync 单向语义回归（P1：幻按键注入修复） ——

/// 回归①：无人在控（ControlDir::None）时本地 mods 不外发周期快照；
/// 收到对端 ModifierSync 宽容忽略（不注入、不断开）。
#[test]
fn modifier_sync_silent_without_control_direction() {
    let clock = TestClock::new();
    let mut session = client_session(clock.clone());
    ready_running(&mut session);
    assert_eq!(session.control_dir(), ControlDir::None);
    session
        .step(SessionEvent::Local(LocalCmd::LocalMods(Mods::LSHIFT)))
        .unwrap();

    // 1s tick：无 ModifierSync（修复前此处会外发并注入对端）
    clock.advance(1000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert!(
        actions.iter().all(|a| !matches!(
            a,
            SessionAction::Send {
                msg: Outbound::Input(InputEvent::ModifierSync { .. }),
                ..
            }
        )),
        "None 方向不得外发周期快照：{actions:?}"
    );
    // 3s tick：仅 Ping
    clock.advance(2000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(actions.len(), 1);
    assert!(matches!(
        &actions[0],
        SessionAction::Send {
            msg: Outbound::Ctrl(CtrlMsg::Ping { .. }),
            ..
        }
    ));

    // 收到对端 sync：None 方向 → 忽略（不注入、不违规断开）
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::ModifierSync { mods: Mods::LSHIFT },
        )))
        .unwrap();
    assert!(actions.is_empty(), "None 方向收到 sync 必须忽略");
    assert_eq!(
        session.injected_mods(),
        Mods::default(),
        "不得产生幻按键注入"
    );
    assert_eq!(session.state(), &SessionState::Running { paused: false });
}

/// 回归②：被控方向（PeerControlsLocal）收到 sync 才产生合成注入。
#[test]
fn modifier_sync_applies_only_when_peer_controls_local() {
    let mut session = client_session(TestClock::new());
    ready_running(&mut session);
    // 受控开始：EnterScreen 建立方向 + 无条件对齐
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::EnterScreen {
                target: 1,
                edge: ScreenEdge::Right,
                ratio: 0.5,
                mods: Mods::LCTRL,
                preserve_cursor: false,
            },
        )))
        .unwrap();
    assert_eq!(session.control_dir(), ControlDir::PeerControlsLocal);
    assert_eq!(session.injected_mods(), Mods::LCTRL);
    // 对端新增 LMETA：本地补按下
    session
        .step(SessionEvent::Frame(FramePayload::Input(InputEvent::Key {
            code: KEY_LEFT_META,
            state: KeyState::Down,
        })))
        .unwrap();
    // 周期校验：对端快照 LCTRL|LMETA → 已一致，无动作
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::ModifierSync {
                mods: Mods::LCTRL.union(Mods::LMETA),
            },
        )))
        .unwrap();
    assert!(actions.is_empty());
    assert_eq!(session.injected_mods(), Mods::LCTRL.union(Mods::LMETA));
    // 对端快照回落 LCTRL → 合成 LMETA Up（被控方才应用）
    let actions = session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::ModifierSync { mods: Mods::LCTRL },
        )))
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::InjectInput(InputEvent::Key {
            code: KEY_LEFT_META,
            state: KeyState::Up,
        })]
    );
}

/// 回归③：本机控制对端（LocalControlsPeer，经 EdgeCrossing 建立）时，
/// 本地 mods 变化 → 1s tick 产出 ModifierSync；LeaveScreen 复位后停止。
#[test]
fn modifier_sync_sent_only_when_local_controls_peer() {
    let clock = TestClock::new();
    let mut session = host_session(clock.clone());
    ready_running_host(&mut session);
    session
        .step(SessionEvent::Local(LocalCmd::LocalMods(Mods::LCTRL)))
        .unwrap();
    // t=1000：None 方向 → 静默
    clock.advance(1000);
    assert!(session.step(SessionEvent::Timer).unwrap().is_empty());

    // 本机切出 → LocalControlsPeer → 周期快照开启
    session
        .step(SessionEvent::Local(LocalCmd::EdgeCrossing {
            target: 1,
            edge: ScreenEdge::Right,
            ratio: 0.5,
        }))
        .unwrap();
    assert_eq!(session.control_dir(), ControlDir::LocalControlsPeer);
    // t=2000：距上次基准（t=0）2000 ≥ 1000 → 外发
    clock.advance(1000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::Send {
            seq: 3, // Hello=0, LeaveScreen=1, EnterScreen=2
            msg: Outbound::Input(InputEvent::ModifierSync { mods: Mods::LCTRL }),
        }]
    );

    // 对端切回（LeaveScreen）→ 方向复位 → 周期快照停止
    session
        .step(SessionEvent::Frame(FramePayload::Input(
            InputEvent::LeaveScreen {
                mods: Mods::default(),
            },
        )))
        .unwrap();
    assert_eq!(session.control_dir(), ControlDir::None);
    clock.advance(1000);
    let actions = session.step(SessionEvent::Timer).unwrap();
    assert!(
        actions.iter().all(|a| !matches!(
            a,
            SessionAction::Send {
                msg: Outbound::Input(InputEvent::ModifierSync { .. }),
                ..
            }
        )),
        "方向复位后不得再外发周期快照：{actions:?}"
    );
}
