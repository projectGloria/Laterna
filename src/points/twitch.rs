//! Twitch watch-minute heartbeat (spade) & Channel Points bonus chest auto-claimer.

use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing::{debug, info, warn};

use super::{PointsEvent, WatchHealth, WatchStopReason};
use crate::auth::{Platform, global};
use crate::core::mailbox::Outbox;
use crate::stream::{Site, http};

const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const GQL_URL: &str = "https://gql.twitch.tv/gql";
const CHANNEL_POINTS_CONTEXT_HASH: &str =
    "1530a003a7d374b0380b79db0be0534f30ff46e61cffa2bc0e2468a909fbc024";
const CLAIM_COMMUNITY_POINTS_HASH: &str =
    "46aaeebe02c99afdf4fc97c7c0cba964124bf6b0af229395f1f6d1feed05b3d0";
const DEFAULT_SPADE_URL: &str = "https://spade.twitch.tv/track";

const POLL_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
pub struct ChannelContext {
    pub channel_id: String,
    pub broadcast_id: Option<String>,
    pub user_id: Option<String>,
    pub balance: Option<u32>,
    pub available_claim_id: Option<String>,
}

pub fn is_channel_live(channel: &str) -> Result<bool, String> {
    let channel_login = channel.to_ascii_lowercase();
    let Some(auth_token) = global().cookie_value(Platform::Twitch, "auth-token") else {
        return Err("Twitch not signed in".to_owned());
    };
    let ctx = fetch_channel_points_context(&channel_login, &auth_token)?;
    Ok(ctx.broadcast_id.is_some())
}

pub async fn run_watch(
    channel: String,
    outbox: Rc<Outbox<PointsEvent>>,
    stop_when_offline: bool,
) -> WatchStopReason {
    let channel_login = channel.to_ascii_lowercase();
    if global().cookie_value(Platform::Twitch, "auth-token").is_none() {
        debug!(channel = %channel_login, "Twitch not signed in, skipping points watcher");
        return WatchStopReason::AuthError;
    };

    info!(channel = %channel_login, "started Twitch channel points watcher");
    outbox.send(PointsEvent::Health {
        site: Site::Twitch,
        channel: channel_login.clone(),
        health: WatchHealth::Connecting,
        detail: None,
    });

    let ch_for_spade = channel_login.clone();
    let spade_url = tokio::task::spawn_blocking(move || resolve_spade_url(&ch_for_spade))
        .await
        .ok()
        .unwrap_or_else(|| DEFAULT_SPADE_URL.to_owned());
    debug!(channel = %channel_login, %spade_url, "resolved Twitch spade URL");

    let mut last_balance: Option<u32> = None;
    let mut last_reported_balance: Option<u32> = None;
    let mut last_heartbeat: Option<Instant> = None;
    let mut active_sent = false;
    let mut first_heartbeat_logged = false;
    let mut offline_polls: u8 = 0;
    let mut last_claimed_id: Option<String> = None;
    let mut error_backoff_secs: u64 = 15;
    let mut reconnecting_sent = false;

    loop {
        let Some(auth_token) = global().cookie_value(Platform::Twitch, "auth-token") else {
            outbox.send(PointsEvent::Health {
                site: Site::Twitch,
                channel: channel_login.clone(),
                health: WatchHealth::AuthError,
                detail: Some("Twitch signed out".to_owned()),
            });
            return WatchStopReason::AuthError;
        };
        let ch = channel_login.clone();
        let tok = auth_token.clone();
        let ctx_res = tokio::task::spawn_blocking(move || fetch_channel_points_context(&ch, &tok))
            .await
            .unwrap_or_else(|err| Err(format!("task failed: {err}")));

        match ctx_res {
            Ok(ctx) => {
                // Twitch GQL often returns HTTP 200 with `currentUser: null` when the OAuth
                // token has expired or been revoked.
                if ctx.user_id.is_none() {
                    warn!(channel = %channel_login, "Twitch OAuth token rejected (currentUser is null)");
                    outbox.send(PointsEvent::Health {
                        site: Site::Twitch,
                        channel: channel_login.clone(),
                        health: WatchHealth::AuthError,
                        detail: Some("Twitch session expired — sign in again".to_owned()),
                    });
                    return WatchStopReason::AuthError;
                }
                error_backoff_secs = 15;
                reconnecting_sent = false;
                if !active_sent {
                    active_sent = true;
                    outbox.send(PointsEvent::Health {
                        site: Site::Twitch,
                        channel: channel_login.clone(),
                        health: WatchHealth::Active,
                        detail: None,
                    });
                }
                if let Some(b) = ctx.balance {
                    if last_balance.is_none() {
                        last_balance = Some(b);
                    }
                    if last_reported_balance != Some(b) {
                        last_reported_balance = Some(b);
                        outbox.send(PointsEvent::Balance {
                            site: Site::Twitch,
                            channel: channel_login.clone(),
                            balance: b,
                        });
                    }
                }
                if let Some(claim_id) = ctx.available_claim_id.clone()
                    && last_claimed_id.as_deref() != Some(claim_id.as_str())
                {
                    let ch = channel_login.clone();
                    let cid = ctx.channel_id.clone();
                    let tok = auth_token.clone();
                    let claim_id_for_call = claim_id.clone();
                    let claim_res = tokio::task::spawn_blocking(move || {
                        claim_community_points(&cid, &claim_id_for_call, &tok)
                    })
                    .await
                    .unwrap_or_else(|err| Err(format!("claim task failed: {err}")));

                    match claim_res {
                        Ok(new_balance) => {
                            last_claimed_id = Some(claim_id);
                            let amount = match last_balance {
                                Some(prev) if new_balance > prev => Some(new_balance - prev),
                                _ => None,
                            };
                            last_balance = Some(new_balance);
                            last_reported_balance = Some(new_balance);
                            info!(
                                channel = %ch,
                                ?amount,
                                new_balance,
                                "claimed Twitch channel points bonus"
                            );
                            outbox.send(PointsEvent::Claimed {
                                site: Site::Twitch,
                                channel: ch,
                                amount,
                                total_balance: Some(new_balance),
                            });
                        }
                        Err(err) => {
                            warn!(channel = %channel_login, %err, "Twitch claim failed");
                            if err.contains("ALREADY_CLAIMED") || err.contains("NOT_FOUND") {
                                last_claimed_id = Some(claim_id);
                            }
                        }
                    }
                } else if let Some(b) = ctx.balance {
                    last_balance = Some(b);
                }

                let should_beat = last_heartbeat
                    .map(|t| t.elapsed() >= HEARTBEAT_INTERVAL)
                    .unwrap_or(true);
                if should_beat {
                    if let (Some(broadcast_id), Some(user_id)) =
                        (ctx.broadcast_id.clone(), ctx.user_id.clone())
                    {
                        let spade = spade_url.clone();
                        let ch = channel_login.clone();
                        let cid = ctx.channel_id.clone();
                        let hb_res = tokio::task::spawn_blocking(move || {
                            send_minute_watched(&spade, &broadcast_id, &cid, &ch, &user_id)
                        })
                        .await;
                        match hb_res {
                            Ok(Ok(())) => {
                                last_heartbeat = Some(Instant::now());
                                if !first_heartbeat_logged {
                                    first_heartbeat_logged = true;
                                    info!(channel = %channel_login, "Twitch minute-watched heartbeat active");
                                } else {
                                    debug!(channel = %channel_login, "sent Twitch minute-watched heartbeat");
                                }
                            }
                            Ok(Err(err)) => {
                                warn!(channel = %channel_login, %err, "Twitch heartbeat failed");
                            }
                            Err(err) => {
                                debug!(channel = %channel_login, %err, "Twitch heartbeat task failed");
                            }
                        }
                    } else {
                        warn!(
                            channel = %channel_login,
                            has_broadcast = ctx.broadcast_id.is_some(),
                            has_user = ctx.user_id.is_some(),
                            "Twitch heartbeat skipped: missing broadcast_id or user_id"
                        );
                    }
                }
                if stop_when_offline {
                    if ctx.broadcast_id.is_none() {
                        offline_polls = offline_polls.saturating_add(1);
                        if offline_polls >= 2 {
                            info!(channel = %channel_login, "Twitch stream went offline, switching to fallback");
                            return WatchStopReason::Offline;
                        }
                    } else {
                        offline_polls = 0;
                    }
                }
            }
            Err(err) => {
                debug!(channel = %channel_login, %err, "Twitch ChannelPointsContext failed");
                if err.contains("HTTP 401") {
                    outbox.send(PointsEvent::Health {
                        site: Site::Twitch,
                        channel: channel_login.clone(),
                        health: WatchHealth::AuthError,
                        detail: Some(err),
                    });
                    return WatchStopReason::AuthError;
                }
                active_sent = false;
                if !reconnecting_sent {
                    reconnecting_sent = true;
                    outbox.send(PointsEvent::Health {
                        site: Site::Twitch,
                        channel: channel_login.clone(),
                        health: WatchHealth::Reconnecting,
                        detail: Some(err),
                    });
                }
                let jitter = {
                    use rand::Rng;
                    rand::rng().random_range(0..=5)
                };
                tokio::time::sleep(Duration::from_secs(error_backoff_secs + jitter)).await;
                error_backoff_secs = (error_backoff_secs * 2).min(120);
                continue;
            }
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn fetch_channel_points_context(channel: &str, auth_token: &str) -> Result<ChannelContext, String> {
    let auth_header = format!("OAuth {auth_token}");
    let headers = [
        ("Client-Id", TWITCH_CLIENT_ID),
        ("Authorization", auth_header.as_str()),
    ];

    // Primary query includes `currentUser { id }` and `stream { id }` needed for `minute-watched` heartbeats.
    let raw_body = json!({
        "query": "query($login: String!) { currentUser { id } user(login: $login) { id stream { id } channel { self { communityPoints { balance availableClaim { id } } } } } }",
        "variables": { "login": channel }
    });
    match http::post_json(GQL_URL, &raw_body, &headers) {
        Ok(resp) => {
            if let Some(ctx) = parse_channel_points_context(&resp) {
                return Ok(ctx);
            }
        }
        Err(err) if err.contains("HTTP 401") => return Err(err),
        Err(_) => {}
    }

    // Fallback to persisted query `ChannelPointsContext` + lightweight IDs lookup if needed.
    let persisted_body = json!({
        "operationName": "ChannelPointsContext",
        "variables": {
            "channelLogin": channel,
            "includeGoalTypes": ["CREATOR", "BOOST"]
        },
        "extensions": {
            "persistedQuery": {
                "version": 1,
                "sha256Hash": CHANNEL_POINTS_CONTEXT_HASH
            }
        }
    });

    let resp = http::post_json(GQL_URL, &persisted_body, &headers)?;
    let mut ctx = parse_channel_points_context(&resp)
        .ok_or_else(|| "missing channel data in Twitch GQL response".to_owned())?;
    if ctx.user_id.is_none() || ctx.broadcast_id.is_none() {
        let ids_body = json!({
            "query": "query($login: String!) { currentUser { id } user(login: $login) { stream { id } } }",
            "variables": { "login": channel }
        });
        if let Ok(id_resp) = http::post_json(GQL_URL, &ids_body, &headers) {
            if ctx.user_id.is_none() {
                ctx.user_id = id_resp
                    .pointer("/data/currentUser/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            if ctx.broadcast_id.is_none() {
                ctx.broadcast_id = id_resp
                    .pointer("/data/user/stream/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
    }
    Ok(ctx)
}

pub fn parse_channel_points_context(resp: &Value) -> Option<ChannelContext> {
    let data = resp.get("data")?;
    let user = data.get("community").or_else(|| data.get("user"))?;
    let channel_id = user.get("id").and_then(Value::as_str)?.to_owned();
    let broadcast_id = user
        .pointer("/stream/id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let user_id = data
        .pointer("/currentUser/id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let cp = user
        .pointer("/channel/self/communityPoints")
        .or_else(|| user.pointer("/self/communityPoints"));
    let balance = cp
        .and_then(|c| c.get("balance"))
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    let available_claim_id = cp
        .and_then(|c| c.pointer("/availableClaim/id"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Some(ChannelContext {
        channel_id,
        broadcast_id,
        user_id,
        balance,
        available_claim_id,
    })
}

fn claim_community_points(
    channel_id: &str,
    claim_id: &str,
    auth_token: &str,
) -> Result<u32, String> {
    let auth_header = format!("OAuth {auth_token}");
    let headers = [
        ("Client-Id", TWITCH_CLIENT_ID),
        ("Authorization", auth_header.as_str()),
    ];
    let persisted_body = json!({
        "operationName": "ClaimCommunityPoints",
        "variables": {
            "input": {
                "channelID": channel_id,
                "claimID": claim_id
            }
        },
        "extensions": {
            "persistedQuery": {
                "version": 1,
                "sha256Hash": CLAIM_COMMUNITY_POINTS_HASH
            }
        }
    });
    let mut resp = http::post_json(GQL_URL, &persisted_body, &headers)?;
    let has_gql_error = resp
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errs| !errs.is_empty());
    if has_gql_error || resp.pointer("/data/claimCommunityPoints").is_none() {
        let raw_body = json!({
            "query": "mutation($input: ClaimCommunityPointsInput!) { claimCommunityPoints(input: $input) { currentPoints error { code } } }",
            "variables": {
                "input": {
                    "channelID": channel_id,
                    "claimID": claim_id
                }
            }
        });
        resp = http::post_json(GQL_URL, &raw_body, &headers)?;
    }
    if let Some(err) = resp
        .pointer("/data/claimCommunityPoints/error/code")
        .and_then(Value::as_str)
    {
        return Err(format!("Twitch claim error: {err}"));
    }
    resp.pointer("/data/claimCommunityPoints/currentPoints")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| "missing currentPoints in Twitch claim response".to_owned())
}

fn resolve_spade_url(channel: &str) -> String {
    let page_url = format!("https://www.twitch.tv/{channel}");
    let Ok(html) = http::get_text_with_fallback(&page_url, &[("Accept", "text/html")]) else {
        return DEFAULT_SPADE_URL.to_owned();
    };
    let Some(settings_url) = extract_settings_js_url(&html) else {
        return DEFAULT_SPADE_URL.to_owned();
    };
    let Ok(js) = http::get_text(&settings_url) else {
        return DEFAULT_SPADE_URL.to_owned();
    };
    extract_spade_url_from_js(&js).unwrap_or_else(|| DEFAULT_SPADE_URL.to_owned())
}

fn extract_settings_js_url(html: &str) -> Option<String> {
    let marker = "settings.";
    let mut pos = 0;
    while let Some(rel) = html[pos..].find(marker) {
        let idx = pos + rel;
        let prefix = &html[..idx];
        if let Some(start) = prefix.rfind("https://") {
            let rest = &html[idx..];
            if let Some(end) = rest.find(".js") {
                let candidate = &html[start..idx + end + 3];
                if candidate.len() < 200 && !candidate.contains('"') {
                    return Some(candidate.to_owned());
                }
            }
        }
        pos = idx + marker.len();
    }
    None
}

fn extract_spade_url_from_js(js: &str) -> Option<String> {
    for key in ["\"spade_url\":\"", "\"spade_url\": \""] {
        if let Some(idx) = js.find(key) {
            let rest = &js[idx + key.len()..];
            if let Some(end) = rest.find('"') {
                let url = &rest[..end];
                if url.starts_with("https://") {
                    return Some(url.to_owned());
                }
            }
        }
    }
    None
}

pub fn build_minute_watched_form(
    broadcast_id: &str,
    channel_id: &str,
    channel: &str,
    user_id: &str,
) -> String {
    let payload = json!([{
        "event": "minute-watched",
        "properties": {
            "broadcast_id": broadcast_id,
            "channel_id": channel_id,
            "channel": channel,
            "hidden": false,
            "live": true,
            "location": "channel",
            "logged_in": true,
            "muted": false,
            "player": "site",
            "user_id": user_id,
        }
    }]);
    let json_bytes = serde_json::to_vec(&payload).unwrap_or_default();
    let encoded = base64_encode(&json_bytes);
    format!("data={}", http::urlencode(&encoded))
}

fn send_minute_watched(
    spade_url: &str,
    broadcast_id: &str,
    channel_id: &str,
    channel: &str,
    user_id: &str,
) -> Result<(), String> {
    let form = build_minute_watched_form(broadcast_id, channel_id, channel, user_id);
    let status = http::post_raw_with_headers(
        spade_url,
        form.as_bytes(),
        "application/x-www-form-urlencoded",
        &[],
    )?;
    if status >= 400 {
        return Err(format!("spade returned HTTP {status}"));
    }
    Ok(())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_twitch_gql_context_with_claim() {
        let json = json!({
            "data": {
                "currentUser": { "id": "999" },
                "community": {
                    "id": "12345",
                    "stream": { "id": "777888" },
                    "channel": {
                        "self": {
                            "communityPoints": {
                                "balance": 1450,
                                "availableClaim": { "id": "claim-abc" }
                            }
                        }
                    }
                }
            }
        });
        let Some(ctx) = parse_channel_points_context(&json) else {
            panic!("should parse ChannelPointsContext");
        };
        assert_eq!(
            ctx,
            ChannelContext {
                channel_id: "12345".into(),
                broadcast_id: Some("777888".into()),
                user_id: Some("999".into()),
                balance: Some(1450),
                available_claim_id: Some("claim-abc".into()),
            }
        );
    }

    #[test]
    fn encodes_minute_watched_form() {
        let form = build_minute_watched_form("11", "22", "shroud", "33");
        assert!(form.starts_with("data="));
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"M"), "TQ==");
    }
}
