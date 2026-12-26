//! Pooled HTTP client helpers for Innertube API calls, thumbnails, and the local proxy.

use std::io::{Read, Write};
use std::net::{IpAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use ureq::config::IpFamily;

pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

fn ipv4_only() -> bool {
    crate::config::environment("LATERNA_IPV4_ONLY").is_some_and(|v| !v.is_empty() && v != "0")
}

fn ip_family() -> IpFamily {
    if ipv4_only() {
        IpFamily::Ipv4Only
    } else {
        IpFamily::Any
    }
}

/// Returns true if `ip` is loopback, private, link-local, CGNAT, unspecified, multicast, or
/// documentation/broadcast (including IPv4-mapped IPv6 addresses).
pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let is_cgnat = a == 100 && (64..=127).contains(&b);
            let is_this_net = a == 0;
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || is_cgnat
                || is_this_net
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ip(IpAddr::V4(v4));
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg0 & 0xfe00 == 0xfc00) // ULA fc00::/7
                || (seg0 & 0xffc0 == 0xfe80) // link-local fe80::/10
        }
    }
}

/// Checks whether a parsed URL targets localhost, internal names, or resolves to a disallowed IP.
pub fn is_disallowed_url_host(u: &url::Url, resolve_dns: bool) -> bool {
    let Some(host) = u.host_str() else {
        return true;
    };
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "0.0.0.0"
    {
        return true;
    }
    let ip_str = lower.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = ip_str.parse::<IpAddr>() {
        return is_disallowed_ip(ip);
    }
    if resolve_dns {
        let port = u.port_or_known_default().unwrap_or(80);
        if let Ok(addrs) = (lower.as_str(), port).to_socket_addrs() {
            for addr in addrs {
                if is_disallowed_ip(addr.ip()) {
                    return true;
                }
            }
        }
    }
    false
}

/// Validates that `raw` is an `http`/`https` URL pointing to a public host (checking resolved IPs).
pub fn validate_public_url(raw: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw).map_err(|err| format!("invalid URL: {err}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("unsupported URL scheme: {}", parsed.scheme()));
    }
    if is_disallowed_url_host(&parsed, !cfg!(test)) {
        return Err("URL host is not allowed".into());
    }
    Ok(parsed)
}

pub fn api_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .ip_family(ip_family())
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(BROWSER_UA)
            .build()
            .new_agent()
    })
}

pub fn proxy_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .ip_family(ip_family())
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(10)))
            .timeout_per_read(Some(Duration::from_secs(15)))
            .build()
            .new_agent()
    })
}

fn origin_key(u: &url::Url) -> (String, String, Option<u16>) {
    (
        u.scheme().to_ascii_lowercase(),
        u.host_str().unwrap_or("").to_ascii_lowercase(),
        u.port_or_known_default(),
    )
}

fn is_sensitive_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization")
}

/// Executes a GET request following up to `MAX_REDIRECTS` hops, validating every target with
/// `validate_public_url` and stripping `Cookie`/`Authorization` on cross-origin redirects.
pub fn get_validated(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let mut current = validate_public_url(url)?;
    let initial_origin = origin_key(&current);
    for _ in 0..=MAX_REDIRECTS {
        let same_origin = origin_key(&current) == initial_origin;
        let mut req = agent.get(current.as_str());
        for (k, v) in headers {
            if !same_origin && is_sensitive_header(k) {
                continue;
            }
            req = req.header(*k, *v);
        }
        let resp = req.call().map_err(|err| format!("GET {current}: {err}"))?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = resp.headers().get("location").and_then(|v| v.to_str().ok())
        {
            let next = current
                .join(location)
                .map_err(|err| format!("bad redirect {location}: {err}"))?;
            current = validate_public_url(next.as_str())?;
            continue;
        }
        return Ok(resp);
    }
    Err(format!("too many redirects for {url}"))
}

pub fn get_bytes(url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut resp = get_validated(api_agent(), url, headers)?;
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    resp.body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .reader()
        .read_to_end(&mut buf)
        .map_err(|err| format!("GET {url} body: {err}"))?;
    if status >= 400 {
        return Err(format!("HTTP {status} for {url}"));
    }
    Ok(buf)
}

/// Fetches up to `max_bytes` from `url` with a short 4-second timeout (used by thumbnailer so
/// app shutdown never stalls for 15s on a slow storyboard fetch).
pub fn get_bytes_short(url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
    static SHORT_AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = SHORT_AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .ip_family(ip_family())
            .timeout_global(Some(Duration::from_secs(4)))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(BROWSER_UA)
            .build()
            .new_agent()
    });
    let mut resp = get_validated(agent, url, &[])?;
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    resp.body_mut()
        .with_config()
        .limit(max_bytes)
        .reader()
        .read_to_end(&mut buf)
        .map_err(|err| format!("GET {url} body: {err}"))?;
    if status >= 400 {
        return Err(format!("HTTP {status} for {url}"));
    }
    Ok(buf)
}

pub fn get_text(url: &str) -> Result<String, String> {
    let bytes = get_bytes(url, &[])?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Decodes an untrusted image with strict dimension and allocation limits.
pub fn decode_image_bounded(bytes: &[u8]) -> Result<image::DynamicImage, image::ImageError> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    reader.decode()
}

fn system_curl_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("curl.exe")
}

fn escape_curl_config_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\r' | '\n' | '\0') {
            continue;
        }
        if matches!(ch, '\\' | '"') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Fetches a URL using `ureq`, falling back to Windows' built-in `curl.exe` (Schannel TLS)
/// when `ureq` (rustls) is rejected (e.g. Cloudflare 403 on Kick or TLS-fingerprinted sites).
pub fn get_bytes_with_fallback(url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let ureq_err = match get_bytes(url, headers) {
        Ok(bytes) => return Ok(bytes),
        Err(err) => err,
    };
    if validate_public_url(url).is_err() {
        return Err(ureq_err);
    }
    let has_sensitive = headers.iter().any(|(k, _)| is_sensitive_header(k));
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    use std::os::windows::process::CommandExt;
    let mut cmd = std::process::Command::new(system_curl_path());
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "-sS",
            "-f",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--max-filesize",
            "67108864",
            "--max-time",
            "12",
            "-A",
            BROWSER_UA,
        ]);
    if !has_sensitive {
        cmd.arg("-L");
    }
    cmd.args(["--config", "-", "--"]).arg(url);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return Err(ureq_err),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let mut cfg = String::new();
        for (k, v) in headers {
            let k_clean = escape_curl_config_value(k);
            let v_clean = escape_curl_config_value(v);
            cfg.push_str("header = \"");
            cfg.push_str(&k_clean);
            cfg.push_str(": ");
            cfg.push_str(&v_clean);
            cfg.push_str("\"\n");
        }
        let _ = stdin.write_all(cfg.as_bytes());
    }
    if let Ok(output) = child.wait_with_output()
        && output.status.success()
        && !output.stdout.is_empty()
    {
        return Ok(output.stdout);
    }
    Err(ureq_err)
}

pub fn get_text_with_fallback(url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let bytes = get_bytes_with_fallback(url, headers)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn post_json(url: &str, body: &Value, headers: &[(&str, &str)]) -> Result<Value, String> {
    let payload = serde_json::to_vec(body).map_err(|err| format!("serialize JSON: {err}"))?;
    let mut req = api_agent()
        .post(url)
        .header("Content-Type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req
        .send(payload)
        .map_err(|err| format!("POST {url}: {err}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|err| format!("POST {url} body: {err}"))?;
    if status >= 400 {
        let preview: String = text.chars().take(300).collect();
        return Err(format!("HTTP {status}: {preview}"));
    }
    serde_json::from_str(&text).map_err(|err| format!("invalid JSON from {url}: {err}"))
}

/// Posts raw bytes with custom `Content-Type` and headers, returning the HTTP status code.
pub fn post_raw_with_headers(
    url: &str,
    body: &[u8],
    content_type: &str,
    headers: &[(&str, &str)],
) -> Result<u16, String> {
    let mut req = api_agent().post(url).header("Content-Type", content_type);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send(body).map_err(|err| format!("POST {url}: {err}"))?;
    Ok(resp.status().as_u16())
}

pub fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .map(|chunk| if chunk == "+" { "%20" } else { chunk })
        .collect()
}

pub fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_round_trip() {
        let raw = "English (original)";
        let enc = urlencode(raw);
        assert_eq!(urldecode(&enc), raw);
    }

    #[test]
    fn urldecode_preserves_plus_and_equals() {
        assert_eq!(urldecode("abc+def=="), "abc+def==");
        assert_eq!(urldecode("a%2Bb%3Dc%26d"), "a+b=c&d");
        assert_eq!(urldecode("%E2%9C%93"), "✓");
    }

    #[test]
    fn disallowed_ips_and_hosts() {
        use std::net::{Ipv4Addr, Ipv6Addr};
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
        assert!(is_disallowed_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_disallowed_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap_or(Ipv6Addr::LOCALHOST)
        )));
        assert!(!is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));

        assert!(validate_public_url("http://localhost./test").is_err());
        assert!(validate_public_url("http://127.0.0.1:8080/a").is_err());
        assert!(validate_public_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_public_url("https://example.com/video.mp4").is_ok());
    }
}
