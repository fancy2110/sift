# 发布与状态自动检查（Release / Status Checks）

面向协调者、发版人和 CI 的确定性检查工具，不依赖模型逐项自查，也不重复
运行昂贵构建。脚本只使用 Python 标准库 + `git` / `gh`。

- 脚本：`scripts/check-release.py`
- 离线自测：`scripts/tests/test_check_release.py`
- PR 门禁 workflow：`.github/workflows/release-check.yml`
- 发布 workflow：`.github/workflows/release.yml`（`preflight` + `verify` job）

## 最小命令（协调者）

默认输出固定短行，只给关键结论与失败详情；加 `--json` 输出单行紧凑 JSON。
退出码直接用于判断是否通过、是否仍在运行或是否失败：

```bash
python3 scripts/check-release.py readiness                    # 发布就绪（版本 + CHANGELOG + notes）
python3 scripts/check-release.py checks --pr 191              # PR 必需 check 状态
python3 scripts/check-release.py release --tag v0.6.5         # tag / GitHub Release / 资产 / checksum / workflow run
python3 scripts/check-release.py checks --pr 191 --json; echo "exit=$?"
```

只读说明：`checks` 与 `release` 只读取 GitHub 与本地 git 数据，不会修改
PR、tag、Release 或 workflow 状态。

## 子命令

### `version`

读取仓库全部版本来源并校验一致：

- `Cargo.toml` 的 `[workspace.package].version`
- `package.json` 的 `version`
- `src-tauri/tauri.conf.json` 的 `version`
- workspace 成员 `Cargo.toml`（若写死 `version = "..."` 会成为独立来源；
  正常应使用 `version.workspace = true`）
- `Cargo.lock` 中所有 workspace 包（`sift`、`sift-*`）的 `version`

`design/package.json` 属于独立的设计交付包（版本 `0.1.0`），不参与应用发布
版本校验。

```bash
python3 scripts/check-release.py version
python3 scripts/check-release.py version --target 0.6.5
python3 scripts/check-release.py version --tag v0.6.5   # 读取 tag 树里的版本文件
python3 scripts/check-release.py version --ref HEAD
```

不一致时会列出具体文件与值，例如
`FAIL version mismatch package.json=0.6.4 expected=0.6.5`。

### `readiness`

PR 到 `main` 与发布 tag 前的快速就绪门禁，不构建、不跑测试：

1. `version` 全部一致；
2. `CHANGELOG.md` 存在 `## [<version>]` 小节；
3. `docs/release/v<version>/github-release.en.md` 与
   `docs/release/v<version>/github-release.zh.md` 存在且非空。

```bash
python3 scripts/check-release.py readiness
python3 scripts/check-release.py readiness --tag v0.6.5
```

### `checks`

查询 PR 或 commit 的必需 CI check；输出每个 check 的名称、状态、结论、链接。

```bash
python3 scripts/check-release.py checks --pr 191
python3 scripts/check-release.py checks --commit <sha>
python3 scripts/check-release.py checks --pr 191 --required build,release-readiness
python3 scripts/check-release.py checks --pr 191 --required build
```

- 默认必需 check：`build`（`windows.yml` 的 `build`）与
  `release-readiness`（`release-check.yml` 的 job）。
- `--required` 可覆盖必需列表；`--required ''` 表示不检查缺失。
- 也可以读取 commit status API（`status.json` 对应状态），并统一成同一套
  pending/failed 语义。
- 任一已报告 check 处于 pending/in_progress → 退出码 `2`；
  任一 check 失败，或缺失必需 check → 退出码 `1`。

### `release`

对指定 tag 校验：tag 存在并指向 commit、tag 树内版本与 tag 一致、GitHub
Release 存在、发布说明、资产清单、可获得的 checksum 校验、对应发布 workflow
run 状态。

```bash
python3 scripts/check-release.py release --tag v0.6.5
python3 scripts/check-release.py release --tag v0.6.5 --allow-draft
python3 scripts/check-release.py release --tag v0.6.5 --commit <sha>
python3 scripts/check-release.py release --tag v0.6.5 --json
```

- 发布说明：`docs/release/v<version>/github-release.{en,zh}.md` 在 tag 树中
  都存在且非空，或 GitHub Release body 非空；两者全无则失败。
- 预期资产与 `.github/workflows/release.yml` 保持一致：
  `Sift_<ver>_aarch64.dmg`、`Sift_aarch64.app.tar.gz`、
  `Sift_<ver>_x64-setup.exe`、`Sift_<ver>_amd64.deb`、
  `Sift_<ver>_amd64.AppImage`，以及
  `SHA256SUMS-macos.txt` / `SHA256SUMS-windows.txt` / `SHA256SUMS-linux.txt`。
- checksum：解析每个 `SHA256SUMS-<platform>.txt`，校验格式、覆盖对应平台
  资产、并优先与 GitHub 资产 `digest`（`sha256:...`）交叉校验，无需下载大
  安装包。checksum 文件缺失会明确标注
  `not_provided=...` 并使发布检查失败；若资产没有服务端 digest，则计入
  `unverified` 并在输出中标注，不假装已验证。
- workflow run：匹配 `release.yml` 中该 tag 的 run；`completed` +
  `success` 才算通过；运行中为 `PENDING`（退出码 2），失败为 `FAIL`
  （退出码 1）。在发布 workflow 自身的 `verify` job 内使用
  `--skip-workflow-run`（也支持 `GITHUB_RUN_ID` 识别当前 run 为 self）。
- 草稿 Release：默认视为 `PENDING`（等待人工 Publish，退出码 2）；
  `--allow-draft` 用于发布前/CI 草稿资产核验；已发布 Release 才默认通过。

## 退出码

| 退出码 | 含义 | 典型场景 |
|---|---|---|
| `0` | 通过 | 版本一致；必需 checks 全部 success；release 已发布且资产/checksum/workflow 正常 |
| `1` | 失败 | 版本不一致；check 失败或缺失必需 check；tag/Release 缺失；资产缺失或状态异常；发布说明缺失；checksum 缺失/不匹配；release workflow run 失败 |
| `2` | 仍在运行 / 待人工动作 | check 为 queued/in_progress/pending；release workflow 尚未完成；Release 仍是 draft 等待 Publish |
| `3` | 工具/用法/运行错误 | 参数错误、`git`/`gh` 不可用、未认证、网络错误、mock fixture 缺失 |

失败与 pending 会同时出现时，优先返回失败（`1`）。默认输出行前缀对应
`OK` / `FAIL` / `PENDING` / `SKIP`。

## 本地与 CI 如何运行

本地需要 `git`，以及用于 GitHub 查询的已登录 `gh`（`gh auth status`）：

```bash
gh auth status
python3 scripts/check-release.py readiness
python3 scripts/check-release.py checks --pr 191
python3 scripts/check-release.py release --tag v0.6.5
```

CI / Actions 中不硬编码任何本地凭据，统一使用 `GH_TOKEN: ${{ github.token }}`：

- `release-check.yml`（PR 到 `main`）：job `release-readiness` 只跑
  `readiness` 和脚本离线自测，秒级完成；构建与测试继续复用现有
  `windows.yml` 的 `build` 结果，不重复跑 cargo/pnpm。
- `release.yml`：
  - `preflight` job 在昂贵构建前校验 tag/版本/CHANGELOG/release notes 与脚本自测；
  - `build` matrix 保留原三平台构建、测试、签名、checksum 生成与 draft 上传；
  - `verify` job 在 matrix 全部完成后用 `release --tag <tag> --allow-draft --skip-workflow-run`
    校验版本、tag、发布说明、资产清单与 checksum；任一不通过都会让 workflow 明确失败。
  - 不改变现有产物命名、checksum 文件名与“草稿 Release 人工核对后 Publish”的发布方式。

> 仓库当前未启用 `main` 分支保护（ruleset 为 disabled）；`release-check.yml`
> 与 `windows.yml` 会生成 check run，但合并拦截还应在 GitHub 分支保护中把
> `build` 与 `release-readiness` 设为 required status checks，或在合并前用
> `python3 scripts/check-release.py checks --pr <N>` 判定。

发布前/后核验流程：

1. **发布 PR 合并前**：`readiness` 与 `checks --pr <N>`（默认要求
   `build`、`release-readiness` 通过）；version bump PR 必须带 CHANGELOG 与
   中英文 release notes。
2. **打 tag / 发布中**：`release.yml` 的 `preflight` → `build` → `verify`
   依次把关；可本地用 `checks --commit <tag-commit>` 查看所需 checks。
3. **Publish 前**：`release --tag vX.Y.Z --allow-draft` 可核验草稿资产与
   checksum；默认命令会因 draft 返回 `2`。
4. **Publish 后**：`release --tag vX.Y.Z` 返回 `0` 才表示 tag、已发布
   Release、发布说明、资产、checksum 与 release workflow run 全部核验通过。

离线自测（不调用网络，使用本地 mock JSON fixture）：

```bash
python3 -m unittest discover -s scripts/tests -p 'test_*.py'
```

覆盖：版本不一致、tag 树读取、CHANGELOG/release notes 缺失、PR check
成功/失败/pending/缺失必需 check、release 缺失/资产缺失/checksum 未提供/
checksum 不匹配/发布说明缺失/workflow run 失败或运行中/草稿与 `--allow-draft`、
参数错误退出码 `3`。
