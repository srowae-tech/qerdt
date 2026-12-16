import { useCallback, useMemo, useRef, useState } from "react";
import { api } from "../../shared/api/api";
import type { Detail, Post } from "../../shared/api/types";
import { publishLoadedDetail } from "../../shared/model/favoriteDetailCache";
import { MAX_SECONDARY_CACHE, MAX_VIDEO_CACHE, setBoundedNumericRecord } from "./feedCache";

const RECENT_DETAIL_TTL_MS = 60_000;
const MAX_RECENT_DETAILS = 32;
let recentDetailGen = 0;
const recentDetails = new Map<string, { detail: Detail; loadedAt: number }>();
const sharedDetailRequests = new Map<string, Promise<Detail>>();

if (typeof window !== "undefined") {
  const resetRecentDetails = () => {
    recentDetailGen += 1;
    recentDetails.clear();
    sharedDetailRequests.clear();
  };
  window.addEventListener("hg:line-changed", resetRecentDetails);
  window.addEventListener("hg:proxy-changed", resetRecentDetails);
}

function rememberRecentDetail(key: string, detail: Detail): void {
  recentDetails.delete(key);
  recentDetails.set(key, { detail, loadedAt: Date.now() });
  while (recentDetails.size > MAX_RECENT_DETAILS) {
    const oldest = recentDetails.keys().next().value;
    if (oldest === undefined) break;
    recentDetails.delete(oldest);
  }
}

type Args = {
  videoIds: number[];
  videoSources?: ({ id: string; name: string } | null)[];
  mode: "home" | "context";
  kind: "video" | "post";
  activeSourceRev?: string;
  accountScope: string;
  accountGeneration?: number;
  lineEpoch: number;
  originEpoch?: number;
  filtering: boolean;
  revision: number;
  blockReason: (tags: readonly string[] | undefined) => string | null;
  checked: Record<string, boolean>;
  tagErrors: Record<string, string>;
};

/**
 * Detail/post reads shared by the feed and its panels.
 *
 * The cache key includes account scope and line epoch so a response from a
 * previous login or line can never be published into the current one.
 */
export function useFeedDetails({
  videoIds, videoSources, mode, kind, activeSourceRev = "", accountScope, accountGeneration = 0, lineEpoch, originEpoch = 0, filtering, revision,
  blockReason, checked, tagErrors,
}: Args) {
  const [details, setDetails] = useState<Record<number, Detail>>({});
  const detailsRef = useRef(details);
  detailsRef.current = details;
  const [posts, setPosts] = useState<Record<number, Post>>({});
  const postsRef = useRef(posts);
  postsRef.current = posts;
  // Lightweight per-key tags survive heavy Detail/Post eviction so effectiveVideoIds never shifts.
  const [tagsByKey, setTagsByKey] = useState<Record<string, readonly string[] | undefined>>({});
  const cacheScope = `${accountScope}:${originEpoch}`;
  const prevScopeRef = useRef(cacheScope);
  if (prevScopeRef.current !== cacheScope) {
    prevScopeRef.current = cacheScope;
    detailsRef.current = {};
    postsRef.current = {};
    setDetails({});
    setPosts({});
    setTagsByKey({});
  }

  const requestDetail = useCallback((id: number, options?: { force?: boolean }) => {
    const gen = recentDetailGen;
    const sharedKey = `${gen}:${activeSourceRev}:${accountScope}:${accountGeneration}:${lineEpoch}:${id}`;
    if (!options?.force) {
      const hit = recentDetails.get(sharedKey);
      if (hit && Date.now() - hit.loadedAt < RECENT_DETAIL_TTL_MS) {
        recentDetails.delete(sharedKey);
        recentDetails.set(sharedKey, hit);
        return Promise.resolve(hit.detail);
      }
      if (hit) recentDetails.delete(sharedKey);
      const existing = sharedDetailRequests.get(sharedKey);
      if (existing) return existing;
    }
    const request = api.video(id).then((value) => {
      if (value) {
        if (gen === recentDetailGen) rememberRecentDetail(sharedKey, value);
        publishLoadedDetail(accountScope, lineEpoch, value);
      }
      return value;
    }).finally(() => {
      if (sharedDetailRequests.get(sharedKey) === request) sharedDetailRequests.delete(sharedKey);
    });
    sharedDetailRequests.set(sharedKey, request);
    return request;
  }, [activeSourceRev, accountScope, accountGeneration, lineEpoch]);

  const effectiveIndexes = useMemo(
    () => mode === "context" && filtering ? videoIds.map((id, i) => i).filter(i => {
      const id = videoIds[i];
      const key = `${accountScope}:${lineEpoch}:${kind}:${id}`;
      const hasTags = key in tagsByKey;
      if (!checked[key] && !hasTags) return true;
      if (tagErrors[key]) return true;
      const tags = hasTags ? tagsByKey[key] : (kind === "post" ? posts[id]?.tags : details[id]?.tags);
      return !blockReason(tags);
    }) : videoIds.map((_, i) => i),
    [mode, filtering, revision, videoIds, accountScope, lineEpoch, kind, checked, tagErrors, tagsByKey, posts, details, blockReason],
  );
  const effectiveVideoIds = useMemo(() => effectiveIndexes.map(i => videoIds[i]), [effectiveIndexes, videoIds]);
  const effectiveVideoSources = useMemo(
    () => effectiveIndexes.map(i => videoSources?.[i] ?? null),
    [effectiveIndexes, videoSources],
  );

  const putDetail = useCallback((id: number, value: Detail, pinned?: ReadonlySet<number>) => {
    const key = `${accountScope}:${lineEpoch}:video:${id}`;
    setDetails((previous) => {
      const next = setBoundedNumericRecord(previous, id, value, MAX_VIDEO_CACHE, pinned);
      detailsRef.current = next;
      return next;
    });
    setTagsByKey((previous) => ({ ...previous, [key]: value.tags }));
  }, [accountScope, lineEpoch]);

  const putPost = useCallback((id: number, value: Post, pinned?: ReadonlySet<number>) => {
    const key = `${accountScope}:${lineEpoch}:post:${id}`;
    setPosts((previous) => {
      const next = setBoundedNumericRecord(previous, id, value, MAX_SECONDARY_CACHE, pinned);
      postsRef.current = next;
      return next;
    });
    setTagsByKey((previous) => ({ ...previous, [key]: value.tags }));
  }, [accountScope, lineEpoch]);

  return {
    details,
    setDetails,
    putDetail,
    detailsRef,
    posts,
    setPosts,
    putPost,
    postsRef,
    tagsByKey,
    requestDetail,
    effectiveVideoIds,
    effectiveVideoSources,
  };
}
