import { useEffect, useRef, useState } from "react";
import { api } from "../../shared/api/api";
import type { Post, VideoCard } from "../../shared/api/types";
import { useAccountScope, useSourceState } from "../../shared/model/store";
import { useContentPreferences } from "../../shared/model/contentPreferences";
import { AUTO_LOAD_EMPTY_PAGE_LIMIT } from "../../shared/lib/useAutoLoadMore";
import { tr } from "../../shared/i18n";
import { aggregateAllFailed, aggregateDedupeKey, aggregateFirstError, processAggregateStatuses } from "../../shared/lib/aggregateSources";

type SearchKind = "video" | "post";
type Result = {
  keyword: string; kind: SearchKind; items: (VideoCard | Post)[];
  page: number; pages: number; total: number | null;
};
type Request = { keyword: string; kind: SearchKind; page: number };
const CACHE_TTL = 60_000;
const CACHE_LIMIT = 8;
const CACHE_ITEMS = 200;

/** Keep query identity together with its cards so pending searches never relabel old content. */
export function useSearchResults() {
  const { sourceState } = useSourceState();
  const { accountScope } = useAccountScope();
  const { preferences, blockReason } = useContentPreferences();
  const filtering = !preferences.paused && (preferences.blockedTags.length > 0 || preferences.hideUntagged);
  const blockReasonRef = useRef(blockReason);
  blockReasonRef.current = blockReason;
  const filteringRef = useRef(filtering);
  filteringRef.current = filtering;
  const [result, setResult] = useState<Result | null>(null);
  const [request, setRequest] = useState<Request | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [emptyStreak, setEmptyStreak] = useState(0);
  const current = useRef<Result | null>(null);
  const attempt = useRef<Request | null>(null);
  const busy = useRef(false);
  const sequence = useRef(0);
  const cache = useRef(new Map<string, { result: Result; at: number }>());
  useEffect(() => () => { sequence.current++; }, []);
  useEffect(() => { setEmptyStreak(0); }, [filtering, preferences.blockedTags, preferences.hideUntagged]);
  // Aggregate search spans every installed source: scope by the source set,
  // not the active source, so playback auto-switching does not re-search.
  const envKey = sourceState && sourceState !== "unsupported"
    ? sourceState.sources.map(src => `${src.id}@${src.version}@${src.installedAt}`).sort().join("|")
    : accountScope;
  const prevEnvRef = useRef(envKey);

  const publish = (value: Result | null) => { current.current = value; setResult(value); };
  const run = async (next: Request, reuse = false) => {
    if (busy.current && (next.page > 1 || (attempt.current?.keyword === next.keyword
      && attempt.current.kind === next.kind && attempt.current.page === next.page))) return;
    const seq = ++sequence.current;
    attempt.current = next;
    setRequest(next);
    setError(null);
    if (next.page === 1) setEmptyStreak(0);
    const key = JSON.stringify([envKey, next.kind, next.keyword]);
    const cached = cache.current.get(key);
    if (reuse && cached && Date.now() - cached.at < CACHE_TTL) {
      publish(cached.result);
      busy.current = false;
      setLoading(false);
      return;
    }
    // Same-kind searches keep their old cards and original keyword until replacement arrives.
    // Type switches only display results belonging to the selected type.
    if (current.current?.kind !== next.kind) publish(null);
    busy.current = true;
    setLoading(true);
    try {
      const response = await api.aggregateSearch(next.keyword, next.page, 20, next.kind);
      if (next.page === 1) processAggregateStatuses(response?.sources);
      if (aggregateAllFailed(response?.sources)) {
        throw new Error(aggregateFirstError(response?.sources) || tr("search.searchFailedPleaseRetry"));
      }
      if (sequence.current !== seq) return;
      const old = current.current;
      const base = next.page > 1 && old?.keyword === next.keyword && old.kind === next.kind ? old.items : [];
      const seen = new Set(base.map(item => aggregateDedupeKey(item)));
      const incoming = (response?.items || []) as (VideoCard | Post)[];
      const uniqueIncoming = incoming.filter(item => {
        const key = aggregateDedupeKey(item);
        if (seen.has(key)) return false;
        seen.add(key);
        return true;
      });
      const items = [...base, ...uniqueIncoming];
      if (filteringRef.current && incoming.length > 0) {
        const visibleCount = uniqueIncoming.filter(item => !blockReasonRef.current(item.tags)).length;
        setEmptyStreak(prev => (visibleCount > 0 ? 0 : (next.page === 1 ? 1 : prev + 1)));
      } else {
        setEmptyStreak(0);
      }
      const total = response?.pagination?.total;
      const value: Result = { keyword: next.keyword, kind: next.kind, items, page: next.page,
        pages: Math.max(next.page, response?.pagination?.pages || next.page),
        total: !Number.isFinite(total) || total < items.length ? null : total };
      publish(value);
      cache.current.delete(key);
      if (items.length <= CACHE_ITEMS) cache.current.set(key, { result: value, at: Date.now() });
      while (cache.current.size > CACHE_LIMIT) cache.current.delete(cache.current.keys().next().value!);
    } catch (error) {
      if (sequence.current === seq) setError(error instanceof Error ? error.message : tr("search.searchFailedPleaseRetry"));
    } finally {
      if (sequence.current === seq) { busy.current = false; setLoading(false); }
    }
  };
  const search = (keyword: string, kind: SearchKind, reuse = false) => {
    const trimmed = keyword.trim();
    if (trimmed) void run({ keyword: trimmed, kind, page: 1 }, reuse);
  };
  const loadMore = (manual = false) => {
    const data = current.current, latest = attempt.current;
    if (!data || !latest || data.keyword !== latest.keyword || data.kind !== latest.kind || data.page >= data.pages) return;
    if (manual) setEmptyStreak(0);
    void run({ keyword: data.keyword, kind: data.kind, page: data.page + 1 });
  };
  const retry = () => { if (!busy.current && attempt.current) void run(attempt.current); };
  const clear = () => {
    sequence.current++;
    busy.current = false; attempt.current = null;
    setEmptyStreak(0);
    publish(null); setRequest(null); setLoading(false); setError(null);
  };
  useEffect(() => {
    if (prevEnvRef.current === envKey) return;
    prevEnvRef.current = envKey;
    sequence.current++;
    busy.current = false;
    if (attempt.current) void run({ ...attempt.current, page: 1 });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [envKey]);
  const autoLoadPaused = filtering && emptyStreak >= AUTO_LOAD_EMPTY_PAGE_LIMIT;
  return { result, request, loading, error, autoLoadPaused, search, loadMore, retry, clear };
}
