import { Button, Surface } from "../../shared/ui/ios/controls";
import { Loader } from "../../shared/ui/ios/effects";
import { memo, useCallback, useDeferredValue, useEffect, useId, useMemo, useRef, useState, type MouseEvent as ReactMouseEvent, type PointerEvent as ReactPointerEvent } from "react";
import { api, catalogSortDefaultKey, fmt, isMobile } from "../../shared/api/api";
import type { Post, TagGroup, TopicCard, TopicDetail, VideoCard } from "../../shared/api/types";
import { ACTION_TOAST_SLOT, useNavigationActions, useSourceState, useToast } from "../../shared/model/store";
import { MAX_BLOCKED_TAGS, MAX_PINNED_TAGS, MAX_TAG_LENGTH, useContentPreferences } from "../../shared/model/contentPreferences";
import { AUTO_LOAD_EMPTY_PAGE_LIMIT, useAutoLoadMore } from "../../shared/lib/useAutoLoadMore";
import { Masonry, MediaCard, VirtualMediaGrid } from "../../shared/ui/cards";
import { FilteredContent } from "../../shared/ui/FilteredContent";
import { InplaceSearch, useInplaceSearchShortcut } from "../search/InplaceSearch";
import { Empty, Img, PosterGridSkeleton } from "../../shared/ui/ui";
import { ErrorRecoveryActions } from "../../shared/ui/ErrorRecoveryActions";
import { HorizontalShelf } from "../../shared/ui/HorizontalShelf";
import { LocalSearchInput } from "../../shared/ui/LocalSearchInput";
import { IBack, IFireF, ILayers, IPin, IPinF, IRefresh, ISearch, ITag } from "../../shared/ui/icons";
import { tr, useLocale } from "../../shared/i18n";
import { aggregateAllFailed, aggregateDedupeKey, aggregateFirstError, processAggregateStatuses } from "../../shared/lib/aggregateSources";
import { VideoSortMenu, type ServerSortOption } from "../../shared/ui/VideoSortMenu";
import { ScrollEdgeButtons } from "../../shared/ui/ScrollEdgeButtons";
import { TagStatusMenu, type WorkStatus } from "./TagStatusMenu";
import { resolveCatalogSortTab, sortVideosByMetric, type VideoSortDirection, type VideoSortMetric } from "../../shared/model/videoSort";
import { loadTagDirectory, peekTagDirectory } from "./useNonEmptyTags";
import { triggerHaptic } from "../../shared/lib/haptics";

const TopicIcon = ILayers;
const TagIcon = ITag;
const TAG_METRIC_PAGE_SIZE = 100;
const TAG_METRIC_MAX_PAGES = 30;

const DISCOVERY_STORAGE_PREFIX = "hghubx_discovery_cache_v1:";
const DISCOVERY_MEMORY_LIMIT = 16;
const DISCOVERY_FRESH_MS = 60_000;
type DiscoveryCacheEntry<T = unknown> = { data: T; loadedAt: number };
let discoveryCacheGen = 0;
const discoveryMemoryCache = new Map<string, DiscoveryCacheEntry>();
const discoveryInflight = new Map<string, Promise<unknown>>();

if (typeof window !== "undefined") {
  window.addEventListener("hg:proxy-changed", () => {
    discoveryCacheGen += 1;
    discoveryMemoryCache.clear();
    discoveryInflight.clear();
  });
}

function rememberDiscoveryCache(cacheKey: string, entry: DiscoveryCacheEntry): void {
  if (discoveryMemoryCache.has(cacheKey)) discoveryMemoryCache.delete(cacheKey);
  discoveryMemoryCache.set(cacheKey, entry);
  while (discoveryMemoryCache.size > DISCOVERY_MEMORY_LIMIT) {
    const oldest = discoveryMemoryCache.keys().next().value;
    if (oldest === undefined) break;
    discoveryMemoryCache.delete(oldest);
  }
}

function readDiscoveryCache<T>(baseKey: string, scopeKey: string): DiscoveryCacheEntry<T> | null {
  const cacheKey = `${scopeKey}:${baseKey}`;
  if (discoveryMemoryCache.has(cacheKey)) {
    const hit = discoveryMemoryCache.get(cacheKey) as DiscoveryCacheEntry<T>;
    rememberDiscoveryCache(cacheKey, hit);
    return hit;
  }
  try {
    const raw = localStorage.getItem(`${DISCOVERY_STORAGE_PREFIX}${baseKey}`);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as { scopeKey?: unknown; data?: T; loadedAt?: unknown } | null;
    if (!parsed || typeof parsed !== "object" || parsed.scopeKey !== scopeKey || !("data" in parsed)) {
      return null;
    }
    const loadedAt = typeof parsed.loadedAt === "number" && Number.isFinite(parsed.loadedAt) && parsed.loadedAt > 0
      ? parsed.loadedAt
      : 0;
    const entry: DiscoveryCacheEntry<T> = { data: parsed.data as T, loadedAt };
    rememberDiscoveryCache(cacheKey, entry);
    return entry;
  } catch {
    return null;
  }
}

function writeDiscoveryCache<T>(baseKey: string, scopeKey: string, data: T, loadedAt: number): void {
  rememberDiscoveryCache(`${scopeKey}:${baseKey}`, { data, loadedAt });
  try {
    localStorage.setItem(`${DISCOVERY_STORAGE_PREFIX}${baseKey}`, JSON.stringify({ scopeKey, data, loadedAt }));
  } catch { /* Storage may be unavailable or full. */ }
}

/** Retain cached/last good result on refresh (SWR), and never expose another source/line's data. */
function useDiscoveryData<T>(baseKey: string, request: () => Promise<T>) {
  const { lineEpoch, activeSource } = useSourceState();
  const scopeKey = `${activeSource?.id ?? "default"}@${activeSource?.version ?? ""}@${activeSource?.installedAt ?? 0}:${lineEpoch}`;
  const key = `${scopeKey}:${baseKey}`;
  const [state, setState] = useState<{ key: string; data: T | null; loading: boolean; error: string }>(() => {
    const cached = readDiscoveryCache<T>(baseKey, scopeKey);
    return { key, data: cached?.data ?? null, loading: cached === null, error: "" };
  });
  const sequence = useRef(0);
  const busy = useRef(false);
  const requestRef = useRef(request);
  requestRef.current = request;
  const load = useCallback(async (manual = false) => {
    const cached = readDiscoveryCache<T>(baseKey, scopeKey);
    if (!manual && cached && cached.loadedAt > 0 && Date.now() - cached.loadedAt < DISCOVERY_FRESH_MS) {
      setState({ key, data: cached.data, loading: false, error: "" });
      return;
    }
    if (busy.current) return;
    busy.current = true;
    const token = ++sequence.current;
    const startGen = discoveryCacheGen;
    setState(previous => {
      const existing = previous.key === key && previous.data !== null ? previous.data : cached?.data ?? null;
      return { key, data: existing, loading: manual || existing === null, error: "" };
    });
    try {
      let pending = !manual ? (discoveryInflight.get(key) as Promise<T> | undefined) : undefined;
      if (!pending) {
        const promise = requestRef.current().finally(() => {
          if (discoveryInflight.get(key) === promise) {
            discoveryInflight.delete(key);
          }
        });
        discoveryInflight.set(key, promise);
        pending = promise;
      }
      const data = await pending;
      if (discoveryCacheGen === startGen) {
        writeDiscoveryCache(baseKey, scopeKey, data, Date.now());
      }
      if (token === sequence.current) {
        setState({ key, data, loading: false, error: "" });
      }
    } catch (error) {
      if (token === sequence.current) {
        const message = error instanceof Error ? error.message : tr("common.failedToLoadPleaseRetry");
        setState(previous => {
          const existing = previous.key === key && previous.data !== null ? previous.data : cached?.data ?? null;
          return {
            key,
            data: existing,
            loading: false,
            error: manual || existing === null ? message : "",
          };
        });
      }
    } finally {
      if (token === sequence.current) busy.current = false;
    }
  }, [baseKey, key, scopeKey]);
  useEffect(() => {
    busy.current = false;
    void load(false);
    return () => { sequence.current++; busy.current = false; };
  }, [load]);
  const cached = state.key === key ? state.data : (readDiscoveryCache<T>(baseKey, scopeKey)?.data ?? null);
  return {
    data: cached,
    loading: state.key !== key ? cached === null : state.loading,
    err: state.key === key ? state.error : "",
    load: () => load(true),
  };
}

function RefreshStatus({ loading, error, onRetry }: { loading: boolean; error: string; onRetry: () => void }) {
  if (!loading && !error) return null;
  return <div role="status" className="mb-3 flex flex-wrap items-center gap-2 text-[12px] text-mut">
    {loading ? <><Loader className="w-4 h-4" />{tr("discover.refreshingWhileKeepingCurrentContent")}</>
      : <><span className="min-w-0 break-words">{tr("discover.refreshFailedKeepingCurrentContent", error)}</span><Button onClick={onRetry} className="px-3 text-primary">{tr("common.retry")}</Button></>}
  </div>;
}

/* ================= 专题列表页 ================= */
export function TopicsPage({ onBack, wide }: { onBack: () => void; wide: boolean }) {
  const { push } = useNavigationActions();
  const { capabilities } = useSourceState();
  const [searching, setSearching] = useState(false);
  const scrollRef = useRef<HTMLDivElement>(null);
  const { data, loading, err, load } = useDiscoveryData("topics", api.topics);
  const items = data?.items ?? [];
  useInplaceSearchShortcut(capabilities.search && !searching, () => setSearching(true), scrollRef);

  return (
    <div className="ios-page absolute inset-0 bg-bg flex flex-col">
      <div className="ios-subpage-header shrink-0" style={{ paddingTop: "var(--sat, 0px)" }}>
        <div className="ios-subpage-bar">
          <Button aria-label={tr("common.back")} onClick={onBack} className="ios-nav-btn"><IBack size={20} /></Button>
          <span className="w-9 h-9 rounded-[12px] bg-pc text-on-pc flex items-center justify-center shrink-0"><TopicIcon size={18} /></span>
          <div className="flex-1 min-w-0">
            <h1 className="text-[17px] font-bold text-on leading-tight">{tr("common.collections")}</h1>
            <div className="text-[12px] text-mut leading-tight mt-0.5">{loading && !items.length ? tr("common.loading") : tr("discover.collections", items.length)}</div>
          </div>
          {capabilities.search && <Button onClick={() => setSearching(true)} aria-label={tr("common.search")} className="ios-nav-btn"><ISearch size={18} /></Button>}
          <Button aria-label={tr("common.refresh")} disabled={loading} aria-busy={loading} onClick={() => void load()} className="ios-nav-btn">{loading ? <Loader className="w-4 h-4" /> : <IRefresh size={18} />}</Button>
        </div>
      </div>

      <div ref={scrollRef} className="flex-1 scroll-y pt-3.5 pb-8" aria-busy={loading}>
        {items.length > 0 && <RefreshStatus loading={loading} error={err} onRetry={() => void load()} />}
        {loading && !items.length ? (
          <PosterGridSkeleton count={wide ? 10 : 6} wide={wide} />
        ) : err && !items.length ? (
          <Empty icon={<TopicIcon size={26} />} title={tr("discover.failedToLoadCollections")} sub={err} action={tr("common.retry")} onAction={load}>
            <ErrorRecoveryActions variant="surface" error={err} onRetry={() => void load()} className="mt-3" />
          </Empty>
        ) : items.length ? (
          <div className={`grid gap-3.5 ${wide ? "grid-cols-[repeat(auto-fill,minmax(260px,1fr))]" : "grid-cols-2"}`}>
            {items.map((t, index) => (
              <Button key={t.id} onClick={() => push({ kind: "topic", slug: t.slug, name: t.title })}
                title={t.title} className="ios-topic-card min-w-0 text-left pressable a-rise">
                <div className="relative w-full" style={{ paddingTop: "56.25%" }}>
                  <Img src={t.cover} fallbacks={t.cover_fallbacks} eager={index < 4} />
                  <div className="absolute inset-0 bg-gradient-to-t from-black/70 via-transparent to-transparent" />
                  <span className="absolute bottom-2 left-2.5 inline-flex items-center h-6 px-2.5 rounded-full bg-black/72 border border-white/15 text-[11.5px] font-semibold text-white/95 tabular-nums">{tr("discover.titles", t.video_count ?? 0)}</span>
                </div>
                <div className="px-3 py-2.5">
                  <div className="text-[14px] font-semibold text-on clamp-1 leading-snug">{t.title}</div>
                </div>
              </Button>
            ))}
          </div>
        ) : (
          <Empty icon={<TopicIcon size={26} />} title={tr("discover.noCollectionsYet")} action={tr("common.refresh")} onAction={() => void load()} />
        )}
        {wide && <div className="h-2" />}
      </div>
      <ScrollEdgeButtons target={scrollRef} inset="page" active={!searching} />
      {searching && capabilities.search && <InplaceSearch kind="video" wide={wide} onClose={() => setSearching(false)} onOpenVideo={(v, list, kw) => push({ kind: "feed", videoIds: list.map((x) => x.id), videoSources: list.map((x) => x.sourceId ? { id: x.sourceId, name: x.sourceName ?? "" } : null), index: list.indexOf(v), title: kw ? tr("common.searchWithValue", kw) : tr("discover.searchCollections") })} />}
    </div>
  );
}

/* ================= 专题详情页 ================= */
export function TopicPage({ slug, name, onBack, wide }: { slug: string; name: string; onBack: () => void; wide: boolean }) {
  const { push } = useNavigationActions();
  const { lineEpoch, capabilities } = useSourceState();
  const { preferences, blockReason } = useContentPreferences();
  const filtering = !preferences.paused && (preferences.blockedTags.length > 0 || preferences.hideUntagged);
  const blockReasonRef = useRef(blockReason);
  blockReasonRef.current = blockReason;
  const filteringRef = useRef(filtering);
  filteringRef.current = filtering;
  const [searching, setSearching] = useState(false);
  const [introExpanded, setIntroExpanded] = useState(false);
  const [emptyStreak, setEmptyStreak] = useState(0);
  const introId = useId();
  const scrollRef = useRef<HTMLDivElement>(null);
  const sentinelRef = useRef<HTMLDivElement>(null);
  const [state, setState] = useState<{
    topic: TopicDetail["topic"] | null;
    related: TopicCard[];
    videos: VideoCard[];
    page: number;
    pages: number;
    total: number;
    loading: boolean;
    loadingMore: boolean;
    error: string;
  }>({ topic: null, related: [], videos: [], page: 0, pages: 1, total: 0, loading: true, loadingMore: false, error: "" });
  const sequence = useRef(0);
  const busy = useRef(false);
  const stateRef = useRef(state);
  stateRef.current = state;

  const load = useCallback(async (page = 1, reset = false) => {
    if (busy.current) return;
    busy.current = true;
    const token = reset ? ++sequence.current : sequence.current;
    if (reset) setEmptyStreak(0);
    setState(previous => reset
      ? { ...previous, topic: null, related: [], videos: [], page: 0, pages: 1, total: 0, loading: true, loadingMore: false, error: "" }
      : { ...previous, loading: false, loadingMore: true, error: "" });
    try {
      const data = await api.topic(slug, page, 20);
      if (token !== sequence.current) return;
      const incoming = data?.videos?.items ?? [];
      if (filteringRef.current && incoming.length > 0) {
        const visibleCount = incoming.filter(video => !blockReasonRef.current(video.tags)).length;
        setEmptyStreak(prev => (visibleCount > 0 ? 0 : (reset ? 1 : prev + 1)));
      } else {
        setEmptyStreak(0);
      }
      setState(previous => {
        const seen = new Set(reset ? [] : previous.videos.map(video => video.id));
        const videos = [...(reset ? [] : previous.videos), ...incoming.filter(video => !seen.has(video.id))];
        return {
          topic: data?.topic ?? previous.topic,
          related: data?.related ?? previous.related,
          videos,
          page: data?.videos?.pagination?.page ?? page,
          pages: Math.max(1, data?.videos?.pagination?.pages ?? page),
          total: Math.max(videos.length, data?.videos?.pagination?.total ?? videos.length),
          loading: false,
          loadingMore: false,
          error: "",
        };
      });
    } catch (error) {
      if (token === sequence.current) {
        setState(previous => ({
          ...previous,
          loading: false,
          loadingMore: false,
          error: error instanceof Error ? error.message : tr("common.failedToLoadPleaseRetry"),
        }));
      }
    } finally {
      if (token === sequence.current) busy.current = false;
    }
  }, [slug, lineEpoch]);

  const loadMore = () => {
    const current = stateRef.current;
    if (current.loading || current.loadingMore || current.page >= current.pages) return;
    void load(current.page + 1);
  };

  useEffect(() => {
    busy.current = false;
    setIntroExpanded(false);
    setSearching(false);
    void load(1, true);
    return () => { sequence.current++; busy.current = false; };
  }, [load]);

  const { topic, related, videos, page, pages, total, loading, loadingMore, error } = state;
  const hasMore = page < pages;
  useEffect(() => { setEmptyStreak(0); }, [filtering, preferences.blockedTags, preferences.hideUntagged]);
  const autoLoadPaused = filtering && emptyStreak >= AUTO_LOAD_EMPTY_PAGE_LIMIT;

  useAutoLoadMore({
    scrollRef,
    sentinelRef,
    enabled: !loading && !loadingMore && !error && hasMore && !autoLoadPaused,
    watchKey: `${page}:${pages}:${videos.length}`,
    onLoadMore: loadMore,
    rootMargin: "260px",
  });
  useInplaceSearchShortcut(capabilities.search && !searching, () => setSearching(true), scrollRef);

  return (
    <div className="ios-page absolute inset-0 bg-bg flex flex-col">
      <div className="ios-subpage-header shrink-0" style={{ paddingTop: "var(--sat, 0px)" }}>
        <div className="ios-subpage-bar">
          <Button aria-label={tr("common.back")} onClick={onBack} className="ios-nav-btn"><IBack size={20} /></Button>
          <span aria-hidden="true" className="w-9 h-9 rounded-[12px] bg-pc text-on-pc flex items-center justify-center shrink-0"><TopicIcon size={18} /></span>
          <div className="flex-1 min-w-0">
            <h1 className="text-[17px] font-bold text-on leading-tight truncate" title={topic?.title || name}>{topic?.title || name}</h1>
            <div className="text-[12px] text-mut leading-tight mt-0.5">{loading ? tr("common.loading") : tr("discover.loadedTitles", videos.length, total)}</div>
          </div>
          {capabilities.search && <Button onClick={() => setSearching(true)} aria-label={tr("common.search")} className="ios-nav-btn"><ISearch size={18} /></Button>}
        </div>
      </div>

      <div ref={scrollRef} className="flex-1 scroll-y pt-3.5 pb-8" aria-busy={loading}>
        {topic?.intro && <section className="mb-4" aria-label={tr("discover.collectionIntro")}>
          <p id={introId} className={`text-[13px] text-mut leading-relaxed break-words ${introExpanded ? "" : "clamp-3"}`}>{topic.intro}</p>
          <Button aria-expanded={introExpanded} aria-controls={introId} onClick={() => setIntroExpanded(value => !value)} className="mt-1 inline-flex items-center min-h-9 px-0 text-[12px] font-medium text-primary">{introExpanded ? tr("discover.collapseDescription") : tr("discover.expandDescription")}</Button>
        </section>}
        {related.length > 0 && (
          <div className="mb-5">
            <h2 className="text-[13.5px] font-bold text-on/90 mb-2.5">{tr("discover.relatedCollections")}</h2>
            <HorizontalShelf bleed={false} label={tr("discover.relatedCollections")} itemCount={related.length} railClassName="gap-3">
              {related.map((r, index) => (
                <Button key={r.id} onClick={() => push({ kind: "topic", slug: r.slug, name: r.title })}
                  className="ios-topic-card w-[156px] shrink-0 text-left snap-start pressable">
                  <div className="relative w-full" style={{ paddingTop: "56.25%" }}>
                    <Img src={r.cover} fallbacks={r.cover_fallbacks} fetchPriority={index >= 4 ? "low" : undefined} />
                    <div className="absolute inset-0 bg-gradient-to-t from-black/65 via-transparent to-transparent" />
                    <span className="absolute bottom-1.5 left-2 inline-flex items-center h-5 px-2 rounded-full bg-black/62 border border-white/15 text-[11px] font-semibold text-white/95 tabular-nums">{tr("discover.titles", r.video_count ?? 0)}</span>
                  </div>
                  <div className="px-2.5 py-2">
                    <div className="text-[12.5px] font-semibold text-on clamp-1 leading-snug">{r.title}</div>
                  </div>
                </Button>
              ))}
            </HorizontalShelf>
          </div>
        )}

        {loading && !videos.length ? (
          <PosterGridSkeleton count={wide ? 10 : 6} wide={wide} />
        ) : error && !videos.length ? (
          <Empty icon={<TopicIcon size={26} />} title={tr("common.loadFailed")} sub={error} action={tr("common.retry")} onAction={() => void load(1, true)}>
            <ErrorRecoveryActions variant="surface" error={error} onRetry={() => void load(1, true)} className="mt-3" />
          </Empty>
        ) : videos.length ? (
          <Masonry videos={videos} scopeKey={slug} wide={wide} onOpen={(v, visible) => push({ kind: "feed", videoIds: visible.map((x) => x.id), videoSources: visible.map((x) => x.sourceId ? { id: x.sourceId, name: x.sourceName ?? "" } : null), index: visible.indexOf(v), title: topic?.title || name })} />
        ) : (
          <Empty icon={<TopicIcon size={26} />} title={tr("category.noContent")} action={tr("common.refresh")} onAction={() => void load(1, true)} />
        )}
        {error && videos.length > 0 && <div role="alert" className="mt-3 flex flex-wrap items-center justify-center gap-2 text-[13px] text-danger">
          <span className="min-w-0 break-words">{tr("discover.failedToLoadMore", error)}</span>
          <Button disabled={loadingMore} onClick={loadMore} className="px-3 text-primary">{tr("common.retry")}</Button>
        </div>}
        {loadingMore && <div className="flex justify-center py-3"><Loader label={tr("discover.loadingMoreCollectionVideos")} className="w-6 h-6" /></div>}
        {!loading && !loadingMore && !error && hasMore && autoLoadPaused && <Button variant="secondary" onClick={() => { setEmptyStreak(0); loadMore(); }} className="mt-3 w-full text-[13px]">{tr("discover.loadMore", videos.length, total)}</Button>}
        {!loading && !loadingMore && !hasMore && videos.length > 0 && <div className="py-3 text-center text-[12px] text-dim">{tr("discover.allTitlesLoaded", total)}</div>}
        <div ref={sentinelRef} className="h-6" aria-hidden="true" />
        {wide && <div className="h-2" />}
      </div>
      <ScrollEdgeButtons target={scrollRef} inset="page" active={!searching} />
      {searching && capabilities.search && <InplaceSearch kind="video" wide={wide} onClose={() => setSearching(false)} onOpenVideo={(v, list, kw) => push({ kind: "feed", videoIds: list.map((x) => x.id), videoSources: list.map((x) => x.sourceId ? { id: x.sourceId, name: x.sourceName ?? "" } : null), index: list.indexOf(v), title: kw ? tr("common.searchWithValue", kw) : tr("common.search") })} />}
    </div>
  );
}

/* ================= 标签聚合页 ================= */
const TAG_PIN_HOLD_MS = 600;
const TAG_PIN_MOVE_PX = 10;

/** A tag chip that opens on tap and toggles its pinned state on a deliberate hold (or single tap in manage mode). */
const TagPinChip = memo(function TagPinChip({ name, hotScore, pinned, board = false, editing = false, onOpen, onTogglePin }: {
  name: string; hotScore?: number; pinned: boolean; board?: boolean; editing?: boolean;
  /** Passed by TagsPage to invalidate memoization on locale switches. */
  locale: string;
  onOpen: (name: string) => void; onTogglePin: (name: string) => void;
}) {
  const [pressing, setPressing] = useState(false);
  const timer = useRef<number | null>(null);
  const origin = useRef<{ x: number; y: number } | null>(null);
  const longPressed = useRef(false);
  const suppressClick = useRef(false);

  const clearTimer = useCallback(() => {
    if (timer.current !== null) {
      window.clearTimeout(timer.current);
      timer.current = null;
    }
  }, []);
  const cancelHold = useCallback(() => {
    clearTimer();
    origin.current = null;
    setPressing(false);
  }, [clearTimer]);

  useEffect(() => () => clearTimer(), [clearTimer]);

  const pointerDown = (event: ReactPointerEvent<HTMLButtonElement>) => {
    if (editing) return;
    if (event.pointerType === "mouse" && event.button !== 0) return;
    clearTimer();
    longPressed.current = false;
    suppressClick.current = false;
    origin.current = { x: event.clientX, y: event.clientY };
    setPressing(true);
    timer.current = window.setTimeout(() => {
      timer.current = null;
      longPressed.current = true;
      suppressClick.current = true;
      origin.current = null;
      setPressing(false);
      triggerHaptic("medium");
      onTogglePin(name);
    }, TAG_PIN_HOLD_MS);
  };
  const pointerMove = (event: ReactPointerEvent<HTMLButtonElement>) => {
    if (longPressed.current || !origin.current) return;
    if (Math.hypot(event.clientX - origin.current.x, event.clientY - origin.current.y) > TAG_PIN_MOVE_PX) cancelHold();
  };
  const pointerUp = () => {
    clearTimer();
    origin.current = null;
    setPressing(false);
  };
  const pointerCancel = () => {
    cancelHold();
    longPressed.current = false;
    suppressClick.current = false;
  };
  const click = (event: ReactMouseEvent<HTMLButtonElement>) => {
    if (editing) {
      triggerHaptic("tap");
      onTogglePin(name);
      return;
    }
    if (suppressClick.current) {
      suppressClick.current = false;
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    onOpen(name);
  };

  const useMobileHold = isMobile && !editing;
  const chipButton = <Button type="button"
    aria-pressed={editing ? pinned : undefined}
    aria-label={editing
      ? `${pinned ? tr("discover.unpinThisTag") : tr("discover.pinThisTag")}: ${name}`
      : isMobile ? (pinned ? tr("discover.longPressToUnpin", name) : tr("discover.longPressToPin", name)) : name}
    data-tag-name={name} data-pinned={pinned ? "true" : undefined} data-pin-surface={board ? "board" : "group"} data-pressing={pressing ? "true" : undefined}
    onPointerDown={useMobileHold ? pointerDown : undefined} onPointerMove={useMobileHold ? pointerMove : undefined}
    onPointerUp={useMobileHold ? pointerUp : undefined} onPointerCancel={useMobileHold ? pointerCancel : undefined}
    onPointerLeave={useMobileHold ? cancelHold : undefined} onClick={click} onContextMenu={event => {
      event.preventDefault();
      if (!isMobile) onTogglePin(name);
    }}
    className="ios-filter-pill tag-pin-pill max-w-full min-w-0 gap-1.5 text-left">
    {editing && (pinned ? <IPinF size={12} aria-hidden="true" className="shrink-0 text-primary" /> : <IPin size={12} aria-hidden="true" className="shrink-0 text-mut" />)}
    <span className="min-w-0 whitespace-normal break-words text-on/95">{name}</span>
    {!!hotScore && <span aria-label={tr("discover.heat", fmt(hotScore))} className="shrink-0 inline-flex items-center gap-0.5 text-[11.5px] font-medium text-dim tabular-nums"><IFireF size={11} className="text-primary/85" />{fmt(hotScore)}</span>}
  </Button>;

  if (isMobile || editing) return chipButton;

  const pinActionLabel = pinned ? tr("discover.unpinThisTag") : tr("discover.pinThisTag");
  return (
    <span className="group/chip relative inline-flex max-w-full">
      {chipButton}
      <button
        type="button"
        aria-label={`${pinActionLabel}: ${name}`}
        title={pinActionLabel}
        aria-pressed={pinned}
        onClick={(event) => {
          event.stopPropagation();
          onTogglePin(name);
        }}
        className={`ios-history-chip-remove z-[1] cursor-pointer opacity-0 pointer-events-none transition-opacity duration-150 group-hover/chip:opacity-100 group-hover/chip:pointer-events-auto group-focus-within/chip:opacity-100 group-focus-within/chip:pointer-events-auto focus-visible:opacity-100 focus-visible:pointer-events-auto focus-visible:outline-2 focus-visible:outline-[var(--p-primary)] focus-visible:outline-offset-2 ${pinned ? "bg-primary text-on-primary border-transparent hover:opacity-90" : ""}`}
      >
        {pinned ? <IPinF size={11} /> : <IPin size={11} />}
      </button>
    </span>
  );
});

export function TagsPage({ onBack, wide }: { onBack: () => void; wide: boolean }) {
  const locale = useLocale();
  const { push } = useNavigationActions();
  const toast = useToast();
  const { lineEpoch, activeSource, sourceStateStatus, capabilities } = useSourceState();
  const { preferences, isTagPinned, togglePinnedTag } = useContentPreferences();
  const pinnedTags = preferences.pinnedTags;
  const pinnedCountRef = useRef(pinnedTags.length);
  pinnedCountRef.current = pinnedTags.length;
  const [searching, setSearching] = useState(false);
  const [pinEditing, setPinEditing] = useState(false);
  const [filterQuery, setFilterQuery] = useState("");
  const filterInputRef = useRef<HTMLInputElement>(null);
  const scrollRef = useRef<HTMLDivElement>(null);
  const cacheKey = `${activeSource?.id ?? "default"}:${lineEpoch}`;
  useEffect(() => { setFilterQuery(""); setPinEditing(false); }, [cacheKey]);
  const sourceReady = sourceStateStatus !== "loading";
  const [state, setState] = useState<{ key: string; groups: TagGroup[] | null; loading: boolean; error: string }>(() => {
    const cached = sourceReady ? peekTagDirectory(cacheKey) : null;
    return { key: cacheKey, groups: cached, loading: cached === null, error: "" };
  });
  const sequence = useRef(0);
  const busy = useRef(false);

  const load = useCallback(async (force = false) => {
    if (!sourceReady) return;
    if (busy.current && !force) return;
    busy.current = true;
    const token = ++sequence.current;
    const cached = force ? null : peekTagDirectory(cacheKey);
    if (!force && cached !== null) {
      setState({ key: cacheKey, groups: cached, loading: false, error: "" });
      busy.current = false;
      return;
    }
    setState(previous => {
      const existing = previous.key === cacheKey ? previous.groups : cached;
      return { key: cacheKey, groups: existing, loading: true, error: "" };
    });
    try {
      const categories = await loadTagDirectory(cacheKey, {
        force,
        postsEnabled: capabilities.posts,
        fallbackLabel: tr("discover.hotTags"),
      });
      if (token === sequence.current) {
        setState({ key: cacheKey, groups: categories, loading: false, error: "" });
      }
    } catch (error) {
      if (token === sequence.current) {
        const message = error instanceof Error ? error.message : tr("discover.failedToLoadTagsPleaseRetry");
        setState(previous => {
          const existing = previous.key === cacheKey ? previous.groups : null;
          return { key: cacheKey, groups: existing, loading: false, error: message };
        });
      }
    } finally {
      if (token === sequence.current) busy.current = false;
    }
  }, [cacheKey, capabilities.posts, sourceReady]);

  useEffect(() => {
    if (!sourceReady) return;
    busy.current = false;
    void load(false);
    return () => { sequence.current++; busy.current = false; };
  }, [load, sourceReady]);

  const groups = useMemo(() => (state.key === cacheKey && state.groups ? state.groups : []), [cacheKey, state.groups, state.key]);
  const loading = !sourceReady || state.loading;
  const err = state.key === cacheKey ? state.error : "";

  const refresh = useCallback(async () => {
    await load(true);
  }, [load]);

  const totalTags = groups.reduce((sum, g) => sum + (g.tags?.length || 0), 0);
  const deferredFilterQuery = useDeferredValue(filterQuery);
  const normalizedFilter = deferredFilterQuery.trim().toLowerCase();
  const filterTokens = useMemo(
    () => (normalizedFilter ? normalizedFilter.split(/\s+/).filter(Boolean) : []),
    [normalizedFilter],
  );
  const filterActive = filterTokens.length > 0;
  const filteredGroups = useMemo(() => {
    if (!filterActive) return groups;
    const matched: TagGroup[] = [];
    for (const group of groups) {
      const groupName = group.name.toLowerCase();
      const tags = group.tags.filter((tag) => {
        const haystack = `${tag.name.toLowerCase()} ${groupName}`;
        return filterTokens.every((token) => haystack.includes(token));
      });
      if (tags.length > 0) matched.push({ ...group, tags });
    }
    return matched;
  }, [filterActive, filterTokens, groups]);
  const matchedTagCount = useMemo(
    () => filteredGroups.reduce((sum, group) => sum + group.tags.length, 0),
    [filteredGroups],
  );
  const openTag = useCallback((tagName: string) => {
    push({ kind: "tag", tag: tagName, name: tagName });
  }, [push]);
  const togglePin = useCallback((name: string) => {
    const currentlyPinned = isTagPinned(name);
    if (!currentlyPinned && pinnedCountRef.current >= MAX_PINNED_TAGS) {
      toast(tr("discover.upToPinnedTags", MAX_PINNED_TAGS), "info", ACTION_TOAST_SLOT);
      return;
    }
    togglePinnedTag(name);
    toast(currentlyPinned ? tr("discover.unpinned", name) : tr("discover.pinned", name), currentlyPinned ? "info" : "ok", ACTION_TOAST_SLOT);
  }, [isTagPinned, toast, togglePinnedTag]);
  useInplaceSearchShortcut(capabilities.search && !searching, () => setSearching(true), scrollRef);

  return (
    <div className="ios-page absolute inset-0 bg-bg flex flex-col">
      <div className="ios-subpage-header shrink-0" style={{ paddingTop: "var(--sat, 0px)" }}>
        <div className="ios-subpage-bar">
          <Button aria-label={tr("common.back")} onClick={onBack} className="ios-nav-btn"><IBack size={20} /></Button>
          <span className="w-9 h-9 rounded-[12px] bg-pc text-on-pc flex items-center justify-center shrink-0"><TagIcon size={18} /></span>
          <div className="flex-1 min-w-0">
            <h1 className="text-[17px] font-bold text-on leading-tight">{tr("common.tags")}</h1>
            <div className="text-[12px] text-mut leading-tight mt-0.5">{loading && !groups.length ? tr("common.loading") : tr("discover.tagsGroups", totalTags, groups.length)}</div>
          </div>
          {capabilities.search && <Button onClick={() => setSearching(true)} aria-label={tr("common.search")} className="ios-nav-btn"><ISearch size={18} /></Button>}
          <Button aria-label={tr("common.refresh")} disabled={loading} aria-busy={loading} onClick={() => void refresh()} className="ios-nav-btn">{loading ? <Loader className="w-4 h-4" /> : <IRefresh size={18} />}</Button>
        </div>
      </div>

      <div ref={scrollRef} className="flex-1 scroll-y pt-3.5 pb-8" aria-busy={loading}>
        {groups.length > 0 && <RefreshStatus loading={loading} error={err} onRetry={() => void refresh()} />}
        {groups.length > 0 && (
          <div className="mb-3.5">
            <LocalSearchInput
              ref={filterInputRef}
              value={filterQuery}
              onChange={setFilterQuery}
              placeholder={tr("discover.filterTagsPending")}
              ariaLabel={tr("discover.filterTags")}
              clearLabel={tr("common.clearFilter")}
              data-tags-filter=""
            />
            {filterActive && filteredGroups.length > 0 && (
              <p role="status" className="mt-1.5 text-[12px] text-mut tabular-nums">
                {tr("discover.matchedTags", matchedTagCount, totalTags)}
              </p>
            )}
          </div>
        )}
        {groups.length > 0 && filterActive && pinEditing && (
          <div className="mb-3 flex items-center justify-between gap-2 px-1">
            <span className="text-[12.5px] font-semibold text-primary">{tr("discover.pinnedTags")}</span>
            <Button type="button" onClick={() => setPinEditing(false)}
              className="min-h-11 px-3 rounded-full text-[12.5px] font-semibold text-primary pressable">
              {tr("common.done")}
            </Button>
          </div>
        )}
        {groups.length > 0 && !filterActive && <Surface data-pin-board className="mb-3.5 rounded-[22px] bg-s1 p-4 a-rise" aria-label={tr("discover.pinnedTags")}>
          <div className="flex items-center justify-between gap-2">
            <h2 className="flex items-center gap-1.5 text-[14.5px] font-bold text-on"><IPin size={15} className="text-primary" />{tr("discover.pinnedTags")}</h2>
            <div className="flex items-center gap-2 shrink-0">
              <span className="text-[12px] text-dim tabular-nums" aria-live="polite">{tr("discover.count", pinnedTags.length)}</span>
              <Button type="button" aria-pressed={pinEditing} onClick={() => setPinEditing(v => !v)}
                className="min-h-11 px-2.5 -mr-1.5 inline-flex items-center rounded-full text-[12.5px] font-semibold text-primary pressable">
                {pinEditing ? tr("common.done") : tr("account.manage")}
              </Button>
            </div>
          </div>
          <p className="mt-1 text-[12px] leading-relaxed text-mut">
            {!isMobile
              ? tr("content.desktopPinTagHint")
              : pinnedTags.length ? tr("discover.longPressATagToPin") : tr("discover.longPressATagBelowTo")}
          </p>
          {pinnedTags.length > 0 && <div className="mt-3 flex flex-wrap gap-2">
            {pinnedTags.map(name => <TagPinChip key={name} name={name} pinned board editing={pinEditing} locale={locale} onOpen={openTag} onTogglePin={togglePin} />)}
          </div>}
        </Surface>}
        {loading && !groups.length ? (
          <div className="flex justify-center py-12"><Loader className="w-8 h-8" /></div>
        ) : err && !groups.length ? (
          <Empty icon={<TagIcon size={26} />} title={tr("discover.failedToLoadTags")} sub={err} action={tr("common.retry")} onAction={() => void refresh()}>
            <ErrorRecoveryActions variant="surface" error={err} onRetry={() => void refresh()} className="mt-3" />
          </Empty>
        ) : groups.length ? (
          filterActive && filteredGroups.length === 0 ? (
            <Empty
              icon={<TagIcon size={26} />}
              title={tr("discover.noMatchingTagsFound")}
              action={tr("common.clearFilter")}
              onAction={() => { setFilterQuery(""); filterInputRef.current?.focus(); }}
            />
          ) : (
            <div className={wide && filteredGroups.length > 1
              ? (filteredGroups.length === 2 ? "columns-1 md:columns-2 gap-4" : "columns-1 md:columns-2 xl:columns-3 gap-4")
              : "grid gap-3.5 grid-cols-1"}>{filteredGroups.map((g) => (
              <Surface key={g.name} className={`rounded-[22px] bg-s1 p-4 a-rise ${wide && filteredGroups.length > 1 ? "break-inside-avoid mb-4" : ""}`}>
                <div className="flex items-baseline justify-between gap-2 mb-3">
                  <h2 className="text-[14.5px] font-bold text-on">{g.name}</h2>
                  <span className="text-[12px] text-dim tabular-nums">{tr("discover.count", g.tags?.length || 0)}</span>
                </div>
                <div className="flex flex-wrap gap-2">
                  {g.tags.map((t) => (
                    <TagPinChip key={`${g.name}:${t.id}`} name={t.name} hotScore={t.hot_score} pinned={isTagPinned(t.name)} editing={pinEditing}
                      locale={locale} onOpen={openTag} onTogglePin={togglePin} />
                  ))}
                </div>
              </Surface>
            ))}</div>
          )
        ) : (
          <Empty icon={<TagIcon size={26} />} title={tr("discover.noTags")} action={tr("common.refresh")} onAction={() => void refresh()} />
        )}
        {wide && <div className="h-2" />}
      </div>
      <ScrollEdgeButtons target={scrollRef} inset="page" active={!searching} />
      {searching && capabilities.search && <InplaceSearch kind="video" wide={wide} onClose={() => setSearching(false)} onOpenVideo={(v, list, kw) => push({ kind: "feed", videoIds: list.map((x) => x.id), videoSources: list.map((x) => x.sourceId ? { id: x.sourceId, name: x.sourceName ?? "" } : null), index: list.indexOf(v), title: kw ? tr("common.searchWithValue", kw) : tr("discover.searchTags") })} />}
    </div>
  );
}

/* ================= 标签视频页 ================= */
export function TagPage({ tag, name, onBack, wide }: { tag: string; name: string; onBack: () => void; wide: boolean }) {
  const locale = useLocale();
  const { push } = useNavigationActions();
  const toast = useToast();
  const { lineEpoch, capabilities, activeSource } = useSourceState();
  const { preferences, storageError, isTagBlocked, blockTags, unblockTag, blockReason, isTagPinned, togglePinnedTag } = useContentPreferences();
  const filtering = !preferences.paused && (preferences.blockedTags.length > 0 || preferences.hideUntagged);
  const blockReasonRef = useRef(blockReason);
  blockReasonRef.current = blockReason;
  const filteringRef = useRef(filtering);
  filteringRef.current = filtering;
  const tagBlocked = isTagBlocked(name);
  const tagPinned = isTagPinned(name);
  const cannotAdd = !name.trim() || name.trim().length > MAX_TAG_LENGTH || preferences.blockedTags.length >= MAX_BLOCKED_TAGS;
  const [videos, setVideos] = useState<VideoCard[]>([]);
  const [metricSort, setMetricSort] = useState<VideoSortMetric>("default");
  const [metricDirection, setMetricDirection] = useState<VideoSortDirection>("desc");
  // Server list sorts (catalog.sorts): when the source declares them, the tag
  // page offers them in place of the local metric menu (Category.tsx pattern).
  const listSorts = useMemo<ServerSortOption[]>(
    () => (activeSource?.catalog?.sorts ?? []).map((sort) => resolveCatalogSortTab(sort, tr)).filter((tab) => tab.key),
    [activeSource?.catalog?.sorts, locale],
  );
  const hasListSorts = listSorts.length > 0;
  const defaultOrderSort = hasListSorts ? catalogSortDefaultKey(activeSource?.catalog?.sorts) : "";
  const [orderSort, setOrderSort] = useState(defaultOrderSort);
  // The video loaders read the current server sort through these refs so they
  // always see the latest key without re-creating the load callbacks.
  const orderSortRef = useRef(orderSort);
  const hasListSortsRef = useRef(hasListSorts);
  orderSortRef.current = orderSort;
  hasListSortsRef.current = hasListSorts;
  const [workStatus, setWorkStatus] = useState<WorkStatus>("all");
  const [metricVisible, setMetricVisible] = useState(20);
  const [allVideosLoaded, setAllVideosLoaded] = useState(false);
  const metricLoaded = useRef(false);
  const [posts, setPosts] = useState<Post[]>([]);
  const [videoPage, setVideoPage] = useState(0);
  const [postPage, setPostPage] = useState(0);
  const [videoPages, setVideoPages] = useState(1);
  const [postPages, setPostPages] = useState(1);
  const [videoTotal, setVideoTotal] = useState(0);
  const [postTotal, setPostTotal] = useState(0);
  const [videoLoading, setVideoLoading] = useState(true);
  const [postLoading, setPostLoading] = useState(true);
  const [videoErr, setVideoErr] = useState("");
  const [postErr, setPostErr] = useState("");
  const [videoEmptyStreak, setVideoEmptyStreak] = useState(0);
  const [postEmptyStreak, setPostEmptyStreak] = useState(0);
  const [loadedVideoTag, setLoadedVideoTag] = useState("");
  const [loadedPostTag, setLoadedPostTag] = useState("");
  const busy = useRef({ video: false, post: false });
  const allVideosLoading = useRef(false);
  const sequence = useRef({ video: 0, post: 0 });
  const videoSentinel = useRef<HTMLDivElement>(null);
  const postSentinel = useRef<HTMLDivElement>(null);
  const scrollContainer = useRef<HTMLDivElement>(null);
  const currentVideos = loadedVideoTag === tag;
  const currentPosts = loadedPostTag === tag;
  const statusCounts = useMemo(() => allVideosLoaded ? {
    ongoing: videos.filter(video => !video.is_finished).length,
    finished: videos.filter(video => video.is_finished).length,
  } : null, [allVideosLoaded, videos]);
  const statusVideos = useMemo(
    () => workStatus === "all" ? videos : videos.filter(video => workStatus === "finished" ? video.is_finished : !video.is_finished),
    [videos, workStatus],
  );
  const sortedVideos = useMemo(
    () => currentVideos ? sortVideosByMetric(statusVideos, metricSort, metricDirection) : [],
    [currentVideos, statusVideos, metricSort, metricDirection],
  );
  const localPaging = allVideosLoaded || metricSort !== "default" || workStatus !== "all";
  const visibleVideos = localPaging ? sortedVideos.slice(0, metricVisible) : sortedVideos;
  const visiblePosts = currentPosts ? posts : [];
  const handleOpenPost = useCallback((id: number) => push({ kind: "post", id }), [push]);

  const loadAllVideos = async () => {
    if (allVideosLoading.current) return;
    allVideosLoading.current = true;
    busy.current.video = true;
    const token = ++sequence.current.video;
    setVideoLoading(true);
    setVideoErr("");
    setVideoEmptyStreak(0);
    setMetricVisible(20);
    let all: VideoCard[] = [];
    let totalPages = 1;
    let requestedPages = 1;
    const fetchTagVideos = async (pageNum: number, pageSize: number) => {
      const serverSort = hasListSortsRef.current ? orderSortRef.current : "";
      try {
        return serverSort
          ? await api.aggregateTagVideos(tag, pageNum, pageSize, serverSort)
          : await api.aggregateTagVideos(tag, pageNum, pageSize);
      } catch (error) {
        const msg = error instanceof Error ? error.message : String(error ?? "");
        if ((error as { code?: string } | null)?.code === "SRC_UNSUPPORTED" || /\bSRC_UNSUPPORTED\b|未实现|unimplemented|not implemented/i.test(msg)) {
          return api.aggregateSearch(name, pageNum, pageSize, "video");
        }
        throw error;
      }
    };
    try {
      const first = await fetchTagVideos(1, TAG_METRIC_PAGE_SIZE);
      if (sequence.current.video !== token) return;
      totalPages = Math.max(1, first?.pagination?.pages || 1);
      requestedPages = Math.min(totalPages, TAG_METRIC_MAX_PAGES);
      all = first?.items ?? [];
      for (let start = 2; start <= requestedPages; start += 4) {
        const batch: Promise<Awaited<ReturnType<typeof api.aggregateTagVideos>>>[] = [];
        for (let p = start; p < Math.min(start + 4, requestedPages + 1); p += 1) {
          batch.push(fetchTagVideos(p, TAG_METRIC_PAGE_SIZE));
        }
        const results = await Promise.all(batch);
        if (sequence.current.video !== token) return;
        for (const result of results) all.push(...(result?.items ?? []));
      }
      if (sequence.current.video !== token) return;
      const seen = new Set<string>();
      const unique = all.filter(item => { const k = aggregateDedupeKey(item); return !seen.has(k) && !!seen.add(k); });
      setVideos(unique);
      setLoadedVideoTag(tag);
      setVideoPage(requestedPages);
      setVideoPages(totalPages);
      setVideoTotal(first?.pagination?.total || unique.length);
      metricLoaded.current = true;
      setAllVideosLoaded(true);
    } catch (error) {
      if (sequence.current.video !== token) return;
      if (all.length) {
        const seen = new Set<string>();
        setVideos(all.filter(item => { const k = aggregateDedupeKey(item); return !seen.has(k) && !!seen.add(k); }));
        setLoadedVideoTag(tag);
        setVideoPage(requestedPages);
        setVideoPages(totalPages);
      }
      const message = error instanceof Error ? error.message : tr("common.failedToLoadPleaseRetry");
      setVideoErr(message);
      setAllVideosLoaded(false);
    } finally {
      if (sequence.current.video === token) {
        allVideosLoading.current = false;
        busy.current.video = false;
        setVideoLoading(false);
      }
    }
  };

  const load = useCallback(async (kind: "video" | "post", next: number, reset = false) => {
    if (busy.current[kind] && !reset) return;
    busy.current[kind] = true;
    const token = ++sequence.current[kind];
    if (kind === "video") { setVideoLoading(true); setVideoErr(""); if (reset) setVideoEmptyStreak(0); }
    else { setPostLoading(true); setPostErr(""); if (reset) setPostEmptyStreak(0); }
    try {
      if (kind === "video") {
        let result;
        try {
          const serverSort = hasListSortsRef.current ? orderSortRef.current : "";
          result = serverSort
            ? await api.aggregateTagVideos(tag, next, 20, serverSort)
            : await api.aggregateTagVideos(tag, next, 20);
        } catch (error) {
          const msg = error instanceof Error ? error.message : String(error ?? "");
          if ((error as { code?: string } | null)?.code === "SRC_UNSUPPORTED" || /\bSRC_UNSUPPORTED\b|未实现|unimplemented|not implemented/i.test(msg)) {
            result = await api.aggregateSearch(name, next, 20, "video");
          } else {
            throw error;
          }
        }
        if (sequence.current.video !== token) return;
        if (next === 1) processAggregateStatuses(result?.sources);
        if (aggregateAllFailed(result?.sources)) {
          throw new Error(aggregateFirstError(result?.sources) || tr("common.failedToLoadPleaseRetry"));
        }
        const incoming = result?.items ?? [];
        setVideos(previous => {
          const base = reset ? [] : previous;
          const seen = new Set(base.map(item => aggregateDedupeKey(item)));
          return [...base, ...incoming.filter(item => !seen.has(aggregateDedupeKey(item)))];
        });
        if (filteringRef.current && incoming.length > 0) {
          const visibleCount = incoming.filter(item => !blockReasonRef.current(item.tags)).length;
          setVideoEmptyStreak(prev => (visibleCount > 0 ? 0 : (reset ? 1 : prev + 1)));
        } else {
          setVideoEmptyStreak(0);
        }
        setLoadedVideoTag(tag); setVideoPage(next); setVideoPages(result?.pagination?.pages || next); setVideoTotal(result?.pagination?.total || 0);
      } else {
        const result = await api.postTag(name, next, 20);
        if (sequence.current.post !== token) return;
        const incoming = result?.items ?? [];
        setPosts(previous => {
          const base = reset ? [] : previous;
          const seen = new Set(base.map(item => item.id));
          return [...base, ...incoming.filter(item => !seen.has(item.id))];
        });
        if (filteringRef.current && incoming.length > 0) {
          const visibleCount = incoming.filter(item => !blockReasonRef.current(item.tags)).length;
          setPostEmptyStreak(prev => (visibleCount > 0 ? 0 : (reset ? 1 : prev + 1)));
        } else {
          setPostEmptyStreak(0);
        }
        setLoadedPostTag(tag); setPostPage(next); setPostPages(result?.pagination?.pages || next); setPostTotal(result?.pagination?.total || 0);
      }
    } catch (error) {
      if (sequence.current[kind] === token) {
        const message = error instanceof Error ? error.message : tr("common.failedToLoadPleaseRetry");
        if (kind === "video") setVideoErr(message); else setPostErr(message);
      }
    } finally {
      if (sequence.current[kind] === token) {
        busy.current[kind] = false;
        if (kind === "video") setVideoLoading(false); else setPostLoading(false);
      }
    }
  }, [tag, name]);
  const togglePin = useCallback(() => {
    if (!tagPinned && preferences.pinnedTags.length >= MAX_PINNED_TAGS) {
      toast(tr("discover.upToPinnedTags", MAX_PINNED_TAGS), "info", ACTION_TOAST_SLOT);
      return;
    }
    togglePinnedTag(name);
    toast(tagPinned ? tr("discover.unpinned", name) : tr("discover.pinned", name), tagPinned ? "info" : "ok", ACTION_TOAST_SLOT);
  }, [name, preferences.pinnedTags.length, tagPinned, toast, togglePinnedTag]);
  const changeMetricSort = (value: VideoSortMetric, direction: VideoSortDirection = "desc") => {
    if (value === metricSort && direction === metricDirection) return;
    if (scrollContainer.current) scrollContainer.current.scrollTop = 0;
    setMetricVisible(20);
    if (value === "default") {
      setMetricSort("default");
      setMetricDirection("desc");
      setMetricVisible(20);
      if (allVideosLoaded) return;
      metricLoaded.current = false;
      setVideos([]); setLoadedVideoTag(""); setVideoPage(0); setVideoPages(1); setVideoTotal(0);
      void load("video", 1, true);
      return;
    }
    const metricChanged = value !== metricSort;
    setMetricSort(value);
    setMetricDirection(direction);
    if (!metricChanged) return;
    if (allVideosLoaded) return;
    void loadAllVideos();
  };
  const changeOrderSort = (value: string) => {
    if (value === orderSort) return;
    if (scrollContainer.current) scrollContainer.current.scrollTop = 0;
    // The video loaders read the sort through this ref; sync it before the
    // state settles so the reload below already uses the new key.
    orderSortRef.current = value;
    setOrderSort(value);
    setVideoErr("");
    if (metricSort !== "default") {
      setMetricSort("default");
      setMetricDirection("desc");
      metricLoaded.current = false;
    }
    setVideos([]); setLoadedVideoTag(""); setVideoPage(0); setVideoPages(1); setVideoTotal(0);
    setAllVideosLoaded(false);
    setMetricVisible(20);
    allVideosLoading.current = false;
    if (workStatus !== "all") void loadAllVideos();
    else void load("video", 1, true);
  };
  const changeWorkStatus = (value: WorkStatus) => {
    if (value === workStatus) return;
    if (scrollContainer.current) scrollContainer.current.scrollTop = 0;
    setMetricVisible(20);
    setWorkStatus(value);
    if (value !== "all" && !allVideosLoaded) void loadAllVideos();
  };
  useEffect(() => {
    sequence.current.video++; sequence.current.post++;
    busy.current.video = false; busy.current.post = false;
    allVideosLoading.current = false;
    setVideos([]); setPosts([]); setLoadedVideoTag(""); setLoadedPostTag("");
    setMetricSort("default"); setMetricDirection("desc"); setWorkStatus("all"); setMetricVisible(20); metricLoaded.current = false; setAllVideosLoaded(false);
    setVideoPage(0); setPostPage(0); setVideoPages(1); setPostPages(1); setVideoTotal(0); setPostTotal(0);
    setVideoLoading(true); setPostLoading(capabilities.posts); setVideoErr(""); setPostErr("");
    setVideoEmptyStreak(0); setPostEmptyStreak(0);
    orderSortRef.current = defaultOrderSort;
    setOrderSort(defaultOrderSort);
    if (scrollContainer.current) scrollContainer.current.scrollTop = 0;
    void load("video", 1, true);
    if (capabilities.posts) void load("post", 1, true);
    else setLoadedPostTag(tag);
    return () => { sequence.current.video++; sequence.current.post++; busy.current.video = false; busy.current.post = false; };
  }, [load, tag, lineEpoch, capabilities.posts, defaultOrderSort]);
  useEffect(() => { setVideoEmptyStreak(0); setPostEmptyStreak(0); }, [filtering, preferences.blockedTags, preferences.hideUntagged]);
  const videoAutoLoadPaused = filtering && videoEmptyStreak >= AUTO_LOAD_EMPTY_PAGE_LIMIT;
  const postAutoLoadPaused = filtering && postEmptyStreak >= AUTO_LOAD_EMPTY_PAGE_LIMIT;
  useAutoLoadMore({
    scrollRef: scrollContainer,
    sentinelRef: videoSentinel,
    enabled: !videoErr && !videoLoading
      && (localPaging ? metricVisible < sortedVideos.length : videoPage < videoPages && !videoAutoLoadPaused),
    watchKey: `${videoPage}:${videoPages}:${videos.length}:${metricSort}:${metricDirection}:${workStatus}:${orderSort}:${metricVisible}:${allVideosLoaded}`,
    onLoadMore: () => {
      if (localPaging) {
        setMetricVisible(count => Math.min(count + 20, sortedVideos.length));
      } else {
        void load("video", videoPage + 1);
      }
    },
    rootMargin: "300px",
  });
  useAutoLoadMore({
    scrollRef: scrollContainer,
    sentinelRef: postSentinel,
    enabled: capabilities.posts && !postErr && !postLoading && postPage < postPages && !postAutoLoadPaused,
    watchKey: `${postPage}:${postPages}:${posts.length}`,
    onLoadMore: () => { void load("post", postPage + 1); },
    rootMargin: "300px",
  });

  const videoInitialLoading = (videoLoading && !videos.length) || (!currentVideos && !videoErr);
  const postInitialLoading = capabilities.posts && ((postLoading && !posts.length) || (!currentPosts && !postErr));
  const tagHeaderStatus = capabilities.posts
    ? (!(currentVideos || currentPosts) && (videoInitialLoading || postInitialLoading)
      ? tr("common.loading")
      : !(currentVideos || currentPosts)
        ? tr("common.loadFailed")
        : tr("discover.videosPosts", currentVideos ? sortedVideos.length : 0, currentPosts ? posts.length : 0))
    : (videoInitialLoading
      ? tr("common.loading")
      : videoErr && !videos.length
        ? tr("common.loadFailed")
        : tr("account.loadedTitles", sortedVideos.length, ""));

  return (
    <div className="ios-page absolute inset-0 bg-bg flex flex-col">
      <div className="ios-subpage-header shrink-0" style={{ paddingTop: "var(--sat, 0px)" }}>
        <div className="ios-subpage-bar">
          <Button aria-label={tr("common.back")} onClick={onBack} className="ios-nav-btn"><IBack size={20} /></Button>
          <span className="w-9 h-9 rounded-[12px] bg-pc text-on-pc flex items-center justify-center shrink-0"><TagIcon size={18} /></span>
          <div className="flex-1 min-w-0">
            <h1 className="text-[17px] font-bold text-on leading-tight truncate" title={name}>{name}</h1>
            <div role="status" data-tag-loaded-count className="text-[12px] text-mut leading-tight mt-0.5 tabular-nums">
              {tagHeaderStatus}
            </div>
          </div>
          <Button onClick={togglePin} aria-pressed={tagPinned} aria-label={tagPinned ? tr("discover.unpinThisTag") : tr("discover.pinThisTag")}
            title={tagPinned ? tr("discover.unpinThisTag") : tr("discover.pinThisTag")} className="tag-page-pin">
            <IPinF size={18} className="tag-page-pin-icon" />
          </Button>
        </div>
      </div>
      <div ref={scrollContainer} className="flex-1 scroll-y pt-3.5 pb-8" aria-busy={videoLoading || (capabilities.posts && (postLoading || !currentPosts)) || !currentVideos}>
        <Surface className="mb-4 rounded-[20px] px-3.5 py-2.5">
          <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-2">
            <p className="min-w-0 text-[13px] text-mut">{tagBlocked ? tr("discover.thisTagIsAlreadyBlocked") : tr("discover.tagFilterPreferences")}</p>
            <div className="flex items-center gap-2 ml-auto">
              <Button className="inline-flex items-center min-h-10 px-2.5 text-[12.5px] font-medium text-mut hover:text-on"
                onClick={() => push({ kind: "settings", section: "content" })}>{tr("common.manageBlockedTags")}</Button>
              <Button style={{ minBlockSize: 38 }} disabled={!tagBlocked && cannotAdd} aria-pressed={tagBlocked}
                onClick={() => tagBlocked ? unblockTag(name) : blockTags([name])}
                className={`inline-flex items-center justify-center rounded-(--r-ctl) px-3.5 text-[13px] font-semibold border ${tagBlocked ? "bg-pc text-on-pc border-transparent" : "bg-s1 text-on border-[var(--ios-edge)] shadow-xs"}`}>{tagBlocked ? tr("discover.unblockThisTag") : tr("discover.blockThisTag")}</Button>
            </div>
          </div>
          {preferences.paused && <p role="status" className="mt-2 text-[12px] text-mut">{tr("discover.blockingIsPausedNewTagsAre")}</p>}
          {!tagBlocked && cannotAdd && <p role="status" className="mt-2 text-[12px] text-mut">{name.trim().length > MAX_TAG_LENGTH ? tr("discover.tagIsTooLongManageIt") : tr("discover.reachedTheTagLimit", MAX_BLOCKED_TAGS)}</p>}
          {storageError && <p role="alert" className="mt-2 text-[13px] text-danger">{storageError}</p>}
        </Surface>
        {videoLoading && !visibleVideos.length && <PosterGridSkeleton count={wide ? 10 : 6} wide={wide} className="mb-6" />}
        {!visibleVideos.length && hasListSorts && !videoLoading && (currentVideos || Boolean(videoErr)) && (
          <div className="mb-3 flex items-center gap-2">
            <VideoSortMenu className="ml-auto" value={metricSort} direction={metricDirection} onChange={changeMetricSort}
              serverOptions={listSorts} serverValue={orderSort} onServerChange={changeOrderSort} />
          </div>
        )}
        {videoErr && !visibleVideos.length && (
          <Empty icon={<TagIcon size={26} />} title={tr("discover.failedToLoadVideos")} sub={videoErr} action={tr("common.retry")} onAction={() => void (localPaging ? loadAllVideos() : load("video", 1, true))}>
            <ErrorRecoveryActions variant="surface" error={videoErr} onRetry={() => void (localPaging ? loadAllVideos() : load("video", 1, true))} className="mt-3" />
          </Empty>
        )}
        {visibleVideos.length > 0 && <section className="mb-6">
          <div className="mb-3 flex items-center gap-2">
            <TagStatusMenu total={videoTotal} status={workStatus} counts={statusCounts} onChange={changeWorkStatus} />
            <VideoSortMenu className="ml-auto" value={metricSort} direction={metricDirection} onChange={changeMetricSort}
              serverOptions={hasListSorts ? listSorts : undefined} serverValue={orderSort} onServerChange={changeOrderSort} />
          </div>
          <Masonry videos={visibleVideos} scopeKey={`tag-video:${tag}:${metricSort}:${metricDirection}:${workStatus}${hasListSorts ? `:${orderSort}` : ""}`} wide={wide} onOpen={(v, visible) => push({ kind: "feed", videoIds: visible.map(x => x.id), videoSources: visible.map(x => x.sourceId ? { id: x.sourceId, name: x.sourceName ?? "" } : null), index: visible.indexOf(v), title: name })} />
        </section>}
        <div ref={videoSentinel} className="h-2" aria-hidden="true" />
        {videoErr && visibleVideos.length > 0 && <div role="status" className="flex flex-wrap items-center justify-center gap-2 py-2 text-[12px] text-mut"><span>{tr("discover.failedToLoadVideosWithValue", videoErr)}</span><Button onClick={() => void (localPaging ? loadAllVideos() : load("video", videoPage + 1))} className="px-3 text-primary">{tr("common.retry")}</Button></div>}
        {videoLoading && visibleVideos.length > 0 && <div className="flex justify-center py-3"><Loader className="w-6 h-6" /></div>}
        {metricSort === "default" && workStatus === "all" && !allVideosLoaded && !videoLoading && !videoErr && videoPage < videoPages && videoAutoLoadPaused && <Button variant="secondary" onClick={() => { setVideoEmptyStreak(0); void load("video", videoPage + 1); }} className="my-2 text-[13px]">{tr("discover.loadMoreVideos")}</Button>}

        {capabilities.posts && <>
          {postLoading && !visiblePosts.length && <PosterGridSkeleton count={wide ? 10 : 6} wide={wide} className="mb-6" />}
          {postErr && !visiblePosts.length && (
            <Empty icon={<TagIcon size={26} />} title={tr("discover.failedToLoadPosts")} sub={postErr} action={tr("common.retry")} onAction={() => void load("post", 1, true)}>
              <ErrorRecoveryActions variant="surface" error={postErr} onRetry={() => void load("post", 1, true)} className="mt-3" />
            </Empty>
          )}
          {visiblePosts.length > 0 && <section className="mb-6">
            <div className="mb-3 flex items-baseline gap-2">
              <h2 className="text-[15px] font-bold text-on">{tr("common.posts")}</h2>
              <span className="text-[12px] text-mut tabular-nums">{postTotal}</span>
            </div>
            <FilteredContent items={visiblePosts} scopeKey={`tag-post:${tag}`}>{shownPosts => (
              <VirtualMediaGrid
                items={shownPosts}
                wide={wide}
                scopeKey={`tag-post:${tag}`}
                getKey={(post) => post.id}
                renderItem={(post) => (
                  <MediaCard itemId={post.id} title={post.title} cover={post.cover} coverFallbacks={post.cover_fallbacks} coverRole="post" subtitle={post.tags?.slice(0, 2).join(" · ")} onOpenId={handleOpenPost} />
                )}
              />
            )}</FilteredContent>
          </section>}
          <div ref={postSentinel} className="h-2" aria-hidden="true" />
          {postErr && visiblePosts.length > 0 && <div role="status" className="flex flex-wrap items-center justify-center gap-2 py-2 text-[12px] text-mut"><span>{tr("discover.failedToLoadPostsWithValue", postErr)}</span><Button onClick={() => void load("post", postPage + 1)} className="px-3 text-primary">{tr("common.retry")}</Button></div>}
          {postLoading && visiblePosts.length > 0 && <div className="flex justify-center py-3"><Loader className="w-6 h-6" /></div>}
          {!postLoading && !postErr && postPage < postPages && postAutoLoadPaused && <Button variant="secondary" onClick={() => { setPostEmptyStreak(0); void load("post", postPage + 1); }} className="my-2 text-[13px]">{tr("discover.loadMorePosts")}</Button>}
        </>}
        {!videoLoading && (!capabilities.posts || !postLoading) && !videoErr && (!capabilities.posts || !postErr) && !visibleVideos.length && !visiblePosts.length && (
          <Empty icon={<TagIcon size={26} />} title={tr("discover.noContentUnderThisTag")}
            action={workStatus !== "all" ? tr("common.clearFilter") : tr("common.refresh")}
            onAction={() => {
              if (workStatus !== "all") changeWorkStatus("all");
              else { void load("video", 1, true); if (capabilities.posts) void load("post", 1, true); }
            }} />
        )}
      </div>
      <ScrollEdgeButtons target={scrollContainer} inset="page" />
    </div>
  );
}
