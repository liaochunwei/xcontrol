//! 关于页（docs/06 §4「关于」）：现代分组卡片呈现版本、协议、许可与日志维护。

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme, IconName, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{Context, FontWeight, SharedString, div, px};

use super::{SettingsView, kit};

/// 渲染关于页。
pub(super) fn render(view: &mut SettingsView, cx: &mut Context<SettingsView>) -> gpui_kit::Div {
    let theme = cx.theme().clone();
    let logs_dir = view
        .data_dir
        .as_ref()
        .map(|dir| xcontrol_config::logs_dir(dir));

    let version_str = xcontrol_i18n::trf(
        "about.version_value",
        &[
            ("v", env!("CARGO_PKG_VERSION")),
            ("major", &xcontrol_proto::PROTO_MAJOR.to_string()),
            ("minor", &xcontrol_proto::PROTO_MINOR.to_string()),
        ],
    );

    // 品牌与版本卡片。
    let info_card = kit::card_list(&theme)
        .child(kit::kv_row(
            xcontrol_i18n::tr("about.version"),
            version_str,
            theme.foreground,
            &theme,
        ))
        .child(kit::divider(&theme))
        .child(
            v_flex()
                .w_full()
                .px_4()
                .py_3()
                .gap_1()
                .child(
                    div()
                        .child(xcontrol_i18n::tr("about.license"))
                        .text_size(px(12.5))
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .child(xcontrol_i18n::tr("about.license_value"))
                        .text_size(px(12.))
                        .text_color(theme.foreground),
                ),
        );

    // 日志维护卡片（保留 `about-reveal-logs` / `about-clear-logs` 稳定 id）。
    let logs_path_str = match &logs_dir {
        Some(dir) => dir.display().to_string(),
        None => xcontrol_i18n::tr("about.no_data_dir").to_owned(),
    };
    let mut maintenance_actions = h_flex().gap_2().pt_1();
    if let Some(dir) = logs_dir {
        maintenance_actions = maintenance_actions
            .child(
                Button::new("about-reveal-logs")
                    .compact()
                    .icon(IconName::FolderOpen)
                    .label(xcontrol_i18n::tr("about.open_logs"))
                    .on_click(move |_ev, _window, _cx| reveal_logs_dir(&dir)),
            )
            .child(
                Button::new("about-clear-logs")
                    .compact()
                    .danger()
                    .icon(IconName::Delete)
                    .label(xcontrol_i18n::tr("about.clear_logs"))
                    .on_click(cx.listener(|view: &mut SettingsView, _ev, _window, cx| {
                        tracing::debug!(target: "app::ui", "clear logs requested from about page");
                        view.confirm = Some(super::ConfirmRequest::ClearLogs);
                        cx.notify();
                    })),
            );
    } else {
        maintenance_actions = maintenance_actions.child(
            div()
                .child(xcontrol_i18n::tr("about.no_logs_dir"))
                .text_size(px(12.))
                .text_color(theme.muted_foreground),
        );
    }

    let maintenance_card = kit::card(&theme)
        .child(
            div()
                .child(xcontrol_i18n::tr("about.logs_hint"))
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground),
        )
        .child(
            div()
                .px_3()
                .py_2()
                .rounded(px(6.))
                .bg(theme.secondary)
                .text_size(px(11.5))
                .text_color(theme.muted_foreground)
                .child(SharedString::from(logs_path_str)),
        )
        .child(
            div()
                .child(xcontrol_i18n::tr("about.clear_logs_hint"))
                .text_size(px(11.5))
                .text_color(theme.muted_foreground),
        )
        .child(maintenance_actions);

    v_flex()
        .gap_4()
        .child(kit::page_header(
            xcontrol_i18n::tr("about.title"),
            xcontrol_i18n::tr("about.subtitle"),
            &theme,
        ))
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("about.section_info"),
                    &theme,
                ))
                .child(info_card),
        )
        .child(
            v_flex()
                .gap_2()
                .child(kit::section_title(
                    xcontrol_i18n::tr("about.section_maintenance"),
                    &theme,
                ))
                .child(maintenance_card),
        )
}

/// 清空日志执行（确认模态出栈路径）：删全部滚动文件（含当日）+ 清页面环形缓冲 + 就地提示。
pub(super) fn clear_logs(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(data_dir) = view.data_dir.clone() else {
        view.notify_text(xcontrol_i18n::tr("about.no_data_dir"), true);
        return;
    };
    let dir = xcontrol_config::logs_dir(&data_dir);
    match crate::logging::clear_log_files(&dir) {
        Ok(removed) => {
            view.logs.clear();
            view.log_lines.clear();
            tracing::info!(target: "app::log", removed, dir = %dir.display(), "log files cleared");
            view.notify_text(
                xcontrol_i18n::trf("notice.logs_cleared", &[("n", &removed.to_string())]),
                false,
            );
        }
        Err(error) => {
            tracing::warn!(target: "app::log", %error, dir = %dir.display(), "failed to clear log files");
            view.notify_text(
                xcontrol_i18n::trf("notice.logs_clear_failed", &[("error", &error.to_string())]),
                true,
            );
        }
    }
    cx.notify();
}

/// 用系统文件管理器打开日志目录（`pub(super)` 供日志页工具栏复用）。
pub(super) fn reveal_logs_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    let command = reveal_command();
    match std::process::Command::new(command).arg(dir).spawn() {
        Ok(_) => tracing::debug!(target: "app::ui", dir = %dir.display(), "opened log directory"),
        Err(error) => tracing::warn!(
            target: "app::ui",
            %error,
            dir = %dir.display(),
            "failed to open log directory"
        ),
    }
}

/// reveal 命令（按平台）。
fn reveal_command() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "open"
    }
    #[cfg(target_os = "windows")]
    {
        "explorer"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "xdg-open"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// reveal 命令非空（平台矩阵各分支产出合法程序名）。
    #[test]
    fn reveal_command_is_nonempty() {
        assert!(!reveal_command().is_empty());
    }
}
