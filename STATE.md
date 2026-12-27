# #347 监听线程持续高 CPU 根因与修复

- 基线 `main 00f1928`，分支 `fancy2110/watcher-cpu-investigate`。改动仅 `watcher.rs`、`scanner.rs`、`folders.rs`、`scan_write.rs`；未推送、开 PR、合并或发布，未改依赖/版本/锁文件，未触碰运行中 PID 89362 或真实 `Application Support/Sift`。
- 根因：真实扫描根为 `/` 的递归 FSEvents 持续收到系统/构建/缓存事件；旧 4096 pending 上限每轮置 stale 并重启全量审计，叠加 `lost_owner` 全表 stat、pending 全量排序和未缓存 `rejected_summary_under` 的 JSON/哈希开销。#332 不是根因（旧逻辑早于 #332），但 JSON 截断放大了摘要热点；无 Sift 自身 DB 回环或 UI 反馈环。
- 修复：达到上限时继续排空并延迟一次审计而非每轮 stale；`LinkOwners` 按父目录索引并批量写入；pending 选择用 64 项有界堆和 Unix 斜杠深度；rejected 摘要按 generation/root 缓存并在集合变化时失效。验收修正：`ScanWrite::finish` 在持有 rejected 锁时替换集合并递增 generation；四处 rejected 变更的 guard 保持到 `fetch_add`；补齐 owner 索引、摘要缓存/scan finish、watcher 延迟审计与最浅路径选择等回归测试。
- 验证：debug 微基准 lost_owner 19.9→4.0 ms、排序 2.0→1.0 ms、摘要 2.6→0.002 ms；release 微基准 3.98→2.15 ms、0.59→0.27 ms、0.60→0.001 ms；4200 目录风暴 `fs://stale` 64→1、revision 65→15；`cargo test --workspace --locked` 534 通过/0 失败/12 ignored，`cargo check --workspace --locked`、`pnpm check`、`git diff --check` 通过。
- 限制：系统级事件仍会唤醒对 `/` 的递归监听，未做真实 Tauri/长时间整盘验收；后续可优化候选 stat 与 pending 遍历。详见 [REPORT.md](REPORT.md)。

---

# #332 内存修复 × #333 整合状态

- 分支 `fancy2110/memory-fix-integrate`，基线 `main 8c37f030`（PR #202 合并后）。提交：`315411a`（#332 `3998ffd`）、`64eded2`（#332 `59e0ac3`）、`601d0fa`（合并适配与共存测试）、`2df8481`（整合记录）。已推送并创建 [PR #203](https://github.com/fancy2110/sift/pull/203)，代码 head `2df8481` 的 `release-readiness`/`build` CI 均通过；未合并/发布，未改依赖/版本/锁文件。
- 冲突仅 `analyze.rs` 与 REPORT/STATE 文档：`cleanup_scope_verified` 合并为 `has_rejected_under` + `review_blocked`；watcher/folders/store 保留 #333 live-change-safety 与 #332 有界 DFS watchdog/rejected 摘要/events 存活探测，新增断言确认 watchdog 变化进入 `overlaps_change` 且 rejected/guard 门禁同时生效。
- 回归：`pnpm check`（0 错 0 警、八语 640 键）、`pnpm build`（主分块 582.79 kB 提示）、11 组 JS（含 rejected-summary）全部通过、`cargo check -p sift --locked` 0 警告、`cargo test --workspace --locked` 527 通过/0 失败/12 忽略、ignored `audit_cold_unchanged_then_same_size_replace`/`cold_browse_cost`/`deep_change_latency` 通过、`git diff --check` 通过；无密钥/构建产物/VERIFY.md 提交。
- 限制：未做原生 WebView/liveness 实机端到端、真实清理或跨平台验收；详见 [REPORT.md](REPORT.md) 顶部与本地 `target/verify332/` 日志。

---

# #333 核对工作树并整合未入主干代码

- 基线 `main 9a4ada30`，分支 `fancy2110/integrate-worktree-code`，最新代码提交 `79e41f4`。已推送并创建 [PR #202](https://github.com/fancy2110/sift/pull/202)，目标 `main`，`release-readiness` 与 `build` 在 `2d3cfef` 均通过；未合并或发布。
- 核对全部 15 个 Orca 工作树：`smart-empty-ui` 的 `28defac` 已拣选为 `2b0191e`，保留 #309/#310/#315 与窗口/性能修复及 28defac 的四页签、智能建议、EnvironmentPanel 与浏览目录占比；删除了 DashboardView/DiskOverview 并清理引用。`ui-redesign-impl` 的 tracked 修改先在本地新分支 `fancy2110/live-change-safety` 保存为 `34ca465`（27 文件 +561/-162，排除 VERIFY*.md），再整合为 `79e41f4`（26 文件 +491/-161），保留 main 安全门禁与 B 的变更跟踪。其余工作树分支的提交已在 main 中或等价，未提交的本地文档/诊断探针保持原样。
- `pnpm check`（0 错 0 警、八语 640 键）、`pnpm build`（主分块 582.51 kB 提示）、10 组 JS 回归、`cargo check -p sift --locked`、`cargo test --workspace --locked`（517 通过、0 失败、12 忽略）、5 项相关 ignored 夹具、`git diff --check` 和密钥/构建产物检查均通过。
- 详细记录、提交映射、冲突处理和限制见 [REPORT.md](REPORT.md)；原始日志在本地 `target/verify333/`。B 已整合完成，无未决事项；未验证原生 WebView、读屏或真实清理。

---

# #316 扫描与 AI 认证统一交付

- [PR #201](https://github.com/fancy2110/sift/pull/201) 在 `fancy2110/scan-correctness-fix` 的 `195dd68` 上追加 `e3db6a1`，整合 #309、#310 和 #315。仅两份交付记录冲突。快速查看保持只读，完整性和清理校验保留，远程 AI 默认关闭，自定义请求头与 Key 隔离。
- 本地前端检查、构建、10 组 JS、两种 Cargo 检查和发布检查通过。Rust 工作区 514 通过、0 失败、12 默认忽略，另跑其中 5 项扫描及监听测试均通过。Vite 主分块体积和关闭默认特性时的未使用代码警告仍在。
- [整合报告](REPORT.md)记录复验结果与限制。[PR 检查页](https://github.com/fancy2110/sift/pull/201/checks)跟踪 release-readiness 和 Windows build。未合并、打标签或发布。下方为各阶段的历史记录。

---

# #315 自定义请求头认证与 Responses API

- 基于 `main f0cafeaf` 在本地 `fancy2110/ai-auth-mode` 实现。设置支持 API Key 和自定义请求头、Chat Completions、Responses 和 Claude Messages。旧配置继续工作。默认离线、启用和同意检查、本地回退及清理护栏保留。
- 自定义模式不读 API Key，按用户配置发送请求头。敏感值仅存本机私有凭据文件（Unix 0600），设置只回显名称与掩码。配置、改动文件和安全验证详见 [报告](REPORT.md) 与 [使用说明](README.md#用自定义请求头连接-responses-网关)。
- `pnpm check`、构建、八语双尺寸浅深色 32 组浏览器测试、八组既有 JS 回归及 Cargo 检查通过。Rust 工作区 498 通过、0 失败、12 默认忽略。Vite 主分块仍超 500 kB，无 remote-ai 构建有未使用代码警告。
- 仅本地模拟验证，未用真实服务或凭据，未做原生及跨平台实机验收。未推送、合并或发布。

---

# #309 和 #310 · 统一 PR

- [PR #201](https://github.com/fancy2110/sift/pull/201) 已从 `fancy2110/scan-correctness-fix` 推送至 GitHub，目标 `main`，基线 `f0cafeaf`。保留 `f9e4237`、`d8da458`、`ca6e58b` 三次实现提交。未合并或发布。
- 独立验收结论为通过可接受。Rust 工作区 502 通过、0 失败、12 默认忽略，P0 三项和八组 JS 回归通过。VERIFY.md 保持本地未跟踪。
- 见[独立验收与风险](REPORT.md)及[当前版本的 release-readiness 和 Windows build](https://github.com/fancy2110/sift/pull/201/checks)。Windows CI 仅编译测试程序，原生权限和实际清理仍需实机验证。下文为各阶段记录。

---

# #310 快速查看 · 本地交付

- 工作树 `fancy2110/scan-correctness-fix`，在 #309 的 `d8da458` 上追加 P1。完整保留 P0，不推送、不开 PR、不发布。未跟踪的 VERIFY.md 不随提交交付。
- 首页整卷扫描为主，另有快速查看和选择文件夹。平台已知位置默认全部未勾选。多根按顺序独立实测，可停止、重选或转到正式整卷扫描。未知不显示为零。全程只读，结果不进入复核或清理。
- 独立原生代、受限目录描述符、NullJournal 和本地纯目录规则。预览不修改正式索引、分析、历史、权限、监听和自动清理数据。前端与后端均检查用途和代。
- Rust 工作区 502 通过、0 失败、12 默认忽略。P0 scan_integrity 三项和五项额外 ignored 大夹具及监听测试通过。前端检查与构建、八组脚本、八语两尺寸浅深色 32 组预览布局均通过。
- [报告](REPORT.md)和[本地证据](target/310/)含命令、截图和边界。未实测系统面板、TCC、跨平台、真实清理与整盘速度。Vite 保留主分块体积提示。

---

# #309 扫描完整性 · 本地交付

- 基线 main `f0cafeaf`，分支 `fancy2110/scan-correctness-fix`。仅本地提交。未推送、开 PR、合并或发布，未修改版本或依赖，未加入快速范围扫描功能。
- 深层整扫进度恢复到 20,000 文件、201 目录、81,920,000 B。第 100 层拒绝时，9,900 文件、40,550,400 B、denied=1，祖先降级并阻止清理。恢复权限整扫后重新精确。
- 删除 128 MiB 后只扫叶，叶为 409,600 B，整树从 253,411,328 B 降到 119,193,600 B，exact 和 verified 同事务撤销。下一次整扫恢复证明。
- 在 `f9e4237` 上加固 Store。子项更新不能通过旧签名或列表恢复父级证明，跨批监听会实际重读部分覆盖的父级。完成扫描时若缺少根记录则按请求根拒绝并撤销祖先证明。根被删除或替换成文件时已验证重开数据库后仍无旧根大小。
- 工作区 Rust 495 通过、0 失败、12 默认忽略，单跑五项扫描与监听测试均通过。Cargo 检查、前端检查与构建、四组 JS 回归通过。Vite 仍提示主分块超过 500 kB。
- [报告](REPORT.md)记录根因、复现步骤及边界。上报深层拒绝时不创建虚构授权卡，需恢复访问后重扫。未实测跨平台、整盘 TCC 或真实清理。原始脚本与日志仅在工作树 target/。

---

# #305 窗口、扫描动效与性能、智能建议空态 · 整合状态

- 基线 main `2ccb8185`，整合分支 `fancy2110/integrate-ui-perf-fixes`，目标 main。按 #298、#300（两次）、#301、#303 顺序引入五个提交。仅交付记录冲突，38 个非文档文件均通过独立补丁重放比对。
- 前端检查与构建、八组 JS 脚本、三种尺寸的八语浅深主题空态、Cargo 检查、Rust 工作区（486 通过、0 失败、12 默认忽略）及单跑的五项扫描和监听测试均通过。七组性能样本无长任务。Vite 主分块仍超 500 kB。
- 详见 [整合报告](REPORT.md)。打包和 CI 结果以 PR 为准。仍需手测原生窗口、真实权限和清理等场景。本次未改版本、发布流程或依赖。

---

以下为各来源分支当时的本地记录。

# #303 智能建议过期空态 · 本地交付状态

- 分支 `fancy2110/smart-empty-ui`，基线 `2ccb8185`。仅本地提交，未推送、开 PR、合并或发布。
- 过期原因、只读说明、重扫和按需显示的权限详情集中在原卡片内。有旧建议时采用紧凑布局。保留原有清理禁用、权限抽屉、重扫清空选择确认及异常回执语义。
- `pnpm check`、`pnpm build` 和六组脚本均通过。Vite 仍提示主分块超过 500 kB。详见[报告](REPORT.md)、[测试退出码](target/ui-303/logs/results.txt)、[改前](target/ui-303/screens/before-zh-light-980.png)和[改后](target/ui-303/screens/after-zh-light-980.png)。截图与日志仅保留在本工作树。
- 已验证合成 IPC 下的八语布局和键盘操作。未验证原生窗口、真实权限、真实清理及读屏体验。

---

# #301 扫描卡顿 · 本地交付

- `fancy2110/scan-perf-2`，基线 `2ccb8185`（1.0.0）。未推送、开 PR、合并或发布。没有改动其他工作树、版本、依赖或扫描协议。
- `start_scan` 已在后台。把轮询订阅的锁等待与相关同步命令移出 Tauri 同步派发路径，前端按需读取、合并列表通知、分步挂载、避免隐藏面板重复更新。启动/停止、扫描代、回执、权限和分析语义保留。
- 真实临时树 130,003 文件和 30,002 目录。最终提交期订阅同步派发 132.715→0.017 ms。同轨回放 Chrome 目录页 busy 907→279 ms、长任务 3→0，WebKit 帧间隔 p95 62→27 ms。扫描结果一致，未证实吞吐加速。
- 规定的前端检查、构建和 6 个脚本均有通过记录。Rust 桌面 check、工作区 486 项及另跑 5 个 ignored 通过。新增实录脚本支持 Chrome / WebKit 与启动、停止预算。额外 Chrome 回放与一次合成 seed 出现偶发超预算，见 [报告](REPORT.md) 的失败详情。未验证完整原生 WKWebView 桥接和整盘实机表现。
- 本地日志、对照构建及 trace 在 `target/301`、`target/scan-trace.json`，不提交。由报告中的命令重新生成。

---

# #300 扫描开关空闲慢转 · 本地交付状态

- Sift 1.0.0 基线 `2ccb8185`，本地分支 `fancy2110/scan-idle-motion`。改动限于 `ScanSwitch.svelte`、`scan-switch.cjs`、`scan-perf.cjs`、`REPORT.md` 和 `STATE.md`。
- 外弧空闲时顺时针 12°/秒，启动扫描用 680 ms 加速到 185°/秒，停止、完成或失败用 760 ms 降回慢转，分析和建议就绪时保持慢转。减弱动态暂停双圈并禁用回弹。
- 已修复 `3b68f92` 首启时内圈偶发冻结。双圈时钟就绪后同步调速，内圈加速至 −40.7°/秒。独立探针 30 次首启、6 次停稳后重启均平滑，浏览器回归另测三次减速中重启。
- `pnpm check`、`pnpm build` 和扫描开关、扫描反馈、清理复核、扫描回归、恢复与性能脚本通过。空闲采样 2562 ms 中主线程忙碌 28 ms，SVG 变换属性写入 0 次。两种窗口尺寸和键盘交互通过。构建保留主分块超过 500 kB 的提示。
- 额外验收探针的空闲回调间隔 P95 在修复前后均为 22 ms，未通过其 20 ms 限值。仓库性能脚本的 7 个场景帧间隔 P95 均为 17 ms。
- [报告](REPORT.md) 列出完整命令、数据和边界。未验证原生 WebView、真实扫描或功耗。仅本地提交，未推送、开 PR、合并或发布。

---

# #298 窗口拖动和初始尺寸 · 本地交付状态

- 基线 main `2ccb8185`（1.0.0），分支 `fancy2110/window-drag-size-fix`。改动仅在本地，未推送、开 PR、合并或发布。
- 已补 main 窗口拖动权限及首页、子页、仪表盘静态标题拖动区域。默认 1080×680，按工作区居中并限制初始溢出，最小 980×640，保留原生装饰、缩放和最大化。
- 前端检查和构建、Cargo 检查、Rust 库测试（81 通过，8 忽略）、3 组浏览器检查、macOS arm64 Tauri 构建通过。独立隐藏窗口验证了居中、最小尺寸、移动和调整大小。
- [报告](REPORT.md) 记录文件、命令、截图和验收步骤。真实鼠标移动、拖边、双击最大化与还原、两种目标屏幕及 Windows/Linux 原生窗口待手动验收。未启动用户应用。

---

以下为既有记录。

# #186 整圆扫描开关 · 本地交付状态

- 基线 `64e6efde`（Sift 0.6.6），分支 `fancy2110/ui-redesign-impl`。仅本地提交，未推送、创建 PR、合并或发布。
- 整圆开关、计时及停止等待、静态卷名、失效通知、目录占用、建议回跳、分段入口、面包屑、右缘权限详情、逐批授权与历史回执已接入。复用原扫描、预检与回执协议。
- `pnpm check`、`pnpm build`、5 组 JS 和 Rust 工作区测试通过。Rust 486 通过，12 项默认忽略，其中启停大目录及 watcher 两项已单独通过。Vite 提示主分块超过 500 kB。
- [报告](REPORT.md) 包含文件清单、验证过程和已知边界。[本地截图](target/ui-186/screens/) 与 [原始日志](target/ui-186/logs/) 未提交。待真机核对原生窗口、权限、回收站、读屏、跨平台和动效手感。

---

以下为既有记录。

# #173 本地交付状态

- 分支 `fancy2110/ui-interaction-improve`，基线 `2b07420`。改动范围和复核命令见 [REPORT.md](REPORT.md)。仅本地提交，未推送、合并、创建 PR 或发布。
- 已完成手动批次复核和执行校验、永久授权、结果留存、只读保护、扫描和浏览分离、共享权限、Live 预览与键盘焦点改造。主要文件为 store、HomeView、SubPageView、CleanupReview、ExplorerColumns、PermissionDrawer、LocationPicker、App、IPC 与 mock、Rust analyze/scanner/tray、八语言字典和三组回归脚本。
- `pnpm check`、`pnpm build`、TS 回归、三套隔离浏览器脚本、Rust 库测试（81 通过）和回收站单测（5 通过）、普通 Clippy 通过。严格 Clippy 因既有 maintenance.rs:137 的 manual_find 失败。Vite 有包体积提示。
- 待原生桌面、真实权限和读屏验收。整卷覆盖无法证明时只读，永久删除不可中断，文件操作仍有并发变更窗口，明细只留会话最近一批。自动化与卸载不在本次改动内。
