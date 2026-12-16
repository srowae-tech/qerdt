import { memo, type Dispatch, type MutableRefObject, type PointerEvent as ReactPointerEvent, type ReactNode, type SetStateAction } from "react";
import { Button } from "../../shared/ui/ios/controls";
import { Loader } from "../../shared/ui/ios/effects";
import { fmt } from "../../shared/api/api";
import type { Post } from "../../shared/api/types";
import { useNavigationActions, usePreferences, useSourceState, type Toast } from "../../shared/model/store";
import { isPlaybackButtonAlwaysVisible, type PlaybackButton } from "../../shared/model/playbackControls";
import { BufferingIndicator, PlaybackProgress, playbackLockRightInset, type PlaybackClock } from "../playback";
import {
  IBack, IChevR, IChevronDown, IChevronUp, IComment, IExpand, IFileText,
  IHeart, IHeartF, IList, ILockF, IMore, IPlayF, IStar, IStarF, IVertSwap, IVol, IVolMute,
} from "../../shared/ui/icons";
import { CurrentVideoTags } from "./CurrentVideoTags";
import { ScrubTimePill, type ScrubPreviewStore } from "./scrubPreviewStore";
import { useTagHint } from "./useTagHint";
import type { FeedMeta } from "./useFeedActions";
import type { FeedPanel } from "./useFeedViewport";
import "../../styles/video-details.css";
import { tr } from "../../shared/i18n";
import { hasPlaybackCapability, isDemoOfflineSource } from "../../shared/lib/demoSource";
import { ErrorRecoveryActions } from "../../shared/ui/ErrorRecoveryActions";
import { LanHandoffIcon } from "../settings/lan/lanIcons";

const FEED_BUFFERING_INDICATOR_DELAY_MS = 750;

function MobileTagHint() {
  const tagHint = useTagHint();
  if (tagHint.dismissed) return null;
  return <div className="current-video-tags-hint">
    <span>{tr("feed.tapToBrowseHoldToBlock")}</span>
    <Button type="button" className="current-video-tags-hint-dismiss"
      aria-label={tr("feed.dismissTagActionHint")} onClick={tagHint.dismiss}>{tr("feed.dontShowAgain")}</Button>
  </div>;
}

export function FeedTagGatePending({ active, error, recoveryKey, onRetry }: {
  active: boolean; error?: string; recoveryKey: string; onRetry: () => void;
}) {
  return <div className="absolute inset-0 bg-black flex flex-col items-center justify-center gap-3"
    inert={!active || undefined} aria-hidden={!active || undefined}>
    {error ? <>
      <span className="text-[13px] text-white/70">{tr("feed.unableToLoadContentRightNow")}</span>
      <Button onClick={onRetry} className="min-h-11 rounded-full bg-white/10 px-4 text-white">{tr("common.retry")}</Button>
      <ErrorRecoveryActions variant="overlay" siteAccessOnly error={error} onSiteAccessResolved={onRetry} recoveryKey={recoveryKey} />
    </> : active && <Loader className="w-9 h-9 spinner" label={tr("feed.loadingContent")} />}
  </div>;
}

type Props = {
  isActive: boolean;
  pageActive?: boolean;
  isDesktop: boolean;
  fs: boolean;
  clean: boolean;
  controlsLocked: boolean;
  idle: boolean;
  rotated: boolean;
  mode: "home" | "context";
  kind: "video" | "post";
  title: string;
  index: number;
  effectiveLength: number;
  bottomInset: number;
  curEp: number;
  duration: number;
  meta: FeedMeta;
  /** Aggregate lists: owning source name badge. */
  sourceName?: string;
  post?: Post;
  hevcUrl?: string;
  preferHevc?: boolean;
  setPreferHevc?: (v: boolean) => void;
  desktopScrubbing?: boolean;
  landscapeVideo: boolean;
  capsuleOn: boolean;
  zoom: { s: number; x: number; y: number; g: boolean };
  setZoom: Dispatch<SetStateAction<{ s: number; x: number; y: number; g: boolean }>>;
  liked: boolean;
  collected: boolean;
  likePending: boolean;
  collectPending: boolean;
  heartBurst: number;
  likeCount: number;
  collectCount: number;
  paused: boolean;
  onTogglePlay: () => void;
  waiting: boolean;
  err: string;
  scrubbing?: boolean;
  scrubPreview?: ScrubPreviewStore;
  scrub?: { pct: number; target: number } | null;
  barPct?: number | null;
  barRef: MutableRefObject<HTMLDivElement | null>;
  playbackClock: PlaybackClock;
  onBack?: () => void;
  enterFs: (landscape: boolean) => void;
  stepDir: (dir: number) => void;
  canStep: (dir: number) => boolean;
  onLike: () => Promise<void>;
  onFav: () => Promise<void>;
  setPanel: Dispatch<SetStateAction<FeedPanel>>;
  openTag: (tag: string) => void;
  openTagMenu: (selected?: string[]) => void;
  onOpenAuthor?: () => void;
  muted: boolean;
  onToggleMuted: () => void;
  swipeEnabled: boolean;
  swipeEp: boolean;
  onToggleSwipe: () => void;
  onLock: () => void;
  onBarDown: (e: ReactPointerEvent<HTMLDivElement>) => void;
  onBarMove: (e: ReactPointerEvent<HTMLDivElement>) => void;
  onBarUp: (e: ReactPointerEvent<HTMLDivElement>, cancelled?: boolean) => void;
  onRetryStream: () => void;
  onSiteAccessResolved?: () => void;
  recoveryKey?: string;
  toast?: (msg: string, icon?: Toast["icon"]) => void;
  topTools?: ReactNode;
};

const FeedItemChrome = memo(function FeedItemChrome({
  isActive, pageActive = true, isDesktop, fs, clean, controlsLocked, idle, rotated, mode, kind, title, index, effectiveLength, bottomInset,
  curEp, duration, meta, sourceName, post, desktopScrubbing = false,
  landscapeVideo, capsuleOn, zoom, setZoom,
  liked, collected, likePending, collectPending, heartBurst, likeCount, collectCount,
  paused, onTogglePlay, waiting, err, scrubbing: isScrubbing, scrubPreview, scrub = null, barPct = null, barRef, playbackClock,
  onBack, enterFs, stepDir, canStep, onLike, onFav, setPanel, openTag, openTagMenu, onOpenAuthor,
  muted, onToggleMuted, swipeEnabled, swipeEp, onToggleSwipe, onLock,
  onBarDown, onBarMove, onBarUp, onRetryStream, onSiteAccessResolved, recoveryKey, topTools,
}: Props) {
  const { capabilities, activeSource } = useSourceState();
  const { hiddenPlaybackButtons } = usePreferences();
  const { push } = useNavigationActions();
  const isHidden = (button: PlaybackButton) => !isDesktop
    && !isPlaybackButtonAlwaysVisible(button)
    && hiddenPlaybackButtons.includes(button);
  const playbackDisabled = kind === "video" && !hasPlaybackCapability(capabilities);
  const episodes = meta.episodes;
  const canOpenAuthor = capabilities.catalog.authors && meta.authorId > 0 && Boolean(meta.author);
  const handleOpenAuthor = () => {
    if (!canOpenAuthor) return;
    if (onOpenAuthor) {
      onOpenAuthor();
      return;
    }
    setPanel(null);
    push({ kind: "user", id: meta.authorId, name: meta.author });
  };
  const showEpisodeControl = kind !== "video" || !capabilities.detail.episodes || !isHidden("episodePicker");
  const showPlaybackDock = showEpisodeControl || !isHidden("mute") ||
    (swipeEnabled && capabilities.detail.episodes && !isHidden("swipeEpisode")) || !isHidden("fullscreen");
  const legacyPct = barPct ?? (scrub ? scrub.pct / 100 : null);
  const scrubbing = isActive && (isScrubbing ?? legacyPct !== null);
  const effectiveActive = isActive && pageActive;
  const progressActive = effectiveActive && (!idle || scrubbing);

  return (
    <>
      {/* 图文帖：没有视频就给个正文入口 */}
      {isActive && kind === "post" && !!post && !post.video_url && (
        <div className="absolute inset-0 z-10 flex items-center justify-center">
          <Button type="button" onClick={() => setPanel("article")}
            className="flex items-center gap-2 h-11 px-5 rounded-full text-[14px] font-semibold pressable elev-3"
            style={{ background: "rgba(255,255,255,.94)", color: "#0b0e15" }}>
            <IFileText size={17} />{tr("feed.viewArticleDetails")}</Button>
        </div>
      )}

      {/* 顶部 */}
      {!fs && !clean && mode === "context" ? (
        isDesktop ? (
          <div className="desktop-context-header">
            <Button onClick={onBack} aria-label={tr("common.back")} title={tr("common.back")}><IBack size={17} /></Button>
            <span>{title}</span>
            <small>{index + 1} / {effectiveLength}</small>
          </div>
        ) : (
          <>
            <div className="mobile-idle-chrome mobile-feed-top-scrim" aria-hidden="true" />
            <div className={`mobile-idle-chrome feed-context-top-bar absolute inset-x-0 z-30 flex items-center justify-between gap-2 pointer-events-none${topTools ? " has-inline-tools" : ""}`}
              style={{
                top: "calc(var(--sat, 0px) + 8px)",
                paddingLeft: "calc(var(--sal, 0px) + 10px)",
                paddingRight: topTools
                  ? "calc(var(--feed-sar, var(--sar, 0px)) + 12px)"
                  : "calc(var(--feed-sar, var(--sar, 0px)) + 164px)",
              }}>
              <div className="flex items-center gap-2 flex-1 min-w-0 pointer-events-none">
                <Button onClick={onBack} aria-label={tr("common.back")} className="hg-chip w-10 h-10 rounded-full flex items-center justify-center pressable elev-1 pointer-events-auto shrink-0"><IBack size={20} /></Button>
                <span className="text-[15px] font-semibold hg-ink hg-ov-shadow truncate">{title}</span>
              </div>
              {topTools}
            </div>
          </>
        )
      ) : null}
      {!fs && !clean && !isDesktop && mode === "context" && (
        <span className="mobile-idle-chrome feed-position-pill absolute z-20 px-2.5 py-1 rounded-full hg-chip text-[12px] font-semibold tabular-nums"
          style={{ top: "calc(var(--sat, 0px) + 56px)", left: "calc(var(--sal, 0px) + 12px)", color: "rgba(255,255,255,.94)" }}>
          {index + 1} / {effectiveLength}
        </span>
      )}
      {/* Non-fullscreen clean mode keeps the floating side lock; fullscreen lock lives in FeedMobileTopTools. */}
      {!isDesktop && !fs && clean && (kind === "video" || !!post?.video_url) && !controlsLocked && !isHidden("lockControls") && (
        <Button aria-label={tr("feed.lockScreen")} title={tr("feed.lockScreen")} onClick={onLock} className="mobile-clean-lock"
          style={{ right: playbackLockRightInset(rotated, false) }}>
          <ILockF size={19} />
        </Button>
      )}

      {/* Pinch-zoom reset stays available; fill and rotate shortcuts are intentionally removed
          because fill lives in playback settings and fullscreen has its own bottom-right control. */}
      {!isDesktop && isActive && capsuleOn && zoom.s > 1.05 && (
        <div className="mobile-idle-chrome feed-zoom-reset absolute z-30"
          style={{
            right: "calc(var(--feed-sar, var(--sar, 0px)) + 12px)",
            top: "calc(var(--sat, 0px) + 56px)",
          }}>
          <div className="flex flex-col items-stretch gap-1 p-1 rounded-[18px] elev-2"
            style={{ background: "rgba(12,15,22,.82)", boxShadow: "inset 0 0 0 1px rgba(255,255,255,.12)" }}>
            <Button type="button" onClick={() => setZoom({ s: 1, x: 0, y: 0, g: false })}
              className="whitespace-nowrap flex items-center justify-center gap-1 min-h-0 h-[26px] px-3 rounded-full text-[12px] font-semibold pressable transition-colors duration-150"
              style={{ color: "rgba(255,255,255,.9)" }}>{tr("feed.restoreX", zoom.s.toFixed(1))}</Button>
          </div>
        </div>
      )}

      {/* Mobile social actions and the playback settings entry. */}
      {!fs && !clean && !isDesktop && (
        <div className="mobile-idle-chrome mobile-video-action-rail absolute z-30 flex flex-col items-center gap-[10px] pointer-events-none"
          style={{ right: "calc(var(--feed-sar, var(--sar, 0px)) + 12px)", bottom: `calc(var(--mobile-feed-sab, var(--sab, 0px)) + ${bottomInset}px + var(--mobile-action-rail-clearance, 108px))` }}>
          {!isHidden("like") && <Button onClick={() => void onLike()} disabled={likePending} aria-busy={likePending} className="mobile-action-like flex flex-col items-center gap-1 pressable" aria-pressed={liked} aria-label={tr("common.likes")}>
            {liked ? <IHeartF size={27} className="text-neon" /> : <IHeart size={27} className="hg-ink hg-ov-shadow" />}
            <span className="text-[12px] text-white/95 hg-ov-shadow-strong tabular-nums">{fmt(likeCount)}</span>
          </Button>}
          {!isHidden("favorite") && <Button onClick={() => void onFav()} disabled={collectPending} aria-busy={collectPending} className="mobile-action-favorite flex flex-col items-center gap-1 pressable" aria-pressed={collected} aria-label={tr("common.favorites")}>
            {collected ? <IStarF size={27} className="hg-gold" /> : <IStar size={27} className="hg-ink hg-ov-shadow" />}
            <span className="text-[12px] text-white/95 hg-ov-shadow-strong tabular-nums">{fmt(collectCount)}</span>
          </Button>}
          {capabilities.detail.comments && !isHidden("comments") && (
            <Button onClick={() => setPanel("comments")} className="mobile-action-comments flex flex-col items-center gap-1 pressable" aria-label={tr("feed.commentsWithValue", fmt(meta.comment))}>
              <IComment size={27} className="hg-ink hg-ov-shadow" />
              <span className="text-[12px] text-white/95 hg-ov-shadow-strong tabular-nums">{fmt(meta.comment)}</span>
            </Button>
          )}
          <Button onClick={() => setPanel("more")} className="mobile-action-more flex flex-col items-center gap-1 pressable" aria-label={tr("feed.morePlaybackSettings")}>
            <IMore size={26} className="hg-ink hg-ov-shadow" />
            <span className="text-[12px] hg-ink-2 hg-ov-shadow-strong">{tr("common.more")}</span>
          </Button>
        </div>
      )}

      {/* 右侧操作栏（桌面） */}
      {!fs && !clean && isDesktop && (
        <div className="absolute z-20 flex flex-col items-center desktop-social">
          <div className="desktop-browse-inline">
            <Button onClick={() => stepDir(-1)} disabled={!canStep(-1)} aria-label={tr("feed.previous")} data-tooltip={tr("feed.previous2")}>
              <IChevronUp size={19} strokeWidth={1.8} />
            </Button>
            <Button onClick={() => stepDir(1)} disabled={!canStep(1)} aria-label={tr("feed.next")} data-tooltip={tr("feed.next2")}>
              <IChevronDown size={19} strokeWidth={1.8} />
            </Button>
            <small>{String(index + 1).padStart(2, "0")} / {String(effectiveLength).padStart(2, "0")}</small>
          </div>

          <Button onClick={() => void onLike()} disabled={likePending} aria-busy={likePending} aria-label={tr("common.likes")} data-tooltip={`${tr("common.likes")} L`} className="flex flex-col items-center gap-1 pressable" aria-pressed={liked}>
            <span key={heartBurst} className={heartBurst ? "a-pop" : ""}>
              {liked ? <IHeartF size={30} className="text-neon" /> : <IHeart size={30} className="text-white tsh" />}
            </span>
            <span className="text-[12px] text-white/90 tabular-nums">{fmt(likeCount)}</span>
          </Button>

          {capabilities.detail.comments && (
            <Button onClick={() => setPanel("comments")} aria-label={tr("feed.commentsWithValue", fmt(meta.comment))} data-tooltip={`${tr("common.comments")} C`} className="flex flex-col items-center gap-1 pressable">
              <IComment size={27} className="text-white tsh" />
              <span className="text-[12px] text-white/90 tabular-nums">{fmt(meta.comment)}</span>
            </Button>
          )}

          <Button onClick={() => void onFav()} disabled={collectPending} aria-busy={collectPending} aria-label={tr("common.favorites")} data-tooltip={`${tr("common.favorites")} S`} className="flex flex-col items-center gap-1 pressable" aria-pressed={collected}>
            {collected ? <IStarF size={27} className="hg-gold" /> : <IStar size={27} className="hg-ink hg-ov-shadow" />}
            <span className="text-[12px] text-white/90 tabular-nums">{fmt(collectCount)}</span>
          </Button>

          {kind === "video" && capabilities.detail.episodes && (
            <Button onClick={() => setPanel("episodes")} aria-label={tr("common.episodes")} data-tooltip={`${tr("common.episodes")} E`} className="flex flex-col items-center gap-1 pressable">
              <IList size={26} className="text-white tsh" />
              <span className="text-[12px] text-white/90">{tr("common.episodes")}</span>
            </Button>
          )}
        </div>
      )}

      {/* 桌面：底部微弱渐变护读层 + 左下信息 */}
      {!fs && !clean && isDesktop && (
        <>
          <div className="desktop-feed-bottom-scrim" aria-hidden="true" />
          <div className="desktop-video-meta" data-scrubbing={desktopScrubbing ? "true" : undefined}>
            <div className="flex items-center gap-2 min-w-0">
              {!!meta.author && (canOpenAuthor ? (
                <Button type="button" onClick={handleOpenAuthor} aria-label={tr("account.openSProfile", meta.author)}
                  className="desktop-video-author-btn min-w-0 text-[16px] font-bold text-white tsh truncate pressable">
                  @{meta.author}
                </Button>
              ) : (
                <span className="min-w-0 text-[16px] font-bold text-white tsh truncate">@{meta.author}</span>
              ))}
              {episodes.length > 0 && (kind === "video" && capabilities.detail.episodes ? (
                <Button type="button" onClick={() => setPanel("episodes")}
                  aria-label={tr("feed.episodesCurrentlyEp", curEp, episodes.length)}
                  className="desktop-video-ep-btn shrink-0 px-1.5 py-px rounded-md text-[12px] font-bold text-white pressable">
                  {tr("feed.epWithValue", curEp, episodes.length)}
                </Button>
              ) : (
                <span className="shrink-0 px-1.5 py-px rounded-md text-[12px] font-bold text-white"
                  style={{ background: "rgba(255,255,255,.16)" }}>{tr("feed.epWithValue", curEp, episodes.length)}</span>
              ))}
              {!!meta.score && (
                <span className="shrink-0 text-[12px] font-bold hg-gold hg-ov-shadow">{tr("feed.pts", meta.score.toFixed(1))}</span>
              )}
            </div>

            <p className="mt-1 text-[14px] leading-snug hg-ink-2 hg-ov-shadow clamp-2">{meta.title}</p>
            {sourceName && <span className="mt-1 inline-block rounded-full bg-white/15 px-2 py-0.5 text-[11px] text-white/90 hg-ov-shadow">{sourceName}</span>}

            {meta.desc && <p className="mt-1 text-[12px] leading-relaxed hg-ink-4 clamp-1">{meta.desc}</p>}
            <div className="mt-2 flex flex-wrap gap-2">
              <Button aria-label={tr("feed.videoDetails")} data-tooltip={`${tr("feed.details")} D`} onClick={() => setPanel("detail")} className="desktop-detail-chip min-h-11 px-4 rounded-full hg-chip text-[12px] inline-flex items-center gap-1">{tr("feed.detailsAndTags")}<IChevR size={13} />
              </Button>
              {activeSource && !isDemoOfflineSource(activeSource) && (
                <Button
                  type="button"
                  aria-label={tr("lan.handoffTitle")}
                  data-tooltip={tr("lan.handoffTitle")}
                  onClick={() => window.dispatchEvent(new Event("hg:feed-handoff"))}
                  className="desktop-detail-chip min-h-11 px-4 rounded-full hg-chip text-[12px] inline-flex items-center gap-1.5"
                >
                  <LanHandoffIcon size={14} />
                  <span>{tr("lan.handoffTitle")}</span>
                </Button>
              )}
            </div>
          </div>
        </>
      )}

      {/* 移动端：标题 + 详情标签 + 底部进度条（横拖画面或直拖底栏时统一突出显示下方进度条，不在屏幕中央叠进度条） */}
      {!fs && !clean && !isDesktop && <div className="mobile-idle-chrome mobile-feed-bottom-scrim" aria-hidden="true" />}
      {!fs && !isDesktop && (!clean || scrubbing) && (
        <div className={`mobile-feed-bottom-chrome absolute inset-x-0 z-20 pointer-events-none ${scrubbing ? "" : "mobile-idle-chrome"}`}
          style={{ bottom: `calc(var(--mobile-feed-sab, var(--sab, 0px)) + ${bottomInset}px)` }}>
          {!clean && (
            <div className={`mobile-video-meta-copy relative pb-1 flex items-center gap-2 transition-opacity duration-150 ${scrubbing ? "opacity-35" : ""}`}>
              <div className="flex-1 min-w-0">
                {!!meta.author && (canOpenAuthor ? (
                  <div className="min-w-0">
                    <Button type="button" onClick={handleOpenAuthor} aria-label={tr("account.openSProfile", meta.author)}
                      className="mobile-video-author mobile-video-author-btn pressable">
                      <span className="truncate">@{meta.author}</span>
                    </Button>
                  </div>
                ) : (
                  <div className="mobile-video-author truncate">@{meta.author}</div>
                ))}
                <p className="text-[15px] font-semibold leading-snug hg-ink-2 hg-ov-shadow-strong clamp-2">{meta.title}</p>
                {sourceName && <span className="mt-1 inline-block rounded-full bg-white/15 px-2 py-0.5 text-[11px] text-white/90 hg-ov-shadow">{sourceName}</span>}
                {kind === "video" && (capabilities.detail.episodes ? (
                  <div className="min-w-0">
                    <Button type="button" onClick={() => setPanel("episodes")}
                      aria-label={episodes.length > 0 ? tr("feed.episodesCurrentlyEp", curEp, episodes.length) : tr("common.episodes")}
                      className="mobile-video-episode mobile-video-episode-btn pressable">
                      {tr("feed.ep3", curEp)}
                    </Button>
                  </div>
                ) : (
                  <div className="mobile-video-episode">{tr("feed.ep3", curEp)}</div>
                ))}
                <CurrentVideoTags tags={meta.tags} onOpen={openTag} onBlock={tag => openTagMenu([tag])} />
                {meta.tags.length > 0 && <MobileTagHint />}
              </div>
            </div>
          )}
          <div className="relative pt-1.5 pb-2.5">
            {isActive && !playbackDisabled && <div ref={barRef} data-seek-bar data-scrubbing={scrubbing || undefined}
              className="-mt-0.5 -mb-2.5 relative pointer-events-auto"
              style={{
                height: 36,
                touchAction: "none",
                marginLeft: "calc(var(--sal, 0px) + 16px)",
                marginRight: "calc(var(--feed-sar, var(--sar, 0px)) + 16px)",
              }}
              onPointerDown={onBarDown} onPointerMove={onBarMove} onPointerUp={(e) => onBarUp(e, false)} onPointerCancel={(e) => onBarUp(e, true)} onLostPointerCapture={(e) => onBarUp(e, true)}>
              <div className="absolute inset-x-0 top-1/2 -translate-y-1/2 rounded-full overflow-hidden"
                style={{
                  height: scrubbing ? 6 : 2,
                  background: scrubbing ? "rgba(255,255,255,.36)" : "rgba(255,255,255,.28)",
                  boxShadow: scrubbing ? "0 2px 10px rgba(0,0,0,.48)" : "0 1px 4px rgba(0,0,0,.45)",
                  transition: "height .16s cubic-bezier(.2,0,0,1), background-color .16s ease, box-shadow .16s ease",
                }}>
                <PlaybackProgress clock={playbackClock} duration={duration} preview={legacyPct} previewStore={scrubPreview} active={progressActive} className="h-full rounded-full"
                  style={{
                    background: scrubbing ? "var(--dyn-video-accent, #fff)" : "var(--dyn-video-accent-soft, rgba(255,255,255,.72))",
                    boxShadow: scrubbing ? "0 0 10px var(--dyn-video-accent-glow, rgba(255,255,255,.55))" : "none",
                    transition: scrubbing ? "none" : "background-color .16s ease",
                  }} />
              </div>
              <PlaybackProgress clock={playbackClock} duration={duration} preview={legacyPct} previewStore={scrubPreview} active={progressActive} position
                className="absolute top-1/2 rounded-full pointer-events-none"
                style={{
                  width: scrubbing ? 14 : 7,
                  height: scrubbing ? 14 : 7,
                  background: "var(--dyn-video-accent, #fff)",
                  transform: "translate(-50%, -50%)",
                  boxShadow: scrubbing ? "0 0 0 4px var(--dyn-video-accent-ring, rgba(255,255,255,.24)), 0 2px 8px rgba(0,0,0,.6)" : "0 0 8px rgba(0,0,0,.55)",
                  transition: "width .14s ease, height .14s ease, box-shadow .14s ease, background-color .16s ease",
                }} />
              {scrubbing && <ScrubTimePill previewStore={scrubPreview} fallbackPct={legacyPct} duration={duration} />}
            </div>}
            {!clean && showPlaybackDock && <div className={mode === "home" && kind === "video" ? "mobile-playback-dock mobile-playback-dock-home" : "mobile-playback-dock"}>
              {showEpisodeControl && (kind === "video" && capabilities.detail.episodes ? <Button aria-label={episodes.length ? tr("feed.episodesTotal", episodes.length) : tr("common.episodes")} onClick={() => setPanel("episodes")} className="mobile-playback-episodes">
                <IList size={18} /><span>{tr("feed.episodes", episodes.length > 0 ? tr("feed.epsTotal", episodes.length) : "")}</span><IChevronUp size={16} />
              </Button> : kind === "video" ? <Button aria-label={tr("feed.videoDetails")} onClick={() => setPanel("detail")} className="mobile-playback-episodes">
                <IFileText size={18} /><span>{tr("feed.detailsAndTags")}</span><IChevronUp size={16} />
              </Button> : <Button aria-label={tr("feed.articleDetails")} onClick={() => setPanel(post?.video_url ? "detail" : "article")} className="mobile-playback-episodes">
                <IFileText size={18} /><span>{tr("feed.articleDetails")}</span><IChevronUp size={16} />
              </Button>)}
              {!isHidden("mute") && <Button disabled={playbackDisabled} onClick={onToggleMuted} aria-label={muted ? tr("feed.unmute") : tr("common.mute")} aria-pressed={muted}
                className={`mobile-playback-quick ${playbackDisabled ? "opacity-40 cursor-not-allowed" : ""}`}>
                {muted ? <IVolMute size={18} /> : <IVol size={18} />}
              </Button>}
              {swipeEnabled && capabilities.detail.episodes && !isHidden("swipeEpisode") && <Button disabled={playbackDisabled} onClick={onToggleSwipe} aria-label={swipeEp ? tr("feed.disableEpisodeSwipe") : tr("feed.enableEpisodeSwipe")} aria-pressed={swipeEp}
                className={`mobile-playback-quick ${swipeEp ? "is-on" : ""} ${playbackDisabled ? "opacity-40 cursor-not-allowed" : ""}`}>
                <IVertSwap size={18} />
              </Button>}
              {!isHidden("fullscreen") && <Button disabled={playbackDisabled} aria-label={tr("common.fullscreen")} onClick={() => enterFs(landscapeVideo)} className={`mobile-playback-fullscreen ${playbackDisabled ? "opacity-40 cursor-not-allowed" : ""}`}><IExpand size={19} /></Button>}
            </div>}
          </div>
        </div>
      )}

      {/* 暂停 / 缓冲 / 不可播放占位 */}
      {isActive && playbackDisabled && !err && (
        <div className="absolute inset-0 z-10 flex flex-col items-center justify-center gap-2.5 px-5 pointer-events-none">
          <Button type="button" disabled aria-disabled="true" aria-label={tr("feed.playbackUnavailable")}
            className="w-14 h-14 rounded-full flex items-center justify-center bg-white/10 text-white/45 cursor-not-allowed">
            <IPlayF size={24} className="ml-0.5" />
          </Button>
          <span className="text-[13px] font-medium text-white/60">
            {tr("feed.playbackUnavailable2")}
          </span>
        </div>
      )}
      {isActive && !playbackDisabled && paused && !err && !scrubbing && (
        <div className="absolute inset-0 z-10 flex items-center justify-center pointer-events-none">
          <Button type="button" aria-label={tr("settings.group.playback")} onClick={onTogglePlay}
            className="w-[66px] h-[66px] rounded-full flex items-center justify-center pointer-events-auto pressable"
            style={{ background: "rgba(0,0,0,.64)", boxShadow: "inset 0 0 0 1px rgba(255,255,255,.14)" }}>
            <IPlayF size={28} className="hg-ink ml-0.5" />
          </Button>
        </div>
      )}
      {effectiveActive && !playbackDisabled && waiting && !err && !paused && !scrubbing && (
        <div className="absolute inset-0 z-10 flex items-center justify-center pointer-events-none">
          <BufferingIndicator key={recoveryKey} delayMs={FEED_BUFFERING_INDICATOR_DELAY_MS} />
        </div>
      )}
      {isActive && err && (
        <div className="absolute inset-0 z-20 flex items-center justify-center pb-[18%] px-4 pointer-events-none">
          <div className="max-w-[min(320px,calc(100vw-32px))] rounded-[22px] px-6 py-5 flex flex-col items-center gap-3 text-[14px] text-white/95 border border-white/15 shadow-2xl pointer-events-auto" style={{ background: "rgba(24,24,28,.92)" }}>
            <span className="font-semibold">{tr("feed.videoTemporarilyUnavailable")}</span>
            <span className="text-[12px] text-white/75 max-w-[268px] leading-relaxed text-center break-words">{err}</span>
            <Button className="mt-1 min-h-10 px-6 rounded-full bg-white text-[#191919] text-[13.5px] font-semibold pressable" onClick={onRetryStream}>{tr("common.retry")}</Button>
            <ErrorRecoveryActions variant="overlay" error={err} onRetry={onSiteAccessResolved}
              onSiteAccessResolved={onSiteAccessResolved} recoveryKey={recoveryKey} />
          </div>
        </div>
      )}
    </>
  );
});

export default FeedItemChrome;
