import { recyclable, uniqueTargets, receiptMatches, type Review, type Receipt } from './review';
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
  onReviewRequested,
  setFindingDismissed,
  listCleanupRules as apiListCleanupRules,
  saveCleanupRule as apiSaveCleanupRule,
  deleteCleanupRule as apiDeleteCleanupRule,
  previewCleanupRule as apiPreviewCleanupRule,
  runCleanupRule as apiRunCleanupRule,
  aiRoutine as apiAiRoutine,
  getAiConfig,
  saveAiProfile,
  type AiProfileDraft,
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
  scanSubscription, onScanStarted, type ScanSubscription,
  onFsRevision, onFsStale, type FsRevision,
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
  clearSizeCache, resetSizes, invalidateSizeScope,
  peekSize,
  debitSizes,
  seedSize,
  setDerivedSize
} from './sizeCache';
import {
  listingFor,
  updateListing,
  resetListings,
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

export type SubTab = 'smart' | 'explorer' | 'history' | 'routines';

/**
 * Live, event-driven state behind the home screen and subpages.
 * Nodes stream in through batched scan updates; the explorer renders the
 * current folder as soon as its first batch arrives. Candidates, history and
 * routines all come from the backend so the same guardrails run everywhere.
 */
class AppStore {
  // ---- hub navigation ----
  view = $state<'home' | 'sub'>('home');
  subTab = $state<SubTab>('smart');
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
  // Map iteration order doubles as LRU order, oldest first.
  nodeByPath = new Map<string, Node>();
  /** Directory id -> paths of its directory children (plain index). */
  childIds = new Map<string, Set<string>>();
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
  private entriesRevision = $state(0);
  private entrySnapshot?: Node[];
  // A root installed by scan://batch is a temporary directory preview,
  // not a request to drain the drill cursor on each Store revision.
  private streamOnly = false;
  private publishTimer?: ReturnType<typeof setTimeout>;

  /** The full drill snapshot is only needed on demand. Keep old snapshots immutable. */
  get listEntries(): Node[] {
    this.entriesRevision;
    return this.entrySnapshot ??= [
      ...this.sortedDirectories(), ...[...this.currentFiles].sort((a, b) => b.size - a.size)
    ].map(node => ({ ...node }));
  }

  // ---- scan-independent explorer ----
  /** Directory currently opened (breadcrumb + left list). */
  explorerPath = $state('');
  /** The folder selected on the left; the right pane shows its children. */
  explorerSelectedDir = $state<DirEntry | null>(null);
  /** Children (directories + files) of the selected folder. */
  explorerRight = $state<DirEntry[]>([]);
  explorerRightPath = $state('');
  explorerRightLoading = $state(false);
  explorerReadError = $state('');
  explorerUnverified = $state(false);
  private focusTicket = 0;
  private verifiedTicket = -1;
  liveScope = $state<import('./ipc').ScopeStatus | null>(null);
  // Remember positions only, never listing rows or expired snapshot cursors.
  readonly explorerPositions = new Map<string, {
    visible: number; anchor?: string; offset: number; scroll: number;
  }>();

  // During a scan the fetch queue defers reads of the active tree. Use
  // actual directory discoveries until a complete indexed listing arrives.
  get explorerReading() {
    return this.explorerRightLoading || (this.scanning && this.explorerPath === this.scopePath
      && !this.explorerRight.length && !this.explorerReadError && this.explorerQuality !== 'rejected');
  }

  // Only mounted lists rank the plain directory records. The homepage
  // never needs a sorted snapshot and file rows come from list_dir_entries.
  streamedDirs = $derived.by(() => {
    if (!this.scanning || this.explorerRight.length || this.currentNodePath !== this.explorerPath) {
      return null;
    }
    this.entriesRevision;
    return this.sortedDirectories();
  });

  streamedRows(limit: number): DirEntry[] {
    return (this.streamedDirs ?? []).slice(0, limit).map(node => ({
      path: node.path, name: nameOf(node.path), isDir: true,
      size: node.size, known: !node.pending, sizeVerified: !node.pending,
      quality: node.status === 'denied' || node.status === 'awaiting' ? 'rejected' : node.quality
    }));
  }
  /** A Store folder revision arrived while the listing request was in flight. */
  private folderChangedDuringLoad = false;
  private pendingRetryTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingRetries = 0;
  private pendingRetryPath = '';
  previewNotice = $state('');
  explorerSelected = $state<DirEntry | null>(null);
  /** Recursive total of the current directory; null while it is computed. */
  explorerTotal = $state<number | null>(null);
  explorerQuality = $state<DirEntry['quality']>();
  explorerCount=$state(0);
  explorerCursor=$state<import('./ipc').PageCursor|null>(null);
  private explorerSummary:import('./ipc').PageSummary={count:0,bytes:0,unknown:0,estimated:0,rejected:0};
  private paging=false;
  private explorerIndex=new Map<string,number>();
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

  quickView = $state<'locations' | 'picker' | null>(null);
  get formalEpoch() { return this.scanEpoch; }

  scanPhase = $state<'idle' | 'scanning' | 'cancelling' | 'stopped' | 'failed' | 'completed'>('idle');
  analysisPhase = $state<'pending' | 'analyzing' | 'ready' | 'error'>('pending');
  previousScan = $state<{ root: string; files: number; bytes: number; partial: boolean } | null>(null);
  hasProgress = $state(false);
  scanStartedAt = $state(0);
  // Keep the endpoint across navigation and analysis. A rejected cancellation
  // resumes the original clock, including time spent waiting for the scanner.
  scanEndedAt = $state<number | null>(null);

  get scanVolume() {
    return this.scopePath
      ? this.volumes.find(v => v.mountPoint === this.scopePath)
      : this.volumes.find(v => !v.isRemovable) ?? this.volumes[0];
  }

  get usedPercent() {
    return this.volumeUsedPercent(this.scanVolume);
  }

  volumeUsedPercent(volume?: VolumeInfo) {
    if (!volume || !Number.isFinite(volume.totalBytes) || volume.totalBytes <= 0 ||
        !Number.isFinite(volume.availableBytes) || volume.availableBytes < 0 ||
        volume.availableBytes > volume.totalBytes) return null;
    return 100 * (volume.totalBytes - volume.availableBytes) / volume.totalBytes;
  }

  get scanning() {
    return this.scanPhase === 'scanning' || this.scanPhase === 'cancelling';
  }

  get restricted() {
    if (this.liveScope) return (this.liveScope.rejectedCount ?? this.liveScope.rejected.length) > 0 || this.permissionRequests.length > 0;
    return this.skippedPaths.length > 0 || this.progress.awaiting > 0 || !!this.progress.denied || this.permissionRequests.length > 0;
  }

  get partialScan() {
    return this.restricted || this.stale || this.liveScope?.exact === false || this.explorerUnverified;
  }

  get scanStatus() {
    if (this.scanPhase !== 'completed') return this.scanPhase;
    if (this.analysisStale) return 'outdated';
    if (this.partialScan) return 'partial';
    if (this.analysisPhase !== 'ready') return this.analysisPhase;
    return this.hasFindings ? 'suggestions' : 'empty';
  }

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
  permissionsOpen = $state(false);
  permissionError = $state('');
  private skippedPaths = $state<string[]>([]);
  permissionTarget = $state('');
  showPermissions(path = '') {
    this.permissionTarget = path;
    this.permissionError = '';
    this.permissionsOpen = true;
  }
  get unread() {
    return this.liveScope
      ? (this.liveScope.rejectedCount ?? this.liveScope.rejected.length)
      : Math.max(this.permissionRequests.length + this.skippedPaths.length,
          this.progress.awaiting + (this.progress.denied ?? 0));
  }
  // Skipping a grantable folder does not make it a system-protected folder.
  get skippedUnread() {
    const scope = this.liveScope;
    if (!scope || scope.rejectedTruncated) return this.skippedPaths;
    return this.skippedPaths.filter(path => scope.rejected.includes(path));
  }

  get onlySkippedUnread() {
    if (!this.unread || !this.skippedPaths.length) return false;
    const skipped = new Set(this.skippedPaths);
    const scope = this.liveScope;
    if (!scope) return this.unread === skipped.size;
    if (scope.rejectedTruncated) return false;
    return scope.rejected.every(path => skipped.has(path));
  }
  get analysisStatus() {
    if (this.analysisStale) return 'outdated';
    if (this.analysisPhase !== 'ready') return this.analysisPhase;
    return this.hasFindings ? 'suggestions' : 'empty';
  }
  scanError = $state('');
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
  findings = $state.raw<Finding[]>([]);

  private findingsByPath = $derived.by(() => {
    const map = new Map<string, Finding>();
    for (const finding of this.findings) {
      if (!map.has(finding.path)) map.set(finding.path, finding);
    }
    return map;
  });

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
  receipt = $state.raw<Receipt | null>(null);
  runningPermanent = $state(false);
  private uncertainEpoch = $state<number | null>(null);

  get awaitingVerification() {
    return this.uncertainEpoch === this.scanEpoch;
  }

  get canClean() {
    return !this.quickView && this.scanPhase === 'completed' && this.scanEpoch > 0 && this.scanEpoch < 2 ** 52 && !!this.scopePath &&
      this.analysisPhase === 'ready' && !this.analysisStale && !this.partialScan && !this.changeGap &&
      this.uncertainEpoch !== this.scanEpoch && !this.cleaning;
  }

  /**
   * Path policy shared by queueing and cleanup eligibility. Live listing
   * changes are a cleanup-freshness gate, not a path-policy refusal: the
   * Browse list still lets the user queue a changed file or folder, while
   * review/cleanup stays blocked until a rescan (see `changeAffects`).
   */
  queueable(path: string) {
    const root = this.scopePath;
    if (this.quickView || !root || root === path || !pathIsWithin(path, root)) return false;
    return !this.volumes.some(v => v.mountPoint !== root && pathIsWithin(v.mountPoint, root)
        && pathIsWithin(path, v.mountPoint)) &&
      !this.isProtected(path) && !this.protectedPaths.some(root => pathIsWithin(root, path));
  }

  /**
   * Queueing a path from Browse does not require a finished scan, ready
   * analysis or a verified listing: the delete queue is not an approval, and
   * review/cleanup still requires `canClean` plus `eligible` (change,
   * fingerprint and revision gates). Only states that own or rebuild the
   * findings list block manual queueing.
   */
  get canQueue() {
    return !this.quickView && !this.cleaning && !this.scanning && !this.analysisBusy;
  }

  /**
   * Manual-only batches do not need a completed scan: each item carries the
   * fingerprint captured by `mark_path` and is re-verified immediately before
   * removal. Concurrency and uncertainty states still block review, and
   * non-manual recommendations remain gated by `canClean`.
   */
  get canManualClean() {
    return this.canQueue && !this.changeGap && !this.stale &&
      !this.awaitingVerification && !!this.scopePath;
  }

  eligible(path: string) {
    return this.queueable(path) && !this.changeAffects(path);
  }

  private isManualFinding(item: Finding) {
    return item.source === 'user' && item.kind === 'userMarked' && item.safety === 'review';
  }

  /** Whether the current queue can be opened in the review dialog. */
  get canReview() {
    const candidates = this.candidates;
    if (!candidates.length || candidates.some(item => !this.eligible(item.path))) return false;
    if (this.canClean) return true;
    return this.canManualClean && candidates.every(item => this.isManualFinding(item));
  }

  get safeItems() {
    return this.smartItems.filter(item => item.safety === 'safe' && recyclable(item) && this.eligible(item.path));
  }

  review(): Review | null {
    const candidates = this.candidates;
    if (!candidates.length || candidates.some(item => !this.eligible(item.path))) return null;
    const manual = candidates.every(item => this.isManualFinding(item));
    if (!this.canClean && !(this.canManualClean && manual)) return null;
    const items = uniqueTargets(candidates);
    return { purpose: this.canClean ? 'formal' : 'manual', epoch: this.scanEpoch, revision: this.revision,
      setting: this.cleanupMethod, root: this.scopePath!, items: $state.snapshot(items),
      merged: candidates.length - items.length };
  }

  matches(review: Review) {
    const current = this.review();
    if (!current) return false;
    // Before the first scan, audits can advance the cursor while the
    // reviewed objects stay identical. Submit the latest observed revision
    // only after checking every other field against the original plan.
    if (review.purpose === 'manual' && review.epoch === 0) {
      current.revision = review.revision;
    }
    return JSON.stringify(current) === JSON.stringify(review);
  }

  /** Set while the user asked a running cleanup to stop. */
  cleanupCancelled = $state(false);

  /** Bumped on scope switch so transitions can reset. */
  treeVersion = $state(0);

  /** True outside the Tauri shell, when every command is served by the mock. */
  browserMode = $state(false);

  private toastSeq = 0;
  private started = false;
  // Keep the last accepted epoch even while scanEpoch is zero during start.
  private lastEpoch = 0;
  private starting: Promise<number> | null = null;
  /**
   * Epoch id of the scan whose events may touch the current tree. Zero while a
   * new scan is starting, so late events from the previous scan are dropped.
   */
  private scanEpoch = $state(0);
  private generation = 0;
  private revision = $state(0);
  private idleSnapshotRevision = 0;
  private storeRevision = 0;
  private seenPaths = new Map<string,number>();
  private snapshotSeq=0;
  private buffered: Array<()=>void>|null=null;
  private subscriptionRoot = $state<string | null>(null);
  private observedRevision=0;
  analysisStale = $state(false);
  // A direct listing change excludes that subtree and enclosing cleanup
  // targets. A size roll-up alone must not exclude siblings.
  private changeGap = $state(false);
  private changes = $state.raw(changeIndex([]));

  changeAffects(path: string) {
    const { dirs, parents } = this.changes;
    if (!dirs.size) return false;
    const key = changeKey(path);
    if (parents.has(key)) return true;
    // At epoch zero, mirror the backend's manual subtree guard. A parent
    // listing can change when a sibling is created.
    if (!this.scanEpoch) return dirs.has(key);
    for (let p: string | null = key; p; p = parentPathOf(p)) {
      if (dirs.has(p)) return true;
    }
    return false;
  }

  private noteChanges(paths: string[]) {
    // An earlier subscription can arrive after a newer analysis response.
    // Only a new scan can restore eligibility within a changed subtree.
    if (paths.every(p => this.changes.dirs.has(changeKey(p)))) return;
    this.changes = changeIndex([...this.changes.dirs, ...paths]);
    const removed = this.findings.filter(item => this.selectedIds.has(item.id) && this.changeAffects(item.path));
    if (removed.length) {
      const selected = new Set(this.selectedIds);
      for (const item of removed) selected.delete(item.id);
      this.selectedIds = selected;
    }
  }
  private explorerSeq = 0;
  private previewSeq = 0;
  private childSeq = 0;
  private filesSeq = 0;
  private early: BatchUpdate[] | null = null;
  private earlyDone: ScanDoneEvent[] = [];
  stale = $state(false);
  /** Resolvers waiting for a specific scan's done event during a scope switch. */
  private scanStopWaiters = new Map<number, () => void>();

  // ---- scope lookups ----

  get currentVolume(): VolumeInfo | null {
    return this.volumes.find((v) => v.id === this.scopeId) ?? null;
  }

  /** Root path of the active scan. */
  get scopePath(): string | null {
    return this.subscriptionRoot ?? this.currentVolume?.mountPoint ?? null;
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
    return this.stale || (path ? !this.settledChildren.has(path) : false);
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
      existing.quality = node.quality;
      this.touch(existing);
      return existing;
    }
    this.nodeByPath.set(node.path, node);
    // Evict only once the batch has registered every visible child.
    return node;
  }

  /** Mark a path as most-recently-used. */
  private touch(node: Node) {
    this.nodeByPath.delete(node.path);
    this.nodeByPath.set(node.path, node);
  }

  /** Drop a path (and its child index) from the bounded cache. */
  private dropNode(path: string) {
    const node = this.nodeByPath.get(path);
    if (node) this.childIds.delete(node.id);
    this.nodeByPath.delete(path);
    this.settledChildren.delete(path);
  }

  /** Evict least-recently-used entries until the cache fits its cap. The
   *  drill chain and the open folder's children are the synchronous working
   *  set and are never evicted. */
  private evictCache() {
    if (this.nodeByPath.size <= AppStore.MAX_CACHED_TREE_NODES) return;
    const pinned = new Set<string>();
    let node = this.currentNode;
    if (!node) return;
    const children = this.childIds.get(node.id);
    while (node && !pinned.has(node.path)) {
      pinned.add(node.path);
      node = this.parentNodeOf(node);
    }
    for (const path of this.nodeByPath.keys()) {
      if (this.nodeByPath.size <= AppStore.MAX_CACHED_TREE_NODES) break;
      if (!pinned.has(path) && !children?.has(path)) this.dropNode(path);
    }
  }

  /**
   * Materialize a `scan_children` reply: insert (or refresh) each child node
   * and index it under the folder's id. Later `scan://batch` sized events
   * keep updating the cached records by path.
   */
  private rememberChildren(path: string, children: WireNode[]) {
    const folder = this.nodeByPath.get(path);
    if (!folder) return;
    const list = new Set<string>();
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
      list.add(node.path);
    }
    this.childIds.set(folder.id, list);
    this.evictCache();
  }

  private sortedDirectories(): Node[] {
    const cur = this.currentNode;
    const dirs: Node[] = [];
    if (cur) {
      for (const path of this.childIds.get(cur.id) ?? []) {
        const node = this.nodeByPath.get(path);
        if (node) dirs.push(node);
      }
    }
    return dirs.sort((a, b) => b.size - a.size);
  }

  private rebuildCurrentEntries() {
    this.entrySnapshot = undefined;
    // The Rust 2,000-record cap can flush many times in a single frame.
    // Apply data synchronously, but publish at most one list update per
    // normal pump window. Counters, permissions and done never wait here.
    if (this.scanning && this.view === 'sub') {
      this.publishTimer ??= setTimeout(() => {
        this.publishTimer = undefined;
        this.entriesRevision++;
      }, 64);
    } else {
      this.entriesRevision++;
    }
  }

  // ---- candidate getters ----

  get visible(): Finding[] {
    return this.findings.filter((f) => f.safety !== 'keep');
  }

  /** Manual picks stay in the review queue, outside scan suggestions. */
  smartItems = $derived.by(() =>
    this.findings.filter(f => f.source !== 'user' && (f.safety === 'safe' || f.safety === 'review'))
      .sort((a, b) => b.size - a.size)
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
    return this.smartItems.length > 0;
  }

  private sumBy(risk: string): number {
    return this.findings
      .filter((f) => f.safety === risk && !this.changeAffects(f.path))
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

  private acceptVersion(path:string,revision:number) {
    if (revision < this.storeRevision || revision < (this.seenPaths.get(path) ?? 0)) return false;
    this.seenPaths.set(path,revision);
    this.observedRevision=Math.max(this.observedRevision,revision);
    return true;
  }

  private observeScope(scope: import('./ipc').ScopeStatus) {
    if (scope.epoch !== this.scanEpoch || scope.root !== this.scopePath || !scope.epoch) return;
    const previous = this.liveScope;
    if (this.scanPhase === 'completed' && previous) {
      const changed = previous.rejectedDigest !== undefined && scope.rejectedDigest !== undefined
        ? previous.rejectedDigest !== scope.rejectedDigest
        : previous.rejected.some(path => !scope.rejected.includes(path));
      if (changed) {
        this.analysisStale = true;
        this.selectedIds = new Set();
      }
    }
    this.liveScope = scope;
    // A truncated sample cannot prove a pending request recovered; grant/skip
    // and the next full scope update remove cards instead.
    if (!scope.rejectedTruncated) {
      const rejected = new Set(scope.rejected);
      this.permissionRequests = this.permissionRequests.filter(req => rejected.has(req.path));
    }
  }

  private adoptSnapshot(s:ScanSubscription) {
    // A snapshot can beat its live event. Recover a missed cursor for
    // submission without consuming the event or importing cold baselines.
    if (s.epoch === 0 && !this.scanEpoch && !this.scanning && !this.early && !s.stale &&
        s.revision > Math.max(this.revision, this.idleSnapshotRevision)) {
      this.idleSnapshotRevision = s.revision;
      this.stale = false;
    }
    if (this.early || !s.epoch || s.epoch >= 2 ** 52 || (s.epoch !== this.scanEpoch && s.epoch <= this.lastEpoch)) return;
    const switched = this.scanEpoch !== s.epoch;
    if (switched) {
      this.generation++;
      this.resetScanState();
      this.lastEpoch = this.scanEpoch = s.epoch;
      this.subscriptionRoot=s.root;
      const volume=this.volumes.find(v=>v.mountPoint===s.root);
      this.scopeId = volume?.id ?? null;
    }
    const gap=s.revision>this.revision || s.storeRevision>this.observedRevision;
    if (s.changedDirs && s.revision >= this.revision) {
      this.noteChanges(s.changedDirs);
      this.changeGap = false;
    }
    if (s.analysisStale) {
      this.analysisStale=true; this.findings=[];this.selectedIds=new Set();this.routineSuggestions=[];
    }
    if (s.scope && (switched || gap || !this.liveScope) && s.revision >= this.revision && s.storeRevision >= this.storeRevision) {
      this.observeScope(s.scope);
    }
    if (switched || gap) {
      this.stale=s.stale;
      this.revision=Math.max(this.revision,s.revision);
      this.storeRevision=Math.max(this.storeRevision,s.storeRevision);
      this.observedRevision=Math.max(this.observedRevision,s.storeRevision);
      resetListings(); resetSizes(); this.settledChildren.clear();
      if (this.currentNodePath && !this.streamOnly) {
        void this.loadChildren(this.currentNodePath, true);
        void this.refreshCurrentFiles();
      }
      if(this.explorerPath)void this.openExplorer(this.explorerPath,true);
    }
    if (s.stale) this.stale = true;
    if (!s.running && this.scanning) {
      void this.handleScanDone({
        epoch: s.epoch, root: s.root ?? '', cancelled: s.cancelled,
        failed: s.failed, snapshotError: s.snapshotError, progress: s.progress
      });
    }
  }

  private async syncSubscription(handoff = false) {
    if(this.early || this.buffered) return;
    const seq = ++this.snapshotSeq, gen = this.generation;
    if (handoff) this.buffered = [];
    try {
      const s = await scanSubscription(this.scanEpoch, this.changeGap ? undefined : this.revision).catch(() => null);
      if (s && seq === this.snapshotSeq && gen === this.generation) this.adoptSnapshot(s);
    } finally {
      if (handoff) this.replayEvents();
    }
  }

  private replayEvents() {
    const replay = this.buffered ?? [];
    this.buffered = null;
    // A queued start can open another snapshot while replaying.
    for (const fn of replay) this.receiveEvent(fn);
  }

  private receiveEvent(fn: () => void) {
    if (this.buffered) this.buffered.push(fn);
    else fn();
  }

  async init() {
    if (this.started) return;
    this.started = true;

    this.browserMode = !isTauri();
    if (this.browserMode) this.toast(t('toast.browserMode'), 'info');

    window.addEventListener('focus', () => {
      if (this.quickView) return;
      const path = this.explorerPath || this.currentNodePath || this.scopePath;
      if (path && this.view === 'sub' && this.subTab === 'explorer') this.focusExplorer(path, true);
      else if (path && this.scanEpoch) void watchFs(path, true);
    });
    startupMark('init:parallel-start');
    // Listeners first, and awaited: they are a few cheap registrations, and
    // a scan already running on the backend must not emit its first batches
    // into an unsubscribed webview.
    this.buffered=[];
    const receive = (fn: () => void) => this.receiveEvent(fn);
    await Promise.all([
      onReviewRequested(() => this.goSub('smart')),
      onScanStarted(()=>receive(()=>void this.syncSubscription(true))),
      onScanBatch(batch=>receive(()=>{if(this.early)this.early.push(batch);else this.handleBatch(batch)})),
      onFsRevision(event=>receive(()=>this.applyRevision(event))),
      onFsStale(epoch=>receive(()=>{if(epoch===this.scanEpoch)this.stale=true})),
      onScanDone(event=>receive(()=>{if(this.early)this.earlyDone.push(event);else void this.handleScanDone(event)})),
      onScanRefreshed(event=>receive(()=>void this.handleRefreshed(event))),
      onFsDeleted(event=>receive(()=>this.pruneIds(new Set([event.path])))),
      onFoldersChanged(change=>receive(()=>this.handleFoldersChanged(change))),
      onFoldersFailed(event=>receive(()=>this.handleFoldersFailed(event))),
      onSizesChanged(change=>receive(()=>this.handleSizeChanged(change))),
      onMonitorEvent((event) => this.handleMonitorEvent(event)),
      onScheduledReady((event) => this.handleScheduledReady(event))
    ]);

    // All remaining bootstrap calls are independent; issuing them together
    // collapses what used to be a serial chain of IPC round trips
    // (scanRunning → warnings → volumes → history → routines) into one wave.
    // The main-thread cost of each Tauri command is identical; only the
    // waiting overlaps.
    const activeEpochPromise = scanSubscription().catch(() => null);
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

    this.volumes=volumes;
    if (activeEpoch) this.adoptSnapshot(activeEpoch);
    this.replayEvents();

    // A missing tail event cannot be detected by sequence gaps alone.
    if(isTauri())window.setInterval(()=>void this.syncSubscription(),1000);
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
    if (preferred && !this.scopeId) this.scopeId = preferred.id;
  }

  // ---- scope selection ----

  scanPrompt = $state<{ id: string | null; root: string; old: string | null; epoch: number; stop: boolean } | null>(null);
  switching = $state(false);

  async selectDisk(id: string) {
    const root = this.volumes.find(v => v.id === id)?.mountPoint;
    if (root) await this.requestScan(id, root);
  }

  async rescan() {
    if (!this.scanning && this.scopePath) await this.requestScan(this.scopeId, this.scopePath);
  }

  private async requestScan(id: string | null, root: string) {
    this.quickView = null;
    if (this.scanPrompt || this.switching || this.cleaning || this.scanPhase === 'cancelling' ||
        (this.scanning && this.scopePath === root)) return;
    if (this.scanning || this.selectedIds.size || (this.scopePath && this.scopePath !== root)) {
      this.scanPrompt = { id, root, old: this.scopePath, epoch: this.scanEpoch, stop: this.scanning };
      return;
    }
    await this.startScope(id, root);
  }

  async confirmScan() {
    const prompt = this.scanPrompt;
    this.scanPrompt = null;
    if (!prompt || this.switching || this.cleaning || prompt.old !== this.scopePath ||
        (prompt.epoch && prompt.epoch !== this.scanEpoch) || this.scanning !== prompt.stop) return;
    await this.startScope(prompt.id, prompt.root);
  }

  private async startScope(id: string | null, root: string) {
    this.switching = true;
    try {
      await this.switchScope(id, root);
    } finally {
      this.switching = false;
    }
  }

  private async switchScope(id: string | null, root: string) {
    // A switch during the start IPC must wait for the old epoch before
    // targeting cancellation. Epoch zero cannot cancel a running scan.
    if (this.starting) await this.starting.catch(() => null);

    // Stop the current scan before switching: the backend rejects a second
    // concurrent start with "scan already running", and late batches from the
    // old scan could otherwise repopulate the reset tree (the first
    // parentId===null entry wins the root slot).
    const priorGeneration = this.generation;
    if (this.scanning) {
      this.scanEndedAt = performance.now();
      this.scanPhase = 'cancelling';
      if (!await this.cancelForSwitch()) return;
    }
    if (priorGeneration !== this.generation) return;
    const generation = ++this.generation;

    // resetScanState clears scanEpoch to 0; no real scan carries epoch 0, so
    // every straggler event from the previous scan is rejected until the new
    // scan reports its id below.
    this.resetScanState();
    this.scopeId = id;
    this.subscriptionRoot = root;
    this.early = [];
    this.earlyDone = [];
    let epoch: number;
    try {
      this.starting = startScan(root, root);
      epoch = await this.starting;
      if (!(epoch > 0 && epoch < 2 ** 52)) throw 'home.scan.failed';
      if (generation !== this.generation) return;
    } catch (error) {
      if (generation !== this.generation) return;
      this.early = null;
      this.scanEndedAt ??= performance.now();
      this.scanPhase = 'failed';
      this.scanError = tr(String(error));
      this.toastError(t('toast.scanStartFailed', [this.scanError]));
      return;
    } finally {
      this.starting = null;
    }
    this.lastEpoch = this.scanEpoch = epoch;
    if (this.explorerPath === root) void this.openExplorer(root);
    const buffered = this.early;
    this.early = null;
    for (const batch of buffered) this.handleBatch(batch);
    this.watchCurrentDir();
    const done = this.earlyDone.find(event => event.epoch === epoch);
    this.earlyDone = [];
    if (done) void this.handleScanDone(done);
    else if (this.scanPhase === 'cancelling') void this.sendCancel(epoch);
    // The completion tuple collapses failure and cancellation. Only the
    // subscription can safely recover a missed done event and its counters.
    await this.syncSubscription();
  }

  /**
   * Cancel the running scan as part of a scope switch and wait for its
   * `scan://done` event, so the backend's running flag has cleared before the
   * new start is attempted. A timeout bounds the wait in case the done event
   * is missed.
   */
  private async cancelForSwitch(): Promise<boolean> {
    const oldEpoch = this.scanEpoch;
    const stopped = new Promise<boolean>(resolve => {
      this.scanStopWaiters.set(oldEpoch, () => resolve(true));
    });
    try {
      await cancelScan(oldEpoch);
      const done = await Promise.race([stopped, new Promise<boolean>(resolve =>
        setTimeout(() => resolve(false), 3000))]);
      if (!done) throw t('err.scanNotReady');
      return true;
    } catch (error) {
      if (this.scanEpoch === oldEpoch && this.scanning) {
        this.scanEndedAt = null;
        this.scanPhase = 'scanning';
        this.toastError(t('toast.scanCancelFailed', [tr(String(error))]));
      }
      return false;
    } finally {
      this.scanStopWaiters.delete(oldEpoch);
    }
  }

  /** Cancel the running scan from the UI. */
  async cancelCurrentScan() {
    if (this.scanPhase !== 'scanning') return;
    this.scanEndedAt = performance.now();
    this.scanPhase = 'cancelling';
    // During start, queue the stop until we know which epoch to cancel.
    if (this.scanEpoch) await this.sendCancel(this.scanEpoch);
  }

  private async sendCancel(epoch: number) {
    try {
      await cancelScan(epoch);
    } catch (error) {
      if (this.scanEpoch !== epoch || this.scanPhase !== 'cancelling') return;
      this.scanEndedAt = null;
      this.scanPhase = 'scanning';
      this.toastError(t('toast.scanCancelFailed', [String(error)]));
    }
  }

  private resetScanState() {
    if (this.scanPhase === 'completed' && this.scopePath && this.hasProgress) {
      const { files, bytes } = this.progress;
      this.previousScan = { root: this.scopePath, files, bytes, partial: this.partialScan };
    }
    this.quickView = null;
    this.scanEndedAt = null;
    this.scanPhase = 'scanning';
    this.scanError = '';
    this.scanStartedAt = performance.now();
    this.hasProgress = false;
    this.analysisPhase = 'pending';
    this.revision = 0;
    this.idleSnapshotRevision = 0;
    this.seenPaths.clear();this.observedRevision=0;
    this.storeRevision = 0;
    this.analysisStale = false;
    this.changes = changeIndex([]);
    this.changeGap = false;
    this.stale = false;
    this.childSeq++;
    this.filesSeq++;
    this.explorerSeq++;
    this.focusTicket++;
    this.explorerUnverified = false;
    this.liveScope = null;
    this.explorerPositions.clear();
    this.explorerSelected = null;
    this.closeFilePreview();
    this.analysisRun = null;
    this.analysisBusy = false;
    resetSizes();
    resetListings();
    this.nodeByPath = new Map();
    this.childIds = new Map();
    this.settledChildren = new Set();
    this.findings = [];
    this.rootId = null;
    this.currentNodePath = null;
    this.streamOnly = false;
    this.currentFiles = [];
    clearTimeout(this.publishTimer);
    this.publishTimer = undefined;
    this.entrySnapshot = undefined;
    this.entriesRevision++;
    this.selectedIds = new Set();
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
    this.skippedPaths = [];
    this.permissionsOpen = false;
    this.previewNotice = '';
    this.scanEpoch = 0;
    this.treeVersion += 1;
  }

  // ---- hub navigation ----

  goHome() {
    this.view = 'home';
  }

  goSub(tab: SubTab = 'smart') {
    this.subTab = tab;
    this.view = 'sub';
  }

  setSubTab(tab: SubTab) {
    this.subTab = tab;
  }

  // ---- explorer drill ----

  async drillInto(name: string) {
    const target = this.currentNode
      ? [...(this.childIds.get(this.currentNode.id) ?? [])].find(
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
    this.streamOnly = false;
    this.currentFiles = [];
    setScanFocus(path);
    this.watchCurrentDir();
    await this.loadChildren(path);
    if (this.currentNodePath === path) this.refreshCurrentFiles();
  }

  /**
   * Load (or refresh) the current folder's children through `scan_children`.
   * `force` bypasses the cached fast path so a `store://folders-changed`
   * event can resolve a pending folder.
   */
  async loadChildren(path: string, force = false) {
    if (this.currentNodePath !== path) return;
    const seq = ++this.childSeq;
    const folder = this.nodeByPath.get(path);
    const cached = folder ? (this.childIds.get(folder.id) ?? null) : null;
    if (!force && cached && this.settledChildren.has(path)) {
      this.rebuildCurrentEntries();
      return;
    }
    try {
      const reply = await scanChildren(path);
      if (seq !== this.childSeq || this.currentNodePath !== path) return; // navigated away meanwhile
      if (!reply.pending) this.rememberChildren(path, reply.children);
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

  private applyRevision(event: FsRevision) {
    if (event.epoch !== this.scanEpoch || event.revision <= this.revision || event.storeRevision < this.storeRevision) return;
    if (event.scope && (event.scope.epoch !== event.epoch || event.scope.root !== this.scopePath)) return;
    const verification = event.verification;
    if (!event.epoch && this.scanning) return;
    if (!event.epoch && verification &&
        (verification.ticket !== this.focusTicket || verification.path !== this.explorerPath)) {
      // The old focus cannot certify this view. Its watcher cursor and busy
      // flag are global, though, and must still pair with fs://stale.
      this.revision = event.revision;
      this.stale = event.stale;
      return;
    }
    if (verification && !event.epoch) {
      this.verifiedTicket = verification.complete ? verification.ticket : -1;
      this.explorerUnverified = true;
    }
    if (event.scope) this.observeScope(event.scope);
    this.storeRevision = event.storeRevision;
    this.observedRevision=Math.max(this.observedRevision,event.storeRevision);
    if (event.analysisStale) {
      this.analysisStale = true;
      this.findings = [];
      this.selectedIds = new Set();
      this.routineSuggestions = [];
    }
    const gap = event.revision !== this.revision + 1;
    if (event.changedDirs && (event.epoch ? !this.analysisStale : !verification)) {
      this.noteChanges(event.changedDirs);
      if (event.epoch && gap) this.changeGap = true;
    }
    this.revision = event.revision;
    this.stale = event.stale;
    if (!verification && !event.sizes.length && !event.listingChanged?.length && !event.rejected.length && !gap) return;
    resetListings();
    resetSizes();
    this.settledChildren.clear();
    for (const row of event.sizes) {
      if(!this.acceptVersion(row.path,event.storeRevision))continue;
      const node = this.nodeByPath.get(row.path);
      if (node) {
        if (row.size !== null) node.size = row.size;
        node.pending = row.size === null;
        node.quality = row.quality;
        node.status = row.quality === 'rejected' || event.rejected.includes(row.path) ? 'denied' : row.exact ? 'ok' : 'estimated';
      }
      if (row.size !== null && row.exact) seedSize(row.path, row.size);
    }
    this.sizeRevision++;
    this.drillRevision++;
    if (gap) {
      const epoch = this.scanEpoch;
      const revision = this.revision;
      void dirSizePeek(this.breadcrumbs.map(n => n.path)).then(rows => {
        if (epoch !== this.scanEpoch || revision !== this.revision) return;
        for (const row of rows) {
          const node = this.nodeByPath.get(row.path);
          if (node && !row.partial && this.acceptVersion(row.path,event.storeRevision)) node.size = row.size;
        }
        this.drillRevision++;
      }).catch(() => undefined);
    }
    if (this.currentNodePath && !this.streamOnly) {
      void this.loadChildren(this.currentNodePath, true);
      void this.refreshCurrentFiles();
    }
    if (this.explorerPath) void this.openExplorer(this.explorerPath, true);
  }

  private handleFoldersChanged(change: { path: string; resolved: string; epoch: number;revision:number }) {
    if (change.epoch !== undefined && this.scanEpoch !== change.epoch) return;
    if(!this.acceptVersion(change.path,change.revision))return;
    // The drill cursor may be parked on this folder waiting for the scan to
    // list it; reload its children so the pending affordance resolves.
    if (
      this.currentNodePath && !this.streamOnly &&
      (change.resolved === this.currentNodePath || change.path === this.currentNodePath)
    ) {
      void this.loadChildren(this.currentNodePath, true);
    }
    if (!this.explorerPath) {
      // The first open used the implicit home path; the Store resolved it.
      this.explorerPath = change.resolved || change.path;
      this.explorerRightPath = this.explorerPath;
      void this.openExplorer(this.explorerPath, true);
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
        void this.openExplorer(this.explorerPath, true);
      }, 60);
      return;
    }
    void this.openExplorer(this.explorerPath, true);
  }

  private handleSizeChanged(change: { path: string; size: number; epoch: number; exact: boolean; revision: number; quality?: Node['quality'] }) {
    if (change.revision < this.storeRevision) return;
    if (change.epoch !== undefined && this.scanEpoch !== change.epoch) return;
    if(!this.acceptVersion(change.path,change.revision))return;
    if (change.exact) seedSize(change.path, change.size);
    const node = this.nodeByPath.get(change.path);
    if (node && node.status !== 'denied' && node.status !== 'awaiting') {
      node.size = change.size;
      node.quality = change.quality;
      node.status = change.quality === 'rejected' ? 'denied' : change.exact ? 'ok' : 'estimated';
      node.pending = false;
      this.rebuildCurrentEntries();
    }
    if (!this.explorerPath) return;
    if (change.path === this.explorerPath) {
      this.explorerQuality=change.quality ?? (change.exact?'exact':'partial');
      this.explorerTotal = change.size;
      return;
    }
    const parent = change.path.replace(/\/[^/]+\/?$/, '') || '/';
    if (parent !== this.explorerPath) return;
    const idx=this.explorerIndex.get(change.path);
    if(idx===undefined)return;
    this.patchEntry(this.explorerRight[idx],change.size,change.quality ?? (change.exact?'exact':'partial'));
    this.sizeRevision++;
  }

  private patchEntry(entry:DirEntry,size:number,quality:DirEntry['quality']){
    this.includeRow(entry,-1);
    entry.size=size;
    entry.known=true;
    entry.quality=quality;
    entry.sizeVerified=quality==='exact';
    this.includeRow(entry,1);
    this.showSummary();
  }

  private includeRow(entry:DirEntry,sign:number){
    if(entry.special)return;
    const summary=this.explorerSummary;
    if(entry.quality==='rejected'){summary.rejected+=sign;return;}
    if(entry.quality==='estimated')summary.estimated+=sign;
    else if(entry.quality==='partial'||(entry.isDir&&!entry.sizeVerified&&entry.quality!=='exact'))summary.unknown+=sign;
    summary.bytes+=sign*entry.size;
  }

  private showSummary(){
    const s=this.explorerSummary;
    this.explorerQuality=s.unknown||s.rejected?'partial':s.estimated?'estimated':'exact';
    this.explorerTotal=s.bytes;
  }

  async moreExplorer(){
    if(this.paging||!this.explorerCursor)return;
    this.paging=true;
    const seq=this.explorerSeq,path=this.explorerPath,cursor=this.explorerCursor;
    try{
      const page=await listDirEntries(path,false,cursor);
      if(seq!==this.explorerSeq||path!==this.explorerPath||cursor!==this.explorerCursor)return;
      for(const entry of page.entries){
        this.explorerIndex.set(entry.path,this.explorerRight.length);
        this.explorerRight.push(entry);
      }
      this.explorerCursor=page.cursor??null;
      this.fillExplorerSizes(path,page.entries,()=>{});
    }catch{
      if(seq===this.explorerSeq)void this.openExplorer(path,true);
    }finally{this.paging=false;}
  }

  private handleFoldersFailed(event: { path: string; error: string; epoch?:number; revision?:number; quality?:DirEntry['quality'] }) {
    if(event.epoch!==undefined && event.epoch!==this.scanEpoch)return;
    if(event.revision!==undefined && !this.acceptVersion(event.path,event.revision))return;
    if (event.quality === 'rejected') {
      const node = this.nodeByPath.get(event.path);
      if (node) {
        node.quality = 'rejected';
        node.status = 'denied';
        node.pending = false;
        this.rebuildCurrentEntries();
      }
      const index = this.explorerIndex.get(event.path);
      if (index !== undefined) this.patchEntry(this.explorerRight[index], 0, 'rejected');
      if (event.path === this.explorerPath) {
        this.explorerQuality = 'rejected';
        this.explorerTotal = null;
      }
      this.sizeRevision++;
    }
    if (event.path !== this.explorerPath) return;
    this.explorerSeq++;
    this.explorerSelected = null;
    this.closeFilePreview();
    this.explorerRightLoading = false;
    if (event.quality !== 'rejected') this.explorerReadError = tr(event.error);
    this.toastError(tr(event.error));
  }

  private handleBatch(batch: BatchUpdate) {
    // Late batch from a cancelled/replaced scan: the new tree must not see it.
    if (batch.epoch !== this.scanEpoch || this.scanPhase === 'stopped' || this.scanPhase === 'failed') return;

    let visiblePaths: Set<string> | undefined;
    for (const incoming of batch.discovered) {
      // The pump only forwards directory entries; keep the guard anyway.
      if (!incoming.isDir) continue;
      const first = !this.rootId;
      if (first && incoming.parentId === null) {
        // The scan root is the drill cursor's initial folder. Cache it and
        // confirm its listing (children are read on demand from now on).
        this.rootId = incoming.id;
        this.currentNodePath = incoming.path;
        this.streamOnly = true;
        this.cacheNode({
          id: incoming.id,
          path: incoming.path,
          isDir: true,
          size: incoming.size,
          quality: incoming.quality,
          deletable: incoming.deletable,
          pending: incoming.pending,
          status: incoming.status
        });
        this.settledChildren.add(incoming.path);
        // The streaming fallback displays only directories. Reading the
        // root again here would drain every file page even on the homepage.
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
        cached.quality = incoming.quality;
        cached.pending = incoming.pending;
        cached.status = incoming.status;
        this.touch(cached);
      } else if (this.currentNode && incoming.parentId === this.currentNode.id) {
        this.cacheNode({
          id: incoming.id,
          path: incoming.path,
          isDir: incoming.isDir,
          size: incoming.size,
          quality: incoming.quality,
          deletable: incoming.deletable,
          pending: incoming.pending,
          status: incoming.status
        });
      }
      if (this.currentNode && incoming.parentId === this.currentNode.id) {
        visiblePaths ??= this.childIds.get(this.currentNode.id) ?? new Set();
        visiblePaths.add(incoming.path);
      }
      // The folder itself being discovered confirms its listing (its
      // children arrive in the same batch).
      if (incoming.path === this.currentNodePath) {
        this.settledChildren.add(incoming.path);
        this.drillRevision += 1;
      }
    }

    if (visiblePaths && this.currentNode) this.childIds.set(this.currentNode.id, visiblePaths);
    // The provisional root admits only its own children, all pinned.
    if (batch.discovered.length && !this.streamOnly) this.evictCache();
    let sizedCached = false;
    for (const sized of batch.sized) {
      // SizedInfo.path lets the pump update a node by path; a missing path
      // (pre-#182 backend, or a directory the pump no longer knows) cannot be
      // resolved without an id index and is skipped.
      if (!sized.path) continue;
      const node = this.nodeByPath.get(sized.path);
      if (node) {
        sizedCached = true;
        // `null` size marks a status-only update; keep the last known size.
        if (sized.size !== null) node.size = sized.size;
        node.pending = sized.pending;
        node.status = sized.status;
        node.quality = sized.quality;
      }
    }

    if (batch.permissions.length) {
      const known = new Set(this.permissionRequests.map((req) => req.id));
      // The scan batch can arrive after a same-epoch permission refresh.
      const denied = this.liveScope && new Set(this.liveScope.rejected);
      const truncated = this.liveScope?.rejectedTruncated === true;
      this.permissionRequests = [
        ...this.permissionRequests,
        ...batch.permissions.filter(req => !known.has(req.id) && (!denied || truncated || denied.has(req.path)))
      ];
    }

    if (batch.progress && this.scanPhase !== 'cancelling' && (this.scanning || this.restricted)) this.setProgress(batch.progress);
    // Progress and permission updates must not invalidate every directory
    // row. A generation can deliver many of these between tree changes.
    if (batch.discovered.length || sizedCached) this.rebuildCurrentEntries();
  }

  private setProgress(progress: ProgressInfo) {
    this.hasProgress = true;
    this.progress = progress;
    this.scannedFiles = progress.files;
    this.scannedDirs = progress.dirs;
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
    if (node.status !== 'ok') return undefined;
    return node.size;
  }

  /** A settled zero is a known value. */
  private knownSize(path: string): number | undefined {
    const tree = this.treeSize(path);
    const cached = this.dirSize(path);
    if (tree !== undefined) return tree;
    if (cached !== null) return cached;
    return undefined;
  }

  private focusExplorer(path: string, recursive = false) {
    // A live update must never trigger another verification of itself.
    this.explorerUnverified = !this.scanEpoch && !this.scanning && !this.browserMode;
    const ticket = ++this.focusTicket;
    void watchFs(path, recursive, this.explorerUnverified ? ticket : undefined).catch(() => undefined);
  }

  /** Open a directory without requiring a scan (home when no path is given). */
  async openExplorer(path?: string, live = false, force=false) {
    const startPath = path ?? this.currentNode?.path ?? '';
    if (this.pendingRetryTimer && (startPath !== this.pendingRetryPath || live)) {
      clearTimeout(this.pendingRetryTimer);
      this.pendingRetryTimer = null;
    }
    if (!live || startPath !== this.pendingRetryPath) {
      this.pendingRetries = 0;
      this.pendingRetryPath = startPath;
    }
    const seq = ++this.explorerSeq;
    this.previewSeq++;
    if (startPath && (!live || force)) this.focusExplorer(startPath);
    if (live && (this.explorerAi.loading || this.explorerQuality === 'rejected')) {
      this.explorerAi = { loading: false, error: '', summary: '', items: {} };
    }
    this.explorerReadError = '';
    if (!live) {
      this.previewNotice = '';
      this.explorerQuality = undefined;
      this.explorerCursor = null;
      this.explorerIndex.clear();
      this.explorerSelected = null;
      this.explorerPreview = null;
      this.explorerAi = { loading: false, error: '', summary: '', items: {} };
      this.explorerRightLoading = true;
      this.explorerRight = [];
    }
    // The Store fetch may finish before the pending listing response returns;
    // publish the provisional path so the change listener can match it.
    this.explorerPath = startPath;
    this.explorerRightPath = startPath;
    let resolved = startPath;
    let entries: DirEntry[] = [];
    let pending = false;
    let selected: DirEntry | null | undefined;
    let rejected = false;
    let summary:import('./ipc').PageSummary|undefined;
    let cursor:import('./ipc').PageCursor|null=null;
    try {
      const listing = await listingFor(startPath, force, this.explorerSelected?.path);
      selected = listing.selected;
      rejected = !!listing.rejected;
      summary=listing.summary;cursor=listing.cursor??null;
      resolved = listing.path || startPath;
      entries = listing.entries;
      pending = listing.pending;
      // Re-open the saved depth against the *new* snapshot. Live refreshes
      // and deletions can change page boundaries while the user is away.
      const wanted = this.explorerPositions.get(resolved)?.visible ?? 0;
      while (cursor && !pending && !rejected && entries.length < wanted) {
        if (seq !== this.explorerSeq) return;
        const next = await listDirEntries(resolved, false, cursor).catch(() => null);
        if (!next?.entries.length) break;
        entries = entries.concat(next.entries);
        cursor = next.cursor ?? null;
      }
    } catch (error) {
      if (seq !== this.explorerSeq) return;
      this.explorerRightLoading = false;
      this.explorerTotal = null;
      if (this.explorerQuality !== 'rejected') this.explorerQuality = 'partial';
      this.explorerSelected = null;
      this.closeFilePreview();
      const message = error instanceof Error ? error.message : String(error);
      this.explorerReadError = tr(message);
      this.toastError(tr(message));
      return;
    }
    if (seq !== this.explorerSeq) return;
    // Apply scan-tree totals before the first paint. This is the common case:
    // the folder is already in the scanned tree, so the numbers are instant and
    // no recursive walk is needed.
    for (const entry of entries) {
      if (!entry.isDir) continue;
      const size = this.knownSize(entry.path);
      if (size !== undefined && entry.known===false && entry.quality!=='rejected') {
        entry.size = size;
        // Mirror the scan value into the shared cache so a later navigation
        // does not depend on the scan node still being present.
        seedSize(entry.path, size);
      }
    }
    if (!startPath && resolved) this.focusExplorer(resolved);
    if (!pending && this.verifiedTicket === this.focusTicket) this.explorerUnverified = false;
    this.explorerPath = resolved;
    this.explorerRightPath = resolved;
    this.explorerRight = entries;
    this.explorerCursor=cursor;
    const prior = this.explorerSelected;
    if (prior && (!pending || rejected)) {
      const row = entries.find(e => e.path === prior.path) ?? selected;
      if (!rejected && row && !row.isDir && row.path === prior.path &&
          prior.inode && prior.inode === row.inode) {
        this.explorerSelected = row;
        if (this.explorerPreview) {
          const changed = prior.modifiedMs !== row.modifiedMs || prior.size !== row.size;
          void this.openFilePreview(row);
          if (changed) this.previewNotice = t('batch.reread');
        }
      } else {
        if (this.explorerPreview) this.previewNotice = row ? t('batch.changed') : t('batch.gone');
        if (this.findingForPath(prior.path) && !this.changeAffects(prior.path)) {
          this.selectedIds = new Set();
          this.analysisStale = true;
        }
        this.explorerSelected = null;
        this.closeFilePreview();
      }
    }
    this.explorerCount=summary?.count??entries.length;
    this.explorerIndex=new Map(entries.map((e,i)=>[e.path,i]));
    this.explorerSummary=summary??{count:entries.length,bytes:0,unknown:0,estimated:0,rejected:0};
    if(!summary)for(const entry of entries)this.includeRow(entry,1);
    // The scan owns its subtree. Its terminal event reopens the listing
    // after the writer releases it, without polling the busy index.
    this.explorerRightLoading = pending;
    const scanOwnsPath = this.scanning && this.scopePath && pathIsWithin(resolved, this.scopePath);
    if (pending && !scanOwnsPath) {
      // The fetch may finish before the listener is registered (for example
      // when the last tab is restored during startup). Keep retrying with
      // bounded exponential backoff; pending listings stay read-only until
      // the index reports a fresh snapshot.
      this.pendingRetryPath = resolved;
      if (this.pendingRetryTimer) clearTimeout(this.pendingRetryTimer);
      const delay = Math.min(300 * 2 ** Math.min(this.pendingRetries, 4), 4800);
      this.pendingRetries += 1;
      this.pendingRetryTimer = setTimeout(() => {
        this.pendingRetryTimer = null;
        if (seq !== this.explorerSeq || this.explorerPath !== resolved || !this.explorerRightLoading) return;
        void this.openExplorer(resolved, true);
      }, delay);
    } else {
      this.pendingRetries = 0;
      this.pendingRetryPath = '';
      if (this.pendingRetryTimer) {
        clearTimeout(this.pendingRetryTimer);
        this.pendingRetryTimer = null;
      }
    }

    this.showSummary();
    if (rejected) {
      this.explorerQuality = 'rejected';
      this.explorerTotal = null;
    }
    if(pending){this.explorerQuality='partial';this.explorerTotal=this.knownSize(resolved)??null;}
    this.fillExplorerSizes(resolved, entries, () => {
      if (this.explorerRightPath === resolved) this.explorerRight = [...this.explorerRight];
    });

  }

  /** Scan the selected directory itself for its recursive total. */
  private async loadExplorerTotal(path: string) {
    const seq = this.explorerSeq;
    try {
      const sizes = await cachedSizes([path]);
      if (seq === this.explorerSeq && this.explorerPath === path) {
        const size = sizes.get(path);
        if (size !== undefined && this.explorerTotal === null && this.explorerQuality !== 'rejected') {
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

  /** Explicit refresh reconciles the current directory and its ancestors. */
  async refreshExplorer(force = false) {
    if (!this.explorerPath) return;
    const path=this.explorerPath;
    if (force) invalidateSizeScope(path);
    if (!force && !this.scanEpoch && !this.explorerRightLoading) this.focusExplorer(path);
    await this.openExplorer(path, true, force);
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
    this.previewNotice = '';
    const request = ++this.previewSeq;
    const epoch = this.scanEpoch;
    const current = () => request === this.previewSeq && epoch === this.scanEpoch &&
      this.explorerSelected?.path === entry.path && this.explorerSelected.inode === entry.inode;
    this.explorerSelected = entry;
    this.explorerPreview = { loading: true, error: '', data: null };
    try {
      const data = await filePreview(entry.path);
      if (!current()) return;
      this.explorerPreview = { loading: false, error: '', data };
    } catch (error) {
      if (!current()) return;
      this.explorerPreview = { loading: false, error: tr(String(error)), data: null };
    }
  }

  closeFilePreview() {
    this.previewSeq++;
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
    if (!path || this.explorerQuality === 'rejected' || this.explorerReading || this.explorerReadError) return;
    const seq = this.explorerSeq;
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
      if (seq !== this.explorerSeq) return;
      const items: Record<string, { verdict: string; purpose: string }> = {};
      for (const item of result.items) items[item.name] = item;
      this.explorerAi = { loading: false, error: '', summary: result.summary, items };
    } catch (error) {
      if (seq !== this.explorerSeq) return;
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
    const seq = this.explorerSeq;
    const dirs = entries
      .filter((entry) => entry.isDir && !entry.sizeVerified && entry.quality!=='rejected' && entry.quality!=='estimated')
      .map((entry) => entry.path);
    if (dirs.length === 0 || (!this.scanEpoch && !this.browserMode)) {
      this.explorerSizesSettled = true;
      return;
    }
    this.explorerSizesSettled = false;
    // The list is already on screen. Ask for all missing child totals in one
    // batch so the backend can run them in parallel instead of issuing one
    // IPC round-trip per row.
    const versions = new Map(dirs.map(dir => [dir, this.seenPaths.get(dir)]));
    void cachedSizes(dirs)
      .then((sizes) => {
        if (seq !== this.explorerSeq || this.explorerRightPath !== path) return;
        for (const dir of dirs) {
          const size = sizes.get(dir);
          if (size === undefined) continue;
          const index=this.explorerIndex.get(dir);
          if (index === undefined || this.seenPaths.get(dir) !== versions.get(dir)) continue;
          this.patchEntry(this.explorerRight[index],size,'exact');
        }
        this.sizeRevision++;
      })
      .catch(() => undefined)
      .finally(() => {
        if (seq === this.explorerSeq) this.explorerSizesSettled = true;
      });
  }

  private async refreshCurrentFiles() {
    const node = this.currentNode;
    if (!node) return;
    const seq = ++this.filesSeq;
    let entries: WireNode[];
    try {
      entries = await listDirFiles(node.path);
    } catch {
      return;
    }
    // A navigation may have happened before the reply landed.
    if (seq !== this.filesSeq || this.currentNodePath !== node.path) return;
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
    this.permissionError = '';
    const epoch = this.scanEpoch;
    let picked: string | null;
    try {
      picked = await pickDirectory(req.path);
    } catch (error) {
      this.permissionError = tr(String(error));
      this.toastError(this.permissionError);
      return;
    }
    // Panel cancelled: stay parked.
    if (!picked || epoch !== this.scanEpoch) return;

    if (!pathIsWithin(req.path, picked)) {
      this.permissionError = t('permission.mismatch') + ' · ' + req.path;
      this.toastError(this.permissionError);
      return;
    }

    // One decision carrying the selected folder; the engine re-walks every
    // parked directory the grant covers. Cards under it disappear locally.
    try {
      await resolvePermission(req.id, true, picked, epoch);
      if (epoch !== this.scanEpoch) return;
    } catch (error) {
      this.permissionError = tr(String(error));
      this.toastError(this.permissionError);
      return;
    }
    if (this.scanPhase === 'completed') {
      this.analysisStale = true;
      this.selectedIds = new Set();
    }
    const covered = this.permissionRequests.filter((other) =>
      pathIsWithin(other.path, picked));
    for (const other of covered) {
      this.removePermissionRequest(other.id);
    }
  }

  /** Explicitly mark the unresolved directory denied. */
  async skipPermission(req: PermissionRequest) {
    const epoch = this.scanEpoch;
    try {
      await resolvePermission(req.id, false, undefined, epoch);
      if (epoch !== this.scanEpoch) return;
    } catch (error) {
      this.permissionError = tr(String(error));
      this.toastError(this.permissionError);
      return;
    }
    this.skippedPaths.push(req.path);
    this.removePermissionRequest(req.id);
  }

  /** Deny every grantable (TCC) directory in one action. Read-only system
   *  entries are not actionable and stay listed. */
  async skipAllPermissions() {
    const epoch = this.scanEpoch;
    const targets = this.permissionRequests.filter((req) => req.tcc);
    for (const req of targets) {
      try {
        await resolvePermission(req.id, false, undefined, epoch);
        if (epoch !== this.scanEpoch) return;
        this.skippedPaths.push(req.path);
        this.removePermissionRequest(req.id);
      } catch (error) {
        this.permissionError = tr(String(error));
        this.toastError(this.permissionError);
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
    if (event.epoch !== this.scanEpoch || !this.scanning) return;
    this.scanEndedAt ??= performance.now();
    // A real completion can race the request to stop. Publish its final
    // counts, but keep the frozen readout on cancellation.
    if (event.progress && !(event.cancelled && this.scanPhase === 'cancelling')) {
      this.setProgress(event.progress);
    }
    // Do not reuse an in-flight pre-commit listing when the writer releases
    // the subtree. The explorer sequence check drops the older response.
    if (this.explorerPath) resetListings();
    if (event.failed || event.cancelled) {
      this.scanPhase = event.failed ? 'failed' : 'stopped';
      this.permissionRequests = [];
      if (this.explorerPath && this.explorerRightLoading) void this.openExplorer(this.explorerPath, true);
      if (event.failed) {
        this.stale = true;
        this.scanError = event.snapshotError ?? t('home.scan.failed');
        this.toastError(this.scanError);
      }
      return;
    }
    this.scanPhase = 'completed';
    // The committed explorer reads its own ranked page. Retire the
    // provisional drill index and refetch it only on an explicit drill.
    if (this.streamOnly) this.settledChildren.clear();
    else if (this.currentNodePath) void this.loadChildren(this.currentNodePath, true);
    if (this.explorerPath) void this.openExplorer(this.explorerPath, true);
    await this.runAnalysis();
  }

  /**
   * A post-completion authorization finished its refresh walk. Sized batches
   * already patched the records. Suggestions require an explicit full rescan.
   */
  private async handleRefreshed(event: RefreshedEvent) {
    if (event.epoch !== this.scanEpoch || this.scanPhase !== 'completed') return;
    this.analysisStale = true;
    this.selectedIds = new Set();
    this.rebuildCurrentEntries();
    if (this.explorerPath) void this.openExplorer(this.explorerPath, true);
  }

  /** Scheduled analysis finished: show the smart list and wait for confirmation. */
  private async handleScheduledReady(event: { pending: number; ruleMatches: number }) {
    this.goSub('smart');
    this.scheduledPending = event;
    await this.runAnalysis();
    if (this.scheduledAutoExecute) {
      // The scheduled pass may have deleted items while we were not looking.
      resetListings();
      await clearSizeCache();
    }
  }

  dismissScheduledPending() {
    this.scheduledPending = null;
  }

  /** Ask the backend to analyse the finished scan and adopt the conclusions. */
  /** One analysis at a time: many flows (scan done, schedule, cleanup) ask. */
  private analysisRun: Promise<void> | null = null;
  /** True while `runAnalysis` may replace `findings` and `selectedIds`. */
  private analysisBusy = $state(false);

  /**
   * Adopt the backend's latest analysis without starting a scan. Home totals
   * and the smart list both read `findings`, so any flow that finishes a
   * scan can call this and every view updates.
   */
  async runAnalysis() {
    if (this.cleaning || this.analysisStale || this.scanPhase !== 'completed') return;
    if (this.analysisRun) return this.analysisRun;
    const generation = this.generation;
    if (this.analysisPhase !== 'ready') this.analysisPhase = 'analyzing';
    this.analysisBusy = true;
    this.analysisRun = (async () => {
      try {
        const summary = await analyzeCurrent();
        if (generation !== this.generation || this.analysisStale) return;
        if (summary.changedDirs) this.noteChanges(summary.changedDirs);
        this.findings = summary.findings;
        this.analysisPhase = 'ready';
        this.selectedIds = new Set(this.canClean && this.cleanupMethod === 'trash'
          ? this.safeItems.map(item => item.id) : []);
        this.environment = null;
        void this.loadEnvironment();
        const suggestions = await routineSuggestions();
        if (generation !== this.generation || this.analysisStale) return;
        this.routineSuggestions = suggestions;
      } catch (error) {
        if (generation !== this.generation || this.analysisStale) return;
        if (this.analysisPhase !== 'ready') {
          this.analysisPhase = String(error) === 'err.noScanYet' ? 'pending' : 'error';
        }
        // A released scan tree can legitimately leave no analysis available.
        if (String(error) !== 'err.noScanYet') {
          this.scanError = tr(String(error));
          this.toastError(t('toast.analyzeFailed', [this.scanError]));
        }
      } finally {
        if (generation === this.generation) {
          this.analysisRun = null;
          this.analysisBusy = false;
        }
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
    draft: AiProfileDraft,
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

  async clean(review: Review, permanent: boolean) {
    if (this.quickView || !review || (review.purpose !== 'formal' && review.purpose !== 'manual') || !this.matches(review) || (permanent && review.setting !== 'delete') ||
        (!permanent && review.items.some(item => !recyclable(item)))) return;
    const targets = review.items;
    const method = permanent ? 'delete' : 'trash';
    this.cleaning = true;
    this.runningPermanent = permanent;
    this.scheduledPending = null;
    this.cleanupCancelled = false;
    let results: DeleteResultItem[];
    // Keep the original plan for the receipt. The backend compares the
    // submitted revision under the scan gate and refuses a racing change.
    const submitted = review.purpose === 'manual' && review.epoch === 0
      ? { ...review, revision: Math.max(this.revision, this.idleSnapshotRevision) }
      : review;
    try {
      const response = await cleanPaths(submitted, permanent);
      results = response.results;
      if (response.method !== method || !receiptMatches(targets, results)) throw 'err.cleanupInterrupted';
    } catch (error) {
      this.receipt = { review, method, results: [], bytes: 0, unknown: tr(String(error)) || t('err.cleanupInterrupted') };
      this.uncertainEpoch = review.epoch;
      if (review.epoch === this.scanEpoch) {
        this.analysisStale = true;
        this.selectedIds = new Set();
      }
      this.cleaning = false;
      this.cleanupCancelled = false;
      return;
    }

    const byPath = new Map(targets.map(item => [item.path, item]));
    const removed = new Set<string>();
    const cancelledPaths = new Set<string>();
    let bytes = 0;
    for (const result of results) {
      if (result.ok) {
        const target = byPath.get(result.path);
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
      }
    }
    this.receipt = { review, method, results, bytes };
    this.cleaning = false;
    this.cleanupCancelled = false;
    void this.loadHistory();
    void this.loadRoutines();
    if (removed.size) void this.refreshVolumes();
    if (review.epoch !== this.scanEpoch) return;
    if (results.some(row => row.error === 'err.fingerprintChanged' || row.error === 'err.scanNotReady')) {
      this.analysisStale = true;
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
    this.findings = this.findings.filter(f => !removed.has(f.path) && !removedDirs.some(dir => f.path.startsWith(dir)));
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
    const keepCancelled = this.canClean || review.purpose === 'manual';
    this.selectedIds = new Set(keepCancelled ? targets.filter(item => cancelledPaths.has(item.path))
      .map(item => item.id) : []);
  }

  /** Stop the running interactive cleanup after its current item. */
  async cancelCurrentCleanup() {
    if (!this.cleaning || this.runningPermanent || this.cleanupCancelled) return;
    this.cleanupCancelled = true;
    try {
      if (!await cancelCleanup()) this.cleanupCancelled = false;
    } catch {
      this.cleanupCancelled = false;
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
      if (list) for (const child of removedChildren) list.delete(child);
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
    if (!this.canQueue || !this.queueable(node.path)) return;
    if (!node.deletable) {
      this.toastError(t('toast.noDeletePermission', [nameOf(node.path)]));
      return;
    }
    const existing = this.findingsById.get(node.id);
    if (existing && existing.safety !== 'keep') {
      const next = new Set(this.selectedIds);
      next.add(existing.id);
      this.selectedIds = next;
      this.toast(t('toast.addedToQueue', [nameOf(node.path)]));
      return;
    }
    const generation = this.generation;
    try {
      const finding = await markPath(node.path, node.size || undefined);
      if (generation !== this.generation || !this.canQueue || !this.queueable(finding.path)) return;
      const current = this.findings.find(f => f.path === finding.path || f.id === finding.id);
      if (current && current.safety !== 'keep') return;
      // Append the finding first; rows derive their marked state from it, so
      // the keyed row flips regardless of snapshot/rebuild timing. A manual
      // choice replaces an earlier auto `keep` verdict at the same path.
      this.findings = [...this.findings.filter(f => f.path !== finding.path && f.id !== finding.id), finding];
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
    return this.findingsByPath.get(path);
  }

  /** One-click add/remove from the Explorer (works for files and folders). */
  async toggleExplorerCandidate(entry: DirEntry) {
    if (!this.canQueue || !this.queueable(entry.path) || entry.quality === 'rejected') return;
    const existing = this.findingForPath(entry.path);
    // A changed path can still be queued manually; cleanup stays blocked by
    // review/clean_paths until a rescan. Only an auto `keep` verdict must not
    // swallow the explicit manual add — mark_path replaces it with Review.
    if (existing && existing.safety !== 'keep') {
      this.toggleSelected(existing.id);
      return;
    }
    const generation = this.generation;
    try {
      const finding = await markPath(entry.path, entry.size || undefined);
      if (generation !== this.generation || !this.canQueue || !this.queueable(finding.path)) return;
      const current = this.findings.find(f => f.path === finding.path || f.id === finding.id);
      if (current && current.safety !== 'keep') return;
      this.findings = [...this.findings.filter(f => f.path !== finding.path && f.id !== finding.id), finding];
      const next = new Set(this.selectedIds);
      next.add(finding.id);
      this.selectedIds = next;
      this.toast(t('toast.addedToQueue', [entry.name]));
    } catch (error) {
      this.toastError(t('toast.cannotAdd', [entry.name, String(error)]));
    }
  }

  toggleSelected(id: string) {
    if (!this.canQueue) return;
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

  /** Refresh free space after cleanup and when returning home. */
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
      const method = status.cleanupMethod === 'delete' ? 'delete' : 'trash';
      if (method !== this.cleanupMethod) this.selectedIds = new Set();
      this.cleanupMethod = method;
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

  async saveCleanupMethod(requested: 'trash' | 'delete') {
    try {
      const status = await setCleanupMethod(requested);
      const method = status.cleanupMethod === 'delete' ? 'delete' : 'trash';
      if (method !== this.cleanupMethod) this.selectedIds = new Set();
      this.cleanupMethod = method;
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
  return p === a || p.startsWith(a === '/' ? '/' : `${a}/`);
}

function changeKey(path: string) {
  return stripTrailingSlash(path.replaceAll('\\', '/'));
}

function changeIndex(paths: string[]) {
  const dirs = new Set(paths.map(changeKey));
  const parents = new Set<string>();
  for (const dir of dirs) {
    for (let p = parentPathOf(dir); p && !parents.has(p); p = parentPathOf(p)) parents.add(p);
  }
  return { dirs, parents };
}

export const store = new AppStore();
