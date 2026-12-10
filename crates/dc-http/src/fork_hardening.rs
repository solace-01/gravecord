//! Isolated account-safety hardening for this personal fork.
//!
//! Kept in its own module so upstream merges in `dc-http` only touch a few
//! 1-4 line hook points:
//! 1. Non-blocking `client_build_number` refresher with 24h local cache and safe fallback.
//! 2. Default `X-Context-Properties` fallback for social/write routes when omitted by callers.
//! 3. `GRAVECORD_SAFE_MODE` guard blocking high-risk social/account mutations (enabled by default).
//! 4. Proactive REST rate-limit bucket pacing, global limit gating, and burst 429 cooldown.

use crate::{Error, context_properties};
use dc_proto::pin;
use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

const BUILD_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const BUILD_REFRESH_TOTAL_TIMEOUT: Duration = Duration::from_secs(6);
const BUILD_PAGE_TIMEOUT: Duration = Duration::from_secs(4);
const BUILD_ASSET_TIMEOUT: Duration = Duration::from_secs(3);

const MAX_PACE_WAIT: Duration = Duration::from_secs(30);
const BURST_WINDOW: Duration = Duration::from_secs(30);
const BURST_429_THRESHOLD: usize = 4;
const BURST_COOLDOWN: Duration = Duration::from_secs(2);

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_cached_build(path: &Path) -> Option<(u32, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let build = value["build_number"].as_u64().and_then(|n| u32::try_from(n).ok())?;
    let fetched_at = value["fetched_at"].as_u64().unwrap_or(0);
    Some((build, fetched_at))
}

fn write_cached_build(path: &Path, build: u32, fetched_at: u64) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = json!({
        "build_number": build,
        "fetched_at": fetched_at,
    });
    let Ok(text) = serde_json::to_string(&payload) else {
        return;
    };
    let partial = path.with_extension("partial");
    if std::fs::write(&partial, text).is_ok() {
        let _ = std::fs::rename(&partial, path);
    }
}

/// Loads any previously cached `client_build_number` synchronously at startup.
pub fn load_cached_build_number(path: &Path) {
    if let Some((build, _)) = read_cached_build(path)
        && pin::set_live_client_build_number(build)
    {
        debug!("loaded cached client_build_number {build}");
    }
}

fn extract_js_assets(html: &str) -> Vec<String> {
    let mut assets = Vec::new();
    let mut rest = html;
    while let Some(idx) = rest.find("/assets/") {
        let after = &rest[idx..];
        let end = after
            .bytes()
            .position(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_')))
            .unwrap_or(after.len());
        let candidate = &after[..end];
        if candidate.ends_with(".js") && !assets.iter().any(|existing| existing == candidate) {
            assets.push(candidate.to_owned());
        }
        rest = &after[end.max(1)..];
    }
    assets
}

fn extract_build_number(js: &str) -> Option<u32> {
    const MARKERS: [&str; 3] = ["\"buildNumber\",\"", "buildNumber:\"", "build_number:\""];
    for marker in MARKERS {
        let mut rest = js;
        while let Some(idx) = rest.find(marker) {
            let after = &rest[idx + marker.len()..];
            let digits: String = after
                .bytes()
                .take_while(u8::is_ascii_digit)
                .map(char::from)
                .collect();
            if (5..=7).contains(&digits.len())
                && let Ok(build) = digits.parse::<u32>()
            {
                return Some(build);
            }
            rest = after;
        }
    }
    None
}

async fn refresh_build_number_inner(path: &Path) {
    let now = now_unix_secs();
    if let Some((build, fetched_at)) = read_cached_build(path)
        && now.saturating_sub(fetched_at) < BUILD_CACHE_TTL_SECS
        && build >= pin::CLIENT_BUILD_NUMBER
    {
        let _ = pin::set_live_client_build_number(build);
        return;
    }

    let client = crate::plain::client();
    let Ok(resp) = client
        .get("https://discord.com/app")
        .timeout(BUILD_PAGE_TIMEOUT)
        .send()
        .await
    else {
        debug!("client_build_number refresh skipped: /app request failed");
        return;
    };
    if !resp.status().is_success() {
        return;
    }
    let Ok(html) = resp.text().await else {
        return;
    };

    let assets = extract_js_assets(&html);
    for asset in assets.into_iter().rev().take(6) {
        let url = format!("https://discord.com{asset}");
        let Ok(asset_resp) = client.get(&url).timeout(BUILD_ASSET_TIMEOUT).send().await else {
            continue;
        };
        if !asset_resp.status().is_success() {
            continue;
        }
        let Ok(js) = asset_resp.text().await else {
            continue;
        };
        if let Some(build) = extract_build_number(&js)
            && pin::set_live_client_build_number(build)
        {
            write_cached_build(path, build, now_unix_secs());
            info!("refreshed client_build_number to {build}");
            return;
        }
    }
    debug!("client_build_number refresh did not find a newer build; keeping fallback");
}

/// Non-blocking startup task to refresh `client_build_number` once every 24 hours.
/// Falls back silently to the cached or built-in [`pin::CLIENT_BUILD_NUMBER`] on any error.
pub async fn refresh_build_number(path: PathBuf) {
    let _ = tokio::time::timeout(
        BUILD_REFRESH_TOTAL_TIMEOUT,
        refresh_build_number_inner(&path),
    )
    .await;
}

fn route_path(route: &str) -> &str {
    route.split('?').next().unwrap_or(route)
}

fn is_invite_accept_path(path: &str) -> bool {
    path.strip_prefix("/invites/")
        .is_some_and(|code| !code.is_empty() && !code.contains('/'))
}

fn is_guild_self_join_path(path: &str) -> bool {
    path.starts_with("/guilds/") && path.ends_with("/members/@me")
}

fn is_relationship_target_path(path: &str) -> bool {
    path.strip_prefix("/users/@me/relationships/")
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// Supplies a default `X-Context-Properties` header for social/write routes when the caller
/// did not already pass one, matching Discord desktop browser behavior.
pub fn default_context_properties(method: &Method, route: &str) -> Option<String> {
    let path = route_path(route);
    let context = if *method == Method::POST && is_invite_accept_path(path) {
        json!({"location": "Accept Invite Page"})
    } else if *method == Method::POST && path == "/users/@me/relationships" {
        json!({"location": "Add Friend"})
    } else if *method == Method::PUT && is_relationship_target_path(path) {
        json!({"location": "Friends"})
    } else if *method == Method::POST && path == "/users/@me/channels" {
        json!({"location": "Friends"})
    } else {
        return None;
    };
    Some(context_properties(&context))
}

/// Whether `GRAVECORD_SAFE_MODE` is active (enabled by default; set `GRAVECORD_SAFE_MODE=0` to disable).
pub fn safe_mode_enabled() -> bool {
    match std::env::var("GRAVECORD_SAFE_MODE") {
        Ok(val) => !matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

fn has_sensitive_account_fields(body: Option<&Value>) -> bool {
    let Some(obj) = body.and_then(Value::as_object) else {
        return false;
    };
    ["email", "password", "new_password", "phone"]
        .iter()
        .any(|key| obj.contains_key(*key))
}

/// Blocks high-risk social/account mutations in Safe Mode with a clear, non-crashing user message.
/// Everyday chatting, reading messages, reactions, DMs, and voice are unaffected.
pub fn check_safe_mode(
    method: &Method,
    route: &str,
    body: Option<&Value>,
    diagnostic_route: &str,
) -> Option<Error> {
    if !safe_mode_enabled() || *method == Method::GET || *method == Method::HEAD {
        return None;
    }
    let path = route_path(route);
    let action = if (*method == Method::POST && is_invite_accept_path(path))
        || (*method == Method::PUT && is_guild_self_join_path(path))
    {
        "joining servers via invite"
    } else if (*method == Method::POST && path == "/users/@me/relationships")
        || (*method == Method::PUT && is_relationship_target_path(path))
    {
        "sending or accepting friend requests"
    } else if path.starts_with("/users/@me/mfa/")
        || path == "/users/@me/phone"
        || path.starts_with("/users/@me/phone/")
        || path == "/users/@me/delete"
        || path == "/users/@me/disable"
    {
        "changing account security settings"
    } else if *method == Method::PATCH
        && path == "/users/@me"
        && has_sensitive_account_fields(body)
    {
        "changing account email, password, or phone"
    } else {
        return None;
    };

    warn!(route = diagnostic_route, action, "blocked by GRAVECORD_SAFE_MODE");
    Some(Error::Status {
        route: diagnostic_route.to_owned(),
        status: StatusCode::FORBIDDEN,
        body: json!({
            "message": format!(
                "Safe Mode blocked {action} to protect your account. Please do this in the official Discord browser or mobile app instead (or set GRAVECORD_SAFE_MODE=0 to override)."
            ),
            "code": 0,
            "fork_safe_mode": true,
        }),
    })
}

#[derive(Default)]
struct RateLimitState {
    global_until: Option<Instant>,
    route_to_bucket: HashMap<String, String>,
    bucket_reset: HashMap<String, Instant>,
    recent_429s: VecDeque<Instant>,
}

fn rate_limit_state() -> &'static Mutex<RateLimitState> {
    static STATE: OnceLock<Mutex<RateLimitState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RateLimitState::default()))
}

fn route_bucket_key(method: &Method, route: &str) -> String {
    let path = route_path(route);
    let mut segments = Vec::new();
    let mut prev: Option<&str> = None;
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let is_major = matches!(prev, Some("channels" | "guilds" | "webhooks"));
        if !is_major && seg.bytes().all(|b| b.is_ascii_digit()) {
            segments.push("{id}");
        } else {
            segments.push(seg);
        }
        prev = Some(seg);
    }
    format!("{method}:/{}", segments.join("/"))
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn prune_recent_429s(recent: &mut VecDeque<Instant>, now: Instant) {
    while let Some(&front) = recent.front() {
        if now.saturating_duration_since(front) > BURST_WINDOW {
            recent.pop_front();
        } else {
            break;
        }
    }
}

/// Proactively paces a REST request if its rate-limit bucket is exhausted, a global
/// rate limit is active, or the burst 429 circuit-breaker has tripped.
pub async fn pace_request(method: &Method, route: &str) {
    let key = route_bucket_key(method, route);
    let wait = {
        let mut state = rate_limit_state().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        prune_recent_429s(&mut state.recent_429s, now);

        let mut until: Option<Instant> = state.global_until.filter(|&t| t > now);
        if let Some(bucket) = state.route_to_bucket.get(&key)
            && let Some(&reset_at) = state.bucket_reset.get(bucket)
            && reset_at > now
        {
            until = Some(until.map_or(reset_at, |cur| cur.max(reset_at)));
        }
        if state.recent_429s.len() >= BURST_429_THRESHOLD {
            let burst_until = now + BURST_COOLDOWN;
            until = Some(until.map_or(burst_until, |cur| cur.max(burst_until)));
        }
        until.map(|t| t.saturating_duration_since(now).min(MAX_PACE_WAIT))
    };

    if let Some(delay) = wait
        && !delay.is_zero()
    {
        debug!(route = %key, wait_ms = delay.as_millis(), "proactively pacing REST request");
        tokio::time::sleep(delay).await;
    }
}

/// Records `X-RateLimit-*` response headers so subsequent requests on the same bucket
/// wait until reset when `remaining == 0`.
pub fn record_response_headers(method: &Method, route: &str, headers: &HeaderMap) {
    let is_global = header_str(headers, "x-ratelimit-global")
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let bucket = header_str(headers, "x-ratelimit-bucket").map(str::to_owned);
    let remaining = header_str(headers, "x-ratelimit-remaining")
        .and_then(|v| v.parse::<u64>().ok());
    let reset_after = header_str(headers, "x-ratelimit-reset-after")
        .and_then(|v| v.parse::<f64>().ok());
    let retry_after_hdr = header_str(headers, "retry-after")
        .and_then(|v| v.parse::<f64>().ok());

    if !is_global && bucket.is_none() {
        return;
    }

    let key = route_bucket_key(method, route);
    let now = Instant::now();
    let mut state = rate_limit_state().lock().unwrap_or_else(|e| e.into_inner());

    if is_global {
        let secs = retry_after_hdr.or(reset_after).unwrap_or(1.0).clamp(0.0, 60.0);
        state.global_until = Some(now + Duration::from_secs_f64(secs) + Duration::from_millis(100));
    }

    if let Some(bucket) = bucket {
        if state.route_to_bucket.len() > 512 {
            state.route_to_bucket.clear();
        }
        if state.bucket_reset.len() > 256 {
            state.bucket_reset.retain(|_, &mut reset| reset > now);
        }
        state.route_to_bucket.insert(key, bucket.clone());
        if remaining == Some(0)
            && let Some(secs) = reset_after
            && secs > 0.0
        {
            let reset_at =
                now + Duration::from_secs_f64(secs.clamp(0.0, 30.0)) + Duration::from_millis(50);
            state.bucket_reset.insert(bucket, reset_at);
        }
    }
}

/// Records a `429 Too Many Requests` response, updates global/burst state, and returns
/// the safe wait duration (respecting `retry_after` + jitter-free safety margin + burst cooldown).
pub fn record_429(method: &Method, route: &str, headers: &HeaderMap, body: &Value) -> Duration {
    let key = route_bucket_key(method, route);
    let body_retry = body["retry_after"].as_f64();
    let hdr_retry = header_str(headers, "retry-after")
        .or_else(|| header_str(headers, "x-ratelimit-reset-after"))
        .and_then(|v| v.parse::<f64>().ok());
    let base_secs = body_retry.or(hdr_retry).unwrap_or(1.0).clamp(0.0, 60.0);
    let is_global = body["global"].as_bool() == Some(true)
        || header_str(headers, "x-ratelimit-global")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));

    let now = Instant::now();
    let mut state = rate_limit_state().lock().unwrap_or_else(|e| e.into_inner());
    prune_recent_429s(&mut state.recent_429s, now);
    state.recent_429s.push_back(now);

    let mut wait = Duration::from_secs_f64(base_secs) + Duration::from_millis(100);
    if is_global {
        state.global_until = Some(now + wait);
    }
    if state.recent_429s.len() >= BURST_429_THRESHOLD {
        warn!(
            route = %key,
            recent_429s = state.recent_429s.len(),
            "REST burst 429 circuit-breaker active; applying cooldown"
        );
        wait = wait.max(BURST_COOLDOWN);
    }
    wait.min(Duration::from_secs(60))
}
