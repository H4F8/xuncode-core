//! Local loopback HTTP proxy relay backed by Tokio.
//!
//! Dart's `HttpClient` only understands HTTP proxies, so for SOCKS5 proxies
//! the app runs this relay on `127.0.0.1`: it accepts `CONNECT` tunnels and
//! absolute-form HTTP requests, performs the SOCKS5 handshake (RFC 1928,
//! optional RFC 1929 auth, domain names resolved by the proxy) and pumps
//! bytes in both directions.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

struct RelayHandle {
    port: u16,
    shutdown: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
struct SocksCfg {
    host: String,
    port: u16,
    username: String,
    password: String,
}

static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
static RELAY: OnceLock<Mutex<Option<RelayHandle>>> = OnceLock::new();

fn runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("xuncode-proxy")
        .build()
        .map_err(|e| format!("proxy runtime failed: {e}"))?;
    let _ = RUNTIME.set(rt);
    RUNTIME
        .get()
        .ok_or_else(|| "proxy runtime unavailable".to_string())
}

fn relay_slot() -> &'static Mutex<Option<RelayHandle>> {
    RELAY.get_or_init(|| Mutex::new(None))
}

/// Starts (or restarts) the loopback relay pointing at the given SOCKS5
/// upstream. Returns the local port the relay listens on.
pub fn start(host: &str, port: u16, username: &str, password: &str) -> Result<u16, String> {
    let host = host.trim().to_string();
    if host.is_empty() || port == 0 {
        return Err("invalid SOCKS5 proxy settings".to_string());
    }
    stop();

    let rt = runtime()?;
    let listener = rt
        .block_on(async { TcpListener::bind(("127.0.0.1", 0)).await })
        .map_err(|e| format!("proxy relay bind failed: {e}"))?;
    let local_port = listener
        .local_addr()
        .map_err(|e| format!("proxy relay address failed: {e}"))?
        .port();
    let cfg = Arc::new(SocksCfg {
        host,
        port,
        username: username.to_string(),
        password: password.to_string(),
    });
    let (tx, mut rx) = oneshot::channel::<()>();
    rt.spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let cfg = cfg.clone();
                            tokio::spawn(async move {
                                handle_client(stream, cfg).await;
                            });
                        }
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
            }
        }
    });

    if let Ok(mut guard) = relay_slot().lock() {
        *guard = Some(RelayHandle {
            port: local_port,
            shutdown: Some(tx),
        });
    }
    Ok(local_port)
}

/// Stops the currently running relay, if any. Returns true if one was active.
pub fn stop() -> bool {
    let taken = relay_slot()
        .lock()
        .ok()
        .and_then(|mut guard| guard.take());
    if let Some(mut handle) = taken {
        if let Some(tx) = handle.shutdown.take() {
            let _ = tx.send(());
        }
        true
    } else {
        false
    }
}

pub fn current_port() -> u16 {
    relay_slot()
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|h| h.port))
        .unwrap_or(0)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    if buf.len() < 4 {
        return None;
    }
    (0..=buf.len() - 4).find(|&i| &buf[i..i + 4] == b"\r\n\r\n")
}

fn split_host_port(s: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &rest[..end];
        let after = &rest[end + 1..];
        if let Some(p) = after.strip_prefix(':') {
            let port: u16 = p.parse().ok()?;
            if port == 0 {
                return None;
            }
            return Some((host.to_string(), port));
        }
        return Some((host.to_string(), default_port));
    }
    match s.rfind(':') {
        Some(idx) => {
            let host = &s[..idx];
            let port: u16 = s[idx + 1..].parse().ok()?;
            if host.is_empty() || port == 0 {
                return None;
            }
            Some((host.to_string(), port))
        }
        None => Some((s.to_string(), default_port)),
    }
}

async fn handle_client(mut client: TcpStream, cfg: Arc<SocksCfg>) {
    let _ = client.set_nodelay(true);
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 8192];
    let header_end;
    loop {
        let n = match client.read(&mut tmp).await {
            Ok(0) => return,
            Ok(n) => n,
            Err(_) => return,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > 128 * 1024 {
            return;
        }
    }

    let header_text: String = buf[..header_end].iter().map(|&b| b as char).collect();
    let rest = buf[header_end + 4..].to_vec();

    let mut lines = header_text.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let parts: Vec<&str> = req_line.split(' ').collect();
    if parts.len() < 3 {
        return;
    }
    let method = parts[0];
    let mut target = parts[1].to_string();
    let proto = parts[2];
    let headers: Vec<&str> = lines.filter(|l| !l.is_empty()).collect();

    let is_connect = method.eq_ignore_ascii_case("CONNECT");
    let (host, port);
    if is_connect {
        match split_host_port(&target, 443) {
            Some((h, p)) => {
                host = h;
                port = p;
            }
            None => return,
        }
    } else {
        let url = match url::Url::parse(&target) {
            Ok(u) => u,
            Err(_) => return,
        };
        let url_host = match url.host_str() {
            Some(h) if !h.is_empty() => h.to_string(),
            _ => return,
        };
        let default_port = if url.scheme() == "https" { 443 } else { 80 };
        host = url_host;
        port = url.port_or_known_default().unwrap_or(default_port);
        let mut rebuilt_target = url.path().to_string();
        if let Some(q) = url.query() {
            rebuilt_target.push('?');
            rebuilt_target.push_str(q);
        }
        if rebuilt_target.is_empty() {
            rebuilt_target.push('/');
        }
        target = rebuilt_target;
    }

    let mut upstream = match socks5_connect(&cfg, &host, port).await {
        Ok(stream) => stream,
        Err(_) => {
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                .await;
            let _ = client.shutdown().await;
            return;
        }
    };
    let _ = upstream.set_nodelay(true);

    if is_connect {
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        if !rest.is_empty() && upstream.write_all(&rest).await.is_err() {
            return;
        }
    } else {
        let mut filtered: Vec<&str> = Vec::with_capacity(headers.len() + 1);
        for h in headers {
            let lower = h.to_ascii_lowercase();
            if lower.starts_with("proxy-connection:")
                || lower.starts_with("proxy-authorization:")
            {
                continue;
            }
            filtered.push(h);
        }
        filtered.push("Connection: close");
        let rebuilt = format!(
            "{} {} {}\r\n{}\r\n\r\n",
            method,
            target,
            proto,
            filtered.join("\r\n")
        );
        if upstream.write_all(rebuilt.as_bytes()).await.is_err() {
            return;
        }
        if !rest.is_empty() && upstream.write_all(&rest).await.is_err() {
            return;
        }
    }

    relay_bytes(client, upstream).await;
}

async fn relay_bytes(mut client: TcpStream, mut upstream: TcpStream) {
    let mut cbuf = [0u8; 16 * 1024];
    let mut ubuf = [0u8; 16 * 1024];
    let mut client_open = true;
    'outer: loop {
        if client_open {
            tokio::select! {
                read = client.read(&mut cbuf) => {
                    match read {
                        Ok(0) | Err(_) => {
                            client_open = false;
                            let _ = upstream.shutdown().await;
                        }
                        Ok(n) => {
                            if upstream.write_all(&cbuf[..n]).await.is_err() {
                                break 'outer;
                            }
                        }
                    }
                }
                read = upstream.read(&mut ubuf) => {
                    match read {
                        Ok(0) | Err(_) => {
                            let _ = client.shutdown().await;
                            break 'outer;
                        }
                        Ok(n) => {
                            if client.write_all(&ubuf[..n]).await.is_err() {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        } else {
            match upstream.read(&mut ubuf).await {
                Ok(0) | Err(_) => {
                    let _ = client.shutdown().await;
                    break 'outer;
                }
                Ok(n) => {
                    if client.write_all(&ubuf[..n]).await.is_err() {
                        break 'outer;
                    }
                }
            }
        }
    }
}

async fn socks5_connect(cfg: &SocksCfg, dest_host: &str, dest_port: u16) -> Result<TcpStream, String> {
    let mut stream = tokio::time::timeout(
        Duration::from_secs(15),
        TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    .map_err(|_| "socks5 connect timeout".to_string())?
    .map_err(|e| format!("socks5 connect failed: {e}"))?;
    let _ = stream.set_nodelay(true);

    let has_auth = !cfg.username.is_empty();
    let greeting = [0x05u8, 0x01, if has_auth { 0x02 } else { 0x00 }];
    stream
        .write_all(&greeting)
        .await
        .map_err(|e| format!("socks5 greeting failed: {e}"))?;
    let mut reply = [0u8; 2];
    stream
        .read_exact(&mut reply)
        .await
        .map_err(|e| format!("socks5 greeting reply failed: {e}"))?;
    if reply[0] != 0x05 || reply[1] == 0xFF {
        return Err("socks5 method rejected".to_string());
    }
    if reply[1] == 0x02 {
        let u = cfg.username.as_bytes();
        let p = cfg.password.as_bytes();
        if u.len() > 255 || p.len() > 255 {
            return Err("socks5 credentials too long".to_string());
        }
        let mut auth = Vec::with_capacity(3 + u.len() + p.len());
        auth.push(0x01);
        auth.push(u.len() as u8);
        auth.extend_from_slice(u);
        auth.push(p.len() as u8);
        auth.extend_from_slice(p);
        stream
            .write_all(&auth)
            .await
            .map_err(|e| format!("socks5 auth failed: {e}"))?;
        let mut auth_reply = [0u8; 2];
        stream
            .read_exact(&mut auth_reply)
            .await
            .map_err(|e| format!("socks5 auth reply failed: {e}"))?;
        if auth_reply[1] != 0x00 {
            return Err("socks5 auth rejected".to_string());
        }
    } else if reply[1] != 0x00 {
        return Err("socks5 unsupported auth method".to_string());
    }

    let host_bytes = dest_host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err("socks5 destination invalid".to_string());
    }
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&dest_port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| format!("socks5 connect request failed: {e}"))?;

    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| format!("socks5 connect reply failed: {e}"))?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err("socks5 connect rejected".to_string());
    }
    let addr_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("socks5 address failed: {e}"))?;
            len[0] as usize
        }
        _ => return Err("socks5 invalid address type".to_string()),
    };
    let mut skip = vec![0u8; addr_len + 2];
    stream
        .read_exact(&mut skip)
        .await
        .map_err(|e| format!("socks5 reply tail failed: {e}"))?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener as StdListener, TcpStream as StdStream};
    use std::thread;

    #[test]
    fn splits_host_port_variants() {
        assert_eq!(
            split_host_port("example.com:8080", 443),
            Some(("example.com".to_string(), 8080))
        );
        assert_eq!(
            split_host_port("example.com", 443),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(
            split_host_port("[::1]:1080", 443),
            Some(("::1".to_string(), 1080))
        );
        assert_eq!(split_host_port(":80", 80), None);
    }

    #[test]
    fn relay_tunnels_absolute_http_request_through_socks5() {
        let socks = StdListener::bind(("127.0.0.1", 0)).unwrap();
        let socks_port = socks.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_server = captured.clone();

        let server_thread = thread::spawn(move || {
            let (mut conn, _) = socks.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut greeting = [0u8; 3];
            conn.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            conn.write_all(&[5, 0]).unwrap();
            conn.flush().unwrap();

            let mut head = [0u8; 4];
            conn.read_exact(&mut head).unwrap();
            assert_eq!(head, [5, 1, 0, 3]);
            let mut len = [0u8; 1];
            conn.read_exact(&mut len).unwrap();
            let mut host = vec![0u8; len[0] as usize];
            conn.read_exact(&mut host).unwrap();
            assert_eq!(String::from_utf8(host).unwrap(), "example.invalid");
            let mut port = [0u8; 2];
            conn.read_exact(&mut port).unwrap();
            assert_eq!(u16::from_be_bytes(port), 80);
            conn.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).unwrap();
            conn.flush().unwrap();

            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = conn.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            *captured_server.lock().unwrap() = buf;
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            )
            .unwrap();
            conn.flush().unwrap();
            let _ = conn.shutdown(Shutdown::Write);
            thread::sleep(Duration::from_millis(50));
        });

        let port = start("127.0.0.1", socks_port, "", "").unwrap();
        assert!(port > 0);
        let mut client = StdStream::connect(("127.0.0.1", port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        client
            .write_all(
                b"GET http://example.invalid/hello HTTP/1.1\r\nHost: example.invalid\r\nProxy-Connection: keep-alive\r\n\r\n",
            )
            .unwrap();
        client.flush().unwrap();

        let mut resp = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            match client.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => resp.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        let text = String::from_utf8_lossy(&resp).to_string();
        assert!(text.contains("200 OK"), "response: {text}");
        assert!(text.ends_with("ok"), "response: {text}");

        let req = String::from_utf8_lossy(&captured.lock().unwrap()).to_string();
        assert!(req.starts_with("GET /hello HTTP/1.1\r\n"), "request: {req}");
        assert!(!req.to_ascii_lowercase().contains("proxy-connection"));
        assert!(req.contains("Connection: close"));

        stop();
        server_thread.join().unwrap();
    }
}
