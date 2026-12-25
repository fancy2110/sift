# Sift

[English](README.en.md) · 简体中文

Sift 是一个跨平台（macOS / Windows / Linux）磁盘空间管理与安全清理桌面应用。它扫描整卷或指定目录，用本地规则提名可清理项（可选接入 AI 辅助判断），在逐批复核后默认移入系统回收站，并在文件发生变化时实时更新目录统计。

Sift 基于 **Tauri v2 + Svelte 5**，扫描、分析、本地存储与后台监控等核心逻辑位于共享 Rust crates 中。当前版本：**1.0.0**，采用 **MIT License**。

## 目录

- [功能亮点](#功能亮点)
- [界面截图](#界面截图)
- [下载与安装](#下载与安装)
- [使用说明](#使用说明)
- [安全提示与已知限制](#安全提示与已知限制)
- [从源码构建](#从源码构建)
- [测试与发布校验](#测试与发布校验)
- [仓库结构](#仓库结构)
- [贡献与问题反馈](#贡献与问题反馈)
- [许可证](#许可证)

## 功能亮点

- **磁盘扫描与实时统计**：扫描整卷或指定目录，实时显示文件/目录计数、百分比、容量与用时，可随时停止并等待扫描器应答；macOS 使用 `getattrlistbulk(2)` 批量枚举目录，Windows / Linux 使用可移植的批量读取回退。扫描索引入库并分页传输，前端按需加载目录子树，避免完整扫描树长期常驻内存。
- **目录占用与深层浏览**：仪表盘展示磁盘已用比例；目录占用页按整卷容量计算目录份额，悬停或键盘聚焦联动，点击下钻；浏览器支持深层路径面包屑、分栏导航、分页与文件预览（较大文件显示开头部分，不支持预览的类型显示文件详情）。
- **智能建议与逐批复核**：本地规则提名依赖与构建缓存、应用缓存、日志、回收站、安装包/归档、久未改动的大文件、疑似重复文件等候选，并给出安全等级、原因与建议处理方式。每次手动清理都先进入复核清单，展示扫描根、实际路径、风险、目录递归影响与预计处理量，并合并重复或父子路径。
- **回收站优先与永久删除边界**：手动清理默认移入系统回收站；永久删除需先在设置中启用，并在每批复核中单独勾选授权，且执行期间不可中途停止。回收站清理可按条目停止后续项目；执行结果按成功、失败、未处理逐项回报，异常或矛盾的回执进入待核实状态，需重新扫描后才可继续清理。
- **权限处理与只读边界**：不可读目录会记录原因并汇总到权限详情（首页、智能页与目录页共用），支持授权引导、跳过与手动重扫；部分结果、过期分析、待核实回执与未完成扫描保持只读并禁用清理，权限恢复后需手动重扫同一范围一次。
- **Live 变化**：文件系统监听覆盖扫描期间与扫描完成之后，目录创建、写入、截断、原子替换、删除与移动会更新目录总量与列表；正在预览的文件被改写时会重新读取，同名替换或移走时收起预览。应用关闭期间发生的离线变化会在重新聚焦时做一次有界核实，无法确认的目录标为「上次记录，待核实」。
- **例行任务与后台值守**：支持手动、规则匹配（目录 + 文件名正则 + 可选文件年龄）与 AI 草稿三种方式创建每日/每周/每月例行任务；每日定时清理默认只分析并等待确认，规则可按每日计划移入回收站。菜单栏常驻监控剩余空间并在低于阈值时提醒；自动清理只处理 `Safe` 且已逐条批准、位于主目录内且指纹未变化的条目，超大批次整批转为需要确认。
- **浅色 / 深色主题与多语言**：内容与原生标题栏跟随系统外观切换；界面提供简体中文、繁体中文、English、日本語、한국어、हिन्दी、Bahasa Indonesia、Русский 八种语言，并支持键盘导航、焦点回位与减弱动态偏好。
- **环境与卸载维护**：仪表盘的「环境」面板展示应用、包管理器与项目清单及维护建议；应用卸载会先生成计划并将所选产物移入 Sift 隔离区，可在恢复前撤销（系统级或需管理员权限的条目不会被执行）。

## 界面截图

以下截图取自当前生产前端，使用**合成示例数据**与模拟 Tauri 桥接渲染，不包含真实用户路径或隐私信息。

<p align="center">
  <img src="docs/screenshots/home-idle.png" width="49%" alt="Sift 首页空闲状态：整圆扫描开关、磁盘用量与四个入口卡片" />
  <img src="docs/screenshots/home-scanning.png" width="49%" alt="Sift 扫描进行中：圆环进度、文件计数与计时" />
</p>
<p align="center">
  <img src="docs/screenshots/home-ready.png" width="49%" alt="Sift 扫描完成：显示清理建议入口" />
  <img src="docs/screenshots/folder-usage.png" width="49%" alt="Sift 目录占用页：按整卷容量计算目录份额" />
</p>
<p align="center">
  <img src="docs/screenshots/smart-suggestions.png" width="49%" alt="Sift 智能建议：本地规则列表与安全等级" />
  <img src="docs/screenshots/cleanup-review.png" width="49%" alt="Sift 清理复核清单：默认移入回收站，列出路径、风险与预计处理量" />
</p>
<p align="center">
  <img src="docs/screenshots/cleanup-receipt.png" width="49%" alt="Sift 上次处理结果：成功、失败与未处理条目" />
  <img src="docs/screenshots/explorer-preview.png" width="49%" alt="Sift 目录浏览与文件预览：内容变化后重新读取并保持只读" />
</p>
<p align="center">
  <img src="docs/screenshots/permission-readonly.png" width="49%" alt="Sift 权限详情：未授权目录、待核实说明与重新扫描入口" />
  <img src="docs/screenshots/dark-scan-en.png" width="49%" alt="Sift 深色主题与英文界面：扫描进行中" />
</p>

## 下载与安装

正式安装包发布在 [GitHub Releases](https://github.com/fancy2110/sift/releases)。当前正式版本为 [v1.0.0](https://github.com/fancy2110/sift/releases/tag/v1.0.0)，发布资产包括：

| 平台 | 资产 | 说明 |
| --- | --- | --- |
| macOS（Apple Silicon） | `Sift_1.0.0_aarch64.dmg` | 打开 dmg 后将 Sift 拖入「应用程序」。GitHub Actions 已配置 Apple 开发者证书与公证凭据，发布构建会对应用签名并公证；dmg 本身通常不单独公证，属正常流程。 |
| Windows（x64） | `Sift_1.0.0_x64-setup.exe` | 当前未做代码签名，SmartScreen 可能提示「未知发布者」；可核对 SHA256 后选择「更多信息 → 仍要运行」。 |
| Linux（x86_64） | `Sift_1.0.0_amd64.deb`、`Sift_1.0.0_amd64.AppImage` | 当前未做包签名。AppImage 需先添加可执行权限（`chmod +x`）再运行；deb 可用系统包管理器安装。 |

每个 Release 同时提供 `SHA256SUMS-macos.txt`、`SHA256SUMS-windows.txt`、`SHA256SUMS-linux.txt`。下载后建议校验：

```bash
# macOS
shasum -a 256 -c SHA256SUMS-macos.txt

# Linux
sha256sum -c SHA256SUMS-linux.txt
```

Windows 可在 PowerShell 中使用 `Get-FileHash <文件> -Algorithm SHA256` 与 `SHA256SUMS-windows.txt` 对照。也可以与 Release 资产页显示的 SHA256 摘要交叉核对。

> 当前未接入应用内自动更新，请从 Releases 页面下载新版本覆盖安装。

系统要求：

- macOS 13 或更高（Apple Silicon / Intel；当前 CI 发布 Apple Silicon 产物，Intel 可从源码构建）；
- Windows 10/11（x64）；安装器会处理 WebView2 引导；
- 主流 x86_64 Linux 桌面发行版，需要系统已安装 WebKitGTK 4.1 相关运行库（deb 会声明依赖）；
- 首次扫描部分目录时 macOS 需要「完全磁盘访问权限」或对桌面/文稿/下载/外接卷的授权。

## 使用说明

1. **启动扫描**：首次打开后确认目标卷或起始目录，点击首页整圆开关开始扫描；扫描中可再次点击停止。完成后首页显示建议入口与目录占用，可在「浏览」中按目录浏览与下钻。
2. **查看建议**：在「智能」页查看本地规则与可选 AI 给出的候选、风险等级与原因；勾选要处理的条目，底部进入复核清单。
3. **逐批复核与清理**：复核清单确认路径、风险、目录递归影响与预计处理量；默认方式为移入回收站。若确实需要永久删除，先在「系统设置 → 清理方式」启用直接删除，再在每批复核中单独勾选授权。清理结果会逐项显示成功、失败与未处理，可在「历史」中查看。
4. **浏览与预览**：在「浏览」页查看目录大小、深层路径与文件预览；文件被修改或有新变化时界面会提示重新扫描或只读状态。
5. **处理权限**：遇到未授权目录时打开权限详情，按引导授权或跳过；授权恢复后需手动重新扫描同一范围以更新建议。
6. **例行任务与自动清理**：在「例行任务」中手动填写、按规则匹配或让 AI 生成草稿；在「系统设置 → 自动化」中开启每日定时清理与空间不足自动清理。定时与后台清理需要应用保持运行。
7. **AI（可选）**：在「系统设置 → 智能梳理」中配置接口、模型及认证方式（API Key 或自定义请求头），确认后开启。未配置时 Sift 完全使用本地规则，不发起任何 AI 网络请求。内置预设覆盖火山方舟（平台 Key / Agent Plan Key）、DeepSeek、OpenAI、Claude，以及 OpenAI 兼容的自定义接口；模型调用费用由服务商收取。

### AI 与隐私边界

- **AI 是显式的可选功能**：远程判定由编译期 `remote-ai` feature 门控，运行时还需要在设置中开启并明确同意；默认的本地规则判定不需要网络。
- **模型只能确认或削弱判定**：模型可以把候选降级为 `Review` / `Keep`，或在受控条件下确认 `Safe`；缺失、格式错误或低置信度的答案不会被当作安全许可，更不能单独授权删除。
- **发送与不发送什么**：远程判定只发送脱敏路径（如 `~/Downloads/x.dmg`）、类型、大小、文件年龄、候选家族与命中的规则信号；不会发送真实绝对路径、文件内容，结构性家族（缓存、构建产物、回收站等）永不上传。
- **凭据保存**　API Key 可由环境变量提供（默认 `SIFT_AI_API_KEY`，优先于本机文件）。本机 Key 和自定义请求头值按配置单独保存在应用数据目录（macOS 为 `~/Library/Application Support/Sift/`）。Unix 文件权限为 `0600`，Windows 使用用户目录权限。文件未加密，请保护好本机账号及备份。值不进入普通设置、数据库、浏览器本地存储或应用日志。不要在名称、URL、模型或提示词中粘贴凭据。

### 用自定义请求头连接 Responses 网关

1. 在「系统设置 → 智能梳理」添加配置，服务商选「自定义」，名称可填 `Doubao-Ark`，模型填写网关提供的模型 ID。API 协议选择 **Responses**（对应 `wire_api = "responses"`）。接口地址填写 `https://<host>/responses` 或网关基础 URL，Sift 只补一次 `/responses`。需要版本前缀时保留它，如 `https://<host>/v1`。
2. 认证方式选择 **自定义请求头**（对应 `requires_openai_auth = false`）。将提供方 `http_headers` 的每一项分别填入名称和值，替换下表占位符。

   | 请求头名称 | 值 |
   | --- | --- |
   | `Byted-Authorization` | `Bearer <secret-token>` |
   | `X-User-Api-Key` | `<secret-ark-key>` |
   | `X-User-Platform` | `ark` |

3. 保存配置不会自动开启 AI。确认目标和隐私提示后开启，可点击「测试当前连接」向当前模型发送简短提示词，可能产生费用。旧配置继续使用 API Key 和原协议（Chat Completions 或 Claude Messages）。

自定义模式忽略 API Key 和环境变量，只有显式添加时才发送 `Authorization`。名称不区分大小写，禁止重复、空白、控制字符和 `Host`、`Content-Length`、`Connection`、`Transfer-Encoding` 等保留头。值须为非空单行。仅支持 HTTPS 或本机回环地址，使用最终 URL，客户端不会跟随重定向。再次编辑只显示名称和掩码，留空保留原值；更换地址或名称需重填。切换认证方式并保存会移除该配置原有的本机凭据。

Responses 使用非流式请求并设置 `store: false`。裁决、目录解释和例行任务草稿要求网关支持 [JSON 模式](https://developers.openai.com/api/docs/guides/structured-outputs?api-mode=responses)。拒绝、未完成、无效响应和不支持的协议会报错或走原有本地回退。远程裁决的脱敏范围不适用于你主动提供的助手文本、目录解释的路径和子项名称、例行任务草稿使用的需求和主目录路径。请仅连接可信服务，并核查其数据保留政策。

## 安全提示与已知限制

**清理前请务必复核。** Sift 的护栏用于降低误删风险，但不能替代你自己的判断：

- **回收站不是备份**：默认清理移入系统回收站，你可以从回收站恢复；但清空回收站、或开启永久删除后，内容不可恢复。永久删除一旦开始不可中途停止。
- **执行前预检与并发窗口**：清理会校验扫描代、覆盖范围、权限、设置、保护路径、分析状态与逐项指纹（大小/类型/修改时间，Unix 额外包含设备/inode/ctime），任一对象在预检时变化会拒绝该批；但预检与系统文件操作之间仍存在并发修改窗口，目录身份也不能证明其每个后代都未变化。操作按条目执行而非事务，结果以逐项回执为准。
- **只读状态不可清理**：存在部分结果（权限拒绝目录）、过期分析、待核实回执、未完成扫描或目录覆盖不足时，清理会被保守禁用；需要恢复权限并手动重扫可读范围。
- **系统限制**：macOS 上受系统保护的目录可能永远无法授权访问，会在权限详情中标注为系统保护且不阻塞扫描；拒绝目录只提供部分统计。其他平台上不可读目录同样按拒绝访问处理。
- **Live 更新与核实**：文件系统监听可能受系统合并、延迟或跨进程恢复影响；应用关闭期间的变更只做有界核实，无法确认时会显示「待核实」并保持只读。
- **自动清理的限制**：仅处理 `Safe`、已逐条批准、位于主目录内（`home_only` 默认开启）且指纹未变化的条目；超过单次上限的批次不会静默截断，而是整批转为需要确认；定时与后台清理依赖应用运行。
- **AI 限制**：AI 只是辅助建议，需要你自行提供接口和认证凭据，并可能产生服务商费用；在未确认的网络或接口条件下请保持本地规则模式。
- **平台验证范围**：macOS 是主要开发与验证平台；Windows 与 Linux 会参与 CI 构建与单元测试，但部分桌面交互、权限差异和真实设备验收仍有限，安装包当前未签名。
- **无自动更新**：应用内不包含自动更新器，需要手动下载新版本。

## 从源码构建

前置依赖：

- Rust stable（`Cargo.toml` 要求 `rust-version = "1.85"`）；
- Node.js 20+（CI 使用 Node 22）与 **pnpm**（请使用 pnpm，避免在含空格路径下使用 npm）；
- Tauri 的系统依赖：
  - macOS：Xcode Command Line Tools；
  - Windows：Visual Studio 2022 Build Tools（C++ 桌面开发）、MSVC Rust target、WebView2 Runtime（NSIS 安装器会引导）；
  - Linux（Debian/Ubuntu）：

```bash
sudo apt-get update
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev build-essential curl wget file \
  libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev \
  patchelf rpm
```

常用命令：

```bash
pnpm install
pnpm dev                  # 仅前端；浏览器中使用模拟数据，不影响真实文件
pnpm tauri dev            # 桌面开发模式
pnpm tauri build          # 构建当前平台安装包
```

构建产物位于 `target/release/bundle/`（旧布局或部分配置下为 `src-tauri/target/release/bundle/`）。`src-tauri` 默认开启可选的 `remote-ai` feature；如需纯本地离线构建，可关闭默认特征：

```bash
pnpm tauri build -- --no-default-features
```

## 测试与发布校验

常用本地检查（在仓库根目录执行）：

```bash
pnpm check                                                    # Svelte 类型检查 + 语言字典键一致性
pnpm build                                                    # 前端生产构建
node scripts/scan-regression.cjs                              # 扫描/复核核心 TS 回归
cargo test --workspace --locked                               # Rust 工作区单元与集成测试
cargo clippy --workspace --all-targets                        # Clippy（保留既有告警，不应新增）
python3 scripts/check-release.py version --target 1.0.0       # 版本源一致性
python3 scripts/check-release.py readiness                    # 版本 + CHANGELOG + 中英文 release notes
python3 -m unittest discover -s scripts/tests -p 'test_*.py'  # 发布检查脚本离线自测
```

需要真实系统能力的用例（真实回收站、FSEvents 等）默认标记为 `#[ignore]` 并在测试代码中说明原因，可显式运行，例如：

```bash
cargo test -p sift-platform -- --ignored
```

浏览器 UI 回归脚本（`scripts/scan-switch.cjs`、`scan-feedback.cjs`、`scan-restore.cjs`、`cleanup-review.cjs`、`scan-perf.cjs` 等）需要先执行 `pnpm build`，并准备独立的 `playwright-core` 与本机 Chrome，通过 `NODE_PATH` 指向其 `node_modules` 后运行。它们加载本地 `dist`、拦截全部网络并注入合成 Tauri 桥，不会触碰真实文件。

发布流程与确定性校验：

- `.github/workflows/release-check.yml` 在面向 `main` 的 PR 上运行 `release-readiness`（版本一致、CHANGELOG 小节、中英文 release notes 与脚本自测）；
- `.github/workflows/windows.yml` 的 `build` 运行前端构建与 Rust 检查/测试；
- `.github/workflows/release.yml` 在推送 `v*` tag 后依次执行 `preflight` → 三平台 `build` → `verify`，生成安装包与 `SHA256SUMS-*.txt` 草稿资产并自动核验；
- 发布前与发布后可运行：

```bash
python3 scripts/check-release.py checks --pr <N>              # PR 必需检查
python3 scripts/check-release.py release --tag v1.0.0         # tag / Release / 资产 / checksum / workflow run
```

更完整的说明见 [发布与状态自动检查](docs/release/verification.md) 与 [发布打包指南](docs/release/packaging.md)。

## 仓库结构

```
crates/
├── sift-core/       领域模型：目录树、名称 interner、字节记账、删除策略
├── sift-platform/   系统能力：卷枚举、目录批量读取、回收站、文件系统监听
├── sift-scan/       扫描引擎：优先级调度、内存预算、事件流
├── sift-analyze/    智能分析：候选规则、判定器契约、隐私路由、习惯挖掘
├── sift-apps/       环境清单：应用、包管理器、项目与维护建议
├── sift-store/      本地持久化：索引/日志、结论缓存、可清理清单、决策日志、设置
└── sift-monitor/    后台监控：阈值策略、安全自动清理
src/                 Svelte 5 前端（视图、组件、IPC 封装、八语言字典）
src-tauri/           Tauri 适配层（命令注册、事件翻译、托盘与调度）
docs/
├── product/          产品说明（中英文）
├── architecture/     分层、数据流与关键设计决策
├── release/          打包、验证与各版本发布说明
├── perf/             启动与稳态内存测量
└── screenshots/      README 使用的产品界面截图（合成数据）
scripts/             发布检查、扫描回归与性能/验证脚本
```

更多文档：

- [软件说明（中文）](docs/product/description.zh.md) · [Product description (English)](docs/product/description.en.md)
- [架构说明](docs/architecture/overview.md) · [快速磁盘扫描调研](docs/research/fast-disk-scan.md)
- [发布与状态自动检查](docs/release/verification.md) · [发布打包指南](docs/release/packaging.md)
- [变更日志](CHANGELOG.md) · [v1.0.0 发布说明](docs/release/v1.0.0/github-release.zh.md)

## 贡献与问题反馈

欢迎提交 Issue 与 Pull Request。提交前请：

- 先搜索是否已有相同问题；Bug 报告请包含操作系统与版本、复现步骤、期望与实际结果、相关日志或截图（请先移除真实路径、文件名、API Key 等隐私信息）；
- 保持改动聚焦，说明问题背景与验证方式；涉及扫描、清理、权限或持久化逻辑的改动请补充或更新测试；
- 在本地运行上文的检查命令，并确保 PR 的 `release-readiness` 与 `build` 检查通过；
- 不要提交本地路径、截图中的个人信息、API Key 或构建产物。

涉及安全或隐私的问题，请避免在公开 Issue 中附带敏感文件内容或密钥，先描述影响范围与复现条件。

## 许可证

本项目采用 [MIT License](LICENSE) 开源，版权归 `Copyright (c) 2026 Fancy2110` 所有。你可以在遵守 MIT 许可证条款的前提下自由使用、修改、分发与再许可。第三方依赖遵循各自的许可证。
