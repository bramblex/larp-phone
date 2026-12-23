use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Routing configuration for a VirtualHost (`http://<virtual_host>/`).
#[derive(Clone, Debug)]
pub struct VirtualHostConfig {
    /// Target hostname intercepted by PAC (e.g. `my-app.larpphone.local`, `os.larpphone.local`, `manager.larpphone.local`).
    pub virtual_host: String,
    /// Optional local static asset directory served at `http://<virtual_host>/`.
    pub static_dir: Option<PathBuf>,
    /// Optional loopback backend port (`127.0.0.1:<port>`) to reverse-proxy HTTP + WebSocket requests.
    pub backend_port: Option<u16>,
    /// In hybrid mode (`static_dir` + `backend_port`), forward only paths matching this prefix (e.g. `"/api"`).
    /// Empty string forwards all requests to the backend.
    pub api_prefix: String,
    /// Optional upstream proxy configured by user (e.g. `http://127.0.0.1:7890` or `socks5://127.0.0.1:7890`).
    pub upstream_proxy: String,
}

/// Running loopback VirtualHost HTTP/WebSocket reverse proxy & PAC script server.
pub struct VirtualHostRouter {
    port: u16,
    virtual_host: String,
    shutdown: Arc<AtomicBool>,
}

impl VirtualHostRouter {
    pub fn start(cfg: VirtualHostConfig) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let virtual_host = cfg.virtual_host.trim().to_ascii_lowercase();
        let shared_cfg = Arc::new(VirtualHostConfig {
            virtual_host: virtual_host.clone(),
            ..cfg
        });

        std::thread::Builder::new()
            .name(format!("vhost-router-{port}"))
            .spawn(move || {
                while !shutdown_bg.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let cfg_conn = Arc::clone(&shared_cfg);
                            std::thread::spawn(move || {
                                let _ = handle_connection(stream, port, &cfg_conn);
                            });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(8));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            port,
            virtual_host,
            shutdown,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn pac_url(&self) -> String {
        format!("http://127.0.0.1:{}/__larp_proxy.pac", self.port)
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.virtual_host)
    }

    pub fn virtual_host(&self) -> &str {
        &self.virtual_host
    }
}

impl Drop for VirtualHostRouter {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

/// Converts a user proxy setting (`http://127.0.0.1:7890`, `socks5://127.0.0.1:7890`, `127.0.0.1:7890`)
/// into a valid PAC return directive.
pub fn format_pac_upstream(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "DIRECT".to_string();
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("socks5://")
        .or_else(|| lower.strip_prefix("socks5h://"))
        .or_else(|| lower.strip_prefix("socks://"))
    {
        let hostport = rest.trim_end_matches('/');
        return format!("SOCKS5 {hostport}; DIRECT");
    }
    if let Some(rest) = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
    {
        let hostport = rest.trim_end_matches('/');
        return format!("PROXY {hostport}; DIRECT");
    }
    format!("PROXY {}; DIRECT", trimmed.trim_end_matches('/'))
}

pub fn build_pac_script(virtual_host: &str, router_port: u16, upstream_proxy: &str) -> String {
    let fallback = format_pac_upstream(upstream_proxy);
    let vhost_escaped = virtual_host.replace('\\', "\\\\").replace('"', "\\\"");
    let fb_escaped = fallback.replace('\\', "\\\\").replace('"', "\\\"");
    format!(
        "function FindProxyForURL(url, host) {{\n  if (host && host.toLowerCase() === \"{vhost_escaped}\") return \"PROXY 127.0.0.1:{router_port}\";\n  return \"{fb_escaped}\";\n}}\n"
    )
}

fn handle_connection(stream: TcpStream, router_port: u16, cfg: &VirtualHostConfig) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let req_line_trimmed = req_line.trim_end_matches(['\r', '\n']);
    let mut parts = req_line_trimmed.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let raw_target = parts.next().unwrap_or("/").to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();

    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    // Extract normalized origin-form path + query (strip `http://<host>` from proxy requests).
    let origin_target = extract_origin_target(&raw_target);
    let path_only = origin_target
        .split_once('?')
        .map(|(p, _)| p)
        .unwrap_or(&origin_target);

    let mut writer = stream;

    // 1. PAC endpoint
    if path_only == "/__larp_proxy.pac" {
        let pac = build_pac_script(&cfg.virtual_host, router_port, &cfg.upstream_proxy);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ns-proxy-autoconfig\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            pac.len()
        );
        writer.write_all(resp.as_bytes())?;
        writer.write_all(pac.as_bytes())?;
        return Ok(());
    }

    // 2. Reject CONNECT tunnels (VirtualHost uses plain HTTP + Secure Context flag)
    if method.eq_ignore_ascii_case("CONNECT") {
        let body = b"CONNECT not supported on local VirtualHost router";
        let resp = format!(
            "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        writer.write_all(resp.as_bytes())?;
        writer.write_all(body)?;
        return Ok(());
    }

    // 3. Decide backend proxy vs static file serving
    let use_backend = match (cfg.backend_port, cfg.static_dir.as_ref()) {
        (Some(_), None) => true,
        (Some(_), Some(_)) => {
            if cfg.api_prefix.trim().is_empty() {
                true
            } else {
                path_only.starts_with(cfg.api_prefix.trim())
            }
        }
        (None, _) => false,
    };

    if use_backend {
        let backend_port = cfg.backend_port.unwrap();
        proxy_to_backend(
            &method,
            &origin_target,
            &version,
            &headers,
            reader,
            writer,
            backend_port,
        )
    } else if let Some(ref static_dir) = cfg.static_dir {
        serve_static_file(&method, path_only, &headers, static_dir, &mut writer)
    } else {
        let body = b"No static_dir or backend configured for VirtualHost";
        let resp = format!(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        writer.write_all(resp.as_bytes())?;
        writer.write_all(body)?;
        Ok(())
    }
}

fn extract_origin_target(raw_target: &str) -> String {
    if raw_target.starts_with("http://") || raw_target.starts_with("https://") {
        if let Some(after_scheme) = raw_target.split_once("://").map(|(_, r)| r) {
            if let Some(slash_idx) = after_scheme.find('/') {
                return after_scheme[slash_idx..].to_string();
            }
            return "/".to_string();
        }
    }
    if raw_target.is_empty() {
        "/".to_string()
    } else if raw_target.starts_with('/') {
        raw_target.to_string()
    } else {
        format!("/{raw_target}")
    }
}

fn proxy_to_backend(
    method: &str,
    origin_target: &str,
    version: &str,
    headers: &[(String, String)],
    mut client_reader: BufReader<TcpStream>,
    mut client_writer: TcpStream,
    backend_port: u16,
) -> io::Result<()> {
    let mut upstream = match TcpStream::connect_timeout(
        &format!("127.0.0.1:{backend_port}").parse().unwrap(),
        Duration::from_secs(5),
    ) {
        Ok(s) => s,
        Err(err) => {
            let body = format!("Vice Phone VirtualHost: backend on 127.0.0.1:{backend_port} unreachable ({err})");
            let resp = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            client_writer.write_all(resp.as_bytes())?;
            client_writer.write_all(body.as_bytes())?;
            return Ok(());
        }
    };
    let _ = upstream.set_nodelay(true);

    let is_upgrade = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && !v.trim().is_empty());
    let content_length: Option<u64> = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok());

    let mut head = format!("{method} {origin_target} {version}\r\n");
    let mut saw_connection = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("proxy-connection") || k.eq_ignore_ascii_case("proxy-authorization") {
            continue;
        }
        if k.eq_ignore_ascii_case("connection") {
            saw_connection = true;
            if is_upgrade {
                head.push_str(&format!("{k}: {v}\r\n"));
            } else {
                head.push_str("Connection: close\r\n");
            }
            continue;
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !saw_connection && !is_upgrade {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    upstream.write_all(head.as_bytes())?;

    if is_upgrade {
        // Full bidirectional tunnel for WebSocket (`Upgrade: websocket`).
        let _ = client_writer.set_read_timeout(None);
        let _ = client_writer.set_write_timeout(None);
        let _ = upstream.set_read_timeout(None);
        let _ = upstream.set_write_timeout(None);

        let mut upstream_w = upstream.try_clone()?;
        let mut client_w = client_writer.try_clone()?;

        let c2u = std::thread::spawn(move || {
            let _ = io::copy(&mut client_reader, &mut upstream_w);
            let _ = upstream_w.shutdown(std::net::Shutdown::Write);
        });
        let _ = io::copy(&mut upstream, &mut client_w);
        let _ = client_w.shutdown(std::net::Shutdown::Write);
        let _ = c2u.join();
        return Ok(());
    }

    // Stream request body (supports large .lpa uploads up to 256 MiB via Content-Length)
    if let Some(len) = content_length {
        if len > 0 {
            let mut limited = (&mut client_reader).take(len);
            io::copy(&mut limited, &mut upstream)?;
        }
    }
    let _ = upstream.flush();

    // Stream response back to WebView2 client verbatim
    let _ = upstream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = io::copy(&mut upstream, &mut client_writer);
    let _ = client_writer.flush();
    Ok(())
}

fn serve_static_file(
    method: &str,
    path_only: &str,
    headers: &[(String, String)],
    static_dir: &Path,
    writer: &mut TcpStream,
) -> io::Result<()> {
    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
        let resp = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        writer.write_all(resp.as_bytes())?;
        return Ok(());
    }

    let decoded = percent_decode(path_only);
    let rel = decoded.trim_start_matches('/');
    let mut candidate = PathBuf::from(static_dir);
    if rel.is_empty() {
        candidate.push("index.html");
    } else {
        for comp in Path::new(rel).components() {
            match comp {
                Component::Normal(s) => candidate.push(s),
                Component::CurDir => {}
                _ => {
                    let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    writer.write_all(resp.as_bytes())?;
                    return Ok(());
                }
            }
        }
        if candidate.is_dir() {
            candidate.push("index.html");
        }
    }

    let Ok(canon_root) = fs::canonicalize(static_dir) else {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        writer.write_all(resp.as_bytes())?;
        return Ok(());
    };
    let Ok(canon_file) = fs::canonicalize(&candidate) else {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        writer.write_all(resp.as_bytes())?;
        return Ok(());
    };
    if !canon_file.starts_with(&canon_root) || !canon_file.is_file() {
        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        writer.write_all(resp.as_bytes())?;
        return Ok(());
    }

    let mut file = File::open(&canon_file)?;
    let total_len = file.metadata()?.len();
    let mime = guess_mime(&canon_file);
    let range_hdr = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("range"))
        .map(|(_, v)| v.as_str());

    if let Some(range_raw) = range_hdr {
        if let Some((start, end)) = parse_byte_range(range_raw, total_len) {
            let chunk_len = end - start + 1;
            let resp = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total_len}\r\nContent-Length: {chunk_len}\r\nConnection: close\r\n\r\n"
            );
            writer.write_all(resp.as_bytes())?;
            if !method.eq_ignore_ascii_case("HEAD") {
                file.seek(SeekFrom::Start(start))?;
                let mut limited = file.take(chunk_len);
                io::copy(&mut limited, writer)?;
            }
            return Ok(());
        }
    }

    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nAccept-Ranges: bytes\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n"
    );
    writer.write_all(resp.as_bytes())?;
    if !method.eq_ignore_ascii_case("HEAD") {
        io::copy(&mut file, writer)?;
    }
    Ok(())
}

fn parse_byte_range(raw: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = raw.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (s_str, e_str) = first.split_once('-')?;
    if s_str.is_empty() {
        let suffix: u64 = e_str.trim().parse().ok()?;
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else {
        let start: u64 = s_str.trim().parse().ok()?;
        if start >= total {
            return None;
        }
        let end = if e_str.trim().is_empty() {
            total - 1
        } else {
            e_str.trim().parse::<u64>().ok()?.min(total - 1)
        };
        if start <= end {
            Some((start, end))
        } else {
            None
        }
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("wasm") => "application/wasm",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn http_get(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect router");
        s.write_all(req.as_bytes()).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        resp
    }

    #[test]
    fn pac_formats_direct_http_and_socks5() {
        assert_eq!(format_pac_upstream(""), "DIRECT");
        assert_eq!(format_pac_upstream("http://127.0.0.1:7890"), "PROXY 127.0.0.1:7890; DIRECT");
        assert_eq!(format_pac_upstream("socks5://127.0.0.1:7891"), "SOCKS5 127.0.0.1:7891; DIRECT");
        let pac = build_pac_script("demo.larpphone.local", 55123, "http://127.0.0.1:7890");
        assert!(pac.contains("demo.larpphone.local"));
        assert!(pac.contains("PROXY 127.0.0.1:55123"));
        assert!(pac.contains("PROXY 127.0.0.1:7890; DIRECT"));
    }

    #[test]
    fn router_serves_static_and_range_requests() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp_vhost_static_{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.html"), b"0123456789abcdef").unwrap();

        let router = VirtualHostRouter::start(VirtualHostConfig {
            virtual_host: "notes.larpphone.local".into(),
            static_dir: Some(dir.clone()),
            backend_port: None,
            api_prefix: String::new(),
            upstream_proxy: String::new(),
        })
        .unwrap();

        let pac_resp = http_get(router.port(), "GET /__larp_proxy.pac HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(pac_resp.contains("200 OK"));
        assert!(pac_resp.contains("notes.larpphone.local"));

        let full = http_get(
            router.port(),
            "GET http://notes.larpphone.local/ HTTP/1.1\r\nHost: notes.larpphone.local\r\n\r\n",
        );
        assert!(full.contains("200 OK"));
        assert!(full.ends_with("0123456789abcdef"));

        let ranged = http_get(
            router.port(),
            "GET http://notes.larpphone.local/index.html HTTP/1.1\r\nHost: notes.larpphone.local\r\nRange: bytes=4-9\r\n\r\n",
        );
        assert!(ranged.contains("206 Partial Content"));
        assert!(ranged.contains("Content-Range: bytes 4-9/16"));
        assert!(ranged.ends_with("456789"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn router_proxies_backend_http_and_hybrid_static() {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("larp_vhost_hybrid_{nonce}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.html"), b"<h1>Static Frontend</h1>").unwrap();

        // Tiny mock backend server
        let backend_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let backend_port = backend_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = backend_listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let body = r#"{"ok":true,"from":"backend"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let router = VirtualHostRouter::start(VirtualHostConfig {
            virtual_host: "hybrid.larpphone.local".into(),
            static_dir: Some(dir.clone()),
            backend_port: Some(backend_port),
            api_prefix: "/api".into(),
            upstream_proxy: String::new(),
        })
        .unwrap();

        let page = http_get(
            router.port(),
            "GET http://hybrid.larpphone.local/ HTTP/1.1\r\nHost: hybrid.larpphone.local\r\n\r\n",
        );
        assert!(page.contains("<h1>Static Frontend</h1>"));

        let api = http_get(
            router.port(),
            "GET http://hybrid.larpphone.local/api/ping HTTP/1.1\r\nHost: hybrid.larpphone.local\r\n\r\n",
        );
        assert!(api.contains(r#""from":"backend""#));

        let _ = fs::remove_dir_all(&dir);
    }
}
