## 亮点

Sift 1.0.0 是首个正式开源版本：项目采用 MIT 许可证，重写中英文 README 与产品说明，补齐真实产品界面截图，并将全部版本源统一到 1.0.0。0.7.0 已包含整圆扫描开关、目录占用、清理复核交互改造与扫描主线程优化；1.0.0 不改变产品功能逻辑与清理安全边界。

- 正式开源：新增根目录 `LICENSE`（标准 MIT License，`Copyright (c) 2026 Fancy2110`），Cargo workspace 与 `package.json` 许可证元数据统一为 `MIT`。
- 文档重构：`README.md` 与 `README.en.md` 重写为正式开源项目首页，涵盖功能亮点、真实界面截图、GitHub Releases 下载与签名状态、使用说明、AI 与隐私边界、安全提示与已知限制、源码构建、测试与发布校验、贡献说明与 MIT 许可。
- 真实界面截图：新增 `docs/screenshots/` 共 10 张当前生产前端界面截图（整圆扫描开关空闲/扫描/完成、目录占用、智能建议、清理复核与回执、浏览与预览、权限只读状态、深色主题），均为合成示例数据与模拟 Tauri 桥接，不含真实用户路径或隐私信息。
- 发布准备：版本、CHANGELOG 与中英文 release notes 全部对齐 1.0.0，发布 PR 通过 `release-readiness` 与 `build` 后合并，推送 `v1.0.0` 触发三平台发布流程并核验资产与校验和。

## 更新内容

### 开源与许可证

- 新增根目录 `LICENSE`，采用标准 MIT License 文本，版权行 `Copyright (c) 2026 Fancy2110`。
- `Cargo.toml` 的 `[workspace.package]` 版本更新为 `1.0.0`、`license` 由 `Apache-2.0` 更新为 `MIT`；所有 workspace 成员通过 `license.workspace = true` 继承。
- `package.json` 增加 `"license": "MIT"` 并将版本更新为 `1.0.0`；`src-tauri/tauri.conf.json` 与 `Cargo.lock` 中的 workspace 包版本同步为 `1.0.0`。

### 文档与截图

- 重写 `README.md`（简体中文）与 `README.en.md`（English），以实际实现为准整理功能亮点：磁盘扫描与实时统计、目录占用与深层浏览、智能建议与逐批复核、回收站优先与永久删除边界、权限处理与只读边界、Live 变化、例行任务与后台值守、浅色/深色主题、八种语言、环境与卸载维护。
- 下载安装部分说明 GitHub Releases 资产与 SHA256 校验方式：GitHub Actions 已配置 Apple 开发者证书与公证凭据，macOS 产物会签名并公证；Windows 与 Linux 安装包当前未签名并如实说明 SmartScreen/执行权限等注意事项；同时说明当前未接入应用内自动更新。
- 使用说明与安全提示明确：清理前需复核；永久删除不可恢复且不可中途停止；回收站清理可停止后续项目；部分结果、过期分析、待核实回执与未完成扫描保持只读；权限恢复后需手动重扫；预检与系统文件操作之间仍存在并发变更窗口；自动清理仅处理 `Safe`、已逐条批准、主目录内且指纹未变化的条目。
- AI 说明如实描述为可选能力：未配置时完全使用本地规则；远程判定由编译期 `remote-ai` feature 与运行期显式同意双重门控；只发送脱敏路径与元数据，不发送真实绝对路径或文件内容；API Key 保存在本机应用数据目录的 `0600` 文件或环境变量，不写入设置与仓库。
- 更新 `docs/product/description.zh.md` 与 `docs/product/description.en.md` 至 1.0.0 跨平台与当前清理安全模型，并补充 MIT 许可证说明。
- 补齐 1.0.0 发布说明文档 `docs/release/v1.0.0/github-release.zh.md` 与 `.en.md`。

### 版本与发布

- `Cargo.toml`、`Cargo.lock`、`package.json`、`src-tauri/tauri.conf.json` 以及 8 个 workspace 包版本全部统一为 `1.0.0`。
- `CHANGELOG.md` 新增 `[1.0.0] - 2026-12-23` 小节，记录正式首发与自 0.7.0 以来的开源化、许可证、README、截图与发布文档变化，并注明 0.7.0 的 UI 改造与性能优化已在前版交付。
- 未修改产品功能逻辑、扫描/清理护栏、依赖、发布工作流或既有 tag 与 Release。

## 验证

- `pnpm check`：Svelte 0 错误 0 警告；8 种语言字典各 602 个键且占位符一致。
- `pnpm build`：Vite 生产构建成功（保留主分块超过 500 kB 的既有提示）。
- `node scripts/scan-regression.cjs`：通过，覆盖扫描、复核、只读与异常回执回归。
- `cargo test --workspace --locked`：486 通过、0 失败、12 项按设计忽略（需要真实回收站、FSEvents 或特定系统环境的用例）。
- `python3 scripts/check-release.py version --target 1.0.0` 与 `readiness` 通过；`python3 -m unittest discover -s scripts/tests -p 'test_*.py'` 28 项通过。
- 本地 macOS `pnpm tauri build --bundles dmg`（arm64）成功生成 `Sift_1.0.0_aarch64.dmg`（6,045,761 字节，本地构建产物，独立于 CI 签名/公证产物）。
- macOS arm64 发布任务在 `macos-15-intel` runner 上交叉编译（`--target aarch64-apple-darwin`），并扫描目标架构的 bundle 目录生成校验和，以避开 GitHub Apple Silicon hosted runner 容量不足导致的排队取消；发布产物仍为 `Sift_1.0.0_aarch64.dmg` 与 `Sift_aarch64.app.tar.gz`。
- 发布 PR 的 `release-readiness` 与 `build` 检查通过后合并；推送 `v1.0.0` 后由 `.github/workflows/release.yml` 的 `preflight` → 三平台 `build` → `verify` 构建并核验草稿资产与 checksum，发布后使用 `python3 scripts/check-release.py release --tag v1.0.0` 复验。

## 安装说明

- **macOS**：打开 `Sift_1.0.0_aarch64.dmg`，把 Sift 拖进「应用程序」。CI 已配置 Apple 开发者证书与公证凭据，会对应用签名并公证；dmg 本身通常不单独公证，属正常流程。
- **Windows**：`Sift_1.0.0_x64-setup.exe` 暂未签名，SmartScreen 可能提示「未知发布者」，核对 SHA256 后选择「更多信息 → 仍要运行」。
- **Linux**：AppImage 添加可执行权限后运行；deb 用系统包管理器安装。
- 所有平台发布资产均提供 `SHA256SUMS-macos.txt`、`SHA256SUMS-windows.txt`、`SHA256SUMS-linux.txt`，建议下载后校验。

## 已知限制

- 1.0.0 不包含产品功能变更；0.7.0 的功能与边界保持不变。整圆开关用时从当前前端收到启动时计起，跨进程恢复已有任务时无法还原启动前耗时。
- 部分结果、过期分析、待核实回执与未完成扫描保持只读并禁用清理；权限恢复后需手动重扫同一范围一次。永久删除不可中途停止，回收站停止不撤销当前项；预检与系统文件操作之间仍有并发变更窗口。
- 自动清理与每日定时清理依赖应用保持运行；受系统保护或不可读目录只能提供部分统计。
- 自动化验证使用生产前端组件、合成 Tauri 桥接与合成数据；原生 Tauri 窗口、真实系统权限、真实回收站与永久删除、读屏、跨平台桌面交互与动效手感仍未在所有平台做完整真机验收。
- Windows 与 Linux 安装包仍未签名，Linux 产物以 SHA256 校验和为准；未接入应用内自动更新。
- AI 功能为可选能力，需要用户自行配置兼容接口与 API Key，可能产生服务商费用；未配置时完全使用本地规则。

## 完整变更

https://github.com/fancy2110/sift/compare/v0.7.0...v1.0.0
