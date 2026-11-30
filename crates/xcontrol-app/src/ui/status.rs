//! 状态页（docs/06 §4「状态（默认首页）」）。
//!
//! 纯投影：入参只有 [`AppState`] 快照 + 命令入口——不持有、不回写任何会话状态。
//! 现代分组卡片布局：顶部主连接英雄卡（实时状态灯 + 对端名 + 快捷切换/接收文件）
//! + 运行统计卡片 + 候选主控列表（多主控发现时展示）。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme, IconName, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{Context, FontWeight, SharedString, Window, div, px};
use xcontrol_config::Role;

use super::{SettingsView, kit};
use crate::state::{AppState, ConnState};

/// 渲染状态页。
pub(super) fn render(
    view: &mut SettingsView,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> gpui_kit::Div {
    let theme = cx.theme().clone();
    let (dot_color, badge_bg, badge_fg) = match &view.state.conn {
        ConnState::Running { paused: false } => {
            (theme.success, theme.success.opacity(0.14), theme.success)
        }
        ConnState::Running { paused: true } => {
            (theme.warning, theme.warning.opacity(0.16), theme.warning)
        }
        ConnState::Connecting | ConnState::Handshaking => {
            (theme.info, theme.info.opacity(0.14), theme.info)
        }
        ConnState::Idle | ConnState::Disconnected { .. } => (
            theme.muted_foreground,
            theme.secondary,
            theme.muted_foreground,
        ),
    };

    let mut page = v_flex().gap_4().child(kit::page_header(
        xcontrol_i18n::tr("page.status"),
        xcontrol_i18n::tr("status.subtitle"),
        &theme,
    ));

    // 主连接英雄卡（角色 + 实时连接状态 + 快捷动作）。
    let peer_headline = view
        .state
        .peer_name
        .clone()
        .unwrap_or_else(|| view.state.conn.label());
    let mut hero = kit::card(&theme).child(
        h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .gap_3()
                    .child(kit::status_dot(dot_color))
                    .child(
                        v_flex()
                            .gap(px(2.))
                            .child(
                                div()
                                    .child(SharedString::from(peer_headline))
                                    .text_size(px(15.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground),
                            )
                            .child(
                                div()
                                    .child(SharedString::from(role_label(view.state.role)))
                                    .text_size(px(12.))
                                    .text_color(theme.muted_foreground),
                            ),
                    ),
            )
            .child(kit::badge(view.state.conn.label(), badge_bg, badge_fg)),
    );

    // 快捷动作行：主控运行中可一键切到在线从机；运行未暂停时双端均有一键接收文件。
    let running_active = matches!(view.state.conn, ConnState::Running { paused: false });
    if running_active {
        let mut actions = h_flex().gap_2().pt_1();
        if view.state.role == Role::Host
            && let Some(peer) = view.state.peer_name.clone()
        {
            actions = actions.child(
                Button::new("status-switch-slave")
                    .primary()
                    .compact()
                    .icon(IconName::ArrowRight)
                    .label(SharedString::from(xcontrol_i18n::trf(
                        "status.switch_to",
                        &[("peer", &peer)],
                    )))
                    .on_click(cx.listener(|view: &mut SettingsView, _ev, _window, cx| {
                        tracing::debug!(target: "app::ui", "status page switch to client");
                        view.core
                            .send(crate::state::CoreCommand::SwitchToSlave { target: 0 });
                        cx.notify();
                    })),
            );
        }
        actions = actions.child(
            Button::new("status-receive-files")
                .compact()
                .icon(IconName::File)
                .label(SharedString::from(format!(
                    "{} ({})",
                    xcontrol_i18n::tr("status.receive_files"),
                    view.config.hotkeys.receive_files
                )))
                .on_click(cx.listener(|view: &mut SettingsView, _ev, _window, cx| {
                    tracing::debug!(target: "app::ui", "status page receive files clicked");
                    view.core.send(crate::state::CoreCommand::TransferFiles);
                    cx.notify();
                })),
        );
        hero = hero.child(kit::divider(&theme)).child(actions);
    }

    page = page.child(hero);

    // 运行统计卡片（保留完整快照字段投影）。
    let all_rows = rows(&view.state);
    let mut stats_card = kit::card_list(&theme);
    for (index, (label, value, is_error)) in all_rows.into_iter().enumerate() {
        if index > 0 {
            stats_card = stats_card.child(kit::divider(&theme));
        }
        stats_card = stats_card.child(div().id(("status-row", index)).child(kit::kv_row(
            label,
            value,
            if is_error {
                theme.danger
            } else {
                theme.foreground
            },
            &theme,
        )));
    }
    page = page.child(
        v_flex()
            .gap_2()
            .child(kit::section_title(
                xcontrol_i18n::tr("status.section_diagnostics"),
                &theme,
            ))
            .child(stats_card),
    );

    // 候选主控列表（FR-5.5：多主控发现或待确认时呈现）。
    if !view.state.host_candidates.is_empty() {
        let mut card = kit::card_list(&theme);
        for (index, candidate) in view.state.host_candidates.iter().enumerate() {
            if index > 0 {
                card = card.child(kit::divider(&theme));
            }
            let display_name = if candidate.name.is_empty() {
                candidate.addr.as_str()
            } else {
                candidate.name.as_str()
            };
            let mut label = xcontrol_i18n::trf(
                "status.candidate_line",
                &[
                    ("checked", if candidate.confirmed { "✓ " } else { "" }),
                    ("name", display_name),
                    ("addr", &candidate.addr),
                    ("source", candidate.source),
                ],
            );
            if candidate.last_handshake_failed {
                label.push_str(xcontrol_i18n::tr("common.last_handshake_failed"));
            }
            let instance_id = candidate.instance_id_hex.clone();
            let btn = Button::new(("status-confirm-host", index))
                .compact()
                .label(if candidate.confirmed {
                    xcontrol_i18n::tr("status.confirmed_reconnect")
                } else {
                    xcontrol_i18n::tr("status.connect_remember")
                })
                .on_click(
                    cx.listener(move |view: &mut SettingsView, _ev, _window, cx| {
                        tracing::info!(
                            target: "app::ui",
                            instance_id = %instance_id,
                            "confirm host candidate from status page"
                        );
                        view.core.send(crate::state::CoreCommand::ConfirmHost {
                            instance_id: instance_id.clone(),
                        });
                        view.commit_config(xcontrol_i18n::tr("label.confirmed_host"), |config| {
                            config.net.confirmed_host = Some(instance_id.clone());
                            Ok(())
                        });
                        cx.notify();
                    }),
                );
            card = card.child(
                h_flex()
                    .w_full()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(SharedString::from(label))
                            .text_size(px(12.5))
                            .text_color(if candidate.last_handshake_failed {
                                theme.danger
                            } else {
                                theme.foreground
                            }),
                    )
                    .child(btn),
            );
        }
        page = page.child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("status.candidates_hint"),
                    &theme,
                ))
                .child(card),
        );
    }

    // 运行时等待相提示（FR-6.3：向导跳过后进程待命状态可见）。
    if view.runtime_pending {
        page = page.child(
            kit::card(&theme).child(
                div()
                    .child(xcontrol_i18n::tr("status.runtime_pending"))
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground),
            ),
        );
    }
    page
}

/// 快照 → (标签, 值, 是否错误色) 行序列（渲染顺序 = 状态页信息顺序）。
fn rows(state: &AppState) -> Vec<(String, String, bool)> {
    let idle = "-";
    vec![
        (
            xcontrol_i18n::tr("status.row_role").to_owned(),
            role_label(state.role),
            false,
        ),
        (
            xcontrol_i18n::tr("status.row_conn").to_owned(),
            state.conn.label(),
            false,
        ),
        (
            xcontrol_i18n::tr("status.row_peer").to_owned(),
            state.peer_name.clone().unwrap_or_else(|| idle.to_owned()),
            false,
        ),
        (
            xcontrol_i18n::tr("status.row_session").to_owned(),
            state
                .session_id_hex
                .clone()
                .unwrap_or_else(|| idle.to_owned()),
            false,
        ),
        (
            xcontrol_i18n::tr("status.row_events").to_owned(),
            format!("{} / {}", state.events_out, state.events_in),
            false,
        ),
        (
            xcontrol_i18n::tr("status.row_packets").to_owned(),
            format!("{} / {}", state.packets_out, state.packets_in),
            false,
        ),
        (
            xcontrol_i18n::tr("status.row_last_error").to_owned(),
            state
                .last_error
                .clone()
                .unwrap_or_else(|| xcontrol_i18n::tr("common.none").to_owned()),
            state.last_error.is_some(),
        ),
    ]
}

/// 角色显示名（FR-1.1：Host = 主控，Client = 工作机；FR-6.5 文案表）。
fn role_label(role: Role) -> String {
    match role {
        Role::Host => xcontrol_i18n::tr("status.role_host").to_owned(),
        Role::Client => xcontrol_i18n::tr("status.role_client").to_owned(),
    }
}

/// 状态页渲染的单元测试（角色显示名、快照字段 → 行序列全覆盖）。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ConnState;

    /// 角色显示名稳定（状态页文案断言依赖；11-21 术语裁定：从机 → 工作机）。
    #[test]
    fn role_labels_are_stable() {
        assert_eq!(role_label(Role::Host), "主控（Host）");
        assert_eq!(role_label(Role::Client), "工作机（Client）");
    }

    /// 快照 → 行序列：字段全覆盖、断开原因进「连接」行、无错误显示「无」、
    /// 错误行带错误色标记。
    #[test]
    fn rows_cover_snapshot_fields() {
        let state = AppState {
            role: Role::Host,
            conn: ConnState::Disconnected {
                reason: "心跳超时（9s 无帧）".to_owned(),
            },
            peer_name: Some("demo".to_owned()),
            session_id_hex: Some("abcd".to_owned()),
            events_in: 3,
            events_out: 5,
            packets_in: 7,
            packets_out: 8,
            last_error: None,
            local_screens: vec!["Display 0".to_owned(), "Display 1".to_owned()],
            host_candidates: Vec::new(),
        };
        let rows = rows(&state);
        let find = |label: &str| -> (String, bool) {
            rows.iter()
                .find(|(k, _, _)| k == label)
                .map(|(_, v, err)| (v.clone(), *err))
                .expect("行存在")
        };
        assert_eq!(find("角色").0, "主控（Host）");
        assert_eq!(
            find("连接").0,
            "Disconnected(心跳超时（9s 无帧）)",
            "断开原因含在连接行"
        );
        assert_eq!(find("对端").0, "demo");
        assert_eq!(find("会话 ID").0, "abcd");
        assert_eq!(find("事件 出/入").0, "5 / 3");
        assert_eq!(find("报文 出/入").0, "8 / 7");
        let (value, is_error) = find("最近错误");
        assert_eq!(value, "无");
        assert!(!is_error, "无错误行不是错误色");
    }

    /// 错误行：last_error 有值 → 错误色标记（状态页错误可见性）。
    #[test]
    fn error_row_is_flagged() {
        let state = AppState {
            last_error: Some("连接失败".to_owned()),
            ..AppState::default()
        };
        let rows = rows(&state);
        let (_, _, is_error) = rows
            .iter()
            .find(|(k, _, _)| k == "最近错误")
            .expect("错误行存在");
        assert!(*is_error);
    }
}
