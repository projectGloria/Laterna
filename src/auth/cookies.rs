//! Cookie formatting, Netscape cookie-jar export, RAII temp file, and YouTube SAPISIDHASH.

use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha1::{Digest, Sha1};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// A single HTTP cookie captured from WebView2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredCookie {
    pub domain: String,
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub expires: i64,
    pub name: String,
    pub value: String,
}

/// Returns `true` if `cookie` is expired at `now_unix_secs` (`expires == 0` means session cookie).
pub fn is_expired(cookie: &StoredCookie, now_unix_secs: i64) -> bool {
    cookie.expires > 0 && cookie.expires <= now_unix_secs
}

fn has_ctl_or_tab(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == b'\t' || b == 0)
}

/// Formats cookies as an HTTP `Cookie` request header value (`name=value; ...`),
/// deduplicating by cookie name and skipping empty names or delimiter-injected entries.
pub fn to_cookie_header(cookies: &[StoredCookie]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = String::new();
    for c in cookies {
        if c.name.is_empty()
            || c.name.contains(';')
            || has_ctl_or_tab(&c.name)
            || has_ctl_or_tab(&c.value)
            || !seen.insert(c.name.as_str())
        {
            continue;
        }
        if !out.is_empty() {
            out.push_str("; ");
        }
        out.push_str(&c.name);
        out.push('=');
        out.push_str(&c.value);
    }
    out
}

/// Removes orphaned `laterna_cookies_*` temp files left behind by prior crashes/aborts.
pub fn cleanup_stale_temp_files() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("laterna_cookies_")
            && name.ends_with(".txt")
            // Another Laterna may be running and have handed this file to yt-dlp right now.
            && !temp_file_pid(&name).is_some_and(process_is_running)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The process ID in `laterna_cookies_<platform>_<pid>_<seq>.txt`.
fn temp_file_pid(name: &str) -> Option<u32> {
    let stem = name.strip_suffix(".txt")?;
    let mut parts = stem.rsplit('_');
    parts.next()?.parse::<u64>().ok()?;
    parts.next()?.parse().ok()
}

fn process_is_running(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    if pid == std::process::id() {
        return true;
    }
    // SAFETY: plain Win32 calls; the handle is checked before use and closed exactly once.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let running =
            GetExitCodeProcess(handle, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(handle);
        running
    }
}

/// Formats cookies in Netscape HTTP Cookie File format for `yt-dlp --cookies`.
pub fn to_netscape_jar(cookies: &[StoredCookie]) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        if c.name.is_empty()
            || c.domain.is_empty()
            || has_ctl_or_tab(&c.domain)
            || has_ctl_or_tab(&c.path)
            || has_ctl_or_tab(&c.name)
            || has_ctl_or_tab(&c.value)
        {
            continue;
        }
        let domain = if c.include_subdomains && !c.domain.starts_with('.') {
            format!(".{}", c.domain)
        } else {
            c.domain.clone()
        };
        let subdomains = if c.include_subdomains || domain.starts_with('.') {
            "TRUE"
        } else {
            "FALSE"
        };
        let path = if c.path.is_empty() { "/" } else { &c.path };
        let secure = if c.secure { "TRUE" } else { "FALSE" };
        let expires = if c.expires > 0 { c.expires } else { 0 };
        let _ = writeln!(
            out,
            "{domain}\t{subdomains}\t{path}\t{secure}\t{expires}\t{}\t{}",
            c.name, c.value
        );
    }
    out
}

/// Computes YouTube's `SAPISIDHASH` authorization header value.
#[cfg(test)]
pub fn youtube_sapisidhash(sapisid: &str, origin: &str, timestamp_secs: u64) -> String {
    youtube_scheme_hash("SAPISIDHASH", sapisid, origin, timestamp_secs)
}

/// Builds the full space-separated YouTube `Authorization` header across available SAPISID cookies.
pub fn youtube_auth_header(
    sapisid: Option<&str>,
    sapisid1p: Option<&str>,
    sapisid3p: Option<&str>,
    origin: &str,
    timestamp_secs: u64,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(s) = sapisid.filter(|v| !v.is_empty()) {
        parts.push(youtube_scheme_hash(
            "SAPISIDHASH",
            s,
            origin,
            timestamp_secs,
        ));
    }
    if let Some(s) = sapisid1p.filter(|v| !v.is_empty()) {
        parts.push(youtube_scheme_hash(
            "SAPISID1PHASH",
            s,
            origin,
            timestamp_secs,
        ));
    }
    if let Some(s) = sapisid3p.filter(|v| !v.is_empty()) {
        parts.push(youtube_scheme_hash(
            "SAPISID3PHASH",
            s,
            origin,
            timestamp_secs,
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn youtube_scheme_hash(scheme: &str, sapisid: &str, origin: &str, timestamp_secs: u64) -> String {
    let mut hasher = Sha1::new();
    hasher.update(timestamp_secs.to_string().as_bytes());
    hasher.update(b" ");
    hasher.update(sapisid.as_bytes());
    hasher.update(b" ");
    hasher.update(origin.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(40);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    format!("{scheme} {timestamp_secs}_{hex}")
}

/// RAII temporary Netscape cookie jar file that removes itself on drop.
pub struct TempCookieFile {
    path: PathBuf,
}

impl TempCookieFile {
    /// Writes `cookies` to a unique temporary file in `%TEMP%`.
    pub fn write(platform_tag: &str, cookies: &[StoredCookie]) -> Result<Self, String> {
        use std::io::Write as _;
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let rand_tag: u64 = rand::random();
        let path = std::env::temp_dir().join(format!(
            "laterna_cookies_{platform_tag}_{pid}_{seq}_{rand_tag:016x}.txt"
        ));
        let content = to_netscape_jar(cookies);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|err| format!("could not create temp cookie file: {err}"))?;
        if let Err(err) = file.write_all(content.as_bytes()) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(format!("could not write temp cookie file: {err}"));
        }
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCookieFile {
    fn drop(&mut self) {
        if let Ok(meta) = std::fs::metadata(&self.path)
            && let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&self.path)
        {
            use std::io::Write as _;
            let zeros = vec![0u8; (meta.len() as usize).min(64 * 1024)];
            let _ = f.write_all(&zeros);
            let _ = f.flush();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_cleanup_keeps_files_of_running_processes() {
        assert_eq!(
            temp_file_pid("laterna_cookies_twitch_1234_7.txt"),
            Some(1234)
        );
        assert_eq!(temp_file_pid("laterna_cookies_youtube_99_1.txt"), Some(99));
        assert_eq!(temp_file_pid("laterna_cookies_.txt"), None);
        assert!(process_is_running(std::process::id()));
    }

    fn sample_cookies() -> Vec<StoredCookie> {
        vec![
            StoredCookie {
                domain: ".twitch.tv".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                expires: 1_900_000_000,
                name: "auth-token".into(),
                value: "tok123".into(),
            },
            StoredCookie {
                domain: "www.twitch.tv".into(),
                include_subdomains: false,
                path: "/".into(),
                secure: false,
                expires: 0,
                name: "login".into(),
                value: "nihil".into(),
            },
        ]
    }

    #[test]
    fn formats_cookie_header() {
        let header = to_cookie_header(&sample_cookies());
        assert_eq!(header, "auth-token=tok123; login=nihil");
    }

    #[test]
    fn formats_netscape_jar() {
        let jar = to_netscape_jar(&sample_cookies());
        let lines: Vec<&str> = jar.lines().collect();
        assert_eq!(lines[0], "# Netscape HTTP Cookie File");
        assert_eq!(
            lines[1],
            ".twitch.tv\tTRUE\t/\tTRUE\t1900000000\tauth-token\ttok123"
        );
        assert_eq!(lines[2], "www.twitch.tv\tFALSE\t/\tFALSE\t0\tlogin\tnihil");
    }

    #[test]
    fn computes_youtube_sapisidhash() {
        // Known vector: sha1("1700000000 abc https://www.youtube.com")
        let h = youtube_sapisidhash("abc", "https://www.youtube.com", 1_700_000_000);
        assert!(h.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(h.len(), "SAPISIDHASH 1700000000_".len() + 40);

        let Some(multi) = youtube_auth_header(
            Some("a"),
            Some("b"),
            Some("c"),
            "https://www.youtube.com",
            1_700_000_000,
        ) else {
            panic!("should build multi-scheme header");
        };
        assert!(multi.contains("SAPISIDHASH "));
        assert!(multi.contains("SAPISID1PHASH "));
        assert!(multi.contains("SAPISID3PHASH "));
    }

    #[test]
    fn temp_cookie_file_cleans_up_on_drop() {
        let path = {
            let guard = TempCookieFile::write("test", &sample_cookies())
                .unwrap_or_else(|e| panic!("write temp jar: {e}"));
            assert!(guard.path().is_file());
            guard.path().to_path_buf()
        };
        assert!(!path.exists());
    }

    #[test]
    fn strips_injected_delimiters_from_cookies() {
        let dirty = vec![
            StoredCookie {
                domain: ".example.com".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                expires: 0,
                name: "bad\r\nname".into(),
                value: "1".into(),
            },
            StoredCookie {
                domain: ".example.com".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                expires: 0,
                name: "ok".into(),
                value: "val\t2".into(),
            },
            StoredCookie {
                domain: ".example.com".into(),
                include_subdomains: true,
                path: "/".into(),
                secure: true,
                expires: 0,
                name: "clean".into(),
                value: "yes".into(),
            },
        ];
        assert_eq!(to_cookie_header(&dirty), "clean=yes");
        let jar = to_netscape_jar(&dirty);
        assert!(jar.contains("clean\tyes"));
        assert!(!jar.contains("bad"));
        assert!(!jar.contains("val\t2"));
    }
}
