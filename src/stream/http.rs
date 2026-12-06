//! Pooled HTTP client helpers for Innertube API calls, thumbnails, and the local proxy.

use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;
use ureq::config::IpFamily;

pub const BROWSER_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

fn ipv4_only() -> bool {
    std::env::var_os("LATERNA_IPV4_ONLY").is_some_and(|v| !v.is_empty() && v != "0")
}

fn ip_family() -> IpFamily {
    if ipv4_only() {
        IpFamily::Ipv4Only
    } else {
        IpFamily::Any
    }
}

pub fn api_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .ip_family(ip_family())
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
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
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(8)))
            .timeout_recv_body(Some(Duration::from_secs(30)))
            .build()
            .new_agent()
    })
}

pub fn get_bytes(url: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>, String> {
    let mut req = api_agent().get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.call().map_err(|err| format!("GET {url}: {err}"))?;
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

pub fn get_text(url: &str) -> Result<String, String> {
    let bytes = get_bytes(url, &[])?;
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
    let mut resp = req.send(payload).map_err(|err| format!("POST {url}: {err}"))?;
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

pub fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

pub fn urldecode(s: &str) -> String {
    url::form_urlencoded::parse(s.as_bytes())
        .map(|(k, v)| {
            if v.is_empty() {
                k.into_owned()
            } else {
                format!("{k}={v}")
            }
        })
        .collect::<Vec<_>>()
        .join("&")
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
}
