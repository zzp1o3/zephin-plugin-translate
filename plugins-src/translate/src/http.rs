//! 极简 WinHTTP 客户端：用于 OpenAI 兼容翻译请求与 OCR 模型下载。
//! 走系统 WinHTTP（支持自动代理、HTTPS、重定向），不引入额外网络 crate。

use std::ffi::c_void;

use windows::core::PCWSTR;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetOption, WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, WINHTTP_OPTION_CONNECT_TIMEOUT,
    WINHTTP_OPTION_IGNORE_CERT_REVOCATION_OFFLINE, WINHTTP_OPTION_RECEIVE_TIMEOUT,
    WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_SEND_TIMEOUT, WINHTTP_QUERY_FLAG_NUMBER,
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
