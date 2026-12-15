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
