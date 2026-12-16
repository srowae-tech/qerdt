import React, { useState } from "react";
import { createRoot } from "react-dom/client";
import Home from "../src/features/feed/Home";
import Category from "../src/features/category/Category";
import { AppProvider, useSourceState } from "../src/shared/model/store";
import "../src/index.css";

type Request = { cmd: string; args: Record<string, unknown>; resolve: (value: unknown) => void; reject: (error: string) => void };
const pending: Request[] = [];
const fixture = {
  history: [] as { cmd: string; args: Record<string, unknown> }[],
  debug: [] as string[],
  ready: false,
  setActive: (_active: boolean) => {},
  complete(cmd: string, key: string, result: "404" | "503" | "empty" | "item") {
    const index = pending.findIndex(r => r.cmd === cmd && (!key || r.args.cate === key || r.args.route === key));
    if (index < 0) throw new Error(`No pending request: ${cmd}/${key}`);
    const request = pending.splice(index, 1)[0];
    if (result === "404" || result === "503") {
      request.reject(`HTTP ${result} Gateway: <html><h1>nginx error</h1></html>`);
      return;
    }
    request.resolve({
      items: result === "empty" ? [] : [{
        id: 991, title: `已加载${key || cmd}`, cover: "", tags: [], score: 0, hot: 0,
        episode_count: 1, total_episodes: 1, is_finished: true, is_original: 0,
        like_count: 0, comment_count: 0, collect_count: 0,
      }],
      pagination: { page: 1, pages: 1, size: 8, total: result === "empty" ? 0 : 1 },
    });
  },
};

// Preserve the real api.call error formatting and React pages; replace only Tauri IPC.
Object.assign(window, {
  apiLoadingFixture: fixture,
  __TAURI_INTERNALS__: { invoke(cmd: string, args: Record<string, unknown> = {}) {
    if (cmd === "app_boot") return Promise.resolve({ user: null, logged_in: false, base: "https://fixture.invalid" });
    if (cmd === "source_state") return Promise.resolve({
      activeSourceId: "fixture-source",
      allowUntrusted: true,
      sources: [{
        id: "fixture-source",
        name: "Fixture Source",
        version: "1.0.0",
        description: "API loading fixture",
        author: "Fixture",
        apiVersion: "1",
        runtimeKind: "quickjs",
        origins: ["https://fixture.invalid"],
        capabilities: {
          home: true,
          search: true,
          catalog: { categories: true, tags: true, rankings: true, authors: true },
          detail: { episodes: true, related: true, comments: true },
          playback: { hls: true, mp4: true, subtitles: true },
          posts: true,
          account: true,
          lines: true,
        },
        catalog: {
          channels: [
            { id: "channel-a", label: "精选频道" },
            { id: "channel-b", label: "热播频道" },
            { id: "channel-c", label: "专题频道" },
            { id: "post-channel", label: "图文频道", kind: "post" },
          ],
        },
        updateUrls: [],
        signature: { status: "unsigned", keyId: "", fingerprint: "" },
        installedAt: 0,
        active: true,
      }],
    });
    if (cmd === "debug_log") { fixture.debug.push(String(args.msg)); return Promise.resolve(); }
    if (!["api_feed", "api_aggregate_feed", "api_category", "api_original_videos", "api_post_category"].includes(cmd)) return Promise.reject(`Unexpected IPC: ${cmd}`);
    fixture.history.push({ cmd, args });
    return new Promise((resolve, reject) => pending.push({ cmd, args, resolve, reject }));
  } },
});

function FixtureContent() {
  const [active, setActive] = useState(false);
  const { sourceState } = useSourceState();
  fixture.setActive = setActive;
  // Like AcceptedApp's SourceGate: the page first mounts with a resolved source.
  fixture.ready = sourceState !== null;
  if (!fixture.ready) return null;
  const home = new URLSearchParams(location.search).get("page") === "home";
  return (
    <div style={{ position: "relative", width: 900, height: 1000 }}>
      {home ? <Home active bottomInset={0} /> : <Category wide active={active} />}
    </div>
  );
}
createRoot(document.querySelector("#root")!).render(<React.StrictMode><AppProvider><FixtureContent /></AppProvider></React.StrictMode>);
