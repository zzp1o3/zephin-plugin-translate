//! 极简 WinHTTP 客户端：用于 OpenAI 兼容翻译请求与 OCR 模型下载。
//! 走系统 WinHTTP（支持自动代理、HTTPS、重定向），不引入额外网络 crate。

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::core::PCWSTR;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_OPTION_CONNECT_TIMEOUT,
    WINHTTP_OPTION_IGNORE_CERT_REVOCATION_OFFLINE, WINHTTP_OPTION_RECEIVE_TIMEOUT,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_SEND_TIMEOUT, WINHTTP_QUERY_CONTENT_LENGTH, WINHTTP_QUERY_FLAG_NUMBER,
    WINHTTP_QUERY_DATE, WINHTTP_QUERY_STATUS_CODE,
};

#[derive(Debug, Clone)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    let url = url.trim();
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("接口地址格式不正确：{url}"))?;
    let https = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => return Err(format!("不支持的协议：{scheme}")),
    };
    if rest.contains('@') {
        return Err("接口地址不支持用户名/密码".into());
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err("接口地址缺少主机名".into());
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 字面量 [::1]:8080
        let (host, after) = stripped
            .split_once(']')
            .ok_or_else(|| "IPv6 地址格式不正确".to_string())?;
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| "端口格式不正确".to_string())?
        } else {
            if https { 443 } else { 80 }
        };
        (host.to_string(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        let port = port
            .parse::<u16>()
            .map_err(|_| format!("端口格式不正确：{port}"))?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), if https { 443 } else { 80 })
    };
    if host.is_empty() {
        return Err("接口地址缺少主机名".into());
    }
    let path = if path.is_empty() { "/".to_string() } else { path.to_string() };
    Ok(ParsedUrl {
        https,
        host,
        port,
        path,
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_err(prefix: &str) -> String {
    let code = unsafe { GetLastError().0 };
    format!("{prefix}（WinHTTP 错误 {code}）")
}

struct Handles {
    session: *mut c_void,
    connect: Option<*mut c_void>,
    request: Option<*mut c_void>,
}

impl Drop for Handles {
    fn drop(&mut self) {
        unsafe {
            if let Some(req) = self.request.take() {
                let _ = WinHttpCloseHandle(req);
            }
            if let Some(conn) = self.connect.take() {
                let _ = WinHttpCloseHandle(conn);
            }
            if !self.session.is_null() {
                let _ = WinHttpCloseHandle(self.session);
            }
        }
    }
}

fn open_session(timeout_ms: u32) -> Result<*mut c_void, String> {
    let agent = wide("ZephinTranslate/0.1");
    let mut session = unsafe {
        WinHttpOpen(
            PCWSTR(agent.as_ptr()),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session.is_null() {
        session = unsafe {
            WinHttpOpen(
                PCWSTR(agent.as_ptr()),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                0,
            )
        };
    }
    if session.is_null() {
        return Err(last_err("初始化网络会话失败"));
    }
    unsafe {
        let t = timeout_ms.min(i32::MAX as u32) as i32;
        let _ = WinHttpSetTimeouts(session, t, t, t, t);
        // 离线环境下 CRL 吊销检查不可达时不阻断 HTTPS（下载仍会校验 SHA-256）
        let ignore_revocation: u32 = 1;
        let _ = WinHttpSetOption(
            Some(session),
            WINHTTP_OPTION_IGNORE_CERT_REVOCATION_OFFLINE,
            Some(&ignore_revocation.to_le_bytes()),
        );
        let _ = WinHttpSetOption(
            Some(session),
            WINHTTP_OPTION_CONNECT_TIMEOUT,
            Some(&t.to_le_bytes()),
        );
        let _ = WinHttpSetOption(
            Some(session),
            WINHTTP_OPTION_SEND_TIMEOUT,
            Some(&t.to_le_bytes()),
        );
        let _ = WinHttpSetOption(
            Some(session),
            WINHTTP_OPTION_RECEIVE_TIMEOUT,
            Some(&t.to_le_bytes()),
        );
    }
    Ok(session)
}

fn open_request(
    handles: &mut Handles,
    method: &str,
    url: &ParsedUrl,
    timeout_ms: u32,
) -> Result<*mut c_void, String> {
    let host = wide(&url.host);
    let connect = unsafe { WinHttpConnect(handles.session, PCWSTR(host.as_ptr()), url.port, 0) };
    if connect.is_null() {
        return Err(last_err("连接服务器失败"));
    }
    handles.connect = Some(connect);
    let method_w = wide(method);
    let path_w = wide(&url.path);
    let version_w = wide("HTTP/1.1");
    let flags = if url.https {
        WINHTTP_FLAG_SECURE
    } else {
        windows::Win32::Networking::WinHttp::WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    let request = unsafe {
        WinHttpOpenRequest(
            connect,
            PCWSTR(method_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR(version_w.as_ptr()),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    };
    if request.is_null() {
        return Err(last_err("创建请求失败"));
    }
    handles.request = Some(request);
    unsafe {
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS;
        let _ = WinHttpSetOption(
            Some(request),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy.to_le_bytes()),
        );
        let t = timeout_ms.min(i32::MAX as u32) as i32;
        let _ = WinHttpSetOption(
            Some(request),
            WINHTTP_OPTION_RECEIVE_TIMEOUT,
            Some(&t.to_le_bytes()),
        );
    }
    Ok(request)
}

fn query_status(request: *mut c_void) -> Result<u16, String> {
    let mut status: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
    }
    .map_err(|_| last_err("读取 HTTP 状态码失败"))?;
    Ok(status as u16)
}

fn query_content_length(request: *mut c_void) -> u64 {
    let mut length: u32 = 0;
    let mut len = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut length as *mut u32 as *mut c_void),
            &mut len,
            std::ptr::null_mut(),
        )
    };
    if ok.is_ok() { length as u64 } else { 0 }
}

fn send_and_read(
    request: *mut c_void,
    headers: &str,
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), String> {
    let header_w: Vec<u16> = headers.encode_utf16().collect();
    let (body_ptr, body_len) = match body {
        Some(b) if !b.is_empty() => (Some(b.as_ptr() as *const c_void), b.len() as u32),
        _ => (None, 0),
    };
    unsafe {
        WinHttpSendRequest(
            request,
            if header_w.is_empty() { None } else { Some(&header_w) },
            body_ptr,
            body_len,
            body_len,
            0,
        )
        .map_err(|_| last_err("发送网络请求失败"))?;
        WinHttpReceiveResponse(request, std::ptr::null_mut())
            .map_err(|_| last_err("接收网络响应失败"))?;
    }
    let status = query_status(request)?;
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let mut available: u32 = 0;
        unsafe { WinHttpQueryDataAvailable(request, &mut available) }
            .map_err(|_| last_err("读取响应数据失败"))?;
        if available == 0 {
            break;
        }
        while available > 0 {
            let want = available.min(buf.len() as u32);
            let mut read: u32 = 0;
            unsafe {
                WinHttpReadData(
                    request,
                    buf.as_mut_ptr() as *mut c_void,
                    want,
                    &mut read,
                )
            }
            .map_err(|_| last_err("读取响应数据失败"))?;
            if read == 0 {
                break;
            }
            out.extend_from_slice(&buf[..read as usize]);
            available -= read;
            if out.len() > 16 * 1024 * 1024 {
                return Err("响应内容过大（超过 16 MB）".into());
            }
        }
    }
    Ok((status, out))
}

#[derive(Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

pub fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_ms: u32,
) -> Result<HttpResponse, String> {
    let parsed = parse_url(url)?;
    let mut handles = Handles {
        session: open_session(timeout_ms)?,
        connect: None,
        request: None,
    };
    let request = open_request(&mut handles, method, &parsed, timeout_ms)?;
    let mut header_text = String::new();
    for (k, v) in headers {
        header_text.push_str(k);
        header_text.push_str(": ");
        header_text.push_str(v);
        header_text.push_str("\r\n");
    }
    let (status, body) = send_and_read(request, &header_text, body)?;
    Ok(HttpResponse { status, body })
}

/// 下载 URL 到 `dest` 同目录的进程唯一临时文件（`<目标文件名>.<pid-nanos-seq>.part`），
/// 不直接写目标文件；调用方校验 SHA-256 后自行原子 rename。任何失败分支都会清理临时文件。
pub fn download_to_temp<F: FnMut(u64, u64)>(
    url: &str,
    dest_hint: &Path,
    mut progress: F,
    timeout_ms: u32,
) -> Result<(PathBuf, u64), String> {
    let parsed = parse_url(url)?;
    let parent = dest_hint
        .parent()
        .ok_or_else(|| "无效的下载路径".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("创建模型目录失败：{e}"))?;
    let part = crate::ipc_lock::unique_temp_path_for(dest_hint, "part");
    // 先独占创建本次唯一的临时文件，失败清理只会删到自己创建的文件
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|e| format!("创建临时文件失败：{e}"))?;
    let result = (|| -> Result<u64, String> {
        let mut handles = Handles {
            session: open_session(timeout_ms)?,
            connect: None,
            request: None,
        };
        let request = open_request(&mut handles, "GET", &parsed, timeout_ms)?;
        let header_w: Vec<u16> = "User-Agent: ZephinTranslate/0.1\r\nAccept: */*\r\n"
            .encode_utf16()
            .collect();
        unsafe {
            WinHttpSendRequest(request, Some(&header_w), None, 0, 0, 0)
                .map_err(|_| last_err("发送下载请求失败"))?;
            WinHttpReceiveResponse(request, std::ptr::null_mut())
                .map_err(|_| last_err("接收下载响应失败"))?;
        }
        let status = query_status(request)?;
        if status != 200 {
            return Err(format!("下载失败：HTTP {status}"));
        }
        let total = query_content_length(request);
        let mut buf = [0u8; 64 * 1024];
        let mut written: u64 = 0;
        progress(0, total);
        loop {
            let mut available: u32 = 0;
            unsafe { WinHttpQueryDataAvailable(request, &mut available) }
                .map_err(|_| last_err("读取下载数据失败"))?;
            if available == 0 {
                break;
            }
            while available > 0 {
                let want = available.min(buf.len() as u32);
                let mut read: u32 = 0;
                unsafe {
                    WinHttpReadData(
                        request,
                        buf.as_mut_ptr() as *mut c_void,
                        want,
                        &mut read,
                    )
                }
                .map_err(|_| last_err("读取下载数据失败"))?;
                if read == 0 {
                    break;
                }
                use std::io::Write as _;
                file.write_all(&buf[..read as usize])
                    .map_err(|e| format!("写入模型文件失败：{e}"))?;
                written += read as u64;
                available -= read;
                progress(written, total);
            }
        }
        use std::io::Write as _;
        file.flush().map_err(|e| format!("刷新模型文件失败：{e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步模型文件失败：{e}"))?;
        if total > 0 && written != total {
            return Err(format!("下载不完整（{written}/{total} 字节）"));
        }
        Ok(written)
    })();
    match result {
        Ok(written) => Ok((part, written)),
        Err(err) => {
            drop(file);
            let _ = std::fs::remove_file(&part);
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_post_roundtrip() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            req
        });
        let url = format!("http://127.0.0.1:{}/v1/chat/completions", addr.port());
        let payload = r#"{"x":1}"#;
        let resp = request("POST", &url, &[("Content-Type", "application/json")], Some(payload.as_bytes()), 5000);
        match resp {
            Ok(r) => {
                assert_eq!(r.status, 200);
                assert_eq!(String::from_utf8_lossy(&r.body), r#"{"ok":true}"#);
            }
            Err(err) => panic!("http request failed: {err}"),
        }
        let req = handle.join().unwrap();
        assert!(req.contains("POST /v1/chat/completions"));
    }

    #[test]
    fn parse_url_cases() {
        let u = parse_url("https://api.deepseek.com/v1/chat/completions").unwrap();
        assert!(u.https);
        assert_eq!(u.host, "api.deepseek.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path, "/v1/chat/completions");

        let u = parse_url("http://127.0.0.1:1234/v1").unwrap();
        assert!(!u.https);
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, 1234);
        assert_eq!(u.path, "/v1");

        let u = parse_url("https://example.com").unwrap();
        assert_eq!(u.path, "/");
        assert_eq!(u.port, 443);

        let u = parse_url("http://[::1]:8080/x").unwrap();
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 8080);
        assert!(parse_url("ftp://x/y").is_err());
        assert!(parse_url("https:///x").is_err());
    }
}

/// 向指定 URL 发 HEAD 请求并解析服务器 `Date` 头（Unix 秒），用于 Edge TTS 时钟偏差校正。
pub fn head_date_unix(url: &str) -> Option<i64> {
    let parsed = parse_url(url).ok()?;
    let mut handles = Handles {
        session: open_session(10_000).ok()?,
        connect: None,
        request: None,
    };
    let request = open_request(&mut handles, "HEAD", &parsed, 10_000).ok()?;
    unsafe {
        WinHttpSendRequest(request, None, None, 0, 0, 0).ok()?;
        WinHttpReceiveResponse(request, std::ptr::null_mut()).ok()?;
    }
    let mut len: u32 = 0;
    let probe = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_DATE,
            PCWSTR::null(),
            None,
            &mut len,
            std::ptr::null_mut(),
        )
    };
    if probe.is_err() || len == 0 {
        return None;
    }
    let mut buf = vec![0u16; (len as usize / 2) + 2];
    let mut out_len = len;
    let ok = unsafe {
        WinHttpQueryHeaders(
            request,
            WINHTTP_QUERY_DATE,
            PCWSTR::null(),
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut out_len,
            std::ptr::null_mut(),
        )
    };
    if ok.is_err() {
        return None;
    }
    let text = String::from_utf16_lossy(&buf);
    let text = text.trim_matches(char::from(0)).trim();
    chrono::DateTime::parse_from_rfc2822(text)
        .ok()
        .map(|dt| dt.timestamp())
}
