//! 通用页（docs/06 §4「通用」）：外观与语言 / 系统与日志 / 连接安全三组卡片。

use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, Window, div, px};
use xcontrol_config::{LANGUAGE_VARIANTS, LogLevel};
use xcontrol_tray::Autostart;

use super::{ConfirmRequest, SettingsView, kit};

/// 日志级别下拉选项（docs/01 §5 五值字面值）。
const LOG_LEVELS: [LogLevel; 5] = [
    LogLevel::Error,
    LogLevel::Warn,
    LogLevel::Info,
    LogLevel::Debug,
    LogLevel::Trace,
];

/// 语言下拉选项（config 字面值序 = [`LANGUAGE_VARIANTS`]）。
const LANGUAGE_OPTIONS: [&str; 2] = ["简体中文（zh-CN）", "English (en)"];

/// 通用页控件状态。
pub(crate) struct GeneralPage {
    /// 日志级别下拉（测试经 Confirm 事件驱动确认路径）。
    pub(crate) log_level_select: Entity<SelectState<Vec<String>>>,
    /// 语言下拉（FR-6.5）。
    pub(crate) language_select: Entity<SelectState<Vec<String>>>,
    /// 新安全码输入（确认模态承担破坏性确认）。
    new_code_input: Entity<InputState>,
}

impl GeneralPage {
    pub(super) fn new(
        config: &xcontrol_config::Config,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Self {
        let selected = LOG_LEVELS
            .iter()
            .position(|level| *level == config.general.log_level)
            .unwrap_or(2);
        let lang_selected = LANGUAGE_VARIANTS
            .iter()
            .position(|variant| config.general.language.trim() == *variant)
            .unwrap_or(0);
        Self {
            log_level_select: cx.new(|cx| {
                SelectState::new(
                    LOG_LEVELS
                        .iter()
                        .map(|level| level.as_str().to_owned())
                        .collect(),
                    Some(gpui_kit::component::IndexPath::new(selected)),
                    window,
                    cx,
                )
            }),
            language_select: cx.new(|cx| {
                SelectState::new(
                    LANGUAGE_OPTIONS
                        .iter()
                        .map(|label| (*label).to_owned())
                        .collect(),
                    Some(gpui_kit::component::IndexPath::new(lang_selected)),
                    window,
                    cx,
                )
            }),
            new_code_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder(xcontrol_i18n::tr("general.ph_new_code"))
            }),
        }
    }
}

/// 控件订阅（日志级别选择 → 立即提交；语言选择 → 落盘 + 热切）。
pub(super) fn subscribe(page: &GeneralPage, cx: &mut Context<SettingsView>) {
    cx.subscribe(&page.log_level_select, |view, _entity, event, cx| {
        let SelectEvent::Confirm(Some(level)) = event else {
            return;
        };
        let Some(level) = LogLevel::parse(level) else {
            return;
        };
        tracing::info!(target: "app::settings", level = level.as_str(), "log level changed");
        view.commit_config(xcontrol_i18n::tr("label.log_level"), |config| {
            config.general.log_level = level;
            Ok(())
        });
        cx.notify();
    })
    .detach();
    cx.subscribe(&page.language_select, |view, _entity, event, cx| {
        let SelectEvent::Confirm(Some(option)) = event else {
            return;
        };
        let Some(index) = LANGUAGE_OPTIONS.iter().position(|label| label == option) else {
            return;
        };
        let language = LANGUAGE_VARIANTS[index].to_owned();
        tracing::info!(target: "app::settings", %language, "ui language changed");
        view.commit_config(xcontrol_i18n::tr("label.language"), |config| {
            config.general.language = language;
            Ok(())
        });
        cx.notify();
    })
    .detach();
}

/// 渲染通用页。
pub(super) fn render(
    view: &mut SettingsView,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> gpui_kit::Div {
    let theme = cx.theme().clone();
    let autostart_enabled = view.autostart_enabled;

    // 外观与语言卡片。
    let appearance_card = kit::card_list(&theme)
        .child(kit::setting_row(
            xcontrol_i18n::tr("label.language"),
            Some(xcontrol_i18n::tr("general.language_hint").into()),
            div()
                .w(px(190.))
                .child(
                    Select::new(&view.general.language_select)
                        .accessibility_label(xcontrol_i18n::tr("label.language")),
                )
                .into_any_element(),
            &theme,
        ))
        .child(kit::divider(&theme))
        .child(kit::setting_row(
            xcontrol_i18n::tr("general.theme_hint"),
            None,
            kit::badge(
                xcontrol_i18n::tr("general.theme_follow_system"),
                theme.secondary,
                theme.muted_foreground,
            )
            .into_any_element(),
            &theme,
        ));

    // 系统与日志卡片。
    let autostart_control = if view.autostart.is_some() {
        Switch::new("general-autostart")
            .checked(autostart_enabled)
            .on_click(
                cx.listener(|view: &mut SettingsView, _ev: &bool, _window, cx| {
                    toggle_autostart(view, cx);
                }),
            )
            .into_any_element()
    } else {
        kit::badge(
            xcontrol_i18n::tr("general.no_autostart_backend"),
            theme.secondary,
            theme.muted_foreground,
        )
        .into_any_element()
    };
    let system_card = kit::card_list(&theme)
        .child(kit::setting_row(
            xcontrol_i18n::tr("general.autostart_switch"),
            Some(xcontrol_i18n::tr("general.autostart_hint").into()),
            autostart_control,
            &theme,
        ))
        .child(kit::divider(&theme))
        .child(kit::setting_row(
            xcontrol_i18n::tr("label.log_level"),
            Some(xcontrol_i18n::tr("general.log_level_hint").into()),
            div()
                .w(px(150.))
                .child(
                    Select::new(&view.general.log_level_select)
                        .accessibility_label(xcontrol_i18n::tr("label.log_level")),
                )
                .into_any_element(),
            &theme,
        ));

    // 连接安全卡片（安全码修改）。
    let security_card = kit::card(&theme)
        .child(
            div()
                .child(xcontrol_i18n::tr("general.code_hint"))
                .text_size(px(13.))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground),
        )
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(&view.general.new_code_input).mask_toggle()),
                )
                .child(
                    Button::new("general-code-change")
                        .primary()
                        .compact()
                        .label(xcontrol_i18n::tr("general.change_btn"))
                        .on_click(cx.listener(|view: &mut SettingsView, _ev, _window, cx| {
                            request_code_change(view, cx);
                        })),
                ),
        )
        .child(
            div()
                .child(xcontrol_i18n::trf(
                    "general.code_ref_hint",
                    &[("ref", &view.config.security_code_ref)],
                ))
                .text_size(px(11.5))
                .text_color(theme.muted_foreground),
        );

    v_flex()
        .gap_4()
        .child(kit::page_header(
            xcontrol_i18n::tr("page.general"),
            xcontrol_i18n::tr("general.subtitle"),
            &theme,
        ))
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("general.section_appearance"),
                    &theme,
                ))
                .child(appearance_card),
        )
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("general.section_system"),
                    &theme,
                ))
                .child(system_card),
        )
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("general.section_security"),
                    &theme,
                ))
                .child(security_card),
        )
}

/// 自启开关切换（Autostart trait 直调；失败就地提示）。
fn toggle_autostart(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(autostart): Option<Arc<dyn Autostart>> = view.autostart.clone() else {
        return;
    };
    if autostart.is_enabled() {
        match autostart.disable() {
            Ok(()) => {
                view.autostart_enabled = false;
                tracing::info!(target: "app::autostart", "autostart disabled");
                view.notify_text(xcontrol_i18n::tr("general.autostart_disabled"), false);
            }
            Err(error) => {
                view.autostart_enabled = autostart.is_enabled();
                tracing::warn!(target: "app::autostart", %error, "failed to disable autostart");
                view.notify_text(
                    xcontrol_i18n::trf(
                        "general.autostart_disable_failed",
                        &[("error", &error.to_string())],
                    ),
                    true,
                );
            }
        }
    } else {
        match autostart.enable() {
            Ok(()) => {
                view.autostart_enabled = true;
                tracing::info!(target: "app::autostart", "autostart enabled");
                view.notify_text(xcontrol_i18n::tr("general.autostart_enabled"), false);
            }
            Err(error) => {
                view.autostart_enabled = autostart.is_enabled();
                tracing::warn!(target: "app::autostart", %error, "failed to enable autostart");
                view.notify_text(
                    xcontrol_i18n::trf(
                        "general.autostart_enable_failed",
                        &[("error", &error.to_string())],
                    ),
                    true,
                );
            }
        }
    }
    cx.notify();
}

/// 安全码修改请求（校验后进入确认模态）。
fn request_code_change(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let code = view
        .general
        .new_code_input
        .read(cx)
        .value()
        .trim()
        .to_owned();
    if code.chars().count() < 8 {
        view.notify_text(xcontrol_i18n::tr("general.err_code_too_short"), true);
        cx.notify();
        return;
    }
    tracing::debug!(target: "app::settings", "opening security code confirmation modal");
    view.confirm = Some(ConfirmRequest::ChangeCode {
        code: xcontrol_config::SecretCode::new(code),
    });
    cx.notify();
}
