/**
 * Directory listings, served by the Rust scan index.
 *
 * The backend owns the listing cache (shared with every feature), so this
 * module only dedupes concurrent requests; the returned snapshot is the data
 * the index handed back, not a second cache.
 */
import { listDirEntries, clearDirListings } from './ipc';
import type { DirEntry } from './ipc';

export interface DirListingSnapshot {
  selected?: DirEntry | null;
  rejected?: boolean;
  cursor?:import("./ipc").PageCursor|null;
  summary?:import("./ipc").PageSummary;
  path: string;
  entries: DirEntry[];
  pending: boolean;
  at: number;
}

const inflight = new Map<string, Promise<DirListingSnapshot>>();

export async function listingFor(
  path: string,
  force = false,
  selectedPath?: string
): Promise<DirListingSnapshot> {
  const key = JSON.stringify([force, path, selectedPath]);
  const pending = inflight.get(key);
  if (pending) return pending;
  const request = (async () => {
    // No timeout here: a slow response still carries useful data. The view
    // stops its spinner on its own without discarding the result.
    const listing = await listDirEntries(path, force, undefined, selectedPath);
    return {
      selected:listing.selected, rejected:listing.rejected,
      cursor:listing.cursor,summary:listing.summary,path: listing.path || path,
      entries: listing.entries,
      pending: Boolean(listing.pending),
      at: Date.now()
    };
  })();
  inflight.set(key, request);
  try {
    return await request;
  } finally {
    if (inflight.get(key) === request) inflight.delete(key);
  }
}

/** Listings live in the backend now; kept as a no-op for existing callers. */
export function updateListing(_path: string, _entries: DirEntry[]): void {}

/** Deletions are applied to the shared index by the backend. */
export function applyDeletion(_path: string, _bytes: number): void {}

/** Kept for callers that used to inspect the local mirror; the backend owns it. */
export function peekListing(_path: string): null {
  return null;
}

/** Drop the backend's listing cache (manual rescan). */
export function resetListings() { inflight.clear(); }
export async function clearDirCache() {
  resetListings();
  await clearDirListings();
}
