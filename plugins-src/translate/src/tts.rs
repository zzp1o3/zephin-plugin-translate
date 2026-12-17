//! 朗读（TTS）：默认直连 Edge 朗读服务（免 Key，WebSocket + Sec-MS-GEC v2），
//! 也可在设置里填 STranslate 兼容的 HTTP 端点（POST `{input,voice,speed,pitch,style}` 返回音频字节）。
//! 播放使用 Windows 自带 MCI（mp3 / wav），不引入额外音频依赖。

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use windows::core::PCWSTR;
use windows::Win32::Foundation::GetLastError;
use windows::Win32::Media::Multimedia::mciSendStringW;
use windows::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
    WinHttpWebSocketClose, WinHttpWebSocketCompleteUpgrade, WinHttpWebSocketReceive,
    WinHttpWebSocketSend, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_OPTION_CONNECT_TIMEOUT, WINHTTP_OPTION_IGNORE_CERT_REVOCATION_OFFLINE,
    WINHTTP_OPTION_RECEIVE_TIMEOUT, WINHTTP_OPTION_SEND_TIMEOUT, WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE,
    WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE, WINHTTP_WEB_SOCKET_BUFFER_TYPE,
    WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE, WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE,
    WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE,
};

use crate::config::Config;
use crate::edge_drm;
use crate::http;
use crate::providers;

const EDGE_ORIGIN: &str = "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold";
const READ_ALOUD_HOST: &str = "speech.platform.bing.com";
const CONNECT_TIMEOUT_MS: u32 = 15_000;
const RECEIVE_TIMEOUT_MS: u32 = 25_000;
const MAX_CHUNK_CHARS: usize = 1500;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_err(prefix: &str) -> String {
    let code = unsafe { GetLastError().0 };
    format!("{prefix}（WinHTTP 错误 {code}）")
}

struct WsConn {
    session: *mut c_void,
    connect: *mut c_void,
    ws: *mut c_void,
}

impl Drop for WsConn {
    fn drop(&mut self) {
        unsafe {
            if !self.ws.is_null() {
                let _ = WinHttpWebSocketClose(self.ws, 1000, None, 0);
                let _ = WinHttpCloseHandle(self.ws);
                self.ws = std::ptr::null_mut();
            }
            if !self.connect.is_null() {
                let _ = WinHttpCloseHandle(self.connect);
                self.connect = std::ptr::null_mut();
            }
            if !self.session.is_null() {
                let _ = WinHttpCloseHandle(self.session);
                self.session = std::ptr::null_mut();
            }
        }
    }
}

struct ConnectError {
    status: Option<u16>,
    message: String,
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
        return Err(last_err("初始化朗读网络会话失败"));
    }
    unsafe {
        let t = timeout_ms.min(i32::MAX as u32) as i32;
        let _ = WinHttpSetTimeouts(session, t, t, t, t);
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

impl WsConn {
    fn connect(url: &str, extra_headers: &str) -> Result<Self, ConnectError> {
        let parsed = http::parse_url(url).map_err(|e| ConnectError {
            status: None,
            message: e,
        })?;
        if !parsed.https {
            return Err(ConnectError {
                status: None,
                message: "Edge 朗读服务必须使用 HTTPS/WSS".into(),
            });
        }
        let session = open_session(CONNECT_TIMEOUT_MS).map_err(|message| ConnectError {
            status: None,
            message,
        })?;
        let host_w = wide(&parsed.host);
        let connect = unsafe { WinHttpConnect(session, PCWSTR(host_w.as_ptr()), parsed.port, 0) };
        if connect.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(session);
            }
            return Err(ConnectError {
                status: None,
                message: last_err("连接 Edge 朗读服务失败"),
            });
        }
        let method_w = wide("GET");
        let path_w = wide(&parsed.path);
        let version_w = wide("HTTP/1.1");
        let request = unsafe {
            WinHttpOpenRequest(
                connect,
                PCWSTR(method_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR(version_w.as_ptr()),
                PCWSTR::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        };
        if request.is_null() {
            unsafe {
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
            }
            return Err(ConnectError {
                status: None,
                message: last_err("创建 Edge 朗读请求失败"),
            });
        }
        unsafe {
            // WinHTTP 在设置该选项后会自动生成 WebSocket 握手头（Upgrade/Connection/Sec-WebSocket-Key）
            let _ = WinHttpSetOption(Some(request), WINHTTP_OPTION_UPGRADE_TO_WEB_SOCKET, None);
            let t = RECEIVE_TIMEOUT_MS.min(i32::MAX as u32) as i32;
            let _ = WinHttpSetOption(
                Some(request),
                WINHTTP_OPTION_RECEIVE_TIMEOUT,
                Some(&t.to_le_bytes()),
            );
        }
        let headers_w: Vec<u16> = extra_headers.encode_utf16().collect();
        let send_res = unsafe {
            WinHttpSendRequest(
                request,
                if headers_w.is_empty() {
                    None
                } else {
                    Some(&headers_w)
                },
                None,
                0,
                0,
                0,
            )
        };
        if let Err(_) = send_res {
            let message = last_err("连接 Edge 朗读服务失败");
            unsafe {
                let _ = WinHttpCloseHandle(request);
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
            }
            return Err(ConnectError {
                status: None,
                message,
            });
        }
        if unsafe { WinHttpReceiveResponse(request, std::ptr::null_mut()) }.is_err() {
            let message = last_err("等待 Edge 朗读服务响应失败");
            unsafe {
                let _ = WinHttpCloseHandle(request);
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
            }
            return Err(ConnectError {
                status: None,
                message,
            });
        }
        let status = query_status(request).unwrap_or(0);
        if status != 101 {
            unsafe {
                let _ = WinHttpCloseHandle(request);
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
            }
            return Err(ConnectError {
                status: Some(status),
                message: format!("Edge 朗读服务返回 HTTP {status}"),
            });
        }
        let ws = unsafe { WinHttpWebSocketCompleteUpgrade(request, None) };
        unsafe {
            let _ = WinHttpCloseHandle(request);
        }
        if ws.is_null() {
            let message = last_err("Edge 朗读 WebSocket 握手失败");
            unsafe {
                let _ = WinHttpCloseHandle(connect);
                let _ = WinHttpCloseHandle(session);
            }
            return Err(ConnectError {
                status: None,
                message,
            });
        }
        Ok(Self {
            session,
            connect,
            ws,
        })
    }

    fn send_text(&self, text: &str) -> Result<(), String> {
        let code = unsafe {
            WinHttpWebSocketSend(
                self.ws,
                WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE,
                Some(text.as_bytes()),
            )
        };
        if code != 0 {
            return Err(format!("向 Edge 朗读服务发送请求失败（错误 {code}）"));
        }
        Ok(())
    }

    fn recv_audio(&self, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
        let started = Instant::now();
        let mut buf = vec![0u8; 64 * 1024];
        let mut audio: Vec<u8> = Vec::new();
        let mut received_header = false;
        let mut in_binary = false;
        let mut text_buf = String::new();
        loop {
            if cancelled() {
                return Err("朗读已取消".into());
            }
            if started.elapsed() > Duration::from_millis(RECEIVE_TIMEOUT_MS as u64 + 5_000) {
                return Err("等待 Edge 朗读音频超时".into());
            }
            let mut read: u32 = 0;
            let mut btype: WINHTTP_WEB_SOCKET_BUFFER_TYPE =
                WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE;
            let code = unsafe {
                WinHttpWebSocketReceive(
                    self.ws,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut read,
                    &mut btype,
                )
            };
            if code != 0 {
                return Err(format!("接收 Edge 朗读音频失败（错误 {code}）"));
            }
            let count = read as usize;
            if btype == WINHTTP_WEB_SOCKET_CLOSE_BUFFER_TYPE {
                break;
            }
            if btype == WINHTTP_WEB_SOCKET_BINARY_MESSAGE_BUFFER_TYPE
                || btype == WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE
            {
                let chunk = &buf[..count];
                if !in_binary {
                    if count > 2 {
                        let header_len = ((chunk[0] as usize) << 8) | (chunk[1] as usize);
                        let offset = 2 + header_len;
                        if offset < count {
                            received_header = true;
                            audio.extend_from_slice(&chunk[offset..]);
                        }
                    }
                    in_binary =
                        btype == WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE;
                } else {
                    audio.extend_from_slice(chunk);
                    in_binary =
                        btype == WINHTTP_WEB_SOCKET_BINARY_FRAGMENT_BUFFER_TYPE;
                }
                continue;
            }
            if btype == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE
                || btype == WINHTTP_WEB_SOCKET_UTF8_FRAGMENT_BUFFER_TYPE
            {
                let chunk = String::from_utf8_lossy(&buf[..count]);
                text_buf.push_str(&chunk);
                if text_buf.contains("Path:turn.end") {
                    break;
                }
                if btype == WINHTTP_WEB_SOCKET_UTF8_MESSAGE_BUFFER_TYPE {
                    text_buf.clear();
                }
                continue;
            }
        }
        if audio.is_empty() {
            return Err(if received_header {
                "Edge 朗读服务没有返回音频数据".into()
            } else {
                "Edge 朗读服务没有返回音频（音色或风格可能不被支持）".into()
            });
        }
        Ok(audio)
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
        .replace('"', "&quot;")
}

fn voice_locale(voice: &str) -> String {
    let parts: Vec<&str> = voice.split('-').collect();
    if parts.len() >= 2 {
        format!("{}-{}", parts[0], parts[1])
    } else {
        "en-US".to_string()
    }
}

fn build_ssml_request(
    text: &str,
    voice: &str,
    rate: f64,
    pitch: i32,
    style: &str,
    stamp: &str,
) -> String {
    let rate_pct = ((rate.clamp(0.5, 2.0) - 1.0) * 100.0).round() as i32;
    let rate_text = if rate_pct >= 0 {
        format!("+{rate_pct}%")
    } else {
        format!("{rate_pct}%")
    };
    let pitch_text = if pitch >= 0 {
        format!("+{pitch}Hz")
    } else {
        format!("{pitch}Hz")
    };
    let prosody = format!(
        "<prosody pitch='{pitch_text}' rate='{rate_text}' volume='+0%'>{}</prosody>",
        xml_escape(text)
    );
    let body = if style.trim().is_empty() || style.eq_ignore_ascii_case("general") {
        prosody
    } else {
        format!(
            "<mstts:express-as style='{}'>{prosody}</mstts:express-as>",
            xml_escape(style)
        )
    };
    let ssml = format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xmlns:mstts='https://schemas.microsoft.com/expression/2010/style' xml:lang='{}'><voice name='{}'>{body}</voice></speak>",
        xml_escape(&voice_locale(voice)),
        xml_escape(voice)
    );
    format!(
        "X-RequestId:{}\r\nContent-Type:application/ssml+xml\r\nX-Timestamp:{stamp}\r\nPath:ssml\r\n\r\n{ssml}",
        providers::random_hex32()
    )
}

fn synthesize_edge(
    cfg: &Config,
    text: &str,
    style: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let voice = if cfg.tts_voice.trim().is_empty() {
        "zh-CN-XiaoxiaoNeural"
    } else {
        cfg.tts_voice.trim()
    };
    let major = edge_drm::CHROMIUM_FULL_VERSION
        .split('.')
        .next()
        .unwrap_or("143");
    let rate = cfg.tts_rate.clamp(0.5, 2.0);
    let pitch = cfg.tts_pitch.clamp(-50, 50);

    for attempt in 0..=1 {
        if cancelled() {
            return Err("朗读已取消".into());
        }
        let connection_id = providers::random_hex32();
        let muid = providers::random_hex32().to_uppercase();
        let sec = edge_drm::generate_sec_ms_gec();
        let url = format!(
            "https://{READ_ALOUD_HOST}/consumer/speech/synthesize/readaloud/edge/v1?TrustedClientToken={}&ConnectionId={connection_id}&Sec-MS-GEC={sec}&Sec-MS-GEC-Version=2-{}",
            edge_drm::TRUSTED_CLIENT_TOKEN,
            edge_drm::CHROMIUM_FULL_VERSION
        );
        let headers = format!(
            "Pragma: no-cache\r\nCache-Control: no-cache\r\nOrigin: {EDGE_ORIGIN}\r\nAccept-Encoding: identity\r\nAccept-Language: en-US,en;q=0.9\r\nUser-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36 Edg/{major}.0.0.0\r\nCookie: muid={muid};\r\n"
        );
        match WsConn::connect(&url, &headers) {
            Ok(ws) => {
                let stamp = Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
                let audio_config = r#"{"context":{"synthesis":{"audio":{"metadataoptions":{"sentenceBoundaryEnabled":"false","wordBoundaryEnabled":"false"},"outputFormat":"audio-24khz-48kbitrate-mono-mp3"}}}}"#;
                let config_msg = format!(
                    "X-Timestamp:{stamp}\r\nContent-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n{audio_config}"
                );
                ws.send_text(&config_msg)?;
                let ssml_req = build_ssml_request(text, voice, rate, pitch, style, &stamp);
                ws.send_text(&ssml_req)?;
                return ws.recv_audio(cancelled);
            }
            Err(err) => {
                if attempt == 0 && err.status == Some(403) {
                    edge_drm::adjust_clock_skew_from_server();
                    continue;
                }
                if err.status == Some(403) {
                    return Err(
                        "连接 Edge 朗读服务被拒（HTTP 403）。可能是微软调整了协议，可在 TTS 设置里填写自定义端点。"
                            .into(),
                    );
                }
                if err.message.contains("WinHTTP 错误 12002") {
                    return Err(
                        "连接 Edge 朗读服务超时，请检查网络连接，或在 TTS 设置里填写自定义端点。".into(),
                    );
                }
                return Err(format!("Edge 朗读失败：{}", err.message));
            }
        }
    }
    Err("Edge 朗读失败".into())
}

fn synthesize_endpoint(
    cfg: &Config,
    text: &str,
    style: &str,
) -> Result<Vec<u8>, String> {
    let endpoint = cfg.tts_endpoint.trim();
    let voice = if cfg.tts_voice.trim().is_empty() {
        "zh-CN-XiaoxiaoNeural"
    } else {
        cfg.tts_voice.trim()
    };
    let payload = serde_json::json!({
        "input": text,
        "voice": voice,
        "speed": cfg.tts_rate.clamp(0.5, 2.0),
        "pitch": cfg.tts_pitch.clamp(-50, 50).to_string(),
        "style": style,
    });
    let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    let headers = [
        ("Content-Type", "application/json"),
        ("Accept", "*/*"),
        ("User-Agent", providers::UA_BROWSER),
    ];
    let response = http::request("POST", endpoint, &headers, Some(&body), 30_000)?;
    if !(200..300).contains(&response.status) {
        let snippet: String = String::from_utf8_lossy(&response.body)
            .trim()
            .chars()
            .take(160)
            .collect();
        return Err(format!(
            "朗读端点返回 HTTP {}{}",
            response.status,
            if snippet.is_empty() {
                String::new()
            } else {
                format!("：{snippet}")
            }
        ));
    }
    if response.body.is_empty() {
        return Err("朗读端点没有返回音频数据".into());
    }
    Ok(response.body)
}

/// 合成一段文本为音频字节。默认直连 Edge；配置了 `tts_endpoint` 则走自定义端点。
/// 带有非 general 风格时若首次失败会自动去掉风格重试一次。
pub fn synthesize(
    cfg: &Config,
    text: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("没有可朗读的文本".into());
    }
    let style = if cfg.tts_style.trim().is_empty() {
        "general"
    } else {
        cfg.tts_style.trim()
    };
    let use_endpoint = !cfg.tts_endpoint.trim().is_empty();
    let first = if use_endpoint {
        synthesize_endpoint(cfg, text, style)
    } else {
        synthesize_edge(cfg, text, style, cancelled)
    };
    match first {
        Ok(audio) => Ok(audio),
        Err(err) => {
            if !cancelled() && !style.eq_ignore_ascii_case("general") {
                let retry = if use_endpoint {
                    synthesize_endpoint(cfg, text, "general")
                } else {
                    synthesize_edge(cfg, text, "general", cancelled)
                };
                if let Ok(audio) = retry {
                    return Ok(audio);
                }
            }
            Err(err)
        }
    }
}

/// 长文本按句切分，避免单次合成过长。
pub fn split_for_speech(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= MAX_CHUNK_CHARS {
        return vec![trimmed.to_string()];
    }
    const ENDINGS: [char; 9] = ['。', '！', '？', '；', '.', '!', '?', ';', '\n'];
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut length = MAX_CHUNK_CHARS.min(chars.len() - start);
        if start + length < chars.len() {
            if let Some(pos) = (start..start + length)
                .rev()
                .find(|&i| ENDINGS.contains(&chars[i]))
            {
                if pos > start {
                    length = pos - start + 1;
                }
            }
        }
        let chunk: String = chars[start..start + length].iter().collect();
        let chunk = chunk.trim().to_string();
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        start += length;
        while start < chars.len() && chars[start].is_whitespace() {
            start += 1;
        }
    }
    chunks
}

static MCI_COUNTER: AtomicU64 = AtomicU64::new(0);

fn mci_send(cmd: &str) -> Result<String, String> {
    let wide_cmd = wide(cmd);
    let mut buf = [0u16; 256];
    let code = unsafe {
        mciSendStringW(
            PCWSTR(wide_cmd.as_ptr()),
            Some(&mut buf[..]),
            None,
        )
    };
    if code != 0 {
        return Err(format!("MCI 播放失败（错误 {code}）"));
    }
    let text = String::from_utf16_lossy(&buf);
    Ok(text
        .trim_matches(char::from(0))
        .trim()
        .to_string())
}

/// 播放音频（MP3 / WAV）。返回 Ok(true)=播完，Ok(false)=被取消。
pub fn play_audio(
    audio: &[u8],
    data_dir: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, String> {
    if audio.is_empty() {
        return Err("没有可播放的音频".into());
    }
    let (ext, mci_type) = if audio.starts_with(b"RIFF") {
        ("wav", "waveaudio")
    } else {
        ("mp3", "mpegvideo")
    };
    let dir = PathBuf::from(data_dir).join("translate").join("speech");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建语音临时目录失败：{e}"))?;
    let n = MCI_COUNTER.fetch_add(1, Ordering::SeqCst);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!(
        "speech-{}-{}-{}.{}",
        std::process::id(),
        millis,
        n,
        ext
    ));
    std::fs::write(&path, audio).map_err(|e| format!("写入语音文件失败：{e}"))?;
    let alias = format!("zephin_tts_{}_{}", std::process::id(), n);
    let result = (|| -> Result<bool, String> {
        let path_display = path.display().to_string().replace('"', "");
        mci_send(&format!(
            "open \"{path_display}\" type {mci_type} alias {alias}"
        ))?;
        mci_send(&format!("play {alias}"))?;
        loop {
            if cancelled() {
                let _ = mci_send(&format!("stop {alias}"));
                return Ok(false);
            }
            let mode = mci_send(&format!("status {alias} mode"))?;
            if mode.eq_ignore_ascii_case("stopped") || mode.eq_ignore_ascii_case("not ready") {
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(60));
        }
    })();
    let _ = mci_send(&format!("close {alias}"));
    let _ = std::fs::remove_file(&path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssml_contains_prosody_and_style() {
        let req = build_ssml_request("a < b", "zh-CN-XiaoxiaoNeural", 1.2, -5, "cheerful", "ts");
        assert!(req.contains("Path:ssml"));
        assert!(req.contains("rate='+20%'"));
        assert!(req.contains("pitch='-5Hz'"));
        assert!(req.contains("mstts:express-as style='cheerful'"));
        assert!(req.contains("a &lt; b"));
        let plain = build_ssml_request("hi", "en-US-AvaNeural", 0.7, 0, "general", "ts");
        assert!(!plain.contains("express-as"));
        assert!(plain.contains("rate='-30%'"));
        assert!(plain.contains("pitch='+0Hz'"));
    }

    #[test]
    fn split_long_text_by_sentence() {
        let short = "Hello world.";
        assert_eq!(split_for_speech(short), vec!["Hello world."]);
        let sentence = "这是第一句话。";
        let long = sentence.repeat(400);
        let chunks = split_for_speech(&long);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.chars().count() <= MAX_CHUNK_CHARS));
        assert!(chunks.iter().all(|c| c.ends_with('。')));
        assert_eq!(
            chunks.iter().map(|c| c.chars().count()).sum::<usize>(),
            sentence.chars().count() * 400
        );
    }
}
