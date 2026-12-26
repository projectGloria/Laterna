//! Kick watch presence and channel points watcher via pure-Rust viewer WebSocket.

use std::io::ErrorKind;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing::{debug, info, warn};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, Message};

use super::{PointsEvent, WatchHealth, WatchStopReason};
use crate::auth::{Platform, global};
use crate::core::mailbox::Outbox;
use crate::stream::{Site, http};

const KICK_CLIENT_TOKEN: &str = "e1393935a959b4020a4491574f6490129f678acdaa92760471263db43487f823";
const PING_INTERVAL: Duration = Duration::from_secs(15);
const HANDSHAKE_INTERVAL: Duration = Duration::from_secs(120);
const USER_EVENT_INTERVAL: Duration = Duration::from_secs(60);
const POINTS_POLL_INTERVAL: Duration = Duration::from_secs(60);
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(1);
const PONG_TIMEOUT: Duration = Duration::from_secs(45);

struct KickChannelMeta {
    channel_id: u64,
    livestream_id: Option<u64>,
}

struct KickWsGuard {
    stop: Arc<AtomicBool>,
}

impl Drop for KickWsGuard {
    fn drop(&mut self) {
        // Signal the detached WS worker to exit without blocking the single-threaded Tokio
        // runtime (or main UI thread on shutdown) on synchronous network I/O.
        self.stop.store(true, Ordering::Release);
    }
}

fn jitter_secs(base: u64) -> Duration {
    use rand::Rng;
    let extra = rand::rng().random_range(0..=3);
    Duration::from_secs(base.saturating_add(extra))
}

pub fn is_channel_live(slug: &str) -> Result<bool, String> {
    let slug = slug.to_ascii_lowercase();
    if !global().is_signed_in(Platform::Kick) {
        return Err("Kick not signed in".to_owned());
    }
    let cookie = global().cookie_header(Platform::Kick).unwrap_or_default();
    let bearer = global()
        .cookie_value(Platform::Kick, "session_token")
        .filter(|v| !v.is_empty())
        .map(|v| format!("Bearer {}", http::urldecode(&v)))
        .unwrap_or_default();
    let meta = fetch_channel_meta(&slug, &cookie, &bearer)?;
    Ok(meta.livestream_id.is_some())
}

pub async fn run_watch(
    _page_url: String,
    channel: String,
    outbox: Rc<Outbox<PointsEvent>>,
    stop_when_offline: bool,
) -> WatchStopReason {
    let slug = channel.to_ascii_lowercase();
    if !global().is_signed_in(Platform::Kick) {
        debug!(channel = %slug, "Kick not signed in, skipping points watcher");
        return WatchStopReason::AuthError;
    }

    info!(channel = %slug, "started pure-Rust Kick watch-time & points watcher");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_worker = Arc::clone(&stop);
    let outbox_worker = (*outbox).clone();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let _ = thread::Builder::new()
        .name(format!("kick-ws-{slug}"))
        .spawn(move || {
            let reason = run_ws_loop(&slug, outbox_worker, &stop_worker, stop_when_offline);
            let _ = done_tx.send(reason);
        });
    let _guard = KickWsGuard { stop };

    done_rx.await.unwrap_or(WatchStopReason::Offline)
}

fn run_ws_loop(
    slug: &str,
    outbox: Outbox<PointsEvent>,
    stop: &AtomicBool,
    stop_when_offline: bool,
) -> WatchStopReason {
    let emit = |event: PointsEvent| {
        if !stop.load(Ordering::Acquire) {
            outbox.send(event);
        }
    };
    emit(PointsEvent::Health {
        site: Site::Kick,
        channel: slug.to_owned(),
        health: WatchHealth::Connecting,
        detail: None,
    });

    let mut backoff_secs = 5u64;
    let mut last_balance: Option<u32> = None;
    let mut meta_failures = 0u8;

    while !stop.load(Ordering::Acquire) {
        let cookie = global().cookie_header(Platform::Kick).unwrap_or_default();
        let bearer = global()
            .cookie_value(Platform::Kick, "session_token")
            .filter(|v| !v.is_empty())
            .map(|v| format!("Bearer {}", http::urldecode(&v)))
            .unwrap_or_default();
        let xsrf = global()
            .cookie_value(Platform::Kick, "XSRF-TOKEN")
            .map(|v| http::urldecode(&v))
            .unwrap_or_default();
        let ua = global()
            .user_agent(Platform::Kick)
            .unwrap_or_else(|| http::BROWSER_UA.to_owned());

        let meta = match fetch_channel_meta(slug, &cookie, &bearer) {
            Ok(m) => {
                meta_failures = 0;
                m
            }
            Err(err) => {
                warn!(channel = %slug, %err, "could not resolve Kick channel metadata");
                emit(PointsEvent::Health {
                    site: Site::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::Reconnecting,
                    detail: Some(err),
                });
                meta_failures = meta_failures.saturating_add(1);
                if stop_when_offline && meta_failures >= 2 {
                    return WatchStopReason::Offline;
                }
                sleep_interruptible(jitter_secs(backoff_secs), stop);
                backoff_secs = (backoff_secs * 2).min(60);
                continue;
            }
        };
        if stop_when_offline && meta.livestream_id.is_none() {
            info!(channel = %slug, "Kick stream is offline");
            return WatchStopReason::Offline;
        }
        let channel_id = meta.channel_id;
        let mut livestream_id = meta.livestream_id;

        let token = match fetch_viewer_token(&cookie, &bearer, &ua) {
            Ok(tok) => tok,
            Err(TokenError::Auth(msg)) => {
                warn!(channel = %slug, %msg, "Kick viewer token rejected auth");
                emit(PointsEvent::Health {
                    site: Site::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::AuthError,
                    detail: Some(msg),
                });
                return WatchStopReason::AuthError;
            }
            Err(TokenError::Transient(msg)) => {
                debug!(channel = %slug, %msg, "Kick viewer token failed, retrying");
                emit(PointsEvent::Health {
                    site: Site::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::Reconnecting,
                    detail: Some(msg),
                });
                sleep_interruptible(jitter_secs(backoff_secs), stop);
                backoff_secs = (backoff_secs * 2).min(60);
                continue;
            }
        };

        let ws_url = format!("wss://websockets.kick.com/viewer/v1/connect?token={token}");
        let mut req = match ws_url.into_client_request() {
            Ok(r) => r,
            Err(err) => {
                warn!(channel = %slug, %err, "invalid Kick WebSocket URL");
                return WatchStopReason::Offline;
            }
        };
        if let Ok(val) = HeaderValue::from_str("https://kick.com") {
            req.headers_mut().insert("Origin", val);
        }
        if let Ok(val) = HeaderValue::from_str(&ua) {
            req.headers_mut().insert("User-Agent", val);
        }
        if !cookie.is_empty()
            && let Ok(val) = HeaderValue::from_str(&cookie)
        {
            req.headers_mut().insert("Cookie", val);
        }
        if !bearer.is_empty()
            && let Ok(val) = HeaderValue::from_str(&bearer)
        {
            req.headers_mut().insert("Authorization", val);
        }

        let mut socket = match connect_ws_with_timeout(req, Duration::from_secs(10)) {
            Ok(ws) => ws,
            Err(err) => {
                debug!(channel = %slug, %err, "Kick WebSocket connect failed");
                emit(PointsEvent::Health {
                    site: Site::Kick,
                    channel: slug.to_owned(),
                    health: WatchHealth::Reconnecting,
                    detail: Some(err),
                });
                sleep_interruptible(jitter_secs(backoff_secs), stop);
                backoff_secs = (backoff_secs * 2).min(60);
                continue;
            }
        };

        set_socket_timeouts(socket.get_mut(), Some(SOCKET_READ_TIMEOUT));

        let handshake = build_channel_handshake(channel_id);
        let mut user_event = livestream_id.map(|ls_id| build_watch_user_event(channel_id, ls_id));
        if socket
            .send(Message::Text(handshake.clone().into()))
            .is_err()
            || socket
                .send(Message::Text(r#"{"type":"ping"}"#.into()))
                .is_err()
            || user_event
                .as_ref()
                .is_some_and(|ev| socket.send(Message::Text(ev.clone().into())).is_err())
        {
            outbox.send(PointsEvent::Health {
                site: Site::Kick,
                channel: slug.to_owned(),
                health: WatchHealth::Reconnecting,
                detail: None,
            });
            sleep_interruptible(jitter_secs(backoff_secs), stop);
            backoff_secs = (backoff_secs * 2).min(60);
            continue;
        }
        if user_event.is_some() {
            debug!(channel = %slug, channel_id, ?livestream_id, "sent Kick tracking.user.watch.livestream");
        }

        let mut confirmed_active = false;
        let mut last_ping = Instant::now();
        let mut last_pong = Instant::now();
        let mut last_handshake = Instant::now();
        let mut last_user_event = Instant::now();
        let mut last_points_poll: Option<Instant> = None;
        let mut last_live_check = Instant::now();
        let mut went_offline = false;

        while !stop.load(Ordering::Acquire) {
            if last_pong.elapsed() >= PONG_TIMEOUT {
                debug!(channel = %slug, "Kick WebSocket pong timeout, reconnecting");
                break;
            }
            if last_ping.elapsed() >= PING_INTERVAL {
                if socket
                    .send(Message::Text(r#"{"type":"ping"}"#.into()))
                    .is_err()
                {
                    break;
                }
                last_ping = Instant::now();
            }
            if last_handshake.elapsed() >= HANDSHAKE_INTERVAL {
                if socket
                    .send(Message::Text(handshake.clone().into()))
                    .is_err()
                {
                    break;
                }
                last_handshake = Instant::now();
            }
            if last_user_event.elapsed() >= USER_EVENT_INTERVAL {
                if let Some(ev) = user_event.as_ref() {
                    if socket.send(Message::Text(ev.clone().into())).is_err() {
                        break;
                    }
                    debug!(channel = %slug, "sent Kick tracking.user.watch.livestream");
                }
                last_user_event = Instant::now();
            }
            if last_points_poll
                .map(|t| t.elapsed() >= POINTS_POLL_INTERVAL)
                .unwrap_or(true)
            {
                last_points_poll = Some(Instant::now());
                if let Some(bal) = poll_kick_balance(slug, &cookie, &bearer, &xsrf)
                    && last_balance != Some(bal)
                {
                    last_balance = Some(bal);
                    outbox.send(PointsEvent::Balance {
                        site: Site::Kick,
                        channel: slug.to_owned(),
                        balance: bal,
                    });
                }
            }
            if last_live_check.elapsed() >= Duration::from_secs(180) {
                last_live_check = Instant::now();
                if let Ok(m) = fetch_channel_meta(slug, &cookie, &bearer) {
                    if m.livestream_id != livestream_id {
                        livestream_id = m.livestream_id;
                        user_event =
                            livestream_id.map(|ls_id| build_watch_user_event(channel_id, ls_id));
                    }
                    if stop_when_offline && livestream_id.is_none() {
                        info!(channel = %slug, "Kick stream went offline, switching to fallback");
                        went_offline = true;
                        break;
                    }
                }
            }

            match socket.read() {
                Ok(Message::Text(txt)) => {
                    if is_pong_message(&txt) {
                        last_pong = Instant::now();
                        backoff_secs = 5;
                        debug!(channel = %slug, "Kick viewer WebSocket pong");
                        if !confirmed_active {
                            confirmed_active = true;
                            info!(channel = %slug, "Kick watch-time presence active");
                            outbox.send(PointsEvent::Health {
                                site: Site::Kick,
                                channel: slug.to_owned(),
                                health: WatchHealth::Active,
                                detail: None,
                            });
                        }
                    } else {
                        debug!(channel = %slug, frame = %txt, "Kick viewer WebSocket message");
                    }
                }
                Ok(Message::Pong(_)) => {
                    last_pong = Instant::now();
                    backoff_secs = 5;
                    if !confirmed_active {
                        confirmed_active = true;
                        info!(channel = %slug, "Kick watch-time presence active");
                        outbox.send(PointsEvent::Health {
                            site: Site::Kick,
                            channel: slug.to_owned(),
                            health: WatchHealth::Active,
                            detail: None,
                        });
                    }
                }
                Ok(Message::Ping(payload)) => {
                    let _ = socket.send(Message::Pong(payload));
                }
                Ok(Message::Close(_)) => {
                    debug!(channel = %slug, "Kick WebSocket closed by server");
                    break;
                }
                Ok(_) => {}
                Err(WsError::Io(ref io_err))
                    if matches!(io_err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    // Normal 1s read timeout; continue loop to check timers and `stop`.
                }
                Err(err) => {
                    debug!(channel = %slug, %err, "Kick WebSocket read error");
                    break;
                }
            }
        }

        if stop.load(Ordering::Relaxed) {
            let _ = socket.close(None);
            break;
        }
        if went_offline {
            let _ = socket.close(None);
            return WatchStopReason::Offline;
        }

        if !stop.load(Ordering::Acquire) {
            outbox.send(PointsEvent::Health {
                site: Site::Kick,
                channel: slug.to_owned(),
                health: WatchHealth::Reconnecting,
                detail: None,
            });
        }
        sleep_interruptible(jitter_secs(backoff_secs), stop);
        backoff_secs = (backoff_secs * 2).min(60);
    }
    WatchStopReason::Offline
}

fn connect_ws_with_timeout(
    req: tungstenite::http::Request<()>,
    timeout: Duration,
) -> Result<tungstenite::WebSocket<MaybeTlsStream<std::net::TcpStream>>, String> {
    use std::net::ToSocketAddrs;
    let host = req
        .uri()
        .host()
        .ok_or_else(|| "missing WebSocket host".to_owned())?;
    let port = req.uri().port_u16().unwrap_or(443);
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|err| format!("DNS resolve failed: {err}"))?
        .collect();
    let mut last_err = None;
    for addr in addrs {
        match std::net::TcpStream::connect_timeout(&addr, timeout) {
            Ok(tcp) => {
                let _ = tcp.set_read_timeout(Some(timeout));
                let _ = tcp.set_write_timeout(Some(timeout));
                return tungstenite::client_tls(req, tcp)
                    .map(|(ws, _)| ws)
                    .map_err(|err| format!("TLS/WS handshake failed: {err}"));
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "no addresses resolved".to_owned()))
}

fn set_socket_timeouts<S>(stream: &mut MaybeTlsStream<S>, timeout: Option<Duration>)
where
    S: std::io::Read + std::io::Write + 'static,
{
    match stream {
        MaybeTlsStream::Plain(tcp) => {
            if let Some(sock) = (tcp as &dyn std::any::Any).downcast_ref::<std::net::TcpStream>() {
                let _ = sock.set_read_timeout(timeout);
                let _ = sock.set_write_timeout(timeout);
            }
        }
        MaybeTlsStream::Rustls(tls) => {
            if let Some(sock) =
                (tls.get_ref() as &dyn std::any::Any).downcast_ref::<std::net::TcpStream>()
            {
                let _ = sock.set_read_timeout(timeout);
                let _ = sock.set_write_timeout(timeout);
            }
        }
        _ => {}
    }
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(250)));
    }
}

fn fetch_channel_meta(slug: &str, cookie: &str, bearer: &str) -> Result<KickChannelMeta, String> {
    let url = format!("https://kick.com/api/v2/channels/{slug}");
    let mut headers = vec![("Accept", "application/json")];
    if !cookie.is_empty() {
        headers.push(("Cookie", cookie));
    }
    if !bearer.is_empty() {
        headers.push(("Authorization", bearer));
    }
    let bytes = http::get_bytes_with_fallback(&url, &headers)?;
    let val: Value = serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid Kick channel JSON: {err}"))?;
    let channel_id = val
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing channel id in Kick response".to_owned())?;
    let livestream_id = val.pointer("/livestream/id").and_then(Value::as_u64);
    Ok(KickChannelMeta {
        channel_id,
        livestream_id,
    })
}

enum TokenError {
    Auth(String),
    Transient(String),
}

fn fetch_viewer_token(cookie: &str, bearer: &str, ua: &str) -> Result<String, TokenError> {
    let mut req = http::api_agent()
        .get("https://websockets.kick.com/viewer/v1/token")
        .header("X-CLIENT-TOKEN", KICK_CLIENT_TOKEN)
        .header("Origin", "https://kick.com")
        .header("Referer", "https://kick.com/")
        .header("Accept", "application/json")
        .header("User-Agent", ua);
    if !cookie.is_empty() {
        req = req.header("Cookie", cookie);
    }
    if !bearer.is_empty() {
        req = req.header("Authorization", bearer);
    }
    let mut resp = req
        .call()
        .map_err(|err| TokenError::Transient(format!("token request: {err}")))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|err| TokenError::Transient(format!("token body: {err}")))?;
    if status == 401 || status == 403 {
        return Err(TokenError::Auth(format!("HTTP {status} from viewer token")));
    }
    if status >= 400 {
        return Err(TokenError::Transient(format!("HTTP {status}")));
    }
    parse_viewer_token(&text).ok_or_else(|| TokenError::Transient("missing token in JSON".into()))
}

fn poll_kick_balance(slug: &str, cookie: &str, bearer: &str, xsrf: &str) -> Option<u32> {
    let url = format!("https://kick.com/api/v2/channels/{slug}/points");
    let mut headers = vec![("Accept", "application/json")];
    if !cookie.is_empty() {
        headers.push(("Cookie", cookie));
    }
    if !bearer.is_empty() {
        headers.push(("Authorization", bearer));
    }
    if !xsrf.is_empty() {
        headers.push(("X-XSRF-TOKEN", xsrf));
    }
    let bytes = http::get_bytes_with_fallback(&url, &headers).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.pointer("/data/points")
        .or_else(|| val.get("points"))
        .or_else(|| val.pointer("/data/balance"))
        .or_else(|| val.get("balance"))
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
}

pub fn parse_viewer_token(text: &str) -> Option<String> {
    let val: Value = serde_json::from_str(text).ok()?;
    val.pointer("/data/token")
        .or_else(|| val.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn build_channel_handshake(channel_id: u64) -> String {
    json!({
        "type": "channel_handshake",
        "data": {
            "message": {
                "channelId": channel_id
            }
        }
    })
    .to_string()
}

pub fn build_watch_user_event(channel_id: u64, livestream_id: u64) -> String {
    json!({
        "type": "user_event",
        "data": {
            "message": {
                "name": "tracking.user.watch.livestream",
                "channel_id": channel_id,
                "livestream_id": livestream_id
            }
        }
    })
    .to_string()
}

pub fn is_pong_message(raw: &str) -> bool {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    val.get("type").and_then(Value::as_str) == Some("pong")
        || val.get("event").and_then(Value::as_str) == Some("pusher:pong")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_viewer_token_json() {
        let json = r#"{"data":{"token":"01M9A933RES1Z8F1D8XCJYCH7R"},"message":"OK"}"#;
        assert_eq!(
            parse_viewer_token(json).as_deref(),
            Some("01M9A933RES1Z8F1D8XCJYCH7R")
        );
    }

    #[test]
    fn builds_channel_handshake_json() {
        let raw = build_channel_handshake(4242);
        let val: Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON: {e}"));
        assert_eq!(
            val.get("type").and_then(Value::as_str),
            Some("channel_handshake")
        );
        assert_eq!(
            val.pointer("/data/message/channelId")
                .and_then(Value::as_u64),
            Some(4242)
        );
    }

    #[test]
    fn builds_watch_user_event_json() {
        let raw = build_watch_user_event(4242, 987654);
        let val: Value = serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid JSON: {e}"));
        assert_eq!(val.get("type").and_then(Value::as_str), Some("user_event"));
        assert_eq!(
            val.pointer("/data/message/name").and_then(Value::as_str),
            Some("tracking.user.watch.livestream")
        );
        assert_eq!(
            val.pointer("/data/message/channel_id")
                .and_then(Value::as_u64),
            Some(4242)
        );
        assert_eq!(
            val.pointer("/data/message/livestream_id")
                .and_then(Value::as_u64),
            Some(987654)
        );
    }

    #[test]
    fn detects_pong_message() {
        assert!(is_pong_message(r#"{"type":"pong"}"#));
        assert!(is_pong_message(r#"{"event":"pusher:pong","data":{}}"#));
        assert!(!is_pong_message(r#"{"type":"ping"}"#));
    }
}
