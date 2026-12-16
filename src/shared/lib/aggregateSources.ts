import { api } from "../api/api";
import type { AggregateSourceStatus } from "../api/types";
import { tr } from "../i18n";
import { showToast } from "../model/store";
import { notifySourceChanged } from "./sourceEvents";

/**
 * Multi-source aggregate bookkeeping: partial-failure notice + dead-source
 * cleanup. A source is only auto-removed when it is definitively broken
 * (failureKind "dead": missing package / invalid manifest or signature /
 * unparseable plugin output) or when it fails transiently on several
 * separate aggregate loads AND a direct source test also fails. Removal is
 * additionally suppressed when every source failed at once (likely local
 * network loss) unless the failure is definitively dead. Favorites/history
 * buckets are user data and are never touched here; removing the package
 * clears its session slot in Rust.
 */

const FAILURE_KEY = "hghubx_aggregate_source_failures_v1";
const TRANSIENT_FAILURE_LIMIT = 3;
const removing = new Set<string>();
let lastPartialNoticeAt = 0;

type FailureRecord = { count: number; lastAt: number };

function readFailures(): Record<string, FailureRecord> {
  try {
    const raw = localStorage.getItem(FAILURE_KEY);
    const parsed = raw ? JSON.parse(raw) : null;
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

function writeFailures(next: Record<string, FailureRecord>) {
  try {
    localStorage.setItem(FAILURE_KEY, JSON.stringify(next));
  } catch {
    /* storage unavailable: cleanup simply stays conservative */
  }
}

/** Cross-source duplicate key, mirroring the Rust merge. */
export function aggregateDedupeKey(item: {
  id: number;
  title?: string;
  total_episodes?: number;
  episode_count?: number;
  sourceId?: string;
}): string {
  const title = (item.title ?? "").replace(/[^\p{L}\p{N}]+/gu, "").toLowerCase();
  if (!title) return `${item.sourceId ?? ""}:${item.id}`;
  const episodes = (item.total_episodes ?? 0) > 0 ? item.total_episodes : item.episode_count ?? 0;
  return `${title}#${episodes}`;
}

async function verifyAndRemove(status: AggregateSourceStatus): Promise<void> {
  if (removing.has(status.sourceId)) return;
  removing.add(status.sourceId);
  try {
    const test = await api.sourceTest(status.sourceId).catch(() => null);
    if (test?.ok) {
      const failures = readFailures();
      delete failures[status.sourceId];
      writeFailures(failures);
      return;
    }
    const snapshot = await api.sourceRemove(status.sourceId);
    const failures = readFailures();
    delete failures[status.sourceId];
    writeFailures(failures);
    notifySourceChanged(snapshot);
    showToast(tr("aggregate.sourceRemoved", status.sourceName), "info", "aggregate-source-removed");
  } catch {
    /* removal failed: keep the source, next aggregate load retries */
  } finally {
    removing.delete(status.sourceId);
  }
}

/**
 * Feed one aggregate response's per-source statuses into partial-failure
 * notice + dead-source cleanup. Call on first-page loads only, so paging
 * through one list does not inflate the consecutive-failure counter.
 */
export function processAggregateStatuses(statuses: AggregateSourceStatus[] | undefined): void {
  if (!statuses?.length) return;
  const failures = readFailures();
  let changed = false;
  const anyOk = statuses.some(s => s.ok);
  const failed = statuses.filter(s => !s.ok && s.failureKind !== "unsupported");
  for (const status of statuses) {
    if (status.ok) {
      if (failures[status.sourceId]) {
        delete failures[status.sourceId];
        changed = true;
      }
      continue;
    }
    if (status.failureKind === "unsupported") continue;
    if (status.failureKind === "dead") {
      void verifyAndRemove(status);
      continue;
    }
    const record = failures[status.sourceId] ?? { count: 0, lastAt: 0 };
    record.count += 1;
    record.lastAt = Date.now();
    failures[status.sourceId] = record;
    changed = true;
    if (record.count >= TRANSIENT_FAILURE_LIMIT && anyOk) {
      void verifyAndRemove(status);
    }
  }
  if (changed) writeFailures(failures);
  if (failed.length && anyOk) {
    const now = Date.now();
    if (now - lastPartialNoticeAt > 60_000) {
      lastPartialNoticeAt = now;
      showToast(
        tr("aggregate.partialFailure", failed.map(s => s.sourceName).join("、")),
        "info",
        "aggregate-partial-failure",
      );
    }
  }
}

/** True when an aggregate response failed on every source (show error UI). */
export function aggregateAllFailed(statuses: AggregateSourceStatus[] | undefined): boolean {
  return Boolean(statuses?.length) && statuses!.every(s => !s.ok && s.failureKind !== "unsupported");
}

export function aggregateFirstError(statuses: AggregateSourceStatus[] | undefined): string | undefined {
  return statuses?.find(s => !s.ok && s.error)?.error;
}
