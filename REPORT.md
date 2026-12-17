# Sift #186 · 整圆扫描开关

在 `fancy2110/ui-redesign-impl` 上基于 0.6.6 的 `64e6efde` 实现。对照同仓库只读工作树 `../ui-redesign/redesign/` 的 PROPOSAL、prototype、视频抽帧和图录。未修改后端接口、版本号、依赖、发布脚本、工作流或其他工作树。未推送、开 PR、合并或发布。

## 实现与取舍

| 文件 | 行为 |
|---|---|
| `src/views/HomeView.svelte`、`src/lib/components/ScanSwitch.svelte`、`src/lib/startup.ts` | 首页固定卷名，路径放在 title 与辅助名称里。原生按钮覆盖整个圆面及弧，空闲静止，按下 80 ms 缩到 96.3%，回弹 450 ms，外弧形变 1.4%。同一 SVG 按状态从当前角度加减速，680 ms 到 185°/秒，内圈反向 22%。顶部起算的紫线使用事件百分比，完成前最多 99%。停止时 760 ms 内熄灯、停内圈、外弧降至 12°/秒。减弱动态时保留焦点和数据。移除旧首页入场标志。 |
| `src/lib/store.svelte.ts`、`src/App.svelte` | 记录扫描开始与冻结时刻，切页不丢计时，分析不计入。停止请求锁定按钮、冻结计数。只有同代终态事件或订阅快照可恢复电源符号，拒绝取消则恢复计时。真实完成与取消竞态以终态为准。切卷浏览只导航，显式换卷扫描即使空闲也先确认，运行中沿用取消并等待旧代退出。 |
| `src/lib/components/ChangeNotice.svelte`、`PermissionDrawer.svelte` | 分析失效时显示可关闭、可重扫的通知。悬停或键盘焦点保留，离开后 4.5 秒自动收起。通知不更改选择或执行许可。首页右缘保留未读详情，跳过后可查路径，权限恢复需手动重扫。待核实回执使用独立提示，避免误报文件变化。 |
| `src/views/SubPageView.svelte`、`DashboardView.svelte`、`src/lib/components/DiskOverview.svelte` | 首页仪表盘进入目录占用，保留“磁盘健康与总览”通往既有环境和维护功能。仪表盘卡显示已用比例。目录按整卷容量计算份额，悬停或聚焦联动，分母无效隐藏图形，未核实的目录不显示精确占比。点行下钻。建议勾选与展开独立，路径跳转后可返回原行，底栏合计使用去重清单。历史显示本次会话最近批次的成功、失败和未处理，展示处理体积。 |
| `src/lib/components/ExplorerColumns.svelte`、`CleanupReview.svelte` | 26 px 箭头段与当前目录配色、键盘焦点、路径导航语义。沿用原分页、滚动锚定、预览身份检查、Live 重读与 Esc 还焦。每批默认回收站，允许永久删除时还需选择方式再单独勾选，换方式、移出及失效重置授权。仅回收站能停止后续项。异常回执逐条标待核实，重扫前锁定。沿用 `review.ts`、扫描代、覆盖、许可、回执校验与 Rust 预检。 |
| `src/app.css`、`src/lib/components/Icon.svelte`、`src/lib/locales/{zh,zh-TW,en,ja,ko,hi,id,ru}.json` | 浅深语义色、焦点、危险按钮、20/14 px 卡片间距和排版，复用 Lucide 与内联 SVG。八语文案与参数检查一致。 |
| `scripts/{scan-switch,scan-feedback,scan-restore,cleanup-review}.cjs` | 新增整圆开关夹具，调整已有回归对新交互的定位和断言。根目录 `REPORT.md`、`STATE.md` 记录本次结果。 |

## 验证

证据在本工作树 [target/ui-186/logs/](target/ui-186/logs/) 和 [target/ui-186/screens/](target/ui-186/screens/)，保留本地构建产物，不进 Git。临时原始输出在 `/tmp/sift186/`。Chrome 仅加载本地 dist，拦截全部请求并注入合成 Tauri 桥。

| 命令 | 最终结果 |
|---|---|
| `pnpm check` | 0 errors，0 warnings。8 个字典各 602 键，含参数一致性。 |
| `pnpm build` | Vite 6.4.3 通过。主 JS 553.50 kB，gzip 135.65 kB，有超过 500 kB 的分块提示。 |
| `node scripts/scan-regression.cjs` | 通过。255 到 4501 个子目录、过期代、权限、去重、清单变更、异常回执和迟到测量。 |
| `node scripts/scan-switch.cjs "$SIFT_SHOTS"` | 通过。实测峰值 1.01185，扫描外弧 184°/秒、内圈 −40°/秒，关停 12°/秒和 0°/秒。覆盖圆边和圆心、键盘、冻结等待、重启、小时进位、减弱动态、通知保留/超时/关闭/重扫、目录焦点和分母缺失、建议回跳、重写和移走、版本匹配及控件溢出。 |
| `node scripts/scan-feedback.cjs "$SIFT_SHOTS"` | 通过。慢启动时取消、快速完成、失败恢复、分析冻结、权限、两卷手动重扫、601 项分页及返回。 |
| `node scripts/scan-restore.cjs "$SIFT_SHOTS"` | 通过。冷启动核实、旧事件、权限逐步恢复、18 层路径、宽窄切换、横向滚动及返回。 |
| `node scripts/cleanup-review.cjs` | 13 场景通过。预选、逐批授权与重置、回收站停止、永久不可中断、回执混合/异常、只读、切卷、同名替换、跳过权限、键盘与俄语深色小窗。 |
| `cargo test --workspace --locked` | 486 通过，0 失败，12 个上游标记 ignored。另显式运行以下两项。 |
| `cargo test -p sift --locked stop_then_rescan_large_fixture -- --ignored --nocapture` | 1 通过。临时目录第一代在 86,000 个文件时取消，第二代完成 120,080 文件、12,009 目录，denied 与 awaiting 均为 0。 |
| `cargo test -p sift --locked deep_change_latency -- --ignored --nocapture \| node scripts/live-headless.cjs` | 真实 watcher 临时目录测试 1 通过。4 层各 24 帧，p50/p95/最大延迟为 166/171/173 ms。 |
| `git diff --check` | 通过。 |

复跑前执行 `pnpm build`，并设置 `export NODE_PATH=/tmp/sift-feedback.GfRasq/node_modules SIFT_SHOTS=target/ui-186/screens`。需要已安装 Chrome 和独立 playwright-core。复核脚本单独设置 `SIFT_SHOTS=target/ui-186/screens/review` 可避免同名 mixed 截图覆盖。管道测试启用 `set -o pipefail`，本次用 tee 另存 frames.log。

过程中曾有两处浏览器断言失败。权限入口异步加载时立即计数得到 0，已改为等待可见并另验证跳过路径与还焦。通知样式曾与子页共用 subpage 类，导致精确定位命中两个元素，已将通知定位类改名。随后五组脚本全部重跑通过。

## 截图与边界

- 1280×832 的 [空闲](target/ui-186/screens/switch-idle.png)、[扫描](target/ui-186/screens/switch-active.png)、[深色扫描](target/ui-186/screens/switch-dark-active.png)、[等待应答](target/ui-186/screens/switch-stopping.png)、[停止](target/ui-186/screens/switch-stopped.png)、[完成](target/ui-186/screens/switch-ready.png)、[失效](target/ui-186/screens/switch-changed.png)、[权限与失效](target/ui-186/screens/two-recovered-1.png)、[目录](target/ui-186/screens/folders-focus.png)、[建议](target/ui-186/screens/smart-expanded.png)、[重读预览](target/ui-186/screens/preview-rewrite.png)。
- 980×640 的 [英文浅色](target/ui-186/screens/english-light-ready.png)、[英文建议](target/ui-186/screens/english-light-expanded.png)、[英文深色](target/ui-186/screens/english-dark-scan.png)、[深路径](target/ui-186/screens/deep-980-2.png)、[授权](target/ui-186/screens/authorized.png)、[混合回执](target/ui-186/screens/mixed-receipt.png)、[待核实](target/ui-186/screens/lost-receipt.png)。已目检主要画面，修正了主题切换时按钮短时低对比和通知遮挡工具栏问题。
- 用时从当前前端收到启动时计起。跨进程恢复已有任务时，现有订阅没有完整历史用时，无法反推出启动前耗时。保留系统主题和已有设置页，未引入样稿演示切换器。引擎未确认停止时持续锁定。原生 Tauri 窗口、真实系统权限及回收站、永久删除、并发修改、读屏、全语言逐屏排版和跨平台手感均待真机验收。未执行需要真实回收站、在线 AI 等其余 10 项 ignored 测试。

---

以下为既有记录。

# Sift #173 · 手动清理复核与扫描反馈

本地分支 `fancy2110/ui-interaction-improve` 从已有工作树基线 `2b07420`（本地记录的 origin/main）开始。采用 #163 的五项决定，保留圆环、卡片和列表。未修改其他工作区、发布流程或远程仓库。

## 行为和文件

- **复核与回执**　`src/views/SubPageView.svelte`、`src/lib/components/CleanupReview.svelte`、`src/lib/review.ts`、`src/lib/store.svelte.ts`。四个标签共用复核入口。安全项批量操作不加入 review 或清空回收站类项目。显式勾选的 review 保留。按父目录合并重叠路径，列出实际路径、风险、目录递归影响和预估大小。工具命令仅供参考。全局选择直接删除时不预选任何项目，复核仍默认回收站，需单独勾选才会永久删除。移除项目重置授权。清单、方法、扫描代或有效性变化阻断旧确认。
- **执行端**　`src-tauri/src/{analyze,scanner,tray}.rs`、`src/lib/{ipc,types,mock/backend}.ts`。沿用 clean_paths，传入批次并返回方式和逐路径结果。核对根、代、Live 修订、完成状态、权限、精确覆盖、设置、保护路径、报告和指纹。手动执行时不拿旧的 remembered 项替代本次复核对象。任一对象在预检时变更，全批拒绝。托盘入口改为打开智能页。只对回收站展示停止，实际未尝试项由回执决定。结果按成功、失败、未处理和处理体积呈现，最近一批可在本次会话重开。缺失、重复、冲突或方式不符的回执按待核实处理，重扫前禁止再执行。
- **扫描与权限**　`src/App.svelte`、`src/views/HomeView.svelte`、`src/lib/components/{LocationPicker,PermissionDrawer}.svelte` 和上述 store。完成有建议优先查看，分析中可浏览。原范围、上轮摘要、占用和分析状态分开。重扫清空选择前提示。选卷只浏览，显式换卷扫描需确认停止，等待旧代结束，取消失败或超时不开新扫描。首页、智能和拒绝目录共用权限详情，显示未读与请求数，取消或选错不移除请求。部分、过期、待核实、未分析完成时禁清理。授权恢复后需手动重扫更新建议。
- **浏览和键盘**　`src/lib/components/ExplorerColumns.svelte` 和子页。独立的行主按钮与加入按钮，方向键切行和切标签，非活动页 inert，复核与预览 Esc 回位。宽屏分栏、窄屏覆盖，保留分页与深路径手动滚动。Live 排序用可见路径锚定，改写重读，替换或移走收起预览。继续浏览只收起重扫说明。
- **文案和测试**　`src/lib/locales/{zh,zh-TW,en,hi,id,ja,ko,ru}.json`、`scripts/{cleanup-review,scan-feedback,scan-regression}.cjs` 和上述 Rust 文件内单测。未增加项目依赖。

## 验证

在工作树根目录运行。Playwright 使用已存在的隔离安装 playwright-core 1.66.0 和本机 Chrome，加载 dist，拦截网络并模拟 Tauri IPC。Rust 永久删除用测试创建的唯一临时目录和内存 Store。未对用户文件执行清理。

|命令|结果|
|---|---|
|`pnpm check`|通过，Svelte 0 错误 0 警告，8 种语言各 587 个键及占位符一致|
|`pnpm build`|通过，Vite 提示 HomeView 同时静态和动态导入，主 JS 534.61 kB 超过默认 500 kB 提示线|
|`node scripts/scan-regression.cjs`|通过，含旧批次、方法、对象、代、权限、未核实、重叠路径和异常回执|
|`NODE_PATH=/tmp/sift-feedback.GfRasq/node_modules node scripts/cleanup-review.cjs`|13 场景通过。混合结果、停止竞态、永久授权与实际方法、丢回执、成功带错误、失败无原因、失效、全失败、授权取消及错选、跳过权限、系统限制、换卷、同名替换。覆盖历史和任务入口、Tab 面板隔离、方向键、空格、Enter、Esc、简中浅色及俄语深色小窗|
|`NODE_PATH=/tmp/sift-feedback.GfRasq/node_modules node scripts/scan-feedback.cjs`|通过，含扫描终态、分析失败、两卷过期后单次重扫、601 项、分页返回及空文件|
|`NODE_PATH=/tmp/sift-feedback.GfRasq/node_modules node scripts/scan-restore.cjs`|通过，含离线核实、分步恢复权限、迟到事件、18 层路径、980×640 与 1280×832|
|`cargo test -p sift --lib`|81 通过，0 失败，8 个原有 ignored|
|`cargo test -p sift-platform --lib trash::`|5 通过，0 失败，2 个原有真实回收站测试 ignored|
|`cargo clippy -p sift --all-targets`|通过，有警告，涉及既有 apps、store、explorer、size_tree、watcher 和 scanner 测试代码|
|`cargo clippy -p sift --all-targets -- -D warnings`|失败，未改动的 crates/sift-apps/src/maintenance.rs 第 137 行触发 manual_find，未修改无关代码或降低检查级别|
|`git diff --check`|通过|

首轮检查发现变量遮蔽、无障碍告警、显式开扫时仍显示旧列表、关预览后手动路径滚动被重置，以及新增回归夹具的变量冲突和 TS 模块转译问题。均修正后复跑通过。最终复核界面另加了永久回执不得出现回收站字样的断言并复跑。

## 独立验收后的复测

针对 `b1f9608` 的两项反馈，补充断言先复现了成功回执附带错误时仍计入成功的问题。修复后，此类冲突和未取消却缺少失败原因的回执均进入待核实状态，不显示成功或处理体积。关闭后清理保持禁用，直到新一轮完整扫描分析成功。明确取消的未尝试项仍可保留。

跳过唯一授权请求或只有系统限制时，首页部分结果提示保留权限详情入口。已验证未读数、只读说明、Esc 焦点回位和手动重扫原范围一次。仅用户跳过的目录不会被标为系统保护。

## 边界与待验收

- 仅改手动清单和托盘入口。规则、例行任务、自动清理、卸载沿用各自的执行与授权逻辑。暂不做跨重启明细、祖先菜单、Treemap 或后台自动重扫。
- 缺少已读子树的独立覆盖证明，按整次扫描保守阻断。系统限制可能导致整卷长期只读。浏览其它卷可改扫完整可读的卷，未新增任意目录扫描接口。选择祖先目录沿用系统选择器和既有授权范围，未增加单独的覆盖范围确认页。
- 永久删除不提供中途停止。回收站停止不撤销当前项。指纹在既有大小、类型、修改时间外增加 Unix 设备、inode、ctime，其他平台用创建时间，身份不可得拒绝执行。增加了按候选读取元数据的成本，未做大规模性能基准。预检和系统文件操作之间仍有竞态，目录身份不能证明每个后代都未变化。操作非事务，按回执展示实际结果。
- 异常 IPC 或拒绝统一保留原因并要求重扫，未细分所有错误是否已执行。回执只保存最近一批。焦点目标已禁用时回到活动标签。未做原生 Tauri、真实系统授权、真实回收站、跨平台桌面或实际读屏软件验收，翻译未经过母语人工审校。
