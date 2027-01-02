# Sift #426 · SQLite 目录索引 v6 与扫描日志回收

2027-01-02，分支 `fancy2110/sqlite-schema-v6`，已变基至 `a48f1cd`。按最新决定，升级时清空可重建的扫描数据。**首次打开得到 28 KiB 的空索引，下一次正常扫描重新建立目录和大小。** 不在启动时强制扫描整卷。等量装载实验中，v6 压实后占 563.01 MiB，比 v5 节省 875.89 MiB（60.87%）。

## 变基复核与开发版启动

- 原提交 `7fb6901` 和 `194c0ad` 分别重放为 `bed241e` 和 `8fcd1ca`。唯一冲突是本文件顶部的报告顺序，已保留 #424 和 #426。与原基线 `dd4e27e` 对比，重放前后的代码补丁一致。`main` 的清理准入、监听与界面变更全部保留。后续只补充启动测试及本节报告。
- `a48f1cd` 只支持目录库 v5，遇到更高版本会记录错误并尝试删除重建。仅凭该日志无法判断实际 v6 布局。**对于本次验证的两种布局，退出旧版进程并使用此分支的 v6 构建重启 GUI，预计可正常打开索引，无需手动删除文件。** 不应同时运行 v5 和 v6。未读取真实数据库，未重启开发应用或验证原生窗口。
- 在隔离的 `HOME` 下按 `7fb6901` 建表语句构造旧版 v6。不同进程调用 GUI 服务使用的 `Store::open_default()`，均无警告并启用 SQLite。首次打开后节点、大小、监听和元数据行数由 1/1/1/2 变为 0/0/0/0，旧拒绝失效。空库重开并提交合成扫描后，再次打开保持修订号 1、大小 4,096 字节和新拒绝标记。重置后的 `schema_version` 保持 19，`user_version` 始终为 6，各次 `integrity_check` 均为 `ok`。七份 JSON 的字节和修改时间不变。新增回归测试还核对了保留决定和自动清理批准。
- `cargo test --workspace --locked` 通过 560 项，失败 0 项，默认忽略 15 项。另跑 12 项迁移及日志相关测试、4 项监听与浏览探针，均通过。`cargo check --workspace --locked`、`cargo build --locked -p sift`、`pnpm check`、`pnpm build` 和 `git diff --check` 通过。Svelte 零错误、零警告，Vite 仍提示主分块 584.48 kB。模拟 IPC 的 `manual-clean-unscanned`、`cleanup-review`、`rejected-summary`、`scan-restore`、`scan-switch`、`scan-regression` 六项界面检查通过，覆盖空闲快照先到时仍需拦截目标子树的实时变化。

## 验收标准与数据边界

- 新建库和旧版重置得到相同的 v6。建表、删除旧表和写版本在同一事务内完成。重开已用的 v6 保留新扫描结果。更高版本拒绝打开，锁冲突和重建失败不得触发删库。
- 用户选择、自动清理批准、设置、例程与忽略建议、清理历史分别保存在 `decisions.json`、`cleanable.json`、`settings.json`、`routines.json` 和 `history.json`。分析结论和环境记录另存于 `verdicts.json` 和 `environment.json`。重建不改这些文件。合成测试核对保留决定在重开后可用，决定文件逐字节一致。
- SQLite 保存扫描树、大小、签名、扫描范围和修订号、监听列表、拒绝路径及扫描过程记录。`live.rejected` 记录扫描遇到的不可读路径，随旧扫描的验证依据一同失效。重扫后新拒绝仍阻止冲突路径清理，未知大小与已确认的零值有别。既有手动审查与自动清理准入规则不变。`nodes.purpose` 虽有写入接口，但仓库里只有测试调用 `set_purpose`，副本中非空值为 0。应用分析用的用途随结论另存。外部工具若曾只在旧索引写入用途，该值会随旧索引清除。
- 扫描日志每次打开时清空所有旧根及孤立记录，当前会话可读。可用的目录索引即使为空也删除过时的 `tree.snapshot.gz`，避免把失效的大小重新导入。合成扫描、浏览、清理及同等数据量下的字段和体积均须验证。

## 实现

- `entries` 用一个整数主键和唯一的路径索引定位每个目录。节点与大小共用一行，`is_dir` 或 `size` 为空表示对应记录尚不存在。`nodes`、`sizes` 是只读视图。父子关系按 `parent_id` 索引，父目录尚未入库时用 `parent_path` 及部分索引。路径唯一索引仍存一份查找键。`live` 与 `meta` 使用 `WITHOUT ROWID`。
- 打开旧库时用 `BEGIN IMMEDIATE` 获取写锁，再次检查版本，随后替换旧表并提交 `user_version=6`。早期试验版的分表 v6 也重置。提交后对空库回收空闲页并截断 WAL。回收中断不会混用两种布局，后续空闲维护可按阈值重试。普通扫描、分页更新、监听、祖先重算、子树删除和范围清理均写入共享表，撤销大小时同时清除旧签名和验证标记。
- `scan-journal.sqlite` 没有支持跨启动恢复的连续事件游标。打开时在单独事务中清空 `dirs` 和 `scans`，失败则使用普通扫描。后台写入线程在处理新请求之前回收文件，超过 64 KiB 时执行 `VACUUM`。

## 变基前的副本实测

本轮只使用合成数据和 `/tmp/sift-425-accept-live` 的独立临时副本，未连接用户数据库或运行开发应用。下表区分实际升级和容量实验。容量实验仅在临时库中用 SQL 装入与 v5 相同的逻辑记录，便于隔离布局变化。产品不复制旧行。实际重扫后的大小会随扫描范围、路径和写入顺序变化。

| 指标 | v5 副本 | 打开并重置 | v6 等量装载并压实 |
| --- | ---: | ---: | ---: |
| 主文件字节 | 1,508,794,368 | 28,672 | 590,360,576 |
| 4 KiB 页数 / 空闲页 | 368,358 / 0 | 7 / 0 | 144,131 / 0 |
| 节点 / 大小记录 | 1,770,445 / 1,752,924 | 0 / 0 | 1,770,445 / 1,752,924 |
| live 总数 / 其中拒绝行 | 18,632 / 17,605 | 0 / 0 | 18,632 / 17,605 |
| 修订号 | 2,061,384 | 0 | 2,061,384 |
| 根目录字节 / 直接子目录 | 966,945,828,864 / 15 | 未知 / 0 | 966,945,828,864 / 15 |
| 家目录字节 / 直接子目录 | 689,861,128,192 / 97 | 未知 / 0 | 689,861,128,192 / 97 |

- 首次打开耗时 640 毫秒。另一份副本在 WAL 达 32,992 字节时强制结束临时进程，检查仍为 v5，四张原表完整，`quick_check` 通过。重试耗时 418 毫秒，再开约 0.56 毫秒。两次重置后 `integrity_check` 均通过，WAL 为 0。日志从 59,097,088 字节、1 个根和 164,648 条目录记录缩至 24,576 字节，两表均空，完整性检查通过。
- 等量装载后、压实前占 642,682,880 字节（节省 57.40%）。压实后 `integrity_check` 通过，WAL 为 0。按路径对照父子边、目录标记、用途及所有大小字段，差异 0 行。`live` 和 `meta` 双向 `EXCEPT` 结果均为空。家目录后代节点 1,080,737 个，两库一致。
- 查询计划确认子目录及叶子查询使用父键和回退路径索引，大小点查使用唯一路径索引。对高频签名和大小点查复用预编译语句。最终等量库重开耗时 2.16 毫秒，1,000 次节点读取、1,000 次大小读取和 100 次家目录子项查询共 50.19 毫秒。

## 变基前的回归验证

- `scripts/scan-ab.py` 用分开的 debug 构建交替运行 v5 和 v6，`SCHEMA_A=5 PARENTS=100 ROUNDS=20`，合成 5,101 个目录和 5,000 个文件。总耗时中位数分别为首扫 94.98 → 94.54 毫秒、复扫 90.31 → 91.70 毫秒、修改文件后复扫 90.18 → 91.82 毫秒。每轮检查父子边、目录总大小和 v6 直接文件字节。此结果只代表本机合成样本。
- `cargo test --workspace --locked` 通过 556 项，失败 0 项，默认忽略 15 项。另跑 `scan_children_latency_probe`、`audit_cold_unchanged_then_same_size_replace`、`cold_browse_cost`、`deep_change_latency` 四项通过。覆盖并发打开、重建失败重试、重扫重开、拒绝时撤销大小、混合父子边、日志重置失败及旧快照清除。
- 额外的 4,100 目录监听测试在开发过程中三次等待完成事件超时。沿用原断言与 25 秒单次等待时限，复用预编译语句后单独复测通过（共 37.05 秒），再与另外三项串行复测也通过（四项共 46.83 秒）。此测试包含真实文件系统通知和后台节流，耗时有波动。
- `cargo check --workspace --locked`、`git diff --check`、`pnpm check`、`pnpm build` 通过。八种语言各 640 键，Svelte 零错误、零警告。Vite 提示主分块 583.94 kB。模拟 IPC 的 `scan-regression`、`scan-restore`、`rejected-summary`、`cleanup-review`、`manual-clean-unscanned` 五项界面检查通过。未做原生应用整卷重扫、物理断电、磁盘耗尽或跨平台验收。

---

# Sift #424 · pending Browse listings recover with backoff

2027-01-02，基于 `main 4d9ff46`。`list_dir_entries` 对 Stale/Missing FolderIndex listing 返回 `pending=true` 并排入 visible refresh；Browse 会先渲染快照行，同时将 `explorerRightLoading` 保持为 true。此前最多 12 次、每 300 ms 一次的重试停止后不清 loading，导致 pending 超过约 3.6 s 仍永久禁用 row actions。现在采用 300/600/1200/2400/4800 ms capped backoff 持续重试；只有 listing ready 才清除 loading，pending 期间继续拒绝队列操作，切换 Browse 路径会取消旧 timer 并重置 retry path。

回归在 `scripts/folder-add-idle.cjs`：模拟两次 pending 后 ready，验证按钮从 disabled 恢复；模拟持续 pending，验证仍 disabled；导航到新目录后验证原路径没有后续重试。验证：`pnpm check` 0 errors/warnings、`pnpm build` 通过（既有 large-chunk advisory）、定向 Playwright 脚本通过；`git diff --check` 通过。未运行后端测试（本补丁只改前端 retry 行为），未操作 live dev，也未访问或改动数据库/用户数据。

# Sift #424 · 未扫描时手动复核与文件监听并发

2027-01-02，分支 `fancy2110/cleanup-manual-live`，基线 `dd4e27e`。本次使用临时目录、内存 Store 和模拟 IPC，未操作运行中的 dev 窗口，未对用户文件执行清理。

## 复现与错误定位

- 在基线构建上运行扩展后的 `scripts/manual-clean-unscanned.cjs`。未扫描时打开三项复核，仅让父目录的监听版本从 0 推进到 2，执行按钮即被禁用。旧版 `store.matches` 比较完整快照，`CleanupReview` 会锁定失效状态。
- 重新打开后，旧版 `clean_paths` 的两处拒绝都返回 `home.scan.outdated`。第一处是 `manual_admitted` 检查到版本不匹配或监听仍在更新。第二处是 `overlaps_change` 把父目录的直接列表变化也算作冲突。临时夹具确认创建同级目录后，目标仍未变，旧的祖先判定为真。冷验证的基线差异单独存放，不会直接命中该判定。
- 现场“结果待核实”来自前端统一异常处理，缺少原请求的内部日志，无法唯一确定当次错误码或分支。隔离测试直接调用当前准入函数 `ReviewedBatch::manual_paths`，验证了版本不匹配、监听未稳定和目标子树变化均返回 `home.scan.outdated`。复核字段不符返回 `err.deleteNotConfirmed`，执行阶段的已知冲突返回 `err.scanNotReady`，指纹变化返回 `err.fingerprintChanged`。

## 修复与安全边界

- `store.svelte.ts` 和 `CleanupReview.svelte` 仅在扫描代次为 0 且全部项目为手动标记时允许版本更新。监听繁忙期间禁用执行并清除永久删除授权。提交前再次比对清单、设置和范围，并提交最新已观测版本。冷验证的过期导航票据不能认证当前目录。
- 订阅快照和实时事件分别记录版本。在 `fb47a6f` 上，快照先到会吞掉随后同版本的目标子目录变更，新增测试在等待按钮禁用处超时。补丁保留实时事件的处理机会，已验证整批被拦截且没有调用清理接口。
- `watcher.rs` 的空闲定时检查仍设置后端忙碌标记。缺少签名时仅对完整列表进行比较，未变化时不重写索引、不推进版本。真正的变更照常发布。`analyze.rs` 在锁外最多轮询等待 1.2 秒，随后在扫描锁内严格核对版本、代次和范围。提交后发生版本竞态仍拒绝。
- `folders.rs` 在未扫描手动模式下检查目标自身和子树，历史溢出时拒绝。受保护路径、拒绝分支、嵌套目标、应用包、对象身份、权限和指纹仍受检查。已有扫描的清理保留祖先冲突检查，自动建议仍受原有准入限制。
- 未扫描时的目录指纹仅描述目录对象，深层内容变化仍依赖监听覆盖。未做深层内容全量校验。回收站成功回执由模拟 IPC 验证，实际移除只发生在隔离的临时夹具中。

## 验证

- 在本工作树独立的 `target` 下运行 `cargo test --workspace --locked`，552 通过、15 忽略、0 失败。`pnpm check`、`pnpm build`、`git diff --check` 通过，构建仍有已有的大分块提示。
- Chrome 运行 15 个 Playwright 脚本，涵盖手动清理、已扫描复核、浏览、扫描恢复与切换、权限、设置、布局、性能和回放。录制回放时在临时副本中将旧的 `app.emit` 插桩位置对齐到现有的 `crate::events::emit`，并为录制进程提供隔离的 HOME 和三个模拟下载项。保留原回放脚本全部断言，未提交录制文件和工具副本。

# Sift #425 · 长期运行后 SQLite 数据库与表体积膨胀根因与修复

2027-01-01，分支 `fancy2110/sqlite-bloat`，基线 `main 7fadd0a`（Sift 1.0.2）。只读核对运行中 dev（PID 38598 / cargo-tauri 50947）与用户数据目录 `/Users/xiaocy/Library/Application Support/Sift`，未 kill、重启、修改、写入或触发 dev；所有查询/实验均在 `/tmp` 副本上进行。只本地提交，未 push、开 PR、合并、打标签或发布。

## 现场证据与根因（量化）

### 1. `folder-index.sqlite`：4.5 GiB 主文件 + 1.5 GiB WAL = 6.0 GiB

副本只读查询（`/tmp` 副本，2027-01-01 10:53 复制）：

- `page_count=1,188,636`、`page_size=4096`、`freelist_count=766,538`、`journal_mode=wal`、`auto_vacuum=0`、`user_version=5`、`meta`: `completed=1`、`revision=2061057`。`dbstat` 活跃页 422,097（约 1.6 GiB）：`nodes` 463 MB、`sizes` 331 MB、`sqlite_autoindex_nodes_1` 289 MB、`sqlite_autoindex_sizes_1` 281 MB、`nodes_parent` 258 MB、`live` 21 MB + 索引 2 MB。
- 行数：`nodes=1,771,286`（全部 `is_dir=1`、`purpose` 全空）、`sizes=1,754,443`、`live=23,374`（`rejected=1` 17,605；非拒绝且 `listing` 非空 5,576；`listing IS NULL` 的祖先占位 193）。
- **`nodes`/`sizes` 到 177 万/175 万行是“整卷 `/` 扫描”的当前范围数据，不是 watcher/多次扫描按路径累积**。路径分布：`/Users/*` 1,086,722、`/private/*` 365,410、`/System/*` 192,434、`/Applications/*` 83,320、`/Library/*` 27,697、`/opt/*` 13,330、`/usr/*` 2,350；根节点只有 `/` 一个。`sizes.at_ms` 有 1,744,461 行集中在 2026-12-31（上次完整 `/` 扫描），其余 8,952 行为更早（2026-12-30 4,105、12-23 2,797、`at_ms=0` 的迁移遗留 1,501 等，样本多为 `.Trash` 与旧工作树）。`nodes` 以 `path` 为主键 upsert，同一路径不会重复计数；`live` 只有 2.3 万行，且 5,576 条列表缓存平均约 2.9 KB（最大 450 KB，来自 `.Trash`/target/deps），不是 177 万行来源。
- 设计文档 `docs/perf/steady-state-memory.md` 明确按整卷 1.29M 目录实测索引约 1.2 GiB。当前 1.77M 目录活跃数据约 1.4 GiB（约 850 B/目录）与此一致，但比“只占很少空间”的预期大，原因是 schema 冗余：`nodes` 为 rowid 表 + `path TEXT PRIMARY KEY` 自动索引 + `parent` 全文 + `nodes_parent` 索引（同一路径/父路径存 4 份），`sizes` 又存 2 份 path；`nodes` 1010 MB + `sizes` 612 MB。
- **过期/孤儿/残留行**：从 `/` 递归可达节点 1,770,445，**841 个节点不可达**（438 个直接父缺失 + 后代；样本为 CMake `.cxx` 深层路径）；**678 条 `sizes` 无对应 node**；**17,605 条拒绝行**中约 1.67 万条来自 2026-12-24/25/30 的旧扫描（12-31 扫描只重报了 925 条，旧根/旧会话的拒绝路径从未清理）；5,576 条 `live` 列表缓存无 TTL/上限（`live` 表 21 MB）。
- **3.0 GB 空闲页（精准 2.92 GiB = 766,538 × 4 KiB，占主文件 64.5%）**：`folder_db` 只有写入/删除路径，**没有任何 VACUUM/回收**（`journal_sqlite` 有 `reclaim_after_complete`，`folder_db` 未移植）。历史删除来源包括：旧版本 `register_listing` 把文件条目也写入 `nodes/sizes`（`4a5414b` 2026-12-08 起改为只存目录；后续完整扫描按 `gone`/`delete_subtree` 删除旧文件行）、扫描/监听对消失或 untracked 子树执行 `delete_subtree`、`FolderIndex::clear()`，以及长期工作区/缓存目录大量增删。SQLite 把这些页留在 freelist，文件保持历史高水位 4.5 GiB。
- **WAL 1.5 GiB（1,579,331,992 B = 383,333 帧）**：解析副本 WAL 帧头，文件头当前 salt 仅对应最前面 88 帧（8 个提交），其后是以前周期的残留帧，其中两段大事务分别 104,787 帧（约 432 MB）与 277,380 帧（约 1.14 GB）。`ScanWrite::begin_scan` 用独立连接 `BEGIN IMMEDIATE` 后整次扫描只提交一次，`cache_size=-1024` 让脏页在提交前写入 WAL，因此一次 177 万目录整卷扫描就会产生约 1.1 GB 的 WAL；而 `folder_db` 正常路径从不执行 `wal_checkpoint(TRUNCATE)`/`journal_size_limit`（仅旧 dump 路径 `finish_dump` 有），autocheckpoint 只重置逻辑 WAL 不复位文件大小，所以物理 `-wal` 长期停在 1.5 GiB。另发现 `Msg::Signature`/`Msg::Rejected` 直接在 worker 的 `tx` 中查询后不提交，会留下长读快照，阻碍其他连接 checkpoint（已一并修复）。

### 2. `scan-journal.sqlite`：86 MB（实际 90,050,560 B）

- 现场 PM 记录“`dirs` 16,152 行占 63 MB”实为 `dbstat` **16,152 页**；实际 `dirs` 行数是 **263,914**（`/System/Volumes/Data` 164,648 + `/Users/xiaocy` 98,266），`scans` 2 行（两者 `running=1`，closed 各 47,494 / 31,016），WAL 0 B，freelist 0；主文件 86 MB 中 63 MB 是 `dirs` + 22 MB 索引。
- 根因：只有 `complete(root)` 删除**对应 root** 的行；开始新扫描/切换 root 不清理其它 root；`prune_open` 从未被调用；当前 `ScanJournal::restore_contiguous` 默认返回 `None`（SQLite 未实现连续事件游标），这些行实际不可恢复，只是残留。回收函数仅在 `complete` 后且主文件 > 100 MB 时 VACUUM，本文件 86 MB 未达阈值，也永远不会触发。

### 3. `tree.snapshot.gz`：175 MB（2026-12-06 05:38）

自 `6a696ac`（2026-12-10，索引始终 spilled）后，`snapshot_if_dirty` 在 spilled 时直接返回 `Ok(false)`，从未再写；`Store::open` 仅在 `folder-index` 没有任何行（首次迁移/索引损坏）时读取它。当前索引有 177 万行，启动不会读它，175 MB 是旧版本遗留的过期回退文件。

## 修复（最小、可迁移；schema 保持 v5，无需重建）

1. **`crates/sift-store/src/folder_db.rs`**
   - 后台空闲维护：worker 每 250 ms 检查一次空闲间隙，将回收放到独立连接线程（`sift-folder-db-maint`），读请求可继续（WAL 下并发读不受 VACUUM 阻塞）；写请求或新扫描通过 `InterruptHandle` 中断并等待维护退出（`preempt_and_wait`，最多 5 s），不阻塞扫描启动或普通写入。维护包括：
     - **范围清理**：记录扫描完成时的 `meta.root`/`scan_at`（`ScanWrite` 写入）；`root` 变化时删除不在 `root`、`root/` 子树及其祖先链中的 `nodes/sizes/live`；文件系统根 `/` 跳过范围删除。历史库无 `root` 时只在有唯一 parent-NULL 根节点时推断并持久化，避免误删。
     - **一次性结构清理（`prune_version=1`）**：删除无 node 的 `sizes`、父节点缺失的不可达子树（递归 CTE，先 `EXISTS` 检查跳过健康库）；后续扫描不再重复全表扫描。首次升级在当前大库删除 841 node / 1,519 size。
     - **缓存过期**：`live` 中非拒绝列表行按 24 h TTL 清理（列表是不可信缓存，过期后下次浏览/审计重读 OS）；`rejected=1` 行保留作为 #333 清理安全证据，只在扫描完成时删除本 root 下本次扫描未重报的旧拒绝行。
     - **WAL 回收**：`PRAGMA wal_checkpoint(TRUNCATE)`；`migrate_schema`、`begin_scan`、`finish_dump` 设置 `journal_size_limit=64 MiB`；同时修复 `Msg::Signature`/`Msg::Rejected` 走 `read_answer!`（提交后查询），不再留下长读快照。
     - **受控 VACUUM**：仅当 freelist ≥ 64 MiB 且 ≥ 20% 页、冷却 10 分钟，或显式 `maintain(true)` 时执行；执行时不持有 worker 事务。`MaintenanceReport` 暴露前后页数/字节/删除数；新增 `FolderDb::maintain` 与 `FolderIndex::maintain` 供诊断/测试/显式触发。
   - `ScanWrite::begin_scan` 在打开扫描写连接前调用 `preempt_maintenance`，避免与后台 VACUUM 抢写锁。
2. **`crates/sift-store/src/scan_write.rs`**：扫描成功完成时写入 `meta.root`/`meta.scan_at`，删除该 root 下 `at_ms < scan_start` 的旧拒绝行（本次扫描新拒绝的保留），提交后 best-effort `wal_checkpoint(TRUNCATE)`。
3. **`crates/sift-store/src/journal_sqlite.rs`**：`open` 排队 `PruneStale`（按 `MAX(dirs.rowid)` 只保留最近一个 root，清理旧 root）；`Begin` 清理其它 root；`Complete` 清理全部 root；回收条件增加“主文件 ≥ 1 MiB 且 freelist ≥ 25% 页即 VACUUM”。保留最新 root 以兼容现有诊断/后续恢复语义与既有测试。
4. **`crates/sift-store/src/store.rs` / `paths.rs`**：`folder-index` 已有行时删除过期 `tree.snapshot.gz`（及旧 `size-tree.json`）；`tree_snapshot` 注释说明其仅为冷回退。

## 迁移/压缩效果（真实副本，`/tmp`）

- **`folder-index` 副本** `/tmp/sift-verify-final`（`maintain(false)`，自动阈值触发，debug 构建）：
  - 磁盘：主文件 4,868,653,056 B + WAL 1,579,331,992 B = **6,447,985,048 B（约 6.0 GiB）** → 主文件 **1,508,794,368 B（1.405 GiB）** + WAL **0 B**；总占用减少 **76.6%**，主文件减少 **69.0%**。
  - 页：`page_count` 1,188,636 → 368,358；`freelist_count` 766,538 → 0。
  - 行：`nodes` 1,771,286 → 1,770,445（-841 不可达）；`sizes` 1,754,443 → 1,752,924（-1,519）；`live` 23,374 → 18,634（-4,740 过期列表，`rejected=1` 17,605 完整保留）。
  - 语义抽查：`/Users/xiaocy` size 689,861,128,192 与 1,080,737 个后代节点保留；`/` 根及当前范围节点保留。
  - 耗时：首次 debug 维护（打开 + 清理 + checkpoint 1.5 GB WAL + VACUUM 4.5 GiB）约 **28.3 s**（其中 VACUUM 约 16 s）；同一 DB 再次运行 0.6 s、删除数为 0、不再 VACUUM（幂等）。应用内为后台线程，不阻塞启动与读请求。
- **`scan-journal` 副本** `/tmp/sift-verify-journal.sqlite`：打开后清理旧 root（98,266 行）并 VACUUM：**90,050,560 B → 59,097,088 B**（约 86 → 56 MiB，WAL 0）；`/Users/xiaocy` load 为空，最新 `/System/Volumes/Data` 164,648 行保留。
- **`tree.snapshot.gz`**：`Store::open` 检测到有行的 `folder-index` 时删除；175 MB 不再长期保留。
- 合并磁盘回收：真实数据目录原 4.5G + 1.5G + 86M + 175M ≈ **6.4 GB** → 约 **1.47 GB**（其中 1.4 GB 是当前整卷目录索引本身）。

## 测试与验证

- `CARGO_TARGET_DIR="$PWD/target" cargo test --workspace --locked`：**545 passed、0 failed、15 ignored**（sift 112、sift-analyze 110、sift-apps 20、sift-core 60、sift-monitor 35+4、sift-platform 25、sift-scan 33、sift-store 143+3）。新增回归：`maintenance_prunes_stale_scope_orphans_and_expired_live_rows`、`maintenance_reclaims_free_pages_and_truncates_the_wal`、`idle_maintenance_reclaims_bloat_without_requests`（190k 行合成大库，>64 MiB freelist，无显式请求自动回收）、`finish_records_scope_and_drops_stale_rejected_rows`、`opening_keeps_only_the_latest_stale_root_and_completion_clears_it`、`populated_folder_index_removes_stale_tree_snapshot`。
- `pnpm check`：0 错误、0 警告，八语各 640 键一致。
- `pnpm build`：通过（主分块 583.37 kB，>500 kB 提示为既有）。
- `git diff --check`：通过。
- 真实副本验证脚本为临时 example，仅用于 `/tmp` 复制库，已删除不提交；测试不依赖真实用户目录。

## 残余风险与需 owner 决策点

- **剩余约 1.4 GiB 是当前整卷 `/` 扫描的有效目录索引**（177 万目录，约 850 B/目录，schema v5 路径重复存储）。这与原设计文档 1.29M 目录约 1.2 GiB 的量级一致。若 owner 希望进一步“很小”，需做 schema v6 重建：`/tmp` 原型中 `nodes` 改自增 id + `parent_id`、`sizes` 改 `WITHOUT ROWID` 后总文件约 862 MB（-38%），但需要一次性重建/迁移（启动或后台重写 4.5 GB），本轮未采用以控制风险；需要 owner 决策是否值得。
- **VACUUM 是一次性整文件重写**：大库首次升级在后台执行（约 10–30 s debug），期间读请求可继续但会排队；写请求与新扫描会中断维护并延后到下一个 250 ms 空闲间隙，若长期持续写入可能延后回收。已用 64 MiB / 20% / 10 min 冷却与一次性 `prune_version` 避免频繁重写。
- **整卷扫描峰值 WAL**：扫描仍是单个长事务，峰值 WAL 约等于触碰页数（当前 1.77M 目录约 1.1 GB），现在在提交后/idle 立即 TRUNCATE，不再长期占用 1.5 GB，但扫描期间瞬时磁盘峰值未消除。
- **旧拒绝行**：现有库中 1.67 万条 12-24/25/30 的旧拒绝行在本次维护后仍保留（无 `scan_at` 可安全比较），下一次完成扫描会按新 `scan_at` 清理；它们只造成保守的“禁止清理”，不会误删。
- **scan-journal 仍保留最近一个 root 的 164,648 行（56 MiB）**以维持现有 `load` 诊断/未来恢复兼容；若要降到几十 KB，可在打开时清空全部行，但会改变既有“重开保留行”语义/测试，需 owner 确认。
- **`tree.snapshot.gz` 删除后**，若 SQLite 索引损坏或丢失，冷恢复将回退为重新扫描而非读取 12-06 过期快照；这与“SQLite 是主索引”的设计一致，但属于行为变化。
- 未触碰运行中 dev 与用户数据目录；需 owner 重启新构建后由后台空闲维护自动完成首次瘦身（或等待下一次扫描完成）。

---

# Sift #424 修复 · 未扫描/待核实状态下手动项无法复核与清理

2027-01-01，分支 `fancy2110/cleanup-manual-review`，基线 `main 7fadd0a`（Sift 1.0.2）。只读核对了运行中的 dev 现场，未触碰 PID 38598 / cargo-tauri / vite 与 `/Users/xiaocy/Library/Application Support/Sift`；仅本地提交，未推送、开 PR、合并、打标签或发布。

## 根因

- 现场底栏 `复核 3 项 · ≈ 6.9 GB` 的禁用与悬停提示 `batch.readonly`（“只读，请恢复权限或完整扫描可读范围”）来自 `src/views/SubPageView.svelte`：按钮 `disabled={!store.canClean || !queue.length || queue.some(item => !store.eligible(item.path))}`。重启后未扫描：`store.scanPhase === 'idle'`、`store.scanEpoch === 0`、`analysisPhase === 'pending'`，浏览页 `focusExplorer` 在无扫描时又置 `explorerUnverified=true` 进入 `partialScan`，因此 `canClean`（`src/lib/store.svelte.ts`）恒为 false。
- `store.review()` 第一行要求 `this.canClean`，否则返回 null；`src/lib/ipc.ts` 又只接受 `purpose === 'formal' && epoch > 0`；所以 7fadd0a 只把浏览页 `+`/移出队列拆成 `canQueue` 后，手动项仍不能复核。
- 后端同样没有“未扫描手动清理”的路径：`src-tauri/src/analyze.rs::clean_paths` 先要求 `ReviewedBatch::admitted`（`purpose.formal(epoch)` 且 `manager.cleanup_ready(epoch)` 且 `last_root == root`，epoch 0 必失败）、`watch.stale == false && watch.revision == batch.revision`、`cleanup_scope_verified`（root `exact && verified`、无 rejected、`!review_blocked()`），再 `validate` 要求 `item.epoch == batch.epoch`；`perform_cleanup_with` 对 reviewed 批次还以整范围 `review_blocked()`/`overlaps_change` 阻断。实际 dev 启动后 `manager.epoch() == 0`、`last_root == None`、持久化索引无法证明 `exact && verified`，即使只去掉前端门禁，执行仍会被 `home.scan.outdated` 拦下。

## 修复

- `src/lib/store.svelte.ts`：新增 `canManualClean`（`canQueue && !changeGap && !stale && !awaitingVerification && scopePath`）与 `isManualFinding`（`source === 'user' && kind === 'userMarked' && safety === 'review'`）。`canReview` 与 `review()` 现在：所有候选项仍须通过 `eligible(path)`（路径策略 + `!changeAffects`）；`canClean` 时返回既有 `purpose: 'formal'`；否则仅当全部候选项都是手动项且 `canManualClean` 时返回 `purpose: 'manual'`（epoch 可为 0）。自动建议项或手动+自动混合队列在 `!canClean` 时保持 null/禁用。`clean()` 接受 `manual`，并在取消批次时对 manual 保留“未处理”项的选中状态（与 formal 一致）。
- `src/views/SubPageView.svelte`：底栏复核按钮改用 `store.canReview`，非手动/受 live-change 影响/扫描中等仍显示原只读 title。`CleanupReview.svelte` 未放宽：打开、逐项展示、执行、停止/取消、失败/待核实回执沿用既有流程；`matches()` 仍校验整份复核快照（含 purpose/epoch/revision/root/setting/items）。
- `src/lib/review.ts`、`src/lib/ipc.ts`、`src/lib/mock/backend.ts`：`Review.purpose` 增加 `'manual'`；`cleanPaths` 仅允许 formal（epoch > 0）或 manual（epoch ≥ 0）且 < 2^52；mock 同步接受 manual。
- `src-tauri/src/quick_view.rs`：`ScanPurpose` 增加 `Manual`（serde `"manual"`），`formal()` 仍只匹配 `Formal`。
- `src-tauri/src/analyze.rs`：`clean_paths` 为 manual 增加独立准入：`manual_admitted` 要求 `purpose == Manual`、epoch 在合法范围、root 为绝对路径且属于当前卷挂载点或 `manager.last_root()`、当前无运行中扫描/无 quick preview、`watch.stale == false` 且 `watch.revision == batch.revision`。`validate_manual` 要求每项都在 `last_report`、必须来自 `mark_path`（`kind_token == "userMarked"` 且 `Safety::Review`、reviewed safety 为 `review`）、`item.epoch == manager.epoch()`、指纹/size/isDir/identity 一致、路径在 root 内且不等于 root、无 `..`、不嵌套、不受 `protected_paths` 保护/包含保护目录；随后仍校验 `folders.overlaps_change(path)` 与新增的 `folders.rejected_conflicts(path)`。`perform_cleanup_with` 增加 `manual_review`：manual 不使用整范围 `review_blocked()` 门禁（否则未扫描冷验证不完整/持久化审计未知会永久阻断），但仍执行整批预检、`overlaps_change`、目标相关 rejected 冲突检查、`still_describes_report_item`、`object_identity`、`classify_with_permissions` 与“任一对象变化则整批不删”的既有语义；formal/automatic 分支代码语义不变。
- `crates/sift-store/src/folders.rs`、`src-tauri/src/watcher.rs`：新增 `rejected_conflicts(path)`（目标本身/祖先/后代与 rejected 相交）；并把 epoch 0 冷验证相对持久化快照的 diff 记入 `baseline_dirs`（仍计入 `has_changed_dirs()` 以阻断无人值守/自动清理，但不进入 `overlaps_change()`），避免重启后“上次记录”与当前目录的正常差异把所有手动项因祖先变更永久判为只读；扫描 epoch ≥1 的冷/热变更与 epoch 0 的非冷实时变更仍走原 `changed_dirs`/`overlaps_change`。
- 测试：`scripts/manual-clean-unscanned.cjs` 新增真实浏览器回归，覆盖“未扫描/待核实 + 手动加入 3 个文件夹（含子目录合并）→ 复核可用 → 弹窗 → `clean_paths` 收到 `purpose:manual/epoch:0/root/revision/指纹/路径` → 成功/失败/取消回执与计数/状态同步”，以及受保护路径、拒绝目录、bundle 限制；`scripts/folder-add-idle.cjs`、`scripts/scan-regression.cjs` 更新为新语义并断言自动项/混合队列/live-change/扫描中/cleaning/analysisBusy/stale/changeGap/待核实状态仍阻断。后端新增 manual 校验、准入、执行与 rejected 冲突单测。

## 验证

- `pnpm check`：0 错误、0 警告，八语各 640 键一致。
- `pnpm build`：通过（主分块 583.91 kB，>500 kB 提示为既有）。
- `CARGO_TARGET_DIR="$PWD/target" cargo test --workspace --locked`：通过，543 passed、0 failed、15 ignored（sift 116、sift-analyze 110、sift-apps 20、sift-core 60、sift-monitor 35+4、sift-platform 25、sift-scan 33、sift-store 137+3）；含新增 manual 批次、冷验证 baseline、rejected 冲突单测。
- 浏览器（隔离 `NODE_PATH` 的 playwright-core）：`manual-clean-unscanned.cjs`、`folder-add-idle.cjs`、`folder-add.cjs`、`scan-regression.cjs`、`cleanup-review.cjs`、`scan-feedback.cjs`、`scan-switch.cjs`、`smart-scan-status.cjs`、`quick-view.cjs`、`rejected-summary.cjs`、`scan-restore.cjs`、`window-interaction.cjs`、`ai-settings.cjs` 全部退出码 0。
- `git diff --check` 通过。

## 安全依据、残余风险与待决策点

- **安全依据**：manual 批次是独立通道，后端二次校验 `userMarked + Review` 来源，自动建议项绝不可能走 manual；formal 自动项仍完全依赖 `canClean`、`cleanup_scope_verified`、`review_blocked`、revision/overlap 与 `admitted`。manual 仍保留 live-change/overlap、revision/stale、指纹/身份/权限实时复核、受保护路径、嵌套卷/根路径、bundle（`mark_path` 既有拒绝）、拒绝目录冲突与“整批预检、任一变化整批不删”。未扫描时手动项以 `mark_path` 时刻指纹 + 删除前实时校验为准，允许整范围审计未知（冷验证不完整/无扫描）但目标本身未被变更或拒绝。
- **残余风险**：未扫描（epoch 0）时 watcher 是针对当前浏览路径的浅层/有界验证，不是扫描后的递归持久监听；两次操作间若目录内部文件被原地改写且未改变父目录 mtime/ctime，目录指纹可能仍匹配（与既有手动目录清理一致，删除前仍会重验目录元数据与权限）。epoch 0 的冷验证 baseline diff 只阻断无人值守清理而不阻断刚标记的手动项，依赖 `mark_path` 指纹、revision/stale 与删除前实时复核；若冷验证后的实时 watcher 事件记录为 live `changed_dirs`，仍会阻断目标。持久化的 `rejected` 集合若含旧的临时拒绝项，可能保守阻止对包含它的祖先手动清理。`clean_paths` 以 `home.scan.outdated` 拒绝时前端沿用既有“结果待核实”回执（不自动重扫）；epoch 0 下按钮未订阅 live `changedDirs`，极端实时变更可能表现为执行时拒绝而非前置禁用。
- **产品取舍**：未扫描手动删除沿用现有复核弹窗（逐项列出、体积、含全部子项、回收站/永久删除授权）而不新增额外确认层；已扫描且 `canClean` 成立时手动项仍走原 `formal` 批次；未扫描时复核的 `root` 为当前卷挂载点（scopePath）；一旦出现“结果待核实”回执或 `stale`，manual 复核保持禁用直到重新扫描/恢复稳定，与既有保守语义一致。是否需要为“目标包含拒绝子目录”提供更明确的前置文案、或把未扫描手动清理纳入可跨重启保留的队列，需 owner 决定。


---

# Sift #423 复测 · 重启后浏览页“加入清单”全部禁用

2027-01-01，分支 `fancy2110/cleanup-folder-add-2`，基线 `main 20952c6`（Sift 1.0.2）。只读核对运行中的 dev（PID 38598 / 用户数据目录），未 kill/重启/修改或自动点击；未推送、开 PR、合并、打标签或发布。

## 现场证据与根因

- 现场：`/Users/xiaocy` 131 行与 `/Users/xiaocy/Documents/fancy2110` 15 行的所有“加入清单”按钮都是 `disabled`；底部显示“上次记录，待核实 · 131 项 · ≥ 642.5 GB”“按大小降序排列 · 尚未扫描”；切 tab 正常；坐标点击 `+` 无反应；点击刷新图标无可见变化。
- 直接根因：`src/lib/components/ExplorerColumns.svelte:374` 的 `+` 禁用条件包含 `!store.canClean`；`store.canClean`（`src/lib/store.svelte.ts:430`）要求 `scanPhase === 'completed' && scanEpoch > 0 && analysisPhase === 'ready' && !analysisStale && !partialScan && !changeGap && ...`。应用重启后 `init()` 只订阅当前扫描；后端没有运行中扫描（epoch 0）时 `scanPhase` 保持 `'idle'`（`home.scan.idle` = “尚未扫描”），`analysisPhase` 保持 `'pending'`，因此 `canClean` 恒为 false，所有行（文件夹与文件、所有路径）同时被禁用。`toggleExplorerCandidate`、`addManualCandidate`、`toggleSelected` 也用 `canClean` 短路，即使单独去掉按钮 disabled 也无法真正加入/移出队列。
- 与上一轮 `20952c6` 的关系：上一轮只把路径策略拆成 `queueable()`，让受 live-change 影响但已完成扫描的条目可加入；浏览页仍以 `canClean` 为总闸，新增的 `folder-add.cjs` 夹具也先启动并完成了 `fast` 扫描（`canClean=true`），没有覆盖重启后未扫描/待核实现场，所以现场仍然全部禁用。
- “上次记录，待核实”的来源：打开浏览页 `openExplorer(live=false)` → `focusExplorer`（`store.svelte.ts:1681`）在 `!scanEpoch && !scanning && !browserMode` 时置 `explorerUnverified=true`；列表来自后端持久化 FolderIndex 的缓存（`src-tauri/src/explorer.rs` 的 `list_dir_entries`），此时 `pending=false`，footer 按 `explorer.unverified` 显示“待核实”，并非仍在读取。`explorerUnverified` 同时进入 `partialScan`，使 `canClean` 进一步为 false。
- 刷新按钮为什么无可见效果：它没有被 guard。`ExplorerColumns` footer 刷新按钮 → `refreshExplorer(true)`（`store.svelte.ts:1865`）→ `openExplorer(live=true, force=true)`，同时触发 `list_dir_entries(force)` 与 `watch_fs(verify=ticket)`（`store.svelte.ts:1681/1693`）。后端 `watch_fs` 在 epoch 0 记录 cold 验证后返回（`src-tauri/src/watcher.rs:407`），watcher 执行有界 cold pass（`MAX_COLD_DIRS=128`、`MAX_COLD_ROWS=4096`、2 MiB / 500 ms，`watcher.rs:806-821, 919-921`）。`/Users/xiaocy` 含 Library 等大子树，128 个目录内必然 `complete=false` 并发出 `fs://revision.verification.complete=false`；前端 `applyRevision`（`store.svelte.ts:1355-1358`）置 `verifiedTicket=-1` 且保持 `explorerUnverified=true`，只有 `!pending && verifiedTicket === focusTicket`（`store.svelte.ts:1765`）才清除。因此刷新确实触发了目录重读与验证，但异步结束后仍是“待核实”；刷新不启动扫描，底部也仍是“尚未扫描”。本轮未放宽这一保守验证语义。

## 修复

- `src/lib/store.svelte.ts`：新增 `canQueue = !quickView && !cleaning && !scanning && !analysisBusy`，把“加入待删除清单”和“可复核/可清理”解耦。`toggleExplorerCandidate`、`addManualCandidate` 及 `markPath` 回包后的状态检查改用 `canQueue` + `queueable` + `rejected`，移除队列项 `toggleSelected` 也改用 `canQueue`；新增响应式 `analysisBusy` 在 `runAnalysis` 会替换 `findings/selectedIds` 期间阻止加入，并在 `resetScanState` 复位。`review()` 仍要求 `canClean && candidates.length && 全部 eligible`，#333 的 change/revision/指纹门禁与后端 `clean_paths` 校验未改；`queueable()` 的保护路径、嵌套卷、范围与根路径策略未改。
- `src/lib/components/ExplorerColumns.svelte`：行内 `+` 的 disabled/title 改用 `canQueue`，保留 `explorerReading`、`queueable` 与 `quality === 'rejected'` 禁用。
- `src/views/SubPageView.svelte`：队列非空但 `!canClean` 或含不可清理项时，底栏复核按钮仍禁用并显示只读 title，避免无反馈空操作。
- `scripts/folder-add-idle.cjs`：新增真实浏览器 DOM 回归，复现“待核实 + 尚未扫描”（epoch 0、无扫描、listing `pending=false`，含 partial 文件夹、普通文件夹、文件与拒绝目录），覆盖加入/移除/计数/复核只读/刷新强制读取与 `verification.complete=false` 后仍可加入。
- `scripts/scan-regression.cjs`：方法白名单加入 `canQueue`；新增 idle 可入队但 `review()` 返回 null，以及 cleaning/scanning/analysisBusy 阻断断言。

## 验证

- `pnpm check`：0 错误、0 警告，八语各 640 键一致。
- `pnpm build`：通过（主分块 583.19 kB，>500 kB 提示为既有）。
- `CARGO_TARGET_DIR="$PWD/target" cargo test --workspace --locked`：通过，539 passed、0 failed、15 ignored（sift 112、sift-analyze 110、sift-apps 20、sift-core 60、sift-monitor 35+4、sift-platform 25、sift-scan 33、sift-store 137+3）。
- 浏览器（本机 Chrome，隔离 `NODE_PATH` 的 playwright-core）：`folder-add-idle.cjs`、`folder-add.cjs`、`scan-restore.cjs`、`scan-regression.cjs`、`scan-feedback.cjs`、`cleanup-review.cjs`、`scan-switch.cjs`、`smart-scan-status.cjs`、`quick-view.cjs`、`rejected-summary.cjs`、`window-interaction.cjs`、`ai-settings.cjs` 全部退出码 0。
- `git diff --check` 通过。

## 行为边界与残余风险

- 修复后浏览页在未扫描/待核实/部分扫描/分析失败等常见状态可把文件夹与文件加入或移出待删除清单，行标记与“复核 N 项”计数同步；但复核按钮仍禁用直到 `canClean`（完整扫描、非 partial/stale/changeGap、分析 ready）满足，实际清理仍走复核与后端重叠/指纹/修订门禁，未放宽 #333。
- 扫描进行中或 `runAnalysis` 替换列表期间仍禁用 `+`，避免手动项被 `resetScanState`/`runAnalysis` 覆盖；与旧行为一致。若用户加入后立即开始新扫描，`resetScanState` 仍会清空当前队列，手动项不跨扫描持久化（既有语义）。
- 大目录刷新后仍会显示“待核实”：epoch 0 cold 验证有界，无法在 128 目录内验证完整子树；本轮不改该保守语义，也未为刷新按钮增加独立 loading 反馈。
- 未触碰运行中的原生 dev（PID 38598）与用户数据；修复需由 owner 重启/部署新构建后实测确认。

---

# Sift #423 · 浏览列表文件夹无法加入待删除清单

2026-12-31，分支 `fancy2110/cleanup-folder-add`，基线 `main 6dbacad9`（Sift 1.0.2）。只改独立工作树，未触碰运行中的 dev 进程（PID 51244）或 `/Users/xiaocy/Library/Application Support/Sift`；未推送、开 PR、合并或发布。

## 根因与复现

- 稳定目录（普通目录、含子目录目录、带子目录建议的目录）在当前代码里本可加入：`ExplorerColumns` 的 `+` → `store.toggleExplorerCandidate` → 后端 `mark_path`（`src-tauri/src/analyze.rs:1124`）。`mark_path` 对普通目录返回 `is_dir=true` 并写入 `last_report`；`review.ts` 的 `uniqueTargets` 会合并已选的子建议。浏览器测试用合成 IPC 验证了稳定目录与含子目录目录的加入、合并、移除、重复加入幂等。
- 实际复现到的“文件夹无法加入”来自 #333 的 live-change 安全门禁：`noteChanges` 记录 `changedDirs` 后会由 `changeAffects` 排除变更子树及其祖先目录；`store.eligible()` 把 `changeAffects` 与路径策略混在一起，而浏览页 `+` 按钮、`toggleExplorerCandidate` 与 `addManualCandidate` 都要求 `eligible()`。因此只要目录自身或任一后代变更（例如扫描根为 `/` 时 home 下任一文件变动会标记 home，进而阻断 `/Users` 及其全部后代；或文件夹内新增/改动文件），该文件夹（以及包含它的祖先目录）的 `+` 就会被禁用，提示却复用只读文案；同列表里不受变更影响的文件仍可加入。已在浏览器夹具中发送 `fs://revision` `changedDirs=['/Synthetic/Small/Folder/sub']` 复现：`Folder` 的按钮 disabled，而 `a` 可加入并只调用一次 `mark_path`。这一保守清理语义本身由 #333 测试明确要求（变更文件夹建议项仍只读），不能在清理侧放宽。
- 另一个独立的文件夹路径缺陷：浏览器模式 mock 的 `mark_path` 把 `isDir` 硬编码为 `false`，导致文件夹在 mock 复核中被当文件（不显示“包含全部子项”，`uniqueTargets` 不按目录合并）。已修复为按已列出的目录集合判断。
- 手工加入还会被同名自动 `keep` 结论吞掉：`toggleExplorerCandidate`/`addManualCandidate` 发现已有 finding 时只切换选中 id，但 `visible` 过滤掉 `keep`，结果行变成 `−` 却不在队列/复核中。后端 `mark_path` 本身会把 `last_report` 重写为 `Review`，前端短路与后端语义不一致；现改为对 `keep` 走 `mark_path` 并用新 finding 替换旧结论。

## 修复

- `src/lib/store.svelte.ts`：拆出 `queueable(path)`（范围、嵌套卷、保护路径等路径策略，不含 `changeAffects`），`eligible(path)` 保留为清理资格（路径策略且未受 live change 影响）。浏览页手动加入与 `addManualCandidate` 改用 `queueable`；`review()` 继续用 `eligible` 保持 #333 清理安全；对已有 `keep` finding 重新调用 `mark_path` 并替换。`findingForPath` 幂等与移除逻辑不变。
- `src/lib/components/ExplorerColumns.svelte`：行内 `+` 的 disabled/title 改用 `queueable`，受变更影响的文件夹可加入待删除队列；无权限（`quality==='rejected'`）与不可清理策略仍禁用。
- `src/views/SubPageView.svelte`：队列含变更/不可清理项时禁用底栏复核按钮并给出只读提示，避免点击后 `review()` 返回 null 的无反馈空操作；计数仍与已选清单同步。
- `src/lib/components/CleanupReview.svelte`：复核期间（即使用户已打开复核后才收到变更）显示“文件已变化”标记与既有只读提示，并禁用执行；后端 `clean_paths` 的 `overlaps_change`/指纹/修订门禁未改。
- `src/lib/mock/backend.ts`：`mark_path` 根据目录夹具/已列目录返回真实 `isDir`。
- `src-tauri/src/analyze.rs`：抽出 `mark_path_in` 供测试，新增目录回归测试（普通目录含子目录可 mark，保留子树 size、`is_dir=true`、写入 `last_report`；`.app` 包目录仍按既有策略拒绝 `delete.refused.bundle`）。
- `scripts/folder-add.cjs`：新增浏览器回归，覆盖稳定目录/含子目录合并、增删幂等、变更目录可入队但复核只读、`keep` 覆盖、计数同步。`scripts/scan-regression.cjs` 方法白名单加入 `queueable`。

## 验证

- `pnpm check`：0 错误、0 警告，八语各 640 键一致。
- `pnpm build`：通过（主分块 583.10 kB，仍有超过 500 kB 提示）。
- `CARGO_TARGET_DIR="$PWD/target" cargo test --workspace --locked`：全部通过（含新增 `mark_path_accepts_directories_and_reports_recursive_metadata`；各 crate 0 failed）。
- 浏览器（隔离 `NODE_PATH="$PWD/target/pw/node_modules"`，本机 Chrome）：`folder-add.cjs`、`scan-feedback.cjs`、`scan-switch.cjs`、`cleanup-review.cjs`、`scan-restore.cjs`、`scan-regression.cjs`、`smart-scan-status.cjs`、`quick-view.cjs`、`ai-settings.cjs`、`window-interaction.cjs`、`rejected-summary.cjs` 全部退出码 0。
- `git diff --check` 通过；`rustfmt --check src-tauri/src/analyze.rs` 仅剩仓库既有未改代码格式差异（本次新增段落本身符合格式）。

## 行为边界与残余风险

- 稳定文件夹可正常加入并在复核中确认；受 live change 影响的文件夹现在可加入待删除清单、可移除、计数/状态同步，但复核仍按 #333 保持只读，直到重新扫描后重新加入并复核；清理端的安全门禁与后端 `overlaps_change` 未放宽。这是按“仅加入清单、不实际删除”的最小一致方案。
- 未在运行中的原生 dev 窗口、真实文件系统变更或实际清理上复验；未改动其他入口（旧列表右键上下文为死代码，仍调用已更新的 `addManualCandidate`）。已有 `/Volumes`、受保护路径、bundle、只读/拒绝目录的行为保持不变。
- 若后续产品决定允许已变更目录直接清理，需要单独评估清理前校验与用户提示，不能仅移除 `changeAffects`。

---

# Sift #353 复测 · 超大目录后台读取、数据库写入和持续审计

2026-12-29，macOS ARM64，基线 `2fb284c`。只读核对 PID 23010，未重启 dev 或打开用户数据库。下文区分现场旧进程与独立 worktree 的测试二进制。

## 现场证据

- 原始 sample、sample2 在 08:24:59 和 08:26:35 仍可见 scan worker，第二份中 `read_job` 占 755 个样本，watcher 在等待。不能按 08:25:50 划定扫描已结束。sample3、sample4 在 08:27:45、08:29:16 各有 593/593 个 watcher 样本在 `read_entries_while`，其中 556、540 个在逐条取元数据。
- 追加采样 `/tmp/sift-23010-worker1.txt`（08:30:02）中 watcher 630/630 等待 `reconcile_observed → FolderDb::live`，数据库线程 630/630 在 `write_live → serde_json::to_vec`。这时大目录 FD 已关闭，进程 RSS 从约 1.1 GiB 一度涨至 2,246,496 KiB，随后回落到约 0.8 GiB。符合整表 DTO、排序、JSON 分配的阶段性峰值，不能由此认定泄漏。
- `worker2.txt`（同前缀，08:30:31）显示 watcher 同时有 235 个休眠样本、92 个显式审计扩展 `FolderIndex::children` 样本及 69 个读目录样本。随后 lsof 再次出现同一目录 `~/.gitlog/log`，inode 45121889，目录自身大小从 56,126,368 增至 56,141,824 字节。其间句柄再次消失、RSS 达 2,276,624 KiB，之后再打开。`worker3.txt`（08:35:00）580/580 又在读取，536 个进元数据分支。可确认多次读取，不能将所有采样误判为同一次读取或每轮都重读。
- 基线 watcher.rs:449–481 在扫描时也积累事件，完成后开始处理。通知将文件的父目录入队，溢出、焦点校验、失效 owner 均可要求审计。显式审计还会沿已知子目录展开（新版 watcher.rs:672–737）。基线 watcher.rs:645–678 只在目录间检查 16 ms/2 MiB，非冷验证对每一项始终返回 true。explorer.rs:282–418 全量 readdir、lstat、建行和排序，基线 folder_db.rs:1467–1477 再将变更列表完整序列化。长读取期间通道溢出会要求后续补审计。
- 目录大小变化说明有真实变动。访问事件被过滤，Store 路径被排除，常规 revision 刷新不要求递归审计，窗口获焦可主动要求审计（store.svelte.ts:880–884）。未发现读目录自触发的证据。静态栈没有事件内容、生产者或队列来源，无法归因到特定写入程序，也不能断定某一次重读来自通知、溢出、审计或版本重试。

## 实现

- src-tauri/src/watcher.rs:33–178、826–904。Unix 上使用 SQLite 的非焦点后台目录，普通读取最多探测 2048 项。超限丢弃前缀，从头复用扫描器分块读取，macOS 使用 getattrlistbulk，失败时重新走便携分块路径（crates/sift-platform/src/dir.rs:885）。逐页计算签名和硬链接去重后的分配字节，保留子目录边。到达 EOF 且目录身份一致才能提交。取消不发布部分数据。
- crates/sift-store/src/folders.rs:573–622、folder_db.rs:1429–1492。在同一事务替换子目录关系、更新直接文件字节和祖先总量，清掉旧 listing，避免构造文件列表 JSON。之后浏览该目录会走正常按需读取。相同签名和直接字节仍复用已有记录。
- watcher.rs:531–541、594–632、851–865。持续积压超过 1 秒或进入大目录后，每累计约 12 ms 工作按耗时的 16 倍休眠，单次最多 480 ms，分段检查取消。长读取期间在页边界约每 160 ms 或更久排空一次主订阅，每次最多 4096 条。同目录后续变化去重但保留一次复查，防止漏掉已读页上的变化。保留溢出补审计、焦点及冷验证路径。

## 验证与成本

使用 `export CARGO_TARGET_DIR="$PWD/target"`，路径位于 watcher-cpu-2 独立工作树。运行 `cargo test --workspace --locked`，538 通过、0 失败、15 默认忽略。新增 wide_observation_matches_listing_and_never_caches_a_prefix 通过，覆盖真实临时目录、硬链接、符号链接、取消、与完整签名和字节数比对、1 万次重复 dirty 合并、SQLite 清理旧列表及子目录保留。另用 /usr/bin/time -p 运行 watcher_idle_cost，5.19 秒空载 user/sys 均为 0.00 秒。串行运行 audit_cold_unchanged_then_same_size_replace 与 deep_change_latency 均通过，共 13.93 秒。git diff --check 通过，rustfmt 检查在 folders.rs 的 5 处未改动旧代码仍有差异。

用 cargo 输出的 sift_lib debug 测试程序分别运行 `SIFT_BENCH_FULL=1 "$test_bin" wide_file_cost --ignored --nocapture` 和 `"$test_bin" wide_file_cost --ignored --nocapture`。10 万个临时普通文件含一个非空文件，在 fixture ready 和结果行用 ps 取测试进程 TIME、RSS 差。数字为近似端点增量，不含创建、删除、SQLite 写入或前置探测。两种模式均校验字节数。

| 读取方式 | 墙钟 | CPU 时间 | 单核平均 | RSS 增量 | 保留文件行 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 原完整读取 | 0.373 s | 0.37 s | 约 99% | 22512 KiB | 100000 |
| 后台分块及节流 | 5.235 s | 0.26 s | 约 5% | 1072 KiB | 0 |

分块期间 20 次注入同目录文件变化，最终仅 1 个 pending。日志 /tmp/sift353b-bench-final.log、/tmp/sift353b-suite.log、/tmp/sift353b-live.log。

## 产品影响与边界

不跳过目录、不改变递归范围、不以截断结果充当完整列表。建议接受后台验证耗时增加的代价。长读取期间其他目录能排队但提交仍需等当前读取完成，持续写入仍需复查。文件行占用受页大小限制，子目录边、硬链接账本及审计队列仍随各自基数增长。显式浏览超大目录、内存后端、非 Unix 仍走原完整列表路径。若需要同时保证秒级刷新和极低 CPU，建议另行设计可中断的跨目录调度及按需分页浏览。这里的 CPU 是隔离测试，无法保证任意设备、真实负载或整个 GUI 进程低于 10%。实际 dev 验收需另行部署。

---

# Sift #353 · 大量待处理目录下的 watcher CPU 和硬链接锁竞争

基线 `f22b0cc`，分支 `fancy2110/watcher-cpu-2`，macOS ARM64，2026-12-28。修改 `src-tauri/src/watcher.rs`、`src-tauri/src/scanner.rs` 和本报告。未启动 GUI、重启 dev、访问用户数据目录或扫描真实卷。

## 现场与根因

- 复核 `/tmp/sift-43101-sample.txt` 头部及 1152、1164、1307 行。采样于 21:46:03，进程启动于 12 月 27 日 22:16:37，父进程 cargo-tauri 89126。#347 的 `b1b03df` 提交时间为 12 月 27 日 22:15:50 +0800，栈中确有该版的 `take_shallowest_pending`、`pending_depth`。复查时 `ps` 已看不到 43101，89126 仍在，磁盘二进制 mtime 已变为 12 月 28 日 21:50:06。不能用当前文件复原旧构建，也不能确认现场队列长度、实时事件速率或当前 CPU。
- watcher 线程 4165395 的 350 个样本中，177 个在 `watch_job` 的 owner 检查分支（165 个集中在父路径查表），173 个在选批分支（167 个进了深度计算）。大小线程 3216981 有 177 个样本在 `counts` 等同一把锁（采样 197、211 行起）。锁竞争与代码吻合，采样本身没有记录锁持有者。两条 FSEvents 接收线程在等待。
- 基线 watcher.rs:481、569、1037–1074 和 scanner.rs:277–311 每轮先持锁查询全部 pending 父路径、排序并 stat，再遍历全部路径数分隔符建堆。即使只取 64 个目录，前置工作也随积压量线性增长。4096 只限制事件入口，扫描发现的缺失子目录、超时回队、版本冲突重试均可继续入队（基线 watcher.rs:663、748、828–830）。已有积压本身就能维持高负载，无需假设一直有新通知。旧逻辑忙 16 ms 后仅睡 2 ms，单次全表遍历还会超出这一窗口。
- 自触发排查见 crates/sift-platform/src/watch.rs:68、129 和新版 watcher.rs:453、963–1006。传输有界，忽略 Access，自身 Store 路径在入队前过滤，外部焦点单独刷新。未见普通读目录或 Store 写入回环。溢出和无路径 Rescan 仍会要求校验。历史采样无法证明事件来源或排除其他进程写入。

## 修复与取舍

- watcher.rs:1022–1094 以共享路径建立去重索引及按深度、入队序号排列的 BTreeMap。深度仅在新入队时计算，同深度 FIFO，取出、重试、清空及焦点提取同步更新索引。每轮选批 O(B log N)，B 至多 64 加焦点。冷验证仅取焦点，审计根及焦点单独加入 work 后统一去重。代价是每条记录多一个索引。
- watcher.rs:502–503 在决定是否发起审计前仅检查本批。scanner.rs:280–363 逐父目录取 owner 快照，文件系统调用放到锁外，重新持锁后比对路径再删除或改派。父索引中一个 ID 只属于一个父目录，无需排序去重。若大小线程先发现失效并改派，保留一次审计请求，防止延后检查漏掉已移走的 owner。
- watcher.rs:383–397、453、978–1017 保留空闲 160 ms 去抖、每订阅每轮最多 4096 条传输事件、父路径合并及超限延后审计。持续积压每工作约 16 ms 后休眠从 2 增到 16 ms，给其他线程留出时间。单次工作不可抢占，休眠不保证固定 CPU 上限。未改递归范围、前端、扫描过滤或审计完成条件。

## 隔离验证

`cargo test --workspace --locked` 共 537 通过，0 失败，14 默认忽略。新回归覆盖重复路径、FIFO、焦点、重试、清空、跨批失效 owner、并发改派和锁外探测。另单独运行以下 4 个忽略测试，均通过。

`cargo test -p sift --locked --lib pending_batch_cost -- --ignored --nocapture` 使用 debug 构建，预填临时路径下的合成队列，非空 ledger 的一个 owner 位于无关父目录。每种规模取 21 轮，每轮取 64 个并检查 owner，再在计时外补回。基线在改代码前用同一夹具按旧顺序运行 `lost_owner(&pending)` 和 `take_shallowest_pending`。下表只计这两个采样热点，不含建队、真实 listing 或数据库提交。

| 积压 | 基线中位数 / p95 | 修复后中位数 / p95 |
| --- | --- | --- |
| 4096 | 6.251 / 8.951 ms | 0.142 / 0.151 ms |
| 100000 | 160.662 / 167.740 ms | 0.143 / 0.151 ms |

- 用 cargo 输出的 sift_lib 测试二进制运行 `/usr/bin/time -p "$test_bin" watcher_idle_cost --ignored --nocapture`。真实临时目录订阅，real 5.05 s，user 0.00 s，sys 0.00 s（计时精度内接近零，未覆盖周期 watchdog）。初版断言从启动起零事件遇到夹具创建通知，改用规范路径并容许首秒启动事件，此后不能有事件。
- `"$test_bin" audit_cold_unchanged_then_same_size_replace deep_change_latency --ignored --nocapture --test-threads=1` 验证 4100 目录审计和同尺寸替换、24 次深层变化写入已验证 Store，后者共 4.014 s，单次 161–171 ms。
- `rustfmt --edition 2021 --check src-tauri/src/{watcher,scanner}.rs` 和 `git diff --check` 通过。`cargo fmt --all -- --check` 在改动前有 39 个文件不合规，改动后仍有 37 个未触及文件不合规，未做跨仓格式化。

## 残余风险与产品选择

选批和父路径查询不再遍历积压。单个父目录若拥有大量硬链接，快照仍与该目录的 owner 数成正比。超宽目录的 listing、批量 app 删除、子目录发现和真实审计也可能耗时。持续浅层事件可延后深层工作，增加休眠会降低持续积压时的吞吐。未在 owner 实例上实测修复后 CPU。建议先保留全卷递归订阅，若将来改为仅监听焦点加轮询，需要 owner 接受其他目录的变化显示延迟。

---

# Sift #347 · 监听线程持续高 CPU 根因与修复

基线 `main 00f1928`（#332/#333 整合后），工作树 `fancy2110/watcher-cpu-investigate`。只读核对了用户运行中的 debug 二进制与 `/tmp/sift-cpu-sample.txt`，未 kill/重启/附加 PID 89362 或 tauri dev，未写真实 `Application Support/Sift`，未改依赖、版本或锁文件；改动仅限 `src-tauri/src/watcher.rs`、`src-tauri/src/scanner.rs`、`crates/sift-store/src/folders.rs`、`crates/sift-store/src/scan_write.rs`，未推送、创建 PR、合并或发布。

## 根因结论

1. **持续事件源是真实系统活动，不是 Sift 自己的 DB 回环。** 真实 `environment.json` 的扫描根为 `/`，`scan` 完成时不会撤销监听，因此 watcher 对 `/` 建立递归 FSEvents。独立 C 探针确认根 `/` 3 秒内持续收到其他构建（Rust target/release/build）、浏览器/Orca 缓存和日志事件；Sift 数据目录事件在 drain 时被过滤，未发现 observe→写 DB→再触发自身的闭环。前端 `applyRevision`/`loadChildren`/`scan_children`/`list_dir_files` 也均为只读路径，未发现 UI 反馈环。
2. **旧 pending 上限逻辑把持续事件变成审计抖动。** 旧代码在 pending 达到 4096 时直接 `stale = true; break`，下一次循环再次清空/重入全量审计并 emit `fs://stale`；系统事件持续时每个循环都重入，形成“事件风暴→丢弃→全量审计重启”的放大链。
3. **采样热点的直接原因：** `watch_jobs` 线程中 211/417 样本在 `LinkOwners::lost_owner`（每次非空 pending 都 `retain` 扫描全部硬链接并对 owner 做 stat），127/417 在 pending 全量排序（比较器反复 `components().count()`），67/417 在 `observe_scope`→`rejected_summary_under`（每次变化都遍历并哈希/JSON 转义 rejected 集合，其中 58 个样本在 `serde_json::to_string`）。
4. **不是 #332 的 DFS/summary 回归。** pending 上限抖动、`lost_owner` 全表扫描和 pending 排序均早于 #332（`f0180de`）；#332/`64eded2` 的 JSON 截断使 `rejected_summary_under` 内的序列化开销更明显，但不是事件风暴或 99% CPU 的根因。release profile 同样受影响：release 下旧/新微基准仍显示 `lost_owner` 约 3.98→2.15 ms、排序 0.59→0.27 ms、rejected 摘要 0.60→0.001 ms，抖动逻辑与 profile 无关。

## 修复

- `watcher.rs`：保留 `PENDING_CAP=4096`，但事件 drain 达到上限时不再 `break`/每轮置 `stale`，而是继续排空传输并设置 `deferred_audit`；仅在非 explicit pass 时把 deferred audit 转成一次 `stale`，避免每轮重启全量审计。pending 选择改为 64 个最浅路径的有界最大堆，Unix 用斜杠计数近似深度；缺失子目录入队前过滤内部目录并校验 `safe_dir`。
- `scanner.rs`：`LinkOwners` 增加按父目录的 `by_parent` 索引，`lost_owner` 只检查 pending 父目录下的 owner（并保持 owner 替换/移动时索引一致），批量扫描写入改为一次加锁的 `record_many`。
- `folders.rs`：`rejected` 集合增加 generation 与按 `(generation, root)` 缓存摘要，只有集合实际变化（reject/stage/apply/clear/reconcile）才失效；重复拒绝、其他 root 与未变化路径不再重算哈希/JSON 样本。
- 独立验收（`VERIFY-347.md`）后的修正：`scan_write.rs::finish` 在同一把 `rejected` 锁的临界区内替换集合并递增 `rejected_generation`，修复 `rejected_summary_under` 在 scan 完成后返回旧 count/digest；`folders.rs` 的 `reject`、`stage_scan_page`、`apply_locked`、`enable_spilled` 四处改为持有局部 `denied` guard 直至 `fetch_add` 完成，消除 guard 提前释放的竞态；watcher 事件入队/延迟审计/最浅路径选择提取为辅助函数，并补齐对应回归测试。

## 合成复现与量化

在工作树隔离临时目录和 `/tmp/sift-watcher-target` 构建，不接触真实数据或运行中进程：

| 场景 | 结果 |
| --- | --- |
| debug 微基准（20k 文件/200 目录、4096 pending、10k rejected） | `lost_owner` 19.905→3.979 ms（5.0x）；pending 选择 2.032→0.972 ms（2.1x）；rejected 摘要 2.607→0.002 ms（1411.5x） |
| release 微基准（同上，release profile） | `lost_owner` 3.982→2.147 ms（1.9x）；pending 选择 0.589→0.267 ms（2.2x）；rejected 摘要 0.597→0.001 ms（510.7x） |
| 4200 目录、3 秒持续写入风暴（debug） | 修复前：`fs://stale` 64 次、`fs://revision` 65 次；修复后：`fs://stale` 1 次、`fs://revision` 15 次，均约 3.1 s、process CPU 6.4 s（含测试写入线程） |

基线对照从 `git archive HEAD` 复制到 `/tmp/sift-baseline-347` 后单独构建，未改动原仓库或运行中二进制。临时基准测试与日志均未纳入提交。

## 回归测试与验证

新增 `lost_owner_is_scoped_and_tracks_owner_replacement`、`rejected_summary_cache_invalidates_on_set_changes`、`rejected_summary_invalidates_after_scan_writer_finish`，以及 watcher 的 `pending_cap_defers_one_audit_instead_of_repeating_stale`、`shallowest_pending_selection_is_bounded_and_keeps_deeper_work`、`pending_depth_handles_non_utf8_paths`、`safe_dir_rejects_traversal_and_symlinked_children`；现有 owner/scope/watchdog 测试保留并通过。watcher 测试覆盖 `PENDING_CAP` 后延迟审计仅转一次 `stale`、explicit pass 不清 deferred、内部/外部路径分类，以及 64 项有界最浅路径选择的批间不重不漏。

| 命令 | 结果 |
| --- | --- |
| `CARGO_TARGET_DIR=/tmp/sift-watcher-target cargo test --workspace --locked` | 通过：534 passed、0 failed、12 ignored（sift 107、sift-analyze 110、sift-apps 20、sift-core 60、sift-monitor 35+4、sift-platform 25、sift-scan 33、sift-store 137+3） |
| `CARGO_TARGET_DIR=/tmp/sift-watcher-target cargo check --workspace --locked` | 通过 |
| `pnpm check` | 通过：svelte-check 3930 文件 0 errors、0 warnings；八语 640 键通过 |
| `git diff --check` | 通过 |

## 边界与后续

- 根因中“对 `/` 递归监听”的配置本身仍存在，系统级事件仍会唤醒 watcher；本次修复消除了 4096 上限触发的审计抖动和三个主要热点，但持续高事件量下仍有事件 drain 成本。
- `lost_owner` 仍对 pending 父目录下候选 owner 做 `symlink_metadata`；若单目录含极大量硬链接，release 下仍有 stat 成本，后续可考虑限制候选或按事件类型跳过。pending 选择仍每轮遍历 pending 集合，后续可缓存深度或用索引队列。
- 未在真实 Tauri 原生窗口、真实用户卷或长时间整盘运行中复验；未对运行中的 PID 89362 做任何操作。建议合入后由用户自行重启应用观察 CPU，并以 release 构建复核。原始临时日志在 `/tmp/sift-watcher-*`，未提交。
- 独立验收的非阻断备注仍保留：revision 事件的 `stale` 字段不含 `deferred_audit`（延迟审计在下一次 debounce 生效）；dirty/updates/rejected/unverified 路径的 `pending.extend` 仍不设上限；`safe_dir` 会额外 stat 祖先。本次未改变这些行为。

---

# Sift #332 × #333 · 内存修复与智能/变更安全整合

基线 `main 8c37f030`（PR #202 合并后，已包含 smart-empty-ui `28defac` 与 live-change-safety `79e41f4`），整合分支 `fancy2110/memory-fix-integrate`。已推送并创建 [PR #203](https://github.com/fancy2110/sift/pull/203)（目标 `main`），未合并、打标签或发布；未改依赖、版本、锁文件或构建配置。

- 代码 head `2df8481` 的 PR checks 均通过：`release-readiness`（7s）与 `build`（2m36s）；PR 保持打开，所有权移交协调方验收合并。

## 提交映射与范围

- `315411a`：`fancy2110/memory-investigate` 的 `3998ffd`（有界监看、rejected 摘要、events 存活探测替换全部 `app.emit`）。
- `64eded2`：`59e0ac3`（F1 严格有界可恢复 DFS 游标、F2 按 JSON 序列化字节截断 rejected 样本、liveness 探针时序、`scripts/rejected-summary.cjs`）。
- `601d0fa`：合并适配与共存回归：`WatchdogTraversal::buffered_len` 仅测试使用的 `#[cfg(test)]`、#332  watchdog 命中后仍写入 #333 `changed_dirs`/`overlaps_change` 的断言，以及 rejected 门禁与 live-change-safety 门禁同时生效的测试。
- 保留 #332 的 `MEMORY-INVESTIGATION.md`、`src-tauri/src/events.rs`、`scripts/rejected-summary.cjs`；两份 `REPORT.md`/`STATE.md` 冲突取 main 版本并在顶部重写整合记录。未包含任何未跟踪 `VERIFY.md`。

## 冲突处理与行为核对

- `src-tauri/src/analyze.rs`：唯一代码冲突为 `cleanup_scope_verified`，合并为 `!folders.has_rejected_under(root) && !folders.review_blocked()`。保留 #333 的语义：已复核批次在全局范围校验时只受 `review_blocked` 约束，具体目标仍由 `overlaps_change`、批次修订/身份和指纹门禁阻止；清理范围同时保守拒绝任何 rejected 目录。`monitor://event` 改为 `events::emit`，其余 #333 分析/清理路径未改。
- `src-tauri/src/watcher.rs`：自动合并后逐段核对并保留双方行为。live-change-safety 的根身份变化失效、`changed_dirs`/`access_changed` 分类、`note_changed_dirs`（溢出转全局失效）、`changedDirs` 事件字段及 reconcile 事务检查全部保留；#332 的周期 watchdog 仅在显式审计之外运行，使用 ≤65536 全局缓冲/单次扩展的可恢复 DFS 游标，不设置 `again` 或重插根焦点，不再周期性 `mark_audit_unknown`/刷 `fs://stale`，显式审计仍为全量。#332 watchdog 检测到的直接列表变化仍走 #333 的 `note_changed_dirs` 与 `overlaps_change`，新增断言验证二者同时生效。`ScopeStatus` 携带 `rejectedCount/rejectedTruncated/rejectedDigest` 并保持 camelCase。
- `crates/sift-store/src/folders.rs`：保留 #333 的 `changed_dirs`/`review_blocked`/`reset_analysis_scope`/`note_changed_dirs`/`overlaps_change` 及 4096 溢出测试；同时加入 #332 的 `RejectedSummary`、`rejected_summary_under`（≤64 条、序列化 JSON ≤4096 B、顺序无关 digest、truncated）与 `has_rejected_under`，两套测试并存通过。
- `src-tauri/src/{events,scanner,schedule,fetch_queue,tray,lib}.rs`：保留 #333 的异步扫描/订阅/清理门禁逻辑，将所有应用事件发射统一替换为 `events::emit`；新增 `events` 模块的存活状态机、极小 `"1"` 探针（首探 1s、间隔 1s、超时 2s、连续 2 次空响应判死）并在 setup 启动；未发现遗漏的 `app.emit`。
- `src/lib/{store.svelte.ts,ipc.ts}`：保留 #333 的 `changeGap`/`changeAffects`/`changedDirs`、仅排除受影响项、复核/清理/预览安全门禁与 Smart/浏览/环境面板逻辑；同时保留 #332 的 `rejectedCount/rejectedTruncated/rejectedDigest` 保守处理（截断保留权限卡、`onlySkippedUnread=false`、digest 失效、旧 mock 回退）。#332 未改 `types.ts`/`SubPageView.svelte`，无需额外冲突迁移，现有 #333 选择器继续满足全部脚本断言。

## 合并后回归

| 验证 | 结果 |
| --- | --- |
| `pnpm check` | 0 errors、0 warnings；八语各 640 键 |
| `pnpm build` | 通过；Vite 主分块 582.79 kB，仍有超过 500 kB 提示 |
| 11 组 JS 脚本 | 使用隔离 `NODE_PATH=/Users/xiaocy/orca/workspaces/sift/scan-correctness-fix/target/pw/node_modules`（playwright-core 1.66.1 + 本机无头 Chrome）依次运行 quick-view、ai-settings、window-interaction、smart-scan-status、scan-switch、scan-feedback、scan-restore、cleanup-review、scan-regression、scan-perf、rejected-summary，全部退出码 0；未削弱任何断言；状态与日志在 `target/verify332/js-status.txt`、`target/verify332/js-*.log` |
| `cargo check -p sift --locked` | 通过，调整 `buffered_len` 为 `#[cfg(test)]` 后 0 警告 |
| `cargo test --workspace --locked` | 527 通过、0 失败、12 默认忽略（main 517 + #332 新增 9 + 本次合并共存测试 1）；日志 `target/verify332/cargo-test-final.log` |
| ignored watcher 夹具 | `audit_cold_unchanged_then_same_size_replace`、`cold_browse_cost`、`deep_change_latency` 单独通过；`deep_change_latency` 24 次变更为 161.6–171.1 ms（4.01 s） |
| F1/F2 与共存确认 | `watchdog_traversal_covers_70000_child_frontier_without_skipping_grandchildren`（70000 子目录/140001 节点、无跳过、队列峰值 ≤ cap）、`watchdog_traversal_is_bounded_fair_and_covers_deep_tree`、`scope_payload_stays_bounded_with_many_rejected_paths`、`scope_payload_stays_bounded_with_escaped_control_paths`、`rejected_summary_bounds_json_after_escapes_for_many_control_paths`、events 状态机测试均通过；`watchdog_period_makes_progress_without_restarting_or_pinning_audit` 额外断言 watchdog 变化写入 #333 `overlaps_change`，`cleanup_scope_combines_rejected_summary_gate_and_live_change_safety` 断言 rejected 门禁与 `review_blocked`/`analysis_blocked`/`overlaps_change` 同时正确 |
| 卫生检查 | `git diff --check` 通过；无真实密钥、构建产物或 `VERIFY.md` 被跟踪/提交 |

限制与 #332/#333 原文一致：未在真实 Tauri/原生 WebView 上端到端验证 liveness 探针与 watchdog 实机行为，未执行真实清理，未验证跨平台实机；R1 异步命令响应在 WebContent 死亡时单次残留仍是已记录边界。原始日志保留在本地忽略目录 `target/verify332/`。

---

# Sift #333 · 核对并整合未入主干的工作树代码

基线 `main 9a4ada30`，分支 `fancy2110/integrate-worktree-code` 已推送并创建 [PR #202](https://github.com/fancy2110/sift/pull/202)（目标 `main`）。冻结产品 head `2d3cfef` 的 `release-readiness` 与 `build` CI 均通过；未合并、未打标签或发布。检查了全部 15 个 Orca 工作树：未入主干的待整合产品代码是 A（`smart-empty-ui` 的 `28defac`）与 B（`ui-redesign-impl` 的 27 个 tracked 未提交修改）。其余工作树分支的提交均已由 main 中的对应提交包含或等价：`ai-auth-mode 166ea4f` → #315 `e3db6a1`，`scan-idle-motion bee4953/3b68f92` → #300 `4ccbd57/e045c42`，`scan-perf-2 c025e48` → #301 `c3d0e92`，`window-drag-size-fix 98e5fc1` 与 main `a52609e` 等价，`smart-empty-ui` 与 `ui-redesign-impl` 即本次整合对象。其他工作树中未提交的 REPORT/STATE 或研究文档是本地记录，保持原样；`memory-investigate` 的 `watcher.rs` 中有一个未提交的 ignored 诊断测试 `probe_mem332_audit_payload_and_restart`，按“不要动其他工作区”的约束未提交、未合入。

## B 的安全保存与整合

- 在 `/Users/xiaocy/orca/workspaces/sift/ui-redesign-impl` 从 `320d5a6` 新建本地分支 `fancy2110/live-change-safety`，只提交 tracked 修改，commit `34ca465`（27 文件 +561/-162），排除未跟踪的 `VERIFY.md`、`VERIFY-195.md`。原分支 `fancy2110/ui-redesign-impl` 仍指向 `320d5a6`，原工作区只保留这两个未跟踪 VERIFY 文件。
- 以独立提交 `79e41f4` 整合到 `fancy2110/integrate-worktree-code`（26 文件 +491/-161，不含旧的 REPORT/STATE，并适配选择器）。冲突处理保留 main 的安全语义与 B 的变更跟踪：`analyze.rs` 同时保留 #310 的 `batch.admitted`、#309 的 `exact && verified` 根校验和 B 的 `review_blocked`/`overlaps_change` 局部排除；`scanner.rs` 保留 #301 的异步 `scan_subscription` 阻塞池实现并加入 `knownEpoch`/`knownRevision` 与 `changedDirs`；`schedule.rs` 保留分析后 `current()` 复核和 B 的 `analysis_blocked()` 检查；`store.svelte.ts` 合并 quick-view/代/正式范围校验与 `changeGap`/`changeAffects`；`SubPageView.svelte` 把 B 的变更标记与只读横幅接入 28defac 的智能建议 sheet；`ExplorerColumns.svelte` 合并 B 的浏览页头尾/刷新/AI 布局与目录占比、流式分页；`scan-feedback.cjs` 新场景改用 `.smart-entry`，并更新 `scan-trace.cjs` 的失效选择器。

## A 的 cherry-pick 与冲突处理

- `smart-empty-ui` 的 `28defac` 映射为 `2b0191e`（17 文件 +405/-1000）。保留 main 的 #309/#310/#315、#301/#303、窗口与性能修复，同时保留 28defac 的四页签、智能页仅显示扫描建议（手动项不进建议但保留复核）、移除仪表盘路由与 `DashboardView.svelte`/`DiskOverview.svelte`、新增 `EnvironmentPanel.svelte` 置于例行任务下方、磁盘可用空间并入首页浏览入口、`ExplorerColumns.svelte` 的目录占比以及八语新增文案。
- 冲突落点：`HomeView.svelte` 保留 #310 快速查看入口并采用三卡首页；`store.svelte.ts` 保留快速查看/正式范围门禁并合并新的建议过滤；`ExplorerColumns.svelte` 保留 #301 隐藏页流式限制并加入目录占比；`scan-perf.cjs` 保留性能预算并改用 `.browse-entry`/`.fx-more`；`window-interaction.cjs` 不再进入已删除的仪表盘，改为验证设置与浏览页布局；REPORT/STATE 采用当前 main 记录并在本文件重写。

## 本地回归

| 验证 | 结果 |
| --- | --- |
| `pnpm check` | 0 错误、0 警告，八语各 640 键 |
| `pnpm build` | 通过，Vite 主分块 582.51 kB（超过 500 kB 提示仍在） |
| `node scripts/<名称>.cjs` | 用只读 `NODE_PATH=/Users/xiaocy/orca/workspaces/sift/scan-correctness-fix/target/pw/node_modules` 的 playwright-core 1.66.1 运行 quick-view、ai-settings、window-interaction、smart-scan-status、scan-switch、scan-feedback、scan-restore、cleanup-review、scan-regression、scan-perf，全部退出码 0，见 `target/verify333/final/status.txt`。更新后的 `scan-trace.cjs` 用已有 trace 夹具另行通过 |
| `cargo check -p sift --locked` | 通过 |
| `cargo test --workspace --locked` | 517 通过、0 失败、12 默认忽略（main 的 514 项加 B 新增的 3 项） |
| 相关 ignored 夹具 | `audit_cold_unchanged_then_same_size_replace`、`deep_change_latency`、`stop_then_rescan_large_fixture`、`cold_browse_cost`、`scan_children_latency_probe` 五项均通过；大夹具取消后重扫完成 120,080 文件、12,009 目录、49,184,768 字节 |
| 差异与卫生检查 | `git diff --check` 通过；未发现真实令牌/密钥；无 target/构建产物或未跟踪 VERIFY 文件被提交；工作树最终干净 |

以上为合成 IPC、本地 Chrome 与 Rust 测试结果，未在原生 WebView、真实清理或真实磁盘上复验。B 的逻辑经此次整合与回归通过，无待 owner 决策的未整合项。原始日志保留在本地忽略目录 `target/verify333/`。

---

# Sift #316 · 扫描修复、快速查看与 AI 认证整合

[PR #201](https://github.com/fancy2110/sift/pull/201) 继续使用 `fancy2110/scan-correctness-fix`。在 `195dd68` 上将 #315 的 `166ea4f` 拣选为 `e3db6a1`，保留 #309 的 `f9e4237`、`d8da458` 和 #310 的 `ca6e58b`。仅 REPORT.md 和 STATE.md 的开头冲突，按阶段保留原文。下方各阶段的分支、推送状态和测试数字均为当时记录。

## 整合核对

- 以共同基线 `f0cafeaf` 生成两侧补丁，在临时 Git 索引中分别向另一侧重放。除上述两份记录外，结果均与整合树逐字节一致。相对基线共 49 个文件，未改版本、依赖、锁文件或发布工作流。VERIFY.md 仍在本地未跟踪，回归日志保存在忽略目录 `target/verify316/`。
- 核对了 [分析与清理入口](src-tauri/src/analyze.rs) 和 [只读测量](src-tauri/src/quick_view.rs)。预览仍使用独立代号和本地规则，不能作为正式分析或清理依据。清理仍要求正式范围、最新订阅修订、完整且已核实的根、无拒绝项，并校验已复核的对象和删除方式。
- [AI 配置](src-tauri/src/ai_provider.rs)仍须启用并同意才可用于远程调用。自定义请求头不读取旧 Key 或环境 Key，值与公开设置隔离。[请求层](crates/sift-analyze/src/remote.rs)保留脱敏裁决、禁止重定向和错误信息过滤。测试使用合成 IPC、环回 HTTP 和虚构凭据，未连接真实网关。扫描本次变更与测试日志未发现真实凭据。

## 整合后回归

| 验证 | macOS 本地结果 |
| --- | --- |
| `pnpm check`、`pnpm build` | 检查 0 错误、0 警告，八语各 639 键。构建通过，Vite 仍提示主分块 581.55 kB 超过 500 kB。 |
| `node scripts/<名称>.cjs` | 构建后使用 `NODE_PATH="$PWD/target/pw/node_modules"` 的 playwright-core 1.66.1。ai-settings、quick-view、window-interaction、smart-scan-status、scan-switch、scan-feedback、scan-restore、cleanup-review、scan-regression、scan-perf 共 10 组全部通过。前两组各覆盖八语、两种尺寸与浅深色共 32 组布局。性能脚本 7 组样本均无长任务，帧间隔 P95 为 17 ms。 |
| `cargo check -p sift --locked` | 默认及追加 `--no-default-features` 均通过，后者有 14 条未使用变量和代码警告。 |
| `cargo test --workspace --locked` | 514 通过、0 失败、12 默认忽略。包含 scan_integrity 3 项、quick_view 6 项和 #315 新增的 12 项测试，逐项核对通过。 |
| 单独运行 5 项 ignored | 停止后重扫、子目录读取、冷启动审计与同大小替换、冷浏览及深层变动监听均通过。首次在 106,460 个文件取消，重扫完成 120,080 文件、12,009 目录，拒绝和等待均为 0。deep_change_latency 实时接入 live-headless，四个视图各 24 次，P95 为 173–174 ms。 |
| 发布检查 | `python3 scripts/check-release.py readiness` 通过，脚本自测 28 项通过。 |

[PR 检查页](https://github.com/fancy2110/sift/pull/201/checks)按最新提交显示 release-readiness 与 Windows build。后者构建前端、检查 Rust 工作区并编译测试程序。未实测 Windows 运行时、原生 WebView、系统权限、真实清理或在线服务。各阶段的限制详见下文。

---

# Sift #315 · 自定义请求头认证与 Responses API

基线 `main f0cafeaf`，本地分支 `fancy2110/ai-auth-mode`。未改依赖、版本、发布流程、规则引擎或清理授权。

## 配置、协议和隐私

- `crates/sift-store/src/{settings,lib}.rs` 的 `ai.profiles[]` 保留 `endpoint`、`model`、`apiKeyEnv`。新增 `wireApi`（`chat`、`responses`、`anthropic`）与 `requiresOpenaiAuth`。旧单配置仍迁移到 default，老配置缺字段时保留 Key 认证和原来的 Claude 自动识别。自定义请求头对应 `requiresOpenaiAuth: false`，完全跳过环境变量、历史 Key 和 ARK Plan Key 重试。普通 Key 仍支持配置的环境变量（默认 `SIFT_AI_API_KEY`）优先。
- `src-tauri/src/{lib,ai_provider,credentials,analyze,ai_explain,ai_routine}.rs` 统一解析候选裁决、助手、目录解释和例行任务草稿的认证与协议。只在启用且已同意时创建远程配置。保存不触发网络、不自动启用。限流退避和后续批次复核启用状态、同意和当前配置，已发出的请求无法撤回。保留既有批次、提示、脱敏、超时、重试预算、模型护栏及本地回退。
- 请求头值只在写入 IPC 和后端私有凭据文件中传递，`headers: [{name, value}]` 中的 null 仅允许保留同一配置、地址和同名头。应用数据目录 `ai-token-ai-headers-<profile-id>` 保存 JSON（endpoint、fields），Unix 以 0600 创建并原子替换，Windows 沿用用户目录权限。文件未加密。切换认证并保存会移除上一方式的本机凭据，删除配置清理对应凭据。读取仅返回 `headerNames` 和 `hasToken` 等非敏感信息。
- `crates/sift-analyze/src/remote.rs` 共用请求构造，校验 HTTP 名称、大小写重复、控制字符、换行及保留头，标记头值敏感。仅显式配置才会在自定义模式发送 Authorization。自定义认证要求 HTTPS 或本机回环地址。禁止自动重定向，避免转发未知敏感头。HTTP 错误仅报告状态，传输与解析错误使用固定摘要，不回传响应正文、完整 URL 或底层错误链。配置的 Debug 输出隐藏凭据，成功回复中检测到明显凭据回显时拒收。
- Responses 在基础地址后补一次 `/responses`，保留查询参数。请求使用 `model`、`instructions`、`input` 和 `store: false`。三个结构化用途使用 [JSON 模式](https://developers.openai.com/api/docs/guides/structured-outputs?api-mode=responses)的 `text.format.type = json_object`。只接受非流式 `output[].content[]` 中类型为 `output_text` 的 `text` 字段，跳过 reasoning，拒绝未完成、拒答、缺失文本和不支持的工具输出，继续使用原有 JSON 解析与校验。
- `src/lib/components/SettingsDialog.svelte`、`src/lib/{ipc,types,store.svelte,mock/backend}.ts`、`src/lib/locales/*.json` 提供协议、认证、增删及掩码编辑、单行粘贴检查、切换凭据提醒和授权后主动测试。测试只发短提示词，忽略模型内容。中英文 README 说明提供方字段和三行占位请求头的界面映射。没有新增 TOML 导入器。

## 本地验证

| 命令或夹具 | 结果 |
| --- | --- |
| `pnpm check` | 0 错误、0 警告，zh、zh-TW、en、ja、ko、hi、id、ru 各 618 键，键和占位符一致 |
| `pnpm build` | 通过。Vite 主分块 563.30 kB，仍有超过 500 kB 提示 |
| `node scripts/ai-settings.cjs` | 生产包 + 合成 IPC，8 语 × 980×640 和 1280×832 × 浅深色共 32 组通过。覆盖旧配置、添加、切换、保留及删除请求头、无明文回填、非法名称/重复/保留头/换行粘贴、关闭时不测试、启用后测试和横向溢出 |
| 既有 JS 回归 | `node scripts/<名称>.cjs` 分别运行 window-interaction、smart-scan-status、scan-switch、scan-feedback、scan-restore、cleanup-review、scan-regression、scan-perf，八组通过 |
| `cargo check -p sift --locked` | 通过。另加 `--no-default-features` 也通过，后者有 14 条未使用变量和代码警告 |
| `cargo test --workspace --locked` | 498 通过、0 失败、12 默认忽略。新增 12 项，含环回 HTTP、响应解析、超时、限流与撤回同意、重定向、Key 和自定义认证、旧配置、权限和存储隔离 |
| `git diff --check` | 通过 |

浏览器使用独立 `playwright-core@1.62.1` 的 `NODE_PATH` 及本机无头 Chrome。测试只用虚构凭据，断言序列化设置、公开 DTO、调试输出、错误、隔离 Store 实际写出的文件、浏览器可见文本、localStorage 和控制台不含测试凭据。构建与脚本输出保留在忽略目录 `target/ai315/`，未提交。另抽查 980×640 简体中文浅色与深色截图，三行示例值均由密码框遮蔽。

未连接真实网关、未使用真实密钥，未验证特定服务商的模型权限、计费、数据留存或特有响应格式。未做原生 WebView、跨平台实机和 Windows ACL 验收。未打包、推送、创建 PR、合并或发布。

---

# Sift #309 和 #310 · 统一提交与独立验收

[PR #201](https://github.com/fancy2110/sift/pull/201) 从 `fancy2110/scan-correctness-fix` 提交到 `main`。推送前 fetch 核对基线仍为 `f0cafeaf`。P0 保留 `f9e4237`、`d8da458` 两次完整性修复，P1 为 `ca6e58b`。未合并、打标签或发布。各阶段的本地记录保留在下方。

独立验收在 `ca6e58b` 通过。工作树的 VERIFY.md 记录 18 项通过、0 失败、2 受限、3 不支持，未发现阻断问题。验收文件和 target/verify310/ 原始日志留在本地。独立 Rust 探针检查了替换根、越界、深层拒绝和只读行为，前端探针直接调用 Store 与 IPC 检查绕过 UI 的清理请求。正式结果未被预览覆盖。

- macOS arm64 独立复跑 Rust 工作区 502 通过、0 失败、12 默认忽略。P0 scan_integrity 三项、停止后重扫 120,080 文件的夹具、前端检查和构建、八组 JS 回归均通过。独立验收仅复跑一项 ignored 大夹具，下文另列实现方的五项结果。
- [PR 当前检查](https://github.com/fancy2110/sift/pull/201/checks)按提交更新。release-readiness 核对版本、变更日志、发布说明并运行自测。Windows build 构建前端、检查 Rust 工作区并编译测试程序，不执行 Windows 测试用例。

## 非阻断风险与实测边界

- macOS 同一 PreviewRoot 重读根会共享游标。当前每次测量新开根且仅读一次。规则命中仅统计已建树目录，深层命中可能少计，文件和字节仍计入实测。
- 计划检查与登记执行日期之间存在竞态，当日计划可能被跳过。预览可能与已开始的正式分析、清理或独立授权规则短暂并行，不向这些路径提供清理依据。关闭预览后若立即清理，后端可能仍拒绝请求。
- Windows 固定目录后仍按路径枚举，目录被替换的竞态尚未实机验证。未在真实 WebView、选择面板、TCC、读屏、回收站或无人值守清理环境验收。未验证 Windows 和 Linux 运行时、网络卷、云占位、卷热插拔、完整预算耗尽及整卷速度对照。

---

# Sift #310 · 快速查看与指定目录只读扫描

分支 `fancy2110/scan-correctness-fix` 在 P0 #309 的 `d8da458` 上追加 P1。保留两次 P0 提交。本次仅本地交付，未改版本、依赖、锁文件或发布流程。下面的 #309 及更早记录是各阶段当时的状态。

## 用户流程与范围

- [首页](src/views/HomeView.svelte)保留[整卷扫描开关](src/lib/components/ScanSwitch.svelte)，增加快速查看与选择文件夹。正式扫描、分析、切换和清理进行中禁用两个预览入口。通过[已有单选对话框](src/lib/dialog.ts)添加目录，直接入口取消选择会返回首页。下载、桌面、用户缓存由系统已知目录 API 解析，全部默认不勾选。不会递归搜索 home 或自动补扫其他位置。
- [QuickView.svelte](src/lib/components/QuickView.svelte) 使用原生模态框，明确说明范围和只读限制。勾选后按顺序逐根实测，同一路径只列一次，嵌套目录各自展示，不做共同父目录、跨根加总或整卷估算。每根展示状态，完整行另有时间、大小、文件数及本地目录规则命中数。未扫、拒绝、需权限、失败、部分及停止均以 — 表示未知。只有完整测量能显示 0 B。没有清理、批准或加入复核入口。
- 可以停止当前读取和余下任务、重新选择、Esc 返回。进入正式扫描会清空预览并走原有切换与清空选择确认。多个卷按已知挂载点最长组件前缀分别提供整卷入口，按钮显示实际扫描的挂载点。无法匹配时不代选其他卷。界面只保留这次对话框的数据，未提供后台补全、历史学习、增量回放或远端 AI。

## 隔离和硬门禁

| 落点 | 约束和验证 |
|---|---|
| [quick_view.rs](src-tauri/src/quick_view.rs)、[lib.rs](src-tauri/src/lib.rs) | 单独注册 quick_locations、begin_quick_view、measure_folder、close_quick_view。原生端分配 2⁵² 以上的独立代号，每次请求绑定递增序号和根，旧关闭命令不能取消新代。测量器只持有控制句柄和本地树，不持有正式 Store 或 AppHandle。结果以 purpose=preview 单次返回，不发正式批次，不安装正式树、订阅、链接账本、权限卡或历史记录。 |
| [engine.rs](crates/sift-scan/src/engine.rs)、[dir.rs](crates/sift-platform/src/dir.rs)、[scoped.rs](crates/sift-platform/src/dir/scoped.rs) | 复用 thorough 策略和 P0 计数，使用 NullJournal，禁用真实路径焦点查找、授权决策和结束后刷新。普通与超深目录均走同一限定读取器。拒绝相对路径、上跳和别名，Unix 固定根描述符并逐级 openat 禁止跟随链接、核对设备号，macOS 根另用 O_NOFOLLOW_ANY。Windows 按目录句柄检查重解析点和卷序列号。结束复核根身份，任何缺口不发布完整数字。 |
| [rules.rs](crates/sift-analyze/src/rules.rs)、quick_view::classify | 只记录树内完整且非根、非受保护位置、非包内的目录名称命中数。通过注入的目录分类器检查传入路径。废纸篓规则不调用 home、数据目录或挂载卷探测。路径没有交给正式 Analyzer、环境盘点、文件或重复检测、命令、模型及网络。没有候选路径、判定或可回收量。 |
| [scanner.rs](src-tauri/src/scanner.rs)、[analyze.rs](src-tauri/src/analyze.rs) | cleanup_ready 同时检查正式代区间和无活动预览。clean_paths 在原有 gate 内通过 ReviewedBatch::admitted 再核对用途、代与正式根，validate 也独立拒绝预览。未带 purpose 的旧协议仍需满足正式代条件。mark_path 和正式分析入口在预览中拒绝。P0 的完整性、订阅版本、对象身份及删除方式校验保留。 |
| [schedule.rs](src-tauri/src/schedule.rs)、现有 tray 和 monitor | 计划在已有扫描或预览时延后，启动自己的系统卷扫描，按正式根和代复查。独立授权规则仍走其原有执行器。托盘仍只读正式 last_root，显式启动正式扫描会取消预览。monitor 继续只读正式 Store 的 CleanupSource，未收到预览数据。没有替换或暂停正式 watcher。 |
| [store.svelte.ts](src/lib/store.svelte.ts)、[review.ts](src/lib/review.ts)、[ipc.ts](src/lib/ipc.ts)、[mock](src/lib/mock/backend.ts)、[八语](src/lib/locales/) | canClean、eligible、review、clean 和 IPC 分层拒绝预览。预览不复用正式进度、容量、选中项、分析或缓存。检查本地代、原生代、序号、用途和根。离开时释放控制句柄，迟到响应直接丢弃。 |

## 本地验证

测试使用 macOS 合成目录和 Chrome 合成 Tauri IPC。日志与截图仅保留在本工作树 [target/310/](target/310/)。浏览器沿用工作树隔离的 Playwright Core，运行时设置 `export NODE_PATH="$PWD/target/pw/node_modules"`。

| 命令 | 结果 |
|---|---|
| `cargo check -p sift --locked`、`cargo test --workspace --locked` | [编译检查](target/310/cargo-check.log)通过，[502 通过、0 失败、12 默认忽略](target/310/workspace-final.log)。新增 7 项，另扩展正式准入与批次测试。覆盖真实引擎取消、换代、链接和替换根、深层 chmod 000 拒绝后恢复、规则输入、正式树和索引保留、权限计数、环境时间、verdict、cleanable、history、计划、托盘和监控源。 |
| `cargo test -p sift-store --locked --test scan_integrity` | [P0 三项均通过](target/310/scan-integrity.log)，含深层计数和拒绝、局部缩小及失去根记录。 |
| `cargo test -p sift --lib --locked <测试名> -- --ignored --nocapture` | [另跑五项通过](target/310/ignored-status)。[大夹具](target/310/stop_then_rescan_large_fixture.log)首轮 79,560 文件取消，重扫 120,080 文件、12,009 目录。另有[百万索引](target/310/scan_children_latency_probe.log)、[监听审计](target/310/audit_cold_unchanged_then_same_size_replace.log)、[冷启动](target/310/cold_browse_cost.log)。[deep_change_latency](target/310/deep_change_latency.log) 合并标准输出和错误流实时传给 `node scripts/live-headless.cjs`，[四视图各 24 次 P95 均为 172 ms](target/310/live-headless.log)。 |
| `pnpm check`、`pnpm build` | [0 错误、0 警告，8 语各 626 键](target/310/check.log)。[构建成功](target/310/build.log)，Vite 仍提示主 JS 576.00 kB 超过 500 kB。 |
| `node scripts/quick-view.cjs target/310/screens` | [新增夹具](scripts/quick-view.cjs)和[最终结果](target/310/quick-view-final.log)。验证默认不勾选、目录选择和取消、单根、跨卷、未知与真空目录、权限、部分、失败、旧序号、停止余下任务、重选、离开时迟到响应、恢复正式结果及外部正式扫描接管。首轮发现 Esc 焦点未恢复，已修复。8 语 × 浅深 × 980×640 和 1280×832 共 32 组，检查长路径、无溢出、无原始键和无清理调用。共 69 张[截图](target/310/screens/)，示例为[首页](target/310/screens/zh-980-light-home.png)、[选择](target/310/screens/en-980-dark-selection.png)、[结果](target/310/screens/zh-1280-light-results.png)及[异常](target/310/screens/edge-cases.png)。 |
| `node scripts/<脚本名>.cjs` | [退出码](target/310/final-status)均为 0。[scan-regression](target/310/scan-regression.log)增加模拟绕过 UI 的拒绝测试。[scan-switch](target/310/scan-switch.log)、[scan-feedback](target/310/scan-feedback.log)、[scan-restore](target/310/scan-restore.log)、[cleanup-review](target/310/cleanup-review.log)、[smart-scan-status](target/310/smart-scan-status.log)、[scan-perf](target/310/scan-perf.log)通过。七个性能场景无长任务，帧间隔 P95 均为 17 ms。 |

## 边界

未在真实桌面 Tauri 窗口操作系统选择面板、TCC、读屏或真实清理。托盘和定时入口验证覆盖共享状态及门禁，未触发真实无人值守删除。未实测 Windows、Linux、网络盘、云占位文件、移动卷热插拔或特殊挂载。Windows 预览保守拒绝 UNC 和设备路径，Linux 描述符读取依赖 /proc。预览按测量时点显示，期间并发编辑不保证原子快照。深度和树预算外的文件仍参与测量，规则只计入已建树的目录。没有进行整卷速度对照，未宣称提速比例。

---

# Sift #309 · 扫描计数、覆盖状态与局部重扫

工作树 `fancy2110/scan-correctness-fix`，基线 main `f0cafeaf`。本地修复 #304、#306 的两项清理前提。没有加入快速扫描入口，没有改动版本、依赖、发布流程或清理回执。

## 独立验收后的加固

在 `f9e4237` 上追加修复。以下复现和日志位于本工作树的 `target/harden309/`，不随 Git 提交。

- **父级证明**。将独立脚本 `target/verify309/proof_revival_tmp.rs` 临时放入 Store 集成测试目录，执行 `cargo test -p sift-store --locked --test proof_revival_tmp -- --nocapture`。仅更新 `/a` 时，[原先](target/harden309/proof-before.log)根的 exact、verified 从双假变为双真。[复测](target/harden309/proof-after.log)仅把前置签名断言改为应为空，更新后根可显示 0 B，仍为双假、Partial。正式回归还注入了旧库残留签名和 exact 为真但未验证的行。
- **写入和读取**。[scan_write.rs](crates/sift-store/src/scan_write.rs) 和 [folder_db.rs](crates/sift-store/src/folder_db.rs) 在部分测量、分页暂存及重算降级时清空签名。查询忽略旧库未验证或非精确行的签名。仅有子项变化时，`write_live` 必须有原本精确且已验证的父级基线，旧签名或已有列表都不能替代。直接重读父目录也须子目录均已验证且精确才能确认，内存索引采用相同子项条件。
- **跨批监听**。收紧条件后，[原先的 27 层移入测试](target/harden309/watcher.log)暴露了对旧列表复用的依赖。[watcher.rs](src-tauri/src/watcher.rs) 在子目录新获证明时将仍为 Partial 的父目录放回正常读取队列，沿用原有时间和字节限制。测试等待根证明和大小同时收敛，再核验每层。单跑[约 294 ms](target/harden309/watcher-after.log)，仍在原 2 秒上限内。
- **根读取失败**。现有 [scanner.rs](src-tauri/src/scanner.rs) 已预存根键路径，正常拒绝事件可调用 `reject`。在集成测试模拟仅从列表取路径的消费者，移除目录时空事务[仍留下 4,096 B](target/harden309/root-before.log)。现在完成扫描时调用 `finish_for_root`，无根记录就按请求根写入拒绝，并在同一事务撤销外层证明。根路径不符则回滚。真实引擎分别测试根被删除、根被普通文件替换，均无列表、denied=1、awaiting=0。当前索引和重开后均显示根 Rejected、无大小，两级祖先 0 B、双假。取消和失败的扫描仍不提交。
- **验证**。[工作区 Rust 测试](target/harden309/workspace-final.log) 495 通过、0 失败、12 默认忽略。`cargo check -p sift --locked` 通过。按下表命令单跑五项 ignored 全部通过，首轮在 95,290 文件取消，重扫 120,080 文件、12,009 目录。百万目录读取 10 个子项约 17 μs，实时四视图各 24 次 P95 为 178 ms。`pnpm check`、`pnpm build`、scan-regression、cleanup-review、scan-feedback 和 scan-restore 通过，Vite 仍提示主分块超过 500 kB。沿用下文实机验证边界。

## 首次修复的复现与结果

在本机 macOS 的合成临时目录上，先在基线跑同进程、同一 SQLite 索引的六轮扫描，再用相同夹具复跑。每个普通小文件写入 1 B，以下体积按 `symlink_metadata` 的分配块数 × 512 计算。目录数含根和尝试读取但被拒绝的目录。

| 场景 | 修复前 | 修复后 |
|---|---|---|
| 深 200 层，每层 100 文件 | 树与索引 81,920,000 B，进度只报 6,400 文件、66 目录、26,214,400 B | 进度 20,000 文件、201 目录、逻辑 20,000 B，分配 81,920,000 B，与树及索引一致 |
| 第 100 层 chmod 000 | 树与索引降到 40,550,400 B，仍为 exact、verified，拒绝和待授权均为 0 | 9,900 文件、101 目录、逻辑 9,900 B、分配 40,550,400 B，denied=1、awaiting=0。根和已记录祖先为 Partial，两项证明均失效，清理被阻止 |
| 恢复权限再整扫 | 进度仍低报 | 回到 20,000 文件、81,920,000 B，无拒绝，根恢复两项证明 |
| 100 叶整树 253,411,328 B，删除 128 MiB 后只扫 b0/l00 | 叶变为 409,600 B，整树仍为 253,411,328 B，两项证明均为真 | 叶仍精确，整树为 119,193,600 B，两项证明均为假。再整扫保持该体积并恢复精确 |

原始日志见[基线](target/before309.log)及[修复后](target/after309.log)。本机 `target/replay309.sh` 可在对应源码上用 `sh target/replay309.sh before` 或 `sh target/replay309.sh after` 复跑。脚本临时放入 `repro309.rs`，执行 `cargo test -p sift-store --locked --test repro309 -- --nocapture` 后移除。两版探针的差别是读取新增的 partial 标记。脚本、日志和构建产物均不提交。新检出可直接运行下方已提交的集成测试。

## 根因与实现

- [engine.rs](crates/sift-scan/src/engine.rs) 的 `walk_untracked` 先前只返回普通文件数与大小，丢掉尾页读取错误。`process_result` 又只算一次目录工作量。现在按实际遍历合并目录、文件、两种字节、拒绝和跨卷跳过，已发页只记一次。Link 在 Sized 之前单独经 `account_file` 和全局硬链接表计费。父目录收到汇总时直接入账，所有子任务结束后再向上结算。跟踪列表已出页后失败会中止提交。
- [dir.rs](crates/sift-platform/src/dir.rs) 为不建树的遍历关闭 macOS 子目录预开，并检查名称边界。[scan.rs](crates/sift-core/src/scan.rs) 与 [tree.rs](crates/sift-core/src/tree.rs) 区分未建树的子项与不完整的测量。深度和节点预算限制常驻记录，成功遍历仍能得到精确的父级合计。未建树子项没有独立证明或直接删除许可，旧子树记录会清掉。读取失败、名称不能无损表示、Unix 卷身份不明、硬链接表满等情况保守降级。`mark_partial` 沿父链标记，`flush_progress` 和授权刷新都会传递覆盖状态。
- [scanner.rs](src-tauri/src/scanner.rs) 将 partial 与权限状态一起用于写库和展示。深层无法提供授权卡时计入 denied，沿用 `cleanup_ready` 的拒绝门禁。100% 仍表示本轮工作已结算。[analyzer.rs](crates/sift-analyze/src/analyzer.rs) 跳过部分覆盖的目录，[analyze.rs](src-tauri/src/analyze.rs) 在原有检查外要求范围根同时 exact 和 verified。
- 原 SQLite 重算只修复精确父级低于子项合计的情况，无法证明旧高值是否仍可信。[scan_write.rs](crates/sift-store/src/scan_write.rs) 的 `finish` 保留范围内本轮引擎测量，[folder_db.rs](crates/sift-store/src/folder_db.rs) 的 `refresh_scan_ancestors` 在同一事务从近到远重算现有外层祖先，保留直属文件贡献，撤销 exact、verified、旧签名及普通 live 列表。仅子项的后续监听更新不能重建丢失的父级证明。单根整卷扫描无需再为此遍历全库。[folders.rs](crates/sift-store/src/folders.rs) 的纯内存回退直接使外层祖先大小未知。

## 验证

| 命令或场景 | 本机结果 |
|---|---|
| `cargo test -p sift-store --locked --test scan_integrity` | [两项集成测试](crates/sift-store/tests/scan_integrity.rs)通过。同一 Store 与真实引擎，独立按设备号、inode 去重，对照深层父链及进度、树、索引。覆盖拒绝与恢复、旧范围记录、缩小、删除、改名、新增和硬链接 |
| `cargo test --workspace --locked` | [493 通过、0 失败、12 默认忽略](target/workspace309.log)。含硬链接表耗尽、多个分支共享 inode、分页后注入失败、清理准入、SQLite 回滚、数据库重开、根 / 和多级祖先失效 |
| `cargo check -p sift --locked` | [通过](target/cargo-check309.log) |
| `cargo test -p sift --lib --locked <测试名> -- --ignored --nocapture` | [stop_then_rescan_large_fixture](target/stop_then_rescan_large_fixture.log) 首代在 90,590 文件取消，重扫 120,080 文件、12,009 目录，0 拒绝。[scan_children_latency_probe](target/scan_children_latency_probe.log)、[audit_cold_unchanged_then_same_size_replace](target/audit_cold_unchanged_then_same_size_replace.log)、[cold_browse_cost](target/cold_browse_cost.log) 通过 |
| 同上运行 [deep_change_latency](target/deep_change_latency.log)，合并标准输出和错误流并实时传给 `node scripts/live-headless.cjs` | [四视图各 24 次](target/live-headless.log)通过，P95 176–177 ms |
| `pnpm check`、`pnpm build` | [0 错误、0 警告，8 语各 605 键](target/pnpm-check309.log)。[构建成功](target/pnpm-build309.log)，Vite 仍提示主 JS 557.75 kB 超过 500 kB |
| `node scripts/<脚本名>.cjs` | [scan-regression](target/js-scan309.log)、[cleanup-review](target/cleanup-review.log)、[scan-feedback](target/scan-feedback.log)、[scan-restore](target/scan-restore.log) 均通过。浏览器测试首次与构建重叠，找不到 dist/index.html，构建结束后重跑通过。Playwright Core 1.66.1 离线装入 target/pw，NODE_PATH 指向其 node_modules |

## 边界

当前每个 ScanWrite 对应一个扫描根。外层合计会混用旧兄弟与直属文件，故只作部分结果，不能证明新的去重归属。未做多根、跨设备、真实整盘/TCC 授权、Windows/Linux 实机或原生 WebView 和真实删除验证。拒绝测试使用本机临时目录权限与引擎注入，表满用缩小的硬链接表测试，未实际耗尽 400 万节点。上述计时是本机样本。

---

# Sift #305 · 窗口与扫描体验整合回归

在 `fancy2110/integrate-ui-perf-fixes` 上从 main `2ccb8185`（1.0.0）依次 cherry-pick 下列提交。仅两份交付记录冲突，按条目保留了原记录。以独立临时 Git 索引从同一基线重放五份补丁，核对 38 个实现、配置和脚本文件与整合结果完全一致。未引入其他工作树的工作文件、依赖、锁文件变更或构建产物。

| 条目 | 原提交 → 本分支 | 交叉检查 |
|---|---|---|
| #298 | `98e5fc13` → `a52609e` | 仅本地 main 窗口添加拖动权限。启动 1080×680、居中、限制溢出，最小 980×640。三页静态标题可拖动，按钮、输入、页签和复核弹窗保持交互。 |
| #300 | `3b68f92c` → `e045c42`，`bee4953a` → `4ccbd57` | 空闲 12°/秒，双圈时钟就绪后用 680 ms 加速至外圈 185°/秒、内圈 −40.7°/秒。停止、完成、失败用 760 ms 回到慢转，减弱动态暂停。 |
| #301 | `c025e48d` → `c3d0e92` | 订阅在阻塞线程池读取原子快照，相关命令异步执行，watcher 请求串行。合并列表通知，以 Set 去重。子页延迟挂载，按 48、160、300 行分步显示，验证第 181 行下钻返回焦点。 |
| #303 | `ba78c761` → `d1cd739` | 智能建议只读状态保留一处提示、一个重扫主按钮和按需出现的权限入口，保留旧建议禁用、未知回执和复核约束。目录占用页保留自身状态。 |

## 在同一构建上的验证

macOS arm64，Node 24.22.3、pnpm 12.18.0、Rust 1.100.1。在 `target/integration/pw` 离线安装 `playwright-core@1.66.1`，设置 `NODE_PATH` 指向其中的 node_modules，截图按脚本使用参数或 `SIFT_SHOTS`。本次日志、图片与指标只保留在本地 `target/integration/`。

- `pnpm check` 通过，0 错误、0 警告，8 种语言各 605 键。 `pnpm build` 通过，Vite 提示主 JS 557.75 kB 超过 500 kB。
- `window-interaction.cjs` 用锁定的 Tauri 拖动脚本验证三平台分支及 IPC 命令。生成的能力清单确认仅限本地 main。 `smart-scan-status.cjs` 验证权限抽屉、Esc 还焦、键盘重扫及只读保护。另在 target 临时副本扩展视口循环，八语 × 980×640、1080×680、1280×832 × 浅深主题共 48 组过期空态均无溢出。
- `scan-switch.cjs`、`scan-feedback.cjs`、`scan-restore.cjs`、`cleanup-review.cjs`、`scan-regression.cjs` 通过。覆盖首启和减速中重启、切换减弱动态、取消与恢复、权限变化、深页返回、13 组清理复核、旧扫描代及过期结果的清理拦截。
- `node scripts/scan-perf.cjs dist target/integration/perf` 七场景通过原预算，帧间隔 P95 均 17 ms，最大 33 ms，长任务与逐帧 SVG 变换写入均为 0。空闲 2,566 ms 内主线程忙碌 79 ms，浏览和目录大小更新分别为 403、344 ms，切页打开 105、108 ms，空格到发出停止命令 29 ms。
- `cargo check -p sift --locked`、`cargo test --workspace --locked` 通过，486 通过、0 失败、12 默认忽略。另跑 #301「重跑」中列出的五项 ignored 全通过。大目录首代在 91,360 文件处取消，重扫完成 120,080 文件、12,009 目录。百万目录取 10 个子项用时 17 μs。实时管道 `deep_change_latency` → `live-headless.cjs` 四视图各 24 次，P95 为 176–177 ms，最大 179 ms。另一次读取已保存日志只用于核对数据，回读延迟不计作实时指标。
- `python3 scripts/check-release.py readiness` 及 `python3 -m unittest discover -s scripts/tests -p 'test_*.py'`（28 项）通过。 `git diff --check` 通过。

## 验收范围

Chrome 使用本地生产包、合成 IPC 和隔离数据。真实系统权限、清理和回收站、原生 WebView 鼠标拖动与边角缩放、多屏和跨平台实机、读屏及功耗仍待手测。性能结果是本次样本，原 #300、#301 记录中的额外探针偏差和偶发长帧仍需关注。打包与远端检查结果见对应 PR。

---

下文为各来源分支的历史记录。各自的本地路径、分支状态和实验数据只对应当时的测试环境。

# Sift #303 · 智能建议过期空态

分支 `fancy2110/smart-empty-ui`，基线 `2ccb8185`（Sift 1.0.0）。只改本地工作树的界面、文案、浏览器夹具与交付记录。

## 复现与取舍

对照原附件，用 `scan-feedback.cjs` 的合成桥完成一次扫描，保留一个未授权目录，再发送同时带有 `stale` 和 `analysisStale` 的同代文件变更事件。基线中，`partialScan` 触发紫色横幅，`analysisStale` 清空建议并触发居中空态。底栏又显示过期原因，短时通知还可能给出第二个重扫入口。对比图使用合成卷 `/Synthetic/Small`，基线先关闭短时通知以匹配附件。

- **聚合提示。** 在原有卡片的页签下用一处左对齐状态区说明原因、只读限制和下一步。空态下操作紧跟说明，有建议时改为横向紧凑排列。容量区和底栏不再复述，空态底栏改放扫描范围并隐藏无项目可操作的筛选项，保留禁用的清理确认。切到目录占用仍能看到磁盘状态。
- **明确操作。** 主按钮沿用 `store.rescan()`。有权限限制时才提供带未读数的「查看权限」，通过 `showPermissions()` 打开共享抽屉，避免暗示所有系统保护目录都能授权。只在智能建议自身已提供重扫操作时隐去浮动通知，其他页面沿用原来的通知时限。
- **状态优先级。** 未知清理回执单独提示待核实，避免误报文件变化。分析失败或未完成时保留具体状态，额外错误仍用警报呈现，与标题相同的失败原因在状态区只显示一次。正常无建议、仅看已选为空和计划任务提示仍有各自语义。
- **不变的约束。** 核对过 `src/lib/store.svelte.ts`、`src/lib/review.ts` 和共享权限抽屉。未修改扫描代、范围、授权、复核、清理门槛、重扫确认或后端代码。未改版本、依赖、发布流程和其他工作树。未推送、开 PR、合并或发布。

## 改动文件

| 文件 | 内容 |
|---|---|
| `src/views/SubPageView.svelte`、`src/lib/components/{SmartScanStatus,DiskOverview,ChangeNotice}.svelte` | 合并异常状态，按内容切换布局，统一行动入口和读屏提示 |
| `src/lib/locales/{zh,zh-TW,en,ja,ko,hi,id,ru}.json` | 新增只读说明、部分结果提示、带数量的权限入口三个键 |
| `scripts/{smart-scan-status,scan-feedback,scan-restore,cleanup-review}.cjs` | 生产包浏览器回归与截图 |
| `REPORT.md`、`STATE.md` | 交付记录，保留既有报告 |

## 截图与检查

截图和原始日志在本工作树的 `target/ui-303/`，按仓库规则留在本地。基线由 `node target/ui-303/before.cjs` 加载改动前的构建产物生成。

| 视口 | 基线 | 改后 |
|---|---|---|
| 980 × 640 | [中文浅色](target/ui-303/screens/before-zh-light-980.png) · [英文深色](target/ui-303/screens/before-en-dark-980.png) | [中文浅色](target/ui-303/screens/after-zh-light-980.png) · [英文深色](target/ui-303/screens/after-en-dark-980.png) |
| 1280 × 832 | [中文深色](target/ui-303/screens/before-zh-dark-1280.png) · [英文浅色](target/ui-303/screens/before-en-light-1280.png) | [中文深色](target/ui-303/screens/after-zh-dark-1280.png) · [英文浅色](target/ui-303/screens/after-en-light-1280.png) |

[全部截图](target/ui-303/screens/) 还包括两种尺寸的中英文浅深色完整组合、[部分结果](target/ui-303/screens/partial-empty.png)、[权限抽屉](target/ui-303/screens/drawer.png)、[权限已恢复](target/ui-303/screens/scan-restore/two-stale-2.png)、[过期但有列表](target/ui-303/screens/rows-zh-dark-980.png)、[俄语长文](target/ui-303/screens/rows-ru-dark-980.png)、[扫描失败](target/ui-303/screens/scan-feedback/smart-failed.png)和[分析失败](target/ui-303/screens/scan-feedback/smart-analysis-error.png)。

环境为 Node 24.22.3、pnpm 12.18.0 和本机无头 Chrome。默认依赖没有 `playwright-core`，通过 `npm install --offline --prefix target/ui-303/deps --no-audit --no-fund playwright-core@1.66.1` 隔离安装。运行浏览器脚本前设置 `export NODE_PATH="$PWD/target/ui-303/deps/node_modules"`。仅加载本地 dist，拦截外部请求。详见[退出码](target/ui-303/logs/results.txt)和[日志](target/ui-303/logs/)。

| 命令 | 结果 |
|---|---|
| `pnpm check` | 通过，0 错误、0 警告，8 个字典各 605 键，占位符一致 |
| `pnpm build` | 通过，Vite 沿用主分块超过 500 kB 的提示（基线 553.82 kB，本次 556.70 kB） |
| `node scripts/scan-feedback.cjs target/ui-303/screens/scan-feedback` | 通过，停止、未分析、分析失败、扫描失败均有单一重扫入口。两个卷均验证轮询不会自动清理或重启，手动点击仅重扫原范围一次 |
| `node scripts/scan-restore.cjs target/ui-303/screens/scan-restore` | 通过，部分恢复保留权限入口，全部恢复隐藏入口，建议仍只读 |
| `node scripts/cleanup-review.cjs` | 13 个场景通过，含取消重扫保留选择与还焦、共享授权、跳过、系统保护、异常回执 |
| `node scripts/scan-regression.cjs` | 通过，过期、部分、未核实、批次与方式变化仍阻止清理 |
| `node scripts/scan-switch.cjs` | 通过，首页通知、目录占用、建议、计时、键盘与动效回归正常 |
| `node scripts/smart-scan-status.cjs target/ui-303/screens` | 新夹具 8 语通过，验证过期提示唯一、主按钮唯一、权限数、抽屉 Esc 还焦、键盘重扫、保留旧列表时禁用勾选，以及窄屏浅深色布局 |

临时预览曾在构建完成前读到旧包，之后宽泛的按钮定位又匹配到了两个入口。构建完成后按主要操作定位，预览正常。初次目检发现部分失败与权限恢复截图处于页面淡入阶段，夹具已改为检查祖先元素透明度并重跑。复查中英文两种尺寸、深浅色、无权限缺口、失败与俄语长文等样例，状态与操作清晰，未见遮挡或溢出。

## 未验证边界

本次仅使用合成事件和浏览器生产包。未执行真实磁盘扫描、系统权限变更、文件清理或原生 Tauri WebView、读屏软件、跨平台字体及放大显示测试。八语已检查键、占位符与布局，未做各语言母语审校。

---

# Sift #301 · 扫描启动、事件突发与提交阶段的主线程阻塞

基线 `2ccb8185`（1.0.0，已含 #196），仅本地分支 `fancy2110/scan-perf-2`。在临时目录复现了两处问题。

* Tauri 的同步 `scan_subscription` 与扫描发布共用 `start_gate` 和队列读屏障。故意让订阅碰上最终索引提交，同步派发卡住 **132.715 ms**。改后派发 **0.017 ms**，快照仍在后台等待完整提交。轮询并非每次都会撞上这把锁。
* 扫描泵的 64 ms 窗口还会在发现或大小记录达到 2,000 条时提前刷新。实录 59 个间隔里 55 个短于 64 ms，中位 8.003 ms，最短 1.216 ms。原来的定频测试没有覆盖宽目录反复扩张、每批复制及排序全量可见子树、同步更新两个面板、隐式读完全部文件和目录页。基线 Chrome 目录页出现 3 次长任务，WebKit 帧间隔 p95 达 62 ms。

## 启动与后台线程核查

| 路径 | 证据与改动 |
|---|---|
| 点击、命令、监听 | `AppStore.init` 注册监听，点击只重置状态、发 `start_scan`，在 epoch 返回前缓存早到事件。原 `src-tauri/src/scanner.rs::start_scan` 已用 `spawn_blocking`，派发仅 0.303 ms。保留拒绝重复启动、安装新代、启动失败终态、停止和完成顺序。没有在扫描就绪前提前确认成功。 |
| 根与枚举 | Store 在应用初始化时打开。旧 control 关闭、卷剩余空间、路径与策略、平台 watcher 注册、首次 journal 打开、根身份与连续性检查、扫描任务创建均在启动工作线程。watcher 先注册再开始走树以防漏变更，事件循环另启线程。托盘与计划任务分别走 `sift-tray-scan` 和 `sift-schedule`。引擎 coordinator 和 workers 负责枚举、权限、目录大小与聚合。 |
| 发布与读取 | `sift-tauri-scan` 在后台更新索引、写入、发 batch/done。分页和目录请求走异步命令及 FetchQueue，大小树与 `analyze_current`（规则、分析、持久化）走阻塞池。订阅改为阻塞池内按原顺序加锁、返回同样的原子快照。epoch、revision、快照序号和 generation 校验保留。取消、暂停、恢复、焦点仍只获取短锁发送控制信号，不等提交。 |
| 邻接命令 | `scanner.rs` 的授权、`watcher.rs` 冷订阅、`size_tree.rs` 缓存批读、`analyze.rs` 监控状态与建议持久化、`apps.rs` 环境快照改用 `#[tauri::command(async)]`。锁定版本的 tauri-macros 走异步运行时，避免同步派发时等待锁、平台调用或数据库。前端 `src/lib/ipc.ts` 串行发 watcher 请求，维护切页时焦点、验证票据与取消顺序。这些旁路是代码审查发现的潜在阻塞，未逐项计时。 |
| Tauri → WebView | 锁定的 Tauri 3 alpha 在调用者侧 `EmitArgs::new` 序列化，`emit_js_script` 生成 JS 字面量交给 WebView eval。新录制到 done 前 60 次 Rust batch emit 含序列化和本地监听合计 24.212 ms，最大 2.149 ms，约占扫描墙钟的 1.7%，发生在泵线程。原生 Wry 调度与 WK 跨进程成本未测。WebView 必须接收事件、解析数据并更新 DOM。 |

## 实录与复现

`scripts/record-scan-trace.py` 在 target 下创建一次性源码副本，装入 `scripts/scan-trace.rs`。Tauri MockRuntime 的 `on_message` 走真实命令宏和 Rust 的 `app.listen`，隔离 Store、journal、原生 watcher、扫描泵、分析和分页。不开原生窗口，不扫用户目录。测试只在新建的临时树中造数据，扫描时只读，结束后移除。非 root Unix 用户运行，需可用约 1 GiB 临时数据空间及编译空间。

- 24,000 个一级项目，各 5 个文件，6,000 个含 node_modules，60 个 9 MiB 文件。另有 10,000 个散文件、3 个 16 MiB 文件和一个 mode 000 目录。两版均得到 **130,003 文件、30,002 目录、862,076,928 字节、1 待授权、0 拒绝、63 个分析候选**，完成 100%，无取消或失败。
- 基线实录从 started 到 done 共 62 条事件。60 个 batch 共 23,022,831 字节，最大 648,447 字节，含 24,002 条 discovered、76,628 条 sized、1 条权限和 4 个 progress。单批最多 2,000 条 discovered 或 2,004 条 sized（事件处理完后检查阈值）。首批 124.8 ms，首次计数进度 650.0 ms。另录实际 `list_dir_entries`、`list_dir_files`、`scan_children` 及分析回复。旧 UI 每轮读 114+81 页共 18,711,020 字节，完成与新 Store revision 使合计达到 **390 页、37,422,040 字节**。首个文件页 54.87 ms、目录子页 102.28 ms，都是异步等待。
- 启动派发 / 收到 epoch / 首批 / 首次进度 / done / 分析命令耗时（ms）基线 0.303 / 55.73 / 124.8 / 650.0 / 1370.36 / 47.54，修改后 0.255 / 47.96 / 118.5 / 713.0 / 1452.46 / 46.60。扫描约 9.49 万 → 8.95 万文件/秒，另一次修改后 1723.27 ms。吞吐有波动，未证实加速。首批与提交时的订阅派发从 2.161 / 132.715 降至 0.016 / 0.017 ms，含等待的回复为 2.238 / 143.874 ms。另一轮派发 0.022 / 0.020 ms。测试主动对齐提交，量的是最坏时序风险。
- `scripts/scan-trace.cjs` 加载生产 dist，复用 `scan-feedback.cjs` 的 bridge，把同一录制按原相对时刻用定时器派发，经 JS 字面量解析和真实 Svelte 监听器。读页按请求回复，轮询用最终 revision，分析用实际响应及耗时，监控、建议等外围接口用夹具。每视图单独打开，200 ms 后点击目录或浏览器。采集到分析返回、轮询完成后再等 350 ms。另起一页在首次进度后按 Space 停止。原生后台与回放并非同时运行。回放命令返回时间由录制驱动。

## 同轨回放前后对照

基线录制，1280 × 832，Chrome 159.0.8154.113 和 WebKit 27.2。表中时间均为 ms。busy 是 CDP TaskDuration 差值。长任务与 LoAF 来自 PerformanceObserver，WebKit 不支持的项记为 —。打开耗时从触发切页计到 rAF 见到首行，帧间隔取 rAF 回调实到时间。

| 场景 | busy | 长任务数 / 最长 | LoAF 数 | 帧间隔 p95 / 最大 | 打开 | 事件最大延后 | DOM 变更记录 |
|---|---:|---:|---:|---:|---:|---:|---:|
| Chrome 首页 | 486→182 | 0/0→0/0 | 0→0 | 21/29→22/24 | — | 23→5 | 36→36 |
| Chrome 目录 | 907→279 | 3/68→0/0 | 4→0 | 44/76→23/27 | 66→21 | 81→8 | 21078→2677 |
| Chrome 浏览器 | 787→319 | 0/0→0/0 | 1→0 | 26/55→23/33 | 51→23 | 60→11 | 19032→5353 |
| WebKit 首页 | — | — | — | 26/31→19/28 | — | 14→6 | 36→36 |
| WebKit 目录 | — | — | — | 62/131→27/41 | 141→33 | 108→15 | 21378→2677 |
| WebKit 浏览器 | — | — | — | 32/66→23/44 | 66→35 | 53→12 | 19332→5353 |

- Chrome 目录页 busy 降 69%。脚本 658→161（占 busy 73%→58%），样式与布局 76→44（8%→16%）。事件解析 87→87、同步处理 207→13、回调返回到下一个微任务 253→4，基线分别约 10%、23%、28%。微任务是 Svelte 即时刷新近似值，延时合并后的列表成本计在 busy 内。各计时口径交叠，不相加估算 CPU。目录页隐藏的 300 行降至 0。WebKit 目录解析 185→195、同步处理 148→15、微任务 387→7，解析仍占明显成本，未压缩或丢弃事件。
- 首页点击处理 / 首帧 / 命令返回 / 首次进度，Chrome 6/28/62/653→6/26/62/653，WebKit 3/15/58/656→3/14/57/656。点击后 0–1 ms 内发命令。Chrome 首页 done / 分析后触发建议 1371/1420→1373/1424。Space 到取消 IPC（含 Playwright 往返）Chrome 3→2，WebKit 7→7。启动同步路径未见稳定长任务，无法断言已复现 owner 机器上的每一种首帧卡顿。

## 修复范围

- `src/lib/store.svelte.ts` 增量维护子路径 Set，根预览全为固定工作集，不再逐批遍历复制做淘汰。明细快照按需生成，历史快照保持不可变。自动根只消费目录流，显式下钻仍走原有文件与子目录分页，正式浏览仍取 `list_dir_entries`。仅在挂载时排序，合并 64 ms 内列表通知，原始批记录、权限、进度与完成仍即时处理。重扫会清理计时器。分析结果按数组替换，按路径首次命中建索引，避免逐行查找全表。
- `src/views/SubPageView.svelte`、`src/lib/components/{DiskOverview,ExplorerColumns}.svelte`、`src/lib/streamPage.svelte.ts` 延后非活动页首次挂载，扫描时只生成活动页的行，复用 SVG 图标定义。流式首屏先显示 48 行，32/64 ms 后扩到 160/300 行。再次进入保留已渲染深度以便找回焦点。没有增加逐帧 JS 写入或改变转环、扫描协议、清理逻辑、设置和版本。
- `scripts/scan-regression.cjs` 与 `scripts/live-headless.cjs` 跟踪实际 getter 与排序方法，回归重复路径、状态更新与快照。原 `scripts/scan-perf.cjs` 增加流式第 181 行下钻返回焦点校验，原预算不变。

## 重跑

在已安装项目依赖、本机 Chrome 及 Rust 工具链的 macOS 普通用户下执行。脚本依赖另装在 target，仓库无需更改依赖。使用锁定依赖编译后，录制器可离线运行。

```sh
pnpm check
pnpm build
cargo check -p sift --locked
cargo test --workspace --locked
npm install --prefix target/301/tools playwright-core@1.66.1
export NODE_PATH="$PWD/target/301/tools/node_modules"
export PLAYWRIGHT_BROWSERS_PATH="$PWD/target/301/pw"
node "$NODE_PATH/playwright-core/cli.js" install webkit
SIFT_ASSERT_DISPATCH=1 python3 scripts/record-scan-trace.py
node scripts/scan-trace.cjs target/scan-trace.json dist target/replay-ch
node scripts/scan-trace.cjs target/scan-trace.json dist target/replay-wk --webkit
for test in scan-regression scan-switch scan-feedback scan-restore cleanup-review scan-perf
do
  node "scripts/$test.cjs"
done
for test in stop_then_rescan_large_fixture scan_children_latency_probe audit_cold_unchanged_then_same_size_replace cold_browse_cost
do
  cargo test -p sift --lib --locked "$test" -- --ignored --nocapture
done
cargo test -p sift --lib --locked deep_change_latency -- --ignored --nocapture 2>&1 | node scripts/live-headless.cjs
```

比较旧版时先在独立临时副本中构建 `2ccb8185`，用上述两个回放命令替换 dist 参数并加 `--record`（仅跳过性能预算），两版必须共用一份 trace。若要重新采集旧后端，复制本次录制脚本到该副本，去掉 SIFT_ASSERT_DISPATCH。录制器只对临时副本打开 Tauri test 特性并补上锁定的 3.0.0-alpha.2 mock_context 遗漏的 `app_directories_override` 默认值。首次直接启用该特性编译失败，临时补全后通过。应用依赖及 Cargo.lock 未改动。

断言覆盖启动及订阅同步派发 <16 ms，点击处理与进入 invoke 各 ≤16 ms，首帧 ≤50 ms，首次进度相对实录延后 ≤75 ms，批处理峰值 ≤25 ms，帧间隔 p95 ≤34 ms、最大 ≤75 ms，事件延后 ≤75 ms，Space 到取消命令 <150 ms，Chrome 主线程 <550 ms 且无长任务。还核验完整批次、大小与首行排序、图标、权限详情、停止代号、无多余整目录读页及无隐藏流式行。

## 验证与边界

- `pnpm check` 0 错误、0 警告，八种语言各 602 键通过。`pnpm build` 成功，Vite 仍提示主 chunk 超过 500 kB。`cargo check -p sift --locked` 成功，`cargo test --workspace --locked` 486 通过、0 失败、12 默认忽略。另跑上列 5 个 ignored 均通过。第 1 代在 46,610 文件处取消，第 2 代完成 120,080 文件和 12,009 目录。1,111,111 个目录索引每次取 10 个子项 20 μs。deep_change_latency 经 live-headless 四视图各 24 次，p95 168–169 ms，最大 169 ms。
- `scan-regression`、`scan-switch`、`scan-feedback`、`scan-restore`、`cleanup-review` 全通过。覆盖错误、旧 epoch、停止、切页、权限、复核与回执、深页恢复。最终 `scan-perf` 六场景长任务与逐帧旋转写入均为 0，p95/最大均为 17/17 ms，大小场景主线程 Explorer 140 ms、目录 126 ms，滚动 67 ms、停止 25 ms。增加下钻焦点断言后曾有一轮首页 seed 1098 ms 超过 200 ms，未放宽预算，同版本复跑 37 ms，焦点断言两轮均通过。
- 本机 macOS、bench-fast 优化构建与无头浏览器。使用临时 Store 预打开 journal、注入隔离环境缓存，避免真实应用清单、外部模型或用户文件。未计入冷启动首次开库、真实系统权限弹窗、大规模权限风暴、海量分析候选、整盘及慢卷竞争。未做原生 WKWebView 窗口、GPU、Tauri Wry 全链路或打包签名验证。系统权限用普通 POSIX 拒读模拟，停止响应计到发命令，实际取消与重扫另由 Rust 测试验证。
- 额外的新录制回放（23,294,296 字节）WebKit 三视图通过。Chrome 共四次，两次完整通过，两次首页帧间隔超标。一次在点击后约 49 ms 起出现 259 ms 长帧，首个数据批延后约 191 ms，长任务 0。另一次在约 1.1 秒处出现 162 ms 间隔，LoAF 139.8 ms、blockingDuration 0、scripts 为空、样式 0.1 ms、事件最大延后 6 ms。补存 LoAF 明细后不再只有时长。相同浏览器单独 12 秒空白页 rAF 对照峰值 24.7 ms。后一次完整回放三视图最大间隔 25/34/29 ms，长任务 0。**仍有偶发长帧，无法从这些样本归因到具体的原生调度、渲染或应用逻辑**。没有放宽预算、排除长帧或把 WebKit 不支持的指标算成零。
- 结果与日志保留于本地 `target/301`（基线实录 `real.json`，回放 `ch-base`、`wk-base`、`ch-check`、`wk-check`，异常 `ch-new`、`ch-r2-new`，通过 `ch-r1-new`、`ch-r3-new`、`wk-r1-new`），新实录在 `target/scan-trace.json`，均不纳入 Git。

---

# Sift #300 · 扫描开关空闲慢转

基于 Sift 1.0.0 `2ccb8185`，仅在本地分支 `fancy2110/scan-idle-motion` 修改。

## 行为与文件

- `src/lib/components/ScanSwitch.svelte` 复用外弧和内圈各自的 Web Animations 时钟。初始空闲时外弧顺时针 12°/秒，30 秒一圈。启动扫描后从当前角度和转速平滑加速，680 ms 达到 185°/秒，内圈反向转速为外弧的 22%。请求停止、完成或失败时用 760 ms 降至 12°/秒，内圈停转。已停止、分析中和展示建议时继续慢转。
- 仅在加减速期间用帧回调调整播放速率。匀速时由浏览器持续播放。开启减弱动态会取消调速、暂停双层旋转并清除回弹，关闭后按当前扫描状态恢复。进度、中心内容、计时、焦点和点击范围沿用原逻辑。
- `scripts/scan-switch.cjs` 使用浏览器动画时间和矩阵角度验证方向、速度及加减速中途的角位移，覆盖跨越 ±180° 的情况。另测分析等待、失败和运行时切换减弱动态。`scripts/scan-perf.cjs` 新增启动扫描前的空闲采样，沿用原预算。`REPORT.md`、`STATE.md` 记录本次交付。

## 首次启动时的内圈修复

独立验收在 `3b68f92` 发现首次启动时内圈偶尔冻结。用同一探针复测该构建，15 次首启中有 8 次在约 350 ms 时仍为 `pending`，播放速率已经升高，动画时间却停在 0。对旧构建单独运行新增的首启测试也在第一个采样点捕获了该缺陷，见 [对照日志](target/inner-fix/logs/control.log)。

`ScanSwitch.svelte` 在任一动画等待启动时暂缓写入速率，避免每帧调整速率反复推迟播放。两个时钟就绪后按原时间轴一起调速，保留当前角度和 680/760 ms 时长。内圈从静止加速至 −40.7°/秒。`scripts/scan-switch.cjs` 在调速时长的 25%、50%、75%、100% 检查两圈实际矩阵角度和内圈各段平均速度，覆盖首次启动、停稳后重启和取消应答后等待 150、300、450 ms 的三次快速重启。

独立验收探针在两个独立目录各跑一次 `inner`，合计 30 次首启（鼠标、键盘、脚本点击和长按）与 6 次停稳后重启均平滑。30 次首启在约 350 ms 时内圈均已转过 2.30° 至 2.66°，无待启动动画，约 750 ms 时已转过 15.92° 至 17.18°。另跑 `ramp`、`rapid`、`reduced` 均通过，实测 680 ms 内圈位移 −13.13°，扫描匀速采样期间应用帧回调为 0 次。原始记录见[旧构建](target/inner-fix/before/inner-ramp.json)、[修复后第一轮](target/inner-fix/probe/inner-ramp.json)及[第二轮](target/inner-repeat/probe/inner-ramp.json)。

## 修复后本地验证

使用 Node 24.22.3 和 Chrome 159.0.8154.113。浏览器脚本通过合成 Tauri 桥访问本地构建产物。独立安装 playwright-core 1.66.1，执行时设置 `export NODE_PATH="$PWD/target/scan-idle/node_modules" SIFT_SHOTS="$PWD/target/inner-fix/screens"`。[日志](target/inner-fix/logs/)、[截图](target/inner-fix/screens/)与[性能数据](target/inner-fix/scan-perf/)均未提交。

| 命令 | 结果 |
|---|---|
| `pnpm check` | 通过，0 错误、0 警告，8 个字典各 602 键。 |
| `pnpm build` | 通过，Vite 提示主分块 553.84 kB 超过 500 kB。 |
| `node scripts/scan-switch.cjs "$SIFT_SHOTS"` | 通过。空闲、取消等待、已停止、分析、建议就绪、失败及恢复慢转时外弧和内圈分别为 12 和 0°/秒。扫描中为 185 和 −41°/秒。减弱动态时均为 0。按压回弹峰值 1.01185，角度连续性、计时、进度、圆边点击、Enter、Space 和焦点恢复通过。检查 1280×832 与 980×640 截图及溢出断言，未见布局回归。 |
| `node scripts/scan-feedback.cjs` | 通过，覆盖慢启动取消、快速完成、失败恢复和失效重扫。 |
| `node scripts/cleanup-review.cjs` | 13 个复核场景通过。 |
| `node scripts/scan-regression.cjs` | 通过，覆盖目录规模、过期事件、取消与回执校验。 |
| `node scripts/scan-restore.cjs` | 通过，覆盖冷启动、权限恢复、深层导航及窗口宽窄切换。 |
| `node scripts/scan-perf.cjs dist target/inner-fix/scan-perf` | 7 个场景及交互预算通过。空闲采样 2562 ms，主线程忙碌 28 ms（预算 250 ms），脚本 2 ms，DOM 变更 0 次。所有场景长任务与 SVG `transform` 属性写入均为 0，帧间隔 P95 为 17 ms。 |

额外运行独立验收的 `perf` 探针未通过。首次及单独复跑的空闲回调间隔 P95 均为 22 ms，超过该探针的 20 ms 限值。串行对照[旧构建](target/inner-fix/logs/perf-pair-before.log)与[修复后](target/inner-fix/logs/perf-pair-probe.log)也均为 22 ms，5 秒空闲期间应用帧回调、DOM 变更和长任务均为 0。该探针以回调内的 `performance.now()` 计时，到空闲断言处中止。仓库的 `scan-perf.cjs` 采用浏览器提供的帧时间戳，两项检查均保留原阈值。

本次未在原生 Tauri WebView 或真实磁盘扫描中验证动效和功耗。未改版本、依赖或发布流程，未推送、开 PR、合并或发布。

---

# Sift #298 · 恢复窗口拖动并缩小初始尺寸

基线为 main `2ccb8185`（Sift 1.0.0），本地分支 `fancy2110/window-drag-size-fix`。仅修改本工作树，不改发布流程、版本、依赖或用户应用。

## 诊断与改动

- **移动窗口**。macOS 使用原生装饰、`titleBarStyle: Overlay` 和 `hiddenTitle: true`，内容覆盖标题栏。当前仓库实际锁定 Tauri Rust/API `3.0.0-alpha.2`、CLI `3.0.0-alpha.3`，配置 schema 为 3。查验该版本的 `src/window/scripts/drag.js` 和构建生成的 ACL，`core:default` 包含双击用的 `allow-internal-toggle-maximize`，缺少拖动用的 `allow-start-dragging`。在 `src-tauri/capabilities/default.json` 仅给本地 main 窗口补齐后者。没有额外 JS 监听器、重复调用 `startDragging()` 或新增调整尺寸权限。
- **命中范围**。当前没有共享 TopBar。原首页和子页的无值属性只命中元素本身，仪表盘没有拖动区。`src/views/HomeView.svelte` 和 `DashboardView.svelte` 的页头改用 `data-tauri-drag-region="deep"`，覆盖空白、品牌、卷名、图标和静态标题。Tauri 沿事件路径遇到按钮、输入等交互元素即停止。`SubPageView.svelte` 保留页头直接拖动，仅对左侧卷名组开启 deep，避免标签条和嵌在页头内的清理复核弹窗成为拖动区。未更改布局。`src/App.svelte` 和 `src/app.css` 原有 macOS 顶部留白继续生效，背景层忽略指针，未发现常驻拦截层或 CSS 拖动逻辑。
- **缩放**。原生 `decorations`、`resizable`、`maximizable` 默认均为 true，`transparent` 为 false，无最大宽高、启动最大化或后端尺寸覆盖。没有证据表明边缘缩放被关闭，原尺寸过大会使部分边缘难以触及。保留系统边框、窗口控制和边角缩放。Windows/Linux 保留原生标题栏，Linux 的最大化和位置也受窗口管理器控制。
- **初始尺寸**。`src-tauri/tauri.conf.json` 从 1280×832 改为 **1080×680** 逻辑像素，原高度已超过 800，未发现物理像素倍乘。启用 `center` 和 `preventOverflow`，由 Wry 按显示器可用工作区约束初始尺寸并居中。1280×800 和 1440×900 分别留出 120 和 220 逻辑像素的总高度供菜单栏、Dock 等使用。保留 **980×640** 的可读下限，沿用现有紧凑布局。可用空间低于最小尺寸加系统边框时仍无法保证完全容纳。

## 验证

以下命令在本工作树 macOS arm64 上通过。[日志](target/window-298/logs/) 和 [截图](target/window-298/screens/) 仅留本地。浏览器测试使用独立无头 Chrome、合成数据和本地 dist，拦截外部请求。

| 命令 | 结果 |
|---|---|
| `pnpm check` | 0 错误，0 警告，8 种语言各 602 键通过。 |
| `pnpm build` | 通过。主 JS 553.83 kB，Vite 提示分块超过 500 kB。 |
| `cargo check -p sift --locked` | 通过，构建生成的 main 能力清单含拖动权限。 |
| `cargo test -p sift --lib --locked` | 81 通过，0 失败，8 默认忽略。 |
| `CI=true pnpm tauri build` | 通过。生成本地 [Sift.app](target/release/bundle/macos/Sift.app) 和 [arm64 DMG](target/release/bundle/dmg/Sift_1.0.0_aarch64.dmg)。另有既有标识符 `com.sift.app` 以 .app 结尾的提示。未安装、发布或启动该应用。 |
| `node scripts/window-interaction.cjs target/window-298/screens` | 新增夹具验证配置和权限，从 Cargo 锁定依赖加载真实拖动脚本，模拟 IPC。macOS 分支 1080×680、980×640，Windows/Linux 分支 980×640 全通过。三页空白双击发出拖动和最大化切换命令，静态标题可拖动，设置、输入、标签、返回正常且不发拖动命令，复核弹窗无 deep 祖先。检查关键控件边界和 macOS 左上 80×24 留白。 |
| `node scripts/scan-switch.cjs target/window-298/screens/scan` | 既有 1280×832、980×640 的扫描开关、深浅主题、目录、建议、键盘和溢出检查通过。 |
| `node scripts/cleanup-review.cjs` | 复核弹窗等 13 场景通过。 |
| `git diff --cached --check` | 通过。 |

复跑浏览器检查前先执行上表前端构建和 Cargo 检查，再运行 `npm install --prefix "$PWD/target/window-298" --ignore-scripts --no-audit --no-fund playwright-core@1.66.1`，设置 `export NODE_PATH="$PWD/target/window-298/node_modules"`。已目检 [默认首页](target/window-298/screens/macos-1080-hub.png)、[小窗子页](target/window-298/screens/macos-980-sp-head.png) 和 [小窗仪表盘](target/window-298/screens/macos-980-d-head.png)。

**原生隔离检查**。使用本次 debug 依赖临时编译 [独立 Wry 探针](target/window-298/native.rs)，运行 `target/window-298/native`，读取同一窗口配置并覆盖为隐藏、无焦点，独立标识符，无 WebView、业务服务或托盘。[实测记录](target/window-298/logs/native.log) 显示 2× 屏幕可用区为 1728×1084，起点 (0, 33)，内外尺寸均为 1080×680，居中位置 (324, 235)。AppKit 最小尺寸为 980×640，三个原生按钮范围在 x=9–69、y=9–23。可移动、可调整大小、有装饰、允许最大化均为真。程序移至 (336, 245)，依次调整为 980×640、1100×700、1080×680，窗口始终隐藏。首次立即读取位置时仍是旧值，确认 Tao 异步处理后让主线程事件循环处理队列再读取，复测通过。探针与编译产物仅留本地。

## 仍需手动验收

未操作用户桌面或正在运行的 Sift。浏览器验证到 IPC 命令边界，隐藏窗口验证原生几何属性。真实 WKWebView 鼠标拖动、边角命中、最大化/还原、不同屏幕及 Windows/Linux 原生行为仍需在隔离桌面检查。

1. 在 1280×800、1440×900 逻辑分辨率下分别冷启动，显示菜单栏和 Dock，检查居中、四边可触达、红黄绿按钮无遮挡。切换缩放比例复查。
2. 在首页空白、品牌、卷名，子页空白和卷名，仪表盘标题处按住左键移动并松开。用设置按钮、输入框、标签、返回和复核弹窗确认点击、输入与选择不会带动窗口。
3. 拖动四边和四角，缩至 980×640 后继续缩小应受限，再拉大。确认首页四卡、扫描圆、标签和子页操作区可用。双击页头空白进行最大化和还原，检查系统窗口按钮。Windows/Linux 同时检查原生标题栏与边框。

---

以下为既有记录。

# Sift #186 · 整圆扫描开关（历史记录）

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
