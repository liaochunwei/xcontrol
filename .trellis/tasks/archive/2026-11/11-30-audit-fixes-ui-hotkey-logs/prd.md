# 2026-11-30 全仓审计修复 + 现代设置界面 + 接收文件热键 + 英文精简日志

## 背景与目标

1. **全仓 P0–P3 缺陷清剿与真机剪贴板根因修复**：
   - 修复 macOS 主端复制文本/图片对 Linux Wayland 工作机无反应的真机缺陷（`read_file_urls` 对非文件 URL 返回 `Ok(Some(vec![]))` 导致 `clip_rt` 100% 跳过文本/图片轮询）；
   - 修复跨 9 个 crate、协议校验、网络安全与取消安全、文件目录传输、配置/密钥安全存储、平台输入/托盘、打包脚本、CI 与 fuzz 覆盖中的全部审计问题；
   - 优化帧编码与 Noise 加解密热路径，将 `session.rs` / `session_rt.rs` / `wayland.rs` 拆分为职责清晰的子模块目录；
   - 修复 Linux Wayland 下 `WaylandWatcher` 因 `mpsc::Receiver` 非 `Sync` 在 `OnceLock` 中触发的 `E0277` 编译问题（使用 `Mutex<Receiver<ClipChange>>` 保持 `#![forbid(unsafe_code)]` 零 `unsafe`），并在 Linux Wayland 真机重新打包实测通过。
2. **设置界面现代化与交互精简**（FR-6.x / docs/06）：
   - 建立统一主题原语 `ui/kit.rs`（分组卡片、分割线、徽章、键帽胶囊、状态灯、胶囊 Toast）；
   - 升级侧栏品牌/实时状态灯/Lucide 图标、常规页垂直滚动容器、剪贴板分段范围与 MB 预设、日志页内置筛选与维护工具栏、热键页批量保存与恢复默认。
3. **跨端接收文件全局快捷键**（FR-2.5 / FR-7.3 / docs/03 §4.6）：
   - 新增 `hotkeys.receive_files`（默认 `Ctrl+Alt+V`，向后兼容旧配置），工作机端同步开放热键页与路由；
   - 主控受控态按该快捷键自动转发至当前受控工作机触发本地拉取，未受控时拉取至主控。
4. **运行时日志降噪与全英文规范化**（NFR-8 / docs/08 §2）：
   - 全仓库非测试 `tracing::*` 日志统一为简洁结构化英文；
   - 非测试 `tracing::info!` 由 204 处收敛至 58 处（高频探针、日常轮询、UI/托盘点击下沉 `DEBUG`/`TRACE`）。

## 验收标准

- [x] `docs/02-protocol.md`、`docs/03-input.md`、`docs/06-ui.md`、`docs/08-engineering.md` 与 `.trellis/spec/` 规则卡全部同步；
- [x] `cargo +nightly fmt --all -- --check` 通过；
- [x] `cargo run -p xtask -- check-deps` 通过；
- [x] `cargo clippy --workspace --all-targets -- -D warnings` 及 `macos` / `keychain,std-paths` / `macos,gpui` 全特性零警告；
- [x] `cargo test --workspace` 及全部特性测试套件（含 15 项 GPUI UI 集成测试与 `ReceiveFiles` 热键单测）全部通过。
