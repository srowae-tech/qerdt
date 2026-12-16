//! Multi-source aggregation: fan one read out to every installed source that
//! declares the capability, then merge, de-duplicate and annotate results.
//!
//! The active source keeps owning account/playback state; aggregate reads never
//! activate another source. Each source is invoked with its own session token
//! and line origin, concurrency is capped, and a failing source degrades to a
//! per-source status entry instead of failing the whole list.

use super::Api;
use crate::session::SessionStore;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tauri::State;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

const AGGREGATE_CONCURRENCY: usize = 4;

#[derive(Debug, Clone)]
struct AggSource {
    id: String,
    name: String,
    active: bool,
    origins: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AggregateCategoryTarget {
    pub source_id: String,
    pub cate: String,
}

/// Installed sources declaring `capability`, active source first so its copy of
/// a duplicated title wins the de-duplication below.
fn eligible_sources(capability: &str) -> Vec<AggSource> {
    let snap = crate::source::store_arc().snapshot();
    let mut out: Vec<AggSource> = snap
        .sources
        .into_iter()
        .filter(|s| {
            let c = &s.capabilities;
            match capability {
                "home" => c.home,
                "search" => c.search,
                "categories" => c.catalog.categories,
                "tags" => c.catalog.tags,
                "posts" => c.posts,
                _ => false,
            }
        })
        .map(|s| AggSource {
            id: s.id,
            name: s.name,
            active: s.active,
            origins: s.origins,
        })
        .collect();
    out.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.name.cmp(&b.name)));
    out
}

fn source_by_id(id: &str) -> Option<AggSource> {
    crate::source::store_arc()
        .snapshot()
        .sources
        .into_iter()
        .find(|s| s.id == id)
        .map(|s| AggSource {
            id: s.id,
            name: s.name,
            active: s.active,
            origins: s.origins,
        })
}

/// Call one source with its own session/line context, never activating it.
async fn call_source(
    session: Arc<SessionStore>,
    source: AggSource,
    method: &'static str,
    input: Value,
) -> Result<Value, String> {
    let stored_origin = session.stored_origin(&source.id);
    let origin = stored_origin.clone().unwrap_or_else(|| {
        if source.active {
            crate::net::base()
        } else {
            source
                .origins
                .iter()
                .find(|o| !o.contains('*'))
                .cloned()
                .unwrap_or_default()
        }
    });
    let token = if origin.is_empty() {
        None
    } else {
        session.token(&source.id, &origin).filter(|_| {
            !crate::network_policy::strict_security() || crate::net::trusted_auth_origin(&origin)
        })
    };
    let base_override = if origin.is_empty() {
        None
    } else {
        Some(origin)
    };
    crate::source::invoke_by_source_id(&source.id, method, input, token, base_override, false).await
}

/// "dead" = the package/site is definitively broken (missing package, invalid
/// manifest/signature, unparseable plugin output); "unsupported" = the plugin
/// does not implement the method; everything else (network, timeout, HTTP,
/// verification) is "transient" and must never auto-remove a source by itself.
fn classify_failure(error: &str) -> &'static str {
    if error.starts_with("SRC_UNSUPPORTED") {
        return "unsupported";
    }
    let lower = error.to_lowercase();
    const DEAD_MARKERS: &[&str] = &[
        "error.sourcenotfound",
        "error.sourceinvalid",
        "error.sourcemissingitemslist",
        "src_parse",
        "manifest",
        "signature",
        "ed25519",
        "package missing",
        "no such file",
    ];
    if DEAD_MARKERS.iter().any(|m| lower.contains(m)) {
        "dead"
    } else {
        "transient"
    }
}

struct SourceOutcome {
    source: AggSource,
    result: Result<Value, String>,
}

/// Fan `method` out to `sources` with a small concurrency cap; outcomes keep
/// the input order (active first) regardless of completion order.
async fn fan_out(
    session: Arc<SessionStore>,
    sources: Vec<AggSource>,
    method: &'static str,
    input_for: impl Fn(&AggSource) -> Value,
) -> Vec<SourceOutcome> {
    let sem = Arc::new(Semaphore::new(AGGREGATE_CONCURRENCY));
    let mut set = JoinSet::new();
    for (idx, source) in sources.iter().enumerate() {
        let input = input_for(source);
        let session = Arc::clone(&session);
        let sem = Arc::clone(&sem);
        let source = source.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await;
            let result = call_source(session, source.clone(), method, input).await;
            (idx, SourceOutcome { source, result })
        });
    }
    let mut slots: Vec<Option<SourceOutcome>> = Vec::new();
    slots.resize_with(sources.len(), || None);
    while let Some(joined) = set.join_next().await {
        if let Ok((idx, outcome)) = joined {
            slots[idx] = Some(outcome);
        }
    }
    slots.into_iter().flatten().collect()
}

fn normalize_title(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Cross-source duplicate key: same normalized title and episode footprint is
/// the same work served by two sources; keep only the first (active-preferred).
fn dedupe_key(item: &Value, source_id: &str) -> String {
    let title = item
        .get("title")
        .and_then(Value::as_str)
        .map(normalize_title)
        .unwrap_or_default();
    if title.is_empty() {
        let id = item.get("id").map(|v| v.to_string()).unwrap_or_default();
        return format!("{source_id}:{id}");
    }
    let episodes = item
        .get("total_episodes")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
        .or_else(|| item.get("episode_count").and_then(Value::as_i64))
        .unwrap_or(0);
    format!("{title}#{episodes}")
}

fn annotate(item: &mut Value, source: &AggSource) {
    if let Some(obj) = item.as_object_mut() {
        obj.insert("sourceId".into(), json!(source.id));
        obj.insert("sourceName".into(), json!(source.name));
    }
}

/// Merge per-source paged lists: round-robin interleave by rank so every
/// source is represented on the first screen, de-duplicate across sources,
/// cap at `size`, and report per-source status for partial-failure UI and
/// dead-source cleanup. `pages` is the max page count across sources (each
/// source is paged with the same virtual page number).
fn merge_paged(outcomes: Vec<SourceOutcome>, page: u32, size: u32) -> Value {
    let mut per_source: Vec<Vec<Value>> = Vec::new();
    let mut statuses: Vec<Value> = Vec::new();
    let mut max_pages: i64 = 0;
    let mut total_sum: i64 = 0;
    let mut total_known = true;
    let mut any_ok = false;
    for outcome in &outcomes {
        match &outcome.result {
            Ok(value) => {
                let items = value.get("items").and_then(Value::as_array);
                match items {
                    Some(items) => {
                        any_ok = true;
                        let pagination = value.get("pagination");
                        let pages = pagination
                            .and_then(|p| p.get("pages"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        max_pages = max_pages.max(pages);
                        match pagination
                            .and_then(|p| p.get("total"))
                            .and_then(Value::as_i64)
                        {
                            Some(total) => total_sum += total,
                            None => total_known = false,
                        }
                        let mut annotated: Vec<Value> = items.clone();
                        for item in &mut annotated {
                            annotate(item, &outcome.source);
                        }
                        per_source.push(annotated);
                        statuses.push(json!({
                            "sourceId": outcome.source.id,
                            "sourceName": outcome.source.name,
                            "ok": true,
                        }));
                    }
                    None => {
                        per_source.push(Vec::new());
                        statuses.push(json!({
                            "sourceId": outcome.source.id,
                            "sourceName": outcome.source.name,
                            "ok": false,
                            "error": "error.sourceMissingItemsList",
                            "failureKind": "dead",
                        }));
                    }
                }
            }
            Err(error) => {
                per_source.push(Vec::new());
                statuses.push(json!({
                    "sourceId": outcome.source.id,
                    "sourceName": outcome.source.name,
                    "ok": false,
                    "error": error,
                    "failureKind": classify_failure(error),
                }));
            }
        }
    }
    let cap = size.max(1) as usize;
    let mut seen: HashSet<String> = HashSet::new();
    let mut merged: Vec<Value> = Vec::new();
    let mut rank = 0usize;
    while merged.len() < cap {
        let mut progressed = false;
        for (source_idx, items) in per_source.iter().enumerate() {
            if merged.len() >= cap {
                break;
            }
            if let Some(item) = items.get(rank) {
                progressed = true;
                let key = dedupe_key(item, &outcomes[source_idx].source.id);
                if seen.insert(key) {
                    merged.push(item.clone());
                }
            }
        }
        if !progressed {
            break;
        }
        rank += 1;
    }
    json!({
        "items": merged,
        "pagination": {
            "page": page,
            "pages": if any_ok { max_pages.max(page as i64) } else { 0 },
            "size": size,
            "total": if total_known && any_ok { json!(total_sum) } else { Value::Null },
        },
        "sources": statuses,
    })
}

#[tauri::command]
pub async fn api_aggregate_feed(
    state: State<'_, Api>,
    page: u32,
    size: u32,
) -> Result<Value, String> {
    let sources = eligible_sources("home");
    let outcomes = fan_out(
        Arc::clone(&state.session),
        sources,
        "home",
        |_| json!({ "page": page, "size": size }),
    )
    .await;
    Ok(merge_paged(outcomes, page, size))
}

#[tauri::command]
pub async fn api_aggregate_tag_videos(
    state: State<'_, Api>,
    tag: String,
    page: u32,
    size: u32,
    sort: Option<String>,
) -> Result<Value, String> {
    let sources = eligible_sources("tags");
    let outcomes = fan_out(
        Arc::clone(&state.session),
        sources,
        "tagVideos",
        |_| json!({ "tag": tag, "page": page, "size": size, "sort": sort }),
    )
    .await;
    Ok(merge_paged(outcomes, page, size))
}

#[tauri::command]
pub async fn api_aggregate_search(
    state: State<'_, Api>,
    q: String,
    page: u32,
    size: u32,
    kind: Option<String>,
) -> Result<Value, String> {
    let sources = eligible_sources("search");
    let outcomes = fan_out(
        Arc::clone(&state.session),
        sources,
        "search",
        |_| json!({ "q": q, "page": page, "size": size, "kind": kind }),
    )
    .await;
    let mut merged = merge_paged(outcomes, page, size);
    merged["keyword"] = json!(q);
    Ok(merged)
}

/// Merged runtime categories: same-named categories across sources collapse
/// into one entry carrying every (sourceId, cate) target.
#[tauri::command]
pub async fn api_aggregate_categories(state: State<'_, Api>) -> Result<Value, String> {
    let sources = eligible_sources("categories");
    let outcomes = fan_out(Arc::clone(&state.session), sources, "categories", |_| {
        json!({})
    })
    .await;
    let mut order: Vec<String> = Vec::new();
    let mut by_name: HashMap<String, Value> = HashMap::new();
    let mut statuses: Vec<Value> = Vec::new();
    for outcome in &outcomes {
        match &outcome.result {
            Ok(value) => {
                let items = value
                    .get("items")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let supported = value
                    .get("supported")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                statuses.push(json!({
                    "sourceId": outcome.source.id,
                    "sourceName": outcome.source.name,
                    "ok": supported,
                    "failureKind": if supported { Value::Null } else { json!("unsupported") },
                }));
                for item in items {
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let cate = item
                        .get("id")
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_default();
                    if name.is_empty() || cate.is_empty() {
                        continue;
                    }
                    let key = normalize_title(&name);
                    let entry = by_name.entry(key.clone()).or_insert_with(|| {
                        order.push(key.clone());
                        json!({
                            "id": name,
                            "name": name,
                            "targets": [],
                        })
                    });
                    if let Some(targets) = entry.get_mut("targets").and_then(Value::as_array_mut) {
                        if !targets.iter().any(|t| {
                            t.get("sourceId").and_then(Value::as_str)
                                == Some(outcome.source.id.as_str())
                        }) {
                            targets.push(json!({
                                "sourceId": outcome.source.id,
                                "sourceName": outcome.source.name,
                                "cate": cate,
                            }));
                        }
                    }
                }
            }
            Err(error) => {
                statuses.push(json!({
                    "sourceId": outcome.source.id,
                    "sourceName": outcome.source.name,
                    "ok": false,
                    "error": error,
                    "failureKind": classify_failure(error),
                }));
            }
        }
    }
    let items: Vec<Value> = order
        .iter()
        .filter_map(|key| by_name.get(key).cloned())
        .collect();
    Ok(json!({
        "items": items,
        "supported": !items.is_empty(),
        "sources": statuses,
    }))
}

#[tauri::command]
pub async fn api_aggregate_category(
    state: State<'_, Api>,
    targets: Vec<AggregateCategoryTarget>,
    page: u32,
    size: u32,
    sort: Option<String>,
    order: Option<String>,
) -> Result<Value, String> {
    let mut sources: Vec<AggSource> = Vec::new();
    let mut cate_by_source: HashMap<String, String> = HashMap::new();
    for target in targets {
        if cate_by_source.contains_key(&target.source_id) {
            continue;
        }
        if let Some(source) = source_by_id(&target.source_id) {
            cate_by_source.insert(target.source_id.clone(), target.cate);
            sources.push(source);
        }
    }
    sources.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.name.cmp(&b.name)));
    let outcomes = fan_out(Arc::clone(&state.session), sources, "category", |source| {
        let mut payload = json!({
            "cate": cate_by_source.get(&source.id).cloned().unwrap_or_default(),
            "page": page,
            "size": size,
            "sort": sort,
            "jsonOnly": false,
        });
        if let Some(order) = order.as_ref().filter(|v| !v.is_empty()) {
            payload["order"] = json!(order);
        }
        payload
    })
    .await;
    Ok(merge_paged(outcomes, page, size))
}
