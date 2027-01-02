## 亮点

Sift 1.1.0 完善了 Browse 中的手动清理流程，改进待完成目录列表的自动恢复，并压缩了 SQLite 目录索引的占用空间。

- **从 Browse 手动清理**：浏览时选择的项目可加入复核并清理，无需先完成整卷扫描。仍会执行逐批复核、受保护路径检查、目标校验和实时变更检查。
- **更可靠的 Browse**：目录列表待就绪时会按上限退避间隔自动重试；结果就绪前行操作保持禁用，就绪后恢复。移除了多余的上级目录按钮，面包屑和分栏导航仍可用于返回。
- **通知避开操作区**：Toast 会避开底部操作区，并随窗口可用空间调整位置。
- **更小的 SQLite 目录索引**：schema v6 会原子重建可丢弃的目录索引并回收空闲空间。在使用相同逻辑记录的合成对比中，压实后的 v6 数据库比 v5 小约 61%。

## 更新内容

### Browse 与手动清理

- 浏览中的文件和文件夹可加入手动清理队列，并在整卷扫描完成前打开复核。
- 空闲或扫描代次过期时仍可进行手动复核；目标发生变化、路径受保护、目录被拒绝访问或其他安全校验失败时，相关清理批次仍会被拦截。
- Browse 使用 300/600/1200/2400/4800 毫秒的封顶退避间隔重试待就绪列表。列表就绪前持续显示加载状态并禁用行操作；切换目录会取消旧重试并重新计时。
- 移除 Browse 中重复的上级目录按钮，仍可通过面包屑和分栏导航返回上级目录。

### 通知

- Toast 会根据视口可用空间显示在底部操作区上方，避免遮挡清理控件。

### SQLite 存储与迁移

- 目录索引升级到 schema v6，以更紧凑的布局保存目录身份和大小数据，并原子重建可丢弃的索引。
- 首次打开时，迁移会重置可丢弃的扫描索引并清除过期扫描日志。已有扫描结果会被清除，需要重新扫描建立；单独保存的偏好设置、决定、例程和清理历史仍会保留。
- 在逻辑记录相同的隔离合成对比中，压实后的 v6 目录索引为 563 MiB，v5 为 1,439 MiB，缩减约 61%。实际占用取决于扫描范围和文件系统。

### 版本与发布信息

- Cargo workspace、`Cargo.lock`、`package.json` 和 `src-tauri/tauri.conf.json` 中的版本统一为 `1.1.0`；README 和产品说明中的当前版本、下载资产名及发布说明链接同步更新。
- 安装包遵循现有三平台工作流：macOS Apple Silicon DMG 与更新包、Windows x64 NSIS 安装器、Linux x86_64 deb 与 AppImage，并提供各平台 SHA256 校验文件。

## 验证

- `pnpm check` 和 `pnpm build` 通过。
- `cargo check --workspace --locked` 和 `cargo test --workspace --locked` 通过；工作区测试没有失败。
- Cargo metadata、`python3 scripts/check-release.py version --target 1.1.0`、`python3 scripts/check-release.py readiness --target 1.1.0`、`scripts/check-release.py` Python 单元测试及 `git diff --check` 通过。

## 安装说明

- **macOS**：打开 `Sift_1.1.0_aarch64.dmg`，将 Sift 拖入「应用程序」。配置 Apple 凭据后会对应用签名并公证；DMG 本身不单独公证。
- **Windows**：`Sift_1.1.0_x64-setup.exe` 当前未签名。请先核对 SHA256；SmartScreen 可能显示未知发布者提示。
- **Linux**：使用系统包管理器安装 `Sift_1.1.0_amd64.deb`，或先为 `Sift_1.1.0_amd64.AppImage` 添加可执行权限再运行。
- 下载后使用 `SHA256SUMS-macos.txt`、`SHA256SUMS-windows.txt` 或 `SHA256SUMS-linux.txt` 校验文件。

## 完整变更

https://github.com/fancy2110/sift/compare/v1.0.2...v1.1.0
