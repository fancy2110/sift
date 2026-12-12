import { pickDirectory } from './dialog';
import { isTauri } from './runtime';
import {
  aiPrompt as apiAiPrompt,
  analyzeCurrent,
  environmentSummary as apiEnvironmentSummary,
  refreshEnvironment as apiRefreshEnvironment,
  cancelCleanup,
  cancelScan,
  cleanPaths,
  setFindingDismissed,
  listCleanupRules as apiListCleanupRules,
  saveCleanupRule as apiSaveCleanupRule,
  deleteCleanupRule as apiDeleteCleanupRule,
  previewCleanupRule as apiPreviewCleanupRule,
  runCleanupRule as apiRunCleanupRule,
  aiRoutine as apiAiRoutine,
  getAiConfig,
  saveAiProfile,
  saveRoutineDraft as apiSaveRoutineDraft,
  selectAiProfile,
  deleteAiProfile,
  setAiEnabled,
  setAiLanguage,
  setAiPrompt,
  deleteRoutine,
  dismissRoutineSuggestion,
  listHistory,
  listDirEntries,
  dirSizePeek,
  filePreview,
  listDirFiles,
  listFilesUnder,
  aiExplainDir,
  dirSizes,
  listRoutines,
  listVolumes,
  markPath,
  monitorStatus,
  scanChildren,
  setProtectedPaths,
  setCleanupMethod,
  dirSizeDebit,
  onFsDeleted,
  onFoldersChanged,
  onFoldersFailed,
  onSizesChanged,
  onMonitorEvent,
  onScheduledReady,
  onScanBatch,
  onScanDone,
  onScanRefreshed,
  resolvePermission,
  routineSuggestions,
  runRoutine,
  saveRoutine,
  scanRunning,
  scanIndexIngest,
  setAutoCleanMode,
  setScheduledCleanup,
  setScanFocus,
  startMonitor,
  startScan,
  takeStoreWarnings,
  toggleRoutineMode,
  setRoutineEnabled,
  watchFs,
  acceptRoutineSuggestion,
  type BatchUpdate,
  type CleanupRule,
  type DeleteResultItem,
  type RulePreview,
  type PermissionRequest,
  type ProgressInfo,
  type RefreshedEvent,
  type ScanChildren,
  type ScanDoneEvent
} from './ipc';
import { findSurvivingAncestor, prunedSizeDeltas } from './tree-prune';
import type {
  AiConfig,
  AiProfile,
  AiRoutineDraft,
  Finding,
  HistoryEntry,
  MonitorStatus as MonitorStatusInfo,
  Node,
  Routine,
  RoutineSuggestion,
  VolumeInfo,
  EnvironmentSummary,
  WireNode
} from './types';
import { t, tr, renderStoreWarning, i18n } from './i18n.svelte';
import { startupMark } from './startup';
import {
  sizesFor as cachedSizes,
  clearSizeCache,
  peekSize,
  debitSizes,
  seedSize,
  setDerivedSize
} from './sizeCache';
import {
  listingFor,
  updateListing,
  clearDirCache,
  applyDeletion,
  peekListing
} from './dirCache';
import type { DirEntry } from './ipc';

export interface ExplorerColumn {
  path: string;
  name: string;
  entries: DirEntry[];
  loading: boolean;
  sized: boolean;
}

export type ToastTone = 'success' | 'error' | 'info';

export interface Toast {
  id: number;
  message: string;
  tone: ToastTone;
}

/**
 * Live, event-driven state behind the three-view hub (home / dashboard / sub).
 * Nodes stream in through batched scan updates; the explorer renders the
 * current folder as soon as its first batch arrives. Candidates, history and
 * routines all come from the backend so the same guardrails run everywhere.
 */
class AppStore {
  // ---- hub navigation ----
  view = $state<'home' | 'dashboard' | 'sub'>('home');
  subTab = $state<'smart' | 'explorer' | 'history' | 'routines'>('smart');
  settingsOpen = $state(false);
  /** AI provider configuration behind the settings sheet. */
  aiConfig = $state<AiConfig | null>(null);
  /** Last environment snapshot (apps / package managers / maintenance hints). */
  environment = $state<EnvironmentSummary | null>(null);
  environmentLoading = $state(false);

  // ---- scan scopes ----
  volumes = $state<VolumeInfo[]>([]);
  scopeId = $state<string | null>(null);

  /**
   * Bounded mirror of the scan tree. A whole volume holds well over a
   * million directories; wrapping every record in a deep $state proxy costs
   * gigabytes, so the front end keeps only the working set — the drill chain
   * plus the open folder's children — in plain, non-reactive maps. Every
   * other directory stays in the backend (FolderIndex) and is fetched on
   * demand via `scan_children`.
   *
   * Single path-keyed map: the backend sized updates carry the path, so the
   * front end no longer keeps a separate path→id index. The node itself keeps
   * its id for findings / permission-request bookkeeping.
   */
  nodeByPath = new Map<string, Node>();
  /** Directory id -> paths of its directory children (plain index). */
  childIds = new Map<string, string[]>();
  /** LRU recency of the bounded cache (most-recently-used last). */
  private cacheOrder: string[] = [];
  /** Paths whose child listing the scan index has confirmed (a
   * `scan_children` reply with `pending = false`, or the folder's own
   * discovery batch). Only these may render without a fresh IPC round trip. */
  private settledChildren = new Set<string>();
  rootId: string | null = null;
  // Reactive: the explorer crumbs are derived from this path. A plain field
  // would leave drillPath/breadcrumbs stale after a drill because Svelte's
  // fine-grained updates only re-run expressions that read some $state.
  currentNodePath = $state<string | null>(null);
  /** File entries of the open folder (fetched live; merged into listEntries). */
  currentFiles: Node[] = [];
  /** Reactive slice: entries of the open folder, folders first then size. */
  listEntries = $state<Node[]>([]);

  // ---- scan-independent explorer ----
  /** Directory currently opened (breadcrumb + left list). */
  explorerPath = $state('');
  /** The folder selected on the left; the right pane shows its children. */
  explorerSelectedDir = $state<DirEntry | null>(null);
  /** Children (directories + files) of the selected folder. */
  explorerRight = $state<DirEntry[]>([]);
  explorerRightPath = $state('');
  explorerRightLoading = $state(false);
  /** A Store folder revision arrived while the listing request was in flight. */
  private folderChangedDuringLoad = false;
  private pendingRetryTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingRetries = 0;
  explorerSelected = $state<DirEntry | null>(null);
  /** Recursive total of the current directory; null while it is computed. */
  explorerTotal = $state<number | null>(null);
  /** True once every folder total for the current listing has arrived. */
  explorerSizesSettled = $state(true);

  /** Right-half file preview overlay; null when closed. */
  explorerPreview = $state<{
    loading: boolean;
    error: string;
    data: import('./ipc').FilePreview | null;
  } | null>(null);
  /** Bumped whenever a shared size lands, so readers re-render. */
  sizeRevision = $state(0);

  explorerAi = $state<{
    loading: boolean;
    error: string;
    summary: string;
    items: Record<string, { verdict: string; purpose: string }>;
  }>({ loading: false, error: '', summary: '', items: {} });

  scanning = $state(false);
  scannedFiles = $state(0);
  scannedDirs = $state(0);

  /** Live counters behind the home progress ring. */
  progress = $state<ProgressInfo>({
    files: 0,
    dirs: 0,
    bytes: 0,
    totalBytes: 0,
    percent: 0,
    rateBytesPerSec: 0,
    awaiting: 0,
    trackedNodes: 0
  });
  /** Directories parked pending a macOS authorization decision. */
  permissionRequests = $state<PermissionRequest[]>([]);

  toasts = $state<Toast[]>([]);
  autoOn = $state(false);
  monitorRunning = $state(false);
  scheduledOn = $state(false);
  scheduledHour = $state(4);
  scheduledAutoExecute = $state(false);
  protectedPaths = $state<string[]>([]);
  cleanupMethod = $state<'trash' | 'delete'>('trash');
  /** Set by the daily analysis pass; cleared when the user acts on it. */
  scheduledPending = $state<{ pending: number; ruleMatches: number } | null>(null);

  /** User-defined directory + regex cleanup rules (persisted server-side). */
  cleanupRules = $state<CleanupRule[]>([]);
  /** Set by any view to open the composer on an existing rule. */
  editRuleRequest = $state<CleanupRule | null>(null);
  /** Set by any view to open the composer on an existing routine. */
  editRoutineRequest = $state<Routine | null>(null);

  /** Analyzed candidates from the backend. */
  findings = $state<Finding[]>([]);

  /**
   * Node id -> finding lookup, rebuilt whenever findings change. This is the
   * single source of truth for a row's marked state: annotations are read
   * through it instead of being copied onto node snapshots, where a live
   * re-fetch of the open folder could overwrite them.
   */
  findingsById = $derived.by(() => {
    const map = new Map<string, Finding>();
    for (const finding of this.findings) map.set(finding.id, finding);
    return map;
  });
  routineSuggestions = $state<RoutineSuggestion[]>([]);
  routines = $state<Routine[]>([]);
  history = $state<HistoryEntry[]>([]);

  /** Selected finding ids (deletion candidates). */
  selectedIds = $state<Set<string>>(new Set());
  cleaning = $state(false);
  /** Set while the user asked a running cleanup to stop. */
  cleanupCancelled = $state(false);

  /** Bumped on scope switch so transitions can reset. */
  treeVersion = $state(0);

  /** True outside the Tauri shell, when every command is served by the mock. */
  browserMode = $state(false);

  private toastSeq = 0;
  private started = false;
  private analysedScan = false;
  /**
   * Epoch id of the scan whose events may touch the current tree. Zero while a
   * new scan is starting, so late events from the previous scan are dropped.
   */
  private scanEpoch = 0;
  /**
   * Set when the current scope's scan was cancelled (or never completed).
   * Selecting the same disk then starts a fresh scan instead of being treated
   * as a redundant scope switch and no-op-ing. Cleared when a scan starts.
   */
  private rescanRequested = true;
  /** Resolvers waiting for a specific scan's done event during a scope switch. */
  private scanStopWaiters = new Map<number, () => void>();

  // ---- scope lookups ----

  get currentVolume(): VolumeInfo | null {
    return this.volumes.find((v) => v.id === this.scopeId) ?? null;
  }

  /** Root path of the active scan. */
  get scopePath(): string | null {
    return this.currentVolume?.mountPoint ?? null;
  }

  /** Display name of the active scope. */
  get scopeName(): string {
    return this.currentVolume?.name ?? '';
  }

  get currentNode(): Node | null {
    return this.currentNodePath
      ? (this.nodeByPath.get(this.currentNodePath) ?? null)
      : null;
  }

  get breadcrumbs(): Node[] {
    const chain: Node[] = [];
    let cur = this.currentNode;
    const guard = new Set<string>();
    while (cur && !guard.has(cur.id)) {
      guard.add(cur.id);
      chain.unshift(cur);
      cur = this.parentNodeOf(cur);
    }
    return chain;
  }

  /** Drill segments below the scan root (drives explorer crumbs). */
  get drillPath(): string[] {
    return this.breadcrumbs.slice(1).map((n) => nameOf(n.path));
  }

  /** Bumped whenever a drill load settles or re-pends, so the derived
   *  `currentFolderPending` re-evaluates in templates. */
  private drillRevision = $state(0);

  /**
   * True while the open folder's children have not been confirmed by the
   * scan index (a first open during a scan, or a folder the scan never
   * reached). The pending affordance mirrors the scan stream's per-node
   * `pending`; it clears when `store://folders-changed` or a discovery batch
   * confirms the listing.
   */
  get currentFolderPending(): boolean {
    this.drillRevision;
    const path = this.currentNodePath;
    return path ? !this.settledChildren.has(path) : false;
  }

  /**
   * Parent node of a scan node, resolved through the path-keyed map instead
   * of a stored field. Returns null for the scan root (its parent path is
   * outside the tree) and for nodes whose parent has already been pruned.
   */
  private parentNodeOf(node: Node | null | undefined): Node | null {
    if (!node) return null;
    const parentPath = parentPathOf(node.path);
    return parentPath ? (this.nodeByPath.get(parentPath) ?? null) : null;
  }

  // ---- bounded scan-tree cache ----------------

  /**
   * Cap on materialized scan nodes. A drill chain of ~10 plus one folder's
   * children (a few hundred) is a generous working set; the rest of a
   * multi-million-directory tree stays in the backend (FolderIndex) and is
   * fetched on demand by `scan_children`, keeping the webview heap bounded
   * regardless of volume size.
   */
  private static readonly MAX_CACHED_TREE_NODES = 256;

  /** Insert or refresh a scan node in the bounded cache. Returns the cached
   *  record (the existing object when already present, so callers that keep
   *  snapshots see the same identity). */
  private cacheNode(node: Node): Node {
    const existing = this.nodeByPath.get(node.path);
    if (existing) {
      // Sizes/pending keep arriving during the scan; refresh in place.
      existing.size = node.size;
      existing.pending = node.pending;
      existing.status = node.status;
      this.touch(node.path);
      return existing;
    }
    this.nodeByPath.set(node.path, node);
    this.touch(node.path);
    this.evictCache();
    return node;
  }

  /** Mark a path as most-recently-used. */
  private touch(path: string) {
    const index = this.cacheOrder.indexOf(path);
    if (index >= 0) this.cacheOrder.splice(index, 1);
    this.cacheOrder.push(path);
  }

  /** Drop a path (and its child index) from the bounded cache. */
  private dropNode(path: string) {
    const node = this.nodeByPath.get(path);
    if (node) this.childIds.delete(node.id);
    this.nodeByPath.delete(path);
    this.settledChildren.delete(path);
    const index = this.cacheOrder.indexOf(path);
    if (index >= 0) this.cacheOrder.splice(index, 1);
  }

  /** Evict least-recently-used entries until the cache fits its cap. The
   *  drill chain and the open folder's children are the synchronous working
   *  set and are never evicted. */
  private evictCache() {
    while (this.nodeByPath.size > AppStore.MAX_CACHED_TREE_NODES) {
      let victim: string | null = null;
      for (const path of this.cacheOrder) {
        if (!this.isWorkingSet(path)) {
          victim = path;
          break;
        }
      }
      if (victim === null) break; // everything cached is part of the view
      this.dropNode(victim);
    }
  }

  /** Whether `path` must stay cached: the current folder, one of its
   *  ancestors (the breadcrumb chain), or one of its direct children. */
  private isWorkingSet(path: string): boolean {
    const current = this.currentNode;
    if (!current) return path === this.rootId;
    const chain = new Set<string>();
    let cur: Node | null = current;
    const guard = new Set<string>();
    while (cur && !guard.has(cur.id)) {
      guard.add(cur.id);
      chain.add(cur.path);
      cur = this.parentNodeOf(cur);
    }
    if (chain.has(path)) return true;
    for (const childPath of this.childIds.get(current.id) ?? []) {
      if (childPath === path) return true;
    }
    return false;
  }

  /**
   * Materialize a `scan_children` reply: insert (or refresh) each child node
   * and index it under the folder's id. Later `scan://batch` sized events
   * keep updating the cached records by path.
   */
  private rememberChildren(path: string, children: WireNode[]) {
    const folder = this.nodeByPath.get(path);
    if (!folder) return;
    const list = this.childIds.get(folder.id) ?? [];
    for (const child of children) {
      const node = this.cacheNode({
        id: child.id,
        path: child.path,
        isDir: child.isDir,
        size: child.size,
        deletable: child.deletable,
        pending: child.pending,
        status: child.status
      });
      if (!list.includes(node.path)) list.push(node.path);
    }
    this.childIds.set(folder.id, list);
  }

  /**
   * Rebuild the reactive slice for the open folder from the plain records and
   * the live-fetched files. Runs after each batch, so per-folder work is
   * bounded by the open folder's entry count instead of tree size.
   */
  private rebuildCurrentEntries() {
    const cur = this.currentNode;
    if (!cur) {
      this.listEntries = [];
      return;
    }
    const dirs: Node[] = [];
    for (const path of this.childIds.get(cur.id) ?? []) {
      const node = this.nodeByPath.get(path);
      if (node) dirs.push(node);
    }
    this.listEntries = [...dirs, ...this.currentFiles]
      .filter(
        (c) =>
          c.size > 0 ||
          c.isDir ||
          c.pending ||
          c.status === 'denied' ||
          c.status === 'awaiting'
      )
      .sort((a, b) => {
        if (a.isDir !== b.isDir) return a.isDir ? -1 : 1;
        return b.size - a.size;
      })
      // Snapshot copies: published entries stay stable between rebuilds even
      // though the backing records keep mutating as the scan proceeds.
      .map((node) => ({ ...node }));
  }

  // ---- candidate getters ----

  get visible(): Finding[] {
    return this.findings.filter((f) => f.safety !== 'keep');
  }

  /** Smart list, largest first (the footer promises this order). */
  smartItems = $derived.by(() =>
    [...this.findings.filter((finding) => finding.safety !== 'keep')].sort(
      (a, b) => b.size - a.size
    )
  );

  get candidates(): Finding[] {
    return this.visible.filter((f) => this.selectedIds.has(f.id));
  }

  get selectedBytes(): number {
    return this.candidates.reduce((s, f) => s + f.size, 0);
  }

  get safeBytes(): number {
    return this.sumBy('safe');
  }

  get reviewBytes(): number {
    return this.sumBy('review');
  }

  get keepBytes(): number {
    return this.sumBy('keep');
  }

  /** Everything actionable right now (safe + review) in the active scope. */
  get totalReclaimable(): number {
    return this.safeBytes + this.reviewBytes;
  }

  get safeReclaimable(): number {
    return this.safeBytes;
  }

  get pendingReviewCount(): number {
    return this.findings.filter((f) => f.safety === 'review').length;
  }

  get allTimeReclaimed(): number {
    return this.history.reduce((s, r) => s + r.bytes, 0);
  }

  get hasFindings(): boolean {
    return this.findings.some((f) => f.safety === 'safe' || f.safety === 'review');
  }

  private sumBy(risk: string): number {
    return this.findings
      .filter((f) => f.safety === risk)
      .reduce((s, f) => s + f.size, 0);
  }

  isSelected(id: string): boolean {
    return this.selectedIds.has(id);
  }

  /** Finding attached to a node, or undefined. Reactive when read in a template. */
  insightFor(id: string): Finding | undefined {
    return this.findingsById.get(id);
  }

  // ---- lifecycle ----

  async init() {
    if (this.started) return;
    this.started = true;

    this.browserMode = !isTauri();
    if (this.browserMode) this.toast(t('toast.browserMode'), 'info');

    startupMark('init:parallel-start');
    // Listeners first, and awaited: they are a few cheap registrations, and
    // a scan already running on the backend must not emit its first batches
    // into an unsubscribed webview.
    await Promise.all([
      onScanBatch((batch) => this.handleBatch(batch)),
      onScanDone((event) => this.handleScanDone(event)),
      onScanRefreshed((event) => this.handleRefreshed(event)),
      onFsDeleted((event) => this.pruneIds(new Set([event.path]))),
      onFoldersChanged((change) => this.handleFoldersChanged(change)),
      onFoldersFailed((event) => this.handleFoldersFailed(event)),
      onSizesChanged((change) => this.handleSizeChanged(change)),
      onMonitorEvent((event) => this.handleMonitorEvent(event)),
      onScheduledReady((event) => this.handleScheduledReady(event))
    ]);

    // All remaining bootstrap calls are independent; issuing them together
    // collapses what used to be a serial chain of IPC round trips
    // (scanRunning → warnings → volumes → history → routines) into one wave.
    // The main-thread cost of each Tauri command is identical; only the
    // waiting overlaps.
    // Show the latest persisted analysis immediately (no scan is started);
    // later flows call runAnalysis again when they produce new results.
    void this.runAnalysis(true);
    const activeEpochPromise = scanRunning();
    const warningsPromise = takeStoreWarnings();
    const volumesPromise = listVolumes();
    const historyPromise = this.loadHistory();
    const routinesPromise = this.loadRoutines();
    // Monitor status only drives switches in other views; never block first
    // paint on it.
    const monitorPromise = this.refreshMonitorStatus();
    // The assistant tab only appears when AI is configured; load it up front
    // instead of waiting for the settings sheet to open.
    const aiConfigPromise = this.loadAiConfig();

    const [activeEpoch, warnings, volumes] = await Promise.all([
      activeEpochPromise,
      warningsPromise,
      volumesPromise,
      historyPromise,
      routinesPromise,
      monitorPromise.catch(() => {}),
      aiConfigPromise
    ]);
    startupMark('init:parallel-done');

    if (activeEpoch !== null) {
      this.scanning = true;
      this.scanEpoch = activeEpoch;
    }
    for (const warning of warnings) {
      this.toast(renderStoreWarning(warning), 'info');
    }

    this.volumes = volumes;
    // The volume's used bytes are the root folder's size; seed it so Home and
    // the explorer share the same number instead of showing nothing.
    for (const volume of volumes) {
      const used = volume.totalBytes - volume.availableBytes;
      if (volume.mountPoint && used > 0) seedSize(volume.mountPoint, used);
    }
    this.sizeRevision += 1;

    // Pre-select the system disk without scanning; the user starts the first
    // scan explicitly from the home screen CTA.
    const preferred = this.volumes.find((v) => !v.isRemovable) ?? this.volumes[0];
    if (preferred) this.scopeId = preferred.id;
  }

  // ---- scope selection ----

  async selectDisk(id: string) {
    await this.startScope(id);
  }

  private async startScope(id: string) {
    // Same scope already fully scanned and idle, with no rescan pending:
    // nothing to do. A cancelled scan sets rescanRequested, so re-selecting
    // the same disk (or pressing the home CTA) starts a fresh scan instead of
    // being treated as a redundant scope switch and no-op-ing.
    if (id === this.scopeId && this.rootId && !this.scanning && !this.rescanRequested) {
      return;
    }
    this.rescanRequested = false;

    // Stop the current scan before switching: the backend rejects a second
    // concurrent start with "scan already running", and late batches from the
    // old scan could otherwise repopulate the reset tree (the first
    // parentId===null entry wins the root slot).
    if (this.scanning) await this.cancelForSwitch();

    this.scopeId = id;

    const root = this.scopePath;
    if (!root) return;

    // resetScanState clears scanEpoch to 0; no real scan carries epoch 0, so
    // every straggler event from the previous scan is rejected until the new
    // scan reports its id below.
    this.resetScanState();
    let epoch: number;
    try {
      epoch = await startScan(root, root);
    } catch (error) {
      this.scanning = false;
      this.toastError(t('toast.scanStartFailed', [String(error)]));
      return;
    }
    this.scanEpoch = epoch;
    this.watchCurrentDir();
  }

  /**
   * Cancel the running scan as part of a scope switch and wait for its
   * `scan://done` event, so the backend's running flag has cleared before the
   * new start is attempted. A timeout bounds the wait in case the done event
   * is missed.
   */
  private async cancelForSwitch(): Promise<void> {
    const oldEpoch = this.scanEpoch;
    const stopped = new Promise<void>((resolve) => {
      this.scanStopWaiters.set(oldEpoch, resolve);
    });
    try {
      await cancelScan();
    } catch {
      // If the cancel itself fails, try the start anyway and surface its
      // error rather than blocking the switch.
    }
    await Promise.race([
      stopped,
      new Promise((resolve) => setTimeout(resolve, 3000)),
    ]);
    this.scanStopWaiters.delete(oldEpoch);
  }

  /** Cancel the running scan from the UI. */
  async cancelCurrentScan() {
    if (!this.scanning) return;
    this.rescanRequested = true;
    try {
      await cancelScan();
    } catch (error) {
      // If the cancel call itself fails, do not optimistically flip state:
      // the scan may still finish on its own, whose done event settles
      // `scanning` either way.
      this.toastError(t('toast.scanCancelFailed', [String(error)]));
      return;
    }
    this.scanning = false;
    this.toast(t('toast.scanCancelled'), 'info');
  }

  private resetScanState() {
    this.nodeByPath = new Map();
    this.childIds = new Map();
    this.cacheOrder = [];
    this.settledChildren = new Set();
    this.findings = [];
    this.rootId = null;
    this.currentNodePath = null;
    this.currentFiles = [];
    this.listEntries = [];
    this.selectedIds = new Set();
    this.scanning = true;
    this.scannedFiles = 0;
    this.scannedDirs = 0;
    this.progress = {
      files: 0,
      dirs: 0,
      bytes: 0,
      totalBytes: 0,
      percent: 0,
      rateBytesPerSec: 0,
      awaiting: 0,
      trackedNodes: 0
    };
    this.permissionRequests = [];
    this.analysedScan = false;
    this.scanEpoch = 0;
    this.treeVersion += 1;
  }

  // ---- hub navigation ----

  go(view: 'home' | 'dashboard' | 'sub') {
    this.view = view;
  }

  goHome() {
    this.view = 'home';
  }

  goSub(tab: 'smart' | 'explorer' | 'history' | 'routines' = 'smart') {
    this.subTab = tab;
    this.view = 'sub';
  }

  setSubTab(tab: 'smart' | 'explorer' | 'history' | 'routines') {
    this.subTab = tab;
  }

  // ---- explorer drill ----

  async drillInto(name: string) {
    const target = this.currentNode
      ? (this.childIds.get(this.currentNode.id) ?? []).find(
          (path) => nameOf(path) === name
        )
      : undefined;
    const targetNode = target ? this.nodeByPath.get(target) : null;
    if (!targetNode || !targetNode.isDir) return;
    await this.navigateTo(targetNode.path);
  }

  async jumpCrumb(index: number) {
    const target = this.breadcrumbs[index + 1];
    if (target) await this.navigateTo(target.path);
  }

  async goUp() {
    if (this.drillPath.length > 0) await this.jumpCrumb(this.drillPath.length - 2);
  }

  /**
   * Move the drill cursor to `path` and load the folder's children on
   * demand. The children render instantly when the folder was browsed
   * before (cached); the first open of a folder the scan has not listed yet
   * stays pending until the scan confirms it.
   */
  private async navigateTo(path: string) {
    this.currentNodePath = path;
    this.currentFiles = [];
    setScanFocus(path);
    this.watchCurrentDir();
    await this.loadChildren(path);
    this.refreshCurrentFiles();
  }

  /**
   * Load (or refresh) the current folder's children through `scan_children`.
   * `force` bypasses the cached fast path so a `store://folders-changed`
   * event can resolve a pending folder.
   */
  async loadChildren(path: string, force = false) {
    if (this.currentNodePath !== path) return;
    const folder = this.nodeByPath.get(path);
    const cached = folder ? (this.childIds.get(folder.id) ?? null) : null;
    if (!force && cached && this.settledChildren.has(path)) {
      this.rebuildCurrentEntries();
      return;
    }
    try {
      const reply = await scanChildren(path);
      if (this.currentNodePath !== path) return; // navigated away meanwhile
      this.rememberChildren(path, reply.children);
      if (reply.pending) this.settledChildren.delete(path);
      else this.settledChildren.add(path);
      this.drillRevision += 1;
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
    if (this.currentNodePath === path) this.rebuildCurrentEntries();
  }

  // ---- scan event handling ----

  private handleMonitorEvent(event: unknown) {
    const data = event as {
      kind?: string;
      level?: string;
      message?: string;
      bytes?: number;
      paths?: string[];
      entryCount?: number;
      reason?: string;
    };
    switch (data.kind) {
      case 'notify':
        this.toast(t('toast.lowSpace'), 'info');
        break;
      case 'confirmationNeeded':
        this.toast(t('toast.confirmationNeeded'), 'info');
        break;
      case 'cleanupFinished': {
        // `removed` holds directory paths of the bounded browse cache (the
        // path-keyed map) plus finding paths; finding ids stay id-keyed for
        // the smart list. Paths the cache does not hold are owned by the
        // backend (FolderIndex), whose sizes the monitor already debited.
        const removed = new Set<string>();
        const removedPaths = new Set(data.paths ?? []);
        // Findings know the id (and the size) of a removed *file*; the tree
        // only tracks directories, so an unresolved path here used to leave
        // auto/scheduled cleanups invisible in the smart list and the totals.
        const findingByPath = new Map(this.findings.map((f) => [f.path, f]));
        const removedFindings: Finding[] = [];
        for (const path of removedPaths) {
          const finding = findingByPath.get(path);
          if (finding) {
            removed.add(finding.path);
            removedFindings.push(finding);
            continue;
          }
          if (this.nodeByPath.has(path)) removed.add(path);
        }
        // Debit files that are not inside a removed directory (that subtree
        // is debited once by pruneIds).
        const removedDirs = removedFindings
          .filter((finding) => finding.isDir)
          .map((finding) => `${finding.path}/`);
        for (const finding of removedFindings) {
          if (finding.isDir) continue;
          if (removedDirs.some((dir) => finding.path.startsWith(dir))) continue;
          this.debitFileFromAncestors(finding.path, finding.size);
        }
        this.currentFiles = this.currentFiles.filter(
          (file) => !removedPaths.has(file.path)
        );
        if (removed.size > 0) {
          this.pruneIds(removed);
          this.findings = this.findings.filter((finding) => !removed.has(finding.path));
          const removedFindingIds = new Set(removedFindings.map((f) => f.id));
          this.selectedIds = new Set(
            [...this.selectedIds].filter((id) => !removedFindingIds.has(id))
          );
          this.refreshVolumes();
        }
        this.loadHistory();
        this.loadRoutines();
        break;
      }
      case 'warning':
        if (data.message) this.toast(tr(data.message), 'info');
        break;
      default:
        break;
    }
  }

  private handleFoldersChanged(change: { path: string; resolved: string }) {
    // The drill cursor may be parked on this folder waiting for the scan to
    // list it; reload its children so the pending affordance resolves.
    if (
      this.currentNodePath &&
      (change.resolved === this.currentNodePath || change.path === this.currentNodePath)
    ) {
      void this.loadChildren(this.currentNodePath, true);
    }
    if (!this.explorerPath) {
      // The first open used the implicit home path; the Store resolved it.
      this.explorerPath = change.resolved || change.path;
      this.explorerRightPath = this.explorerPath;
      void this.openExplorer(this.explorerPath);
      return;
    }
    if (change.path !== this.explorerPath && change.resolved !== this.explorerPath) return;
    if (this.explorerRightLoading) {
      // The Store filled while the command was still pending. The first call
      // has already returned its `pending` snapshot; retry shortly so the
      // fresh revision is actually read.
      this.folderChangedDuringLoad = true;
      setTimeout(() => {
        if (!this.folderChangedDuringLoad || !this.explorerPath) return;
        this.folderChangedDuringLoad = false;
        void this.openExplorer(this.explorerPath);
      }, 60);
      return;
    }
    void this.openExplorer(this.explorerPath);
  }

  private handleSizeChanged(change: { path: string; size: number }) {
    seedSize(change.path, change.size);
    if (!this.explorerPath) return;
    if (change.path === this.explorerPath) {
      this.explorerTotal = change.size;
      return;
    }
    const parent = change.path.replace(/\/[^/]+\/?$/, '') || '/';
    if (parent !== this.explorerPath) return;
    const entry = this.explorerRight.find((item) => item.path === change.path);
    if (!entry) return;
    entry.size = change.size;
    this.sizeRevision += 1;
    const total = this.explorerRight
      .filter((item) => !item.special)
      .reduce((sum, item) => sum + item.size, 0);
    if (total > 0) this.explorerTotal = total;
  }

  private handleFoldersFailed(event: { path: string; error: string }) {
    if (event.path !== this.explorerPath) return;
    this.explorerRightLoading = false;
    this.toastError(tr(event.error));
  }

  private handleBatch(batch: BatchUpdate) {
    // Late batch from a cancelled/replaced scan: the new tree must not see it.
    if (batch.epoch !== this.scanEpoch) return;

    for (const incoming of batch.discovered) {
      // The pump only forwards directory entries; keep the guard anyway.
      if (!incoming.isDir) continue;
      const first = !this.rootId;
      if (first && incoming.parentId === null) {
        // The scan root is the drill cursor's initial folder. Cache it and
        // confirm its listing (children are read on demand from now on).
        this.rootId = incoming.id;
        this.currentNodePath = incoming.path;
        this.cacheNode({
          id: incoming.id,
          path: incoming.path,
          isDir: true,
          size: incoming.size,
          deletable: incoming.deletable,
          pending: incoming.pending,
          status: incoming.status
        });
        this.settledChildren.add(incoming.path);
        this.rebuildCurrentEntries();
        this.refreshCurrentFiles();
        continue;
      }
      // Keep only nodes of the visible subtree: records the cache already
      // holds (refresh sizes/pending in place) and children of the open
      // folder. Everything else stays in the backend (FolderIndex) and is
      // fetched on demand via `scan_children`, so a multi-million-directory
      // scan never materializes here.
      const cached = this.nodeByPath.get(incoming.path);
      if (cached) {
        cached.size = incoming.size;
        cached.pending = incoming.pending;
        cached.status = incoming.status;
        this.touch(incoming.path);
      } else if (this.currentNode && incoming.parentId === this.currentNode.id) {
        const node = this.cacheNode({
          id: incoming.id,
          path: incoming.path,
          isDir: incoming.isDir,
          size: incoming.size,
          deletable: incoming.deletable,
          pending: incoming.pending,
          status: incoming.status
        });
        const list = this.childIds.get(this.currentNode.id) ?? [];
        if (!list.includes(node.path)) list.push(node.path);
        this.childIds.set(this.currentNode.id, list);
      }
      // The folder itself being discovered confirms its listing (its
      // children arrive in the same batch).
      if (incoming.path === this.currentNodePath) {
        this.settledChildren.add(incoming.path);
        this.drillRevision += 1;
      }
    }

    for (const sized of batch.sized) {
      // SizedInfo.path lets the pump update a node by path; a missing path
      // (pre-#182 backend, or a directory the pump no longer knows) cannot be
      // resolved without an id index and is skipped.
      if (!sized.path) continue;
      const node = this.nodeByPath.get(sized.path);
      if (node) {
        // `null` size marks a status-only update; keep the last known size.
        if (sized.size !== null) node.size = sized.size;
        node.pending = sized.pending;
        node.status = sized.status;
      }
    }

    if (batch.permissions.length) {
      const known = new Set(this.permissionRequests.map((req) => req.id));
      this.permissionRequests = [
        ...this.permissionRequests,
        ...batch.permissions.filter((req) => !known.has(req.id))
      ];
    }

    if (batch.progress) {
      this.progress = batch.progress;
      this.scannedFiles = batch.progress.files;
      this.scannedDirs = batch.progress.dirs;
    }

    this.rebuildCurrentEntries();
  }

  /** Fetch the current folder's file entries live from the backend. */
  /**
   * Open the Explorer at a path (default: the scanned root, else the user's
   * home). Reading a directory does not require a completed scan.
   */
  /**
   * The bounded scan cache holds a rolled-up size for directories that were
   * materialized. Reuse it before walking the filesystem again; pending/denied
   * nodes have no trustworthy total and fall back to the lazy walk. Paths the
   * cache no longer holds fall through to `dirSize` (the shared size cache).
   */
  private treeSize(path: string): number | undefined {
    const node = this.nodeByPath.get(path);
    if (!node || !node.isDir || node.pending) return undefined;
    if (node.status !== 'ok' && node.status !== 'estimated') return undefined;
    return node.size;
  }

  /**
   * Best known total for a directory, combining the scan tree and the shared
   * size cache. A scan node with size 0 can mean "not measured yet", so it is
   * not trusted unless the cache confirms 0 from an actual walk.
   */
  private knownSize(path: string): number | undefined {
    const tree = this.treeSize(path);
    const cached = this.dirSize(path);
    if (tree !== undefined && tree > 0) return tree;
    if (cached !== null) return cached;
    return undefined;
  }

  /** Open a directory without requiring a scan (home when no path is given). */
  async openExplorer(path?: string) {
    const startPath = path ?? this.currentNode?.path ?? '';
    this.explorerSelected = null;
    this.explorerPreview = null;
    this.explorerAi = { loading: false, error: '', summary: '', items: {} };
    this.explorerRightLoading = true;
    this.explorerRight = [];
    // The Store fetch may finish before the pending listing response returns;
    // publish the provisional path so the change listener can match it.
    this.explorerPath = startPath;
    this.explorerRightPath = startPath;
    // Stop the spinner after a while even if the backend is slow, but let the
    // request finish and fill the list when it does.
    const spinnerWatchdog = setTimeout(() => {
      if (this.explorerRightLoading) this.explorerRightLoading = false;
    }, 6000);
    let resolved = startPath;
    let entries: DirEntry[] = [];
    let pending = false;
    try {
      const listing = await listingFor(startPath);
      resolved = listing.path || startPath;
      entries = listing.entries;
      pending = listing.pending;
    } catch (error) {
      entries = [];
      const message = error instanceof Error ? error.message : String(error);
      this.toastError(tr(message));
    } finally {
      clearTimeout(spinnerWatchdog);
    }
    // Apply scan-tree totals before the first paint. This is the common case:
    // the folder is already in the scanned tree, so the numbers are instant and
    // no recursive walk is needed.
    for (const entry of entries) {
      if (!entry.isDir) continue;
      const size = this.knownSize(entry.path);
      // Never replace a larger Store/listing total with a smaller local
      // projection; the Store may already include a verified recursive size.
      if (size !== undefined && size > entry.size) {
        entry.size = size;
        // Mirror the scan value into the shared cache so a later navigation
        // does not depend on the scan node still being present.
        seedSize(entry.path, size);
      }
    }
    this.explorerPath = resolved;
    this.explorerRightPath = resolved;
    this.explorerRight = entries;
    // A pending listing is filled by the fetch queue; keep the spinner until
    // `store://folders-changed` arrives (the watchdog still bounds it).
    this.explorerRightLoading = pending;
    if (pending) {
      // The fetch may finish before the listener is registered (for example
      // when the last tab is restored during startup). Poll the Store a few
      // times instead of leaving the spinner stuck on a missed event.
      if (this.pendingRetryTimer) clearTimeout(this.pendingRetryTimer);
      if (this.pendingRetries < 12) {
        this.pendingRetryTimer = setTimeout(() => {
          this.pendingRetryTimer = null;
          if (this.explorerPath !== resolved || !this.explorerRightLoading) return;
          this.pendingRetries += 1;
          void this.openExplorer(resolved);
        }, 300);
      }
    } else {
      this.pendingRetries = 0;
      if (this.pendingRetryTimer) {
        clearTimeout(this.pendingRetryTimer);
        this.pendingRetryTimer = null;
      }
    }

    // Prefer the best known total; keep the previous value (instead of
    // showing "no size") while a fresh measurement is in flight.
    const knownTotal = this.knownSize(resolved);
    if (knownTotal !== undefined) seedSize(resolved, knownTotal);
    const rowTotal = entries
      .filter((entry) => !entry.special)
      .reduce((sum, entry) => sum + entry.size, 0);
    this.explorerTotal = Math.max(knownTotal ?? 0, rowTotal) || null;
    if (knownTotal === undefined && rowTotal === 0) void this.loadExplorerTotal(resolved);

    this.fillExplorerSizes(resolved, entries, () => {
      if (this.explorerRightPath === resolved) this.explorerRight = [...this.explorerRight];
    });
    if (entries.every((entry) => !entry.isDir || entry.size > 0) && rowTotal > 0) {
      this.explorerTotal = rowTotal;
    }
  }

  /** Scan the selected directory itself for its recursive total. */
  private async loadExplorerTotal(path: string) {
    try {
      const sizes = await cachedSizes([path]);
      if (this.explorerPath === path) {
        const size = sizes.get(path);
        if (size !== undefined && !this.explorerTotal) {
          this.explorerTotal = size;
        }
      }
    } catch {
      // Keep the last known total rather than replacing it with 0.
    }
  }

  /**
   * Shared read-side of the scan data: any page can ask for a folder's
   * recursive size without triggering a walk. Returns null when unknown.
   */
  dirSize(path: string): number | null {
    this.sizeRevision;
    return peekSize(path);
  }

  /** Ensure shared totals for `paths`; other views re-render via the revision. */
  async ensureDirSizes(paths: string[]): Promise<Map<string, number>> {
    const sizes = await cachedSizes(paths);
    this.sizeRevision += 1;
    return sizes;
  }

  /** Re-read the current directory; `force` also drops cached totals. */
  async refreshExplorer(force = false) {
    if (!this.explorerPath) return;
    if (force) {
      clearSizeCache();
      clearDirCache();
    }
    await this.openExplorer(this.explorerPath);
  }

  /** Warm the cache for the first folders, so opening them is instant. */
  private prefetchListings(entries: DirEntry[]) {
    for (const entry of entries.filter((item) => item.isDir).slice(0, 8)) {
      void listingFor(entry.path).catch(() => undefined);
    }
  }

  /** Paths already prefetched or visited during this session. */
  private prefetched = new Set<string>();

  /** Hover prefetch: the click then renders from the Rust cache. */
  prefetchDir(path: string) {
    if (this.prefetched.has(path)) return;
    this.prefetched.add(path);
    void listingFor(path).catch(() => undefined);
  }

  /** Folder row: make it the current directory. */
  /** Open the preview overlay for one file. */
  async openFilePreview(entry: DirEntry) {
    if (entry.isDir) return;
    this.explorerSelected = entry;
    this.explorerPreview = { loading: true, error: '', data: null };
    try {
      const data = await filePreview(entry.path);
      this.explorerPreview = { loading: false, error: '', data };
    } catch (error) {
      this.explorerPreview = { loading: false, error: tr(String(error)), data: null };
    }
  }

  closeFilePreview() {
    this.explorerPreview = null;
  }

  async enterExplorerFolder(entry: DirEntry) {
    if (!entry.isDir) {
      this.explorerSelected = entry;
      return;
    }
    await this.openExplorer(entry.path);
  }

  async explorerAt(path: string) {
    await this.openExplorer(path);
  }

  explorerUp() {
    if (!this.explorerPath) return;
    const parent = this.explorerPath.replace(/\/[^/]+\/?$/, '') || '/';
    void this.openExplorer(parent);
  }

  /** Explain the directory currently shown. */
  async askExplorerAi() {
    const path = this.explorerPath;
    if (!path) return;
    this.explorerAi = { loading: true, error: '', summary: '', items: {} };
    const list = this.explorerRight.slice(0, 40);
    const names = list.map((entry) => entry.name);
    const ages = list.map((entry) =>
      entry.modifiedMs
        ? Math.max(0, Math.floor((Date.now() - entry.modifiedMs) / 86_400_000))
        : null
    );
    try {
      const result = await aiExplainDir(path, names, ages, i18n.current);
      const items: Record<string, { verdict: string; purpose: string }> = {};
      for (const item of result.items) items[item.name] = item;
      this.explorerAi = { loading: false, error: '', summary: result.summary, items };
    } catch (error) {
      this.explorerAi = { loading: false, error: tr(String(error)), summary: '', items: {} };
    }
  }

  /**
   * Lazy child-folder totals for folders the scan did not cover (or whose scan
   * is still pending). The scan tree is always preferred.
   */
  private fillExplorerSizes(
    path: string,
    entries: DirEntry[],
    _apply: () => void
  ) {
    const dirs = entries
      .filter((entry) => entry.isDir && (!entry.sizeVerified || entry.size === 0))
      .map((entry) => entry.path);
    if (dirs.length === 0) {
      this.explorerSizesSettled = true;
      return;
    }
    this.explorerSizesSettled = false;
    // The list is already on screen. Ask for all missing child totals in one
    // batch so the backend can run them in parallel instead of issuing one
    // IPC round-trip per row.
    void cachedSizes(dirs)
      .then((sizes) => {
        if (this.explorerRightPath !== path) return;
        for (const dir of dirs) {
          const size = sizes.get(dir);
          if (size === undefined) continue;
          const entry = this.explorerRight.find((item) => item.path === dir);
          if (!entry) continue;
          entry.size = size;
          entry.sizeVerified = true;
        }
        this.sizeRevision += 1;
        // Only replace the header with the row sum once every requested
        // child answered; otherwise a partial sum looks like a count mismatch.
        if (dirs.every((dir) => sizes.has(dir))) {
          const total = this.explorerRight
            .filter((item) => !item.special)
            .reduce((sum, item) => sum + item.size, 0);
          if (total > 0) this.explorerTotal = total;
        }
      })
      .catch(() => undefined)
      .finally(() => {
        this.explorerSizesSettled = true;
      });
  }

  private async refreshCurrentFiles() {
    const node = this.currentNode;
    if (!node) return;
    let entries: WireNode[];
    try {
      entries = await listDirFiles(node.path);
    } catch {
      return;
    }
    // A navigation may have happened before the reply landed.
    if (this.currentNodePath !== node.path) return;
    this.currentFiles = entries.filter((entry) => !entry.isDir);
    // Marked state derives from findings (see insightFor), so the re-fetched
    // copies need no annotation and can never strip an existing mark.
    this.rebuildCurrentEntries();
  }

  private removePermissionRequest(id: string) {
    this.permissionRequests = this.permissionRequests.filter((req) => req.id !== id);
  }

  /**
   * Grant flow: the user picks the parked directory (or an ancestor such as
   * ~/Library, whose TCC grant covers every parked folder below it) in an
   * NSOpenPanel; selecting it itself grants the persistent TCC authorization.
   * The panel opens pointed at the requested path, then the engine re-walks.
   */
  async grantPermission(req: PermissionRequest) {
    let picked: string | null;
    try {
      picked = await pickDirectory(req.path);
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
      return;
    }
    // Panel cancelled: stay parked.
    if (!picked) return;

    if (!pathIsWithin(req.path, picked)) {
      this.toastError(t('permission.mismatch'));
      return;
    }

    // One decision carrying the selected folder; the engine re-walks every
    // parked directory the grant covers. Cards under it disappear locally.
    try {
      await resolvePermission(req.id, true, picked);
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
      return;
    }
    const covered = this.permissionRequests.filter((other) =>
      pathIsWithin(other.path, picked));
    for (const other of covered) {
      this.removePermissionRequest(other.id);
    }
  }

  /** Explicitly mark the unresolved directory denied. */
  async skipPermission(req: PermissionRequest) {
    try {
      await resolvePermission(req.id, false);
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
      return;
    }
    this.removePermissionRequest(req.id);
  }

  /** Deny every grantable (TCC) directory in one action. Read-only system
   *  entries are not actionable and stay listed. */
  async skipAllPermissions() {
    const targets = this.permissionRequests.filter((req) => req.tcc);
    for (const req of targets) {
      try {
        await resolvePermission(req.id, false);
        this.removePermissionRequest(req.id);
      } catch (error) {
        this.toastError(t('toast.settingsFailed', [String(error)]));
        return;
      }
    }
  }

  private async handleScanDone(event: ScanDoneEvent) {
    // This scan was cancelled to make room for a scope switch; release the
    // switch wait without touching the (about-to-be-reset) view state.
    const waiter = this.scanStopWaiters.get(event.epoch);
    if (waiter) {
      waiter();
      return;
    }
    // Done event of an older scan that is no longer displayed.
    if (event.epoch !== this.scanEpoch) return;

    this.scanning = false;
    if (event.cancelled) {
      // The current scope has no complete result; selecting it again must
      // rescan rather than hit the redundant-scope early return.
      this.rescanRequested = true;
      return;
    }
    this.rescanRequested = false;
    if (this.analysedScan) return;
    this.analysedScan = true;
    // Post-scan self-heal (item 141, fix B): a journal-resumed scan can leave
    // exact parent totals that under-count their children. The pump applies
    // each directory's size as it closes, so no entries are pushed back here;
    // the empty call only triggers the backend's recompute pass once the pump
    // has fully drained. Best-effort: a failure skips the heal, not the
    // analysis.
    try {
      await scanIndexIngest([]);
    } catch {
      // The heal is a repair pass; analysis still runs without it.
    }
    await this.runAnalysis();
  }

  /**
   * A post-completion authorization finished its refresh walk. Sized batches
   * already patched the records; re-render the open folder and re-run analysis
   * so smart-view conclusions reflect the newly visible bytes.
   */
  private async handleRefreshed(event: RefreshedEvent) {
    // Refresh from an older scan that is no longer displayed.
    if (event.epoch !== this.scanEpoch) return;
    this.rebuildCurrentEntries();
    await this.runAnalysis();
  }

  /** Scheduled analysis finished: show the smart list and wait for confirmation. */
  private async handleScheduledReady(event: { pending: number; ruleMatches: number }) {
    this.goSub('smart');
    this.scheduledPending = event;
    await this.runAnalysis();
    if (this.scheduledAutoExecute) {
      // The scheduled pass may have deleted items while we were not looking.
      clearSizeCache();
      clearDirCache();
    }
  }

  dismissScheduledPending() {
    this.scheduledPending = null;
  }

  /** Ask the backend to analyse the finished scan and adopt the conclusions. */
  /** One analysis at a time: many flows (scan done, schedule, cleanup) ask. */
  private analysisRun: Promise<void> | null = null;

  /**
   * Adopt the backend's latest analysis without starting a scan. Home totals
   * and the smart list both read `findings`, so any flow that finishes a
   * scan can call this and every view updates.
   */
  async runAnalysis(quiet = false) {
    if (this.analysisRun) return this.analysisRun;
    this.analysisRun = (async () => {
      try {
        const summary = await analyzeCurrent();
        this.findings = summary.findings;
        this.environment = null;
        void this.loadEnvironment();
        this.routineSuggestions = await routineSuggestions();

        const next = new Set(this.selectedIds);
        for (const finding of summary.findings) {
          if (finding.safety === 'safe') next.add(finding.id);
        }
        this.selectedIds = next;
      } catch (error) {
        // Startup adoption must stay silent: "no scan yet" is a normal state,
        // not something to interrupt the first screen with. The backend also
        // releases the scan tree once a completed analysis has no pending
        // authorization decisions, so a later re-analysis (scheduled pass,
        // cleanup-rule run) legitimately reports noScanYet again — that is not
        // a user-facing failure either.
        if (!quiet && String(error) !== 'err.noScanYet') {
          this.toastError(t('toast.analyzeFailed', [tr(String(error))]));
        }
      } finally {
        this.analysisRun = null;
      }
    })();
    return this.analysisRun;
  }

  /** Load the persisted environment snapshot; `force` re-runs inventory. */
  async loadEnvironment(force = false) {
    if (this.environment && !force) return;
    this.environmentLoading = true;
    try {
      this.environment = force
        ? await apiRefreshEnvironment()
        : await apiEnvironmentSummary();
    } catch {
      this.environment = null;
    } finally {
      this.environmentLoading = false;
    }
  }

  /** Open the settings sheet and load the persisted AI configuration. */
  async openSettings() {
    this.settingsOpen = true;
    void this.loadCleanupRules();
    await this.loadAiConfig();
  }

  /** Load the AI configuration (the assistant tab depends on it). */
  async loadAiConfig() {
    try {
      this.aiConfig = await getAiConfig();
    } catch {
      this.aiConfig = null;
    }
  }

  /** Ask the configured model a free-form question. */
  async askAi(prompt: string): Promise<string> {
    return apiAiPrompt(prompt);
  }

  async loadCleanupRules() {
    try {
      this.cleanupRules = await apiListCleanupRules();
    } catch {
      // Rules are best-effort; the list simply stays empty.
    }
  }

  /** Create or update a rule; returns the saved rule (with its id) or null. */
  async saveCleanupRuleDraft(rule: CleanupRule): Promise<CleanupRule | null> {
    try {
      const saved = await apiSaveCleanupRule(rule);
      this.cleanupRules = await apiListCleanupRules();
      this.toast(t('settings.ruleSaved'));
      return saved;
    } catch (error) {
      this.toastError(tr(String(error)));
      return null;
    }
  }

  /** Ask the composer to open for editing; the component clears it. */
  requestEditRule(rule: CleanupRule) {
    this.editRuleRequest = rule;
  }

  /** Ask the composer to open for editing one routine; the component clears it. */
  requestEditRoutine(routine: Routine) {
    this.editRoutineRequest = routine;
  }

  async toggleCleanupRule(rule: CleanupRule) {
    await this.saveCleanupRuleDraft({ ...rule, enabled: !rule.enabled });
  }

  async removeCleanupRule(id: string) {
    try {
      await apiDeleteCleanupRule(id);
      this.cleanupRules = await apiListCleanupRules();
      this.toast(t('toast.ruleDeleted'));
    } catch (error) {
      this.toastError(t('toast.ruleDeleteFailed', [String(error)]));
    }
  }

  async previewCleanupRule(rule: CleanupRule): Promise<RulePreview | null> {
    try {
      return await apiPreviewCleanupRule(rule);
    } catch (error) {
      this.toastError(tr(String(error)));
      return null;
    }
  }

  async runCleanupRule(rule: CleanupRule) {
    try {
      const result = await apiRunCleanupRule(rule.id);
      const debits = (result.removedPaths ?? []).map((item) => ({
        path: item.path,
        bytes: item.size
      }));
      debitSizes(debits);
      for (const item of debits) applyDeletion(item.path, item.bytes);
      void dirSizeDebit(debits);
      this.sizeRevision += 1;
      void this.runAnalysis();
      this.toast(
        t('toast.ruleRunDone', [String(result.removed), formatSize(result.bytes)])
      );
      await this.loadHistory();
    } catch (error) {
      this.toastError(t('toast.ruleRunFailed', [String(error)]));
    }
  }

  /**
   * Create or update one AI profile. `token`: omitted keeps the stored
   * secret, '' clears it, a value replaces it. Returns whether it succeeded
   * so the sheet can stay open for correction.
   */
  async saveAiProfile(
    draft: {
      id: string | null;
      name: string;
      provider: string;
      endpoint: string;
      model: string;
    },
    token?: string,
  ): Promise<boolean> {
    try {
      this.aiConfig = await saveAiProfile(draft, token);
      this.toast(t('settings.aiSaved'));
      return true;
    } catch (error) {
      this.toastError(t('toast.aiSaveFailed', [tr(String(error))]));
      return false;
    }
  }

  async selectAiProfile(id: string) {
    try {
      this.aiConfig = await selectAiProfile(id);
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  async deleteAiProfile(id: string) {
    try {
      this.aiConfig = await deleteAiProfile(id);
      this.toast(t('settings.aiProfileDeleted'));
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  async setAiEnabled(enabled: boolean) {
    try {
      this.aiConfig = await setAiEnabled(enabled);
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  async saveAiPrompt(prompt: string) {
    try {
      this.aiConfig = await setAiPrompt(prompt);
      this.toast(t('settings.aiSaved'));
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  async setAiLanguage(language: string) {
    try {
      this.aiConfig = await setAiLanguage(language);
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  // ---- deletion ----

  async clean(automatic = false): Promise<number> {
    const targets = this.candidates;
    if (this.cleaning || targets.length === 0) return 0;
    this.cleaning = true;
    this.scheduledPending = null;
    this.cleanupCancelled = false;

    const paths = targets.map((f) => f.path);
    let results: DeleteResultItem[] = [];
    try {
      results = await cleanPaths(paths);
    } catch (error) {
      this.toastError(t('toast.deleteFailed', [String(error)]));
      this.cleaning = false;
      return 0;
    }

    const removed = new Set<string>();
    const cancelledPaths = new Set<string>();
    let bytes = 0;
    for (const result of results) {
      if (result.ok) {
        const target = targets.find((f) => f.path === result.path);
        if (target) {
          // `removed` holds paths: pruneIds and the size bookkeeping below
          // operate on the path-keyed scan tree.
          removed.add(target.path);
          bytes += target.size;
        }
      } else if (result.cancelled) {
        // Stopped before the attempt: leave the row (and its selection)
        // exactly as it was; it is neither a success nor a failure.
        cancelledPaths.add(result.path);
      } else {
        this.toastError(t('toast.cannotDelete', [result.path, tr(result.error ?? '')]));
      }
    }

    // A removed file is not a tree node, so debiting its bytes from the
    // ancestor directories has to be done here, by path. Directories are
    // covered by pruneIds below (their subtree size is debited once); a file
    // inside a removed directory is already part of that subtree, so skip it
    // to avoid counting the same bytes twice.
    const removedDirs = targets
      .filter((target) => removed.has(target.path) && target.isDir)
      .map((target) => `${target.path}/`);
    for (const target of targets) {
      if (!removed.has(target.path) || target.isDir) continue;
      if (removedDirs.some((dir) => target.path.startsWith(dir))) continue;
      this.debitFileFromAncestors(target.path, target.size);
    }

    this.pruneIds(removed);
    this.findings = this.findings.filter((f) => !removed.has(f.path));
    if (removed.size > 0) {
      // Update the shared scan data in place: subtract each removed item from
      // its cached ancestors instead of throwing the whole cache away.
      const debits = targets
        .filter((target) => removed.has(target.path))
        .map((target) => ({ path: target.path, bytes: target.size }));
      debitSizes(debits);
      for (const target of targets) {
        if (removed.has(target.path)) applyDeletion(target.path, target.size);
      }
      void dirSizeDebit(debits);
    }
    const wasCancelled = this.cleanupCancelled || cancelledPaths.size > 0;
    // Keep selection only for items that were not attempted, so pressing
    // "clean" again resumes with the remainder. Build from the original
    // targets (which still exist as findings) instead of the filtered list.
    const keptSelected = new Set<string>();
    for (const target of targets) {
      if (!removed.has(target.path) && cancelledPaths.has(target.path)) {
        keptSelected.add(target.id);
      }
    }
    this.selectedIds = keptSelected;

    this.cleaning = false;
    this.cleanupCancelled = false;
    await this.loadHistory();
    await this.loadRoutines();
    if (bytes > 0) await this.refreshVolumes();
    if (wasCancelled) {
      this.toast(
        t('toast.cleanCancelled', [formatSize(bytes), String(cancelledPaths.size)]),
        'info'
      );
    } else {
      this.toast(
        automatic
          ? t('toast.autoCleanDone', [formatSize(bytes)])
          : t('toast.cleanDone', [formatSize(bytes)])
      );
    }
    return bytes;
  }

  /** Stop the running interactive cleanup after its current item. */
  async cancelCurrentCleanup() {
    if (!this.cleaning) return;
    this.cleanupCancelled = true;
    try {
      await cancelCleanup();
    } catch {
      // The batch may finish between the click and the call; the await on
      // cleanPaths resolves normally either way.
    }
  }

  /**
   * Remove the given directory paths and every descendant, in a single pass
   * through the child index. Roots are paths (the map is path-keyed); ids are
   * resolved through the records when a parent link is needed.
   */
  private pruneIds(roots: Set<string>) {
    if (roots.size === 0) return;
    const remove = new Set(roots);

    // Walk the plain child index to collect every descendant. Child paths are
    // resolved from the path-keyed records via the child index (id -> paths).
    const queue = [...roots];
    while (queue.length > 0) {
      const path = queue.pop()!;
      const node = this.nodeByPath.get(path);
      if (!node) continue;
      for (const childPath of this.childIds.get(node.id) ?? []) {
        if (remove.add(childPath)) queue.push(childPath);
      }
    }

    // Detach removed roots from parents that survive, before deleting records.
    const detach = new Map<string, string[]>();
    for (const path of remove) {
      const parentPath = parentPathOf(path);
      if (!parentPath || remove.has(parentPath)) continue;
      const parent = this.nodeByPath.get(parentPath);
      if (!parent) continue;
      const list = detach.get(parent.id) ?? [];
      list.push(path);
      detach.set(parent.id, list);
    }

    // All parent-chain lookups below must run while the node records still
    // exist; they are deleted later in this function.

    // Recompute surviving ancestor totals (R4.4): each removed component's
    // last known subtree size is subtracted up the surviving parent chain, so
    // the explorer stops showing bytes that are already gone.
    const sizeDeltas = prunedSizeDeltas(
      remove,
      (path) => parentPathOf(path),
      (path) => this.nodeByPath.get(path)?.size
    );
    for (const [path, delta] of sizeDeltas) {
      const node = this.nodeByPath.get(path);
      if (node) node.size = Math.max(0, node.size - delta);
    }

    // Resolve the post-prune view target BEFORE records are deleted: afterwards
    // every parent lookup returns undefined, which previously left the view
    // stranded on a deleted node with an empty directory listing.
    let nextCurrent: string | null = null;
    if (this.currentNodePath && remove.has(this.currentNodePath)) {
      nextCurrent = findSurvivingAncestor(
        this.currentNodePath,
        remove,
        (path) => parentPathOf(path)
      );
    }

    for (const path of remove) {
      const node = this.nodeByPath.get(path);
      if (node) this.childIds.delete(node.id);
      this.nodeByPath.delete(path);
    }
    for (const [parentId, removedChildren] of detach) {
      const list = this.childIds.get(parentId);
      if (list) {
        this.childIds.set(
          parentId,
          list.filter((childPath) => !removedChildren.includes(childPath))
        );
      }
    }

    this.currentFiles = this.currentFiles.filter((file) => !remove.has(file.path));

    if (this.currentNodePath && remove.has(this.currentNodePath)) {
      this.currentNodePath = nextCurrent;
      if (nextCurrent) {
        const node = this.nodeByPath.get(nextCurrent);
        if (node) setScanFocus(node.path);
      }
    }

    this.rebuildCurrentEntries();
  }

  // ---- selection ----

  /** Add a node to the deletion queue via the backend user-mark path. */
  async addManualCandidate(node: Node) {
    if (!node.deletable) {
      this.toastError(t('toast.noDeletePermission', [nameOf(node.path)]));
      return;
    }
    const existing = this.findingsById.get(node.id);
    if (existing) {
      const next = new Set(this.selectedIds);
      next.add(existing.id);
      this.selectedIds = next;
      this.toast(t('toast.addedToQueue', [nameOf(node.path)]));
      return;
    }
    try {
      const finding = await markPath(node.path, node.size || undefined);
      // Append the finding first; rows derive their marked state from it, so
      // the keyed row flips regardless of snapshot/rebuild timing.
      this.findings = [...this.findings, finding];
      const next = new Set(this.selectedIds);
      next.add(finding.id);
      this.selectedIds = next;
      this.toast(t('toast.addedToQueue', [nameOf(node.path)]));
    } catch (error) {
      this.toastError(t('toast.cannotAdd', [nameOf(node.path), String(error)]));
    }
  }

  /** Finding already in the queue for this path, if any. */
  findingForPath(path: string) {
    return this.findings.find((finding) => finding.path === path);
  }

  /** One-click add/remove from the Explorer (works for files and folders). */
  async toggleExplorerCandidate(entry: DirEntry) {
    if (this.isProtected(entry.path) && !this.findingForPath(entry.path)) {
      this.toast(t('toast.protectedPath', [entry.name]));
      return;
    }
    const existing = this.findingForPath(entry.path);
    if (existing) {
      this.toggleSelected(existing.id);
      return;
    }
    try {
      const finding = await markPath(entry.path, entry.size || undefined);
      this.findings = [...this.findings, finding];
      const next = new Set(this.selectedIds);
      next.add(finding.id);
      this.selectedIds = next;
      this.toast(t('toast.addedToQueue', [entry.name]));
    } catch (error) {
      this.toastError(t('toast.cannotAdd', [entry.name, String(error)]));
    }
  }

  toggleSelected(id: string) {
    const next = new Set(this.selectedIds);
    const wasSelected = next.has(id);
    if (wasSelected) next.delete(id);
    else next.add(id);
    this.selectedIds = next;
    // Removing a recommendation from the queue is an explicit "not this one":
    // remember it so a later analysis does not offer it again. Re-adding
    // clears that memory.
    const finding = this.findingsById.get(id);
    if (finding?.safety === 'safe') {
      void this.rememberDismissal(finding, !wasSelected);
    }
  }

  private async rememberDismissal(finding: Finding, dismissed: boolean) {
    try {
      await setFindingDismissed(finding.path, dismissed);
    } catch (error) {
      this.toastError(t('toast.dismissFailed', [String(error)]));
    }
  }

  // ---- history & routines refresh ----

  async loadHistory() {
    try {
      this.history = await listHistory();
    } catch {
      // History is best-effort.
    }
  }

  /** Re-read volume free space: a cleanup changes it, and the dashboard
   *  gauge is otherwise stuck on the value loaded at startup. */
  async refreshVolumes() {
    try {
      this.volumes = await listVolumes();
    } catch {
      // Volumes are best-effort.
    }
  }

  /**
   * Debit a removed item's bytes from every ancestor directory node.
   *
   * Only directories are scan-tree nodes, so `pruneIds` cannot see a removed
   * *file*: without this, the explorer (and anything sized from the tree)
   * keeps reporting the pre-deletion folder total even though the file is
   * gone. Directory findings are handled by `pruneIds`, which debits their
   * last known subtree size exactly once.
   */
  private debitFileFromAncestors(path: string, size: number) {
    if (size <= 0) return;
    const done = new Set<string>();
    let dir = path;
    for (;;) {
      if (dir === '/') break;
      const slash = dir.lastIndexOf('/');
      if (slash < 0) break;
      // `slash === 0` means the next ancestor is the volume root, not a
      // parent segment with an empty name.
      dir = slash === 0 ? '/' : dir.slice(0, slash);
      const node = this.nodeByPath.get(dir);
      if (node && !done.has(node.id)) {
        done.add(node.id);
        node.size = Math.max(0, node.size - size);
      }
      if (dir === '/') break;
    }
  }

  async loadRoutines() {
    try {
      this.routines = await listRoutines();
    } catch {
      // Routines are best-effort.
    }
  }

  async generateAiRoutine(prompt: string): Promise<AiRoutineDraft | null> {
    try {
      return await apiAiRoutine(prompt);
    } catch (error) {
      this.toastError(tr(String(error)));
      return null;
    }
  }

  async saveRoutineDraft(draft: {
    id?: string | null;
    title: string;
    cadence: string;
    paths: string[];
  }): Promise<boolean> {
    try {
      await apiSaveRoutineDraft(draft);
      await this.loadRoutines();
      this.toast(t('routines.aiSaved'));
      return true;
    } catch (error) {
      this.toastError(tr(String(error)));
      return false;
    }
  }

  async acceptSuggestion(name: string, kind: string) {
    try {
      await acceptRoutineSuggestion(name, kind);
      await this.loadRoutines();
      this.routineSuggestions = this.routineSuggestions.filter(
        (s) => !(s.name === name && s.kind === kind)
      );
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  async dismissSuggestion(name: string, kind: string) {
    try {
      await dismissRoutineSuggestion(name, kind);
      this.routineSuggestions = this.routineSuggestions.filter(
        (s) => !(s.name === name && s.kind === kind)
      );
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  async deleteSavedRoutine(id: string) {
    try {
      await deleteRoutine(id);
      await this.loadRoutines();
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  async setSavedRoutineEnabled(id: string, enabled: boolean) {
    try {
      await setRoutineEnabled(id, enabled);
      this.routines = this.routines.map((routine) =>
        routine.id === id ? { ...routine, enabled } : routine
      );
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  async toggleSavedRoutineMode(id: string) {
    try {
      await toggleRoutineMode(id);
      await this.loadRoutines();
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  async runSavedRoutine(id: string) {
    try {
      this.toast(t('toast.routineRunning'), 'info');
      const results = await runRoutine(id);
      await this.loadHistory();
      await this.loadRoutines();
      const removed = results.filter((item) => item.ok && !item.cancelled).length;
      if (removed === 0) {
        this.toast(t('toast.noKindSafe'), 'info');
      } else {
        this.toast(t('toast.routineRunDone', [String(removed)]));
      }
      if (results.some((item) => !item.ok && !item.cancelled)) {
        this.toastError(t('toast.settingsFailed', [results.find((item) => item.error)?.error ?? '']));
      }
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  /** Add a Smart finding's cleanable family as a standing routine. */
  async addRoutineFromFinding(finding: Finding) {
    try {
      await saveRoutine(finding.name, finding.kind, finding.size);
      await this.loadRoutines();
      this.toast(t('toast.routineSaved', [finding.name]));
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  /** Add one Explorer item (a folder or file) as a path-based routine. */
  async addRoutineFromNode(node: Node) {
    try {
      await saveRoutine(nameOf(node.path), '', node.size, node.path);
      await this.loadRoutines();
      this.toast(t('toast.routineSaved', [nameOf(node.path)]));
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  // ---- automatic mode & monitor ----

  async toggleAuto() {
    const nextMode = this.autoOn ? 'notify' : 'auto';
    try {
      await setAutoCleanMode(nextMode);
      this.autoOn = nextMode === 'auto';
      if (this.autoOn) {
        if (!this.monitorRunning) {
          await startMonitor();
          this.monitorRunning = true;
        }
        this.toast(t('toast.autoOn'));
      } else {
        this.toast(t('toast.autoOff'));
      }
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  async refreshMonitorStatus() {
    try {
      const status: MonitorStatusInfo = await monitorStatus();
      this.autoOn = status.autoMode === 'auto';
      this.monitorRunning = status.running;
      this.scheduledOn = status.scheduledCleanupEnabled;
      this.scheduledHour = status.scheduledHour;
      this.scheduledAutoExecute = status.scheduledAutoExecute;
      this.protectedPaths = status.protectedPaths ?? [];
      this.cleanupMethod = status.cleanupMethod === 'delete' ? 'delete' : 'trash';
    } catch {
      // Status is best-effort.
    }
  }

  /** Persist the protected-directory list (absolute paths). */
  async saveProtectedPaths(paths: string[]) {
    try {
      const status = await setProtectedPaths(paths);
      this.protectedPaths = status.protectedPaths;
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  async saveCleanupMethod(method: 'trash' | 'delete') {
    try {
      const status = await setCleanupMethod(method);
      this.cleanupMethod = status.cleanupMethod === 'delete' ? 'delete' : 'trash';
    } catch (error) {
      this.toastError(tr(String(error)));
    }
  }

  /** True when `path` sits inside a protected directory. */
  isProtected(path: string): boolean {
    return this.protectedPaths.some(
      (root) => path === root || path.startsWith(root.endsWith('/') ? root : `${root}/`)
    );
  }

  async saveScheduled(enabled: boolean, hour: number, autoExecute = this.scheduledAutoExecute) {
    try {
      await setScheduledCleanup(enabled, hour, autoExecute);
      this.scheduledOn = enabled;
      this.scheduledAutoExecute = autoExecute;
      this.scheduledHour = hour;
    } catch (error) {
      this.toastError(t('toast.settingsFailed', [String(error)]));
    }
  }

  // ---- focused directory watching ----

  private watchCurrentDir() {
    const path = this.currentNode?.path ?? this.scopePath;
    if (!path) return;
    watchFs(path, false).catch(() => undefined);
  }

  // ---- misc ----

  toast(message: string, tone: ToastTone = 'success') {
    const id = ++this.toastSeq;
    this.toasts = [...this.toasts, { id, message, tone }];
    setTimeout(() => {
      this.toasts = this.toasts.filter((t) => t.id !== id);
    }, tone === 'error' ? 5000 : 3200);
  }

  /** Convenience for failure toasts; keeps call sites terse. */
  toastError(message: string) {
    this.toast(message, 'error');
  }
}

/**
 * Last path segment of a directory, used wherever a scan node's display name
 * is needed (scan nodes no longer store a `name` field).
 */
function nameOf(path: string): string {
  if (path === '/' || path === '') return '/'; // volume root
  const slash = path.lastIndexOf('/');
  return slash < 0 ? path : path.slice(slash + 1);
}

/**
 * Parent directory path of a scan node. The root volume has no parent; paths
 * with a single segment (e.g. `/Users`) belong to the volume root `/`.
 */
function parentPathOf(path: string): string | null {
  if (path === '/' || path === '') return null;
  const slash = path.lastIndexOf('/');
  if (slash <= 0) return '/';
  return path.slice(0, slash);
}

function formatSize(bytes: number): string {
  return `${(bytes / 1024 ** 3).toFixed(1)} GB`;
}

function stripTrailingSlash(path: string): string {
  return path.length > 1 ? path.replace(/\/+$/, '') : path;
}

/** Whether `path` is `ancestor` itself or a directory nested inside it. */
function pathIsWithin(path: string, ancestor: string): boolean {
  const a = stripTrailingSlash(ancestor);
  const p = stripTrailingSlash(path);
  return p === a || p.startsWith(`${a}/`);
}

export const store = new AppStore();
