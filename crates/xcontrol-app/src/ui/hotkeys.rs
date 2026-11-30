//! 热键页（FR-2.5，docs/03 §4.6 全局热键 + 接收文件快捷键）。
//!
//! - 主控端显示全部五组热键（切下一台 / 切上一台 / 回主控 / 暂停恢复 / 接收文件）；
//! - 工作机端精简展示与本端相关的热键（接收文件 / 暂停恢复）；
//! - 卡片式行布局 + 键帽胶囊 + 底部统一「保存全部 / 恢复默认」操作条，避免每行重复保存按钮。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{ActiveTheme, IconName, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, SharedString, Window, div, px};
use xcontrol_config::{Config, HotkeysConfig, Role};
use xcontrol_core::hotkey::HotkeySet;

use super::{SettingsView, kit};

/// 全部热键条目（与 [`HotkeysConfig`] 五字段一一对应）。
const HOTKEY_FIELDS: [(&str, HotkeyField); 5] = [
    ("hotkeys.receive_files", HotkeyField::ReceiveFiles),
    ("hotkeys.pause", HotkeyField::Pause),
    ("hotkeys.next", HotkeyField::Next),
    ("hotkeys.prev", HotkeyField::Prev),
    ("hotkeys.back_to_host", HotkeyField::BackToHost),
];

/// 五键字段标识（读取当前值 / 写回新值共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyField {
    ReceiveFiles,
    Pause,
    Next,
    Prev,
    BackToHost,
}

impl HotkeyField {
    /// 是否对给定角色展示（主控看全量，工作机看接收文件 + 暂停）。
    const fn visible_for(self, role: Role) -> bool {
        match self {
            Self::ReceiveFiles | Self::Pause => true,
            Self::Next | Self::Prev | Self::BackToHost => matches!(role, Role::Host),
        }
    }

    /// 当前值（config 读取）。
    fn get(self, hotkeys: &HotkeysConfig) -> &str {
        match self {
            Self::ReceiveFiles => &hotkeys.receive_files,
            Self::Pause => &hotkeys.pause,
            Self::Next => &hotkeys.next,
            Self::Prev => &hotkeys.prev,
            Self::BackToHost => &hotkeys.back_to_host,
        }
    }

    /// 写回新值（commit mutate 用）。
    fn set(self, hotkeys: &mut HotkeysConfig, value: String) {
        match self {
            Self::ReceiveFiles => hotkeys.receive_files = value,
            Self::Pause => hotkeys.pause = value,
            Self::Next => hotkeys.next = value,
            Self::Prev => hotkeys.prev = value,
            Self::BackToHost => hotkeys.back_to_host = value,
        }
    }
}

/// 热键页控件状态（每键一个输入框，预填当前值）。
pub(crate) struct HotkeysPage {
    pub(crate) inputs: [Entity<InputState>; 5],
}

impl HotkeysPage {
    pub(super) fn new(
        config: &Config,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Self {
        let inputs = HOTKEY_FIELDS.map(|(_, field)| {
            let current = field.get(&config.hotkeys).to_owned();
            cx.new(|cx| InputState::new(window, cx).default_value(current))
        });
        Self { inputs }
    }
}

/// 控件订阅：无（统一经「保存全部 / 恢复默认」一次性原子校验并提交）。
pub(super) fn subscribe(_page: &HotkeysPage, _cx: &mut Context<SettingsView>) {}

/// 渲染热键页。
pub(super) fn render(
    view: &mut SettingsView,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> gpui_kit::Div {
    let theme = cx.theme().clone();
    let role = view.state.role;
    let subtitle = if role == Role::Host {
        xcontrol_i18n::tr("hotkeys.intro")
    } else {
        xcontrol_i18n::tr("hotkeys.client_intro")
    };
    let section_label = if role == Role::Host {
        xcontrol_i18n::tr("hotkeys.section_all")
    } else {
        xcontrol_i18n::tr("hotkeys.section_client")
    };

    let mut card = kit::card_list(&theme);
    let mut rendered_rows = 0usize;
    for (index, ((label, field), input)) in
        HOTKEY_FIELDS.iter().zip(&view.hotkeys.inputs).enumerate()
    {
        if !field.visible_for(role) {
            continue;
        }
        if rendered_rows > 0 {
            card = card.child(kit::divider(&theme));
        }
        rendered_rows += 1;
        let current = field.get(&view.config.hotkeys).to_owned();
        let control = h_flex()
            .gap_2()
            .items_center()
            .child(
                div()
                    .id(("hotkey-current", index))
                    .child(kit::kbd_badge(current, &theme)),
            )
            .child(div().w(px(190.)).child(Input::new(input)));
        card = card.child(kit::setting_row(
            SharedString::from(xcontrol_i18n::tr(label)),
            None,
            control.into_any_element(),
            &theme,
        ));
    }

    let footer = h_flex()
        .w_full()
        .justify_between()
        .items_center()
        .child(
            Button::new("hotkey-reset-defaults")
                .compact()
                .icon(IconName::Undo2)
                .label(xcontrol_i18n::tr("hotkeys.reset_defaults"))
                .on_click(cx.listener(|view: &mut SettingsView, _ev, window, cx| {
                    reset_defaults(view, window, cx);
                })),
        )
        .child(
            Button::new("hotkey-save-all")
                .primary()
                .compact()
                .icon(IconName::Check)
                .label(xcontrol_i18n::tr("hotkeys.save_all"))
                .on_click(cx.listener(|view: &mut SettingsView, _ev, window, cx| {
                    apply_all_hotkeys(view, window, cx);
                })),
        );

    v_flex()
        .gap_4()
        .child(kit::page_header(
            xcontrol_i18n::tr("page.hotkeys"),
            subtitle,
            &theme,
        ))
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(section_label, &theme))
                .child(card),
        )
        .child(footer)
}

/// 一次性校验并保存全部热键输入框内容。
fn apply_all_hotkeys(view: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    let mut candidate = view.config.hotkeys.clone();
    let role = view.state.role;
    for ((_, field), input) in HOTKEY_FIELDS.iter().zip(&view.hotkeys.inputs) {
        if !field.visible_for(role) {
            continue;
        }
        let raw = input.read(cx).value().trim().to_owned();
        field.set(&mut candidate, raw);
    }
    if let Err(error) = HotkeySet::from_config(&candidate) {
        tracing::warn!(target: "app::settings", %error, "invalid hotkey binding rejected");
        view.notify_text(
            xcontrol_i18n::trf(
                "notice.not_saved",
                &[
                    ("label", xcontrol_i18n::tr("label.hotkeys")),
                    ("error", &error.to_string()),
                ],
            ),
            true,
        );
        cx.notify();
        return;
    }
    tracing::info!(target: "app::settings", "hotkeys updated");
    if view.commit_config(xcontrol_i18n::tr("label.hotkeys"), |config| {
        config.hotkeys = candidate.clone();
        Ok(())
    }) {
        sync_inputs(view, &candidate, window, cx);
    }
    cx.notify();
}

/// 恢复全部热键为默认值。
fn reset_defaults(view: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    let defaults = HotkeysConfig {
        gesture_fallback: view.config.hotkeys.gesture_fallback,
        ..HotkeysConfig::default()
    };
    tracing::info!(target: "app::settings", "hotkeys reset to defaults");
    if view.commit_config(xcontrol_i18n::tr("label.hotkeys"), |config| {
        config.hotkeys = defaults.clone();
        Ok(())
    }) {
        sync_inputs(view, &defaults, window, cx);
    }
    cx.notify();
}

/// 将已保存的热键值同步回全部输入框。
fn sync_inputs(
    view: &SettingsView,
    hotkeys: &HotkeysConfig,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) {
    for ((_, field), input) in HOTKEY_FIELDS.iter().zip(&view.hotkeys.inputs) {
        let value = field.get(hotkeys).to_owned();
        input.update(cx, |state, cx| state.set_value(value, window, cx));
    }
}
