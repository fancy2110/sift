import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { isTauri } from './runtime';
import type {
  SizeQuality,
  AiConfig,
  AiWireApi,
  AiRoutineDraft,
  AnalysisSummary,
  MonitorStatus,
  Node,
  Routine,
  RoutineSuggestion,
  StoreWarning,
  VolumeInfo,
  EnvironmentSummary,
  AppUninstallPlan,
  UninstallManifest,
  RestoreReport,
  PmActionPlan,
  PmRunReport,
  WireNode
} from './types';

// ---- transport selection ----------------------------------------------------
//
// Every command goes through `call`, every streamed event through `subscribe`.
// Inside the Tauri webview they use the native bridge; in a plain browser
// (e.g. opening the Vite URL during `pnpm dev`) they fall back to an
// in-process mock backend sharing the exact same command/event shapes, so the
// whole UI stays exercisable without a native build.
//
// The mock is dev-only simulation (~900 lines). It is imported lazily so the
// production initial chunk — which never routes here, because
// `__TAURI_INTERNALS__` is always present in the webview — does not pay its
// parse/compile cost during cold start.

let mockBusPromise: Promise<import('./mock/events').EventBus> | null = null;
let mockBackendPromise: Promise<import('./mock/backend').MockBackend> | null = null;

function ensureBus(): Promise<import('./mock/events').EventBus> {
  mockBusPromise ??= import('./mock/events').then(({ createEventBus }) => createEventBus());
  return mockBusPromise;
}

function ensureMock(): Promise<import('./mock/backend').MockBackend> {
  mockBackendPromise ??= ensureBus().then((bus) =>
    import('./mock/backend').then(({ createMockBackend }) => createMockBackend(bus)),
  );
  return mockBackendPromise;
}

function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (isTauri()) return invoke<T>(command, args);
  return ensureMock().then((mock) => mock.invoke<T>(command, args));
}

async function subscribe<T>(event: string, cb: (payload: T) => void): Promise<UnlistenFn> {
  if (isTauri()) {
    return listen<T>(event, (e) => cb(e.payload));
  }
  const bus = await ensureBus();
  return bus.listen<T>(event, cb) as unknown as UnlistenFn;
}

// ---- commands: environment -------------------------------------------------

export function environmentSummary(): Promise<EnvironmentSummary> {
  return call<EnvironmentSummary>('environment_summary');
}

export function refreshEnvironment(): Promise<EnvironmentSummary> {
  return call<EnvironmentSummary>('refresh_environment');
}

export function planAppUninstall(appKey: string): Promise<AppUninstallPlan> {
  return call<AppUninstallPlan>('plan_app_uninstall', { appKey });
}

export function executeAppUninstall(
  appKey: string,
  paths: string[]
): Promise<UninstallManifest> {
  return call<UninstallManifest>('execute_app_uninstall', { appKey, paths });
}

export function restoreAppUninstall(manifestId: string): Promise<RestoreReport> {
  return call<RestoreReport>('restore_app_uninstall', { manifestId });
}

export function planPmAction(pmId: string, action: string): Promise<PmActionPlan | null> {
  return call<PmActionPlan | null>('plan_pm_action', { pmId, action });
}

export function runPmAction(pmId: string, action: string): Promise<PmRunReport> {
  return call<PmRunReport>('run_pm_action', { pmId, action });
}

// ---- commands: volumes & scanning ------------------------------------------

export function listVolumes(): Promise<VolumeInfo[]> {
  return call<VolumeInfo[]>('list_volumes');
}

/** The user's home directory, or null when the platform cannot tell. */
export function homeDir(): Promise<string | null> {
  return call<string | null>('home_dir');
}

/** Quick views have their own epoch space, no subscriptions and no Store writes.
 * Missing coverage is always nullable. No per-path cleanup payload crosses IPC. */
export interface Measurement {
  purpose: 'preview';
  epoch: number;
  revision: number;
  root: string;
  measuredAt: number;
  bytes: number | null;
  files: number | null;
  matches: number | null;
  denied: number;
  awaiting: number;
  skipped: number;
}

export const quickLocations = () => call<string[]>('quick_locations');
// Preserve activation order across a rapid close/reopen, even if the first
// activation is still waiting on the native start gate.
let activating: Promise<unknown> = Promise.resolve();
export function beginQuickView(formalEpoch: number) {
  const next = activating.then(() => call<number>('begin_quick_view', { formalEpoch }));
  activating = next.catch(() => undefined);
  return next;
}
export const closeQuickView = (epoch: number) => call<void>('close_quick_view', { epoch });
export const measureFolder = (epoch: number, revision: number, root: string) =>
  call<Measurement>('measure_folder', { epoch, revision, root });

export function startScan(root: string, focus: string): Promise<number> {
  // Returns the scan epoch (P0-7); the mock transport reports the same shape.
  return call<number>('start_scan', { root, focus });
}

export function cancelScan(epoch: number): Promise<void> {
  return call('cancel_scan', { epoch });
}

export function setScanFocus(focus: string): Promise<void> {
  return call('set_scan_focus', { focus });
}

export function scanRunning(): Promise<number | null> {
  // Current scan epoch, or null when idle (P0-7).
  return call<number | null>('scan_running');
}

/**
 * Live snapshot of a folder's immediate entries. The front end keeps only
 * directories from the scan; file entries are fetched on demand when the
 * explorer opens a folder.
 */
export interface DirEntry {
  inode?: string | null;
  known?:boolean;
  quality?: SizeQuality;
  name: string;
  path: string;
  isDir: boolean;
  /** File size for files; 0 for folders until totals load. */
  size: number;
  /** Last modification time (Unix ms) when readable. */
  modifiedMs?: number | null;
  /** Directory total is recursively verified, not a derived partial sum. */
  sizeVerified?: boolean;
  /** Embedded independent volume; excluded from parent totals. */
  special?: boolean;
}

export interface DirSize {
  quality?: SizeQuality;
  path: string;
  size: number;
  partial: boolean;
  /** Recursive Store measurement; false for derived/scan values. */
  verified?: boolean;
}

export interface FileEntry {
  quality?: SizeQuality;
  /** Path relative to the listed directory. */
  relative: string;
  name: string;
  path: string;
  size: number;
}

/** All files below a directory, capped by the backend. */
export function listFilesUnder(path: string, limit?: number): Promise<FileEntry[]> {
  return call<FileEntry[]>('list_files_under', { path, limit: limit ?? null });
}

export interface DirVerdict {
  name: string;
  /** safe | caution | keep */
  verdict: string;
  purpose: string;
}

export interface DirVerdicts {
  /** One sentence describing the directory's purpose. */
  summary: string;
  items: DirVerdict[];
}

/** Ask the model to classify every child (names only, never contents). */
export function aiExplainDir(
  path: string,
  names: string[],
  ages: (number | null)[],
  language?: string
): Promise<DirVerdicts> {
  return call<DirVerdicts>('ai_explain_dir', {
    path,
    names,
    ages,
    language: language ?? null
  });
}

export function setProtectedPaths(paths: string[]): Promise<MonitorStatus> {
  return call<MonitorStatus>('set_protected_paths', { paths });
}

/** One directory listing plus the resolved absolute path. */
export type PageCursor={snapshot:number;revision:number;offset:number};
export type PageSummary={count:number;bytes:number;unknown:number;estimated:number;rejected:number};
export interface DirListing {
  selected?: DirEntry | null;
  rejected?: boolean;
  cursor?:PageCursor|null;
  summary?:PageSummary;
  path: string;
  entries: DirEntry[];
  /** Store has no fresh listing yet; the fetch queue is filling it. */
  pending?: boolean;
}

/** List one directory (works without any scan). */
export function listDirEntries(path: string, force = false,cursor?:PageCursor, selectedPath?:string): Promise<DirListing> {
  return call<DirListing>('list_dir_entries', { path, force, cursor, selectedPath });
}

export interface FolderChange {
  epoch: number;
  revision: number;
  path: string;
  resolved: string;
}

export function onFoldersChanged(cb: (change: FolderChange) => void): Promise<UnlistenFn> {
  return subscribe<FolderChange>('store://folders-changed', cb);
}

export interface SizeChange {
  quality?: SizeQuality;
  epoch: number;
  revision: number;
  path: string;
  size: number;
  exact: boolean;
}

export function onSizesChanged(cb: (change: SizeChange) => void): Promise<UnlistenFn> {
  return subscribe<SizeChange>('store://sizes-changed', cb);
}

export function onFoldersFailed(
  cb: (event: { path: string; error: string; epoch?:number; revision?:number; quality?:SizeQuality }) => void
): Promise<UnlistenFn> {
  return subscribe<{ path: string; error: string; epoch?:number; revision?:number; quality?:SizeQuality }>('store://folders-failed', cb);
}

export function clearDirListings(): Promise<void> {
  return call<void>('folders_clear', {});
}

/** Recursive totals for a batch of directories. */
export interface FilePreview {
  kind: 'text' | 'image' | 'unsupported';
  name: string;
  path: string;
  size: number;
  modifiedMs: number | null;
  text: string | null;
  dataUrl: string | null;
  truncated: boolean;
}

export function filePreview(path: string): Promise<FilePreview> {
  return call<FilePreview>('file_preview', { path });
}

export function setCleanupMethod(method: 'trash' | 'delete'): Promise<MonitorStatus> {
  return call<MonitorStatus>('set_cleanup_method', { method });
}

export function dirSizesTree(paths: string[], force = false): Promise<DirSize[]> {
  return call<DirSize[]>('dir_sizes_tree', { paths, force });
}

export function dirSizePeek(paths: string[]): Promise<DirSize[]> {
  return call<DirSize[]>('dir_size_peek', { paths });
}


export function dirSizeDebit(items: { path: string; bytes: number }[]): Promise<void> {
  return call<void>('dir_size_debit', { items });
}

export function clearSizeTree(): Promise<void> {
  return call<void>('dir_sizes_clear', {});
}

export function dirSizes(paths: string[]): Promise<DirSize[]> {
  return call<DirSize[]>('dir_sizes', { paths });
}

export function listDirFiles(path: string): Promise<WireNode[]> {
  return allNodes("list_dir_files",path).then(p=>p.children);
}

/** One directory's direct subdirectories, read on demand from the scan index. */
export interface ScanChildren {
  cursor?:PageCursor|null;
  path: string;
  children: WireNode[];
  /** The folder is not yet recorded in the scan index (still scanning, or
   * never scanned); keep the pending affordance and re-query on
   * `store://folders-changed`. */
  pending: boolean;
}

/** Fetch a folder's direct subdirectories on demand (drill navigation). */
export function scanChildren(path: string): Promise<ScanChildren> {
  return allNodes('scan_children',path);
}

async function allNodes(command:string,path:string):Promise<ScanChildren>{
  const first=await call<ScanChildren|WireNode[]>(command,{path});
  if(Array.isArray(first))return {path,children:first,pending:false};
  while(first.cursor){
    const page=await call<ScanChildren>(command,{path,cursor:first.cursor});
    first.children.push(...page.children);
    first.cursor=page.cursor;
  }
  return first;
}

/**
 * Resolve a directory parked pending macOS authorization.
 * `granted` re-walks it; `false` closes it as denied/unknown. When the user
 * selected an ancestor folder in the panel, pass it as `grantedPath`.
 */
export function resolvePermission(
  id: string,
  granted: boolean,
  grantedPath?: string,
  epoch?: number,
): Promise<void> {
  return call('resolve_permission', { epoch, id, granted, grantedPath: grantedPath ?? null });
}

// ---- commands: deletion & filesystem awareness -----------------------------

export interface CleanupRule {
  id: string;
  name: string;
  dir: string;
  pattern: string;
  olderThanDays: number;
  enabled: boolean;
}

export interface RulePreview {
  matched: number;
  bytes: number;
  truncated: boolean;
  examples: string[];
}

export interface RuleRun {
  matched: number;
  removed: number;
  failed: number;
  bytes: number;
  truncated: boolean;
  results: DeleteResultItem[];
  /** Removed files with sizes, for debiting the shared size cache. */
  removedPaths: { path: string; size: number }[];
}

export interface DeleteResultItem {
  path: string;
  ok: boolean;
  error: string | null;
  /** True for items never attempted because the user cancelled the batch. */
  cancelled?: boolean;
}

// Cold watcher setup can wait on platform IO off-thread. Keep focus and
// verification tickets in navigation order even when a prior call failed.
let watcherReady = Promise.resolve();
function queueWatcher(update: () => Promise<void>) {
  const pending = watcherReady.then(update);
  watcherReady = pending.catch(() => undefined);
  return pending;
}

export function watchFs(root: string, recursive: boolean, verify?: number): Promise<void> {
  return queueWatcher(() => call('watch_fs', { root, recursive, verify }));
}

export function unwatchFs(): Promise<void> {
  return queueWatcher(() => call('unwatch_fs'));
}

// ---- commands: analysis, persistence & monitoring ---------------------------

/** Free-form question to the configured model (assistant tab). */
export function aiPrompt(prompt: string): Promise<string> {
  return call<string>('ai_prompt', { prompt });
}

export function analyzeCurrent(): Promise<AnalysisSummary> {
  return call<AnalysisSummary>('analyze_current');
}

export function listCleanable(): Promise<import('./types').Finding[]> {
  return call('list_cleanable');
}

export function setCleanableApproval(id: string, approved: boolean): Promise<boolean> {
  return call('set_cleanable_approval', { id, approved });
}

export function approveStructural(): Promise<number> {
  return call<number>('approve_structural');
}

export function forgetCleanable(id: string): Promise<boolean> {
  return call('forget_cleanable', { id });
}

/** Remember (or clear) "stop recommending this path" after a queue removal. */
export function setFindingDismissed(path: string, dismissed: boolean): Promise<void> {
  return call('set_finding_dismissed', { path, dismissed });
}

export function listCleanupRules(): Promise<CleanupRule[]> {
  return call('list_cleanup_rules');
}

export function saveCleanupRule(rule: CleanupRule): Promise<CleanupRule> {
  return call('save_cleanup_rule', { rule });
}

export function deleteCleanupRule(id: string): Promise<boolean> {
  return call('delete_cleanup_rule', { id });
}

export function previewCleanupRule(rule: CleanupRule): Promise<RulePreview> {
  return call('preview_cleanup_rule', { rule });
}

export function runCleanupRule(id: string): Promise<RuleRun> {
  return call('run_cleanup_rule', { id });
}

export function onReviewRequested(cb: () => void) {
  return subscribe('cleanup://review', cb);
}

export function cleanPaths(review: import('./review').Review, permanent: boolean):
    Promise<{ method: import('./review').Method; results: DeleteResultItem[] }> {
  const { purpose, epoch, revision, root, setting } = review;
  if ((purpose !== 'formal' && purpose !== 'manual') || !(epoch >= 0 && epoch < 2 ** 52) ||
      (purpose === 'formal' && !(epoch > 0))) return Promise.reject('err.deleteNotConfirmed');
  const items = review.items.map(({ path, fingerprint, size, isDir, safety }) =>
    ({ path, fingerprint, size, isDir, safety }));
  return call('clean_paths', { batch: { purpose, epoch, revision, root, setting, items, permanent } });
}

/** Ask a running interactive cleanup to stop after its current item. */
export function cancelCleanup(): Promise<boolean> {
  return call<boolean>('cancel_cleanup');
}

export function monitorStatus(): Promise<MonitorStatus> {
  return call<MonitorStatus>('monitor_status');
}

export function startMonitor(): Promise<void> {
  return call('start_monitor');
}

export function stopMonitor(): Promise<void> {
  return call('stop_monitor');
}

export function setAutoCleanMode(mode: 'off' | 'notify' | 'auto'): Promise<void> {
  return call('set_auto_clean_mode', { mode });
}

export function setScheduledCleanup(
  enabled: boolean,
  hour: number,
  autoExecute: boolean
): Promise<void> {
  return call('set_scheduled_cleanup', { enabled, hour, autoExecute });
}

export function markPath(path: string, sizeHint?: number): Promise<import('./types').Finding> {
  return call('mark_path', { path, bytes: sizeHint ?? null });
}

export function takeStoreWarnings(): Promise<StoreWarning[]> {
  return call<StoreWarning[]>('take_store_warnings');
}

export function storeLocation(): Promise<string> {
  return call<string>('store_location');
}

export function routineSuggestions(): Promise<RoutineSuggestion[]> {
  return call<RoutineSuggestion[]>('routine_suggestions');
}

// ---- cleanup history -------------------------------------------------------

export function listHistory(): Promise<import('./types').HistoryEntry[]> {
  return call('list_history');
}

// ---- saved routines --------------------------------------------------------

export function listRoutines(): Promise<Routine[]> {
  return call<Routine[]>('list_routines');
}

export function acceptRoutineSuggestion(name: string, kind: string): Promise<void> {
  return call('accept_routine_suggestion', { name, kind });
}

export function saveRoutine(
  title: string,
  kind: string,
  averageBytes: number,
  path?: string
): Promise<void> {
  return call('save_routine', { title, kind, averageBytes, path: path ?? null });
}

export function dismissRoutineSuggestion(name: string, kind: string): Promise<void> {
  return call('dismiss_routine_suggestion', { name, kind });
}

export function deleteRoutine(id: string): Promise<boolean> {
  return call<boolean>('delete_routine', { id });
}

export function setRoutineEnabled(id: string, enabled: boolean): Promise<void> {
  return call<void>('set_routine_enabled', { id, enabled });
}

export function toggleRoutineMode(id: string): Promise<boolean> {
  return call<boolean>('toggle_routine_mode', { id });
}

export function runRoutine(id: string): Promise<DeleteResultItem[]> {
  return call<DeleteResultItem[]>('run_routine', { id });
}

// ---- interface language ----------------------------------------------------

/// Keep in sync with `LOCALES` in i18n.svelte.ts and `set_language` in Rust.
export type LanguageTag = 'zh' | 'zh-TW' | 'en' | 'ja' | 'ko' | 'hi' | 'id' | 'ru';

const LANGUAGE_TAGS: readonly LanguageTag[] = [
  'zh',
  'zh-TW',
  'en',
  'ja',
  'ko',
  'hi',
  'id',
  'ru',
];

export function getLanguage(): Promise<LanguageTag> {
  return call<string>('get_language').then((tag) =>
    LANGUAGE_TAGS.includes(tag as LanguageTag) ? (tag as LanguageTag) : 'zh'
  );
}

export function setLanguage(language: LanguageTag): Promise<void> {
  return call('set_language', { language });
}

// ---- AI provider configuration ----------------------------------------------

export function getAiConfig(): Promise<AiConfig> {
  return call<AiConfig>('get_ai_config');
}

export interface AiProfileDraft {
  id: string | null;
  name: string;
  provider: string;
  endpoint: string;
  model: string;
  wireApi: AiWireApi;
  requiresOpenaiAuth: boolean;
  headers: { name: string; value: string | null }[];
}

/**
 * Create or update one provider configuration. `token` semantics:
 * `undefined` keeps the stored secret, `''` clears it, a value replaces it.
 */
export function saveAiProfile(draft: AiProfileDraft, token?: string): Promise<AiConfig> {
  return call<AiConfig>('save_ai_profile', {
    profile: { ...draft, token: token === undefined ? null : token }
  });
}

/** Ask the model for a routine draft from a sentence. */
export function aiRoutine(prompt: string): Promise<AiRoutineDraft> {
  return call<AiRoutineDraft>('ai_routine', { prompt });
}

/**
 * Save a confirmed draft (manual or AI); new rows always start in approve
 * mode. With an `id` the backend updates that routine in place, preserving
 * its id/source prefix, enabled state and run mode.
 */
export function saveRoutineDraft(draft: {
  id?: string | null;
  title: string;
  cadence: string;
  paths: string[];
}): Promise<void> {
  return call<void>('save_routine_draft', {
    id: draft.id ?? null,
    title: draft.title,
    cadence: draft.cadence,
    paths: draft.paths
  });
}

export function selectAiProfile(id: string): Promise<AiConfig> {
  return call<AiConfig>('select_ai_profile', { id });
}

export function deleteAiProfile(id: string): Promise<AiConfig> {
  return call<AiConfig>('delete_ai_profile', { id });
}

export function setAiEnabled(enabled: boolean): Promise<AiConfig> {
  return call<AiConfig>('set_ai_enabled', { enabled });
}

export function setAiPrompt(prompt: string): Promise<AiConfig> {
  return call<AiConfig>('set_ai_prompt', { prompt });
}

export function setAiLanguage(language: string): Promise<AiConfig> {
  return call<AiConfig>('set_ai_language', { language });
}

// ---- streamed events --------------------------------------------------------

export interface ProgressInfo {
  files: number;
  dirs: number;
  bytes: number;
  totalBytes: number;
  percent: number;
  rateBytesPerSec: number;
  awaiting: number;
  denied?: number;
  trackedNodes: number;
}

export interface PermissionRequest {
  id: string;
  path: string;
  name: string;
  /** true — TCC denial, grantable via the panel; false — needs an admin. */
  tcc: boolean;
}

export interface BatchUpdate {
  epoch: number;
  discovered: WireNode[];
  sized: {
    id: string;
    /** Directory path, when the pump still knows it (SizedInfo.path). */
    path: string | null;
    size: number | null;
    pending: boolean;
    status: Node['status'];
    quality?: SizeQuality;
  }[];
  permissions: PermissionRequest[];
  progress?: ProgressInfo;
}

export interface ScanDoneEvent {
  progress?: ProgressInfo | null;
  failed?:boolean; snapshotError?:string|null;
  epoch: number;
  cancelled: boolean;
  root: string;
}

export interface RefreshedEvent {
  epoch: number;
  path: string;
}

export interface DeletedEvent {
  id: string;
  path: string;
}

export function onScanBatch(cb: (e: BatchUpdate) => void): Promise<UnlistenFn> {
  return subscribe<BatchUpdate>('scan://batch', cb);
}

export function onScanDone(cb: (e: ScanDoneEvent) => void): Promise<UnlistenFn> {
  return subscribe<ScanDoneEvent>('scan://done', cb);
}

export function onScanRefreshed(cb: (e: RefreshedEvent) => void): Promise<UnlistenFn> {
  return subscribe<RefreshedEvent>('scan://refreshed', cb);
}

export function scanCompletion() {
  return call<[number, boolean] | null>('scan_completion');
}

export interface ScopeStatus {
  epoch: number;
  root: string;
  bytes: number | null;
  exact: boolean;
  /** Bounded sample of rejected paths (may be truncated). */
  rejected: string[];
  /** Total number of rejected paths under the scope root. */
  rejectedCount?: number;
  /** True when `rejected` does not enumerate every rejected path. */
  rejectedTruncated?: boolean;
  /** Digest of the complete rejected set; changes when any path changes. */
  rejectedDigest?: string;
}

export interface FsRevision {
  changedDirs?: string[];
  verification?: { path: string; ticket: number; complete: boolean } | null;
  scope?: ScopeStatus | null;
  listingChanged?: string[];
  storeRevision: number;
  analysisStale: boolean;
  epoch: number;
  revision: number;
  stale: boolean;
  rejected: string[];
  sizes: { path: string; size: number | null; quality: SizeQuality; exact: boolean }[];
}

export function onFsRevision(cb: (event: FsRevision) => void) {
  return subscribe<FsRevision>('fs://revision', cb);
}

export function onFsStale(cb: (epoch: number) => void) {
  return subscribe<number>('fs://stale', cb);
}

export function onFsDeleted(cb: (e: DeletedEvent) => void): Promise<UnlistenFn> {
  return subscribe<DeletedEvent>('fs://deleted', cb);
}

/** Emitted after the daily scheduled analysis pass (nothing is deleted). */
export function onScheduledReady(
  cb: (e: { pending: number; ruleMatches: number }) => void
): Promise<UnlistenFn> {
  return subscribe('scheduled://ready', cb);
}

export function onMonitorEvent(cb: (e: unknown) => void): Promise<UnlistenFn> {
  return subscribe<unknown>('monitor://event', cb);
}

export interface ScanSubscription {
  changedDirs?: string[] | null;
  scope?: ScopeStatus | null;
  progress?: ProgressInfo | null;
  epoch:number; root:string|null; running:boolean; revision:number; storeRevision:number;
  stale:boolean; analysisStale:boolean; cancelled:boolean; failed?:boolean; snapshotError?:string|null;
}
export async function scanSubscription(knownEpoch?: number, knownRevision?: number):Promise<ScanSubscription> {
  // A failed IPC is retried by the store. The older two-field completion
  // response cannot distinguish a storage failure from a user stop.
  if (isTauri()) return call<ScanSubscription>('scan_subscription', { knownEpoch, knownRevision });
  const running=await scanRunning();
  const completion=await scanCompletion().catch(()=>null);
  return {epoch: running ?? completion?.[0] ?? 0,root:null,running:running!=null,
    revision:0,storeRevision:0,stale:false,analysisStale:false,cancelled:!!completion?.[1]};
}
export function onScanStarted(cb:(epoch:number)=>void) {
  return subscribe<number>('scan://started',cb);
}
