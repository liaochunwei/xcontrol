//! 设置窗口现代视觉原语（统一卡片容器、行布局、徽章、快捷键胶囊与提示条）。
//!
//! 全部配色来自 `gpui_kit::component::ActiveTheme` 主题令牌（明暗模式自适应，
//! 零硬编码色值）；布局借鉴 macOS System Settings / Linear 的分组卡片层次。

use gpui_kit::component::{Icon, IconName, ThemeColor, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Div, FontWeight, Hsla, SharedString, div, px};

/// 统一页面头部（主标题 + 简短副标题）。
#[must_use]
pub(super) fn page_header(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    theme: &ThemeColor,
) -> Div {
    v_flex()
        .gap_1()
        .pb_1()
        .child(
            div()
                .child(title.into())
                .text_size(px(18.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground),
        )
        .child(
            div()
                .child(subtitle.into())
                .text_size(px(12.))
                .text_color(theme.muted_foreground),
        )
}

/// 分组小节标题（卡片上方轻权重标签）。
#[must_use]
pub(super) fn section_title(label: impl Into<SharedString>, theme: &ThemeColor) -> Div {
    div()
        .px_1()
        .child(label.into())
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
}

/// 带内边距的分组卡片容器。
#[must_use]
pub(super) fn card(theme: &ThemeColor) -> Div {
    v_flex()
        .w_full()
        .p_4()
        .gap_3()
        .rounded(px(10.))
        .bg(theme.group_box)
        .border_1()
        .border_color(theme.border.opacity(0.75))
}

/// 列表式分组卡片（内部行之间用 [`divider`] 分隔）。
#[must_use]
pub(super) fn card_list(theme: &ThemeColor) -> Div {
    v_flex()
        .w_full()
        .rounded(px(10.))
        .bg(theme.group_box)
        .border_1()
        .border_color(theme.border.opacity(0.75))
        .overflow_hidden()
}

/// 卡片内 1px 细分割线。
#[must_use]
pub(super) fn divider(theme: &ThemeColor) -> Div {
    div().w_full().h(px(1.)).bg(theme.border.opacity(0.55))
}

/// 标准设置行：左侧标题 + 可选副文案，右侧控件（开关/下拉/按钮/输入框）。
#[must_use]
pub(super) fn setting_row(
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    control: AnyElement,
    theme: &ThemeColor,
) -> Div {
    let mut left = v_flex().flex_1().min_w(px(0.)).gap(px(2.)).child(
        div()
            .child(title.into())
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground),
    );
    if let Some(desc) = description {
        left = left.child(
            div()
                .child(desc)
                .text_size(px(11.5))
                .text_color(theme.muted_foreground),
        );
    }
    h_flex()
        .w_full()
        .px_4()
        .py_3()
        .gap_4()
        .items_center()
        .justify_between()
        .child(left)
        .child(div().flex_shrink_0().child(control))
}

/// 紧凑键值信息行（状态页/关于页用）。
#[must_use]
pub(super) fn kv_row(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    value_color: Hsla,
    theme: &ThemeColor,
) -> Div {
    h_flex()
        .w_full()
        .px_4()
        .py(px(10.))
        .gap_3()
        .items_center()
        .justify_between()
        .child(
            div()
                .child(label.into())
                .text_size(px(12.5))
                .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .child(value.into())
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(value_color),
        )
}

/// 胶囊状态徽章。
#[must_use]
pub(super) fn badge(text: impl Into<SharedString>, bg: Hsla, fg: Hsla) -> Div {
    div()
        .px_2()
        .py(px(2.))
        .rounded_full()
        .bg(bg)
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(text.into())
}

/// 键盘快捷键键帽胶囊（如 `Ctrl+Alt+V`）。
#[must_use]
pub(super) fn kbd_badge(text: impl Into<SharedString>, theme: &ThemeColor) -> Div {
    div()
        .px_2()
        .py(px(3.))
        .rounded(px(6.))
        .bg(theme.secondary)
        .border_1()
        .border_color(theme.border)
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(text.into())
}

/// 8px 圆形连接状态指示灯。
#[must_use]
pub(super) fn status_dot(color: Hsla) -> Div {
    div()
        .w(px(8.))
        .h(px(8.))
        .flex_shrink_0()
        .rounded_full()
        .bg(color)
}

/// 底部就地状态提示条（替代原裸文本；保留 `notice-bar` id）。
#[must_use]
pub(super) fn toast_banner(
    text: String,
    is_error: bool,
    theme: &ThemeColor,
) -> gpui_kit::Stateful<Div> {
    let (bg, border, fg, icon) = if is_error {
        (
            theme.danger.opacity(0.12),
            theme.danger.opacity(0.4),
            theme.danger,
            IconName::CircleAlert,
        )
    } else {
        (
            theme.success.opacity(0.10),
            theme.success.opacity(0.35),
            theme.foreground,
            IconName::CircleCheck,
        )
    };
    let icon_color = if is_error {
        theme.danger
    } else {
        theme.success
    };
    div()
        .id("notice-bar")
        .w_full()
        .px_3()
        .py_2()
        .rounded(px(8.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(Icon::new(icon).size(px(14.)).text_color(icon_color))
        .child(
            div()
                .flex_1()
                .text_size(px(12.))
                .text_color(fg)
                .child(SharedString::from(text)),
        )
}
