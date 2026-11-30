//! 剪贴板页（FR-4.4/4.5，docs/04 同步范围/上限/格式编辑面）。
//!
//! 现代分组卡片布局：
//! - 同步范围：分段胶囊按钮（当前激活工作机 / 全部工作机），取代原先双开关模拟单选；
//! - 大小上限：人类可读 MB 徽章 + 快捷档位按钮（关闭 / 4 MB / 16 MB / 64 MB）+ 精确字节输入框；
//! - 允许的格式：独立卡片内每格式一行 + 清晰开关。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Entity, SharedString, Window, div, px};
use xcontrol_config::{
    ClipboardConfig, ClipboardFormat, ClipboardScope, Config, MAX_CLIPBOARD_BYTES_LIMIT,
};

use super::{SettingsView, kit};

/// 剪贴板大小快捷预设（字节，供一键选择）。
const MAX_BYTES_PRESETS: [(u64, Option<&str>); 4] = [
    (0, Some("clipboard.preset_off")),
    (4 * 1024 * 1024, None),
    (16 * 1024 * 1024, None),
    (MAX_CLIPBOARD_BYTES_LIMIT, None),
];

/// 剪贴板页控件状态。
pub(crate) struct ClipboardPage {
    /// 大小上限输入（字节；0 = 禁用；测试经实体 setup 内容）。
    pub(crate) max_bytes_input: Entity<InputState>,
}

impl ClipboardPage {
    pub(super) fn new(
        config: &Config,
        window: &mut Window,
        cx: &mut Context<SettingsView>,
    ) -> Self {
        Self {
            max_bytes_input: cx.new(|cx| {
                InputState::new(window, cx)
                    .default_value(config.clipboard.max_bytes.to_string())
                    .placeholder(xcontrol_i18n::trf(
                        "clipboard.ph_max_bytes",
                        &[("n", &MAX_CLIPBOARD_BYTES_LIMIT.to_string())],
                    ))
            }),
        }
    }
}

/// 控件订阅：输入回显（保存按钮与快捷档位承担提交路径）。
pub(super) fn subscribe(_page: &ClipboardPage, _cx: &mut Context<SettingsView>) {}

/// 字节数 → 人类可读标签（`Off` / `16 MB` / `512 KB` / `1024 B`）。
fn format_bytes_human(bytes: u64) -> String {
    if bytes == 0 {
        xcontrol_i18n::tr("clipboard.preset_off").to_owned()
    } else if bytes.is_multiple_of(1024 * 1024) {
        format!("{} MB", bytes / (1024 * 1024))
    } else if bytes.is_multiple_of(1024) {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{bytes} B")
    }
}

/// 渲染剪贴板页。
pub(super) fn render(
    view: &mut SettingsView,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> gpui_kit::Div {
    let theme = cx.theme().clone();
    let clipboard = &view.config.clipboard;
    let current_scope = clipboard.scope;
    let current_max = clipboard.max_bytes;
    let text_on = clipboard.formats.contains(&ClipboardFormat::Text);
    let image_on = clipboard.formats.contains(&ClipboardFormat::Image);
    let html_on = clipboard.formats.contains(&ClipboardFormat::Html);

    // 同步范围分段按钮。
    let scope_current_btn = {
        let btn = Button::new("clipboard-scope-current")
            .compact()
            .label(xcontrol_i18n::tr("clipboard.scope_current"))
            .on_click(cx.listener(|view: &mut SettingsView, _ev, _window, cx| {
                set_scope(view, ClipboardScope::Current, cx);
            }));
        if current_scope == ClipboardScope::Current {
            btn.primary()
        } else {
            btn
        }
    };
    let scope_all_btn = {
        let btn = Button::new("clipboard-scope-all")
            .compact()
            .label(xcontrol_i18n::tr("clipboard.scope_all"))
            .on_click(cx.listener(|view: &mut SettingsView, _ev, _window, cx| {
                set_scope(view, ClipboardScope::All, cx);
            }));
        if current_scope == ClipboardScope::All {
            btn.primary()
        } else {
            btn
        }
    };
    let scope_control = h_flex()
        .gap_1()
        .p(px(2.))
        .rounded(px(8.))
        .bg(theme.secondary)
        .child(scope_current_btn)
        .child(scope_all_btn);

    // 大小上限预设胶囊 + 精确字节输入。
    let mut presets_row = h_flex().gap_1().items_center();
    for (idx, (preset_bytes, key_opt)) in MAX_BYTES_PRESETS.iter().enumerate() {
        let preset = *preset_bytes;
        let label = match key_opt {
            Some(key) => xcontrol_i18n::tr(key).to_owned(),
            None => format_bytes_human(preset),
        };
        let btn = Button::new(("clipboard-preset", idx))
            .compact()
            .label(SharedString::from(label))
            .on_click(
                cx.listener(move |view: &mut SettingsView, _ev, window, cx| {
                    apply_preset_bytes(view, preset, window, cx);
                }),
            );
        let btn = if current_max == preset {
            btn.primary()
        } else {
            btn
        };
        presets_row = presets_row.child(btn);
    }

    let max_bytes_section = v_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_2()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .child(xcontrol_i18n::tr("label.clipboard_max"))
                        .text_size(px(13.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM),
                )
                .child(kit::badge(
                    format_bytes_human(current_max),
                    theme.secondary,
                    theme.foreground,
                )),
        )
        .child(
            div()
                .child(xcontrol_i18n::trf(
                    "clipboard.max_hint",
                    &[("n", &MAX_CLIPBOARD_BYTES_LIMIT.to_string())],
                ))
                .text_size(px(11.5))
                .text_color(theme.muted_foreground),
        )
        .child(presets_row)
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .pt_1()
                .child(
                    div()
                        .w(px(200.))
                        .child(Input::new(&view.clipboard.max_bytes_input)),
                )
                .child(
                    Button::new("clipboard-max-save")
                        .label(xcontrol_i18n::tr("common.save"))
                        .compact()
                        .on_click(cx.listener(|view: &mut SettingsView, _ev, window, cx| {
                            apply_max_bytes(view, window, cx);
                        })),
                ),
        );

    let sync_card = kit::card_list(&theme)
        .child(kit::setting_row(
            xcontrol_i18n::tr("clipboard.scope"),
            None,
            scope_control.into_any_element(),
            &theme,
        ))
        .child(kit::divider(&theme))
        .child(max_bytes_section);

    let formats_card = kit::card_list(&theme)
        .child(kit::setting_row(
            xcontrol_i18n::tr("clipboard.format_text"),
            None,
            Switch::new("clipboard-format-text")
                .checked(text_on)
                .on_click(
                    cx.listener(|view: &mut SettingsView, ev: &bool, _window, cx| {
                        toggle_format(view, ClipboardFormat::Text, *ev, cx);
                    }),
                )
                .into_any_element(),
            &theme,
        ))
        .child(kit::divider(&theme))
        .child(kit::setting_row(
            xcontrol_i18n::tr("clipboard.format_image"),
            None,
            Switch::new("clipboard-format-image")
                .checked(image_on)
                .on_click(
                    cx.listener(|view: &mut SettingsView, ev: &bool, _window, cx| {
                        toggle_format(view, ClipboardFormat::Image, *ev, cx);
                    }),
                )
                .into_any_element(),
            &theme,
        ))
        .child(kit::divider(&theme))
        .child(kit::setting_row(
            "HTML",
            None,
            Switch::new("clipboard-format-html")
                .checked(html_on)
                .on_click(
                    cx.listener(|view: &mut SettingsView, ev: &bool, _window, cx| {
                        toggle_format(view, ClipboardFormat::Html, *ev, cx);
                    }),
                )
                .into_any_element(),
            &theme,
        ));

    v_flex()
        .gap_4()
        .child(kit::page_header(
            xcontrol_i18n::tr("page.clipboard"),
            xcontrol_i18n::tr("clipboard.intro"),
            &theme,
        ))
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("clipboard.section_sync"),
                    &theme,
                ))
                .child(sync_card),
        )
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("clipboard.section_formats"),
                    &theme,
                ))
                .child(formats_card),
        )
}

/// 范围切换（current/all 单选语义——点中即提交）。
fn set_scope(view: &mut SettingsView, scope: ClipboardScope, cx: &mut Context<SettingsView>) {
    tracing::debug!(target: "app::settings", ?scope, "clipboard scope updated");
    view.commit_config(xcontrol_i18n::tr("label.clipboard_scope"), |config| {
        config.clipboard.scope = scope;
        Ok(())
    });
    cx.notify();
}

/// 格式开关提交（text/image/html；空列表 = 禁用同步，允许——FR-4.4 语义）。
fn toggle_format(
    view: &mut SettingsView,
    format: ClipboardFormat,
    enable: bool,
    cx: &mut Context<SettingsView>,
) {
    tracing::debug!(target: "app::settings", ?format, enable, "clipboard format toggled");
    view.commit_config(xcontrol_i18n::tr("label.clipboard_format"), |config| {
        apply_format_toggle(&mut config.clipboard, format, enable);
        Ok(())
    });
    cx.notify();
}

/// 格式集合变更（纯函数——单测覆盖；空列表 = 禁用同步）。
fn apply_format_toggle(clipboard: &mut ClipboardConfig, format: ClipboardFormat, enable: bool) {
    let contains = clipboard.formats.contains(&format);
    if enable && !contains {
        clipboard.formats.push(format);
    } else if !enable && contains {
        clipboard.formats.retain(|item| *item != format);
    }
}

/// 快捷预设按钮提交并同步回输入框。
fn apply_preset_bytes(
    view: &mut SettingsView,
    value: u64,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) {
    tracing::debug!(target: "app::settings", value, "clipboard max bytes preset selected");
    if view.commit_config(xcontrol_i18n::tr("label.clipboard_max"), |config| {
        config.clipboard.max_bytes = value;
        Ok(())
    }) {
        view.clipboard.max_bytes_input.update(cx, |state, cx| {
            state.set_value(value.to_string(), window, cx);
        });
    }
    cx.notify();
}

/// 上限应用（校验：数字、0..=MAX；非法就地拒绝，docs/06 §4）。
fn apply_max_bytes(view: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    let raw = view
        .clipboard
        .max_bytes_input
        .read(cx)
        .value()
        .trim()
        .to_owned();
    let parsed: Result<u64, _> = raw.parse();
    let value = match parsed {
        Ok(value) if value <= MAX_CLIPBOARD_BYTES_LIMIT => value,
        Ok(value) => {
            let error = xcontrol_i18n::trf(
                "clipboard.err_over_limit",
                &[
                    ("v", &value.to_string()),
                    ("n", &MAX_CLIPBOARD_BYTES_LIMIT.to_string()),
                ],
            );
            view.notify_text(error, true);
            cx.notify();
            return;
        }
        Err(_) => {
            view.notify_text(
                xcontrol_i18n::trf("clipboard.err_not_number", &[("raw", &format!("{raw:?}"))]),
                true,
            );
            cx.notify();
            return;
        }
    };
    tracing::debug!(target: "app::settings", value, "clipboard max bytes updated");
    if view.commit_config(xcontrol_i18n::tr("label.clipboard_max"), |config| {
        config.clipboard.max_bytes = value;
        Ok(())
    }) {
        view.clipboard.max_bytes_input.update(cx, |state, cx| {
            state.set_value(value.to_string(), window, cx);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 格式开关纯函数：加入/移除/幂等；空列表 = 禁用语义允许。
    #[test]
    fn apply_format_toggle_is_idempotent() {
        let mut clipboard = ClipboardConfig::default();
        apply_format_toggle(&mut clipboard, ClipboardFormat::Text, false);
        assert!(!clipboard.formats.contains(&ClipboardFormat::Text));
        apply_format_toggle(&mut clipboard, ClipboardFormat::Text, false);
        assert!(!clipboard.formats.contains(&ClipboardFormat::Text), "幂等");
        apply_format_toggle(&mut clipboard, ClipboardFormat::Text, true);
        assert!(clipboard.formats.contains(&ClipboardFormat::Text));
        apply_format_toggle(&mut clipboard, ClipboardFormat::Text, true);
        assert_eq!(
            clipboard
                .formats
                .iter()
                .filter(|item| **item == ClipboardFormat::Text)
                .count(),
            1,
            "重复开启不产生重复项"
        );
        // 全关 = 禁用同步（合法形态）。
        for format in [
            ClipboardFormat::Text,
            ClipboardFormat::Image,
            ClipboardFormat::Html,
        ] {
            apply_format_toggle(&mut clipboard, format, false);
        }
        assert!(clipboard.formats.is_empty(), "空 formats = 禁用同步");
    }
}
