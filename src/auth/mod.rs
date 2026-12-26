//! Account authentication store (DPAPI-encrypted) and WebView2 sign-in controller.

pub mod cookies;
pub mod dpapi;
pub mod webview;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use self::cookies::{StoredCookie, TempCookieFile};
use crate::core::mailbox::{Inbox, Outbox, mailbox};
use crate::platform::win32::{HostNotifier, Notice};
use crate::stream::Site;

/// Supported login platforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    YouTube,
    Twitch,
    Kick,
}

impl Platform {
    pub const ALL: [Self; 3] = [Self::YouTube, Self::Twitch, Self::Kick];

    pub fn slug(self) -> &'static str {
        match self {
            Self::YouTube => "youtube",
            Self::Twitch => "twitch",
            Self::Kick => "kick",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "youtube" => Some(Self::YouTube),
            "twitch" => Some(Self::Twitch),
            "kick" => Some(Self::Kick),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::YouTube => "YouTube",
            Self::Twitch => "Twitch",
            Self::Kick => "Kick",
        }
    }

    pub fn site(self) -> Site {
        match self {
            Self::YouTube => Site::YouTube,
            Self::Twitch => Site::Twitch,
            Self::Kick => Site::Kick,
        }
    }

    pub fn site_id(self) -> i32 {
        self.site().id()
    }

    pub fn from_site(site: Site) -> Option<Self> {
        match site {
            Site::YouTube => Some(Self::YouTube),
            Site::Twitch => Some(Self::Twitch),
            Site::Kick => Some(Self::Kick),
            _ => None,
        }
    }

    pub fn login_url(self) -> &'static str {
        match self {
            Self::YouTube => {
                "https://accounts.google.com/ServiceLogin?service=youtube&continue=https://www.youtube.com/"
            }
            Self::Twitch => "https://www.twitch.tv/login",
            Self::Kick => "https://kick.com/",
        }
    }

    pub fn cookie_query_urls(self) -> &'static [&'static str] {
        match self {
            Self::YouTube => &["https://www.youtube.com", "https://accounts.google.com"],
            Self::Twitch => &["https://www.twitch.tv"],
            Self::Kick => &["https://kick.com"],
        }
    }
}

/// Persisted session state for one platform.
#[derive(Clone, Debug)]
pub struct StoredAccount {
    pub platform: Platform,
    pub username: Option<String>,
    pub avatar_url: Option<String>,
    pub cookies: Vec<StoredCookie>,
    pub user_agent: Option<String>,
    pub updated_at: i64,
}

impl StoredAccount {
    fn to_json_bytes(&self) -> Result<Vec<u8>, String> {
        let cookies: Vec<Value> = self
            .cookies
            .iter()
            .map(|c| {
                json!({
                    "domain": c.domain,
                    "include_subdomains": c.include_subdomains,
                    "path": c.path,
                    "secure": c.secure,
                    "expires": c.expires,
                    "name": c.name,
                    "value": c.value,
                })
            })
            .collect();
        let root = json!({
            "platform": self.platform.slug(),
            "username": self.username,
            "avatar_url": self.avatar_url,
            "user_agent": self.user_agent,
            "updated_at": self.updated_at,
            "cookies": cookies,
        });
        serde_json::to_vec(&root).map_err(|err| format!("serialize account: {err}"))
    }

    fn from_json_bytes(bytes: &[u8]) -> Result<Self, String> {
        let root: Value =
            serde_json::from_slice(bytes).map_err(|err| format!("parse account JSON: {err}"))?;
        let slug = root
            .get("platform")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing platform field".to_owned())?;
        let platform =
            Platform::from_slug(slug).ok_or_else(|| format!("unknown platform slug: {slug}"))?;
        let username = root
            .get("username")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let avatar_url = root
            .get("avatar_url")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let user_agent = root
            .get("user_agent")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let updated_at = root.get("updated_at").and_then(Value::as_i64).unwrap_or(0);
        let cookies_arr = root
            .get("cookies")
            .and_then(Value::as_array)
            .ok_or_else(|| "missing cookies array".to_owned())?;
        let mut cookies = Vec::with_capacity(cookies_arr.len());
        for item in cookies_arr {
            let Some(domain) = item.get("domain").and_then(Value::as_str) else {
                continue;
            };
            let Some(name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(value) = item.get("value").and_then(Value::as_str) else {
                continue;
            };
            cookies.push(StoredCookie {
                domain: domain.to_owned(),
                include_subdomains: item
                    .get("include_subdomains")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                path: item
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("/")
                    .to_owned(),
                secure: item.get("secure").and_then(Value::as_bool).unwrap_or(false),
                expires: item.get("expires").and_then(Value::as_i64).unwrap_or(0),
                name: name.to_owned(),
                value: value.to_owned(),
            });
        }
        Ok(Self {
            platform,
            username,
            avatar_url,
            cookies,
            user_agent,
            updated_at,
        })
    }
}

/// Thread-safe global credential store backed by DPAPI-encrypted files.
pub struct AuthStore {
    accounts: RwLock<HashMap<Platform, (u64, StoredAccount)>>,
    next_gen: std::sync::atomic::AtomicU64,
    persist_lock: parking_lot::Mutex<()>,
}

static GLOBAL_STORE: OnceLock<AuthStore> = OnceLock::new();

pub fn global() -> &'static AuthStore {
    GLOBAL_STORE.get_or_init(|| AuthStore {
        accounts: RwLock::new(HashMap::new()),
        next_gen: std::sync::atomic::AtomicU64::new(1),
        persist_lock: parking_lot::Mutex::new(()),
    })
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid mutable reference to a `u8`.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("bin.tmp.{}.{seq}", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // `rename` replaces the old file atomically on Windows. It fails mostly while something such
    // as an antivirus scanner briefly holds the file, so it is retried, and the old file is never
    // deleted first: on failure the account stays as it was saved last.
    let mut last_err = None;
    for attempt in 0..4u64 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50 * attempt));
        }
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

impl AuthStore {
    /// Loads all saved DPAPI-encrypted account files from `%LOCALAPPDATA%\Laterna\auth`.
    pub fn load_all(&self) {
        cookies::cleanup_stale_temp_files();
        let Some(dir) = auth_dir() else {
            return;
        };
        let mut loaded = HashMap::new();
        for platform in Platform::ALL {
            let path = dir.join(format!("{}.bin", platform.slug()));
            let Ok(cipher) = std::fs::read(&path) else {
                continue;
            };
            let mut plain = match dpapi::unprotect(&cipher) {
                Ok(plain) => plain,
                Err(err) => {
                    warn!(platform = platform.slug(), %err, "could not decrypt stored account");
                    continue;
                }
            };
            let parsed = StoredAccount::from_json_bytes(&plain);
            zeroize_bytes(&mut plain);
            match parsed {
                Ok(account) => {
                    info!(
                        platform = platform.slug(),
                        user = account.username.as_deref().unwrap_or(""),
                        cookies = account.cookies.len(),
                        "loaded stored account"
                    );
                    let session_gen = self
                        .next_gen
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    loaded.insert(platform, (session_gen, account));
                }
                Err(err) => {
                    warn!(platform = platform.slug(), %err, "could not parse stored account");
                }
            }
        }
        *self.accounts.write() = loaded;
    }

    pub fn is_signed_in(&self, platform: Platform) -> bool {
        self.accounts.read().contains_key(&platform)
    }

    pub fn session_gen(&self, platform: Platform) -> Option<u64> {
        self.accounts.read().get(&platform).map(|(g, _)| *g)
    }

    pub fn username(&self, platform: Platform) -> Option<String> {
        self.accounts
            .read()
            .get(&platform)
            .and_then(|(_, a)| a.username.clone())
    }

    pub fn avatar_url(&self, platform: Platform) -> Option<String> {
        self.accounts
            .read()
            .get(&platform)
            .and_then(|(_, a)| a.avatar_url.clone())
    }

    pub fn update_profile(
        &self,
        platform: Platform,
        expected_gen: u64,
        username: Option<String>,
        avatar_url: Option<String>,
    ) {
        let mut guard = self.accounts.write();
        let Some((session_gen, acct)) = guard.get_mut(&platform) else {
            return;
        };
        if *session_gen != expected_gen {
            return;
        }
        let mut changed = false;
        if let Some(u) = username.filter(|s| !s.is_empty())
            && acct.username.as_deref() != Some(u.as_str())
        {
            acct.username = Some(u);
            changed = true;
        }
        if let Some(a) = avatar_url.filter(|s| !s.is_empty())
            && acct.avatar_url.as_deref() != Some(a.as_str())
        {
            acct.avatar_url = Some(a);
            changed = true;
        }
        if changed {
            let _persist_guard = self.persist_lock.lock();
            if let Err(err) = Self::persist_account(acct) {
                warn!(platform = platform.slug(), %err, "failed to persist updated profile");
            }
        }
    }

    pub fn cookie_header(&self, platform: Platform) -> Option<String> {
        let now = now_unix_secs();
        let guard = self.accounts.read();
        let (_, account) = guard.get(&platform)?;
        let active: Vec<StoredCookie> = account
            .cookies
            .iter()
            .filter(|c| !cookies::is_expired(c, now))
            .cloned()
            .collect();
        let header = cookies::to_cookie_header(&active);
        (!header.is_empty()).then_some(header)
    }

    pub fn cookie_value(&self, platform: Platform, name: &str) -> Option<String> {
        let now = now_unix_secs();
        let guard = self.accounts.read();
        let (_, account) = guard.get(&platform)?;
        account
            .cookies
            .iter()
            .find(|c| c.name == name && !cookies::is_expired(c, now))
            .map(|c| c.value.clone())
    }

    pub fn cookie_header_for_domain(
        &self,
        platform: Platform,
        request_host: &str,
    ) -> Option<String> {
        let now = now_unix_secs();
        let guard = self.accounts.read();
        let (_, account) = guard.get(&platform)?;
        let host = request_host.trim_end_matches('.').to_ascii_lowercase();
        let mut seen = HashSet::new();
        let mut filtered = Vec::new();
        for c in &account.cookies {
            if cookies::is_expired(c, now) {
                continue;
            }
            if cookie_matches_host(c, &host) && seen.insert(c.name.as_str()) {
                filtered.push(c.clone());
            }
        }
        let header = cookies::to_cookie_header(&filtered);
        (!header.is_empty()).then_some(header)
    }

    pub fn cookie_value_for_domain(
        &self,
        platform: Platform,
        name: &str,
        request_host: &str,
    ) -> Option<String> {
        let now = now_unix_secs();
        let guard = self.accounts.read();
        let (_, account) = guard.get(&platform)?;
        let host = request_host.trim_end_matches('.').to_ascii_lowercase();
        account
            .cookies
            .iter()
            .find(|c| {
                c.name == name && !cookies::is_expired(c, now) && cookie_matches_host(c, &host)
            })
            .map(|c| c.value.clone())
    }

    pub fn user_agent(&self, platform: Platform) -> Option<String> {
        self.accounts
            .read()
            .get(&platform)
            .and_then(|(_, a)| a.user_agent.clone())
    }

    pub fn temp_cookie_file(&self, platform: Platform) -> Option<TempCookieFile> {
        let now = now_unix_secs();
        let guard = self.accounts.read();
        let (_, account) = guard.get(&platform)?;
        let active: Vec<StoredCookie> = account
            .cookies
            .iter()
            .filter(|c| !cookies::is_expired(c, now))
            .cloned()
            .collect();
        match TempCookieFile::write(platform.slug(), &active) {
            Ok(file) => Some(file),
            Err(err) => {
                warn!(platform = platform.slug(), %err, "failed to write temp cookie file");
                None
            }
        }
    }

    fn persist_account(account: &StoredAccount) -> Result<(), String> {
        let dir = auth_dir().ok_or_else(|| "LOCALAPPDATA is not set".to_owned())?;
        std::fs::create_dir_all(&dir)
            .map_err(|err| format!("could not create auth directory: {err}"))?;
        let mut plain = account.to_json_bytes()?;
        let cipher = dpapi::protect(&plain);
        zeroize_bytes(&mut plain);
        let cipher = cipher?;
        let path = dir.join(format!("{}.bin", account.platform.slug()));
        write_atomic(&path, &cipher)
            .map_err(|err| format!("could not write account file: {err}"))?;
        Ok(())
    }

    pub fn save_account(&self, account: StoredAccount) -> Result<(), String> {
        let _persist_guard = self.persist_lock.lock();
        Self::persist_account(&account)?;
        let platform = account.platform;
        info!(
            platform = platform.slug(),
            user = account.username.as_deref().unwrap_or(""),
            cookies = account.cookies.len(),
            "saved account"
        );
        let session_gen = self
            .next_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.accounts
            .write()
            .insert(platform, (session_gen, account));
        Ok(())
    }

    pub fn sign_out(&self, platform: Platform) -> Result<(), String> {
        self.accounts.write().remove(&platform);
        if let Some(dir) = auth_dir() {
            let path = dir.join(format!("{}.bin", platform.slug()));
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
        }
        if let Some(wv_dir) = webview_profile_dir(platform)
            && wv_dir.exists()
            && let Err(err) = std::fs::remove_dir_all(&wv_dir)
        {
            debug!(
                platform = platform.slug(),
                %err,
                "could not remove webview2 profile directory"
            );
        }
        info!(platform = platform.slug(), "signed out");
        Ok(())
    }
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn local_laterna_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(local).join("Laterna"))
}

fn auth_dir() -> Option<PathBuf> {
    Some(local_laterna_dir()?.join("auth"))
}

pub fn webview_profile_dir(platform: Platform) -> Option<PathBuf> {
    Some(local_laterna_dir()?.join("webview2").join(platform.slug()))
}

/// Outcome sent from the WebView2 login thread to the main thread.
#[derive(Debug)]
pub enum AuthEvent {
    SignedIn {
        platform: Platform,
        username: Option<String>,
    },
    Cancelled {
        platform: Platform,
    },
    Failed {
        platform: Platform,
        error: String,
    },
    ProfileLoaded {
        platform: Platform,
        avatar: Option<(u32, u32, Vec<u8>)>,
    },
}

/// Coordinates WebView2 sign-in flows from the main thread.
pub struct AuthController {
    outbox: Outbox<AuthEvent>,
    inbox: Inbox<AuthEvent>,
    signing_in: HashSet<Platform>,
}

impl AuthController {
    pub fn new(notifier: HostNotifier) -> Self {
        let (outbox, inbox) = mailbox(notifier, Notice::Auth);
        Self {
            outbox,
            inbox,
            signing_in: HashSet::new(),
        }
    }

    pub fn is_signing_in(&self, platform: Platform) -> bool {
        self.signing_in.contains(&platform)
    }

    pub fn start_sign_in(&mut self, platform: Platform, parent_hwnd: Option<isize>) {
        if self.signing_in.contains(&platform) {
            return;
        }
        self.signing_in.insert(platform);
        webview::launch_login(platform, parent_hwnd, self.outbox.clone());
    }

    pub fn fetch_profile(&self, platform: Platform) {
        let Some(expected_gen) = global().session_gen(platform) else {
            return;
        };
        let outbox = self.outbox.clone();
        let _ = std::thread::Builder::new()
            .name(format!("profile-{}", platform.slug()))
            .spawn(move || {
                let (username, avatar_url) = fetch_platform_profile(platform);
                if global().session_gen(platform) != Some(expected_gen) {
                    return;
                }
                if username.is_some() || avatar_url.is_some() {
                    global().update_profile(
                        platform,
                        expected_gen,
                        username.clone(),
                        avatar_url.clone(),
                    );
                }
                let final_avatar_url = avatar_url.or_else(|| global().avatar_url(platform));
                let avatar = final_avatar_url
                    .as_deref()
                    .and_then(download_and_decode_user_avatar);
                if global().session_gen(platform) != Some(expected_gen) {
                    return;
                }
                outbox.send(AuthEvent::ProfileLoaded { platform, avatar });
            });
    }

    pub fn drain(&mut self) -> Vec<AuthEvent> {
        let events = self.inbox.drain();
        for ev in &events {
            match ev {
                AuthEvent::SignedIn { platform, .. }
                | AuthEvent::Cancelled { platform }
                | AuthEvent::Failed { platform, .. } => {
                    self.signing_in.remove(platform);
                }
                AuthEvent::ProfileLoaded { .. } => {}
            }
        }
        events
    }
}

fn fetch_platform_profile(platform: Platform) -> (Option<String>, Option<String>) {
    let store = global();
    match platform {
        Platform::Twitch => {
            let Some(auth_token) = store.cookie_value(Platform::Twitch, "auth-token") else {
                return (None, None);
            };
            let auth_header = format!("OAuth {auth_token}");
            let body = json!({
                "query": "query { currentUser { login displayName profileImageURL(width: 70) } }"
            });
            let Ok(resp) = crate::stream::http::post_json(
                "https://gql.twitch.tv/gql",
                &body,
                &[
                    ("Client-Id", "kimne78kx3ncx6brgo4mv6wki5h1ko"),
                    ("Authorization", auth_header.as_str()),
                ],
            ) else {
                return (None, None);
            };
            let user = resp.pointer("/data/currentUser");
            let name = user
                .and_then(|u| u.get("displayName").or_else(|| u.get("login")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let avatar = user
                .and_then(|u| u.get("profileImageURL"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            (name, avatar)
        }
        Platform::Kick => {
            let Some(cookie) = store.cookie_header(Platform::Kick) else {
                return (None, None);
            };
            let bearer = store
                .cookie_value(Platform::Kick, "session_token")
                .filter(|v| !v.is_empty())
                .map(|v| format!("Bearer {}", crate::stream::http::urldecode(&v)))
                .unwrap_or_default();
            let mut headers = vec![("Accept", "application/json"), ("Cookie", cookie.as_str())];
            if !bearer.is_empty() {
                headers.push(("Authorization", bearer.as_str()));
            }
            let Ok(bytes) = crate::stream::http::get_bytes_with_fallback(
                "https://kick.com/api/v1/user",
                &headers,
            ) else {
                return (None, None);
            };
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                return (None, None);
            };
            let name = val
                .get("username")
                .or_else(|| val.pointer("/data/username"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let avatar = val
                .get("profilepic")
                .or_else(|| val.get("profile_pic"))
                .or_else(|| val.pointer("/data/profilepic"))
                .or_else(|| val.pointer("/data/profile_pic"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            (name, avatar)
        }
        Platform::YouTube => {
            let Some(cookie) = store.cookie_header_for_domain(Platform::YouTube, "www.youtube.com")
            else {
                return (None, None);
            };
            let sapisid =
                store.cookie_value_for_domain(Platform::YouTube, "SAPISID", "www.youtube.com");
            let sapisid1p = store.cookie_value_for_domain(
                Platform::YouTube,
                "__Secure-1PAPISID",
                "www.youtube.com",
            );
            let sapisid3p = store.cookie_value_for_domain(
                Platform::YouTube,
                "__Secure-3PAPISID",
                "www.youtube.com",
            );
            let ts = u64::try_from(now_unix_secs()).unwrap_or(0);
            let mut found_name: Option<String> = None;
            let mut found_avatar: Option<String> = None;

            if let Some(auth) = cookies::youtube_auth_header(
                sapisid.as_deref(),
                sapisid1p.as_deref(),
                sapisid3p.as_deref(),
                "https://www.youtube.com",
                ts,
            ) {
                let body = json!({
                    "context": {
                        "client": {
                            "clientName": "WEB",
                            "clientVersion": "2.20251120.01.00",
                            "hl": "en",
                            "gl": "US"
                        }
                    }
                });
                match crate::stream::http::post_json(
                    "https://www.youtube.com/youtubei/v1/account/account_menu?prettyPrint=false",
                    &body,
                    &[
                        ("Cookie", cookie.as_str()),
                        ("Authorization", auth.as_str()),
                        ("X-YouTube-Client-Name", "1"),
                        ("X-YouTube-Client-Version", "2.20251120.01.00"),
                        ("Origin", "https://www.youtube.com"),
                        ("X-Origin", "https://www.youtube.com"),
                        ("Referer", "https://www.youtube.com/"),
                        ("X-Goog-AuthUser", "0"),
                    ],
                ) {
                    Ok(resp) => {
                        let (n, a) = parse_youtube_account_menu(&resp);
                        found_name = n;
                        found_avatar = a;
                        if found_name.is_none() && found_avatar.is_none() {
                            debug!(
                                keys = ?resp.as_object().map(|m| m.keys().collect::<Vec<_>>()),
                                "YouTube account_menu had no activeAccountHeaderRenderer"
                            );
                        }
                    }
                    Err(err) => {
                        debug!(%err, "YouTube account_menu request failed");
                    }
                }
            } else {
                debug!("YouTube account_menu skipped: missing SAPISID cookies");
            }

            if found_name.is_none() || found_avatar.is_none() {
                match crate::stream::http::get_bytes_with_fallback(
                    "https://www.youtube.com/feed/you",
                    &[
                        ("Cookie", cookie.as_str()),
                        ("Accept-Language", "en-US,en;q=0.9"),
                    ],
                ) {
                    Ok(bytes) => {
                        let html = String::from_utf8_lossy(&bytes);
                        let (n, a) = parse_youtube_feed_you_html(&html);
                        if found_name.is_none() {
                            found_name = n;
                        }
                        if found_avatar.is_none() {
                            found_avatar = a;
                        }
                    }
                    Err(err) => {
                        debug!(%err, "YouTube /feed/you fallback failed");
                    }
                }
            }

            let final_name = found_name.or_else(|| store.username(Platform::YouTube));
            let final_avatar = found_avatar.or_else(|| store.avatar_url(Platform::YouTube));
            info!(
                user = final_name.as_deref().unwrap_or(""),
                has_avatar = final_avatar.is_some(),
                "resolved YouTube profile"
            );
            (final_name, final_avatar)
        }
    }
}

pub fn parse_youtube_account_menu(resp: &Value) -> (Option<String>, Option<String>) {
    fn find_header(val: &Value) -> Option<&Value> {
        match val {
            Value::Object(map) => {
                if let Some(hdr) = map.get("activeAccountHeaderRenderer") {
                    return Some(hdr);
                }
                for child in map.values() {
                    if let Some(found) = find_header(child) {
                        return Some(found);
                    }
                }
                None
            }
            Value::Array(arr) => arr.iter().find_map(find_header),
            _ => None,
        }
    }

    let Some(header) = find_header(resp) else {
        return (None, None);
    };
    let name = header
        .get("accountName")
        .and_then(|v| {
            v.get("simpleText")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    v.get("runs").and_then(Value::as_array).map(|runs| {
                        runs.iter()
                            .filter_map(|r| r.get("text").and_then(Value::as_str))
                            .collect::<String>()
                    })
                })
        })
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let thumbs = header
        .pointer("/accountPhoto/thumbnails")
        .and_then(Value::as_array);
    let avatar = thumbs.and_then(|arr| {
        let best = arr
            .iter()
            .filter(|t| t.get("width").and_then(Value::as_u64).unwrap_or(0) >= 64)
            .min_by_key(|t| t.get("width").and_then(Value::as_u64).unwrap_or(u64::MAX))
            .or_else(|| arr.last());
        let raw = best?.get("url").and_then(Value::as_str)?.trim();
        if raw.is_empty() {
            None
        } else if raw.starts_with("//") {
            Some(format!("https:{raw}"))
        } else {
            Some(raw.to_owned())
        }
    });

    (name, avatar)
}

pub fn parse_youtube_feed_you_html(html: &str) -> (Option<String>, Option<String>) {
    let Some(json_str) = extract_yt_initial_data_json(html) else {
        return (None, None);
    };
    let Ok(val) = serde_json::from_str::<Value>(json_str) else {
        return (None, None);
    };
    parse_youtube_feed_you_data(&val)
}

fn extract_yt_initial_data_json(html: &str) -> Option<&str> {
    for marker in ["var ytInitialData = ", "window[\"ytInitialData\"] = "] {
        if let Some(pos) = html.find(marker) {
            let rest = &html[pos + marker.len()..];
            let trimmed = rest.trim_start();
            if trimmed.starts_with('{')
                && let Some(end) = trimmed.find(";</script>")
            {
                return Some(&trimmed[..end]);
            }
        }
    }
    None
}

pub fn parse_youtube_feed_you_data(val: &Value) -> (Option<String>, Option<String>) {
    fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
        match v {
            Value::Object(map) => {
                if let Some(found) = map.get(key) {
                    return Some(found);
                }
                for child in map.values() {
                    if let Some(found) = find_key(child, key) {
                        return Some(found);
                    }
                }
                None
            }
            Value::Array(arr) => arr.iter().find_map(|c| find_key(c, key)),
            _ => None,
        }
    }

    let (menu_name, menu_avatar) = parse_youtube_account_menu(val);

    let name = menu_name.or_else(|| {
        find_key(val, "pageHeaderViewModel")
            .and_then(|hdr| hdr.pointer("/title/dynamicTextViewModel/text/content"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                find_key(val, "c4TabbedHeaderRenderer")
                    .and_then(|hdr| hdr.get("title"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
    });

    let avatar = menu_avatar.or_else(|| {
        let thumbs = find_key(val, "topbarMenuButtonRenderer")
            .and_then(|btn| btn.pointer("/avatar/thumbnails"))
            .and_then(Value::as_array)?;
        let best = thumbs
            .iter()
            .filter(|t| t.get("width").and_then(Value::as_u64).unwrap_or(0) >= 64)
            .min_by_key(|t| t.get("width").and_then(Value::as_u64).unwrap_or(u64::MAX))
            .or_else(|| thumbs.last());
        let raw = best?.get("url").and_then(Value::as_str)?.trim();
        if raw.is_empty() {
            None
        } else if raw.starts_with("//") {
            Some(format!("https:{raw}"))
        } else {
            Some(raw.to_owned())
        }
    });

    (name, avatar)
}

fn cookie_matches_host(cookie: &StoredCookie, request_host_lower: &str) -> bool {
    let dom = cookie
        .domain
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if dom.is_empty() {
        return false;
    }
    if request_host_lower == dom {
        return true;
    }
    cookie.include_subdomains
        && request_host_lower
            .strip_suffix(&dom)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn download_and_decode_user_avatar(url: &str) -> Option<(u32, u32, Vec<u8>)> {
    if crate::stream::http::validate_public_url(url).is_err() {
        return None;
    }
    let bytes = crate::stream::http::get_bytes_with_fallback(url, &[]).ok()?;
    let decoded = crate::stream::http::decode_image_bounded(&bytes).ok()?;
    let rgba = decoded
        .resize_to_fill(64, 64, image::imageops::FilterType::Triangle)
        .to_rgba8();
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_youtube_account_menu_profile() {
        let json = json!({
            "actions": [{
                "openPopupAction": {
                    "popup": {
                        "multiPageMenuRenderer": {
                            "header": {
                                "activeAccountHeaderRenderer": {
                                    "accountName": { "simpleText": "Nihil" },
                                    "accountPhoto": {
                                        "thumbnails": [
                                            { "url": "//yt3.ggpht.com/s48.jpg", "width": 48, "height": 48 },
                                            { "url": "https://yt3.ggpht.com/s88.jpg", "width": 88, "height": 88 }
                                        ]
                                    }
                                }
                            }
                        }
                    }
                }
            }]
        });
        let (name, avatar) = parse_youtube_account_menu(&json);
        assert_eq!(name.as_deref(), Some("Nihil"));
        assert_eq!(avatar.as_deref(), Some("https://yt3.ggpht.com/s88.jpg"));
    }

    #[test]
    fn parses_youtube_feed_you_initial_data() {
        let html = r#"<html><script>var ytInitialData = {"topbar":{"desktopTopbarRenderer":{"topbarButtons":[{"topbarMenuButtonRenderer":{"avatar":{"thumbnails":[{"url":"https://yt3.ggpht.com/avatar88.jpg","width":88,"height":88}]}}}]}},"header":{"pageHeaderRenderer":{"content":{"pageHeaderViewModel":{"title":{"dynamicTextViewModel":{"text":{"content":"Nihil"}}}}}}}};</script></html>"#;
        let (name, avatar) = parse_youtube_feed_you_html(html);
        assert_eq!(name.as_deref(), Some("Nihil"));
        assert_eq!(
            avatar.as_deref(),
            Some("https://yt3.ggpht.com/avatar88.jpg")
        );
    }
}
