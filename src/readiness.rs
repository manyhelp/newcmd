//! One synchronous readiness attempt per worker. No GUI-thread or persistent polling.
use serde::de::IgnoredAny;
use std::{
    ffi::c_void,
    net::Ipv6Addr,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::core::w;

const MAX_JSON: usize = 8 * 1024 * 1024;
const BAD_URL: &str = "就绪地址应为 http:// 或 https:// 地址，不能含凭据、空格或片段";

struct Endpoint<'a> {
    host: &'a str,
    port: u16,
    secure: bool,
    path: &'a str,
}

fn endpoint(url: &str) -> Result<Endpoint<'_>, String> {
    if url.len() > 8192
        || url.contains(['#', '\\'])
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(BAD_URL.into());
    }
    let (scheme, rest) = url.split_once("://").ok_or(BAD_URL)?;
    let secure = scheme.eq_ignore_ascii_case("https");
    if !secure && !scheme.eq_ignore_ascii_case("http") {
        return Err(BAD_URL.into());
    }
    let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let (host, suffix) = if let Some(ip) = authority.strip_prefix('[') {
        let (ip, port) = ip.split_once(']').ok_or(BAD_URL)?;
        ip.parse::<Ipv6Addr>().map_err(|_| BAD_URL)?;
        (&authority[..ip.len() + 2], port)
    } else {
        let (host, port) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
        // Reject credentials and encoded separators in the authority.
        if host.is_empty()
            || !host
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch))
        {
            return Err(BAD_URL.into());
        }
        (host, port)
    };
    let port = if suffix.is_empty() {
        if secure { 443 } else { 80 }
    } else {
        let digits = suffix.strip_prefix(':').ok_or(BAD_URL)?;
        if !digits.bytes().all(|ch| ch.is_ascii_digit()) {
            return Err(BAD_URL.into());
        }
        digits
            .parse::<u16>()
            .ok()
            .filter(|n| *n != 0)
            .ok_or("就绪地址端口应在 1 至 65535 之间")?
    };
    Ok(Endpoint {
        host,
        port,
        secure,
        path,
    })
}

pub fn validate_url(url: &str) -> Result<(), String> {
    endpoint(url).map(|_| ())
}

struct Handle(*mut c_void);

impl Handle {
    fn new(raw: *mut c_void) -> Result<Self, String> {
        if raw.is_null() {
            Err(last_error())
        } else {
            Ok(Self(raw))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn last_error() -> String {
    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
    match code {
        ERROR_WINHTTP_TIMEOUT => "就绪检查超时".into(),
        ERROR_WINHTTP_CANNOT_CONNECT => "暂时无法连接就绪接口".into(),
        ERROR_WINHTTP_NAME_NOT_RESOLVED => "无法解析就绪接口主机名".into(),
        ERROR_WINHTTP_SECURE_FAILURE => "就绪接口 TLS 验证失败".into(),
        _ => format!("就绪检查失败（WinHTTP {code}）"),
    }
}

fn check(ok: i32) -> Result<(), String> {
    if ok == 0 { Err(last_error()) } else { Ok(()) }
}

fn valid_array(body: &[u8]) -> bool {
    // Validate all JSON tokens and EOF without building a tree of response values.
    std::str::from_utf8(body).is_ok_and(|s| {
        s.trim_start().starts_with('[') && serde_json::from_str::<IgnoredAny>(s).is_ok()
    })
}

fn check_array(request: &Handle, start: Instant) -> Result<(), String> {
    let mut bytes = Vec::new();
    let mut block = [0u8; 16 * 1024];
    loop {
        // WinHTTP's receive timeout applies to each read, not the entire response.
        if start.elapsed() >= Duration::from_secs(3) {
            return Err("读取就绪响应超时".into());
        }
        let mut count = 0;
        unsafe {
            check(WinHttpReadData(
                request.0,
                block.as_mut_ptr().cast(),
                block.len() as u32,
                &mut count,
            ))?;
        }
        if count == 0 {
            break;
        }
        if bytes.len() + count as usize > MAX_JSON {
            return Err("就绪响应超过 8 MiB".into());
        }
        bytes.extend_from_slice(&block[..count as usize]);
    }
    if valid_array(&bytes) {
        Ok(())
    } else {
        Err("就绪接口尚未返回有效 JSON 数组".into())
    }
}

pub fn probe(url: &str, json_array: bool) -> Result<(), String> {
    request(url, json_array, false)
}

pub fn healthy(url: &str) -> bool {
    request(url, false, true).is_ok()
}

// Repeatedly unloading the last WinHTTP session left growing numbers of
// event handles during restart tests. Keep one lazy session for the process.
// SAFETY: WinHTTP allows independent connections on one session across
// threads. Publish only after setup, never mutate it, and keep connection
// and request handles local to each call. Failed setup can be retried.
struct Session(Handle);
unsafe impl Send for Session {}
unsafe impl Sync for Session {}

fn shared_session() -> Result<&'static Handle, String> {
    use std::sync::OnceLock;
    static HTTP: OnceLock<Session> = OnceLock::new();
    if let Some(session) = HTTP.get() {
        return Ok(&session.0);
    }
    let handle = unsafe {
        let session = Handle::new(WinHttpOpen(
            w!("NewCmd"),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            null(),
            null(),
            0,
        ))?;
        check(WinHttpSetTimeouts(session.0, 1000, 1000, 1000, 1500))?;
        session
    };
    // A concurrent first caller may have won. Drop the unused session.
    Ok(&HTTP.get_or_init(|| Session(handle)).0)
}

fn request(url: &str, json_array: bool, any_success: bool) -> Result<(), String> {
    let ep = endpoint(url)?;
    let start = Instant::now();
    let host: Vec<u16> = ep.host.encode_utf16().chain([0]).collect();
    let mut path = Vec::new();
    if !ep.path.starts_with('/') {
        path.push(b'/' as u16);
    }
    path.extend(ep.path.encode_utf16().chain([0]));
    let flags = if ep.secure { WINHTTP_FLAG_SECURE } else { 0 };
    let disabled = WINHTTP_DISABLE_AUTHENTICATION
        | WINHTTP_DISABLE_COOKIES
        | WINHTTP_DISABLE_REDIRECTS
        | WINHTTP_DISABLE_KEEP_ALIVE;
    let mut status = 0u32;
    let mut size = size_of::<u32>() as u32;

    // Session is synchronous. Strings and output buffers live across each call, and
    // child handles close in reverse declaration order, including on early returns.
    let session = shared_session()?;
    unsafe {
        let connection = Handle::new(WinHttpConnect(session.0, host.as_ptr(), ep.port, 0))?;
        let request = Handle::new(WinHttpOpenRequest(
            connection.0,
            w!("GET"),
            path.as_ptr(),
            null(),
            null(),
            null(),
            flags,
        ))?;
        check(WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_DISABLE_FEATURE,
            (&raw const disabled).cast(),
            size,
        ))?;
        check(WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0))?;
        check(WinHttpReceiveResponse(request.0, null_mut()))?;
        check(WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            null(),
            (&raw mut status).cast(),
            &mut size,
            null_mut(),
        ))?;
        if status != 200 && !(any_success && (200..300).contains(&status)) {
            return Err(format!("就绪接口返回 HTTP {status}"));
        }
        if json_array {
            check_array(&request, start)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn monitor_accepts_204_but_startup_still_requires_200() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/health", listener.local_addr().unwrap());
        let responder = std::thread::spawn(move || {
            for status in ["204 No Content", "204 No Content", "302 Found", "200 OK"] {
                let (mut client, _) = listener.accept().unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut bytes = [0u8; 2048];
                let mut n = 0;
                while !bytes[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    let read = client.read(&mut bytes[n..]).unwrap();
                    assert!(read > 0);
                    n += read;
                }
                write!(
                    client,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        assert!(healthy(&url));
        assert!(probe(&url, false).is_err());
        assert!(!healthy(&url));
        assert!(probe(&url, false).is_ok());
        responder.join().unwrap();
    }

    #[test]
    fn url_policy_and_ports() {
        let ep = endpoint("http://127.0.0.1:9010/check?v=2").unwrap();
        assert_eq!(
            (ep.host, ep.port, ep.path),
            ("127.0.0.1", 9010, "/check?v=2")
        );
        assert!(!ep.secure);
        assert_eq!(endpoint("https://[::1]?x").unwrap().port, 443);
        assert_eq!(endpoint("HTTP://localhost").unwrap().port, 80);
        for bad in [
            "ftp://host",
            "http://",
            "http://user:pass@host",
            "https://user@host",
            "http://host:0",
            "http://host:65536",
            "http://host:-1",
            "http://host:99x",
            "http://[abc]",
            "http://host/#skip",
            "http://host/abc\r\nX",
            "https://h/\0",
        ] {
            assert!(validate_url(bad).is_err());
        }
    }

    #[test]
    fn require_a_complete_utf8_array() {
        assert!(valid_array(b" []\n"));
        assert!(valid_array(br#"[true, {"key": [1, null]}, "ok"]"#));
        for bad in [
            b"".as_slice(),
            b"[",
            b"{}",
            b"[]{}",
            b"[1,]",
            b"[\"\xff\"]",
            b"[junk]",
            b"[1,2",
        ] {
            assert!(!valid_array(bad));
        }
    }
}
