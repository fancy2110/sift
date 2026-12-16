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
