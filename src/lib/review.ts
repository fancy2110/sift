import type { Finding } from './types';
import type { DeleteResultItem } from './ipc';

export type Method = 'trash' | 'delete';
export interface Review {
  purpose: 'formal' | 'manual';
  epoch: number;
  revision: number;
  root: string;
  setting: Method;
  items: Finding[];
  merged: number;
}
export interface Receipt {
  review: Review;
  method: Method;
  results: DeleteResultItem[];
  bytes: number;
  unknown?: string;
}

export function recyclable(item: Finding) {
  return item.kind !== 'trash' && item.cleanupMethod !== 'emptyTrash';
}

// Only submit top-level targets. An included directory consumes its subtree.
export function uniqueTargets(items: Finding[]) {
  const paths = new Map(items.map(item => [item.path, item]));
  return [...paths.values()].filter(item => {
    for (let i = item.path.length - 1; i > 0; --i) {
      if ('/\\'.includes(item.path[i]) && paths.get(item.path.slice(0, i))?.isDir) return false;
    }
    return true;
  });
}

export function receiptMatches(items: Finding[], results: DeleteResultItem[]) {
  const paths = new Set(items.map(item => item.path));
  return results.length === items.length && results.every(row => {
    if (!paths.delete(row.path) || typeof row.ok !== 'boolean' || typeof row.cancelled !== 'boolean') return false;
    if (row.ok) return !row.cancelled && (row.error == null || row.error === '');
    // Cancellation identifies an unattempted item even without an error message.
    if (row.cancelled) return row.error == null || row.error === 'err.cleanupCancelled';
    return typeof row.error === 'string' && row.error.trim().length > 0 && row.error !== 'err.cleanupInterrupted';
  });
}
