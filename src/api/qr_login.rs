//! Baidu Passport QR code login flow for Baidu Netdisk (`BDUSS` + `STOKEN`).
//!
//! Sequence:
//! 1. `GET passport.baidu.com/v2/api/getqrcode` -> `sign` + `imgurl`
//! 2. Render QR matrix (preferring PNG module sampling from `imgurl`, falling
//!    back to pure-Rust ISO/IEC 18004 encoding of `wappass.baidu.com`)
//! 3. Long-poll `GET passport.baidu.com/channel/unicast?channel_id=<sign>`
//! 4. Exchange confirmed ticket `v` via `qrbdusslogin` and follow
//!    `v3/login/api/auth?tpl=netdisk` redirects if needed to harvest the
//!    `pan.baidu.com`-scoped `STOKEN`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use reqwest::header::{COOKIE, LOCATION, REFERER, SET_COOKIE, USER_AGENT};
use reqwest::{Client, Response, Url};
use serde_json::Value;

use crate::api::qrcode::QrMatrix;
use crate::config::{Account, DEFAULT_USER_AGENT};

const PASSPORT_BASE: &str = "https://passport.baidu.com";
const NETDISK_HOME: &str = "https://pan.baidu.com/disk/home";

#[derive(Debug, Clone)]
pub struct QrLoginSession {
    pub sign: String,
    pub gid: String,
    pub qr_url: String,
    pub img_url: String,
    pub matrix: QrMatrix,
    pub png_path: Option<PathBuf>,
    pub created_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QrPollStatus {
    /// QR code has not been scanned yet.
    Waiting,
    /// Phone scanned the QR code; awaiting user confirmation tap.
    Scanned,
    /// User confirmed on phone; `ticket` can now be exchanged for cookies.
    Confirmed { ticket: String },
    /// QR code expired or was rejected on phone.
    Expired,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedQrLoginPayload {
    pub code: String,
    pub message: String,
    pub bduss: Option<String>,
    pub ptoken: Option<String>,
    pub netdisk_stoken: Option<String>,
    pub generic_stoken: Option<String>,
    pub display_name: Option<String>,
}

pub struct QrLoginClient {
    http: Client,
    user_agent: String,
    cookies: HashMap<String, String>,
    pan_stoken: Option<String>,
}

impl QrLoginClient {
    pub fn new(user_agent: Option<&str>) -> Result<Self> {
        let ua = user_agent
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_USER_AGENT)
            .to_string();
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(40))
            .build()
            .context("初始化扫码登录 HTTP 客户端失败")?;
        Ok(Self {
            http,
            user_agent: ua,
            cookies: HashMap::new(),
            pan_stoken: None,
        })
    }

    /// Fetch a fresh QR login session (`sign`, image PNG, and decoded terminal matrix).
    pub async fn request_qr_session(&mut self, tmp_dir: Option<&Path>) -> Result<QrLoginSession> {
        let gid = uuid::Uuid::new_v4().to_string().to_uppercase();
        self.warmup_baiduid(&gid).await;

        let tt = Utc::now().timestamp_millis().to_string();
        let cb = format!("tangram_guid_{tt}");
        let mut url = Url::parse(&format!("{PASSPORT_BASE}/v2/api/getqrcode"))?;
        url.query_pairs_mut()
            .append_pair("lp", "pc")
            .append_pair("qrloginfrom", "pc")
            .append_pair("gid", &gid)
            .append_pair("callback", &cb)
            .append_pair("apiver", "v3")
            .append_pair("tt", &tt)
            .append_pair("tpl", "netdisk")
            .append_pair("_", &tt);

        let response = self.send_get(url, "https://pan.baidu.com/").await?;
        let text = response.text().await.context("读取二维码响应失败")?;
        let value = parse_jsonp(&text).context("解析二维码响应失败")?;
        let errno = value.get("errno").and_then(Value::as_i64).unwrap_or(-1);
        if errno != 0 {
            let msg = value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            bail!("获取登录二维码失败（errno={errno}）: {msg}");
        }
        let sign = value
            .get("sign")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if sign.is_empty() {
            bail!("获取登录二维码失败：响应缺少 sign");
        }
        let raw_img = value
            .get("imgurl")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let img_url = if raw_img.is_empty() {
            format!("{PASSPORT_BASE}/v2/api/qrcode?sign={sign}&lp=pc")
        } else if raw_img.starts_with("http://") || raw_img.starts_with("https://") {
            raw_img.to_string()
        } else if let Some(rest) = raw_img.strip_prefix("//") {
            format!("https://{rest}")
        } else {
            format!("https://{raw_img}")
        };
        let qr_url = format!("https://wappass.baidu.com/wp/?qrlogin=&sign={sign}");

        let (matrix, png_path) = self.fetch_or_build_matrix(&img_url, &qr_url, tmp_dir).await?;

        Ok(QrLoginSession {
            sign,
            gid,
            qr_url,
            img_url,
            matrix,
            png_path,
            created_at: Instant::now(),
        })
    }

    async fn warmup_baiduid(&mut self, gid: &str) {
        if self.cookies.contains_key("BAIDUID") {
            return;
        }
        let Ok(mut url) = Url::parse(&format!("{PASSPORT_BASE}/v2/api/")) else {
            return;
        };
        let tt = Utc::now().timestamp_millis().to_string();
        url.query_pairs_mut()
            .append_pair("getapi", "")
            .append_pair("tpl", "netdisk")
            .append_pair("apiver", "v3")
            .append_pair("tt", &tt)
            .append_pair("class", "login")
            .append_pair("gid", gid);
        let _ = self.send_get(url, "https://pan.baidu.com/").await;
    }

    async fn fetch_or_build_matrix(
        &mut self,
        img_url: &str,
        fallback_qr_url: &str,
        tmp_dir: Option<&Path>,
    ) -> Result<(QrMatrix, Option<PathBuf>)> {
        let mut png_path = None;
        if let Ok(parsed) = Url::parse(img_url) {
            if let Ok(resp) = self.send_get(parsed, "https://pan.baidu.com/").await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if let Some(dir) = tmp_dir {
                            png_path = save_private_png(dir, &bytes);
                        }
                        if let Ok(matrix) = QrMatrix::from_png_bytes(&bytes) {
                            return Ok((matrix, png_path));
                        }
                    }
                }
            }
        }
        let matrix = QrMatrix::encode_str(fallback_qr_url)?;
        Ok((matrix, png_path))
    }

    /// Perform one long-poll call against `passport.baidu.com/channel/unicast`.
    pub async fn poll_once(&mut self, session: &QrLoginSession) -> Result<QrPollStatus> {
        if session.created_at.elapsed() >= Duration::from_secs(290) {
            return Ok(QrPollStatus::Expired);
        }
        let tt = Utc::now().timestamp_millis().to_string();
        let cb = format!("tangram_guid_{tt}");
        let mut url = Url::parse(&format!("{PASSPORT_BASE}/channel/unicast"))?;
        url.query_pairs_mut()
            .append_pair("channel_id", &session.sign)
            .append_pair("tpl", "netdisk")
            .append_pair("gid", &session.gid)
            .append_pair("callback", &cb)
            .append_pair("apiver", "v3")
            .append_pair("tt", &tt)
            .append_pair("_", &tt);

        let response = match self.send_get(url, "https://pan.baidu.com/").await {
            Ok(resp) => resp,
            Err(err) if err.is_timeout() => return Ok(QrPollStatus::Waiting),
            Err(err) => return Err(err).context("轮询扫码状态失败"),
        };
        let text = response.text().await.context("读取扫码轮询响应失败")?;
        parse_unicast_status(&text)
    }

    /// Exchange the confirmed scan `ticket` (`v`) for `BDUSS` and a
    /// `pan.baidu.com`-scoped `STOKEN`.
    pub async fn exchange_ticket(
        &mut self,
        session: &QrLoginSession,
        ticket: &str,
    ) -> Result<Account> {
        let tt = Utc::now().timestamp_millis().to_string();
        let mut url = Url::parse(&format!("{PASSPORT_BASE}/v3/login/main/qrbdusslogin"))?;
        url.query_pairs_mut()
            .append_pair("v", &tt)
            .append_pair("bduss", ticket)
            .append_pair("u", NETDISK_HOME)
            .append_pair("loginVersion", "v4")
            .append_pair("qrcode", "1")
            .append_pair("tpl", "netdisk")
            .append_pair("apiver", "v3")
            .append_pair("tt", &tt)
            .append_pair("gid", &session.gid)
            .append_pair("traceid", "")
            .append_pair("callback", "bd__cbs__qrbduss");

        let response = self.send_get(url, "https://pan.baidu.com/").await?;
        let text = response.text().await.context("读取扫码登录换票响应失败")?;
        let parsed = parse_qrbdusslogin_payload(&text);

        if let Some(bduss) = parsed.bduss.as_deref().filter(|s| !s.is_empty()) {
            self.cookies.insert("BDUSS".to_string(), bduss.to_string());
        }
        if let Some(ptoken) = parsed.ptoken.as_deref().filter(|s| !s.is_empty()) {
            self.cookies
                .insert("PTOKEN".to_string(), ptoken.to_string());
        }
        if let Some(netdisk_stoken) = parsed.netdisk_stoken.as_deref().filter(|s| !s.is_empty()) {
            self.pan_stoken = Some(netdisk_stoken.to_string());
        }

        let bduss = self
            .cookies
            .get("BDUSS")
            .or_else(|| self.cookies.get("BDUSS_BFESS"))
            .cloned()
            .unwrap_or_default();
        if bduss.is_empty() {
            let detail = if !parsed.message.is_empty() {
                format!("（code={}：{}）", parsed.code, parsed.message)
            } else if !parsed.code.is_empty() {
                format!("（code={}）", parsed.code)
            } else {
                String::new()
            };
            bail!("扫码换取 BDUSS 失败{detail}，可能触发百度安全校验，请改用浏览器 Cookie 粘贴登录");
        }

        // Follow Baidu Passport SSO auth redirect to mint/confirm the
        // `pan.baidu.com`-scoped STOKEN cookie.
        if self.pan_stoken.is_none() {
            self.fetch_netdisk_stoken().await;
        }

        let stoken = self
            .pan_stoken
            .clone()
            .or(parsed.netdisk_stoken)
            .or(parsed.generic_stoken)
            .or_else(|| self.cookies.get("STOKEN").cloned())
            .unwrap_or_default();
        if stoken.is_empty() {
            bail!("扫码已获取 BDUSS，但未能换取网盘域 STOKEN；请改用浏览器 Cookie 粘贴登录");
        }

        let baiduid = self
            .cookies
            .get("BAIDUID")
            .or_else(|| self.cookies.get("BAIDUID_BFESS"))
            .cloned()
            .unwrap_or_default();

        Ok(Account {
            uid: 0,
            name: parsed.display_name.unwrap_or_default(),
            bduss,
            stoken,
            baiduid,
            access_token: String::new(),
        })
    }

    async fn fetch_netdisk_stoken(&mut self) {
        let Ok(mut url) = Url::parse(&format!("{PASSPORT_BASE}/v3/login/api/auth")) else {
            return;
        };
        url.query_pairs_mut()
            .append_pair("return_type", "3")
            .append_pair("tpl", "netdisk")
            .append_pair("u", NETDISK_HOME);

        let mut current = url;
        for _ in 0..8 {
            let Ok(resp) = self.send_get(current.clone(), "https://pan.baidu.com/").await else {
                break;
            };
            if self.pan_stoken.is_some() {
                break;
            }
            if !resp.status().is_redirection() {
                break;
            }
            let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                break;
            };
            let Ok(next) = current.join(loc) else {
                break;
            };
            current = next;
        }
    }

    async fn send_get(&mut self, url: Url, referer: &str) -> Result<Response, reqwest::Error> {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let mut req = self
            .http
            .get(url)
            .header(USER_AGENT, &self.user_agent)
            .header(REFERER, referer);
        let cookie_header = self.cookie_header_for_host(&host);
        if !cookie_header.is_empty() {
            req = req.header(COOKIE, cookie_header);
        }
        let resp = req.send().await?;
        self.absorb_set_cookies(&host, resp.headers());
        Ok(resp)
    }

    fn cookie_header_for_host(&self, host: &str) -> String {
        let mut pairs: Vec<String> = self
            .cookies
            .iter()
            .filter(|(k, _)| !(host.ends_with("pan.baidu.com") && k.as_str() == "STOKEN"))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        if host.ends_with("pan.baidu.com") {
            if let Some(stoken) = &self.pan_stoken {
                pairs.push(format!("STOKEN={stoken}"));
            }
        }
        pairs.join("; ")
    }

    fn absorb_set_cookies(&mut self, request_host: &str, headers: &reqwest::header::HeaderMap) {
        for raw in headers.get_all(SET_COOKIE) {
            let Ok(text) = raw.to_str() else {
                continue;
            };
            let Some((name, value, domain)) = parse_set_cookie(text) else {
                continue;
            };
            if value.is_empty() || value.eq_ignore_ascii_case("deleted") {
                continue;
            }
            let target_domain = domain.as_deref().unwrap_or(request_host);
            if name.eq_ignore_ascii_case("STOKEN")
                && target_domain.to_ascii_lowercase().contains("pan.baidu.com")
            {
                self.pan_stoken = Some(value.clone());
                continue;
            }
            self.cookies.insert(name, value);
        }
    }
}

fn save_private_png(tmp_dir: &Path, bytes: &[u8]) -> Option<PathBuf> {
    std::fs::create_dir_all(tmp_dir).ok()?;
    let path = tmp_dir.join("pcstui-login-qr.png");
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path).ok()?;
    std::io::Write::write_all(&mut file, bytes).ok()?;
    Some(path)
}

pub fn cleanup_qr_png(path: Option<&Path>) {
    if let Some(p) = path {
        let _ = std::fs::remove_file(p);
    }
}

pub fn parse_set_cookie(header: &str) -> Option<(String, String, Option<String>)> {
    let mut parts = header.split(';');
    let first = parts.next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim().to_string();
    let value = value.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let mut domain = None;
    for attr in parts {
        let attr = attr.trim();
        if let Some((k, v)) = attr.split_once('=') {
            if k.trim().eq_ignore_ascii_case("domain") {
                domain = Some(v.trim().trim_start_matches('.').to_string());
            }
        }
    }
    Some((name, value, domain))
}

/// Strip an optional JSONP wrapper like `tangram_guid_123({...});` and parse JSON.
pub fn parse_jsonp(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Ok(val);
    }
    if let (Some(start), Some(end)) = (trimmed.find('('), trimmed.rfind(')')) {
        if start < end {
            let inner = trimmed[start + 1..end].trim();
            if let Ok(val) = serde_json::from_str::<Value>(inner) {
                return Ok(val);
            }
            // Baidu `qrbdusslogin` occasionally emits JS-style single-quoted strings.
            let normalized = normalize_js_single_quotes(inner);
            if let Ok(val) = serde_json::from_str::<Value>(&normalized) {
                return Ok(val);
            }
        }
    }
    let normalized = normalize_js_single_quotes(trimmed);
    serde_json::from_str::<Value>(&normalized)
        .map_err(|err| anyhow!("无法解析 JSON/JSONP 响应: {err}"))
}

/// Convert JS-style single-quoted string literals (`'foo'`) into JSON double-quoted
/// literals (`"foo"`), preserving already double-quoted strings.
fn normalize_js_single_quotes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_double = false;
    let mut in_single = false;
    while let Some(ch) = chars.next() {
        if in_double {
            out.push(ch);
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            match ch {
                '\\' => {
                    if let Some(next) = chars.next() {
                        if next == '\'' {
                            out.push('\'');
                        } else {
                            out.push('\\');
                            out.push(next);
                        }
                    }
                }
                '"' => {
                    out.push('\\');
                    out.push('"');
                }
                '\'' => {
                    out.push('"');
                    in_single = false;
                }
                other => out.push(other),
            }
        } else {
            match ch {
                '"' => {
                    in_double = true;
                    out.push('"');
                }
                '\'' => {
                    in_single = true;
                    out.push('"');
                }
                other => out.push(other),
            }
        }
    }
    out
}

pub fn parse_unicast_status(raw: &str) -> Result<QrPollStatus> {
    let value = parse_jsonp(raw).context("解析 unicast 响应失败")?;
    let errno = value.get("errno").and_then(Value::as_i64).unwrap_or(-1);
    match errno {
        1 => Ok(QrPollStatus::Waiting),
        2 => Ok(QrPollStatus::Expired),
        0 => {
            let channel_v = match value.get("channel_v") {
                Some(Value::String(s)) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
                Some(obj @ Value::Object(_)) => obj.clone(),
                _ => Value::Null,
            };
            let status = channel_v
                .get("status")
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            match status {
                0 => {
                    let ticket = channel_v
                        .get("v")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if ticket.is_empty() {
                        Ok(QrPollStatus::Waiting)
                    } else {
                        Ok(QrPollStatus::Confirmed { ticket })
                    }
                }
                1 => Ok(QrPollStatus::Scanned),
                2 => Ok(QrPollStatus::Expired),
                _ => Ok(QrPollStatus::Waiting),
            }
        }
        other => bail!("扫码轮询返回异常状态（errno={other}）"),
    }
}

pub fn parse_qrbdusslogin_payload(raw: &str) -> ParsedQrLoginPayload {
    let mut result = ParsedQrLoginPayload::default();
    let Ok(value) = parse_jsonp(raw) else {
        return result;
    };
    if let Some(code) = value
        .get("code")
        .or_else(|| value.get("errno"))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
    {
        result.code = code;
    }
    if let Some(msg) = value
        .get("message")
        .or_else(|| value.get("msg"))
        .and_then(Value::as_str)
    {
        result.message = msg.to_string();
    }

    let data = value.get("data").unwrap_or(&value);
    let session = data.get("session").unwrap_or(data);
    let user = data.get("user").unwrap_or(data);

    result.bduss = session
        .get("bduss")
        .or_else(|| session.get("BDUSS"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    result.ptoken = session
        .get("ptoken")
        .or_else(|| session.get("PTOKEN"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    result.generic_stoken = session
        .get("stoken")
        .or_else(|| session.get("STOKEN"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    result.display_name = user
        .get("displayName")
        .or_else(|| user.get("userName"))
        .or_else(|| user.get("username"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(stoken_list) = session.get("stokenList") {
        result.netdisk_stoken = extract_netdisk_stoken(stoken_list);
    }

    result
}

fn extract_netdisk_stoken(value: &Value) -> Option<String> {
    let entries: Vec<String> = match value {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        Value::String(raw) => {
            let cleaned = raw.replace("&quot;", "\"");
            if let Ok(arr) = serde_json::from_str::<Vec<String>>(&cleaned) {
                arr
            } else {
                let normalized = normalize_js_single_quotes(&cleaned);
                serde_json::from_str::<Vec<String>>(&normalized).unwrap_or_else(|_| {
                    cleaned
                        .trim_matches(|c| c == '[' || c == ']')
                        .split(',')
                        .map(|s| s.trim().trim_matches('"').trim_matches('\'').to_string())
                        .collect()
                })
            }
        }
        _ => Vec::new(),
    };

    for entry in entries {
        if let Some((service, token)) = entry.split_once('#') {
            if service.trim().eq_ignore_ascii_case("netdisk") && !token.trim().is_empty() {
                return Some(token.trim().to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unicast_states() {
        assert_eq!(
            parse_unicast_status(r#"tangram_guid_1({"errno":1,"errmsg":"timeout"})"#).unwrap(),
            QrPollStatus::Waiting
        );
        assert_eq!(
            parse_unicast_status(r#"tangram_guid_2({"errno":0,"channel_v":"{\"status\":1}"})"#)
                .unwrap(),
            QrPollStatus::Scanned
        );
        assert_eq!(
            parse_unicast_status(
                r#"tangram_guid_3({"errno":0,"channel_v":"{\"status\":0,\"v\":\"TICKET_ABC\"}"})"#
            )
            .unwrap(),
            QrPollStatus::Confirmed {
                ticket: "TICKET_ABC".to_string()
            }
        );
        assert_eq!(
            parse_unicast_status(r#"tangram_guid_4({"errno":2})"#).unwrap(),
            QrPollStatus::Expired
        );
    }

    #[test]
    fn parses_qrbdusslogin_with_single_quoted_stoken_list() {
        let raw = r#"bd__cbs__qrbduss({'code':'110000','message':'','data':{'session':{'bduss':'MY_BDUSS','ptoken':'MY_PTOKEN','stoken':'PASSPORT_STOKEN','stokenList':'["tb#TB_TOK","netdisk#PAN_STOKEN_123"]'},'user':{'displayName':'测试用户'}}})"#;
        let parsed = parse_qrbdusslogin_payload(raw);
        assert_eq!(parsed.code, "110000");
        assert_eq!(parsed.bduss.as_deref(), Some("MY_BDUSS"));
        assert_eq!(parsed.ptoken.as_deref(), Some("MY_PTOKEN"));
        assert_eq!(parsed.netdisk_stoken.as_deref(), Some("PAN_STOKEN_123"));
        assert_eq!(parsed.display_name.as_deref(), Some("测试用户"));
    }

    #[test]
    fn parses_set_cookie_with_domain_scoping() {
        let (name, val, domain) =
            parse_set_cookie("STOKEN=abc123; Path=/; Domain=.pan.baidu.com; HttpOnly").unwrap();
        assert_eq!(name, "STOKEN");
        assert_eq!(val, "abc123");
        assert_eq!(domain.as_deref(), Some("pan.baidu.com"));
    }
}
