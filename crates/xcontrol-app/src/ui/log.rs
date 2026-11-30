//! 日志页渲染：tracing Layer 桥接的环形缓冲（[`LogBuffer`]）滚动显示。
//!
//! - 顶部集成级别筛选胶囊（全部 / 警告+ / 仅错误）、行数徽章、打开日志目录与清空日志按钮；
//! - 主体为深浅自适应圆角控制台卡片，按日志级别语义着色（ERROR 红 / WARN 黄 / DEBUG 灰）；
//! - 保留自动跟随底部语义：位于底部时跟随新日志，上滚查看历史时不打断。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme, IconName, ThemeColor, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{Context, Hsla, ScrollHandle, SharedString, TestSupportExt as _, div, px};

use super::{ConfirmRequest, SettingsView, about, kit};

/// 日志页级别筛选选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LogFilter {
    /// 显示全部日志行。
    #[default]
    All,
    /// 仅显示 WARN 及以上。
    WarnPlus,
    /// 仅显示 ERROR。
    ErrorOnly,
}

impl LogFilter {
    /// 单行是否匹配当前筛选条件。
    #[must_use]
    pub(crate) fn matches(self, line: &str) -> bool {
        match self {
            Self::All => true,
            Self::WarnPlus => line.contains(" WARN ") || line.contains(" ERROR "),
            Self::ErrorOnly => line.contains(" ERROR "),
        }
    }
}

/// 按行内日志级别挑选语义前景色。
fn line_color(line: &str, theme: &ThemeColor) -> Hsla {
    if line.contains(" ERROR ") {
        theme.danger
    } else if line.contains(" WARN ") {
        theme.warning
    } else if line.contains(" DEBUG ") || line.contains(" TRACE ") {
        theme.muted_foreground
    } else {
        theme.foreground
    }
}

/// 「用户已在底部」判定（1px 容差吸收浮点取整；未溢出 max_offset = 0 时恒真）。
fn is_at_bottom(scroll: &ScrollHandle) -> bool {
    scroll.offset().y <= -scroll.max_offset().y + px(1.0)
}

/// 渲染日志页（带工具栏 + 级别筛选 + 终端风格滚动容器）。
pub(super) fn render(view: &mut SettingsView, cx: &mut Context<SettingsView>) -> gpui_kit::Div {
    let theme = cx.theme().clone();
    let filter = view.log_filter;
    let filtered: Vec<&str> = view
        .log_lines
        .iter()
        .map(String::as_str)
        .filter(|line| filter.matches(line))
        .collect();
    let count = filtered.len();
    let logs_dir = view
        .data_dir
        .as_ref()
        .map(|dir| xcontrol_config::logs_dir(dir));

    let filter_bar = h_flex()
        .gap_1()
        .p(px(2.))
        .rounded(px(8.))
        .bg(theme.secondary)
        .child(filter_button(
            "log-filter-all",
            xcontrol_i18n::tr("log.filter_all"),
            LogFilter::All,
            filter,
            cx,
        ))
        .child(filter_button(
            "log-filter-warn",
            xcontrol_i18n::tr("log.filter_warn"),
            LogFilter::WarnPlus,
            filter,
            cx,
        ))
        .child(filter_button(
            "log-filter-error",
            xcontrol_i18n::tr("log.filter_error"),
            LogFilter::ErrorOnly,
            filter,
            cx,
        ));

    let mut toolbar_right = h_flex().gap_2().items_center().child(kit::badge(
        xcontrol_i18n::trf("log.lines_count", &[("n", &count.to_string())]),
        theme.secondary,
        theme.muted_foreground,
    ));
    if let Some(dir) = logs_dir.clone() {
        toolbar_right = toolbar_right
            .child(
                Button::new("log-open-dir")
                    .compact()
                    .icon(IconName::FolderOpen)
                    .label(xcontrol_i18n::tr("about.open_logs"))
                    .on_click(move |_ev, _window, _cx| about::reveal_logs_dir(&dir)),
            )
            .child(
                Button::new("log-clear-btn")
                    .compact()
                    .danger()
                    .icon(IconName::Delete)
                    .label(xcontrol_i18n::tr("about.clear_logs"))
                    .on_click(cx.listener(|view: &mut SettingsView, _ev, _window, cx| {
                        tracing::debug!(target: "app::ui", "clear logs requested from log page");
                        view.confirm = Some(ConfirmRequest::ClearLogs);
                        cx.notify();
                    })),
            );
    }

    let toolbar = h_flex()
        .w_full()
        .items_center()
        .justify_between()
        .gap_2()
        .child(filter_bar)
        .child(toolbar_right);

    let scroller = render_log_scroller(&filtered, &view.log_scroll, &theme);

    v_flex()
        .flex_1()
        .min_h(px(0.))
        .gap_3()
        .child(kit::page_header(
            xcontrol_i18n::tr("page.log"),
            xcontrol_i18n::tr("log.subtitle"),
            &theme,
        ))
        .child(toolbar)
        .child(scroller)
}

/// 级别筛选分段按钮。
fn filter_button(
    id: &'static str,
    label: &'static str,
    target: LogFilter,
    current: LogFilter,
    cx: &mut Context<SettingsView>,
) -> Button {
    let btn = Button::new(id).compact().label(label).on_click(cx.listener(
        move |view: &mut SettingsView, _ev, _window, cx| {
            view.log_filter = target;
            cx.notify();
        },
    ));
    if target == current {
        btn.primary()
    } else {
        btn.ghost()
    }
}

/// 日志终端卡片滚动容器（纯函数，单测与生产共用）。
fn render_log_scroller(
    lines: &[&str],
    scroll: &ScrollHandle,
    theme: &ThemeColor,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let follow = is_at_bottom(scroll);
    let mut column = div().flex().flex_col().gap(px(2.)).p_3();
    if lines.is_empty() {
        column = column.child(
            div()
                .child(xcontrol_i18n::tr("log.empty"))
                .text_size(px(12.))
                .text_color(theme.muted_foreground),
        );
    } else {
        for &line in lines {
            column = column.child(
                div()
                    .child(SharedString::from(line.to_owned()))
                    .text_size(px(11.5))
                    .text_color(line_color(line, theme)),
            );
        }
    }
    let content = div()
        .id("log-content")
        .flex_none()
        .h_auto()
        .min_h_full()
        .flex()
        .flex_col()
        .child(column);
    let area = div()
        .id("log-scroll-area")
        .test_support()
        .size_full()
        .flex()
        .flex_col()
        .track_scroll(scroll)
        .overflow_y_scroll()
        .child(content);
    let scroller = div()
        .id("log-scroll")
        .flex_1()
        .min_h(px(0.))
        .rounded(px(10.))
        .bg(theme.group_box)
        .border_1()
        .border_color(theme.border.opacity(0.75))
        .overflow_hidden()
        .relative()
        .flex()
        .flex_col()
        .child(area)
        .vertical_scrollbar(scroll);
    if follow {
        scroll.scroll_to_bottom();
    }
    scroller
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全量渲染（无截尾，构造路径无 panic）。
    #[test]
    fn renders_all_lines_without_tail_cap() {
        let owned: Vec<String> = (0..600).map(|i| format!("line-{i}")).collect();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        let scroll = ScrollHandle::new();
        let theme = ThemeColor::default();
        let _ = render_log_scroller(&refs, &scroll, &theme);
    }

    /// 空日志构造路径安全。
    #[test]
    fn empty_log_is_safe() {
        let scroll = ScrollHandle::new();
        let theme = ThemeColor::default();
        let _ = render_log_scroller(&[], &scroll, &theme);
    }

    /// 「在底部」判定：未渲染句柄（offset = max = 0）视为在底部——首帧跟随。
    #[test]
    fn fresh_handle_counts_as_at_bottom() {
        let scroll = ScrollHandle::new();
        assert!(is_at_bottom(&scroll), "初始态视为在底部（跟随新日志）");
    }

    /// 级别筛选匹配验证。
    #[test]
    fn filter_matches_levels() {
        assert!(LogFilter::All.matches("12:00:00 INFO [app] started"));
        assert!(!LogFilter::WarnPlus.matches("12:00:00 INFO [app] started"));
        assert!(LogFilter::WarnPlus.matches("12:00:00 WARN [app] retrying"));
        assert!(LogFilter::WarnPlus.matches("12:00:00 ERROR [app] failed"));
        assert!(!LogFilter::ErrorOnly.matches("12:00:00 WARN [app] retrying"));
        assert!(LogFilter::ErrorOnly.matches("12:00:00 ERROR [app] failed"));
    }
}
