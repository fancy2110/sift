# #332 Sift 进程 18.76 GB 内存占用排查与优化

## 结论摘要

安装包 `/Applications/Sift.app` 的 `Info.plist` 为 `com.sift.app` / `1.0.0 (1.0.0)`，可执行文件修改时间 2026-12-24 23:21，二进制中没有 `quick_locations`（#310 新增），因此它早于 #310/#309/#301/#315，大致是 v1.0.0（`2ccb818`，12-23）到 `a52609e`（12-24 19:36）之间的 main。当前 HEAD（`9a4ada3`，12-25 19:24）仍存在引发本次高占用的两处代码缺陷，已在本地修复。

仓库历史里 `wt-mem500-b1-sqlite`、`wt-mem500-b2-frontend`、`wt-mem500-b3-finish`、`wt-scan-memory-core`、`wt-scan-memory-frontend` 全部是 HEAD 的祖先，item 138 的结论（正常扫描稳态 <500 MiB、SQLite spill、前端有界浏览缓存）已合入 main。所以 18.76 GB 不是正常大扫描占用或前次内存优化遗漏，而是异常放大。

本次 18 GB 高占用的真实根因是两个代码缺陷叠加一个 WebKit 行为：

1. **真实 17 GB 不是 Rust 堆，而是 WKWebView 共享内存 VM 对象泄漏。** 进程的 malloc zone 合计只有约 2.2 GB（其中已分配仅约 0.53 GB）；17.3 GB 位于 `owned unmapped`（3954 个 region，每个 4528–4576 KiB，合计约 17.6 GB），即已压缩/换出的 owned physical footprint。现场没有属于 Sift 的 `WebContent` 进程（只有 46 小时前启动的 GPU/Networking helper），但主线程仍在持续调用 `evaluateJavaScript`，sample 栈里可见 `CFStringCreateDecodeByteStream`、`IPC::TransferString::createCopy` 与 `WebCore::SharedMemoryHandle::createCopy`。当 WebContent 不存在时，wry/Tauri 忽略 `evaluateJavaScript` 的错误，超过约 16 KiB 的脚本会为每次调用永久泄漏一个等大的 `SharedMemory` VM 对象。独立 WKWebView 复现：终止自己的 WebContent 后，5 次 4.5 MiB 脚本调用产生 5 个 region、23 MB `owned unmapped`，25 秒后仍不释放；200 次 64 字节小脚本不泄漏。3954 × ~4.5 MiB 与 Sift 现场的数字和尺寸分布完全吻合。
2. **4.5 MB 级事件载荷来自无界的 `scope.rejected`。** 每次 `fs://revision` 和每次 `scan_subscription` 快照都携带 `ScopeStatus.rejected` 的完整路径列表；`FolderIndex::rejected` 是一个没有上限的 `HashSet`，长期 watcher 审计会在实时文件系统上不断把读取失败/瞬时消失/非 UTF-8 等目录加进去，而 `rejected_under()` 每次都为所有路径 clone 一份。实测 5000 条 rejected 的 `fs://revision` JSON 为 495,223 字节（约 99 B/路径），40000 条约 4.0 MB，约 4.2–4.5 万条正好对应泄漏对象统一的 ~4.5 MiB 尺寸。即使前端存活，每秒级事件携带数 MB JSON 也会拖慢 WebView；WebContent 一旦死亡，每次 emit 都变成一次永久泄漏。
3. **持续触发源是 watcher 全树审计无法收敛。** `watch_job` 的周期审计在单次全树遍历超过周期（`epoch != 0` 为 120 s，layered 为 15 s）时，`requested` 会把 `again` 置真；审计队列清空后 `again && audit.is_empty()` 立刻再启动一轮，并且每轮重新把 root/focus 插回 pending。合成 1561 目录测试中（把周期钩子加速到 20 ms），30 秒跑了 234 轮（约 7.8 轮/秒），且因为队列始终被重新填充，永远不会发布 `stale=false` 的干净 revision。用户 PID 85820 运行 46.6 小时累计 CPU 3069 分钟（约 96% 单核持续），`watch` 线程累计 699 分钟 user + 131 分钟 system，`sift-folder-db` 线程累计 804 分钟 system；热栈是 `lstat`、`read_entries` 和 SQLite `pread`。这同时解释了 41 线程/470 Ports 中的持续活动：`Ports` 是 Mach port 数（`lsof -i` 无网络监听），不是网络连接或句柄泄漏；线程数 41–44 也是 Tauri/WebKit 常驻线程。

现场进程没有被重启、暂停或附加调试器；安装包、用户 Store/数据库和 `/Applications/Sift.app` 均未改动。排障期间该进程的 owned-unmapped 从 17.3 GB 缓慢降到约 14 GB（21:56 → 22:56），说明部分挂起对象会被 WebKit/内核延时回收，但当前仍约 15–18 GB footprint、~100% 单核 CPU；需要用户重启应用加载修复后才生效。

## 证据

所有原始采样和复现日志在忽略目录 `target/memory332/`（不提交）：

| 文件 | 内容 |
| --- | --- |
| `vmmap-summary.txt`, `vmmap-full.txt`, `footprint.txt`, `fp85820.json` | 现场 PID 85820：footprint 18.3 GB，peak 63.7 GB；`owned unmapped` 17.3 GB / 3969 regions，region 大小分布 `{4576K:1512, 4560K:1872, 4544K:569, 4528K:1}`；Malloc 合计约 2.2 GB；所有 owned-unmapped region 几乎全部 swapped/compressed。 |
| `sample.txt`, `sample2.txt` | 主线程（多数空闲）与热线程栈：`Thread_16101785`（`subscribe` 启动的 watcher 线程）在 `lstat`/哈希/SQLite 查询；`sift-folder-db` 在 `pread`；主线程 runloop observer 内 `evaluateJavaScript` → `IPC::TransferString::createCopy` → `WebCore::SharedMemoryHandle::createCopy`。 |
| `growth60.txt`, `growth.txt` | 现场进程 footprint 随时间的采样；内存主要停留在 `owned unmapped`，缓慢下降。 |
| `webkit-dead-webcontent-leak.txt`, `repro_webkit_eval_leak.sh`, `wk_mem3.m` | 独立 WKWebView 复现：杀死自己的 WebContent 后 5×4.5 MiB `evaluateJavaScript` 产生 5 个 region/23 MB `owned unmapped`，25 秒后仍在；`wk_mem3` 另做过 20×1 MiB（+20 MB，60 秒仍在）和 200×64 B（无泄漏）。阈值测试：8 KiB 及以下不共享内存泄漏，16 KiB 起泄漏（`SharedMemory` 大小约为脚本 + 固定开销）。 |
| `before-fix-probe.log`, `after-fix-probe.log` | 同规模合成树（1561 目录）修复前后对比：before 30 s 内 234 轮审计、1807 events、无干净 revision；after 5 s 内 `passes=1`、第一条干净 revision 约 306 ms、共 2 个事件、最大载荷 156 B。scope 5000 rejected JSON：495,223 B → 4,463 B（约 111 倍下降）。 |
| `sample-webcontent.txt` | 现场另一个进程 25234（`com.apple.textunderstandingd` 的 WebContent，12 h 起）的采样；确认它不是 Sift 的 WebContent，Sift 的 WebContent 确实不存在。 |

版本与环境证据：

- `/Applications/Sift.app/Contents/Info.plist`：`CFBundleIdentifier=com.sift.app`，`CFBundleShortVersionString=1.0.0`，`CFBundleVersion=1.0.0`；可执行文件 mtime `2026-12-24 23:21:39`，`strings` 无 `quick_locations`、无 #315 新字符串；仓库 HEAD `9a4ada3` 提交时间 `2026-12-25 19:24`。因此安装包不含 #301/#309/#310/#315。
- `ps -o` 现场：PID 85820，启动 12-24 23:23，累计 CPU 3069 分钟 / 运行 46.6 小时（~96% 单核）；RSS 约 0.5–0.6 GB（不能代表 footprint）；`top`/`footprint` 的 Memory 才是 18 GB 口径。
- `lsof -p 85820 -i` 无结果；`lsof -p 85820` 仅 75 个 fd；Ports 470 为 Mach ports。
- Sift 的 WebKit helper：`com.apple.WebKit.GPU+sift` 与 `com.apple.WebKit.Networking`（PID 85827/85829，启动时间与 Sift 相同）仍在；没有与 Sift 同时启动的 `com.apple.WebKit.WebContent`。`log show` 没有找到对应崩溃报告（`~/Library/Logs/DiagnosticReports` 无 Sift/WebContent 崩溃记录），无法确认其死亡原因（可能是内存压力/WebKit 回收/崩溃）。

## 修复内容

1. **watcher 周期验证改为有界增量 watchdog（CPU / 持续事件）** — `src-tauri/src/watcher.rs`
   - 显式请求（`state.audit`、`stale`/溢出、`cold` 校验、`request_audit`）仍执行完整审计并保持原有 `audit_unknown`/`stale`/revision 语义与测试。
   - 周期定时器（`audit_period` 120 s / layered 15 s）不再在一次审计进行中设置 `again`、不再重插 root/focus，也不会立刻重启一轮；`epoch != 0` 时改为独立的 `WatchdogTraversal` 可恢复 DFS：每帧保存目录与 `next` 游标，子项按块入缓冲，全局缓冲与单次扩展均严格 ≤ `WATCHDOG_QUEUE_CAP=65536`，每周期最多处理 `WATCHDOG_SLICE=16` 个目录、间隔 `WATCHDOG_PACE=500 ms`，不标记整树 unknown/stale、不持续发 `fs://stale`，只在真正发现变化时走正常 reconcile/revision。`epoch == 0` 保持原先只验证 root/focus 的轻量路径。
   - **F1 修复（独立验收发现）**：原 BFS 在 frontier 达到 cap 后丢弃弹出目录的子项且下一周期按确定性顺序重跑，导致 >65536 的子目录永久 skipped，且单次 extend 可超 cap。现游标在队列满时不丢弃未展开子项，跨切片/周期持续覆盖全树。新增测试 `watchdog_traversal_is_bounded_fair_and_covers_deep_tree`（小 cap 7、宽/深树两周期全访问）、`watchdog_traversal_covers_70000_child_frontier_without_skipping_grandchildren`（70000 子目录+70000 孙目录，队列峰值 ≤65536、140001 节点全部访问、root 游标续读 ≥2 次，0.22 s）；保留 `watchdog_period_makes_progress_without_restarting_or_pinning_audit` 验证显式轮次不重启、不重复发 `fs://stale`、深层变化仍发现；`deep_change_latency` ignored 通过。
2. **rejected 摘要与有界事件载荷（内存放大 / 前端负载）** — `crates/sift-store/src/folders.rs`、`src-tauri/src/watcher.rs`、`src-tauri/src/analyze.rs`、`src/lib/{ipc.ts,store.svelte.ts}`
   - `FolderIndex` 新增 `rejected_summary_under`：一次遍历给出 `count`、最多 64 条且 **JSON 序列化后**总字节 ≤4096 的 `sample`、`truncated`、与顺序无关的 `digest`；新增 `has_rejected_under` 避免 `cleanup_scope_verified` 为判空克隆全部 rejected。
   - `ScopeStatus` 增加 `rejectedCount`、`rejectedTruncated`、`rejectedDigest`（保留 `rejected` 样本）。前端计数/受限判断用 `rejectedCount`；`observeScope` 用 digest 变化检测拒绝集变化（兼容旧 mock 只有 `rejected` 的回退）；截断时保守保留待授权卡片；`onlySkippedUnread` 在截断时返回 false；`scanSubscription` / `fs://revision` 因此始终为小载荷。
   - **F2 修复（独立验收发现）**：原预算按原始 path 字节，5000 条含 0x01 控制字符路径 raw 4018 B 但 JSON 19027 B。现逐条用 `serde_json::to_string` 实际编码长度累计（包含引号/反斜杠/控制字符/Unicode 转义），保证 scope JSON 始终 <16 KiB；count、truncated、digest 语义不变。
   - 回归测试：`scope_payload_stays_bounded_with_many_rejected_paths`、`scope_payload_stays_bounded_with_escaped_control_paths`（5000 条控制字符/引号/反斜杠路径 <16 KiB）、`rejected_summary_is_bounded_order_independent_and_change_sensitive`、`rejected_summary_bounds_json_after_escapes_for_many_control_paths`（控制字符/引号反斜杠/Unicode 三组 5000 条，序列化样本 ≤4096 B、scope <16 KiB、digest 顺序无关且变化敏感）。
   - R3 回归：新增 `scripts/rejected-summary.cjs`，用生产包 + 合成 IPC 验证截断时保留权限卡且新卡可进入、跳过路径时 `onlySkippedUnread=false`（显示系统保护说明）、digest 变化使分析过期、空样本但 `rejectedCount>0` 仍保持受限且清理按钮禁用、旧 mock 无新字段时走旧回退逻辑。
3. **WebView 死亡时停止事件发射** — 新增 `src-tauri/src/events.rs`，替换 Sift 全部 17 处 `app.emit`
   - 用极小脚本 `"1"` + callback 探测主 WebView：存活返回非空结果，死亡返回空/错误；连续 2 次空响应判定死亡，超时按“忙碌仍存活”处理；恢复返回后重新放行。R2 将首探延迟 5s→1s、间隔 2s→1s、超时 3s→2s，死亡静默窗口由约 10s 缩短到约 2s（忙碌超时不会误杀）。脚本远低于 16 KiB 共享内存阈值（实测小脚本不泄漏），死亡时为每次 emit 省掉一个共享内存对象。`alive` 判定的纯状态机有单元测试 `liveness_marks_dead_after_two_misses_and_recovers`、`liveness_timeout_keeps_alive_and_single_miss_recovers`。
   - R1 评估：Tauri 3.0.0-alpha.2 的异步命令响应在 `ipc/protocol.rs` 内部通过 `webview.eval` 发送，应用层无安全 hook 可逐一限长/拦截；WebContent 死亡后前端无法再发新命令，因此只可能残留单次在途 >16 KiB 响应对象（非持续 GB 级泄漏）。未盲改 Tauri 协议，已在 `events.rs` 模块注释和报告记录为已知边界。
   - 说明：未用真实 Tauri 窗口触发 WebContent 死亡做端到端验收；独立 WKWebView 已验证 `"1"` 返回非空、`void 0` 返回 nil（所以 probe 不能用 `void 0`）以及死亡后的错误回调路径。

## 验证

| 命令 / 测试 | 结果 |
| --- | --- |
| `cargo test --workspace --locked` | **523 passed, 0 failed, 12 ignored**（在 3998ffd 的 518 项上追加 5 项：watcher 3、events 1、store 1）；日志 `target/memory332/fix-cargo-test.log` |
| `cargo check -p sift --locked` | 通过（`target/memory332` 未跟踪） |
| ignored watcher 测试 | `audit_cold_unchanged_then_same_size_replace`、`cold_browse_cost`、`deep_change_latency` 单独运行通过；其余 ignored 项未因本次改动改变，未重跑全部（日志 `target/memory332/fix-ignored-*.log`） |
| `pnpm check` | 0 error / 0 warning，八语 639 键一致 |
| `pnpm build` | 通过；Vite 仍提示主 chunk 581.82 kB > 500 kB（既有提示） |
| JS 回归（隔离 `playwright-core@1.66.1` + 无头 Chrome，`NODE_PATH=target/memory332/pw/node_modules`） | `scan-restore`、`scan-feedback`、`scan-switch`、`smart-scan-status`、`cleanup-review`、`scan-regression`、`rejected-summary` 全部退出 0；日志 `target/memory332/fix-js-*.log` |
| `git diff --check` | 通过 |

## 风险、未验证与待 owner 决策

- **运行中的 PID 85820 未重启**：它仍持有当前约 15 GB 的 occupied footprint 并继续占用约 1 个核；修复需重新构建/安装并重启应用后才生效。本次未打包、未替换 `/Applications/Sift.app`、未推送/合并/发布。
- **WebContent 为什么会退出未证实**：现场没有崩溃报告；可能是系统内存压力、WebKit 空闲/后台回收或此前大扫描导致。liveness 守卫只保证死亡后不再继续泄漏，不能阻止死亡本身。建议后续在窗口长期隐藏/后台时考虑暂停或降频 watcher 审计，并检查大扫描/大事件期间的 WebContent 内存。
- **WebKit 泄漏机理是外部行为**：已在独立 WKWebView 复现（macOS 27.3.1 / WebKit 22626），但未在 Sift 真实 Tauri 构建上观察 probe 阻止泄漏的端到端数字；需要原生实机验收。当前修复把事件载荷压到 16 KiB 阈值以下（除扫描批次等大事件外），并用 probe 兜底扫描批次等大载荷。
- **rejected 集合本身未做清理策略变更**：为保持 #309 的完整性/安全语义，没有改动哪些读取失败算 rejected；它仍可能随长期极端文件系统抖动增长（但不再放大为 MB 级事件，且 `has_rejected_under` 避免克隆）。更彻底的做法需产品决策：区分 vanished/权限错误、持久化裁剪/过期、给权限卡片路径优先保留摘要。截断时前端保守保留待授权卡片（本地 grant/skip 仍会移除），外部恢复需下一次未截断 scope 或重启刷新。
- **R1 异步 IPC 命令响应**：Tauri 协议内部通过 `webview.eval` 发送响应，无法从应用层安全按大小拦截；WebContent 死亡后不再有新命令，最坏只是死亡瞬间一个在途 >16 KiB 响应产生单次残留，不是持续泄漏。已保留源码证据并记录边界，未改 Tauri/wry 内部实现。
- **R4 证据 region 数**：现场 `vmmap-summary.txt`、`vmmap-full.txt`、`fp85820.json` 的 region 数（3969/3954/3599）来自不同采样时刻；不影响泄漏结论，文档按采样时点标注。
- **显式全树审计**仍是一次完整 BFS（用户触发/焦点/溢出/权限刷新时），超大卷一次可能需要较长时间；本次只消除了周期重启死循环与周期性全树扫描，未把显式审计改为断点续跑/时间预算（避免改变 #309 的正确性语义）。
- **平台边界**：未在 Windows/Linux 实机验证；watchdog/scope 修复跨平台，liveness probe 面向 macOS WKWebView（其他平台 wry 使用不同 IPC，probe 成功/超时判定仍保守，不会误杀正常事件）。
- **未测真实清理/真实系统目录扫描**：全部复现使用合成目录/Store 和隔离 WKWebView harness；未扫描或修改真实用户数据。
