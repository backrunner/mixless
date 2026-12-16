//! Shared routing for metadata requests, model downloads, updates and downloader child processes.
//! Resolve on each operation so changing the system proxy needs no app restart.
use std::{io::Read, time::Duration};

const MAX_REDIRECTS: usize = 10;

pub fn proxy_for(url: &str) -> Result<Option<String>, String> {
    let url = url::Url::parse(url).map_err(|_| "Invalid network URL")?;
    if is_loopback(&url) {
        return Ok(None);
    }
    let host = url.host_str().ok_or("Missing network host")?;
    let env = |key: &str| std::env::var(key).ok().filter(|v| !v.is_empty());
    if env("no_proxy")
        .or_else(|| env("NO_PROXY"))
        .is_some_and(|list| list.split(',').any(|entry| bypass(host, entry.trim())))
    {
        return Ok(None);
    }
    // Explicit environment overrides remain useful for command-line launches.
    let scheme = url.scheme();
    if let Some(proxy) = env(&format!("{scheme}_proxy"))
        .or_else(|| env(&format!("{}_PROXY", scheme.to_ascii_uppercase())))
        .or_else(|| env("all_proxy"))
        .or_else(|| env("ALL_PROXY"))
    {
        return Ok(Some(proxy));
    }
    system_proxy(&url)
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn configure_proxy(
    builder: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>,
    url: &str,
) -> Result<ureq::config::ConfigBuilder<ureq::typestate::AgentScope>, String> {
    if let Some(proxy) = proxy_for(url)? {
        Ok(builder.proxy(Some(
            ureq::Proxy::new(&proxy.replace("socks5h://", "socks5://"))
                .map_err(|_| "The configured proxy is not supported")?,
        )))
    } else {
        Ok(builder.proxy(None))
    }
}

pub fn agent(url: &str, timeout: Duration) -> Result<ureq::Agent, String> {
    let builder = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false);
    Ok(configure_proxy(builder, url)?.build().into())
}

/// Streaming HTTP response backed by `mixless-net`'s proxy-aware transport.
pub struct Response(ureq::http::Response<ureq::Body>);

impl Response {
    pub fn status(&self) -> u16 {
        self.0.status().as_u16()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.0.headers().get(name).and_then(|v| v.to_str().ok())
    }

    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length")?.trim().parse::<u64>().ok()
    }

    pub fn into_reader(self) -> impl Read {
        self.0.into_body().into_reader()
    }

    pub fn read_to_vec(self, max_bytes: usize) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut reader = self.into_reader().take(max_bytes as u64 + 1);
        reader
            .read_to_end(&mut out)
            .map_err(|e| format!("Failed reading response body: {e}"))?;
        if out.len() > max_bytes {
            return Err("Response body exceeded maximum allowed size".into());
        }
        Ok(out)
    }
}

/// Issue a streaming GET request, resolving environment and macOS system proxy
/// rules (including PAC scripts and SOCKS5) independently on every redirect hop.
/// Uses connect, header and per-read idle timeouts instead of a global cap so
/// large model and installer downloads survive slow connections while stalled
/// sockets fail promptly.
pub fn open_get(
    url: &str,
    headers: &[(&str, &str)],
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<Response, String> {
    let mut current = url::Url::parse(url).map_err(|_| "Invalid network URL".to_string())?;
    if !matches!(current.scheme(), "http" | "https") {
        return Err(format!("Unsupported URL scheme: {}", current.scheme()));
    }
    let started_https = current.scheme() == "https";
    for _ in 0..=MAX_REDIRECTS {
        let builder = ureq::Agent::config_builder()
            .timeout_global(None)
            .timeout_connect(Some(connect_timeout))
            .timeout_send_request(Some(connect_timeout))
            .timeout_recv_response(Some(read_timeout.max(Duration::from_secs(30))))
            .timeout_per_read(Some(read_timeout))
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false);
        let agent: ureq::Agent = configure_proxy(builder, current.as_str())?.build().into();
        let mut request = agent.get(current.as_str());
        for &(name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.call().map_err(|e| e.to_string())?;
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| format!("Redirect ({status}) missing Location header"))?;
            let next = current
                .join(location)
                .map_err(|_| "Invalid redirect Location URL".to_string())?;
            if !matches!(next.scheme(), "http" | "https") {
                return Err(format!(
                    "Unsupported redirect URL scheme: {}",
                    next.scheme()
                ));
            }
            if started_https && next.scheme() != "https" {
                return Err("Refusing insecure redirect from HTTPS to HTTP".into());
            }
            current = next;
            continue;
        }
        return Ok(Response(response));
    }
    Err("Too many HTTP redirects".into())
}

fn bypass(host: &str, entry: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let entry = entry.to_ascii_lowercase();
    if entry == "*" || (entry == "<local>" && !host.contains('.')) {
        return true;
    }
    if let (Ok(net), Ok(ip)) = (
        entry.parse::<ipnet::IpNet>(),
        host.parse::<std::net::IpAddr>(),
    ) {
        return net.contains(&ip);
    }
    let domain = entry.trim_start_matches("*.").trim_start_matches('.');
    !domain.is_empty() && (host == domain || host.ends_with(&format!(".{domain}")))
}

#[cfg(not(target_os = "macos"))]
fn system_proxy(_url: &url::Url) -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
fn system_proxy(url: &url::Url) -> Result<Option<String>, String> {
    macos::resolve(url.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn status_errors_keep_retry_headers_and_response_body() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            connection
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = [0; 4096];
            assert!(connection.read(&mut request).unwrap() > 0);
            connection.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 17\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait").unwrap();
        });
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .build()
            .into();
        let response = agent.get(format!("http://{address}/")).call().unwrap();
        let HttpError::Status(429, response) = check_response(response).unwrap_err() else {
            panic!("expected rate limit status");
        };
        assert_eq!(response.headers().get("Retry-After").unwrap(), "17");
        assert_eq!(response.into_body().read_to_string().unwrap(), "wait");
        server.join().unwrap();
    }
    #[test]
    fn proxy_exceptions_respect_domain_boundaries_and_networks() {
        for (host, rule) in [
            ("music.youtube.com", "*.youtube.com"),
            ("youtube.com", ".youtube.com"),
            ("169.254.1.2", "169.254.0.0/16"),
            ("printer", "<local>"),
            ("example.com", "*"),
        ] {
            assert!(bypass(host, rule));
        }
        assert!(!bypass("notyoutube.com", ".youtube.com"));
        assert!(!bypass("youtube.com.evil.test", "youtube.com"));
        assert!(!bypass("10.0.0.1", "169.254.0.0/16"));
    }

    #[test]
    fn open_get_follows_redirects_preserves_range_and_bypasses_loopback_proxy() {
        use std::io::{Read, Write};
        assert_eq!(proxy_for("http://127.0.0.1:9999/model.onnx").unwrap(), None);
        assert_eq!(proxy_for("http://localhost:9999/model.onnx").unwrap(), None);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for step in 0..2 {
                let (mut connection, _) = listener.accept().unwrap();
                connection
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buf = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = connection.read(&mut buf).unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buf[..n]);
                }
                let text = String::from_utf8_lossy(&request);
                assert!(
                    text.to_ascii_lowercase().contains("range: bytes=3-"),
                    "step {step} missing Range header: {text}"
                );
                if step == 0 {
                    connection
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .unwrap();
                } else {
                    connection
                        .write_all(
                            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-6/7\r\nContent-Length: 4\r\nConnection: close\r\n\r\nload",
                        )
                        .unwrap();
                }
            }
        });

        let response = open_get(
            &format!("http://{address}/start"),
            &[("Range", "bytes=3-")],
            Duration::from_secs(5),
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(response.header("content-range"), Some("bytes 3-6/7"));
        assert_eq!(response.content_length(), Some(4));
        assert_eq!(response.read_to_vec(16).unwrap(), b"load");
        server.join().unwrap();
    }
}

/// Preserve HTTP headers for rate-limit handling; ureq 3's status-only errors
/// otherwise discard Retry-After along with the response.
#[derive(Debug)]
pub enum HttpError {
    Transport(ureq::Error),
    Status(u16, Box<ureq::http::Response<ureq::Body>>),
}
impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(e) => e.fmt(f),
            Self::Status(status, _) => write!(f, "HTTP status {status}"),
        }
    }
}
impl std::error::Error for HttpError {}

pub fn check_response(
    response: ureq::http::Response<ureq::Body>,
) -> Result<ureq::http::Response<ureq::Body>, HttpError> {
    let status = response.status();
    if status.is_client_error() || status.is_server_error() {
        Err(HttpError::Status(status.as_u16(), Box::new(response)))
    } else {
        Ok(response)
    }
}
