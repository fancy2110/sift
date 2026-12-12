# Item 141 — 减内存优化后数据对不齐：根因分析 + 复现证据

调查范围：v0.6.2（#183 边扫边 spill 到 SQLite、#184 前端按需子树、#185 journal 回收）之后的
数据对不齐。未改动任何功能代码；仅新增一个诊断 harness
（`crates/sift-store/examples/repro_align.rs`）。引擎（sift-core / sift-scan）与 0.6.1 逐字节相同
（`git diff v0.6.1..HEAD --stat -- crates/sift-scan crates/sift-core` 为空），0.6.2 只动了 store/前端。

## 结论（TL;DR）

**可稳定复现**：一次扫描被中断后，下次扫描从 journal 恢复（resume）时，SQLite 目录索引里
**父目录总大小 < 其子目录之和**（最多几百个目录，约占非叶目录 3–12%）。该错误大小被标记为
`exact`，`recompute_all_sizes` 有意不修 exact 值，因此**跨重启持久**。前端 drill 现在直接读
这个索引（B2 `scan_children`），于是 drill 里父项显示 638,976 B、其 25 个子项合计 1,114,112 B，
父项对不上子项之和；而分析页（smart list）读的是引擎扫描树（结构已错乱），两者数字也不同。

根因在**引擎的 journal 恢复逻辑**（`crates/sift-scan/src/engine.rs::scan_with_journal`，
2026-09-30 `3c752d1` 引入，0.6.1/0.6.2 均存在），不是 0.6.2 的 spill / 前端缓存本身引入；
但 0.6.2 把它变成了**用户能直接看到并持久化**的问题（见 §4）。

## 1. 复现步骤（可执行）

```sh
# 1) 造一个合成目录树（~9,901 目录，超出 4096 LRU 上限）
python3 - <<'EOF'
import os, random
random.seed(11)
root = "/tmp/align-synth"
for i in range(300):
    d = f"{root}/top{i:04d}"; os.makedirs(d, exist_ok=True)
    for j in range(25):
        sd = f"{d}/sub{j:02d}"; os.makedirs(sd, exist_ok=True)
        for k in range(2):
            open(f"{sd}/f{k}.dat","wb").write(os.urandom(random.randint(100,30_000)))
        if j % 4 == 0:
            os.makedirs(f"{sd}/nested", exist_ok=True)
            for k in range(2):
                open(f"{sd}/nested/g{k}.dat","wb").write(os.urandom(random.randint(500,50_000)))
    open(f"{d}/direct.bin","wb").write(os.urandom(random.randint(500,40_000)))
EOF

# 2) 跑诊断 harness（真实引擎 + 真实 journal + 与 app 一致的 event pump，spilled 索引）
cd <sift worktree>
cargo run --release -p sift-store --example repro_align -- /tmp/align-synth /tmp/align-scratch --interrupt
#   --interrupt 在扫描 ~50% 时 cancel，然后用同一 journal 恢复扫描（与 app 行为一致）
```

## 2. 实际输出（对不齐的数字例子）

```
interrupted after 4950 listed dirs of ~9901
pump_live: adopted=3351 listed=6550 sized=6550 sized_skipped_no_path=0 ...
after-resume recompute_all_sizes changed: 1          # ← 只修了 1 个（inexact）父项
VALIDATE(after resume) directories=2402 listing_mismatches=0 size_mismatches=187
VALIDATE(after restart) directories=2402 listing_mismatches=0 size_mismatches=187  # 重启后仍在
```

单个例子（`folder-index.sqlite` 直接查）：

```
parent row:  ('/tmp/align-synth/top0098', 638976, 1, 0)   # exact=1（“已测量”），verified=0
children:    (25, 1114112)                                 # 25 个子目录，合计 1,114,112 B
du -sk /tmp/align-synth/top0098                            # 1108 → 1,134,592 B（真实值）
```

- 父项存储 638,976 B，**恰好等于** 7 个“重新遍历”的子目录之和；18 个“从 journal 恢复（closed）”
  的子目录（合计 475,136 B）+ 直属文件（~20 KB）丢失。
- 不同中断点均复现：~20% → 68 处；~50% → 186–187 处；~80% → 283 处（非叶父目录共 2402）。
- 对照（无中断的完整扫描）：`VALIDATE directories=2402 size_mismatches=0` —— spill 本身一致。
- 前端（B2）对照（`--frontend-sim`，按 `store.svelte.ts` 的 256 节点 LRU 规则对真实事件流做
  无头模拟，含扫描中两次 drill）：缓存内 256/256 个可见节点与后端一致，0 处不一致 → B2 前端
  逻辑与后端保持同步，问题在后端数值 vs 真实磁盘（以及不同视图之间）。

## 3. 根因定位（文件 / 函数 / 机制）

**引擎（sift-scan，先于 0.6.2 存在，0.6.1↔0.6.2 未变）**

`crates/sift-scan/src/engine.rs` `ScanEngine::scan_with_journal` 恢复 journal 中的 closed 目录：

```rust
let parent_index = adopted_index.get(&d.parent_key).copied().unwrap_or(0);   // ← 0 = ROOT
let node_index = tree_inner.adopt_node(parent_index, ...);
```

- 中断时**仍打开**的目录会被 `journal.prune_open` 丢弃 → 不在 `adopted_index` 里。
- 若一个 closed 子目录的父目录当时还开着（被 prune），`parent_index` 落到 `0`（根节点），
  **该 closed 子目录被挂到根上**（引擎树路径变成 `/tmp/align-synth/sub11`，少了 `topXXXX` 一层）。
- 恢复后的遍历重新发现父目录（全新节点，size=0），其 re-list 对 adopted closed 子目录执行
  `continue`（“Closed subtree: skip it entirely; its aggregate already pre-charged the parent at
  adoption”——见 entries 循环里 `state.adopted_closed.contains(&key_text)` 分支）。但**父节点是
  新建的，从未收到 pre-charge** → 父目录关闭时 total = 仅重遍历的子目录之和，丢掉了 adopted 子目录。
- 引擎随后发出**偏小的最终 `DirectorySized`**（如 top0098 = 638,976）。

证据：resume 后引擎树里 `ENGINE-TREE root=/tmp/align-synth has 3349 adopted-looking children
under ROOT`，例如 `under-root: /tmp/align-synth/sub11`；这些目录的 size 全对，只是挂错了父。

**pump + FolderIndex（0.6.2 的存储路径，忠实传播）**

`src-tauri/src/scanner.rs::pump_events` 对 `!pending` 的 `DirectorySized` 调
`apply_measured_size(path, size, true)`（exact=true）。FolderIndex 的边是按 path 派生的
（`apply_scan_nodes` 里 `parent = Path::parent`），所以 **SQLite 里的结构是对的**（25 个子目录
都挂在 top0098 下、size 全对），只有父目录 total 是引擎给的小值。

**为什么修不回来**

- `recompute_all_sizes` → `folder_db.rs::recompute_derived` 只修 `exact=0` 的父项
  （`AND sizes.exact = 0 AND sizes.size != sums.total`）。这里的父项是 `exact=1` → 不修
  （“measured totals are authoritative”，但这次 measured 值本身就是错的）。
- 应用里唯一的扫描后 heal 入口 `scan_index_ingest`（`src-tauri/src/size_tree.rs`，内部调
  `recompute_all_sizes`）是**死代码**：前端从未调用 `scanIndexIngest`（ipc.ts 只定义不调用）。
- 于是错误值写入 SQLite 并**跨重启持久**（`VALIDATE(after restart)` 同样 187 处）。

## 4. 为什么 0.6.2 之后用户才“看到”对不齐（0.6.2 引入的是可见性）

1. #183 让**启动即 spilled**（`store.rs`：`enable_spilled(db)` 无条件启用），扫描直接写 SQLite，
   恢复期错误值成为跨重启的持久浏览源。
2. #184 让 drill 改读 FolderIndex（`scan_children`）：SQLite 边按 path 派生、结构正确 → drill 里
   25 个子项**全部列出且大小正确**，父项 total 却对不上 → 父项 vs 子项之和的对不齐**首次在 drill
   视图内直接可见**。0.6.1 的 drill 渲染的是引擎树（adopted 子目录被挂到根，父目录下只显示 7 个子项，
   视图内部反而“自洽”），且扫描结束后 drill 与 size-tree 两套数据来源不一致，但用户看到的是同一个
   视图内的自洽数字。
3. 分析页（smart list）读引擎树（`analyze.rs` `manager.last_tree()`），引擎树结构已错乱
   （子目录挂在根下）→ 与 drill（SQLite）数字不同 → 跨视图对不齐。

对照嫌疑排查结论（任务清单 1–6）：
1. **sized 事件 vs 前端缓存（B2）**：无头模拟 + 代码走查确认无问题——可见节点（当前目录、
   面包屑链、当前目录的直接子项）始终在工作集内不被驱逐，sized 事件按 path 命中；catch-up
   （discovered 只物化当前节点的子项 + scan_children 按需读取）覆盖所有可见场景。`loadChildren`
   的 fast path（settled + 缓存）会跳过重查询，但大小仍经 sized 事件持续更新，不会冻结。
2. **spill 读一致性**：`get_node/get_size/children_entry/sizes_for` LRU miss 均穿透 SQLite；
   `recompute_size_ancestors` 用完整 children+sizes 求和；完整扫描 0 mismatch。
3. **scan_children vs explorer**：数据源按设计不同（drill=测量 total，explorer=实时 FS 条目），
   非缺陷；真正的问题是 §3 的父项下计数。
4. **TreeValidation**：resume 流程下稳定非零（见 §2），是对齐问题的直接证据。
5. **debit/清理**：未复现问题（前端 `pruneIds`/`debitFileFromAncestors` 与后端 `debit` 同增量镜像）。
6. **Calibrated/estimated**：与本次复现无关（合成树无权限/校准路径）。

## 5. 修复建议（当时供决策；§7 已按 owner 决策实施 B）

**A. 引擎侧（根治，sift-scan，约 10 行）**：`scan_with_journal` 恢复时，若 restored 目录的父
不在 `adopted_index`，不要 `unwrap_or(0)` 挂根——记录为“待挂靠”，等父目录在恢复遍历中被重新发现
（re-list）时再挂靠（或按 `d.parent_key` 建立父节点）。同时把 re-list 里
“adopted closed 子目录 skip” 分支改为：父节点是新建（未 pre-charge）时仍把子节点/其 aggregate
并入。影响面：仅 journal-resume 路径；需补一个“中断→恢复”端到端测试。

**B. 存储侧（不动引擎，最小）**：`folder_db.rs::recompute_derived` 增加一类修复——
`stored < child_sum`（且所有子项都有 size）的 exact 父项也重算为子项之和。语义安全：measured
total 含直属文件，正常时恒 ≥ 子项之和，`stored < child_sum` 必为异常（audit 也按此判 anomaly）。
再把 `scan_index_ingest` 从死代码接回（前端 `scan://done` 后调用一次），即可在每次扫描（含
resume）后自愈。影响面：一次 SQL 变更 + 一次前端调用；不改引擎。

建议组合：A 根治 + B 兜底（B 能修复历史已污染的索引）。

## 6. 遗留 / 边界

- 未测真实 macOS 权限路径（TCC awaiting/refresh）与 `Calibrated`；合成树无权限目录，但
  awaiting 流程的 `finish_refresh_root` 会发 `!pending DirectorySized`，与本次根因无关。
- 0.6.2 之前（0.6.1）同一 resume 缺陷在 size-tree / 引擎树里同样存在，只是可见形态不同
  （drill 内自洽）。若产品历史上未见该问题，可能因用户很少在扫描中退出 app；0.6.2 后
  drill 直接读 SQLite 使其必然可见。
- 复现 harness 保留在 `crates/sift-store/examples/repro_align.rs`（`--interrupt` /
  `--live-pump` / `--frontend-sim` / `--browse` / `--no-heal` / `--heal-only` 模式），供回归验证。

## 7. Fix B 已实施（owner 决策：只做 B，不动引擎）

决策：只做存储侧自愈（建议 §5B），引擎（sift-scan/sift-core）保持基准。改动：

1. **`crates/sift-store/src/folder_db.rs::recompute_derived`**：新增自愈规则——`exact=1`
   父项若 `stored < child_sum` 且所有直接子目录都有 size（`missing = 0`），重算为子项之和
   （写回为 derived，`exact=0`）。现有两条规则（缺父项 total、inexact 不符）保持不变；
   `LEFT JOIN` 让 `sums` CTE 顺带算出 `missing`，单次 SQL 扫描完成。
2. **`src-tauri/src/size_tree.rs::scan_index_ingest`**：从死代码接回为扫描完成后的自愈入口。
   空 entries 也执行 `recompute_all_sizes` + `snapshot_tree`（保留原有 entries 应用逻辑，
   前端不再回推全量节点）。
3. **`src/lib/store.svelte.ts::handleScanDone`**：`scan://done` 后调 `scanIndexIngest([])`
   一次（try/catch 兜底，heal 失败不阻塞分析）；mock backend 加 no-op 分支。
4. 新增测试：folder_db 3 项（heal undercounted exact / 跳过 missing-children / 幂等稳定）、
   folders 1 项（spilled 全链路 heal + validate 自洽）。

### 修复前后数字（同一合成树：9,901 目录，~50% 中断点）

| 指标 | 修复前 | 修复后 |
| --- | --- | --- |
| `recompute_all_sizes` changed（resume 后） | 1（只修了 1 个 inexact 父项） | **187**（全部下计数父项一次修完） |
| `VALIDATE(after resume)` size_mismatches | 186–187 | **0** |
| `VALIDATE(after restart)` size_mismatches | 186–187（跨重启持久） | **0** |
| 例：`top0098` stored（exact=1） | 638,976（子项合计 1,114,112） | 1,114,112（derived，== 子项之和） |
| 完整扫描对照（--live-pump） | 0 | 0（无回归） |
| 前端模拟对照（--frontend-sim） | 0 | 0（无回归） |

污染历史索引（`--interrupt --no-heal` 构造 → 重启仍 187 处）→ `--heal-only` 一次：
`before: size_mismatches=187 → recompute_all_sizes changed: 187 → after: 0`。

### 验证

- `cargo test --workspace` 全绿（sift-store 115 项 = 原 111 + 新 4；其余 crate 无回归）。
- clippy：改动文件（folder_db.rs / folders.rs / size_tree.rs / repro_align.rs）0 warning
  （剩余 warning 均在未改动的 maintenance.rs / journal_sqlite.rs）。
- harness 复现/验证：见上表；`repro_align` 新增 `--no-heal`（构造污染）与 `--heal-only`
  （对既有索引跑一次自愈）。

### 已知边界（Fix B 的固有近似）

- 治愈值是子项之和（derived）：含直属文件的父项会略低于真实值（例：top0098 治愈 1,114,112
  vs 真实 1,134,592，差 ~20 KB 直属文件，~2%）；不再对不齐，但非完全精确。
- `recompute_derived` 是单次 SQL 扫描：同一 pass 内先治愈的父项不会级联到其上层的
  derived 祖先。真实场景中受影响父项的上层（如扫描根）均为正确 measured，故未受影响；
  若出现多层下计数，上层需下一次 heal 或重新测量才收敛（引擎侧 A 修复才是根治）。

调查人：worker（item 141）。Fix B 已实施并验证，PR 待 owner 查看，未自行 merge。
