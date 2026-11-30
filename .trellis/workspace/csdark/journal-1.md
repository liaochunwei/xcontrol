# Journal 1 — csdark

<!-- 按 session 追加；格式：日期 · 任务 · 结果 · 经验 -->

## 2026-11-24 / 11-25 · 任务 11-24-edge-switch-latency-hotkey-return（热键切入后边缘回切失效与快速过边停滞）

**结果**：分支 `fix/edge-switch-latency-hotkey-return`，5 个工作提交（core / input / app / 授权引导 / 图标+docs），用户实测确认全部问题解决。两端部署：主控 `/Applications/XControl.app`（19:18 构建），工作机 rsync 20 文件 + 远端 wayland 构建。

**修了什么**（7 个成因 + 2 轮手感迭代，全部有单测）：
- 热键切入后回切边取反（core `SwitchAck` 分支）→ 进入边；免疫窗按条数 → 按时间 800ms
- uinput `release_all` 复位虚拟位置 → 保留；保持原位切入后位置模型校准（`InputSink::resync_cursor` 新钩子，三处透传）
- 两处 50ms 轮询 → 10ms；受控期主控边缘命中一律忽略 + 控制关系变化后 150ms 防抖（两者必须成组改——节拍与锚定回拉近同相位）
- 热键回主控落点屏 0 → 切入锚点（`pending_release_warp` 重关联后重放）
- 角落排除约 1 点见方 → 5% 角落区（`layout::in_corner_band` 单一出处）
- 回切行程补偿（三段丢失位移）+ 2ms 微步匀速高频回放（专用线程；两轮迭代：一次性补偿=瞬移、10ms×6 大步仍不顺滑，都被用户实测推翻）
- 未授权辅助功能：启动弹系统引导 + 每秒探测授权自动恢复（`--headless` 只告警）；`.app` 应用图标补齐

**经验教训**（已回写 `.trellis/spec`，要点摘录）：
1. **对称语义改判必须全路径排查**：11-22 回切边语义改判只改了边缘路径，热键路径漏改——新增接管路径时必须带状态机用例（范本 `switch_takeover_return_edge_faces_host`）。
2. **周期性动作是耦合参数**：改轮询节拍前先找同频的其他周期动作（锚定回拉、防抖窗），一起评估。
3. **手感问题两轮实测才收敛**：想象中的"平滑"（6 大步 ease-out）被实测推翻，专用线程 2ms 微步匀速才对。光标手感参数集中在 `RETURN_REPLAY_*`。
4. **ad-hoc 签名的授权按签名匹配**：重新打包即失效，docs/10"按路径记忆"的说法已更正。
5. **未验证假设要显式记录**：`research/root-cause-analysis.md` §3 的 H1–H3 全程未被触碰；`spawn_cursor_replay` 的 `CaptureSource` 克隆设想因 Receiver 不可克隆而放弃，改为进程级 warp 自由函数。

**遗留**（建议后续任务）：
- 两端共用写死的 `DEMO_INSTANCE_UUID`（工作机布局告警的根因；macOS 工作机会因"未知 ScreenId"落点失败）
- CI 补 `xcontrol-app` macos feature 编译面（本次 G2–G4 接线 CI 不编译）
- 迟到的 `MouseMoveAbs` 回报在控制关系终结后被当绝对坐标注入（多屏主控有风险）
- 稳定签名身份（Developer ID）以止住每次重打包的重新授权
- 三个会注入真实输入的 macOS 默认测试未跑（用户空闲时补跑）

## 2026-11-26 · 任务 11-26-file-transfer-spec（FR-7.3 规范先行：跨设备文件复制粘贴）

**结果**：分支 `feat/file-transfer-spec`，5 个提交（ADR / 需求入册 / 协议 / 剪贴板+平台+安全 / trellis）。FR-7.3 立项——复制端仅同步文件元数据清单，接收端在用户粘贴时才经文件通道拉流物化。父任务 11-26-file-transfer + 4 个实装切片子任务已建（planning，待启动）。

**写了什么**：
- ADR-0004：独立第三条 TCP（文件通道，与剪贴板通道同构隔离）+ 统一 stage-then-mount 物化；否决"复用剪贴板 TCP"与"控制连接复用"（11-21 队头阻塞实测教训）；OS 原生惰性粘贴（file promise / FILEDESCRIPTOR）列 P2 增强
- docs/00：FR-7.3 入 §4.7；§6.3 非目标改有界表述；FR-4.6 备注为 FR-7.3 的降级形态
- docs/02 §4.6：XCP minor 1.1→1.2，kind 0x58–0x60 九个（FileExpand 随 1.2 一并钉死 wire，避免目录切片"只增"二次协商）；防护规则——条目索引寻址红线（任何帧不带路径）、分块空闲超时（固定 10s 不可用）、FileError 条目级可重试、2GiB 上限独立于剪贴板 16MiB
- docs/04 §8：pending 槽、代次失效（最后复制者赢）、指纹规范形 = (name,size) 序列 blake3（不含 mtime/绝对路径——物化必变两者）、§8.5 与 §3 推送决策辨析（拉模式否决针对剪贴板字节，不冲突但必须明说）
- docs/05：Caps bit4 `CAP_FILETRANSFER`、§0.2 四平台读写矩阵（全标注未实装）、§8 三条实机复核项（mac 文件贴文本应用行为 / NSFilePromiseReceiver 粘贴路径 / CF_HDROP 长路径 Unicode）
- docs/07 §9：索引寻址最高红线、磁盘耗尽预检+阈值确认、"粘贴即授权"同意模型（元数据到达 ≠ 内容出站）
- 规则卡 rust-core/protocol-rules.md：kind 分配约定补文件域 + 文件域红线条目

**经验教训**：
1. 大段插入文档用章节标题做锚点会把标题吞掉（§4.6 插入时吞了 §5 标题）——插入后必须回读前后结构确认。
2. 新设计触碰既有否决决策时，写专门的"辨析"小节（docs/04 §8.5），否则规范自相矛盾会被后续实现当成借口。
3. 规范先行让实装切片的 prd 可以直接引用条文章节号，切片任务 Planning 成本大幅下降（a–d 的 prd 已带引用）。

**遗留/后续**：切片 a–d 待启动（子任务已挂上下文种子）；分支未合 main（待评审/PR）；golden fixtures 与 fuzz 随切片 a 实装补。

## 2026-11-26 · 任务 11-26-file-ref-announce（FR-7.3 切片 a：文件引用元数据面）

**结果**：分支 `feat/file-transfer-spec`（未合 main，按用户指示验证后再合）。proto + core 两批提交全绿：文件域九消息（kind 0x58–0x60、fixtures 26→35、PROTO_MINOR 1→2、Caps bit4）+ `file_ref` 模块（清单构建/pending 槽/代次失效/回环指纹）+ mock 文件引用槽 + 三层测试（proto 内嵌 11 组 / file_flow 集成 3 条 / 既有套件回归）。质量门：clippy -D warnings 零警告、fmt 干净、workspace 32 套件全绿、check-deps PASS。

**关键设计落地**：
- 回环指纹 = (name, size) 有序序列 blake3 截断，len 前缀帧式布局防拼接碰撞；不含 mtime/绝对路径（docs/04 §8.3）——mtime/kind/children 不参与有单测钉死
- pending 单槽代次失效：同源同 seq 重放 Duplicate、低 seq 过期拒绝、跨来源覆盖（最后复制者赢）、invalidate 由调用方显式触发（模块不嗅探剪贴板）
- origin 去重（防线 2）在本模块首次真实落地（剪贴板域的同名机制一直是占位）

**经验教训**（已回写规则卡/CHANGELOG）：
1. **物理上限先行自查**：初稿"条目 ≤4096、清单 ≤1MiB"与帧层 64KiB 物理上限矛盾（65472B 教训同源）——实装前自查修正为 512 条/256B/单帧承载，写进 docs/02 修订注记。
2. **特性门控不得用实现级版本常量**：session.rs Layout 门控错用 PROTO_MINOR，minor 提到 1.2 会误停 1.1 对端布局下发——新增 LAYOUT_MIN_MINOR 常量分离两个概念；net 层测试同步改锚 PROTO_MINOR 消除 minor 硬编码涟漪。
3. **kind 占用会污染"未知 kind"探针**：0x60 被文件域占用后，stream/scenarios/session 三处用它当未知探针的测试全部失真——探针统一改 0x61（文件域后第一空档）。
4. 大段插入文档用标题作锚点会吞标题（§4.6 插入吞了 §5 标题，立即发现修复）——插入后必须回读前后结构。

**遗留/后续**：切片 b（文件 TCP 通道 + FileBind 绑定 + 拉流 + 真实平台检测 + app 泵接线 + 托盘提示）承接；会话 minor ≥ 2 发送门控随发送路径落地。

## 2026-11-26 · 任务 11-26-file-channel-pull（FR-7.3 切片 b：通道拉流三阶段推进）

**结果**：分支 `feat/file-transfer-spec` 三批提交（3fa018c b-core / 2679dd3 b-net / 8988359 b-app+b-平台）。文件拉流全链路打通：本机检测 → 元数据通告 → pending 槽 → 拉取 → 真实分块发送 → 暂存落盘 → blake3 校验 → **挂板系统剪贴板**（mac 真机实测）。质量门：clippy 双 feature 配置零警告、fmt 干净、workspace 无 feature + macos feature 测试全绿、check-deps PASS、mac 剪贴板自往返冒烟 PASS。

**关键设计落地**：
1. **FileTx 哈希下沉**：源端 blake3 边流边算放 core FileTx（on_chunk_sent 喂入）——app 层零 blake3 依赖（分层红线；最初设计让 app 持 Hasher，实装时发现会把 blake3 拉进 app 依赖树，下沉即解）。
2. **FileHub 进程级单例**（OnceLock，同 clip shared_echo 先例）：pending/清单/挂板防线跨重连存活；挂板回环防线 = 指纹 + 2s 窗口（docs/04 §8.3 同板多域语义的 app 层等价）。
3. **NSURL 绑定路径全部源码核实**（objc2-app-kit 0.3.2 nspasteboard.rs）：writeObjects 安全绑定 + NSURL 的 NSPasteboardWriting/Reading unsafe impl 声明——写路径零 unsafe，读路径一处 unsafe 绑定带 SAFETY。pasteboardTypes 未进绑定 → 检测面改按类过滤一步到位。

**经验教训**：
1. **绑定可用性先查本地 registry 源码再写代码**（~/.cargo/registry/src/...）：本次 5 个关键 selector（writeObjects/readObjectsForClasses/fileURLWithPath_isDirectory/path/NSPasteboardTypeFileURL）全部先 grep 核实签名再落笔，一次编译通过率高很多。
2. **python 补丁脚本锚点必须以当前文件实况为准**：三次 AssertionError 全是"锚点写了记忆中的版本而非 fmt 后实况"——先 grep 再 assert。
3. **大文件补丁用脚本文件而非 heredoc**：嵌套三引号在 heredoc 里炸过一次。
4. **集成测试要先消化协议的正常面**：host 泵会推自身 outbound announce——测试收帧循环不能假设第一帧就是目标帧。
5. **挂板/检测面按平台 cfg 门控 + 断言分叉**：无 feature workspace 测试（CI Linux 面）与 macos feature 测试都全绿的关键。

**遗留/后续**（切片 b 收尾 + c）：
- 托盘「传输文件到本机」动作（pull 触发面 UI；menu 顺序 golden + docs/06 §5.2 先行）+ i18n 文案
- 剩余平台（win CF_HDROP / x11 uri-list / wayland mime）检测与挂板——docs/05 §0.2 pending 实机复核
- 切片 c 透明粘贴（注入路径拦截物化）
- PendingSlot 过期 Clock（切片 d）；断点续传 offset 评估（切片 d）

## 2026-11-26 · 任务 11-26-file-channel-pull 收口（切片 b 完成 + 托盘触发面）

**结果**：切片 b 全部三阶段（b-core/b-net/b-app+b-平台）+ 托盘触发面完成归档。mac 上文件跨设备复制管线真机可走通：复制 → 对端通告 → 托盘「接收文件：N 项 / X MB」→ 点击 → 暂存落盘 + blake3 校验 + **挂板系统剪贴板** → Cmd+V。双机实测（mac↔win/linux）移交人工——win/linux 平台面按 docs/05 §0.2 pending。

**本轮要点**（托盘面）：
- docs/06 §5.2 菜单先行（红线）；menu 顺序 golden 扩展（有货 12 项/无货 11 项，既有 golden 不变）
- 投影直读 hub（tray_rt 200ms 刷新即反映）——避免了 AppState 桥接任务的第三处 spawn 点
- hub 拉取队列 + 泵「接收端空闲」门控：多文件顺序拉流、全条目完成统一挂板（对齐 Finder 多选语义）
- i18n trf 占位符键 zh/en 同表（parity 测试同约束）

**流程教训**（本轮反复踩的坑）：
1. **结构体加字段后所有构造点都要补**：TraySnapshot/TrayState 加 incoming_files，散布在 project/menu/tray 三处测试构造器 + loopback match 臂——clippy -D warnings 逐个揪出；先 grep 构造点清单再动手更省轮次。
2. **python 补丁断言失败的两种根因**：锚点写了记忆版而非 fmt 后实况；插入位置吞掉相邻结构体的 derive 行——插入后必须回读前后 20 行。
3. **tick 内返回类型陷阱**：select 臂返回 ()，深层违规不能 `return true`——用局部 violated 标志 + tick 收尾统一 break。

**功能剩余面**（后续任务）：切片 c 透明粘贴（注入拦截物化）；win/linux 平台面（实机复核）；切片 d 目录/进度/断点。

## 2026-11-26 · 任务 11-26-paste-materialize（FR-7.3 切片 c：透明文件粘贴）

**结果**：提交 3245e7c，切片 c 完成。「像本地一样」达成：受控机上直接 Cmd+V/Ctrl+V → 注入管线最内层 sink 包装器拦截粘贴组合（pending 槽有货时）→ 挂起组合键 + 触发拉流（复用切片 b 管线）→ 挂板成功后自动回注挂起键 → 目标应用粘到物化后的本地文件。零系统级 hook；文本粘贴路径零改动。

**关键设计落地**：
1. **拦截点 = 注入管线最内层 sink 包装器**（HotkeyFilterSink → MappingSink → PasteInterceptSink → 平台 sink）——KVM 注入路径天然钩子；修饰键自跟踪复用 core ModifierTracker（wire Key 无 mods，手写 match 是重复造轮子——mods.rs 早有 apply_key）。
2. **单飞 + 一次性消费**：共享 AtomicBool（物化中不重复触发）；挂板后 consume_pending（托盘条目消失、随后粘贴行为与无文件槽一致——回归保护内建）。
3. **async/sync 边界**：sink.inject 是同步热路径，物化是异步长任务——桥接面 = 两条 unbounded 通道（job → worker；outcome → 回注），worker 只轮询 hub 挂板指纹，回注在会话循环线程执行（sink 所有权约束）。

**流程教训**：
1. paste_intercept 首版又混入草稿垃圾（占位 SystemClock/thread_local/假事件）——写完立即自检"这段是设计还是草稿"，一次重写比事后修干净。
2. 结构体加字段（TrayState.incoming_files）的构造点散布三个文件——下次加字段先 grep 全部构造点清单。
3. 原子序 store 不能 AcqRel（编译器直接拦）——Release/Acquire 配对够用。

**遗留**：AC5 双机实测移交人工（A 复制 → 控制着 B 直接 Cmd+V）；切片 d（目录 FileExpand 接线/进度 UI/断点评估/配置面）；win/linux 平台面（docs/05 §0.2 pending）。

## 2026-11-27 · 任务 11-26-file-transfer-polish（FR-7.3 切片 d：收尾打磨）

**结果**：提交 dbd8416。部分成功策略（PullSession 记账，条目失败不废弃整单——已成功条目照常挂板，全失败保留 pending 供重试）；托盘「取消文件传输」（FileCancel 双端收尾：源端服务流停止 + 本地已成功条目挂板）；config `[file_transfer]`（enabled/max_bytes/confirm_threshold——发布门控、Quota 退回、二次点击确认）；断点续传评估入档（v1 选重传，offset 面保留）。

**经验**：
1. 结构体加字段的构造点清单纪律再次生效（TraySnapshot/TrayState/Config 三处测试构造器 + loopback 臂——grep 先行省一半轮次）。
2. 共享状态重构（record_progress/finalize_session）把散在 record_rx_action 两臂的记账收敛进 hub 单一出处——部分成功语义只改一处。
3. python 补丁断言失败=整个脚本不落盘（原子性反而是保护）——失败后先核对文件实况再重跑，不盲改锚点。

**功能总账（FR-7.3）**：单文件跨设备复制粘贴全链路完成（mac 实测）；剩余 = 目录（FileExpand 接线）、字节级进度、设置页可视化、win/linux 平台面、双机实测。

## 2026-11-27 · 任务 11-27-file-dirs（FR-7.3 目录复制：FileExpand 接线）

**结果**：提交 aa982e0。US-FT-4 收口——复制目录 = 整树落地。真 TCP + Noise + 真实目录树（顶层目录 + 子目录文件）端到端测试 PASS：Dir 拉取 → Expand 展开 → 子条目续拉 → 树形暂存逐字节 → 挂板/暂存分叉断言。

**关键设计落地**：
1. **事件驱动收敛判定替代计数完成**：Expand 追加条目后固定 total 失效（计数完成会提前挂板）——改为「队列/请求/接收/服务/Expand 等待全空」的 tick 收敛判定；record_progress 的 bool 完成面废弃（进度计数保留）。
2. **两张按下标对齐的表**（child_paths/rel_paths）：append 前按 base 补 None/占位——下标错位是本轮唯一真实 bug（两次同型：先 child_paths 后 rel_paths）。
3. **枚举有界面**：深度 4/单批 512/非 UTF-8 名与不可读条目 fail-soft 跳过；目录 size=0（不参与拉流判定，目录经 Expand 无字节流）。
4. **镜像树测试的编号纪律**：Expand base = 当前下标空间上界（不是随意值）——测试里 expand_for(parent, base) 的 (2,3) vs (2,4) 错位导致连环失败。

**遗留**（真实环境依赖，代码面已尽）：win/linux 平台面（docs/05 §0.2 pending 实机）；双机实测（用户冒烟后合 main）。

## 2026-11-27 · 追加：wayland 文件引用面（24b8b03）

**结果**：platform/wayland.rs write/read_file_urls（text/uri-list mime 直通——与 PNG 已实测路径同构，url crate percent-encoding；xtask 白名单过审）；app 检测/挂板 cfg 门控 macos → macos+wayland。linux target 编译级验证 PASS；行为实测待 Wayland 实机。

**经验**：跨平台编译检查的真实边界——clipboard crate 可 --target linux check（纯 Rust 树），app 层 wayland feature 会拉 gpui/zbus/wayland-backend（build script 需系统 wayland 库）——app 级 linux 编译验证只能靠 Linux CI/实机。cfg 门控的语义分层（平台绑定层可 check、组合层靠 CI）是分工关键。

## 2026-11-27 · 双机真实冒烟：三根因连环修复，全链路首次真实闭合

**结果**：分支 df225b7（已推 origin）。Mac↔Linux(KDE Wayland) 双机真实环境，单文件跨设备复制粘贴全链路打通：Finder 复制 → 检测 → 通告 → 对端入槽 → 透明粘贴拦截 → PullReq → 源端服务流 → Chunk 传输 → 挂板——全程同秒完成，日志链完整。

**三根因**（bisect 定位，用户观察『我只复制了文件，为什么有图片传输』直接命中 #2）：
1. 同线程重入死锁（std Mutex 二次 lock）——入槽 Quota 检查 + 收敛判定
2. 文件预览图误判——Finder 文件复制带 icns/tiff/PNGf 预览图，clip 泵图片优先路径误判为图片同步（166KB 假图片）
3. 源端开账缺失——begin_entry 只在接收端误调，源端 can_send() 恒 false，Chunk 零发出

**方法教训**（本轮最值钱的）：
1. **跨端时序问题单机测试全绿不可信**——三个根因全部只在双机真实环境暴露。bisect 链（五轮，逐面摘除）+ 端到端 info 打点（Chunk/End 两端进出）是定位手段；实测打点要进日志级别（debug 级在 host 默认 info 下不可见，本轮为此空转一轮）。
2. **环境坑链**：ssh 断开杀测试进程（→ systemd-run 托管）；多实例残留占端口/板状态（→ pkill 全清）；用户复制时处于受控切换边缘（Cmd+C 被转发到 Linux，板未更新——先查"动作是否真的发生"再查代码）。
3. **用户观察即根因线索**：『为什么有图片传输』一句直接命中误判根因；『像死了一样』指向死锁。信任用户的表面现象描述。

**运维沉淀**：工作机跑法 = `systemd-run --user --unit=<名> ./target/release/xcontrol-app --client <ip>:4243 --code <码> --name <名>`（env 前缀 WAYLAND_DISPLAY/XDG_RUNTIME_DIR；ssh 断开安全）；日志 `journalctl --user -u <名> -f`。

**待办**：用户验收（反向/目录/取消三条路径）→ 合 main；win/x11 平台面（实机时另立）。

## 2026-11-28 FR-7.3 收尾三件套（PR #2/#3，用户实测收口）

**用户实测通过后合入 main（流程：PR + CI 绿 + 用户确认，不再直推）**：PR #2（wayland tests CI 第三轮修复）CI 四项全绿合并；PR #3（进度条 + 最后复制赢）同样全绿合并。

**根因级发现——origin_seq 常量**：发布侧 `LOCAL_ORIGIN_SEQ` 恒 1 → 接收端 `(origin_id, origin_seq)` 去重把同机第二次起的复制判 Duplicate **静默丢弃**——"复制多次待接收应是最后一次"从未生效且无任何报错。修复 = seq 进程内单调递增；单测对拍接收端 Applied 语义。教训已回写 protocol-rules.md（去重键的一半不能是常量）+ docs/04 §8.2 发送侧契约。

**进度条**：PullSession 字节记账（WriteChunk 累加）→ TraySnapshot.TransferProgressInfo → 菜单不可点进度行（接收中 N%（已收/总量））；50MB 真机实测进度可见、完成清菜单（consume_pending 此前已合）。

**流程教训**：本地 stable fmt 与 CI nightly fmt 口径差（rustfmt.toml 不稳定选项 imports_granularity/group_imports）——本地验证须 `cargo +nightly fmt`，本轮为此空转一轮 CI。

**遗留（另立任务）**：macos feature 下 file_channel_isolation 挂板路径卡死（NSPasteboard 测试上下文疑似主线程派发；基线同样复现、无 macos feature 3/3 过、CI ubuntu/windows 不受影响）；win/x11 平台面待实机。

## 2026-11-28（晚）挂板自死锁根除 + 集成测试双杀（PR #5）

**遗留问题清剿**：macos 集成测试卡死（挂板路径）——`sample` 全线程采样直接定位 `write_file_urls` 持 `pasteboard_gate` 后调 `ns_change_count` 二次拿锁自死锁。**这是真机级 bug**：Mac 作为接收方挂板必死（Linux→Mac 方向在跑构建一直是坏的），潜伏两天只因测试都 Mac 当发送方。修复 = `ns_change_count_locked` 变体；gate 持有点全审计。

死锁解除后集成测试暴露并行污染两连：①测试泵检测器读宿主机真实剪贴板（chrome_crashpad_handler 被卷进暂存树——暂存树残留文件就是证据）；②directory 测试退出条件用 mounted_fp（跨会话保留）被前序测试残留误触发。修：hub `file_detector_disabled` 开关 + tid 域 verified 退出条件。结果：macos 集成测试卡死→并行 4 连全绿（2s 级）。

**方法教训**：集成测试"卡死 vs 失败"是两类问题，卡死先采样别猜；失败先看暂存残留（chrome 文件 = 真实剪贴板污染的直接物证）。TMPDIR 排查用 `python3 -c tempfile.gettempdir()`——macOS 是 /var/folders 不是 /tmp（空目录假象浪费一轮）。

**遗留**：win/x11 平台面——Windows 无实机做不了；X11 需工作机切 Xorg 会话评估（KDE 支持）。DMG 已重打（19:03，含修复）。

## 2026-11-29 部署排障：旧 deb 抢占 mDNS 压低协商版本（用户报"托盘无菜单"）

用户装 DMG 后复制文件无托盘菜单——排查：Mac 安装版正常监听 + 活跃连接，但协商 **minor=1**（文件域门控全关）。对端 192.168.1.62 = 工作机 wlan0，跑的是 **11-25 旧 deb**（/usr/bin/xcontrol-app，systemd 用户服务）。用户确认不用 deb → 打新 AppImage + 直接跑 target/release 同源二进制（systemd-run --user 托管）。端到端验证：minor=2、文件通道就绪、announce→pending 全链路 ✓。

**踩坑三个**：①AppImage runtime 下载抖动 → 本机 curl + `--runtime-file` 打包；②systemd-run `--setenv` 不传则无 Wayland 环境静默退场；③AppImageLauncher binfmt 拦截无头启动卡死（unit active 无进程）。修复要点：`pkill -x` 清旧实例 + reset-failed 清卡死单元。教训已回写 platform-code.md #5/#6。

## 2026-11-30 全仓审计清剿 + 现代设置界面 + 接收文件快捷键 + 日志英文降噪

**结果**：分支 `feat/11-30-audit-fixes-ui-hotkey-logs`，任务 `11-30-audit-fixes-ui-hotkey-logs`（已完成并归档；macOS 本地 `nightly fmt` / `xtask check-deps` / 全特性 `clippy -D warnings` / 全量单测与 15 项 GPUI UI 测试全绿，Linux Wayland 真机修复 `WaylandWatcher` `Mutex<Receiver>` 的 `Sync` 约束并重新打包实测通过）。

1. **真机剪贴板根因与全仓审计修复**：
   - 定位并修复 macOS 主端复制文本/图片对 Linux Wayland 工作机无反应的真机 bug：`xcontrol-clipboard/src/platform/macos.rs` 的 `read_file_urls` 对非文件 URL 返回了 `Ok(Some(vec![]))`，导致 `clip_rt` 误判“剪贴板由文件域接管”而跳过全部文本/图片同步；补齐 `autoreleasepool`、`ConcealedType` 隐私过滤、`pasteboard_gate()` 全覆盖与 PNG 炸弹上限。
   - 修复协议/核心/文件通道 5 处目录传输缺陷与 `FileRefRx::invalidate` 去重清空；加固 `xcontrol-net` 零额外分配加解密、取消安全收发、单字节滑窗重同步、并发握手上限与无锁异步 Argon2id；加固配置校验、常量时间安全码与原子落盘、全平台注入器 `Drop` 释键及 MSI/AppImage/DMG 打包脚本与 CI；将 `session.rs`、`session_rt.rs`、`wayland.rs` 拆分为清晰子模块目录，并移除 `Message::encode_frame_into` 中间 `Vec` 分配。
2. **设置界面现代化与 `Receive Files` 全局快捷键**：
   - 新增 `ui/kit.rs` 分组卡片/徽章/键帽/状态灯/Toast 原语，升级侧栏（品牌 + 实时状态灯 + Lucide 图标）、内容区垂直滚动、状态英雄卡、剪贴板分段范围与 MB 预设档位、日志页级别筛选与目录/清空工具栏；
   - 新增 `hotkeys.receive_files`（默认 `Ctrl+Alt+V`，向后兼容旧 TOML），向工作机开放热键页与路由，主控受控态自动转发该快捷键至受控工作机触发拉取（单一快捷键始终拉取到当前光标所在端）。
3. **运行时日志全英文与 `INFO` 降噪**：
   - 全仓非测试 `tracing::*` 日志统一为简洁结构化英文（中文运行时日志归零，UI/托盘文案仍保持 `xcontrol-i18n` 双语），非测试 `info!` 由 204 处精简至 58 处（约降噪 72%）。

**教训与规范同步**：已补齐 `docs/{02,03,06,08}` 事实源与 `.trellis/spec/{rust-core/logging-targets,rust-core/architecture-rules,rust-platform/ui-tray,rust-platform/platform-code}.md` 规则卡；后续任何跨模块改造务必先 `task.py create` / `add-context` / `start` 建单再动手写代码。
