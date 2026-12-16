//! QuickJS sandbox runtime with capability-scoped Rust host primitives
//! (`host.fetch`, `host.fetchAsync`, `host.browserFetch`, `host.htmlQuery`, `host.crypto`, `host.storage`, `host.info`).

use super::crypto::{self, CryptoVault, MAX_CRYPTO_INPUT_BYTES};
use super::fetch_trace::{self, Stage as ReadStage};
use super::manifest::SourcePackage;
use super::store::SourceStore;
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine;
use dom_query::{Document, NodeId, NodeRef};
use once_cell::sync::Lazy;
use rquickjs::object::Property;
use rquickjs::{
    Array, ArrayBuffer, Atom, CatchResultExt, CaughtError, Context, Ctx, Function, Module, Object,
    Persistent, Runtime, Type, TypedArray, U8Clamped, WriteOptions,
};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::{Rc, Weak as RcWeak};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak as ArcWeak};
use std::time::{Duration, Instant};

struct CancelOnDrop {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
}

const MAX_MEMORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_STACK_BYTES: usize = 512 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 12;
const MAX_REQUEST_BODY_BYTES: usize = 256 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;
const MAX_HTML_RESULTS: usize = 5_000;
const MAX_CACHED_HTML_DOCS: usize = 4;
const MAX_CACHED_HTML_TOTAL_BYTES: usize = MAX_HTML_BYTES * 2;
const MAX_REDIRECTS: usize = 5;
const MAX_COOKIES_PER_REQUEST: usize = 32;
const MAX_COOKIE_NAME_BYTES: usize = 128;
const MAX_COOKIE_VALUE_BYTES: usize = 4096;
const MAX_COOKIE_HEADER_BYTES: usize = 8192;
const MAX_ASYNC_FETCH_CONCURRENT: usize = 8;
const MAX_ASYNC_FETCH_PENDING: usize = 32;
const BYTECODE_CACHE_MAX_ITEMS: usize = 16;
const BYTECODE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const QUICKJS_MAX_CONCURRENT: usize = 10;
const WARM_POOL_MAX_WORKERS: usize = 6;
const WARM_IDLE_TTL: Duration = Duration::from_secs(45);
const WARM_GC_TRIGGER_BYTES: usize = 4 * 1024 * 1024;
const WARM_HTML_GC_TRIGGER_BYTES: usize = 2 * 1024 * 1024;
const WARM_MAX_RETAIN_MEMORY_BYTES: usize = 16 * 1024 * 1024;
const WARM_MAX_CALLS_PER_SLOT: u32 = 256;
const WARM_WORKER_STACK_BYTES: usize = 2 * 1024 * 1024;
const MAX_JS_VALUE_DEPTH: usize = 48;
const MAX_FAST_SERDE_NODES: usize = 65_536;
const MAX_SIMPLE_JS_NODES: usize = 1024;
const MAX_FETCH_HEADERS: usize = 64;

static QUICKJS_SEM: Lazy<Arc<tokio::sync::Semaphore>> =
    Lazy::new(|| Arc::new(tokio::sync::Semaphore::new(QUICKJS_MAX_CONCURRENT)));
static AUTH_SESSION_EPOCH: AtomicU64 = AtomicU64::new(0);
static ACTIVE_SOURCE_EPOCH: AtomicU64 = AtomicU64::new(0);
static ACTIVE_SOURCE_CANCEL: Lazy<tokio::sync::Notify> = Lazy::new(tokio::sync::Notify::new);
static HOST_SHIM_BC: OnceLock<Vec<u8>> = OnceLock::new();
static INVOKE_SCRIPT_BC: OnceLock<Vec<u8>> = OnceLock::new();

static BYTECODE_CACHE: Lazy<Mutex<crate::cache::LruCache<Arc<Vec<u8>>>>> = Lazy::new(|| {
    Mutex::new(crate::cache::LruCache::new(
        BYTECODE_CACHE_MAX_ITEMS,
        BYTECODE_CACHE_MAX_BYTES,
    ))
});

static BYTECODE_COMPILE_LOCKS: Lazy<Mutex<HashMap<String, ArcWeak<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

pub(super) fn active_source_epoch() -> u64 {
    ACTIVE_SOURCE_EPOCH.load(Ordering::Acquire)
}

pub(super) fn cancel_active_source_calls() {
    ACTIVE_SOURCE_EPOCH.fetch_add(1, Ordering::AcqRel);
    ACTIVE_SOURCE_CANCEL.notify_waiters();
}

#[inline]
fn is_source_switched(active_epoch: Option<u64>) -> bool {
    active_epoch.is_some_and(|expected| ACTIVE_SOURCE_EPOCH.load(Ordering::Acquire) != expected)
}

#[inline]
fn is_call_interrupted(
    cancel_flag: &AtomicBool,
    active_epoch: Option<u64>,
    deadline: Instant,
) -> bool {
    cancel_flag.load(Ordering::Acquire)
        || is_source_switched(active_epoch)
        || Instant::now() >= deadline
}

#[inline]
fn cancelled_or_timeout_err(active_epoch: Option<u64>) -> String {
    if is_source_switched(active_epoch) {
        "SRC_CANCELLED".to_string()
    } else {
        "SRC_TIMEOUT".to_string()
    }
}

async fn wait_active_source_switch(expected_epoch: u64) {
    loop {
        let notified = ACTIVE_SOURCE_CANCEL.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if ACTIVE_SOURCE_EPOCH.load(Ordering::Acquire) != expected_epoch {
            return;
        }
        notified.await;
    }
}

fn acquire_bytecode_compile_gate(key: &str) -> Arc<Mutex<()>> {
    let mut map = BYTECODE_COMPILE_LOCKS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.retain(|_, w| w.strong_count() > 0);
    if let Some(existing) = map.get(key).and_then(ArcWeak::upgrade) {
        return existing;
    }
    let gate = Arc::new(Mutex::new(()));
    map.insert(key.to_string(), Arc::downgrade(&gate));
    gate
}

fn bytecode_cache_key(pkg: &SourcePackage) -> String {
    let sha = pkg.code_sha256();
    let mut key = String::with_capacity(pkg.manifest.id.len() + pkg.manifest.version.len() + sha.len() + 2);
    key.push_str(&pkg.manifest.id);
    key.push('\0');
    key.push_str(&pkg.manifest.version);
    key.push('\0');
    key.push_str(sha);
    key
}

fn eval_cached_module<'js>(
    ctx: &Ctx<'js>,
    name: &str,
    source: &str,
    cache: &OnceLock<Vec<u8>>,
) -> rquickjs::Result<()> {
    let module = if let Some(bc) = cache.get() {
        // SAFETY: `bc` was serialized in-process by `Module::write` on the same QuickJS build.
        match unsafe { Module::load(ctx.clone(), bc) }.catch(ctx) {
            Ok(loaded) => loaded,
            Err(_) => Module::declare(ctx.clone(), name, source)?,
        }
    } else {
        let declared = Module::declare(ctx.clone(), name, source)?;
        if let Ok(bytes) = declared.write(WriteOptions::default()) {
            let _ = cache.set(bytes);
        }
        declared
    };
    let (_, promise) = module.eval()?;
    promise.finish::<()>()
}

fn wrap_source_script(code: &str) -> String {
    format!(
        "const __mod = {{ exports: {{}} }};\n(function(module, exports, host) {{\n{code}\n}})(__mod, __mod.exports, globalThis.host);\nglobalThis.__SOURCE__ = (__mod.exports && Object.keys(__mod.exports).length) ? __mod.exports : (globalThis.source || __mod.exports);\n"
    )
}

fn origin_string(u: &url::Url) -> String {
    u.origin().ascii_serialization()
}

fn origin_allowed(target: &url::Url, allowed: &[String]) -> bool {
    allowed
        .iter()
        .any(|entry| super::manifest::origin_entry_matches(target, entry))
}

fn is_forbidden_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "host" | "connection" | "keep-alive" | "transfer-encoding" | "upgrade" | "proxy-authorization" | "cookie"
    )
}

fn is_valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_COOKIE_NAME_BYTES
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
                )
        })
}

fn is_valid_cookie_value(val: &str) -> bool {
    val.len() <= MAX_COOKIE_VALUE_BYTES
        && val.bytes().all(|b| b >= 0x20 && b != 0x7f && b != b';')
}

fn parse_cookie_string(raw: &str, out: &mut BTreeMap<String, String>) -> Result<(), String> {
    if raw.len() > MAX_COOKIE_HEADER_BYTES {
        return Err("SRC_RUNTIME: cookie header exceeds 8 KB limit".into());
    }
    for part in raw.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((raw_name, raw_val)) = trimmed.split_once('=') else {
            return Err("SRC_RUNTIME: invalid cookie entry".into());
        };
        let name = raw_name.trim();
        let val = raw_val.trim();
        if !is_valid_cookie_name(name) || !is_valid_cookie_value(val) {
            return Err("SRC_RUNTIME: invalid cookie name or value".into());
        }
        if val.is_empty() {
            out.remove(name);
            continue;
        }
        if !out.contains_key(name) && out.len() >= MAX_COOKIES_PER_REQUEST {
            return Err("SRC_RUNTIME: cookie count limit exceeded".into());
        }
        out.insert(name.to_string(), val.to_string());
    }
    Ok(())
}

fn format_cookie_header(cookies: &BTreeMap<String, String>) -> Option<String> {
    let mut out = String::new();
    for (name, val) in cookies {
        if val.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(name);
        out.push('=');
        out.push_str(val);
    }
    (!out.is_empty()).then_some(out)
}

fn parse_request_cookies(
    headers: &HashMap<String, String>,
    cookies_opt: Option<&Value>,
) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if k.trim().eq_ignore_ascii_case("cookie") {
            parse_cookie_string(v, &mut out)?;
        }
    }
    match cookies_opt {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) => parse_cookie_string(s, &mut out)?,
        Some(Value::Object(map)) => {
            for (raw_name, raw_val) in map {
                let name = raw_name.trim();
                if !is_valid_cookie_name(name) {
                    return Err("SRC_RUNTIME: invalid cookie name".into());
                }
                match raw_val {
                    Value::Null => {
                        out.remove(name);
                    }
                    Value::String(val) => {
                        let val = val.trim();
                        if !is_valid_cookie_value(val) {
                            return Err("SRC_RUNTIME: invalid cookie value".into());
                        }
                        if val.is_empty() {
                            out.remove(name);
                        } else {
                            if !out.contains_key(name) && out.len() >= MAX_COOKIES_PER_REQUEST {
                                return Err("SRC_RUNTIME: cookie count limit exceeded".into());
                            }
                            out.insert(name.to_string(), val.to_string());
                        }
                    }
                    _ => return Err("SRC_RUNTIME: cookie value must be a string or null".into()),
                }
            }
        }
        Some(_) => return Err("SRC_RUNTIME: fetch cookies must be an object or string".into()),
    }
    if format_cookie_header(&out).is_some_and(|formatted| formatted.len() > MAX_COOKIE_HEADER_BYTES) {
        return Err("SRC_RUNTIME: cookie header exceeds 8 KB limit".into());
    }
    Ok(out)
}

fn is_expired_set_cookie_attr(attrs: &str) -> bool {
    for raw_attr in attrs.split(';') {
        let attr = raw_attr.trim();
        if let Some((k, v)) = attr.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("max-age") {
                if val.parse::<i64>().is_ok_and(|secs| secs <= 0) {
                    return true;
                }
            } else if key.eq_ignore_ascii_case("expires")
                && (val.contains("1970") || val.contains("1969"))
            {
                return true;
            }
        }
    }
    false
}

fn extract_set_cookies(
    headers: &reqwest::header::HeaderMap,
    collected: &mut BTreeMap<String, String>,
    active: &mut BTreeMap<String, String>,
) {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        let (pair, attrs) = match raw.split_once(';') {
            Some((p, rest)) => (p, rest),
            None => (raw, ""),
        };
        let Some((raw_name, raw_value)) = pair.split_once('=') else {
            continue;
        };
        let name = raw_name.trim();
        let value = raw_value.trim();
        if !is_valid_cookie_name(name) || !is_valid_cookie_value(value) {
            continue;
        }
        let cleared = value.is_empty() || is_expired_set_cookie_attr(attrs);
        if !collected.contains_key(name) && collected.len() >= MAX_COOKIES_PER_REQUEST {
            continue;
        }
        if cleared {
            collected.insert(name.to_string(), String::new());
            active.remove(name);
        } else {
            collected.insert(name.to_string(), value.to_string());
            if active.contains_key(name) || active.len() < MAX_COOKIES_PER_REQUEST {
                active.insert(name.to_string(), value.to_string());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_redirect_hop(
    status: u16,
    initial_origin: &str,
    next: &url::Url,
    hop_cookies_allowed: &mut bool,
    active_cookies: &mut BTreeMap<String, String>,
    active_method: &mut String,
    active_body: &mut Option<Vec<u8>>,
    active_headers: &mut HashMap<String, String>,
) {
    if origin_string(next) != initial_origin {
        *hop_cookies_allowed = false;
        active_cookies.clear();
        active_headers.retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
    }
    if status == 303 || ((status == 301 || status == 302) && active_method == "POST") {
        *active_method = "GET".to_string();
        *active_body = None;
        active_headers.retain(|k, _| {
            !k.eq_ignore_ascii_case("content-type") && !k.eq_ignore_ascii_case("content-length")
        });
    }
}

#[cfg(test)]
fn parse_fetch_redirect_mode(value: Option<&Value>) -> Result<bool, String> {
    match value {
        None | Some(Value::Null) => Ok(true),
        Some(Value::String(s)) if s == "follow" => Ok(true),
        Some(Value::String(s)) if s == "manual" => Ok(false),
        _ => Err("SRC_RUNTIME: fetch redirect only supports follow or manual".into()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_host_attempt(
    method_upper: &str,
    target: &url::Url,
    headers: &HashMap<String, String>,
    body: Option<&[u8]>,
    cookie_header: Option<&str>,
    timeout: Duration,
    public_dns: bool,
    precomputed: Option<(crate::net::ProxyRoute, &crate::proxy::Config, bool)>,
) -> Result<reqwest::Response, (String, bool)> {
    let (pinned_url, client) = match precomputed {
        Some((route, config, strict)) => route
            .client_for_target(target.clone(), strict, config, public_dns)
            .await
            .map_err(|e| (e, true))?,
        None => crate::net::client_for_dns(target.as_str(), public_dns)
            .await
            .map_err(|e| (e, true))?,
    };
    let req_method = reqwest::Method::from_bytes(method_upper.as_bytes())
        .map_err(|_| ("SRC_RUNTIME: invalid HTTP method".to_string(), true))?;
    let mut req = client.request(req_method, pinned_url).timeout(timeout);
    for (k, v) in headers {
        if !is_forbidden_header(k) {
            req = req.header(k.as_str(), v.as_str());
        }
    }
    if let Some(cookie) = cookie_header {
        req = req.header(reqwest::header::COOKIE, cookie);
    }
    if let Some(b) = body {
        if matches!(method_upper, "POST" | "PUT" | "DELETE") {
            req = req.body(b.to_vec());
        }
    }
    req.send().await.map_err(|e| {
        let pre_connect = e.is_connect();
        let msg = crate::net::err_text(&e);
        let safe_before_request = pre_connect
            || msg.contains("InvalidContentType")
            || msg.contains("corrupt message")
            || msg.contains("handshake")
            || msg.contains("DNS")
            || msg.contains("dns");
        (msg, safe_before_request)
    })
}

struct HostHttpResponse {
    ok: bool,
    status: u16,
    url: String,
    headers: HashMap<String, String>,
    cookies: BTreeMap<String, String>,
    cookie_header: String,
    text: String,
    body_base64: Option<String>,
}

#[cfg(test)]
fn parse_fetch_response_type(value: Option<&Value>) -> Result<bool, String> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::String(s)) if s == "text" => Ok(false),
        Some(Value::String(s)) if s == "base64" => Ok(true),
        _ => Err("SRC_RUNTIME: fetch responseType only supports text or base64".into()),
    }
}

async fn decode_host_http_response(
    mut resp: reqwest::Response,
    final_url: String,
    max_response_bytes: usize,
    as_base64: bool,
    cookies: BTreeMap<String, String>,
) -> Result<HostHttpResponse, String> {
    let status = resp.status().as_u16();
    let mut resp_headers = HashMap::with_capacity(resp.headers().len());
    for (k, v) in resp.headers() {
        let name = k.as_str().to_ascii_lowercase();
        if name == "set-cookie" {
            continue;
        }
        if let Ok(val) = v.to_str() {
            resp_headers.insert(name, val.to_string());
        }
    }

    let initial_cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map(|n| n.min(max_response_bytes))
        .unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp.chunk().await.map_err(|e| crate::net::err_text(&e))? {
        if bytes.len() + chunk.len() > max_response_bytes {
            return Err(format!("SRC_PARSE_BODY_LIMIT:{}", max_response_bytes / 1024));
        }
        bytes.extend_from_slice(&chunk);
    }

    let (text, body_base64) = if as_base64 {
        (String::new(), Some(B64_STD.encode(&bytes)))
    } else {
        let text = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        };
        (text, None)
    };
    let cookie_header = format_cookie_header(&cookies).unwrap_or_default();
    Ok(HostHttpResponse {
        ok: (200..300).contains(&status),
        status,
        url: final_url,
        headers: resp_headers,
        cookies,
        cookie_header,
        text,
        body_base64,
    })
}

#[allow(clippy::too_many_arguments)]
async fn host_http_request_raw(
    method: &str,
    raw_url: &str,
    headers: &HashMap<String, String>,
    body: Option<&[u8]>,
    allowed_origins: Option<&[String]>,
    cookie_origins: &[String],
    initial_cookies: BTreeMap<String, String>,
    follow_redirects: bool,
    max_request_body_bytes: usize,
    max_response_bytes: usize,
    timeout_secs: u64,
    as_base64: bool,
) -> Result<HostHttpResponse, String> {
    let method_upper = method.trim().to_ascii_uppercase();
    if !matches!(method_upper.as_str(), "GET" | "POST" | "HEAD" | "PUT" | "DELETE") {
        return Err(format!("SRC_RUNTIME: unsupported HTTP method: {method_upper}"));
    }
    if let Some(b) = body {
        if b.len() > max_request_body_bytes {
            return Err(format!(
                "SRC_RUNTIME: request body exceeds {} KB limit",
                max_request_body_bytes / 1024
            ));
        }
    }

    let mut current = crate::network_policy::parse_target(raw_url)?;
    if current.scheme() != "https" && crate::network_policy::strict_security() {
        return Err("SEC_POLICY_HTTPS_ONLY".into());
    }
    if let Some(origins) = allowed_origins {
        if !origin_allowed(&current, origins) {
            return Err(format!(
                "SEC_POLICY_ALLOWLIST:{}",
                current.host_str().unwrap_or("")
            ));
        }
    }

    let strict = crate::network_policy::strict_security();
    let initial_origin = origin_string(&current);
    let mut hop_cookies_allowed =
        !cookie_origins.is_empty() && origin_allowed(&current, cookie_origins);
    let mut active_cookies = if hop_cookies_allowed {
        initial_cookies
    } else {
        BTreeMap::new()
    };
    let mut collected_cookies = BTreeMap::new();
    let mut active_method = method_upper;
    let mut active_body = body.map(|b| b.to_vec());
    let mut active_headers = headers.clone();
    let timeout = Duration::from_secs(timeout_secs.clamp(2, 60));
    for hop in 0..=MAX_REDIRECTS {
        let host = current
            .host_str()
            .ok_or_else(|| "SRC_RUNTIME: URL missing host".to_string())?
            .to_string();
        if current.scheme() != "https" && strict {
            return Err("SEC_POLICY_HTTPS_ONLY".into());
        }
        let is_idempotent = matches!(active_method.as_str(), "GET" | "HEAD");
        let cookie_hdr = if hop_cookies_allowed {
            format_cookie_header(&active_cookies)
        } else {
            None
        };
        let hop_strict = crate::network_policy::strict_security();
        let proxy_cfg = crate::proxy::snapshot();
        let snap = if proxy_cfg.mode == crate::proxy::Mode::System {
            Some(crate::net_pool::warm_proxy_snapshot().await)
        } else {
            None
        };
        let route = crate::net::ProxyRoute::for_config_with_snapshot(
            &proxy_cfg,
            &current,
            snap.as_deref(),
        );
        let proxy_active = route.active;
        let use_public_dns = !proxy_active && crate::net::prefers_public_dns(&host);
        let resp = match send_host_attempt(
            &active_method,
            &current,
            &active_headers,
            active_body.as_deref(),
            cookie_hdr.as_deref(),
            timeout,
            use_public_dns,
            Some((route, &proxy_cfg, hop_strict)),
        )
        .await
        {
            Ok(r) => {
                if use_public_dns {
                    crate::net::mark_public_dns(&host, true);
                }
                r
            }
            Err((first_err, safe_pre_connect)) => {
                if use_public_dns {
                    crate::net::mark_public_dns(&host, false);
                }
                if crate::net::is_proxy_error(&first_err) {
                    crate::net::heal_client(&first_err);
                } else {
                    crate::net_pool::heal_host_for_error(&first_err, &host);
                }
                let can_fallback = !proxy_active
                    && crate::media_dns::eligible(&current, &first_err)
                    && (is_idempotent || safe_pre_connect);
                if can_fallback {
                    let retry_public = !use_public_dns;
                    match send_host_attempt(
                        &active_method,
                        &current,
                        &active_headers,
                        active_body.as_deref(),
                        cookie_hdr.as_deref(),
                        timeout,
                        retry_public,
                        None,
                    )
                    .await
                    {
                        Ok(r) => {
                            if retry_public {
                                crate::net::mark_public_dns(&host, true);
                            }
                            r
                        }
                        Err((retry_err, _)) => {
                            if retry_public {
                                crate::net::mark_public_dns(&host, false);
                            }
                            if retry_public
                                && (retry_err.contains("NET_DNS_DOH")
                                    || retry_err.contains("备用 DNS"))
                            {
                                return Err(first_err);
                            }
                            return Err(retry_err);
                        }
                    }
                } else {
                    return Err(first_err);
                }
            }
        };
        if hop_cookies_allowed {
            extract_set_cookies(resp.headers(), &mut collected_cookies, &mut active_cookies);
        }
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if !follow_redirects {
                return decode_host_http_response(
                    resp,
                    current.into(),
                    max_response_bytes,
                    as_base64,
                    collected_cookies,
                )
                .await;
            }
            if hop == MAX_REDIRECTS {
                return Err("NET_REDIRECT_LIMIT".into());
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "NET_REDIRECT_MISSING_LOCATION".to_string())?;
            let next = crate::network_policy::redirect_target(&current, loc)?;
            if let Some(origins) = allowed_origins {
                if !origin_allowed(&next, origins) {
                    return Err(format!(
                        "NET_REDIRECT_CROSS_ORIGIN:{}",
                        next.host_str().unwrap_or("")
                    ));
                }
            }
            apply_redirect_hop(
                status,
                &initial_origin,
                &next,
                &mut hop_cookies_allowed,
                &mut active_cookies,
                &mut active_method,
                &mut active_body,
                &mut active_headers,
            );
            current = next;
            continue;
        }

        return decode_host_http_response(
            resp,
            current.into(),
            max_response_bytes,
            as_base64,
            collected_cookies,
        )
        .await;
    }
    Err("NET_REDIRECT_ABORTED".into())
}

/// Strictly validated HTTP fetch shared by `host.fetch` and `source_import` / `source_check_update`.
pub(crate) async fn host_http_request(
    method: &str,
    raw_url: &str,
    headers: &HashMap<String, String>,
    body: Option<&[u8]>,
    allowed_origins: Option<&[String]>,
    max_response_bytes: usize,
    timeout_secs: u64,
) -> Result<Value, String> {
    host_http_request_with_body_limit(
        method,
        raw_url,
        headers,
        body,
        allowed_origins,
        MAX_REQUEST_BODY_BYTES + 4096,
        max_response_bytes,
        timeout_secs,
    )
    .await
}

/// Host-internal HTTP fetch with an explicit request body limit (used by short-link upload
/// without loosening plugin `host.fetch`'s `MAX_REQUEST_BODY_BYTES`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn host_http_request_with_body_limit(
    method: &str,
    raw_url: &str,
    headers: &HashMap<String, String>,
    body: Option<&[u8]>,
    allowed_origins: Option<&[String]>,
    max_request_body_bytes: usize,
    max_response_bytes: usize,
    timeout_secs: u64,
) -> Result<Value, String> {
    let resp = host_http_request_raw(
        method,
        raw_url,
        headers,
        body,
        allowed_origins,
        &[],
        BTreeMap::new(),
        true,
        max_request_body_bytes,
        max_response_bytes,
        timeout_secs,
        false,
    )
    .await?;
    let mut resp_headers = serde_json::Map::with_capacity(resp.headers.len());
    for (k, v) in resp.headers {
        resp_headers.insert(k, Value::String(v));
    }
    Ok(json!({
        "ok": resp.ok,
        "status": resp.status,
        "url": resp.url,
        "headers": resp_headers,
        "text": resp.text,
    }))
}

fn fast_html_hash(bytes: &[u8]) -> (u64, u64) {
    const K1: u64 = 0x517c_c1b7_2722_0a95;
    const K2: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut h1 = (bytes.len() as u64).wrapping_mul(K1) ^ 0xcbf2_9ce4_8422_2325;
    let mut h2 = (bytes.len() as u64).wrapping_mul(K2) ^ 0x8422_2325_cbf2_9ce4;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let w = u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        h1 = (h1.rotate_left(5) ^ w).wrapping_mul(K1);
        h2 = (h2.rotate_left(13) ^ w.wrapping_add(K2)).wrapping_mul(K2);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        let w = u64::from_le_bytes(tail);
        h1 = (h1.rotate_left(5) ^ w).wrapping_mul(K1);
        h2 = (h2.rotate_left(13) ^ w.wrapping_add(K2)).wrapping_mul(K2);
    }
    h1 ^= h1 >> 33;
    h2 ^= h2 >> 29;
    (h1, h2)
}

struct HtmlDocCache {
    entries: Vec<((u64, u64), usize, Rc<Document>)>,
    total_bytes: usize,
}

impl HtmlDocCache {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            total_bytes: 0,
        }
    }

    fn get_or_parse(&mut self, html: &str) -> Rc<Document> {
        let hash = fast_html_hash(html.as_bytes());
        let bytes = html.len();
        if let Some(idx) = self
            .entries
            .iter()
            .position(|(h, len, _)| *h == hash && *len == bytes)
        {
            let entry = self.entries.remove(idx);
            self.entries.push(entry);
            return Rc::clone(&self.entries[self.entries.len() - 1].2);
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_CACHED_HTML_DOCS
                || self.total_bytes.saturating_add(bytes) > MAX_CACHED_HTML_TOTAL_BYTES)
        {
            let (_, evicted_bytes, _) = self.entries.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
        }
        let doc = Rc::new(Document::from(html));
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.push((hash, bytes, Rc::clone(&doc)));
        doc
    }
}

fn host_error_obj<'js>(ctx: &Ctx<'js>, err: String) -> rquickjs::Result<rquickjs::Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("__hostError", err)?;
    Ok(obj.into_value())
}

fn run_html_query_js<'js>(
    ctx: &Ctx<'js>,
    call_state: &RefCell<Option<ActiveCallState>>,
    html: &str,
    selector: &str,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    if html.len() > MAX_HTML_BYTES {
        return host_error_obj(ctx, "SRC_PARSE_HTML_LIMIT".into());
    }
    if selector.trim().is_empty() || selector.len() > 256 {
        return host_error_obj(ctx, "SRC_RUNTIME: invalid CSS selector".into());
    }
    let doc = {
        let mut borrow = call_state.borrow_mut();
        let Some(st) = borrow.as_mut() else {
            drop(borrow);
            return host_error_obj(ctx, "SRC_RUNTIME: inactive sandbox call".into());
        };
        st.used_html_query = true;
        st.html_cache.get_or_parse(html)
    };
    let arr = Array::new(ctx.clone())?;
    let mut lazy_indices: Vec<usize> = Vec::new();
    let mut lazy_node_ids: Vec<NodeId> = Vec::new();
    for (idx, node) in doc.select(selector).iter().take(MAX_HTML_RESULTS).enumerate() {
        let item = Object::new(ctx.clone())?;
        let attrs = Object::new(ctx.clone())?;
        let mut lazy_id = None;
        if let Some(el) = node.nodes().first() {
            for attr in el.attrs() {
                attrs.set(&*attr.name.local, &*attr.value)?;
            }
            if el.children_it(false).next().is_some() {
                lazy_id = Some(el.id);
            }
        }
        item.set("text", &*node.text())?;
        item.set("html", "")?;
        item.set("attrs", attrs)?;
        if let Some(node_id) = lazy_id {
            lazy_indices.push(idx);
            lazy_node_ids.push(node_id);
        }
        arr.set(idx, item)?;
    }
    if lazy_node_ids.is_empty() {
        return Ok(arr.into_value());
    }
    let indices_arr = Array::new(ctx.clone())?;
    for (slot, item_idx) in lazy_indices.into_iter().enumerate() {
        indices_arr.set(slot, item_idx as u32)?;
    }
    {
        let mut borrow = call_state.borrow_mut();
        let Some(st) = borrow.as_mut() else {
            drop(borrow);
            return host_error_obj(ctx, "SRC_RUNTIME: inactive sandbox call".into());
        };
        if !st
            .owned_html_docs
            .iter()
            .any(|existing| Rc::ptr_eq(existing, &doc))
        {
            st.owned_html_docs.push(Rc::clone(&doc));
        }
    }
    let doc_weak: RcWeak<Document> = Rc::downgrade(&doc);
    let read_html = Function::new(ctx.clone(), move |slot: usize| -> String {
        let Some(doc) = doc_weak.upgrade() else {
            return String::new();
        };
        lazy_node_ids
            .get(slot)
            .map(|&id| NodeRef::new(id, &doc.tree).inner_html().to_string())
            .unwrap_or_default()
    })?;
    let wrapper = Object::new(ctx.clone())?;
    wrapper.set("__lazyHtmlItems", arr)?;
    wrapper.set("__lazyHtmlIndices", indices_arr)?;
    wrapper.set("__lazyHtmlRead", read_html)?;
    Ok(wrapper.into_value())
}

enum AsyncFetchPayload {
    Http(HostHttpResponse),
    Browser(super::browser_fetch::BrowserFetchResponse),
}

struct AsyncFetchCompletion {
    id: u64,
    is_browser: bool,
    browser_elapsed_ms: u64,
    outcome: Result<AsyncFetchPayload, String>,
}

struct DynamicBrowserGuard {
    counter: Option<Arc<AtomicUsize>>,
}

impl DynamicBrowserGuard {
    fn new(counter: Option<Arc<AtomicUsize>>) -> Self {
        if let Some(ref c) = counter {
            c.fetch_add(1, Ordering::AcqRel);
        }
        Self { counter }
    }
}

impl Drop for DynamicBrowserGuard {
    fn drop(&mut self) {
        if let Some(ref c) = self.counter {
            c.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct AsyncFetchState {
    next_id: u64,
    tx: tokio::sync::mpsc::UnboundedSender<AsyncFetchCompletion>,
    sem: Arc<tokio::sync::Semaphore>,
    in_flight: HashMap<u64, tokio::task::AbortHandle>,
    in_flight_browser: usize,
    dynamic_browser_in_flight: Arc<AtomicUsize>,
}

impl AsyncFetchState {
    fn new() -> (Self, tokio::sync::mpsc::UnboundedReceiver<AsyncFetchCompletion>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (
            Self {
                next_id: 1,
                tx,
                sem: Arc::new(tokio::sync::Semaphore::new(MAX_ASYNC_FETCH_CONCURRENT)),
                in_flight: HashMap::new(),
                in_flight_browser: 0,
                dynamic_browser_in_flight: Arc::new(AtomicUsize::new(0)),
            },
            rx,
        )
    }
}

impl Drop for AsyncFetchState {
    fn drop(&mut self) {
        for (_, handle) in self.in_flight.drain() {
            handle.abort();
        }
    }
}

struct ActiveCallState {
    trace: Option<super::fetch_trace::Call>,
    store: Arc<SourceStore>,
    source_id: String,
    source_name: String,
    auth_token: Option<String>,
    timeout_ms: u64,
    network_mode_browser: bool,
    allow_interactive_browser: bool,
    interactive_budget: Option<Arc<AtomicBool>>,
    detail_playback_read: Option<(DetailPlaybackReadScope, DetailPlaybackReadKind)>,
    allowed_origins: Rc<Vec<String>>,
    navigation_origins: Rc<Vec<String>>,
    publish_origins: Rc<Vec<String>>,
    cookie_origins: Rc<Vec<String>>,
    fetch_handle: tokio::runtime::Handle,
    deadline: Instant,
    deadline_extra_ms: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    active_epoch: Option<u64>,
    crypto_vault: CryptoVault,
    html_cache: HtmlDocCache,
    owned_html_docs: Vec<Rc<Document>>,
    used_html_query: bool,
    async_fetches: AsyncFetchState,
}

struct CallStateGuard {
    slot: Rc<RefCell<Option<ActiveCallState>>>,
}

impl CallStateGuard {
    fn install(slot: &Rc<RefCell<Option<ActiveCallState>>>, state: ActiveCallState) -> Self {
        *slot.borrow_mut() = Some(state);
        Self {
            slot: Rc::clone(slot),
        }
    }

    fn take_cleanup_flags(&self) -> (bool, bool) {
        self.slot
            .borrow_mut()
            .take()
            .map_or((false, false), |st| {
                (st.used_html_query, !st.async_fetches.in_flight.is_empty())
            })
    }
}

impl Drop for CallStateGuard {
    fn drop(&mut self) {
        *self.slot.borrow_mut() = None;
    }
}

struct InterruptGuard<'a> {
    rt: &'a Runtime,
}

impl Drop for InterruptGuard<'_> {
    fn drop(&mut self) {
        self.rt.set_interrupt_handler(None);
    }
}

fn serde_value_to_js<'js>(
    ctx: &Ctx<'js>,
    val: &Value,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    match val {
        Value::Null => Ok(rquickjs::Value::new_null(ctx.clone())),
        Value::Bool(b) => Ok(rquickjs::Value::new_bool(ctx.clone(), *b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if let Ok(i32_val) = i32::try_from(i) {
                    return Ok(rquickjs::Value::new_int(ctx.clone(), i32_val));
                }
                return Ok(rquickjs::Value::new_float(ctx.clone(), i as f64));
            }
            if let Some(u) = n.as_u64() {
                if let Ok(i32_val) = i32::try_from(u) {
                    return Ok(rquickjs::Value::new_int(ctx.clone(), i32_val));
                }
                return Ok(rquickjs::Value::new_float(ctx.clone(), u as f64));
            }
            Ok(rquickjs::Value::new_float(
                ctx.clone(),
                n.as_f64().unwrap_or(0.0),
            ))
        }
        Value::String(s) => Ok(rquickjs::String::from_str(ctx.clone(), s)?.into_value()),
        Value::Array(items) => {
            let arr = Array::new(ctx.clone())?;
            for (idx, item) in items.iter().enumerate() {
                arr.set(idx, serde_value_to_js(ctx, item)?)?;
            }
            Ok(arr.into_value())
        }
        Value::Object(map) => {
            let obj = Object::new(ctx.clone())?;
            for (k, v) in map {
                let js_v = serde_value_to_js(ctx, v)?;
                if k == "__proto__" {
                    obj.prop(
                        k.as_str(),
                        Property::from(js_v).enumerable().writable().configurable(),
                    )?;
                } else {
                    obj.set(k.as_str(), js_v)?;
                }
            }
            Ok(obj.into_value())
        }
    }
}

fn js_float_to_serde(f: f64) -> Value {
    if !f.is_finite() {
        return Value::Null;
    }
    if f == 0.0 {
        return Value::Number(serde_json::Number::from(0u64));
    }
    if f.fract() == 0.0 && (-9_007_199_254_740_991.0..=9_007_199_254_740_991.0).contains(&f) {
        if f > 0.0 {
            return Value::Number(serde_json::Number::from(f as u64));
        }
        return Value::Number(serde_json::Number::from(f as i64));
    }
    serde_json::Number::from_f64(f)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

enum FastJsConvertErr {
    Fallback,
    Js(rquickjs::Error),
}

fn try_js_value_to_serde<'js>(
    val: &rquickjs::Value<'js>,
    object_proto: &Object<'js>,
    to_json_atom: &Atom<'js>,
    depth: usize,
    budget: &mut usize,
) -> Result<Value, FastJsConvertErr> {
    if depth >= MAX_JS_VALUE_DEPTH || *budget == 0 {
        return Err(FastJsConvertErr::Fallback);
    }
    *budget -= 1;
    match val.type_of() {
        Type::Undefined
        | Type::Null
        | Type::Uninitialized
        | Type::Symbol
        | Type::Function
        | Type::Constructor => Ok(Value::Null),
        Type::Bool => Ok(Value::Bool(val.as_bool().unwrap_or(false))),
        Type::Int => Ok(Value::Number(serde_json::Number::from(
            val.as_int().unwrap_or(0),
        ))),
        Type::Float => Ok(js_float_to_serde(val.as_float().unwrap_or(f64::NAN))),
        Type::String => {
            let s = val.as_string().ok_or(FastJsConvertErr::Fallback)?;
            let owned = s.to_string().map_err(|_| FastJsConvertErr::Fallback)?;
            Ok(Value::String(owned))
        }
        Type::Array => {
            let arr = val.as_array().ok_or(FastJsConvertErr::Fallback)?;
            if arr
                .as_object()
                .contains_key(to_json_atom.clone())
                .map_err(FastJsConvertErr::Js)?
            {
                return Err(FastJsConvertErr::Fallback);
            }
            let len = arr.len();
            if len > *budget {
                return Err(FastJsConvertErr::Fallback);
            }
            let mut out = Vec::with_capacity(len.min(1024));
            for idx in 0..len {
                let item: rquickjs::Value<'js> = arr.get(idx).map_err(FastJsConvertErr::Js)?;
                out.push(try_js_value_to_serde(
                    &item,
                    object_proto,
                    to_json_atom,
                    depth + 1,
                    budget,
                )?);
            }
            Ok(Value::Array(out))
        }
        Type::Object => {
            let obj = val.as_object().ok_or(FastJsConvertErr::Fallback)?;
            let is_plain = match obj.get_prototype() {
                None => true,
                Some(proto) => proto == *object_proto,
            };
            if !is_plain {
                return Err(FastJsConvertErr::Fallback);
            }
            if obj
                .contains_key(to_json_atom.clone())
                .map_err(FastJsConvertErr::Js)?
            {
                return Err(FastJsConvertErr::Fallback);
            }
            let mut map = serde_json::Map::new();
            for entry in obj.props::<String, rquickjs::Value<'js>>() {
                if *budget == 0 {
                    return Err(FastJsConvertErr::Fallback);
                }
                let (k, v) = entry.map_err(FastJsConvertErr::Js)?;
                if matches!(
                    v.type_of(),
                    Type::Undefined
                        | Type::Uninitialized
                        | Type::Symbol
                        | Type::Function
                        | Type::Constructor
                ) {
                    continue;
                }
                map.insert(
                    k,
                    try_js_value_to_serde(&v, object_proto, to_json_atom, depth + 1, budget)?,
                );
            }
            Ok(Value::Object(map))
        }
        _ => Err(FastJsConvertErr::Fallback),
    }
}

enum SimpleJsConvertErr {
    Limit,
    Js(rquickjs::Error),
}

fn simple_js_to_serde<'js>(
    val: &rquickjs::Value<'js>,
    depth: usize,
    budget: &mut usize,
) -> Result<Value, SimpleJsConvertErr> {
    if depth >= 16 || *budget == 0 {
        return Err(SimpleJsConvertErr::Limit);
    }
    *budget -= 1;
    Ok(match val.type_of() {
        Type::Undefined
        | Type::Null
        | Type::Uninitialized
        | Type::Symbol
        | Type::Function
        | Type::Constructor => Value::Null,
        Type::Bool => Value::Bool(val.as_bool().unwrap_or(false)),
        Type::Int => Value::Number(serde_json::Number::from(val.as_int().unwrap_or(0))),
        Type::Float => js_float_to_serde(val.as_float().unwrap_or(f64::NAN)),
        Type::String => Value::String(
            val.as_string()
                .and_then(|s| s.to_string().ok())
                .unwrap_or_default(),
        ),
        Type::Array => {
            let Some(arr) = val.as_array() else {
                return Ok(Value::Null);
            };
            let len = arr.len();
            if len > *budget {
                return Err(SimpleJsConvertErr::Limit);
            }
            let mut out = Vec::with_capacity(len.min(64));
            for i in 0..len {
                let item: rquickjs::Value<'js> = arr.get(i).map_err(SimpleJsConvertErr::Js)?;
                out.push(simple_js_to_serde(&item, depth + 1, budget)?);
            }
            Value::Array(out)
        }
        Type::Object => {
            let Some(obj) = val.as_object() else {
                return Ok(Value::Null);
            };
            let mut map = serde_json::Map::new();
            for entry in obj.props::<String, rquickjs::Value<'js>>() {
                if *budget == 0 {
                    return Err(SimpleJsConvertErr::Limit);
                }
                let (k, v) = entry.map_err(SimpleJsConvertErr::Js)?;
                if matches!(
                    v.type_of(),
                    Type::Undefined
                        | Type::Uninitialized
                        | Type::Symbol
                        | Type::Function
                        | Type::Constructor
                ) {
                    continue;
                }
                map.insert(k, simple_js_to_serde(&v, depth + 1, budget)?);
            }
            Value::Object(map)
        }
        _ => Value::Null,
    })
}

fn as_plain_js_object<'a, 'js>(val: &'a rquickjs::Value<'js>) -> Option<&'a Object<'js>> {
    (val.type_of() == Type::Object)
        .then(|| val.as_object())
        .flatten()
}

fn read_opt_js_string<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Option<String>> {
    let val: rquickjs::Value<'js> = obj.get(key)?;
    Ok(val.as_string().and_then(|s| s.to_string().ok()))
}

fn read_opt_js_u64<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Option<u64>> {
    let val: rquickjs::Value<'js> = obj.get(key)?;
    match val.type_of() {
        Type::Int => Ok(val.as_int().and_then(|i| u64::try_from(i).ok())),
        Type::Float => {
            let f = val.as_float().unwrap_or(f64::NAN);
            if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0 {
                Ok(Some(f as u64))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

fn read_opt_js_bool<'js>(obj: &Object<'js>, key: &str) -> rquickjs::Result<Option<bool>> {
    let val: rquickjs::Value<'js> = obj.get(key)?;
    match val.type_of() {
        Type::Bool => Ok(val.as_bool()),
        _ => Ok(None),
    }
}

fn is_publish_only_url(
    raw_url: &str,
    publish_origins: &[String],
    business_origins: &[String],
) -> bool {
    if publish_origins.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return false;
    };
    origin_allowed(&parsed, publish_origins) && !origin_allowed(&parsed, business_origins)
}

const MAX_BROWSER_FETCH_DEADLINE_EXT_MS: u64 = 240_000;

fn browser_fetch_response_to_js<'js>(
    ctx: &Ctx<'js>,
    resp: super::browser_fetch::BrowserFetchResponse,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("ok", resp.ok)?;
    obj.set("status", resp.status)?;
    obj.set("url", resp.url)?;
    let hdrs = Object::new(ctx.clone())?;
    for (k, v) in resp.headers {
        hdrs.set(k, v)?;
    }
    obj.set("headers", hdrs)?;
    let cookies = Object::new(ctx.clone())?;
    for (k, v) in resp.cookies {
        cookies.set(k, v)?;
    }
    obj.set("cookies", cookies)?;
    obj.set("cookieHeader", resp.cookie_header)?;
    obj.set("text", resp.text)?;
    Ok(obj.into_value())
}

fn persisted_seed_cookies_for_browser_req(
    source_id: &str,
    raw_url: &str,
    cookie_origins: &[String],
) -> BTreeMap<String, String> {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return BTreeMap::new();
    };
    super::clearance::persisted_cookies_for_origin(source_id, &parsed, cookie_origins)
}

fn sync_browser_response_clearance(
    source_id: &str,
    cookie_origins: &[String],
    resp: &super::browser_fetch::BrowserFetchResponse,
) {
    if cookie_origins.is_empty() {
        return;
    }
    if super::browser_fetch::looks_like_challenge_page(resp.status, "", &resp.text) {
        return;
    }
    let Ok(final_url) = url::Url::parse(&resp.url) else {
        return;
    };
    if !origin_allowed(&final_url, cookie_origins) {
        return;
    }
    let final_origin = origin_string(&final_url);
    let _ = super::clearance::record_browser_cookies(
        source_id,
        &final_origin,
        &resp.cookies,
        resp.user_agent.as_deref(),
        "auto",
        false,
    );
}

#[allow(clippy::too_many_arguments)]
async fn execute_http_with_clearance(
    source_id: String,
    source_name: String,
    parsed: ParsedFetchRequest,
    allowed_origins: Vec<String>,
    navigation_origins: Vec<String>,
    publish_origins: Vec<String>,
    cookie_origins: Vec<String>,
    allow_interactive_browser: bool,
    interactive_budget: Option<Arc<AtomicBool>>,
    remaining: Duration,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    active_epoch: Option<u64>,
    dynamic_browser_in_flight: Option<Arc<AtomicUsize>>,
    trace: Option<super::fetch_trace::Call>,
) -> (Result<AsyncFetchPayload, String>, u64) {
    let parsed_url = url::Url::parse(&parsed.url).ok();
    let origin_key = parsed_url.as_ref().map(origin_string);
    let cookies_eligible = parsed_url
        .as_ref()
        .is_some_and(|u| !cookie_origins.is_empty() && origin_allowed(u, &cookie_origins))
        && !is_publish_only_url(&parsed.url, &publish_origins, &cookie_origins);
    let browser_fallback_eligible = cookies_eligible
        && parsed.method.trim().eq_ignore_ascii_case("GET")
        && !parsed.as_base64
        && parsed.follow_redirects
        && parsed.body.is_none();

    if browser_fallback_eligible {
        if let Some(ref origin) = origin_key {
            if super::clearance::should_prefer_browser(&source_id, origin) {
                let _guard = DynamicBrowserGuard::new(dynamic_browser_in_flight.clone());
                let bf_started = Instant::now();
                let seed_browser_cookies = persisted_seed_cookies_for_browser_req(
                    &source_id,
                    &parsed.url,
                    &cookie_origins,
                );
                let bf_req = super::browser_fetch::BrowserFetchRequest {
                    trace: trace.map(super::fetch_trace::Call::new_read),
                    source_id: source_id.clone(),
                    source_name,
                    url: parsed.url,
                    headers: parsed.headers,
                    request_cookies: parsed.request_cookies,
                    seed_cookies: seed_browser_cookies,
                    allowed_origins,
                    navigation_origins,
                    cookie_origins: cookie_origins.clone(),
                    timeout_ms: parsed
                        .timeout_ms
                        .max(super::browser_fetch::DEFAULT_BROWSER_FETCH_TIMEOUT_MS),
                    browser_ready_html: Vec::new(),
                    wait_for_selector: None,
                    wait_ms: 0,
                    render: false,
                    allow_interactive: allow_interactive_browser,
                    interactive_budget,
                    manual_capture: false,
                    allow_any_https_nav: false,
                    cancel_flag,
                    cancel_notify,
                };
                let res = execute_cancellable_browser_fetch(bf_req, active_epoch).await;
                let elapsed_ms = bf_started.elapsed().as_millis().min(125_000) as u64;
                if let Ok(ref resp) = res {
                    sync_browser_response_clearance(&source_id, &cookie_origins, resp);
                }
                return (res.map(AsyncFetchPayload::Browser), elapsed_ms);
            }
        }
    }

    let prepared = match parsed_url.as_ref() {
        Some(u) if cookies_eligible => super::clearance::prepare_http_request(
            &source_id,
            u,
            &cookie_origins,
            &parsed.request_cookies,
        ),
        _ => super::clearance::PreparedHttpClearance {
            cookies: parsed.request_cookies.clone(),
            learned_ua: None,
            sent_cf_clearance: None,
        },
    };
    let mut http_headers = parsed.headers.clone();
    if let Some(ref ua) = prepared.learned_ua {
        let has_ua = http_headers
            .keys()
            .any(|k| k.trim().eq_ignore_ascii_case("user-agent"));
        if !has_ua {
            http_headers.insert("User-Agent".to_string(), ua.clone());
        }
    }

    let req_timeout_secs = (parsed.timeout_ms / 1000)
        .clamp(2, 20)
        .min(remaining.as_secs().max(1));
    let read_trace = fetch_trace::Read::for_request(trace);
    let http_started = read_trace.map(|_| Instant::now());
    let request = host_http_request_raw(
        &parsed.method,
        &parsed.url,
        &http_headers,
        parsed.body.as_deref(),
        Some(allowed_origins.as_slice()),
        cookie_origins.as_slice(),
        prepared.cookies,
        parsed.follow_redirects,
        MAX_REQUEST_BODY_BYTES,
        MAX_RESPONSE_BYTES,
        req_timeout_secs,
        parsed.as_base64,
    );
    let http_res = run_cancellable_http_request(
        request,
        remaining,
        &cancel_flag,
        &cancel_notify,
        active_epoch,
    )
    .await;
    if let Some(started) = http_started {
        fetch_trace::record(read_trace, ReadStage::Http, || {
            json!({
                "outcome": fetch_trace::outcome(&http_res),
                "status": http_res.as_ref().ok().map(|response| response.status),
                "elapsed_ms": started.elapsed().as_millis() as u64,
            })
        });
    }

    let resp = match http_res {
        Ok(r) => r,
        Err(e) => return (Err(e), 0),
    };

    if !browser_fallback_eligible
        || !super::browser_fetch::is_http_challenge_response(
            resp.status,
            &resp.headers,
            &resp.text,
        )
    {
        return (Ok(AsyncFetchPayload::Http(resp)), 0);
    }

    let Some(origin) = origin_key else {
        return (Ok(AsyncFetchPayload::Http(resp)), 0);
    };
    if super::clearance::is_in_failure_cooldown(&source_id, &origin) {
        return (
            Err(crate::i18n_err::key("error.sourceBrowserFetchNeedsVerification")),
            0,
        );
    }

    let _guard = DynamicBrowserGuard::new(dynamic_browser_in_flight);
    let bf_started = Instant::now();
    let browser_trace = read_trace;
    let seed_browser_cookies =
        persisted_seed_cookies_for_browser_req(&source_id, &parsed.url, &cookie_origins);
    let bf_req = super::browser_fetch::BrowserFetchRequest {
        trace: browser_trace,
        source_id: source_id.clone(),
        source_name,
        url: parsed.url,
        headers: parsed.headers,
        request_cookies: parsed.request_cookies,
        seed_cookies: seed_browser_cookies,
        allowed_origins,
        navigation_origins,
        cookie_origins: cookie_origins.clone(),
        timeout_ms: parsed
            .timeout_ms
            .max(super::browser_fetch::DEFAULT_BROWSER_FETCH_TIMEOUT_MS),
        browser_ready_html: Vec::new(),
        wait_for_selector: None,
        wait_ms: 0,
        render: false,
        allow_interactive: allow_interactive_browser,
        interactive_budget,
        manual_capture: false,
        allow_any_https_nav: false,
        cancel_flag,
        cancel_notify,
    };
    let bf_res = execute_cancellable_browser_fetch(bf_req, active_epoch).await;
    let elapsed_ms = bf_started.elapsed().as_millis().min(125_000) as u64;

    match bf_res {
        Ok(bf_resp) => {
            if super::browser_fetch::looks_like_challenge_page(bf_resp.status, "", &bf_resp.text) {
                fetch_trace::record(browser_trace, ReadStage::HttpUpgrade, || {
                    json!({
                        "outcome": "challenge_remained",
                        "status": bf_resp.status,
                        "http_status": resp.status,
                        "elapsed_ms": elapsed_ms,
                    })
                });
                super::clearance::record_solve_failure(&source_id, &origin);
                return (Ok(AsyncFetchPayload::Http(resp)), elapsed_ms);
            }
            let final_origin = url::Url::parse(&bf_resp.url)
                .ok()
                .map(|u| origin_string(&u))
                .unwrap_or_else(|| origin.clone());
            let new_cf = bf_resp
                .cookies
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("cf_clearance"))
                .map(|(_, v)| v.clone());
            let same_cf_rejected = prepared.sent_cf_clearance.is_some()
                && prepared.sent_cf_clearance == new_cf;
            let no_cookie_pass = new_cf.is_none() && bf_resp.ok;
            let _ = super::clearance::record_browser_cookies(
                &source_id,
                &final_origin,
                &bf_resp.cookies,
                bf_resp.user_agent.as_deref(),
                "auto",
                false,
            );
            if final_origin != origin {
                if let Some(ua) = bf_resp.user_agent.as_deref() {
                    let _ = super::clearance::record_browser_cookies(
                        &source_id,
                        &origin,
                        &BTreeMap::new(),
                        Some(ua),
                        "auto",
                        false,
                    );
                }
            }
            if same_cf_rejected || no_cookie_pass {
                super::clearance::mark_prefer_browser(&source_id, &final_origin, new_cf.clone());
                if final_origin != origin {
                    super::clearance::mark_prefer_browser(&source_id, &origin, new_cf);
                }
            }
            fetch_trace::record(browser_trace, ReadStage::HttpUpgrade, || {
                json!({
                    "outcome": "ok",
                    "status": bf_resp.status,
                    "http_status": resp.status,
                    "prefer_browser": same_cf_rejected || no_cookie_pass,
                    "elapsed_ms": elapsed_ms,
                })
            });
            (Ok(AsyncFetchPayload::Browser(bf_resp)), elapsed_ms)
        }
        Err(e) => {
            fetch_trace::record(browser_trace, ReadStage::HttpUpgrade, || {
                json!({
                    "outcome": fetch_trace::error_outcome(&e),
                    "http_status": resp.status,
                    "elapsed_ms": elapsed_ms,
                })
            });
            if e == crate::i18n_err::key("error.sourceBrowserFetchNeedsVerification") {
                return (Err(e), elapsed_ms);
            }
            super::clearance::record_solve_failure(&source_id, &origin);
            let propagate = e == "SRC_CANCELLED"
                || e == crate::i18n_err::key("error.sourceBrowserFetchCancelled")
                || (allow_interactive_browser
                    && e == crate::i18n_err::key(
                        "error.sourceBrowserFetchInteractiveUnsupportedTv",
                    ));
            if propagate {
                (Err(e), elapsed_ms)
            } else {
                (Ok(AsyncFetchPayload::Http(resp)), elapsed_ms)
            }
        }
    }
}

/// Runs a native Rust HTTP recheck using synced clearance cookies and learned User-Agent to verify
/// whether direct HTTP passes without triggering an anti-bot challenge.
pub(crate) async fn probe_http_clearance_recheck(
    raw_url: &str,
    allowed_origins: &[String],
    cookie_origins: &[String],
    cookies: BTreeMap<String, String>,
    learned_ua: Option<&str>,
) -> Result<bool, String> {
    let mut headers = HashMap::new();
    headers.insert(
        "Accept".to_string(),
        "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
    );
    if let Some(ua) = learned_ua.and_then(super::clearance::sanitize_user_agent) {
        headers.insert("User-Agent".to_string(), ua);
    }
    let resp = host_http_request_raw(
        "GET",
        raw_url,
        &headers,
        None,
        Some(allowed_origins),
        cookie_origins,
        cookies,
        true,
        MAX_REQUEST_BODY_BYTES,
        MAX_RESPONSE_BYTES,
        10,
        false,
    )
    .await?;
    Ok(!super::browser_fetch::is_http_challenge_response(
        resp.status,
        &resp.headers,
        &resp.text,
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_browser_fetch_for_call<'js>(
    ctx: &Ctx<'js>,
    source_id: String,
    source_name: String,
    url: String,
    headers: HashMap<String, String>,
    request_cookies: BTreeMap<String, String>,
    allowed_origins: Vec<String>,
    navigation_origins: Vec<String>,
    cookie_origins: Vec<String>,
    timeout_ms: u64,
    browser_ready_html: Vec<String>,
    wait_for_selector: Option<String>,
    wait_ms: u64,
    render: bool,
    allow_interactive: bool,
    interactive_budget: Option<Arc<AtomicBool>>,
    fetch_handle: &tokio::runtime::Handle,
    deadline_extra_ms: &Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    active_epoch: Option<u64>,
    detail_playback_read: Option<(DetailPlaybackReadScope, DetailPlaybackReadKind)>,
    trace: Option<super::fetch_trace::Call>,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    if is_source_switched(active_epoch) {
        return host_error_obj(ctx, "SRC_CANCELLED".to_string());
    }
    let started = Instant::now();
    let seed_cookies =
        persisted_seed_cookies_for_browser_req(&source_id, &url, &cookie_origins);
    let sync_source_id = source_id.clone();
    let sync_cookie_origins = cookie_origins.clone();
    let bf_req = super::browser_fetch::BrowserFetchRequest {
        trace: trace.map(super::fetch_trace::Call::new_read),
        source_id,
        source_name,
        url,
        headers,
        request_cookies,
        seed_cookies,
        allowed_origins,
        navigation_origins,
        cookie_origins,
        timeout_ms,
        browser_ready_html,
        wait_for_selector,
        wait_ms,
        render,
        allow_interactive,
        interactive_budget,
        manual_capture: false,
        allow_any_https_nav: false,
        cancel_flag,
        cancel_notify,
    };
    let result = fetch_handle.block_on(async move {
        if let Some((scope, kind)) = detail_playback_read {
            tokio::select! {
                biased;
                _ = wait_active_source_switch(scope.active_epoch) => Err("SRC_CANCELLED".into()),
                res = super::browser_fetch::detail_playback::execute(scope, kind, bf_req) => res,
            }
        } else {
            execute_cancellable_browser_fetch(bf_req, active_epoch).await
        }
    });
    let elapsed_ms = started.elapsed().as_millis().min(125_000) as u64;
    let prev = deadline_extra_ms.load(Ordering::Acquire);
    let next = prev.saturating_add(elapsed_ms).min(MAX_BROWSER_FETCH_DEADLINE_EXT_MS);
    deadline_extra_ms.store(next, Ordering::Release);
    match result {
        Ok(resp) => {
            sync_browser_response_clearance(&sync_source_id, &sync_cookie_origins, &resp);
            browser_fetch_response_to_js(ctx, resp)
        }
        Err(e) => host_error_obj(ctx, e),
    }
}

fn parse_fetch_response_type_js(val: &rquickjs::Value<'_>) -> Result<bool, String> {
    match val.type_of() {
        Type::Undefined | Type::Null | Type::Uninitialized => Ok(false),
        Type::String => match val.as_string().and_then(|s| s.to_string().ok()).as_deref() {
            Some("text") => Ok(false),
            Some("base64") => Ok(true),
            _ => Err("SRC_RUNTIME: fetch responseType only supports text or base64".into()),
        },
        _ => Err("SRC_RUNTIME: fetch responseType only supports text or base64".into()),
    }
}

fn parse_fetch_redirect_mode_js(val: &rquickjs::Value<'_>) -> Result<bool, String> {
    match val.type_of() {
        Type::Undefined | Type::Null | Type::Uninitialized => Ok(true),
        Type::String => match val.as_string().and_then(|s| s.to_string().ok()).as_deref() {
            Some("follow") => Ok(true),
            Some("manual") => Ok(false),
            _ => Err("SRC_RUNTIME: fetch redirect only supports follow or manual".into()),
        },
        _ => Err("SRC_RUNTIME: fetch redirect only supports follow or manual".into()),
    }
}

fn read_browser_ready_html(req: &rquickjs::Value<'_>) -> rquickjs::Result<Vec<String>> {
    use super::browser_fetch::{
        MAX_BROWSER_READY_HTML_PATTERNS, MAX_BROWSER_READY_HTML_PATTERN_BYTES,
    };

    let Some(obj) = as_plain_js_object(req) else {
        return Ok(Vec::new());
    };
    let raw: rquickjs::Value<'_> = obj.get("browserReadyHtml")?;
    let Some(array) = raw.as_array() else {
        return Ok(Vec::new());
    };
    // Read the length fallibly and bound it before inspecting any array entries.
    let Some(len) = read_opt_js_u64(array.as_object(), "length")?
        .and_then(|len| usize::try_from(len).ok())
        .filter(|len| (1..=MAX_BROWSER_READY_HTML_PATTERNS).contains(len))
    else {
        return Ok(Vec::new());
    };
    let mut patterns = Vec::with_capacity(len);
    for i in 0..len {
        let item: rquickjs::Value<'_> = array.get(i)?;
        let Some(item) = item.as_string() else {
            return Ok(Vec::new());
        };
        let pattern = item.to_string()?;
        if pattern.len() > MAX_BROWSER_READY_HTML_PATTERN_BYTES || pattern.trim().is_empty() {
            return Ok(Vec::new());
        }
        patterns.push(pattern);
    }
    Ok(patterns)
}

struct ParsedFetchRequest {
    url: String,
    method: String,
    body: Option<Vec<u8>>,
    timeout_ms: u64,
    as_base64: bool,
    follow_redirects: bool,
    headers: HashMap<String, String>,
    request_cookies: BTreeMap<String, String>,
}

fn parse_fetch_request_js<'js>(
    req: &rquickjs::Value<'js>,
) -> rquickjs::Result<Result<ParsedFetchRequest, String>> {
    let mut url = String::new();
    let mut method = "GET".to_string();
    let mut body: Option<Vec<u8>> = None;
    let mut timeout_ms: u64 = 10_000;
    let mut as_base64 = false;
    let mut follow_redirects = true;
    let mut headers = HashMap::new();
    let mut cookies_val: Option<Value> = None;

    if let Some(obj) = as_plain_js_object(req) {
        if let Some(u) = read_opt_js_string(obj, "url")? {
            url = u;
        }
        if let Some(m) = read_opt_js_string(obj, "method")? {
            method = m;
        }
        // 请求体是字节：`body`（字符串）按 UTF-8 编码发送；`bodyB64`
        //（标准 Base64）设置且非空时优先，按解码后的原始字节发送——
        // 二进制请求体（如加密信封）不能走字符串通道，否则服务端收
        // 到的字节会被 UTF-8 编码改写。非法 Base64 直接报错，不静默
        // 丢弃（此前 `Uint8Array` body 会被读成 `None` 而无声丢掉）。
        let body_b64 = read_opt_js_string(obj, "bodyB64")?;
        body = match body_b64.as_deref() {
            Some(b64) if !b64.is_empty() => {
                if b64.len() > MAX_REQUEST_BODY_BYTES.div_ceil(3) * 4 {
                    return Ok(Err(format!(
                        "SRC_RUNTIME: fetch request body exceeds {} KiB",
                        MAX_REQUEST_BODY_BYTES / 1024
                    )));
                }
                match B64_STD.decode(b64.as_bytes()) {
                    Ok(bytes) => Some(bytes),
                    Err(_) => {
                        return Ok(Err(
                            "SRC_RUNTIME: fetch bodyB64 is not valid base64".into(),
                        ))
                    }
                }
            }
            _ => read_opt_js_string(obj, "body")?.map(|s| s.into_bytes()),
        };
        if let Some(ms) = read_opt_js_u64(obj, "timeoutMs")? {
            timeout_ms = ms;
        }
        let resp_type_val: rquickjs::Value<'js> = obj.get("responseType")?;
        as_base64 = match parse_fetch_response_type_js(&resp_type_val) {
            Ok(flag) => flag,
            Err(e) => return Ok(Err(e)),
        };
        let redirect_val: rquickjs::Value<'js> = obj.get("redirect")?;
        follow_redirects = match parse_fetch_redirect_mode_js(&redirect_val) {
            Ok(flag) => flag,
            Err(e) => return Ok(Err(e)),
        };
        let hdrs_val: rquickjs::Value<'js> = obj.get("headers")?;
        if let Some(hdrs_obj) = as_plain_js_object(&hdrs_val) {
            let mut seen_headers = 0usize;
            for entry in hdrs_obj.props::<String, rquickjs::Value<'js>>() {
                seen_headers += 1;
                if seen_headers > MAX_FETCH_HEADERS {
                    return Ok(Err("SRC_RUNTIME: fetch header count limit exceeded".into()));
                }
                let (k, v) = entry?;
                if let Some(s) = v.as_string().and_then(|s| s.to_string().ok()) {
                    headers.insert(k, s);
                }
            }
        }
        let raw_cookies: rquickjs::Value<'js> = obj.get("cookies")?;
        if !matches!(
            raw_cookies.type_of(),
            Type::Undefined | Type::Null | Type::Uninitialized
        ) {
            let mut budget = MAX_SIMPLE_JS_NODES;
            match simple_js_to_serde(&raw_cookies, 0, &mut budget) {
                Ok(val) => cookies_val = Some(val),
                Err(SimpleJsConvertErr::Js(e)) => return Err(e),
                Err(SimpleJsConvertErr::Limit) => {
                    return Ok(Err("SRC_RUNTIME: fetch cookies payload too large".into()));
                }
            }
        }
    }
    let request_cookies = match parse_request_cookies(&headers, cookies_val.as_ref()) {
        Ok(map) => map,
        Err(e) => return Ok(Err(e)),
    };
    Ok(Ok(ParsedFetchRequest {
        url,
        method,
        body,
        timeout_ms,
        as_base64,
        follow_redirects,
        headers,
        request_cookies,
    }))
}

fn host_http_response_to_js<'js>(
    ctx: &Ctx<'js>,
    resp: HostHttpResponse,
) -> rquickjs::Result<rquickjs::Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("ok", resp.ok)?;
    obj.set("status", resp.status)?;
    obj.set("url", resp.url)?;
    let hdrs = Object::new(ctx.clone())?;
    for (k, v) in resp.headers {
        hdrs.set(k, v)?;
    }
    obj.set("headers", hdrs)?;
    let cookies = Object::new(ctx.clone())?;
    for (k, v) in resp.cookies {
        cookies.set(k, v)?;
    }
    obj.set("cookies", cookies)?;
    obj.set("cookieHeader", resp.cookie_header)?;
    obj.set("text", resp.text)?;
    if let Some(b64) = resp.body_base64 {
        obj.set("bodyBase64", b64)?;
    }
    Ok(obj.into_value())
}

async fn execute_cancellable_browser_fetch(
    bf_req: super::browser_fetch::BrowserFetchRequest,
    active_epoch: Option<u64>,
) -> Result<super::browser_fetch::BrowserFetchResponse, String> {
    if let Some(expected_epoch) = active_epoch {
        if is_source_switched(active_epoch) {
            return Err("SRC_CANCELLED".to_string());
        }
        tokio::select! {
            biased;
            _ = wait_active_source_switch(expected_epoch) => Err("SRC_CANCELLED".to_string()),
            res = super::browser_fetch::execute(bf_req) => res,
        }
    } else {
        super::browser_fetch::execute(bf_req).await
    }
}

async fn run_cancellable_http_request<F>(
    request: F,
    remaining: Duration,
    cancel_flag: &AtomicBool,
    cancel_notify: &tokio::sync::Notify,
    active_epoch: Option<u64>,
) -> Result<HostHttpResponse, String>
where
    F: std::future::Future<Output = Result<HostHttpResponse, String>>,
{
    let notified = cancel_notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if is_source_switched(active_epoch) {
        return Err("SRC_CANCELLED".to_string());
    }
    if cancel_flag.load(Ordering::Acquire) {
        return Err("NET_TIMEOUT".to_string());
    }
    if let Some(expected_epoch) = active_epoch {
        tokio::select! {
            biased;
            _ = wait_active_source_switch(expected_epoch) => Err("SRC_CANCELLED".to_string()),
            _ = &mut notified => Err("NET_TIMEOUT".to_string()),
            res = tokio::time::timeout(remaining, request) => match res {
                Ok(r) => r,
                Err(_) => Err("NET_TIMEOUT".to_string()),
            }
        }
    } else {
        tokio::select! {
            biased;
            _ = &mut notified => Err("NET_TIMEOUT".to_string()),
            res = tokio::time::timeout(remaining, request) => match res {
                Ok(r) => r,
                Err(_) => Err("NET_TIMEOUT".to_string()),
            }
        }
    }
}

async fn acquire_async_fetch_permit(
    sem: &Arc<tokio::sync::Semaphore>,
    cancel_flag: &AtomicBool,
    cancel_notify: &tokio::sync::Notify,
    active_epoch: Option<u64>,
    http_deadline: Option<Instant>,
    deadline_extra_ms: &AtomicU64,
) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    let notified = cancel_notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if is_source_switched(active_epoch) {
        return Err("SRC_CANCELLED".to_string());
    }
    if cancel_flag.load(Ordering::Acquire) {
        return Err("NET_TIMEOUT".to_string());
    }
    let acquire_fut = Arc::clone(sem).acquire_owned();
    let res = match (active_epoch, http_deadline) {
        (Some(expected_epoch), Some(deadline)) => {
            let eff = deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
            let rem = eff.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("NET_TIMEOUT".to_string());
            }
            tokio::select! {
                biased;
                _ = wait_active_source_switch(expected_epoch) => return Err("SRC_CANCELLED".to_string()),
                _ = &mut notified => return Err("NET_TIMEOUT".to_string()),
                r = tokio::time::timeout(rem, acquire_fut) => r.map_err(|_| "NET_TIMEOUT".to_string())?,
            }
        }
        (None, Some(deadline)) => {
            let eff = deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
            let rem = eff.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return Err("NET_TIMEOUT".to_string());
            }
            tokio::select! {
                biased;
                _ = &mut notified => return Err("NET_TIMEOUT".to_string()),
                r = tokio::time::timeout(rem, acquire_fut) => r.map_err(|_| "NET_TIMEOUT".to_string())?,
            }
        }
        (Some(expected_epoch), None) => {
            tokio::select! {
                biased;
                _ = wait_active_source_switch(expected_epoch) => return Err("SRC_CANCELLED".to_string()),
                _ = &mut notified => return Err("NET_TIMEOUT".to_string()),
                r = acquire_fut => r,
            }
        }
        (None, None) => {
            tokio::select! {
                biased;
                _ = &mut notified => return Err("NET_TIMEOUT".to_string()),
                r = acquire_fut => r,
            }
        }
    };
    res.map_err(|_| "SRC_RUNTIME: async fetch semaphore closed".to_string())
}

fn make_fetch_fn<'js>(
    ctx: Ctx<'js>,
    call_state: Rc<RefCell<Option<ActiveCallState>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx,
        move |ctx: Ctx<'js>, req: rquickjs::Value<'js>| -> rquickjs::Result<rquickjs::Value<'js>> {
            let (
                trace,
                source_id,
                source_name,
                network_mode_browser,
                allow_interactive_browser,
                interactive_budget,
                detail_playback_read,
                fetch_origins,
                navigation_origins,
                publish_origins,
                cookie_origins,
                fetch_handle,
                deadline,
                deadline_extra_ms,
                cancel_flag,
                cancel_notify,
                active_epoch,
            ) = {
                let borrow = call_state.borrow();
                let Some(st) = borrow.as_ref() else {
                    drop(borrow);
                    return host_error_obj(&ctx, "SRC_RUNTIME: inactive sandbox call".into());
                };
                (
                    st.trace,
                    st.source_id.clone(),
                    st.source_name.clone(),
                    st.network_mode_browser,
                    st.allow_interactive_browser,
                    st.interactive_budget.clone(),
                    st.detail_playback_read.clone(),
                    Rc::clone(&st.allowed_origins),
                    Rc::clone(&st.navigation_origins),
                    Rc::clone(&st.publish_origins),
                    Rc::clone(&st.cookie_origins),
                    st.fetch_handle.clone(),
                    st.deadline,
                    Arc::clone(&st.deadline_extra_ms),
                    Arc::clone(&st.cancel_flag),
                    Arc::clone(&st.cancel_notify),
                    st.active_epoch,
                )
            };
            if is_source_switched(active_epoch) {
                return host_error_obj(&ctx, "SRC_CANCELLED".to_string());
            }
            if cancel_flag.load(Ordering::Acquire) {
                return host_error_obj(&ctx, "NET_TIMEOUT".to_string());
            }
            let parsed = match parse_fetch_request_js(&req)? {
                Ok(p) => p,
                Err(e) => return host_error_obj(&ctx, e),
            };
            if is_source_switched(active_epoch) {
                return host_error_obj(&ctx, "SRC_CANCELLED".to_string());
            }
            let route_via_browser = network_mode_browser
                && parsed.method.trim().eq_ignore_ascii_case("GET")
                && !parsed.as_base64
                && parsed.follow_redirects
                && parsed.body.is_none()
                && !is_publish_only_url(
                    &parsed.url,
                    publish_origins.as_slice(),
                    cookie_origins.as_slice(),
                );
            if route_via_browser {
                return run_browser_fetch_for_call(
                    &ctx,
                    source_id,
                    source_name,
                    parsed.url,
                    parsed.headers,
                    parsed.request_cookies,
                    fetch_origins.as_ref().clone(),
                    navigation_origins.as_ref().clone(),
                    cookie_origins.as_ref().clone(),
                    parsed.timeout_ms,
                    read_browser_ready_html(&req).catch(&ctx).unwrap_or_default(),
                    None,
                    0,
                    false,
                    allow_interactive_browser,
                    interactive_budget,
                    &fetch_handle,
                    &deadline_extra_ms,
                    cancel_flag,
                    cancel_notify,
                    active_epoch,
                    detail_playback_read,
                    trace,
                );
            }
            let effective_deadline =
                deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
            let remaining = effective_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || cancel_flag.load(Ordering::Acquire) {
                return host_error_obj(&ctx, "NET_TIMEOUT".to_string());
            }
            let (result, bf_elapsed_ms) = fetch_handle.block_on(execute_http_with_clearance(
                source_id,
                source_name,
                parsed,
                fetch_origins.as_ref().clone(),
                navigation_origins.as_ref().clone(),
                publish_origins.as_ref().clone(),
                cookie_origins.as_ref().clone(),
                allow_interactive_browser,
                interactive_budget,
                remaining,
                cancel_flag,
                cancel_notify,
                active_epoch,
                None,
                trace,
            ));
            if bf_elapsed_ms > 0 {
                let prev = deadline_extra_ms.load(Ordering::Acquire);
                let next = prev
                    .saturating_add(bf_elapsed_ms)
                    .min(MAX_BROWSER_FETCH_DEADLINE_EXT_MS);
                deadline_extra_ms.store(next, Ordering::Release);
            }
            match result {
                Ok(AsyncFetchPayload::Http(resp)) => host_http_response_to_js(&ctx, resp),
                Ok(AsyncFetchPayload::Browser(resp)) => browser_fetch_response_to_js(&ctx, resp),
                Err(e) => host_error_obj(&ctx, e),
            }
        },
    )
}

fn make_fetch_async_start_fn<'js>(
    ctx: Ctx<'js>,
    call_state: Rc<RefCell<Option<ActiveCallState>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx,
        move |ctx: Ctx<'js>, req: rquickjs::Value<'js>| -> rquickjs::Result<rquickjs::Value<'js>> {
            let (
                trace,
                source_id,
                source_name,
                network_mode_browser,
                allow_interactive_browser,
                interactive_budget,
                fetch_origins,
                navigation_origins,
                publish_origins,
                cookie_origins,
                fetch_handle,
                deadline,
                deadline_extra_ms,
                cancel_flag,
                cancel_notify,
                active_epoch,
                tx,
                sem,
                dynamic_browser_in_flight,
            ) = {
                let borrow = call_state.borrow();
                let Some(st) = borrow.as_ref() else {
                    drop(borrow);
                    return host_error_obj(&ctx, "SRC_RUNTIME: inactive sandbox call".into());
                };
                if st.async_fetches.in_flight.len() >= MAX_ASYNC_FETCH_PENDING {
                    drop(borrow);
                    return host_error_obj(
                        &ctx,
                        "SRC_RUNTIME: too many pending fetchAsync requests".into(),
                    );
                }
                (
                    st.trace,
                    st.source_id.clone(),
                    st.source_name.clone(),
                    st.network_mode_browser,
                    st.allow_interactive_browser,
                    st.interactive_budget.clone(),
                    st.allowed_origins.as_ref().clone(),
                    st.navigation_origins.as_ref().clone(),
                    st.publish_origins.as_ref().clone(),
                    st.cookie_origins.as_ref().clone(),
                    st.fetch_handle.clone(),
                    st.deadline,
                    Arc::clone(&st.deadline_extra_ms),
                    Arc::clone(&st.cancel_flag),
                    Arc::clone(&st.cancel_notify),
                    st.active_epoch,
                    st.async_fetches.tx.clone(),
                    Arc::clone(&st.async_fetches.sem),
                    Arc::clone(&st.async_fetches.dynamic_browser_in_flight),
                )
            };
            if is_source_switched(active_epoch) {
                return host_error_obj(&ctx, "SRC_CANCELLED".to_string());
            }
            if cancel_flag.load(Ordering::Acquire) {
                return host_error_obj(&ctx, "NET_TIMEOUT".to_string());
            }
            let parsed = match parse_fetch_request_js(&req)? {
                Ok(p) => p,
                Err(e) => return host_error_obj(&ctx, e),
            };
            if is_source_switched(active_epoch) {
                return host_error_obj(&ctx, "SRC_CANCELLED".to_string());
            }
            let route_via_browser = network_mode_browser
                && parsed.method.trim().eq_ignore_ascii_case("GET")
                && !parsed.as_base64
                && parsed.follow_redirects
                && parsed.body.is_none()
                && !is_publish_only_url(
                    &parsed.url,
                    publish_origins.as_slice(),
                    cookie_origins.as_slice(),
                );
            if !route_via_browser {
                let effective_deadline =
                    deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
                let remaining = effective_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || cancel_flag.load(Ordering::Acquire) {
                    return host_error_obj(&ctx, "NET_TIMEOUT".to_string());
                }
            }

            let browser_ready_html = if route_via_browser {
                read_browser_ready_html(&req).catch(&ctx).unwrap_or_default()
            } else {
                Vec::new()
            };

            let fetch_id = {
                let mut borrow = call_state.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    drop(borrow);
                    return host_error_obj(&ctx, "SRC_RUNTIME: inactive sandbox call".into());
                };
                if st.async_fetches.in_flight.len() >= MAX_ASYNC_FETCH_PENDING {
                    drop(borrow);
                    return host_error_obj(
                        &ctx,
                        "SRC_RUNTIME: too many pending fetchAsync requests".into(),
                    );
                }
                let id = st.async_fetches.next_id;
                st.async_fetches.next_id = id.wrapping_add(1).max(1);
                id
            };

            let join_handle = fetch_handle.spawn(async move {
                let browser_started = route_via_browser.then(Instant::now);
                let permit = match acquire_async_fetch_permit(
                    &sem,
                    &cancel_flag,
                    &cancel_notify,
                    active_epoch,
                    (!route_via_browser).then_some(deadline),
                    &deadline_extra_ms,
                )
                .await
                {
                    Ok(p) => p,
                    Err(e) => {
                        let browser_elapsed_ms = browser_started
                            .map(|s| s.elapsed().as_millis().min(125_000) as u64)
                            .unwrap_or(0);
                        let _ = tx.send(AsyncFetchCompletion {
                            id: fetch_id,
                            is_browser: route_via_browser,
                            browser_elapsed_ms,
                            outcome: Err(e),
                        });
                        return;
                    }
                };

                let (outcome, extra_browser_elapsed_ms) = if route_via_browser {
                    let seed_cookies = persisted_seed_cookies_for_browser_req(
                        &source_id,
                        &parsed.url,
                        &cookie_origins,
                    );
                    let sync_sid = source_id.clone();
                    let sync_origins = cookie_origins.clone();
                    let bf_req = super::browser_fetch::BrowserFetchRequest {
                        trace: trace.map(super::fetch_trace::Call::new_read),
                        source_id,
                        source_name,
                        url: parsed.url,
                        headers: parsed.headers,
                        request_cookies: parsed.request_cookies,
                        seed_cookies,
                        allowed_origins: fetch_origins,
                        navigation_origins,
                        cookie_origins,
                        timeout_ms: parsed.timeout_ms,
                        browser_ready_html,
                        wait_for_selector: None,
                        wait_ms: 0,
                        render: false,
                        allow_interactive: allow_interactive_browser,
                        interactive_budget,
                        manual_capture: false,
                        allow_any_https_nav: false,
                        cancel_flag: Arc::clone(&cancel_flag),
                        cancel_notify: Arc::clone(&cancel_notify),
                    };
                    let res = execute_cancellable_browser_fetch(bf_req, active_epoch).await;
                    if let Ok(ref resp) = res {
                        sync_browser_response_clearance(&sync_sid, &sync_origins, resp);
                    }
                    (res.map(AsyncFetchPayload::Browser), 0)
                } else {
                    let eff_deadline =
                        deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
                    let rem = eff_deadline.saturating_duration_since(Instant::now());
                    if is_source_switched(active_epoch) {
                        (Err("SRC_CANCELLED".to_string()), 0)
                    } else if rem.is_zero() || cancel_flag.load(Ordering::Acquire) {
                        (Err("NET_TIMEOUT".to_string()), 0)
                    } else {
                        execute_http_with_clearance(
                            source_id,
                            source_name,
                            parsed,
                            fetch_origins,
                            navigation_origins,
                            publish_origins,
                            cookie_origins,
                            allow_interactive_browser,
                            interactive_budget,
                            rem,
                            Arc::clone(&cancel_flag),
                            Arc::clone(&cancel_notify),
                            active_epoch,
                            Some(dynamic_browser_in_flight),
                            trace,
                        )
                        .await
                    }
                };
                let browser_elapsed_ms = browser_started
                    .map(|s| s.elapsed().as_millis().min(125_000) as u64)
                    .unwrap_or(extra_browser_elapsed_ms);
                drop(permit);
                let _ = tx.send(AsyncFetchCompletion {
                    id: fetch_id,
                    is_browser: route_via_browser,
                    browser_elapsed_ms,
                    outcome,
                });
            });

            {
                let mut borrow = call_state.borrow_mut();
                if let Some(st) = borrow.as_mut() {
                    st.async_fetches
                        .in_flight
                        .insert(fetch_id, join_handle.abort_handle());
                    if route_via_browser {
                        st.async_fetches.in_flight_browser =
                            st.async_fetches.in_flight_browser.saturating_add(1);
                    }
                } else {
                    join_handle.abort();
                    drop(borrow);
                    return host_error_obj(&ctx, "SRC_RUNTIME: inactive sandbox call".into());
                }
            }

            let obj = Object::new(ctx.clone())?;
            obj.set("__fetchId", fetch_id as f64)?;
            Ok(obj.into_value())
        },
    )
}

fn make_browser_fetch_fn<'js>(
    ctx: Ctx<'js>,
    call_state: Rc<RefCell<Option<ActiveCallState>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx,
        move |ctx: Ctx<'js>, req: rquickjs::Value<'js>| -> rquickjs::Result<rquickjs::Value<'js>> {
            let (
                trace,
                source_id,
                source_name,
                allow_interactive_browser,
                interactive_budget,
                fetch_origins,
                navigation_origins,
                cookie_origins,
                fetch_handle,
                deadline_extra_ms,
                cancel_flag,
                cancel_notify,
                active_epoch,
            ) = {
                let borrow = call_state.borrow();
                let Some(st) = borrow.as_ref() else {
                    drop(borrow);
                    return host_error_obj(&ctx, "SRC_RUNTIME: inactive sandbox call".into());
                };
                (
                    st.trace,
                    st.source_id.clone(),
                    st.source_name.clone(),
                    st.allow_interactive_browser,
                    st.interactive_budget.clone(),
                    Rc::clone(&st.allowed_origins),
                    Rc::clone(&st.navigation_origins),
                    Rc::clone(&st.cookie_origins),
                    st.fetch_handle.clone(),
                    Arc::clone(&st.deadline_extra_ms),
                    Arc::clone(&st.cancel_flag),
                    Arc::clone(&st.cancel_notify),
                    st.active_epoch,
                )
            };
            if is_source_switched(active_epoch) {
                return host_error_obj(&ctx, "SRC_CANCELLED".to_string());
            }
            if cancel_flag.load(Ordering::Acquire) {
                return host_error_obj(&ctx, "NET_TIMEOUT".to_string());
            }
            let mut url = String::new();
            let mut timeout_ms: u64 = super::browser_fetch::DEFAULT_BROWSER_FETCH_TIMEOUT_MS;
            let mut wait_for_selector: Option<String> = None;
            let mut wait_ms: u64 = 0;
            let mut req_render: bool = false;
            let mut req_interactive: Option<bool> = None;
            let mut headers = HashMap::new();
            let mut cookies_val: Option<Value> = None;

            if let Some(obj) = as_plain_js_object(&req) {
                if let Some(u) = read_opt_js_string(obj, "url")? {
                    url = u;
                }
                if let Some(m) = read_opt_js_string(obj, "method")? {
                    if !m.trim().is_empty() && !m.trim().eq_ignore_ascii_case("GET") {
                        return host_error_obj(
                            &ctx,
                            "SRC_RUNTIME: browserFetch only supports GET".into(),
                        );
                    }
                }
                if let Some(ms) = read_opt_js_u64(obj, "timeoutMs")? {
                    timeout_ms = ms;
                }
                wait_for_selector = read_opt_js_string(obj, "waitForSelector")?;
                if let Some(ms) = read_opt_js_u64(obj, "waitMs")? {
                    wait_ms = ms;
                }
                if let Some(r) = read_opt_js_bool(obj, "render")? {
                    req_render = r;
                }
                req_interactive = read_opt_js_bool(obj, "interactive")?;
                let hdrs_val: rquickjs::Value<'js> = obj.get("headers")?;
                if let Some(hdrs_obj) = as_plain_js_object(&hdrs_val) {
                    let mut seen_headers = 0usize;
                    for entry in hdrs_obj.props::<String, rquickjs::Value<'js>>() {
                        seen_headers += 1;
                        if seen_headers > MAX_FETCH_HEADERS {
                            return host_error_obj(
                                &ctx,
                                "SRC_RUNTIME: fetch header count limit exceeded".into(),
                            );
                        }
                        let (k, v) = entry?;
                        if let Some(s) = v.as_string().and_then(|s| s.to_string().ok()) {
                            headers.insert(k, s);
                        }
                    }
                }
                let raw_cookies: rquickjs::Value<'js> = obj.get("cookies")?;
                if !matches!(
                    raw_cookies.type_of(),
                    Type::Undefined | Type::Null | Type::Uninitialized
                ) {
                    let mut budget = MAX_SIMPLE_JS_NODES;
                    match simple_js_to_serde(&raw_cookies, 0, &mut budget) {
                        Ok(val) => cookies_val = Some(val),
                        Err(SimpleJsConvertErr::Js(e)) => return Err(e),
                        Err(SimpleJsConvertErr::Limit) => {
                            return host_error_obj(
                                &ctx,
                                "SRC_RUNTIME: fetch cookies payload too large".into(),
                            );
                        }
                    }
                }
            }
            let request_cookies = match parse_request_cookies(&headers, cookies_val.as_ref()) {
                Ok(map) => map,
                Err(e) => return host_error_obj(&ctx, e),
            };
            let allow_interactive = allow_interactive_browser && req_interactive.unwrap_or(true);
            let effective_render = req_render
                || wait_for_selector
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                || wait_ms > 0;
            run_browser_fetch_for_call(
                &ctx,
                source_id,
                source_name,
                url,
                headers,
                request_cookies,
                fetch_origins.as_ref().clone(),
                navigation_origins.as_ref().clone(),
                cookie_origins.as_ref().clone(),
                timeout_ms,
                Vec::new(),
                wait_for_selector,
                wait_ms,
                effective_render,
                allow_interactive,
                interactive_budget,
                &fetch_handle,
                &deadline_extra_ms,
                cancel_flag,
                cancel_notify,
                active_epoch,
                None,
                trace,
            )
        },
    )
}

fn make_html_fn<'js>(
    ctx: Ctx<'js>,
    call_state: Rc<RefCell<Option<ActiveCallState>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx,
        move |ctx: Ctx<'js>,
              html: rquickjs::CString<'js>,
              selector: rquickjs::CString<'js>|
              -> rquickjs::Result<rquickjs::Value<'js>> {
            run_html_query_js(&ctx, &call_state, html.as_str(), selector.as_str())
        },
    )
}

fn make_crypto_fn<'js>(
    ctx: Ctx<'js>,
    call_state: Rc<RefCell<Option<ActiveCallState>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx,
        move |ctx: Ctx<'js>, req: rquickjs::Value<'js>| -> rquickjs::Result<rquickjs::Value<'js>> {
            if call_state.borrow().is_none() {
                return host_error_obj(&ctx, "SRC_RUNTIME: inactive sandbox call".into());
            }
            match crypto::run_crypto_op_js(&ctx, &req, |vault_op| {
                let mut borrow = call_state.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return Err("SRC_RUNTIME: inactive sandbox call".into());
                };
                vault_op(&mut st.crypto_vault)
            })? {
                Ok(v) => Ok(v),
                Err(e) => host_error_obj(&ctx, e),
            }
        },
    )
}

fn extract_js_bytes<'js>(val: rquickjs::Value<'js>, max_bytes: usize) -> Result<Vec<u8>, String> {
    if let Ok(ta) = TypedArray::<u8>::from_value(val.clone()) {
        // SAFETY: No JavaScript executes while the borrowed slice is alive; bytes are copied immediately.
        let Some(slice) = (unsafe { ta.as_bytes() }) else {
            return Err("SRC_RUNTIME: detached Uint8Array buffer".into());
        };
        if slice.len() > max_bytes {
            return Err(format!(
                "SRC_RUNTIME: binary input exceeds {} KB limit",
                max_bytes / 1024
            ));
        }
        return Ok(slice.to_vec());
    }
    if let Ok(ta) = TypedArray::<U8Clamped>::from_value(val.clone()) {
        // SAFETY: No JavaScript executes while the borrowed slice is alive; bytes are copied immediately.
        let Some(slice) = (unsafe { ta.as_bytes() }) else {
            return Err("SRC_RUNTIME: detached Uint8ClampedArray buffer".into());
        };
        if slice.len() > max_bytes {
            return Err(format!(
                "SRC_RUNTIME: binary input exceeds {} KB limit",
                max_bytes / 1024
            ));
        }
        return Ok(slice.to_vec());
    }
    if let Some(ab) = ArrayBuffer::from_value(val.clone()) {
        // SAFETY: No JavaScript executes while the borrowed slice is alive; bytes are copied immediately.
        let Some(slice) = (unsafe { ab.as_bytes() }) else {
            return Err("SRC_RUNTIME: detached ArrayBuffer".into());
        };
        if slice.len() > max_bytes {
            return Err(format!(
                "SRC_RUNTIME: binary input exceeds {} KB limit",
                max_bytes / 1024
            ));
        }
        return Ok(slice.to_vec());
    }
    if let Some(arr) = val.as_array() {
        let len = arr.len();
        if len > max_bytes {
            return Err(format!(
                "SRC_RUNTIME: binary input exceeds {} KB limit",
                max_bytes / 1024
            ));
        }
        let mut out = Vec::with_capacity(len.min(4096));
        for idx in 0..len {
            let item: rquickjs::Value<'js> = arr
                .get(idx)
                .map_err(|_| "SRC_RUNTIME: failed to read byte array".to_string())?;
            let byte = match item.type_of() {
                Type::Int => item.as_int().and_then(|v| u8::try_from(v).ok()),
                Type::Float => {
                    let f = item.as_float().unwrap_or(f64::NAN);
                    if f.is_finite() && f.fract() == 0.0 && (0.0..=255.0).contains(&f) {
                        Some(f as u8)
                    } else {
                        None
                    }
                }
                _ => None,
            }
            .ok_or_else(|| "SRC_RUNTIME: byte array elements must be integers 0..=255".to_string())?;
            out.push(byte);
        }
        return Ok(out);
    }
    Err("SRC_RUNTIME: expected Uint8Array, ArrayBuffer, or byte array".into())
}

fn make_crypto_bytes_fn<'js>(
    ctx: Ctx<'js>,
    call_state: Rc<RefCell<Option<ActiveCallState>>>,
) -> rquickjs::Result<Function<'js>> {
    Function::new(
        ctx,
        move |ctx: Ctx<'js>,
              op: String,
              arg: rquickjs::Value<'js>|
              -> rquickjs::Result<rquickjs::Value<'js>> {
            if call_state.borrow().is_none() {
                return host_error_obj(&ctx, "SRC_RUNTIME: inactive sandbox call".into());
            }
            match op.as_str() {
                "base64DecodeBytes" => {
                    let raw = arg
                        .as_string()
                        .and_then(|s| s.to_string().ok())
                        .unwrap_or_default();
                    match crypto::decode_b64_flexible(&raw, MAX_CRYPTO_INPUT_BYTES) {
                        Ok(bytes) => Ok(TypedArray::<u8>::new(ctx.clone(), bytes)?.into_value()),
                        Err(e) => host_error_obj(&ctx, e),
                    }
                }
                "base64EncodeBytes" => match extract_js_bytes(arg, MAX_CRYPTO_INPUT_BYTES) {
                    Ok(bytes) => {
                        let (b64, b64url) = crypto::encode_b64_pair(&bytes);
                        let obj = Object::new(ctx.clone())?;
                        obj.set("b64", b64)?;
                        obj.set("b64url", b64url)?;
                        Ok(obj.into_value())
                    }
                    Err(e) => host_error_obj(&ctx, e),
                },
                "hexDecodeBytes" => {
                    let raw = arg
                        .as_string()
                        .and_then(|s| s.to_string().ok())
                        .unwrap_or_default();
                    match crypto::decode_hex(&raw, MAX_CRYPTO_INPUT_BYTES) {
                        Ok(bytes) => Ok(TypedArray::<u8>::new(ctx.clone(), bytes)?.into_value()),
                        Err(e) => host_error_obj(&ctx, e),
                    }
                }
                "hexEncodeBytes" => match extract_js_bytes(arg, MAX_CRYPTO_INPUT_BYTES) {
                    Ok(bytes) => {
                        Ok(rquickjs::String::from_str(ctx.clone(), &crypto::encode_hex(&bytes))?
                            .into_value())
                    }
                    Err(e) => host_error_obj(&ctx, e),
                },
                "utf8ToBytes" => {
                    let raw = arg
                        .as_string()
                        .and_then(|s| s.to_string().ok())
                        .unwrap_or_default();
                    if raw.len() > MAX_CRYPTO_INPUT_BYTES {
                        return host_error_obj(&ctx, "SRC_RUNTIME: input exceeds limit".into());
                    }
                    Ok(TypedArray::<u8>::new(ctx.clone(), raw.into_bytes())?.into_value())
                }
                "bytesToUtf8" => match extract_js_bytes(arg, MAX_CRYPTO_INPUT_BYTES) {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        Ok(rquickjs::String::from_str(ctx.clone(), &text)?.into_value())
                    }
                    Err(e) => host_error_obj(&ctx, e),
                },
                other => host_error_obj(&ctx, format!("SRC_RUNTIME: unsupported crypto op: {other}")),
            }
        },
    )
}

const HOST_SHIM_JS: &str = r#"
(function() {
  const raw = globalThis.__HOST_BRIDGE__;
  const defineProp = Object.defineProperty;
  const freeze = Object.freeze;
  const assign = Object.assign;
  const NativeError = Error;
  const NativePromise = Promise;
  const pendingFetches = new Map();
  const mapSet = Map.prototype.set;
  const mapGet = Map.prototype.get;
  const mapDelete = Map.prototype.delete;
  const mapClear = Map.prototype.clear;
  const htmlRefs = new WeakMap();
  const wmGet = WeakMap.prototype.get;
  const wmSet = WeakMap.prototype.set;
  const wmDelete = WeakMap.prototype.delete;
  function readLazyHtml() {
    const ref = wmGet.call(htmlRefs, this);
    const val = ref ? ref[0](ref[1]) : "";
    try {
      defineProp(this, "html", {
        value: val,
        writable: true,
        enumerable: true,
        configurable: true,
      });
      wmDelete.call(htmlRefs, this);
    } catch (_) {}
    return val;
  }
  function writeLazyHtml(v) {
    wmDelete.call(htmlRefs, this);
    defineProp(this, "html", {
      value: v,
      writable: true,
      enumerable: true,
      configurable: true,
    });
  }
  const LAZY_HTML_DESC = {
    get: readLazyHtml,
    set: writeLazyHtml,
    enumerable: true,
    configurable: true,
  };
  function makeHostError(msg) {
    const err = new NativeError(String(msg));
    err.__isHostError = true;
    return err;
  }
  function unwrapObj(res) {
    if (res && !Array.isArray(res) && res.__hostError) {
      throw makeHostError(res.__hostError);
    }
    return res;
  }
  function compressReq(op, input) {
    return typeof input === "string" ? { op, text: input } : assign({}, input, { op });
  }
  function decompressReq(op, input) {
    return typeof input === "string" ? { op, b64: input } : assign({}, input, { op });
  }
  const info = raw.info;
  const limits = {
    maxHtmlBytes: info.limits.maxHtmlBytes,
    maxResponseBytes: info.limits.maxResponseBytes,
  };
  defineProp(limits, "timeoutMs", {
    get() { return raw.getTimeoutMs(); },
    enumerable: true,
    configurable: false,
  });
  freeze(limits);
  info.limits = limits;
  if (Array.isArray(info.origins)) freeze(info.origins);
  if (Array.isArray(info.mediaOrigins)) freeze(info.mediaOrigins);
  if (Array.isArray(info.publishOrigins)) freeze(info.publishOrigins);
  freeze(info);

  const auth = {};
  defineProp(auth, "token", {
    get() { return raw.getAuthToken() ?? null; },
    enumerable: true,
    configurable: false,
  });
  freeze(auth);

  const hostObj = freeze({
    info,
    auth,
    fetch(req) {
      return unwrapObj(raw.fetch(req));
    },
    fetchAsync(req) {
      return new NativePromise(function(resolve, reject) {
        let res;
        try {
          res = raw.fetchAsyncStart(req);
        } catch (e) {
          reject(e);
          return;
        }
        if (res && !Array.isArray(res) && res.__hostError) {
          reject(makeHostError(res.__hostError));
          return;
        }
        mapSet.call(pendingFetches, res.__fetchId, [resolve, reject]);
      });
    },
    browserFetch(req) {
      return unwrapObj(raw.browserFetch(req));
    },
    htmlQuery(html, selector) {
      const res = unwrapObj(raw.htmlQuery(String(html ?? ""), String(selector ?? "")));
      if (res && !Array.isArray(res) && res.__lazyHtmlItems) {
        const items = res.__lazyHtmlItems;
        const indices = res.__lazyHtmlIndices;
        const reader = res.__lazyHtmlRead;
        for (let i = 0; i < indices.length; i++) {
          const item = items[indices[i]];
          wmSet.call(htmlRefs, item, [reader, i]);
          defineProp(item, "html", LAZY_HTML_DESC);
        }
        return items;
      }
      return res;
    },
    crypto: freeze({
      sha256Hex(text) { return unwrapObj(raw.crypto({ op: "sha256Hex", text: String(text ?? "") })).hex; },
      md5Hex(text) { return unwrapObj(raw.crypto({ op: "md5Hex", text: String(text ?? "") })).hex; },
      sha1Hex(text) { return unwrapObj(raw.crypto({ op: "sha1Hex", text: String(text ?? "") })).hex; },
      sha384Hex(text) { return unwrapObj(raw.crypto({ op: "sha384Hex", text: String(text ?? "") })).hex; },
      sha512Hex(text) { return unwrapObj(raw.crypto({ op: "sha512Hex", text: String(text ?? "") })).hex; },
      hash(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "hash" }))); },
      hashHex(alg, data) {
        const req = typeof data === "string"
          ? { op: "hashHex", alg: String(alg ?? ""), text: data }
          : assign({}, data, { op: "hashHex", alg: String(alg ?? "") });
        return unwrapObj(raw.crypto(req)).hex;
      },
      randomBytes(len) { return unwrapObj(raw.crypto({ op: "randomBytes", len: len || 16 })); },
      base64Encode(text) { return unwrapObj(raw.crypto({ op: "base64Encode", text: String(text ?? "") })); },
      base64Decode(b64) { return unwrapObj(raw.crypto({ op: "base64Decode", b64: String(b64 ?? "") })).text; },
      base64DecodeBytes(b64) { return unwrapObj(raw.cryptoBytes("base64DecodeBytes", String(b64 ?? ""))); },
      base64EncodeBytes(bytes) { return unwrapObj(raw.cryptoBytes("base64EncodeBytes", bytes)); },
      hexDecodeBytes(hex) { return unwrapObj(raw.cryptoBytes("hexDecodeBytes", String(hex ?? ""))); },
      hexEncodeBytes(bytes) { return unwrapObj(raw.cryptoBytes("hexEncodeBytes", bytes)); },
      utf8ToBytes(text) { return unwrapObj(raw.cryptoBytes("utf8ToBytes", String(text ?? ""))); },
      bytesToUtf8(bytes) { return unwrapObj(raw.cryptoBytes("bytesToUtf8", bytes)); },
      base64ToHex(b64) { return unwrapObj(raw.crypto({ op: "base64ToHex", b64: String(b64 ?? "") })).hex; },
      hexToBase64(hex) { return unwrapObj(raw.crypto({ op: "hexToBase64", hex: String(hex ?? "") })); },
      utf8ToHex(text) { return unwrapObj(raw.crypto({ op: "utf8ToHex", text: String(text ?? "") })).hex; },
      hexToUtf8(hex) { return unwrapObj(raw.crypto({ op: "hexToUtf8", hex: String(hex ?? "") })).text; },
      ecdhP256Create() { return unwrapObj(raw.crypto({ op: "ecdhP256Create" })); },
      ecdhP256Derive(handle, peerPubB64Url, saltB64Url, infos) {
        return unwrapObj(raw.crypto({ op: "ecdhP256Derive", handle, peerPubB64Url, saltB64Url, infos })).keysB64;
      },
      aes256GcmEncrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aes256GcmEncrypt" }))); },
      aes256GcmDecrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aes256GcmDecrypt" }))); },
      aesGcmEncrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesGcmEncrypt" }))); },
      aesGcmDecrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesGcmDecrypt" }))); },
      aesCbcEncrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesCbcEncrypt" }))); },
      aesCbcDecrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesCbcDecrypt" }))); },
      aesEcbEncrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesEcbEncrypt" }))); },
      aesEcbDecrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesEcbDecrypt" }))); },
      aesCtrEncrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesCtrEncrypt" }))); },
      aesCtrDecrypt(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "aesCtrDecrypt" }))); },
      hmacSha256(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "hmacSha256" }))); },
      hmacMd5(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "hmacMd5" }))); },
      hmacSha1(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "hmacSha1" }))); },
      hmacSha512(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "hmacSha512" }))); },
      hmac(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "hmac" }))); },
      pbkdf2(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "pbkdf2" }))); },
      hkdf(opts) { return unwrapObj(raw.crypto(assign({}, opts, { op: "hkdf" }))); },
      gzipCompress(input) { return unwrapObj(raw.crypto(compressReq("gzipCompress", input))); },
      gzip(input) { return unwrapObj(raw.crypto(compressReq("gzipCompress", input))); },
      gzipDecompress(input) { return unwrapObj(raw.crypto(decompressReq("gzipDecompress", input))); },
      gunzip(input) { return unwrapObj(raw.crypto(decompressReq("gzipDecompress", input))); },
      zlibDeflate(input) { return unwrapObj(raw.crypto(compressReq("zlibDeflate", input))); },
      zlibInflate(input) { return unwrapObj(raw.crypto(decompressReq("zlibInflate", input))); },
      deflateRaw(input) { return unwrapObj(raw.crypto(compressReq("deflateRaw", input))); },
      inflateRaw(input) { return unwrapObj(raw.crypto(decompressReq("inflateRaw", input))); },
    }),
    storage: freeze({
      get(key) {
        return raw.storageGet(String(key ?? "")) ?? null;
      },
      set(key, val) {
        const err = raw.storageSet(
          String(key ?? ""),
          val === null || val === undefined ? "" : String(val),
          val === null || val === undefined
        );
        if (err) {
          throw makeHostError(err);
        }
      },
    }),
  });
  defineProp(globalThis, "host", {
    value: hostObj,
    writable: false,
    enumerable: true,
    configurable: false,
  });
  globalThis.__HGHUBX_ASYNC_HOST__ = {
    settleFetch(id, resp, errMsg) {
      const pair = mapGet.call(pendingFetches, id);
      if (!pair) return;
      mapDelete.call(pendingFetches, id);
      if (errMsg !== null && errMsg !== undefined) {
        pair[1](makeHostError(errMsg));
      } else {
        pair[0](resp);
      }
    },
    clearPendingFetches() {
      mapClear.call(pendingFetches);
    },
  };
  delete globalThis.__HOST_BRIDGE__;
})();
"#;

const INVOKE_SCRIPT_JS: &str = r#"
(function() {
  const origStringify = JSON.stringify;
  const origPromiseResolve = Promise.resolve.bind(Promise);
  function encodeError(err) {
    const msg = err && typeof err === "object" && "message" in err
      ? String(err.message ?? "")
      : String(err ?? "");
    const trimmed = msg.trim();
    const status = err && typeof err === "object" && "status" in err
      ? Number(err.status)
      : NaN;
    if (trimmed === "401" || status === 401 || /^HTTP 401\b/.test(trimmed)) {
      return { __authError: 401 };
    }
    if (/^HTTP \d{3}\b/.test(trimmed)) {
      return { __httpError: trimmed };
    }
    if (err && typeof err === "object" && err.__isHostError) {
      return { __hostError: trimmed };
    }
    if (err && typeof err === "object" && (err.code === "APP_ERROR" || err.userFacing === true) && trimmed) {
      return { __appError: trimmed };
    }
    const name = err && typeof err === "object" && "name" in err && err.name && err.name !== "Error"
      ? String(err.name) + ": "
      : "";
    return { __sourceError: (name + trimmed).trim() || "unknown script error" };
  }
  let callDone = false;
  let callError = null;
  let callValue = null;
  let callPromise = null;

  function resetCall() {
    callDone = false;
    callError = null;
    callValue = null;
    callPromise = null;
  }

  function takeCallState() {
    const out = { done: callDone, error: callError, value: callValue };
    resetCall();
    return out;
  }

  function invokeCall(method, input, fbMethod, fbInput) {
    resetCall();
    const src = globalThis.__SOURCE__;
    if (!src || typeof src !== "object") {
      throw new Error("SRC_RUNTIME: source did not export module.exports");
    }
    let fn = src[method];
    let arg = input;
    if (typeof fn !== "function" && fbMethod && typeof src[fbMethod] === "function") {
      fn = src[fbMethod];
      arg = fbInput;
    }
    if (typeof fn !== "function") {
      if (method === "init") {
        return { done: true, error: null, value: { ok: true } };
      }
      return { done: true, error: { __unsupported: true, method }, value: null };
    }
    try {
      const out = fn.call(src, arg, globalThis.host);
      if (out && (typeof out === "object" || typeof out === "function") && typeof out.then === "function") {
        callPromise = origPromiseResolve(out).then(
          function(resolved) {
            callValue = resolved === undefined ? null : resolved;
            callError = null;
            callDone = true;
            callPromise = null;
          },
          function(err) {
            callValue = null;
            callError = encodeError(err);
            callDone = true;
            callPromise = null;
          }
        );
        return { done: false, error: null, value: null };
      }
      return { done: true, error: null, value: out === undefined ? null : out };
    } catch (err) {
      return { done: true, error: encodeError(err), value: null };
    }
  }

  function isCallDone() {
    return callDone;
  }

  globalThis.__HGHUBX_INVOKER__ = {
    invoke: invokeCall,
    take: takeCallState,
    isDone: isCallDone,
    reset: resetCall,
    encodeError: encodeError,
    objectProto: Object.prototype,
    stringify: origStringify,
  };
})();
"#;

fn map_runtime_err(msg: String, active_epoch: Option<u64>) -> String {
    if msg.contains("interrupted") {
        cancelled_or_timeout_err(active_epoch)
    } else {
        let first_line = msg.lines().next().unwrap_or(&msg).trim();
        if first_line.starts_with("SRC_RUNTIME:") {
            first_line.to_string()
        } else {
            format!("SRC_RUNTIME: {first_line}")
        }
    }
}

fn sanitize_app_error(raw: &str) -> Option<String> {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let cleaned: String = first_line
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("@@i18n:")
        || trimmed.starts_with("@@i18n_join:")
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Execute one method on a QuickJS source package in a bounded, isolated sandbox.
pub async fn invoke_source(
    store: Arc<SourceStore>,
    pkg: impl Into<Arc<SourcePackage>>,
    method: &str,
    input: Value,
    timeout_secs: Option<u64>,
) -> Result<Value, String> {
    invoke_source_with_ctx(store, pkg.into(), method, input, None, None, timeout_secs).await
}

pub async fn invoke_source_with_ctx(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: &str,
    input: Value,
    auth_token: Option<String>,
    base_override: Option<String>,
    timeout_secs: Option<u64>,
) -> Result<Value, String> {
    invoke_source_in_scope(
        store,
        pkg,
        method,
        input,
        None,
        Some((auth_token, base_override)),
        timeout_secs,
        true,
        true,
        None,
        false,
    )
    .await
}

/// Like `invoke_source_with_ctx`, but the caller decides whether an interactive
/// browser verification round may open for this (possibly non-active) source.
pub async fn invoke_source_with_ctx_interactive(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: &str,
    input: Value,
    auth_token: Option<String>,
    base_override: Option<String>,
    timeout_secs: Option<u64>,
    interactive: bool,
) -> Result<Value, String> {
    invoke_source_in_scope(
        store,
        pkg,
        method,
        input,
        None,
        Some((auth_token, base_override)),
        timeout_secs,
        true,
        true,
        None,
        interactive,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn invoke_active_source_with_ctx(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: &str,
    input: Value,
    auth_token: Option<String>,
    base_override: Option<String>,
    timeout_secs: Option<u64>,
    active_epoch: u64,
    interactive: bool,
) -> Result<Value, String> {
    invoke_source_in_scope(
        store,
        pkg,
        method,
        input,
        None,
        Some((auth_token, base_override)),
        timeout_secs,
        true,
        true,
        Some(active_epoch),
        interactive,
    )
    .await
}

/// One-shot `init()` smoke-check used during bulk bundle imports: runs the exact same
/// QuickJS isolation sandbox without serializing bytecode or thrashing `BYTECODE_CACHE`
/// or the warm runtime pool.
pub(super) async fn invoke_source_init_ephemeral(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    timeout_secs: Option<u64>,
) -> Result<Value, String> {
    invoke_source_in_scope(
        store,
        pkg,
        "init",
        json!({}),
        None,
        None,
        timeout_secs,
        false,
        false,
        None,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn invoke_source_with_fallback(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: &str,
    input: Value,
    fallback_method: &str,
    fallback_input: Value,
    auth_token: Option<String>,
    base_override: Option<String>,
    timeout_secs: Option<u64>,
    active_epoch: Option<u64>,
) -> Result<Value, String> {
    invoke_source_in_scope(
        store,
        pkg,
        method,
        input,
        Some((fallback_method, fallback_input)),
        Some((auth_token, base_override)),
        timeout_secs,
        true,
        true,
        active_epoch,
        false,
    )
    .await
}

/// A check belongs to the installed package, not the currently active line.
pub(super) async fn invoke_source_for_check(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: &str,
    input: Value,
) -> Result<Value, String> {
    invoke_source_in_scope(
        store,
        pkg,
        method,
        input,
        None,
        None,
        Some(12),
        true,
        false,
        None,
        false,
    )
    .await
}

fn sha256_str(s: &str) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, s.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct WarmSlotKey {
    source_id: String,
    version: String,
    code_sha256: String,
    manifest_digest: [u8; 32],
    base_url: String,
    strict_security: bool,
    has_line_context: bool,
    /// Fixed-size SHA-256 digest of auth token (plaintext token is never retained in pool keys).
    auth_token_digest: Option<[u8; 32]>,
    session_epoch: u64,
    store_ptr: usize,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::source) struct DetailPlaybackReadScope {
    sandbox: WarmSlotKey,
    active_epoch: u64,
    video_id: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::source) enum DetailPlaybackReadKind {
    Detail,
    Playback,
}

impl DetailPlaybackReadScope {
    fn for_job(job: &SandboxJob) -> Option<(Self, DetailPlaybackReadKind)> {
        let kind = match job.method.as_str() {
            "detail" => DetailPlaybackReadKind::Detail,
            "playback" => DetailPlaybackReadKind::Playback,
            _ => return None,
        };
        if job.fallback.is_some()
            || !job.pkg.manifest.network.is_browser_mode()
            || job.pkg.manifest.capabilities.account
            || job.auth_token.is_some()
        {
            return None;
        }
        Some((
            Self {
                sandbox: job.warm_key.clone(),
                active_epoch: job.active_epoch?,
                video_id: job.input.get("id")?.as_i64().filter(|id| *id > 0)?,
            },
            kind,
        ))
    }

    pub(super) fn is_current(&self) -> bool {
        !is_source_switched(Some(self.active_epoch))
            && AUTH_SESSION_EPOCH.load(Ordering::Acquire) == self.sandbox.session_epoch
            && crate::network_policy::strict_security() == self.sandbox.strict_security
    }
}

fn is_non_pooled_method(method: &str) -> bool {
    matches!(
        method,
        "init" | "login" | "register" | "logout" | "authSendCode" | "authCaptcha"
    )
}

fn bumps_auth_session_epoch(method: &str) -> bool {
    matches!(method, "login" | "register" | "logout")
}

struct AuthEpochBumpOnDrop {
    active: bool,
}

impl Drop for AuthEpochBumpOnDrop {
    fn drop(&mut self) {
        if self.active {
            AUTH_SESSION_EPOCH.fetch_add(1, Ordering::AcqRel);
        }
    }
}

struct WarmHandles {
    invoke: Persistent<Function<'static>>,
    take: Persistent<Function<'static>>,
    is_done: Persistent<Function<'static>>,
    reset: Persistent<Function<'static>>,
    encode_error: Persistent<Function<'static>>,
    object_proto: Persistent<Object<'static>>,
    stringify: Persistent<Function<'static>>,
    settle_fetch: Persistent<Function<'static>>,
    clear_pending_fetches: Persistent<Function<'static>>,
}

struct WarmRuntime {
    handles: Option<WarmHandles>,
    ctx: Context,
    call_state: Rc<RefCell<Option<ActiveCallState>>>,
    rt: Runtime,
    key: WarmSlotKey,
    store_weak: ArcWeak<SourceStore>,
    calls: u32,
}

impl Drop for WarmRuntime {
    fn drop(&mut self) {
        self.rt.set_interrupt_handler(None);
        *self.call_state.borrow_mut() = None;
        if let Some(handles) = self.handles.take() {
            self.ctx.with(|_| drop(handles));
        }
    }
}

struct SandboxJob {
    trace: Option<super::fetch_trace::Call>,
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: String,
    input: Value,
    fallback: Option<(String, Value)>,
    auth_token: Option<String>,
    base_url: String,
    allowed_origins: Vec<String>,
    navigation_origins: Vec<String>,
    publish_origins: Vec<String>,
    cookie_origins: Vec<String>,
    allow_interactive_browser: bool,
    interactive_budget: Option<Arc<AtomicBool>>,
    handle: tokio::runtime::Handle,
    timeout_secs: u64,
    cancel_flag: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    active_epoch: Option<u64>,
    cache_bytecode: bool,
    warm_key: WarmSlotKey,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

struct WarmWorkerJob {
    job: Box<SandboxJob>,
    reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
}

type RetainedWarmSlot = (WarmSlotKey, ArcWeak<SourceStore>);

struct WarmWorkerHandle {
    id: u64,
    tx: std::sync::mpsc::SyncSender<WarmWorkerJob>,
    last_slot: Option<RetainedWarmSlot>,
    last_used: Instant,
}

struct WarmPoolState {
    next_id: u64,
    active_workers: usize,
    idle: Vec<WarmWorkerHandle>,
}

static WARM_POOL: Lazy<Mutex<WarmPoolState>> = Lazy::new(|| {
    Mutex::new(WarmPoolState {
        next_id: 1,
        active_workers: 0,
        idle: Vec::new(),
    })
});

struct WorkerExitGuard {
    worker_id: u64,
    disarmed: bool,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let mut pool = WARM_POOL.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = pool.idle.iter().position(|w| w.id == self.worker_id) {
                pool.idle.remove(pos);
            }
            pool.active_workers = pool.active_workers.saturating_sub(1);
        }
    }
}

fn map_error_object<'js>(
    err_obj: &Object<'js>,
    cancel_flag: &AtomicBool,
    active_epoch: Option<u64>,
    deadline: Instant,
) -> String {
    if let Ok(Some(code)) = err_obj.get::<_, Option<u64>>("__authError") {
        if code == 401 {
            return "401".to_string();
        }
    }
    if let Ok(Some(http_err)) = err_obj.get::<_, Option<String>>("__httpError") {
        return http_err;
    }
    if let Ok(Some(host_err)) = err_obj.get::<_, Option<String>>("__hostError") {
        return host_err;
    }
    if let Ok(Some(app_err)) = err_obj.get::<_, Option<String>>("__appError") {
        if let Some(clean) = sanitize_app_error(&app_err) {
            return clean;
        }
        return format!("SRC_RUNTIME: {app_err}");
    }
    if let Ok(Some(source_err)) = err_obj.get::<_, Option<String>>("__sourceError") {
        if source_err.contains("interrupted")
            && is_call_interrupted(cancel_flag, active_epoch, deadline)
        {
            return cancelled_or_timeout_err(active_epoch);
        }
        if source_err.starts_with("SRC_PARSE")
            || source_err.starts_with("error.maccms")
            || source_err.starts_with("@@i18n:[\"error.maccms")
        {
            return source_err;
        }
        return format!("SRC_RUNTIME: {source_err}");
    }
    if err_obj.get::<_, Option<bool>>("__unsupported").ok().flatten() == Some(true) {
        let method = err_obj
            .get::<_, Option<String>>("method")
            .ok()
            .flatten()
            .unwrap_or_else(|| "unknown".to_string());
        return format!("SRC_UNSUPPORTED:{method}");
    }
    "SRC_RUNTIME: unknown script error".to_string()
}

fn map_caught_js_error<'js>(
    ctx: &Ctx<'js>,
    caught: CaughtError<'js>,
    encode_error: &Function<'js>,
    cancel_flag: &AtomicBool,
    active_epoch: Option<u64>,
    deadline: Instant,
) -> String {
    if is_call_interrupted(cancel_flag, active_epoch, deadline)
        && caught.to_string().contains("interrupted")
    {
        return cancelled_or_timeout_err(active_epoch);
    }
    if let CaughtError::Exception(exc) = caught {
        if let Ok(err_obj) = encode_error.call::<_, Object<'js>>((exc,)) {
            return map_error_object(&err_obj, cancel_flag, active_epoch, deadline);
        }
        return map_runtime_err(
            CaughtError::from_error(ctx, rquickjs::Error::Exception).to_string(),
            active_epoch,
        );
    }
    map_runtime_err(caught.to_string(), active_epoch)
}

#[allow(clippy::too_many_arguments)]
fn decode_js_return_value<'js>(
    ctx: &Ctx<'js>,
    val: rquickjs::Value<'js>,
    object_proto: &Object<'js>,
    stringify: &Function<'js>,
    encode_error: &Function<'js>,
    cancel_flag: &AtomicBool,
    active_epoch: Option<u64>,
    deadline: Instant,
) -> Result<Value, String> {
    let to_json_atom = Atom::from_str(ctx.clone(), "toJSON")
        .map_err(|e| format!("SRC_RUNTIME: failed to prepare serializer: {e}"))?;
    let mut budget = MAX_FAST_SERDE_NODES;
    match try_js_value_to_serde(&val, object_proto, &to_json_atom, 0, &mut budget) {
        Ok(parsed) => Ok(parsed),
        Err(FastJsConvertErr::Js(err)) => {
            let caught = CaughtError::from_error(ctx, err);
            Err(map_caught_js_error(
                ctx,
                caught,
                encode_error,
                cancel_flag,
                active_epoch,
                deadline,
            ))
        }
        Err(FastJsConvertErr::Fallback) => {
            let encoded = stringify.call::<_, rquickjs::Value<'js>>((val,)).catch(ctx);
            match encoded {
                Ok(js_str_val) => {
                    if js_str_val.is_undefined() || js_str_val.is_null() {
                        return Ok(Value::Null);
                    }
                    let json_str = js_str_val
                        .as_string()
                        .and_then(|s| s.to_string().ok())
                        .ok_or_else(|| "SRC_RUNTIME: failed to read serialized result".to_string())?;
                    serde_json::from_str(&json_str).map_err(|e| format!("SRC_PARSE_JSON:{e}"))
                }
                Err(caught) => Err(map_caught_js_error(
                    ctx,
                    caught,
                    encode_error,
                    cancel_flag,
                    active_epoch,
                    deadline,
                )),
            }
        }
    }
}

fn build_active_call_state(
    job: &SandboxJob,
    deadline: Instant,
    deadline_extra_ms: Arc<AtomicU64>,
    detail_playback_read: Option<(DetailPlaybackReadScope, DetailPlaybackReadKind)>,
    trace: Option<super::fetch_trace::Call>,
) -> (
    ActiveCallState,
    tokio::sync::mpsc::UnboundedReceiver<AsyncFetchCompletion>,
) {
    let (async_fetches, fetch_rx) = AsyncFetchState::new();
    (
        ActiveCallState {
            trace,
            store: Arc::clone(&job.store),
            source_id: job.pkg.manifest.id.clone(),
            source_name: job.pkg.manifest.name.clone(),
            auth_token: job.auth_token.clone(),
            timeout_ms: job.timeout_secs * 1000,
            network_mode_browser: job.pkg.manifest.network.is_browser_mode(),
            allow_interactive_browser: job.allow_interactive_browser,
            interactive_budget: job.interactive_budget.clone(),
            detail_playback_read,
            allowed_origins: Rc::new(job.allowed_origins.clone()),
            navigation_origins: Rc::new(job.navigation_origins.clone()),
            publish_origins: Rc::new(job.publish_origins.clone()),
            cookie_origins: Rc::new(job.cookie_origins.clone()),
            fetch_handle: job.handle.clone(),
            deadline,
            deadline_extra_ms,
            cancel_flag: Arc::clone(&job.cancel_flag),
            cancel_notify: Arc::clone(&job.cancel_notify),
            active_epoch: job.active_epoch,
            crypto_vault: CryptoVault::new(),
            html_cache: HtmlDocCache::new(),
            owned_html_docs: Vec::new(),
            used_html_query: false,
            async_fetches,
        },
        fetch_rx,
    )
}

impl WarmRuntime {
    fn matches(&self, key: &WarmSlotKey, store: &Arc<SourceStore>) -> bool {
        self.key == *key
            && self
                .store_weak
                .upgrade()
                .is_some_and(|existing| Arc::ptr_eq(&existing, store))
    }

    fn initialize(job: &SandboxJob, deadline: Instant) -> Result<Self, String> {
        if is_source_switched(job.active_epoch) {
            return Err("SRC_CANCELLED".to_string());
        }
        let rt = Runtime::new()
            .map_err(|e| format!("SRC_RUNTIME: failed to initialize QuickJS runtime: {e}"))?;
        rt.set_memory_limit(MAX_MEMORY_BYTES);
        rt.set_max_stack_size(MAX_STACK_BYTES);
        let cancel_int = Arc::clone(&job.cancel_flag);
        let active_epoch = job.active_epoch;
        rt.set_interrupt_handler(Some(Box::new(move || {
            is_call_interrupted(&cancel_int, active_epoch, deadline)
        })));
        let _int_guard = InterruptGuard { rt: &rt };

        let ctx = Context::full(&rt)
            .map_err(|e| format!("SRC_RUNTIME: failed to initialize QuickJS context: {e}"))?;
        let call_state = Rc::new(RefCell::new(None));
        let init_extra_ms = Arc::new(AtomicU64::new(0));
        let (init_state, _init_fetch_rx) =
            build_active_call_state(job, deadline, init_extra_ms, None, None);
        let _state_guard = CallStateGuard::install(&call_state, init_state);

        let info_val = json!({
            "sourceId": job.pkg.manifest.id,
            "name": job.pkg.manifest.name,
            "version": job.pkg.manifest.version,
            "baseUrl": job.base_url,
            "origins": job.pkg.manifest.network.origins,
            "mediaOrigins": job.pkg.manifest.network.media_origins,
            "publishOrigins": job.pkg.manifest.network.publish_origins,
            "networkMode": if job.pkg.manifest.network.is_browser_mode() { "browser" } else { "http" },
            "limits": {
                "maxHtmlBytes": MAX_HTML_BYTES,
                "maxResponseBytes": MAX_RESPONSE_BYTES,
            }
        });

        let bc_entry = if job.cache_bytecode {
            let key = bytecode_cache_key(&job.pkg);
            let cached = BYTECODE_CACHE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key);
            Some((key, cached))
        } else {
            None
        };

        let handles = ctx.with(|ctx| -> Result<WarmHandles, String> {
            let globals = ctx.globals();
            let bridge = Object::new(ctx.clone())
                .map_err(|e| format!("SRC_RUNTIME: failed to create host bridge: {e}"))?;
            let info_js = serde_value_to_js(&ctx, &info_val)
                .map_err(|e| format!("SRC_RUNTIME: failed to set info: {e}"))?;
            bridge
                .set("info", info_js)
                .map_err(|e| format!("SRC_RUNTIME: failed to set info: {e}"))?;

            let token_state = Rc::clone(&call_state);
            let get_auth_token = Function::new(ctx.clone(), move || -> Option<String> {
                token_state
                    .borrow()
                    .as_ref()
                    .and_then(|st| st.auth_token.clone())
            })
            .map_err(|e| format!("SRC_RUNTIME: failed to create authToken bridge: {e}"))?;
            bridge
                .set("getAuthToken", get_auth_token)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind authToken bridge: {e}"))?;

            let timeout_state = Rc::clone(&call_state);
            let get_timeout_ms = Function::new(ctx.clone(), move || -> u64 {
                timeout_state
                    .borrow()
                    .as_ref()
                    .map_or(DEFAULT_TIMEOUT_SECS * 1000, |st| st.timeout_ms)
            })
            .map_err(|e| format!("SRC_RUNTIME: failed to create timeout bridge: {e}"))?;
            bridge
                .set("getTimeoutMs", get_timeout_ms)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind timeout bridge: {e}"))?;

            let fetch_fn = make_fetch_fn(ctx.clone(), Rc::clone(&call_state))
                .map_err(|e| format!("SRC_RUNTIME: failed to create host.fetch: {e}"))?;
            bridge
                .set("fetch", fetch_fn)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind host.fetch: {e}"))?;

            let fetch_async_fn = make_fetch_async_start_fn(ctx.clone(), Rc::clone(&call_state))
                .map_err(|e| format!("SRC_RUNTIME: failed to create host.fetchAsync: {e}"))?;
            bridge
                .set("fetchAsyncStart", fetch_async_fn)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind host.fetchAsync: {e}"))?;

            let browser_fetch_fn = make_browser_fetch_fn(ctx.clone(), Rc::clone(&call_state))
                .map_err(|e| format!("SRC_RUNTIME: failed to create host.browserFetch: {e}"))?;
            bridge
                .set("browserFetch", browser_fetch_fn)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind host.browserFetch: {e}"))?;

            let html_fn = make_html_fn(ctx.clone(), Rc::clone(&call_state))
                .map_err(|e| format!("SRC_RUNTIME: failed to create host.htmlQuery: {e}"))?;
            bridge
                .set("htmlQuery", html_fn)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind host.htmlQuery: {e}"))?;

            let crypto_fn = make_crypto_fn(ctx.clone(), Rc::clone(&call_state))
                .map_err(|e| format!("SRC_RUNTIME: failed to create host.crypto: {e}"))?;
            bridge
                .set("crypto", crypto_fn)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind host.crypto: {e}"))?;

            let crypto_bytes_fn = make_crypto_bytes_fn(ctx.clone(), Rc::clone(&call_state))
                .map_err(|e| format!("SRC_RUNTIME: failed to create host.cryptoBytes: {e}"))?;
            bridge
                .set("cryptoBytes", crypto_bytes_fn)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind host.cryptoBytes: {e}"))?;

            let st_get_state = Rc::clone(&call_state);
            let storage_get = Function::new(ctx.clone(), move |key: String| -> Option<String> {
                let borrow = st_get_state.borrow();
                let st = borrow.as_ref()?;
                st.store.kv_get(&st.source_id, &key)
            })
            .map_err(|e| format!("SRC_RUNTIME: failed to create host.storage.get: {e}"))?;
            bridge
                .set("storageGet", storage_get)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind storageGet: {e}"))?;

            let st_set_state = Rc::clone(&call_state);
            let storage_set = Function::new(
                ctx.clone(),
                move |key: String, val: String, clear: bool| -> Option<String> {
                    let borrow = st_set_state.borrow();
                    let Some(st) = borrow.as_ref() else {
                        return Some("SRC_RUNTIME: inactive sandbox call".into());
                    };
                    st.store
                        .kv_set_with_handle(
                            &st.source_id,
                            &key,
                            (!clear).then_some(val),
                            Some(&st.fetch_handle),
                        )
                        .err()
                },
            )
            .map_err(|e| format!("SRC_RUNTIME: failed to create host.storage.set: {e}"))?;
            bridge
                .set("storageSet", storage_set)
                .map_err(|e| format!("SRC_RUNTIME: failed to bind storageSet: {e}"))?;

            globals
                .set("__HOST_BRIDGE__", bridge)
                .map_err(|e| format!("SRC_RUNTIME: failed to inject host bridge: {e}"))?;

            eval_cached_module(&ctx, "host_shim.js", HOST_SHIM_JS, &HOST_SHIM_BC)
                .catch(&ctx)
                .map_err(|e| format!("SRC_RUNTIME: failed to initialize host shim: {e}"))?;

            eval_cached_module(&ctx, "invoke.js", INVOKE_SCRIPT_JS, &INVOKE_SCRIPT_BC)
                .catch(&ctx)
                .map_err(|e| format!("SRC_RUNTIME: failed to initialize invoker: {e}"))?;

            let async_host_obj: Object<'_> = globals
                .get("__HGHUBX_ASYNC_HOST__")
                .map_err(|e| format!("SRC_RUNTIME: failed to read async host handle: {e}"))?;
            let settle_fetch: Function<'_> = async_host_obj
                .get("settleFetch")
                .map_err(|e| format!("SRC_RUNTIME: failed to read settleFetch fn: {e}"))?;
            let clear_pending_fetches: Function<'_> = async_host_obj
                .get("clearPendingFetches")
                .map_err(|e| format!("SRC_RUNTIME: failed to read clearPendingFetches fn: {e}"))?;
            globals
                .remove("__HGHUBX_ASYNC_HOST__")
                .map_err(|e| format!("SRC_RUNTIME: failed to seal async host handle: {e}"))?;

            let invoker_obj: Object<'_> = globals
                .get("__HGHUBX_INVOKER__")
                .map_err(|e| format!("SRC_RUNTIME: failed to read invoker handle: {e}"))?;
            let invoke: Function<'_> = invoker_obj
                .get("invoke")
                .map_err(|e| format!("SRC_RUNTIME: failed to read invoke fn: {e}"))?;
            let take: Function<'_> = invoker_obj
                .get("take")
                .map_err(|e| format!("SRC_RUNTIME: failed to read take fn: {e}"))?;
            let is_done: Function<'_> = invoker_obj
                .get("isDone")
                .map_err(|e| format!("SRC_RUNTIME: failed to read isDone fn: {e}"))?;
            let reset: Function<'_> = invoker_obj
                .get("reset")
                .map_err(|e| format!("SRC_RUNTIME: failed to read reset fn: {e}"))?;
            let encode_error: Function<'_> = invoker_obj
                .get("encodeError")
                .map_err(|e| format!("SRC_RUNTIME: failed to read encodeError fn: {e}"))?;
            let object_proto: Object<'_> = invoker_obj
                .get("objectProto")
                .map_err(|e| format!("SRC_RUNTIME: failed to read objectProto: {e}"))?;
            let stringify: Function<'_> = invoker_obj
                .get("stringify")
                .map_err(|e| format!("SRC_RUNTIME: failed to read stringify fn: {e}"))?;
            globals
                .remove("__HGHUBX_INVOKER__")
                .map_err(|e| format!("SRC_RUNTIME: failed to seal invoker handle: {e}"))?;

            let handles = WarmHandles {
                invoke: Persistent::save(&ctx, invoke),
                take: Persistent::save(&ctx, take),
                is_done: Persistent::save(&ctx, is_done),
                reset: Persistent::save(&ctx, reset),
                encode_error: Persistent::save(&ctx, encode_error),
                object_proto: Persistent::save(&ctx, object_proto),
                stringify: Persistent::save(&ctx, stringify),
                settle_fetch: Persistent::save(&ctx, settle_fetch),
                clear_pending_fetches: Persistent::save(&ctx, clear_pending_fetches),
            };

            let map_load_err = |e: CaughtError<'_>| -> String {
                let msg = e.to_string();
                if msg.contains("interrupted") {
                    cancelled_or_timeout_err(job.active_epoch)
                } else {
                    format!("SRC_RUNTIME: failed to load source script: {e}")
                }
            };
            let module = match bc_entry {
                Some((_, Some(ref bc))) => {
                    // SAFETY: `bc` was serialized in-process by `Module::write` on the same QuickJS build.
                    match unsafe { Module::load(ctx.clone(), bc) }.catch(&ctx) {
                        Ok(loaded) => loaded,
                        Err(_) => {
                            Module::declare(ctx.clone(), "source.js", wrap_source_script(&job.pkg.code))
                                .catch(&ctx)
                                .map_err(map_load_err)?
                        }
                    }
                }
                Some((bc_key, None)) => {
                    // Single-flight bytecode compilation per `(source_id, version, code_sha256)`
                    // so concurrent cold calls do not parse the same 200-400 KB script in parallel.
                    let gate = acquire_bytecode_compile_gate(&bc_key);
                    let _compile_guard = gate.lock().unwrap_or_else(|e| e.into_inner());
                    if is_source_switched(job.active_epoch) {
                        return Err("SRC_CANCELLED".to_string());
                    }
                    if is_call_interrupted(&job.cancel_flag, job.active_epoch, deadline) {
                        return Err("SRC_TIMEOUT".to_string());
                    }
                    let raced_bc = BYTECODE_CACHE
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&bc_key);
                    if let Some(ref bc) = raced_bc {
                        // SAFETY: `bc` was serialized in-process by `Module::write` on the same QuickJS build.
                        match unsafe { Module::load(ctx.clone(), bc) }.catch(&ctx) {
                            Ok(loaded) => loaded,
                            Err(_) => {
                                Module::declare(ctx.clone(), "source.js", wrap_source_script(&job.pkg.code))
                                    .catch(&ctx)
                                    .map_err(map_load_err)?
                            }
                        }
                    } else {
                        let declared =
                            Module::declare(ctx.clone(), "source.js", wrap_source_script(&job.pkg.code))
                                .catch(&ctx)
                                .map_err(map_load_err)?;
                        if let Ok(bytes) = declared.write(WriteOptions::default()) {
                            let len = bytes.len();
                            BYTECODE_CACHE
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert(bc_key, Arc::new(bytes), len);
                        }
                        declared
                    }
                }
                None => Module::declare(ctx.clone(), "source.js", wrap_source_script(&job.pkg.code))
                    .catch(&ctx)
                    .map_err(map_load_err)?,
            };
            let (_, promise) = module.eval().catch(&ctx).map_err(map_load_err)?;
            promise.finish::<()>().catch(&ctx).map_err(map_load_err)?;
            if let Ok(clear_fn) = handles.clear_pending_fetches.clone().restore(&ctx) {
                let _ = clear_fn.call::<_, ()>(());
            }

            Ok(handles)
        })
        .map_err(|err| {
            if is_source_switched(job.active_epoch) {
                "SRC_CANCELLED".to_string()
            } else {
                err
            }
        })?;

        drop(_state_guard);
        drop(_int_guard);
        Ok(Self {
            handles: Some(handles),
            ctx,
            call_state,
            rt,
            key: job.warm_key.clone(),
            store_weak: Arc::downgrade(&job.store),
            calls: 0,
        })
    }

    fn execute_call(
        &mut self,
        job: &SandboxJob,
        deadline: Instant,
    ) -> (Result<Value, String>, bool, bool, Instant) {
        let cancel_int = Arc::clone(&job.cancel_flag);
        let active_epoch = job.active_epoch;
        let deadline_extra_ms = Arc::new(AtomicU64::new(0));
        let extra_int = Arc::clone(&deadline_extra_ms);
        self.rt.set_interrupt_handler(Some(Box::new(move || {
            let eff = deadline + Duration::from_millis(extra_int.load(Ordering::Acquire));
            is_call_interrupted(&cancel_int, active_epoch, eff)
        })));
        let _int_guard = InterruptGuard { rt: &self.rt };
        let (call_state_val, mut fetch_rx) = build_active_call_state(
            job,
            deadline,
            Arc::clone(&deadline_extra_ms),
            DetailPlaybackReadScope::for_job(job),
            job.trace,
        );
        let state_guard = CallStateGuard::install(&self.call_state, call_state_val);

        let Some(handles) = self.handles.as_ref() else {
            let (used_html, had_aborted) = state_guard.take_cleanup_flags();
            return (
                Err("SRC_RUNTIME: missing invoker handle".to_string()),
                used_html,
                had_aborted,
                deadline,
            );
        };

        let initial_outcome: Result<Option<Result<Value, String>>, String> = self.ctx.with(|ctx| {
            let invoke = handles
                .invoke
                .clone()
                .restore(&ctx)
                .map_err(|e| format!("SRC_RUNTIME: failed to restore invoker: {e}"))?;
            let encode_error = handles
                .encode_error
                .clone()
                .restore(&ctx)
                .map_err(|e| format!("SRC_RUNTIME: failed to restore error encoder: {e}"))?;
            let object_proto = handles
                .object_proto
                .clone()
                .restore(&ctx)
                .map_err(|e| format!("SRC_RUNTIME: failed to restore object prototype: {e}"))?;
            let stringify = handles
                .stringify
                .clone()
                .restore(&ctx)
                .map_err(|e| format!("SRC_RUNTIME: failed to restore JSON serializer: {e}"))?;

            let input_js = serde_value_to_js(&ctx, &job.input)
                .map_err(|e| format!("SRC_RUNTIME: failed to convert input: {e}"))?;
            let (fb_method_js, fb_input_js) = match &job.fallback {
                Some((fb_m, fb_in)) => (
                    rquickjs::String::from_str(ctx.clone(), fb_m)
                        .map_err(|e| format!("SRC_RUNTIME: failed to convert fallback method: {e}"))?
                        .into_value(),
                    serde_value_to_js(&ctx, fb_in)
                        .map_err(|e| format!("SRC_RUNTIME: failed to convert fallback input: {e}"))?,
                ),
                None => (
                    rquickjs::Value::new_null(ctx.clone()),
                    rquickjs::Value::new_null(ctx.clone()),
                ),
            };

            let outcome: Object<'_> = invoke
                .call((job.method.as_str(), input_js, fb_method_js, fb_input_js))
                .catch(&ctx)
                .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch))?;

            let done: bool = outcome
                .get("done")
                .map_err(|e| format!("SRC_RUNTIME: failed to read source result: {e}"))?;
            if !done {
                return Ok(None);
            }
            let err_val: rquickjs::Value<'_> = outcome
                .get("error")
                .map_err(|e| format!("SRC_RUNTIME: failed to read source error: {e}"))?;
            if let Some(err_obj) = err_val.as_object() {
                let eff_deadline =
                    deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
                return Ok(Some(Err(map_error_object(
                    err_obj,
                    &job.cancel_flag,
                    job.active_epoch,
                    eff_deadline,
                ))));
            }
            let value_js: rquickjs::Value<'_> = outcome
                .get("value")
                .map_err(|e| format!("SRC_RUNTIME: failed to read source result: {e}"))?;
            let eff_deadline =
                deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
            Ok(Some(decode_js_return_value(
                &ctx,
                value_js,
                &object_proto,
                &stringify,
                &encode_error,
                &job.cancel_flag,
                job.active_epoch,
                eff_deadline,
            )))
        });

        let mut result = match initial_outcome {
            Err(e) => Err(e),
            Ok(Some(res)) => res,
            Ok(None) => {
                let mut job_err_msg = None;
                'event_loop: loop {
                    loop {
                        let eff_deadline = deadline
                            + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
                        if is_call_interrupted(&job.cancel_flag, job.active_epoch, eff_deadline) {
                            job_err_msg = Some(cancelled_or_timeout_err(job.active_epoch));
                            break 'event_loop;
                        }
                        match self.rt.execute_pending_job() {
                            Ok(true) => continue,
                            Ok(false) => break,
                            Err(job_err) => {
                                let msg = job_err.0.with(|ectx| {
                                    CaughtError::from_error(&ectx, rquickjs::Error::Exception)
                                        .to_string()
                                });
                                job_err_msg = Some(map_runtime_err(msg, job.active_epoch));
                                break 'event_loop;
                            }
                        }
                    }

                    let is_done = match self.ctx.with(|ctx| -> Result<bool, String> {
                        let is_done_fn = handles
                            .is_done
                            .clone()
                            .restore(&ctx)
                            .map_err(|e| format!("SRC_RUNTIME: failed to restore isDone handle: {e}"))?;
                        is_done_fn
                            .call::<_, bool>(())
                            .catch(&ctx)
                            .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch))
                    }) {
                        Ok(flag) => flag,
                        Err(err) => {
                            job_err_msg = Some(err);
                            break 'event_loop;
                        }
                    };
                    if is_done {
                        break 'event_loop;
                    }

                    let (in_flight_count, in_flight_browser, dynamic_browser_in_flight) = {
                        let borrow = self.call_state.borrow();
                        borrow.as_ref().map_or((0, 0, None), |st| {
                            (
                                st.async_fetches.in_flight.len(),
                                st.async_fetches.in_flight_browser,
                                Some(Arc::clone(&st.async_fetches.dynamic_browser_in_flight)),
                            )
                        })
                    };
                    if in_flight_count == 0 {
                        break 'event_loop;
                    }

                    let mut browser_wait_ms: u64 = 0;
                    let next_completion = match fetch_rx.try_recv() {
                        Ok(comp) => Ok(comp),
                        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                            break 'event_loop;
                        }
                        Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                            let has_dynamic_browser = dynamic_browser_in_flight
                                .as_ref()
                                .is_some_and(|c| c.load(Ordering::Acquire) > 0)
                                || (job.allow_interactive_browser
                                    && super::browser_fetch::is_interactive_round_active(&job.pkg.manifest.id));
                            let eff_deadline = deadline
                                + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
                            let mut extended_for_browser =
                                in_flight_browser > 0 || has_dynamic_browser;
                            let mut wait_limit = if extended_for_browser {
                                Duration::from_millis(MAX_BROWSER_FETCH_DEADLINE_EXT_MS)
                            } else {
                                let rem = eff_deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    job_err_msg = Some(cancelled_or_timeout_err(job.active_epoch));
                                    break 'event_loop;
                                }
                                rem
                            };
                            let mut wait_started = extended_for_browser.then(Instant::now);
                            let cancel_flag = &job.cancel_flag;
                            let cancel_notify = &job.cancel_notify;
                            let active_epoch = job.active_epoch;
                            let source_id_ref = job.pkg.manifest.id.as_str();
                            let allow_interactive = job.allow_interactive_browser;
                            let res = job.handle.block_on(async {
                                let notified = cancel_notify.notified();
                                tokio::pin!(notified);
                                notified.as_mut().enable();
                                if is_source_switched(active_epoch) {
                                    return Err("SRC_CANCELLED".to_string());
                                }
                                if cancel_flag.load(Ordering::Acquire) {
                                    return Err("SRC_TIMEOUT".to_string());
                                }
                                loop {
                                    let step = if let Some(expected_epoch) = active_epoch {
                                        tokio::select! {
                                            biased;
                                            _ = wait_active_source_switch(expected_epoch) => Err(Some("SRC_CANCELLED".to_string())),
                                            _ = &mut notified => Err(Some("SRC_TIMEOUT".to_string())),
                                            _ = tokio::time::sleep(wait_limit) => Err(None),
                                            msg = fetch_rx.recv() => msg.ok_or_else(|| Some("SRC_RUNTIME: async fetch channel closed".to_string())),
                                        }
                                    } else {
                                        tokio::select! {
                                            biased;
                                            _ = &mut notified => Err(Some("SRC_TIMEOUT".to_string())),
                                            _ = tokio::time::sleep(wait_limit) => Err(None),
                                            msg = fetch_rx.recv() => msg.ok_or_else(|| Some("SRC_RUNTIME: async fetch channel closed".to_string())),
                                        }
                                    };
                                    match step {
                                        Ok(comp) => return Ok(comp),
                                        Err(Some(err)) => return Err(err),
                                        Err(None) => {
                                            let dynamic_active = dynamic_browser_in_flight
                                                .as_ref()
                                                .is_some_and(|c| c.load(Ordering::Acquire) > 0)
                                                || (allow_interactive
                                                    && super::browser_fetch::is_interactive_round_active(source_id_ref));
                                            if !extended_for_browser && dynamic_active {
                                                extended_for_browser = true;
                                                wait_started = Some(Instant::now());
                                                wait_limit = Duration::from_millis(
                                                    MAX_BROWSER_FETCH_DEADLINE_EXT_MS,
                                                );
                                                continue;
                                            }
                                            return Err("SRC_TIMEOUT".to_string());
                                        }
                                    }
                                }
                            });
                            if let Some(started) = wait_started {
                                browser_wait_ms = started.elapsed().as_millis().min(125_000) as u64;
                                if browser_wait_ms > 0 {
                                    let prev = deadline_extra_ms.load(Ordering::Acquire);
                                    let next = prev
                                        .saturating_add(browser_wait_ms)
                                        .min(MAX_BROWSER_FETCH_DEADLINE_EXT_MS);
                                    deadline_extra_ms.store(next, Ordering::Release);
                                }
                            }
                            res
                        }
                    };

                    let comp = match next_completion {
                        Ok(c) => c,
                        Err(err) => {
                            job_err_msg = Some(err);
                            break 'event_loop;
                        }
                    };

                    {
                        let mut borrow = self.call_state.borrow_mut();
                        if let Some(st) = borrow.as_mut() {
                            st.async_fetches.in_flight.remove(&comp.id);
                            if comp.is_browser {
                                st.async_fetches.in_flight_browser =
                                    st.async_fetches.in_flight_browser.saturating_sub(1);
                            }
                        }
                    }

                    let uncredited_browser_ms =
                        comp.browser_elapsed_ms.saturating_sub(browser_wait_ms);
                    if uncredited_browser_ms > 0 {
                        let prev = deadline_extra_ms.load(Ordering::Acquire);
                        let next = prev
                            .saturating_add(uncredited_browser_ms)
                            .min(MAX_BROWSER_FETCH_DEADLINE_EXT_MS);
                        deadline_extra_ms.store(next, Ordering::Release);
                    }

                    let settle_res = self.ctx.with(|ctx| -> Result<(), String> {
                        let settle_fn = handles
                            .settle_fetch
                            .clone()
                            .restore(&ctx)
                            .map_err(|e| format!("SRC_RUNTIME: failed to restore settleFetch handle: {e}"))?;
                        match comp.outcome {
                            Ok(AsyncFetchPayload::Http(resp)) => {
                                let js_resp = host_http_response_to_js(&ctx, resp)
                                    .catch(&ctx)
                                    .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch))?;
                                settle_fn
                                    .call::<_, ()>((
                                        comp.id as f64,
                                        js_resp,
                                        rquickjs::Value::new_null(ctx.clone()),
                                    ))
                                    .catch(&ctx)
                                    .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch))
                            }
                            Ok(AsyncFetchPayload::Browser(resp)) => {
                                let js_resp = browser_fetch_response_to_js(&ctx, resp)
                                    .catch(&ctx)
                                    .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch))?;
                                settle_fn
                                    .call::<_, ()>((
                                        comp.id as f64,
                                        js_resp,
                                        rquickjs::Value::new_null(ctx.clone()),
                                    ))
                                    .catch(&ctx)
                                    .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch))
                            }
                            Err(err_msg) => settle_fn
                                .call::<_, ()>((
                                    comp.id as f64,
                                    rquickjs::Value::new_null(ctx.clone()),
                                    err_msg,
                                ))
                                .catch(&ctx)
                                .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch)),
                        }
                    });
                    if let Err(err) = settle_res {
                        job_err_msg = Some(err);
                        break 'event_loop;
                    }
                }
                if let Some(err) = job_err_msg {
                    Err(err)
                } else {
                    self.ctx.with(|ctx| -> Result<Value, String> {
                        let take = handles
                            .take
                            .clone()
                            .restore(&ctx)
                            .map_err(|e| format!("SRC_RUNTIME: failed to restore result handle: {e}"))?;
                        let encode_error = handles
                            .encode_error
                            .clone()
                            .restore(&ctx)
                            .map_err(|e| format!("SRC_RUNTIME: failed to restore error encoder: {e}"))?;
                        let object_proto = handles
                            .object_proto
                            .clone()
                            .restore(&ctx)
                            .map_err(|e| format!("SRC_RUNTIME: failed to restore object prototype: {e}"))?;
                        let stringify = handles
                            .stringify
                            .clone()
                            .restore(&ctx)
                            .map_err(|e| format!("SRC_RUNTIME: failed to restore JSON serializer: {e}"))?;

                        let outcome: Object<'_> = take
                            .call(())
                            .catch(&ctx)
                            .map_err(|e| map_runtime_err(e.to_string(), job.active_epoch))?;
                        let done: bool = outcome
                            .get("done")
                            .map_err(|e| format!("SRC_RUNTIME: failed to read source result: {e}"))?;
                        let eff_deadline = deadline
                            + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
                        if !done {
                            if is_call_interrupted(&job.cancel_flag, job.active_epoch, eff_deadline) {
                                return Err(cancelled_or_timeout_err(job.active_epoch));
                            }
                            return Err("SRC_RUNTIME: async method returned an unresolved Promise"
                                .to_string());
                        }
                        let err_val: rquickjs::Value<'_> = outcome
                            .get("error")
                            .map_err(|e| format!("SRC_RUNTIME: failed to read source error: {e}"))?;
                        if let Some(err_obj) = err_val.as_object() {
                            return Err(map_error_object(
                                err_obj,
                                &job.cancel_flag,
                                job.active_epoch,
                                eff_deadline,
                            ));
                        }
                        let value_js: rquickjs::Value<'_> = outcome
                            .get("value")
                            .map_err(|e| format!("SRC_RUNTIME: failed to read source result: {e}"))?;
                        decode_js_return_value(
                            &ctx,
                            value_js,
                            &object_proto,
                            &stringify,
                            &encode_error,
                            &job.cancel_flag,
                            job.active_epoch,
                            eff_deadline,
                        )
                    })
                }
            }
        };

        if is_source_switched(job.active_epoch) {
            result = Err("SRC_CANCELLED".to_string());
        }

        if result.is_ok() {
            let _ = self.ctx.with(|ctx| -> rquickjs::Result<()> {
                let clear_fetches = handles.clear_pending_fetches.clone().restore(&ctx)?;
                let _ = clear_fetches.call::<_, ()>(());
                let reset = handles.reset.clone().restore(&ctx)?;
                reset.call::<_, ()>(())
            });
            self.calls = self.calls.saturating_add(1);
        }

        let (used_html, had_aborted) = state_guard.take_cleanup_flags();
        let effective_deadline =
            deadline + Duration::from_millis(deadline_extra_ms.load(Ordering::Acquire));
        drop(state_guard);
        drop(_int_guard);
        (result, used_html, had_aborted, effective_deadline)
    }

    fn base_retain_eligible(&self, succeeded: bool, was_interrupted: bool) -> bool {
        succeeded
            && !was_interrupted
            && AUTH_SESSION_EPOCH.load(Ordering::Acquire) == self.key.session_epoch
            && !self.rt.is_job_pending()
            && self.calls < WARM_MAX_CALLS_PER_SLOT
            && self.store_weak.strong_count() > 0
    }
}

fn run_ephemeral_sandbox_job(job: SandboxJob) -> Result<Value, String> {
    if is_source_switched(job.active_epoch) {
        return Err("SRC_CANCELLED".to_string());
    }
    if job.cancel_flag.load(Ordering::Acquire) {
        return Err("SRC_TIMEOUT".to_string());
    }
    let deadline = Instant::now() + Duration::from_secs(job.timeout_secs);
    let mut rt = WarmRuntime::initialize(&job, deadline)?;
    let (res, _, _, _) = rt.execute_call(&job, deadline);
    drop(rt);
    res
}

fn execute_and_reply_on_warm_worker(
    worker_id: u64,
    tx_self: &std::sync::mpsc::SyncSender<WarmWorkerJob>,
    warm_slot: &mut Option<WarmRuntime>,
    job: Box<SandboxJob>,
    reply: tokio::sync::oneshot::Sender<Result<Value, String>>,
) {
    let push_idle = |retained: Option<RetainedWarmSlot>| {
        let mut pool = WARM_POOL.lock().unwrap_or_else(|e| e.into_inner());
        pool.idle.push(WarmWorkerHandle {
            id: worker_id,
            tx: tx_self.clone(),
            last_slot: retained,
            last_used: Instant::now(),
        });
    };

    if is_source_switched(job.active_epoch) || job.cancel_flag.load(Ordering::Acquire) {
        let err = cancelled_or_timeout_err(job.active_epoch);
        drop(job);
        let _ = reply.send(Err(err));
        if warm_slot.as_ref().is_some_and(|s| {
            s.store_weak.strong_count() == 0
                || AUTH_SESSION_EPOCH.load(Ordering::Acquire) != s.key.session_epoch
        }) {
            *warm_slot = None;
        }
        let retained = warm_slot
            .as_ref()
            .map(|s| (s.key.clone(), s.store_weak.clone()));
        push_idle(retained);
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(job.timeout_secs);

    let reused = warm_slot
        .as_ref()
        .is_some_and(|slot| slot.matches(&job.warm_key, &job.store));
    if !reused {
        // Drop any previous runtime BEFORE allocating the new one so peak memory stays bounded.
        *warm_slot = None;
        match WarmRuntime::initialize(&job, deadline) {
            Ok(fresh) => *warm_slot = Some(fresh),
            Err(err) => {
                drop(job);
                push_idle(None);
                let _ = reply.send(Err(err));
                return;
            }
        }
    }

    let (result, used_html, had_aborted, effective_deadline) = {
        let slot = warm_slot.as_mut().expect("warm slot initialized");
        slot.execute_call(&job, deadline)
    };
    let succeeded = result.is_ok();
    let was_interrupted =
        is_call_interrupted(&job.cancel_flag, job.active_epoch, effective_deadline);
    let base_ok = warm_slot
        .as_ref()
        .is_some_and(|slot| slot.base_retain_eligible(succeeded, was_interrupted));
    let used_before = warm_slot
        .as_ref()
        .map_or(0, |slot| slot.rt.memory_usage().malloc_size.max(0) as usize);
    let needs_gc = base_ok
        && (had_aborted
            || used_before >= WARM_GC_TRIGGER_BYTES
            || (used_html && used_before >= WARM_HTML_GC_TRIGGER_BYTES));
    let fast_retain = base_ok && !needs_gc && used_before <= WARM_MAX_RETAIN_MEMORY_BYTES;

    // Release `_permit` and job `Arc`s before replying/re-queuing.
    drop(job);

    if fast_retain {
        let retained = warm_slot
            .as_ref()
            .map(|slot| (slot.key.clone(), slot.store_weak.clone()));
        // Fast path (no GC / teardown): return to `idle` before replying so immediate sequential
        // calls hit this warm worker without spawning an extra worker.
        push_idle(retained);
        let _ = reply.send(result);
        return;
    }

    // Slow path (GC or runtime teardown): deliver the IPC reply FIRST so GC/teardown never
    // stalls the caller on the critical path, then finish cleanup before returning to `idle`.
    let _ = reply.send(result);
    let retain = if base_ok {
        warm_slot.as_ref().is_some_and(|slot| {
            if slot.store_weak.strong_count() == 0 {
                return false;
            }
            if needs_gc {
                slot.rt.run_gc();
            }
            let used_after = slot.rt.memory_usage().malloc_size.max(0) as usize;
            used_after <= WARM_MAX_RETAIN_MEMORY_BYTES
        })
    } else {
        false
    };
    let retained = if retain {
        warm_slot
            .as_ref()
            .map(|slot| (slot.key.clone(), slot.store_weak.clone()))
    } else {
        *warm_slot = None;
        None
    };
    push_idle(retained);
}

fn warm_worker_loop(
    worker_id: u64,
    tx_self: std::sync::mpsc::SyncSender<WarmWorkerJob>,
    rx: std::sync::mpsc::Receiver<WarmWorkerJob>,
) {
    let mut exit_guard = WorkerExitGuard {
        worker_id,
        disarmed: false,
    };
    let mut warm_slot: Option<WarmRuntime> = None;

    loop {
        let worker_job = match rx.recv_timeout(WARM_IDLE_TTL) {
            Ok(job) => job,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                let removed_self = {
                    let mut pool = WARM_POOL.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(pos) = pool.idle.iter().position(|w| w.id == worker_id) {
                        pool.idle.remove(pos);
                        pool.active_workers = pool.active_workers.saturating_sub(1);
                        true
                    } else {
                        false
                    }
                };
                if removed_self {
                    exit_guard.disarmed = true;
                    drop(warm_slot);
                    return;
                }
                // A dispatcher claimed us before we locked `WARM_POOL` and is sending a job.
                match rx.recv() {
                    Ok(job) => job,
                    Err(_) => {
                        drop(warm_slot);
                        return;
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                drop(warm_slot);
                return;
            }
        };

        let WarmWorkerJob { job, reply } = worker_job;
        execute_and_reply_on_warm_worker(worker_id, &tx_self, &mut warm_slot, job, reply);
    }
}

fn try_dispatch_warm(
    job: Box<SandboxJob>,
) -> Result<tokio::sync::oneshot::Receiver<Result<Value, String>>, Box<SandboxJob>> {
    enum DispatchPlan {
        Reuse(std::sync::mpsc::SyncSender<WarmWorkerJob>),
        Spawn(u64),
        Overflow,
    }

    let plan = {
        let mut pool = WARM_POOL.lock().unwrap_or_else(|e| e.into_inner());
        // 1. Prefer MRU idle worker already warm for this exact isolation key + live store.
        if let Some(pos) = pool
            .idle
            .iter()
            .enumerate()
            .filter(|(_, w)| {
                w.last_slot.as_ref().is_some_and(|(k, weak)| {
                    *k == job.warm_key
                        && weak
                            .upgrade()
                            .is_some_and(|existing| Arc::ptr_eq(&existing, &job.store))
                })
            })
            .max_by_key(|(_, w)| w.last_used)
            .map(|(idx, _)| idx)
        {
            DispatchPlan::Reuse(pool.idle.remove(pos).tx)
        // 2. Reuse an idle empty/stale-epoch/dead-store worker without spawning a new thread.
        } else if let Some(pos) = pool.idle.iter().position(|w| {
            w.last_slot.as_ref().is_none_or(|(k, weak)| {
                weak.strong_count() == 0 || k.session_epoch != job.warm_key.session_epoch
            })
        }) {
            DispatchPlan::Reuse(pool.idle.remove(pos).tx)
        // 3. Spawn a new worker while under the pool cap so distinct warm scopes stay resident.
        } else if pool.active_workers < WARM_POOL_MAX_WORKERS {
            pool.active_workers += 1;
            let id = pool.next_id;
            pool.next_id = pool.next_id.wrapping_add(1);
            DispatchPlan::Spawn(id)
        // 4. Evict the LRU idle worker when pool is full.
        } else if let Some(pos) = pool
            .idle
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| w.last_used)
            .map(|(idx, _)| idx)
        {
            DispatchPlan::Reuse(pool.idle.remove(pos).tx)
        // 5. All warm workers are busy: overflow to ephemeral `spawn_blocking`.
        } else {
            DispatchPlan::Overflow
        }
    };

    match plan {
        DispatchPlan::Overflow => Err(job),
        DispatchPlan::Reuse(tx) => {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            match tx.send(WarmWorkerJob {
                job,
                reply: reply_tx,
            }) {
                Ok(()) => Ok(reply_rx),
                Err(std::sync::mpsc::SendError(returned)) => Err(returned.job),
            }
        }
        DispatchPlan::Spawn(worker_id) => {
            let (tx, rx) = std::sync::mpsc::sync_channel::<WarmWorkerJob>(1);
            let tx_worker = tx.clone();
            let spawn_res = std::thread::Builder::new()
                .name(format!("hghubx-qjs-{worker_id}"))
                .stack_size(WARM_WORKER_STACK_BYTES)
                .spawn(move || warm_worker_loop(worker_id, tx_worker, rx));
            match spawn_res {
                Ok(_) => {
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    match tx.send(WarmWorkerJob {
                        job,
                        reply: reply_tx,
                    }) {
                        Ok(()) => Ok(reply_rx),
                        Err(std::sync::mpsc::SendError(returned)) => Err(returned.job),
                    }
                }
                Err(_) => {
                    let mut pool = WARM_POOL.lock().unwrap_or_else(|e| e.into_inner());
                    pool.active_workers = pool.active_workers.saturating_sub(1);
                    Err(job)
                }
            }
        }
    }
}

async fn acquire_quickjs_permit_once(
    wait: Duration,
    active_epoch: Option<u64>,
) -> Result<Result<tokio::sync::OwnedSemaphorePermit, ()>, String> {
    if let Some(expected_epoch) = active_epoch {
        tokio::select! {
            biased;
            _ = wait_active_source_switch(expected_epoch) => Err("SRC_CANCELLED".to_string()),
            res = tokio::time::timeout(wait, Arc::clone(&QUICKJS_SEM).acquire_owned()) => match res {
                Ok(Ok(permit)) => Ok(Ok(permit)),
                Ok(Err(_)) => Err("SRC_RUNTIME: sandbox semaphore closed".to_string()),
                Err(_) => Ok(Err(())),
            },
        }
    } else {
        match tokio::time::timeout(wait, Arc::clone(&QUICKJS_SEM).acquire_owned()).await {
            Ok(Ok(permit)) => Ok(Ok(permit)),
            Ok(Err(_)) => Err("SRC_RUNTIME: sandbox semaphore closed".to_string()),
            Err(_) => Ok(Err(())),
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn invoke_source_in_scope(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: &str,
    input: Value,
    fallback: Option<(&str, Value)>,
    line_context: Option<(Option<String>, Option<String>)>,
    timeout_secs: Option<u64>,
    cache_bytecode: bool,
    use_warm_pool: bool,
    active_epoch: Option<u64>,
    interactive: bool,
) -> Result<Value, String> {
    let trace = if active_epoch.is_some() {
        fetch_trace::Call::start(
            method,
            &input,
            pkg.manifest.network.is_browser_mode(),
            interactive,
        )
    } else {
        None
    };
    let started = trace.map(|_| Instant::now());
    let result = invoke_source_in_scope_inner(
        store,
        pkg,
        method,
        input,
        fallback,
        line_context,
        timeout_secs,
        cache_bytecode,
        use_warm_pool,
        active_epoch,
        interactive,
        trace,
    )
    .await;
    if let (Some(trace), Some(started)) = (trace, started) {
        trace.finish(started, &result);
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn invoke_source_in_scope_inner(
    store: Arc<SourceStore>,
    pkg: Arc<SourcePackage>,
    method: &str,
    input: Value,
    fallback: Option<(&str, Value)>,
    line_context: Option<(Option<String>, Option<String>)>,
    timeout_secs: Option<u64>,
    cache_bytecode: bool,
    use_warm_pool: bool,
    active_epoch: Option<u64>,
    interactive: bool,
    trace: Option<super::fetch_trace::Call>,
) -> Result<Value, String> {
    if is_source_switched(active_epoch) {
        return Err("SRC_CANCELLED".to_string());
    }
    let method_owned = method.to_string();
    let fallback_owned = fallback.map(|(fb_method, fb_input)| (fb_method.to_string(), fb_input));
    let handle = tokio::runtime::Handle::current();
    let timeout = timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS).clamp(1, 20);
    let has_line_context = line_context.is_some();
    let allow_interactive_browser =
        interactive && has_line_context && !matches!(method, "init" | "discoverMirrors" | "probeLine");
    let interactive_budget = allow_interactive_browser.then(|| Arc::new(AtomicBool::new(false)));
    let permit = match acquire_quickjs_permit_once(Duration::from_secs(timeout), active_epoch).await?
    {
        Ok(permit) => permit,
        Err(())
            if allow_interactive_browser
                && super::browser_fetch::is_interactive_round_active(&pkg.manifest.id) =>
        {
            match acquire_quickjs_permit_once(
                Duration::from_millis(super::browser_fetch::INTERACTIVE_VERIFY_MAX_WAIT_MS),
                active_epoch,
            )
            .await?
            {
                Ok(permit) => permit,
                Err(()) => return Err("SRC_TIMEOUT".to_string()),
            }
        }
        Err(()) => {
            if let Some((_, base_override)) = &line_context {
                let base = base_override.clone().unwrap_or_else(crate::net::base);
                if super::browser_fetch::is_interactive_round_active_for_origin(&pkg.manifest.id, &base) {
                    return Err(crate::i18n_err::key("error.sourceBrowserFetchNeedsVerification"));
                }
            }
            return Err("SRC_TIMEOUT".to_string());
        }
    };

    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let _cancel_guard = CancelOnDrop {
        flag: Arc::clone(&cancel_flag),
        notify: Arc::clone(&cancel_notify),
    };

    let mut allowed_origins = pkg.manifest.network.origins.clone();
    let mut navigation_origins = pkg.manifest.network.origins.clone();
    navigation_origins.extend(pkg.manifest.network.media_origins.clone());
    let publish_origins = pkg.manifest.network.publish_origins.clone();
    let mut cookie_origins = if has_line_context {
        pkg.manifest.network.origins.clone()
    } else {
        Vec::new()
    };
    allowed_origins.extend(pkg.manifest.network.publish_origins.clone());
    let (auth_token, active_line) = match line_context {
        Some((auth_token, base_override)) => {
            let mirrors = crate::lines::trusted_mirrors_snapshot();
            allowed_origins.extend(mirrors.iter().cloned());
            navigation_origins.extend(mirrors.iter().cloned());
            cookie_origins.extend(mirrors);
            let active_line = base_override.unwrap_or_else(crate::net::base);
            if pkg.manifest.capabilities.lines && !active_line.is_empty() {
                if !allowed_origins
                    .iter()
                    .any(|o| o.eq_ignore_ascii_case(&active_line))
                {
                    allowed_origins.push(active_line.clone());
                }
                if !navigation_origins
                    .iter()
                    .any(|o| o.eq_ignore_ascii_case(&active_line))
                {
                    navigation_origins.push(active_line.clone());
                }
                if !cookie_origins
                    .iter()
                    .any(|o| o.eq_ignore_ascii_case(&active_line))
                {
                    cookie_origins.push(active_line.clone());
                }
            }
            (auth_token.filter(|t| !t.is_empty()), active_line)
        }
        None => (None, String::new()),
    };
    let base_url = if !active_line.is_empty()
        && url::Url::parse(&active_line)
            .ok()
            .is_some_and(|u| origin_allowed(&u, &allowed_origins))
    {
        active_line
    } else {
        pkg.manifest
            .network
            .origins
            .iter()
            .find(|o| !super::manifest::is_wildcard_origin(o))
            .cloned()
            .unwrap_or_default()
    };

    let method_bumps_epoch = bumps_auth_session_epoch(method)
        || fallback_owned
            .as_ref()
            .is_some_and(|(fb, _)| bumps_auth_session_epoch(fb));
    let effective_warm_pool = use_warm_pool
        && !is_non_pooled_method(method)
        && !fallback_owned
            .as_ref()
            .is_some_and(|(fb, _)| is_non_pooled_method(fb));
    if method_bumps_epoch {
        AUTH_SESSION_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
    let _auth_epoch_guard = AuthEpochBumpOnDrop {
        active: method_bumps_epoch,
    };

    let warm_key = WarmSlotKey {
        source_id: pkg.manifest.id.clone(),
        version: pkg.manifest.version.clone(),
        code_sha256: pkg.code_sha256().to_string(),
        manifest_digest: pkg.manifest_info_digest(),
        base_url: base_url.clone(),
        strict_security: crate::network_policy::strict_security(),
        has_line_context,
        auth_token_digest: auth_token.as_deref().map(sha256_str),
        session_epoch: AUTH_SESSION_EPOCH.load(Ordering::Acquire),
        store_ptr: Arc::as_ptr(&store) as usize,
    };

    let job = Box::new(SandboxJob {
        trace,
        store,
        pkg,
        method: method_owned,
        input,
        fallback: fallback_owned,
        auth_token,
        base_url,
        allowed_origins,
        navigation_origins,
        publish_origins,
        cookie_origins,
        allow_interactive_browser,
        interactive_budget,
        handle,
        timeout_secs: timeout,
        cancel_flag,
        cancel_notify,
        active_epoch,
        cache_bytecode,
        warm_key,
        _permit: permit,
    });

    if effective_warm_pool {
        match try_dispatch_warm(job) {
            Ok(reply_rx) => {
                return reply_rx
                    .await
                    .map_err(|_| "SRC_RUNTIME: sandbox thread failed".to_string())?;
            }
            Err(overflow_job) => {
                return tokio::task::spawn_blocking(move || run_ephemeral_sandbox_job(*overflow_job))
                    .await
                    .map_err(|e| format!("SRC_RUNTIME: sandbox thread failed: {e}"))?;
            }
        }
    }

    tokio::task::spawn_blocking(move || run_ephemeral_sandbox_job(*job))
        .await
        .map_err(|e| format!("SRC_RUNTIME: sandbox thread failed: {e}"))?
}

#[cfg(test)]
mod fetch_base64_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn host_fetch_base64_encodes_raw_binary_bytes() {
        let png_bytes: Vec<u8> = vec![0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0xff, 0x00, 0xfe];
        let server_bytes = png_bytes.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_bytes.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(&server_bytes).await.unwrap();
        });

        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(crate::net_pool::rustls_client_config().unwrap())
            .no_proxy()
            .build()
            .unwrap();
        let resp = client.get(format!("http://{addr}/captcha.png")).send().await.unwrap();
        let out = decode_host_http_response(
            resp,
            format!("http://{addr}/captcha.png"),
            MAX_RESPONSE_BYTES,
            true,
            BTreeMap::new(),
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert!(out.ok);
        assert_eq!(out.status, 200);
        assert_eq!(out.text, "");
        assert!(out.cookies.is_empty());
        assert_eq!(out.cookie_header, "");
        let b64 = out.body_base64.expect("base64 mode should populate body_base64");
        assert_eq!(B64_STD.decode(b64.as_bytes()).unwrap(), png_bytes);
        assert_eq!(parse_fetch_response_type(None).unwrap(), false);
        assert_eq!(parse_fetch_response_type(Some(&json!("text"))).unwrap(), false);
        assert_eq!(parse_fetch_response_type(Some(&json!("base64"))).unwrap(), true);
        assert!(parse_fetch_response_type(Some(&json!("arraybuffer"))).is_err());
    }

    #[tokio::test]
    async fn host_fetch_cookies_redirects_and_app_error_contract() {
        // 1. Request cookie parsing: merge headers.Cookie + req.cookies, null/empty delete, injection guards.
        let mut hdrs = HashMap::new();
        hdrs.insert("Cookie".into(), "old=1; sid=aaa=bbb".into());
        let merged = parse_request_cookies(
            &hdrs,
            Some(&json!({ "old": null, "sid": "next", "lang": "zh-CN" })),
        )
        .unwrap();
        assert_eq!(merged.get("old"), None);
        assert_eq!(merged.get("sid").map(String::as_str), Some("next"));
        assert_eq!(merged.get("lang").map(String::as_str), Some("zh-CN"));
        assert_eq!(format_cookie_header(&merged).as_deref(), Some("lang=zh-CN; sid=next"));

        assert!(parse_request_cookies(&HashMap::new(), Some(&json!({ "bad;name": "1" }))).is_err());
        assert!(parse_request_cookies(&HashMap::new(), Some(&json!({ "sid": "a\r\nb" }))).is_err());
        assert!(parse_request_cookies(&HashMap::new(), Some(&json!({ "sid": "a;b" }))).is_err());
        assert!(parse_fetch_redirect_mode(None).unwrap());
        assert!(parse_fetch_redirect_mode(Some(&json!("follow"))).unwrap());
        assert!(!parse_fetch_redirect_mode(Some(&json!("manual"))).unwrap());
        assert!(parse_fetch_redirect_mode(Some(&json!("error"))).is_err());

        // 2. Response Set-Cookie extraction (multiple headers, '=' in value, Max-Age=0 clear, headers stripped).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let raw = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: application/json\r\n",
                "Set-Cookie: session_id=abc==123; Path=/; HttpOnly; Secure; SameSite=Lax\r\n",
                "Set-Cookie: stale=old; Path=/; Max-Age=0\r\n",
                "Set-Cookie: csrf=tok1; Path=/\r\n",
                "Content-Length: 11\r\n",
                "Connection: close\r\n\r\n",
                "{\"ok\":true}"
            );
            sock.write_all(raw.as_bytes()).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(crate::net_pool::rustls_client_config().unwrap())
            .no_proxy()
            .build()
            .unwrap();
        let resp = client.get(format!("http://{addr}/login")).send().await.unwrap();
        let mut collected = BTreeMap::new();
        let mut active = BTreeMap::from([("stale".into(), "old".into())]);
        extract_set_cookies(resp.headers(), &mut collected, &mut active);
        let out = decode_host_http_response(
            resp,
            format!("http://{addr}/login"),
            MAX_RESPONSE_BYTES,
            false,
            collected,
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert!(!out.headers.contains_key("set-cookie"));
        assert_eq!(out.cookies.get("session_id").map(String::as_str), Some("abc==123"));
        assert_eq!(out.cookies.get("csrf").map(String::as_str), Some("tok1"));
        assert_eq!(out.cookies.get("stale").map(String::as_str), Some(""));
        assert_eq!(active.get("stale"), None);
        assert_eq!(out.cookie_header, "csrf=tok1; session_id=abc==123");

        // 3. Redirect hop security: same-origin POST->302->GET keeps cookies; cross-origin strips Cookie + Authorization.
        let origin_a = "https://a.example";
        let same_next = url::Url::parse("https://a.example/me").unwrap();
        let cross_next = url::Url::parse("https://b.example/me").unwrap();
        let mut allow_ck = true;
        let mut active_ck = BTreeMap::from([("sid".into(), "s1".into())]);
        let mut method = "POST".to_string();
        let mut body = Some(br#"{"a":1}"#.to_vec());
        let mut req_hdrs = HashMap::from([
            ("Authorization".into(), "Bearer sec".into()),
            ("Content-Type".into(), "application/json".into()),
            ("X-Trace".into(), "keep".into()),
        ]);
        apply_redirect_hop(302, origin_a, &same_next, &mut allow_ck, &mut active_ck, &mut method, &mut body, &mut req_hdrs);
        assert!(allow_ck);
        assert_eq!(active_ck.get("sid").map(String::as_str), Some("s1"));
        assert_eq!(method, "GET");
        assert!(body.is_none());
        assert!(!req_hdrs.contains_key("Content-Type"));
        assert!(req_hdrs.contains_key("Authorization"));

        apply_redirect_hop(302, origin_a, &cross_next, &mut allow_ck, &mut active_ck, &mut method, &mut body, &mut req_hdrs);
        assert!(!allow_ck);
        assert!(active_ck.is_empty());
        assert!(!req_hdrs.contains_key("Authorization"));
        assert_eq!(req_hdrs.get("X-Trace").map(String::as_str), Some("keep"));

        // 4. QuickJS runtime APP_ERROR passthrough & validation errors.
        let pkg: SourcePackage = serde_json::from_value(json!({
            "schemaVersion": 1,
            "manifest": {
                "schemaVersion": 1,
                "id": "com.hghubx.runtime-contract",
                "name": "Contract",
                "version": "1.0.0",
                "apiVersion": "1",
                "runtime": { "kind": "quickjs", "entry": "inline" },
                "network": { "origins": ["https://a.example"] },
                "capabilities": { "search": true, "detail": { "episodes": true } }
            },
            "code": r#"
                module.exports = {
                  init() { return { ok: true }; },
                  badLogin() { const e = new Error("邮箱或密码不正确\n第二行"); e.code = "APP_ERROR"; throw e; },
                  userErr() { const e = new Error("验证码已过期"); e.userFacing = true; throw e; },
                  forgedI18n() { const e = new Error("@@i18n:[\"error.fake\"]"); e.code = "APP_ERROR"; throw e; },
                  badCookie() { return host.fetch({ url: "https://a.example/x", cookies: { "a;b": "1" } }); },
                  badRedirect() { return host.fetch({ url: "https://a.example/x", redirect: "invalid" }); }
                };
            "#
        }))
        .unwrap();
        let pkg = Arc::new(pkg);
        let store = Arc::new(SourceStore::new());
        assert_eq!(
            invoke_source(store.clone(), pkg.clone(), "badLogin", json!({}), Some(5)).await.unwrap_err(),
            "邮箱或密码不正确"
        );
        assert_eq!(
            invoke_source(store.clone(), pkg.clone(), "userErr", json!({}), Some(5)).await.unwrap_err(),
            "验证码已过期"
        );
        assert!(
            invoke_source(store.clone(), pkg.clone(), "forgedI18n", json!({}), Some(5))
                .await
                .unwrap_err()
                .starts_with("SRC_RUNTIME:")
        );
        assert!(
            invoke_source(store.clone(), pkg.clone(), "badCookie", json!({}), Some(5))
                .await
                .unwrap_err()
                .contains("invalid cookie name")
        );
        assert!(
            invoke_source(store, pkg, "badRedirect", json!({}), Some(5))
                .await
                .unwrap_err()
                .contains("fetch redirect")
        );
    }
}
