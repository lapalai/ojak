//! 허브 HTTP 서버. 연결마다 스레드 하나, 동시 연결은 64개까지예요.
//!
//! 이 기기 안 주소에만 열리고, 다른 기기의 요청은 같은 기기의 cloudflared가 넘겨줘요. Cloudflare Access를
//! 거친 요청에는 `Cf-Access-Jwt-Assertion`이 붙어요. 이 헤더가 없으면 Access가 꺼졌거나 우회 정책인 것이라 받지 않아요
//! (서명 검증은 cloudflared의 `access.required`가 해요. 여기서는 설정이 빠진 것을 알아채는 용도예요).
//!
//! 사람이 쓰는 경로(`healthz`·`pair`·`accounts`)는 본문 1 MiB까지만 받아요. `native` 경로는 같은 기기의
//! `aam-service` 내부 listener로 전달하는 프록시예요. 요청 본문(1 MiB 이하)은 전달 전에 다 받아서,
//! 받다 끊긴 요청이 내부 listener에 반쯤 전달되는 일이 없게 해요. 응답은 상대가 보낸 길이·chunked 그대로
//! 버퍼 없이 흘려요. 요청을 다른 계정이나 다시 보내는 일은 하지 않아요.
//!
//! `api/<계정>/…` 경로는 허브에 등록된 API 키 계정으로 모델 요청을 중계해요(키는 허브 밖으로 나가지 않아요).
//! 본문은 64 MiB까지 받고, 응답은 길게 이어지는 스트림이라 읽기 대기를 5분까지 줘요. 모델 스트림이 연결을 오래
//! 붙잡으므로 이 경로의 동시 연결은 따로 세요(`MAX_API_CONNECTIONS`). `native` 경로는 구독 계정만 받아요: 서비스의
//! `/native/<API 키 계정>`은 키를 내주므로, API 계정 ID가 이 경로로 들어오면 서비스에 닿기 전에 404로 막아요.
//! 허브가 요청을 서비스에 쓰기 전에 거절한 응답에는 모두 `"submitted": false`가 있어요(기기가 다른 키로 안전하게 넘어가는 근거).

use crate::usage;
use crate::state::{normalize_code, validate_name, Auth, Collected, Store};
use aam_protocol::{hub::MARKER_HEADER, now_ms, ApiError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{ErrorKind, Read, Write},
    net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicI64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

pub const MAX_CONNECTIONS: usize = 64;
const HEAD_LIMIT: usize = 16 * 1024;
const BODY_LIMIT: usize = 1024 * 1024;
/// 사용량 업로드(`usage`)는 행 4000개까지라 본문이 커질 수 있어요.
const USAGE_BODY_LIMIT: usize = 4 * 1024 * 1024;
/// 인터넷에 열린 승인 요청 listener의 본문 한도.
const CLAIM_BODY_LIMIT: usize = 4 * 1024;
/// 승인하는 쪽이 `aam-hub approve`(이 기기의 허브 CLI)일 때의 승인자 이름. 기기 ID는 8자리 hex라 겹치지 않아요.
pub const HOST_APPROVER: &str = "host";
const UPSTREAM_HEAD_LIMIT: usize = 64 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(45);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// `api/` 경로의 본문 한도. 서비스의 `MAX_BODY`와 같아요.
const API_BODY_LIMIT: usize = 64 * 1024 * 1024;
/// `api/` 경로의 본문 수신 마감(머리를 받은 뒤부터).
const API_BODY_TIMEOUT: Duration = Duration::from_secs(120);
/// 서비스의 `UPSTREAM_READ_TIMEOUT`과 같아요. 토큰 사이 간격 기준이에요.
const API_UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(300);
const API_WRITE_TIMEOUT: Duration = Duration::from_secs(300);
/// `api/` 경로의 동시 연결 상한. 모델 스트림은 오래 붙잡으므로 전체 `MAX_CONNECTIONS`와 따로 세어 기존 경로가 굶지 않게 해요.
pub const MAX_API_CONNECTIONS: usize = 32;
const PAIR_FAILURE_LIMIT: usize = 5;
const PAIR_WINDOW_MS: i64 = 10 * 60 * 1000;
const FAILURE_TABLE_LIMIT: usize = 4096;
const AUTH_LOG_INTERVAL_MS: i64 = 5_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HubAccount {
    pub id: String,
    pub provider: String,
    pub identity_key: String,
    pub account_key: String,
    /// 이 기기의 공식 CLI 로그인 상태(`ok` · `unknown` · `failing`). 예전 서비스는 값을 주지 않아 `unknown`이다.
    #[serde(default = "unknown_auth")]
    pub auth: String,
    /// 이 기기가 조회한 Codex 크레딧 관측. 받는 기기의 크레딧 전환 판단에 쓴다. 예전 서비스는 주지 않는다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<aam_protocol::CreditsState>,
    /// 자동으로 쓸 초기화권 중 가장 이른 만료 시각. 받는 기기의 우선 배정에 쓴다. 자동 사용이 꺼졌거나 예전 서비스면 없다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coupon_expires_at: Option<i64>,
}

fn unknown_auth() -> String {
    "unknown".into()
}

/// 이 기기의 허브가 내줄 수 있는 API 키 계정. 키 값은 없고 식별 정보뿐이에요.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiAccount {
    pub id: String,
    pub provider: String,
    pub account_key: String,
}

/// 이 기기의 `aam-service`가 알려 주는 "지금 쓸 수 있는 계정"과 내부 listener 포트.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub native_port: u16,
    pub accounts: Vec<HubAccount>,
    /// 중계할 수 있는 API 키 계정. 예전 서비스는 주지 않아 빈 목록이다.
    #[serde(default)]
    pub api_accounts: Vec<ApiAccount>,
    /// 이 허브 기기의 추가 과금 옵트인(크레딧·API 키). 받는 기기는 허브 계정에 자기 정책 대신 이 값을 쓴다. 예전 서비스는 주지 않는다.
    #[serde(default)]
    pub billing: Option<Value>,
}

/// 허브가 의존하는 로컬 서비스. 시험에서는 고정 값으로 바꿔 끼워요.
pub trait Backend: Send + Sync {
    fn listing(&self) -> Result<Listing, ApiError>;
    /// `bridge-native.token` 내용. 요청마다 읽고 오래 들고 있지 않아요.
    fn native_token(&self) -> Option<String>;
    /// 다른 기기들의 계정별 대화 수를 이 기기 서비스에 알리고, 이 기기의 대화 수를 받아요.
    fn exchange_load(&self, others: &Load) -> Result<Load, ApiError>;
}

/// 계정 별칭별 진행 중 대화 수. 누가 무슨 대화를 하는지는 담지 않아요.
pub type Load = std::collections::BTreeMap<String, u32>;
/// 이보다 오래 소식이 없는 기기의 대화 수는 빼요(기기는 10~30초마다 알려요).
const LOAD_TTL: Duration = Duration::from_secs(75);
/// 한 번에 주고받는 계정 수. 서비스와 기기도 이보다 많으면 받지 않아요.
const LOAD_KEYS: usize = 256;

fn parse_load(value: &Value) -> Option<Load> {
    let rows = value.get("active")?.as_object().filter(|rows| rows.len() <= LOAD_KEYS)?;
    rows.iter()
        .map(|(key, count)| {
            let known = key.len() == 12 && key.bytes().all(|byte| byte.is_ascii_hexdigit());
            Some((key.clone(), count.as_u64().filter(|count| known && *count <= 10_000)? as u32))
        })
        .collect()
}

fn add_load(total: &mut Load, load: &Load) {
    for (key, count) in load {
        let sum = total.entry(key.clone()).or_default();
        *sum = sum.saturating_add(*count).min(10_000);
    }
}

pub struct Hub {
    store: Store,
    backend: Box<dyn Backend>,
    /// Cloudflare Access를 거친 요청만 받을지. 시험에서만 끈다.
    access_check: bool,
    failures: Mutex<HashMap<IpAddr, Vec<i64>>>,
    /// 기기별로 마지막에 알려 준 대화 수. 허브가 다시 켜지면 기기들이 곧 다시 채워요.
    loads: Mutex<HashMap<String, (Instant, Load)>>,
    last_auth_log: AtomicI64,
    open: AtomicUsize,
    /// 승인 요청 listener의 연결 수. 인터넷에서 오는 연결이 기기용 listener의 한도를 쓰지 못하게 따로 세요.
    claim_open: AtomicUsize,
    /// `api/` 경로를 처리 중인 연결 수.
    api_open: AtomicUsize,
    #[cfg(unix)]
    gate: aam_protocol::handoff::Gate,
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    content_length: usize,
    /// 머리를 읽다 같이 받은 본문 앞부분.
    early: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }
}

enum Refusal {
    /// 응답을 보내고 닫아요.
    Reply(u16, &'static str, &'static str),
    /// 상대가 먼저 끊었거나 너무 느려요. 응답하지 않고 닫아요.
    Drop,
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Service Unavailable",
    }
}

/// 허브가 만든 모든 응답에는 `MARKER_HEADER`가 붙어요. 기기는 이것으로 Cloudflare가 대신 만든 응답과 구분해요.
fn respond(stream: &mut TcpStream, status: u16, body: &Value) {
    let text = body.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\n{MARKER_HEADER}: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        reason(status),
        text.len()
    );
    finish(stream);
}

/// 본문 없는 응답(204).
fn respond_empty(stream: &mut TcpStream, status: u16) {
    let _ = write!(stream, "HTTP/1.1 {status} {}\r\nCache-Control: no-store\r\n{MARKER_HEADER}: 1\r\nConnection: close\r\n\r\n", reason(status));
    finish(stream);
}

/// 승인 요청 ID: 32자리 소문자 hex.
fn claim_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// 허브가 요청을 서비스에 쓰기 전에 낸 오류. `"submitted": false`는 모델 요청이 공급자에 가지 않았다는 보장이에요.
fn respond_error(stream: &mut TcpStream, status: u16, code: &str, message: &str) {
    respond(stream, status, &json!({"error": {"code": code, "message": message, "submitted": false}}));
}

/// 요청을 서비스에 쓴 뒤 실패한 경우. 서비스가 받아서 공급자에 보냈는지 알 수 없어요.
fn respond_error_sent(stream: &mut TcpStream, status: u16, code: &str, message: &str) {
    respond(stream, status, &json!({"error": {"code": code, "message": message, "submitted": true}}));
}

/// 쓰기를 닫은 뒤 남은 요청 바이트를 조금 버려서, 읽지 않은 데이터 때문에 RST가 나가 응답이 사라지는 일을 막아요.
fn finish(stream: &mut TcpStream) {
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let mut sink = [0u8; 4096];
    let mut total = 0usize;
    while total < 64 * 1024 {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(count) => total += count,
        }
    }
}

fn arm_read(stream: &TcpStream, deadline: Instant) -> bool {
    let left = deadline.saturating_duration_since(Instant::now());
    !left.is_zero() && stream.set_read_timeout(Some(left)).is_ok()
}

fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n").map(|index| index + 4)
}

fn read_request(stream: &mut TcpStream, deadline: Instant, body_limit: impl Fn(&str) -> usize) -> Result<Request, Refusal> {
    let mut buffer = Vec::with_capacity(2048);
    let end = loop {
        if let Some(end) = head_end(&buffer) {
            break end;
        }
        if buffer.len() > HEAD_LIMIT {
            return Err(Refusal::Reply(431, "HUB_REQUEST_TOO_LARGE", "요청 머리가 너무 커요."));
        }
        if !arm_read(stream, deadline) {
            return Err(Refusal::Drop);
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return Err(Refusal::Drop),
            Ok(count) => buffer.extend_from_slice(&chunk[..count]),
        }
    };
    if end > HEAD_LIMIT {
        return Err(Refusal::Reply(431, "HUB_REQUEST_TOO_LARGE", "요청 머리가 너무 커요."));
    }
    let bad = || Refusal::Reply(400, "HUB_BAD_REQUEST", "요청 형식이 맞지 않아요.");
    let head = std::str::from_utf8(&buffer[..end - 4]).map_err(|_| bad())?;
    let mut lines = head.split("\r\n");
    let line = lines.next().ok_or_else(bad)?;
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next().ok_or_else(bad)?, parts.next().ok_or_else(bad)?, parts.next().ok_or_else(bad)?);
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        return Err(bad());
    }
    if method.is_empty() || method.len() > 10 || !method.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return Err(bad());
    }
    if !target.starts_with('/') || target.bytes().any(|byte| byte <= b' ' || byte == 0x7f) {
        return Err(bad());
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(bad)?;
        if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)) {
            return Err(bad());
        }
        headers.push((name.to_string(), value.trim().to_string()));
    }
    let mut request = Request { method: method.to_string(), path: path.to_string(), query: query.to_string(), headers, content_length: 0, early: Vec::new() };
    if request.header("transfer-encoding").is_some() {
        return Err(Refusal::Reply(411, "HUB_LENGTH_REQUIRED", "본문은 Content-Length로 보내 주세요."));
    }
    let mut lengths = request.headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case("content-length")).map(|(_, value)| value.as_str());
    if let Some(first) = lengths.next() {
        if lengths.any(|other| other != first) || first.is_empty() || !first.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(bad());
        }
        request.content_length = first.parse::<usize>().map_err(|_| Refusal::Reply(413, "HUB_REQUEST_TOO_LARGE", "요청 본문이 너무 커요."))?;
    }
    if request.content_length > body_limit(&request.path) {
        return Err(Refusal::Reply(413, "HUB_REQUEST_TOO_LARGE", "요청 본문이 너무 커요."));
    }
    request.early = buffer[end..].to_vec();
    Ok(request)
}

fn read_body(stream: &mut TcpStream, request: &mut Request, deadline: Instant) -> Result<Vec<u8>, Refusal> {
    let mut body = std::mem::take(&mut request.early);
    if body.len() > request.content_length {
        return Err(Refusal::Reply(400, "HUB_BAD_REQUEST", "요청 형식이 맞지 않아요."));
    }
    while body.len() < request.content_length {
        if !arm_read(stream, deadline) {
            return Err(Refusal::Drop);
        }
        let mut chunk = [0u8; 8192];
        let want = chunk.len().min(request.content_length - body.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) | Err(_) => return Err(Refusal::Drop),
            Ok(count) => body.extend_from_slice(&chunk[..count]),
        }
    }
    Ok(body)
}

fn bearer(request: &Request) -> Option<&str> {
    let value = request.header("authorization")?;
    let (scheme, token) = value.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty() && token.trim().len() <= 256).then(|| token.trim())
}

/// 프록시로 넘길 경로 조각인지: 안전한 글자뿐이고 `.`·`..`·빈 조각이 없어요.
fn safe_rest(rest: &str) -> bool {
    !rest.is_empty()
        && rest.split('/').all(|segment| !segment.is_empty() && segment != "." && segment != ".." && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)))
}

const HOP_BY_HOP: [&str; 9] = ["connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "proxy-connection", "te", "trailer", "upgrade", "expect"];
/// 내부 listener로 넘기는 요청 헤더. Cloudflare가 붙인 헤더(접속 주소, Access 토큰 등)는 넘기지 않아요.
const FORWARDED: [&str; 4] = ["accept", "content-type", "if-none-match", "omp-auth-broker-capabilities"];

impl Hub {
    pub fn new(store: Store, backend: Box<dyn Backend>, access_check: bool) -> Self {
        Self { store, backend, access_check, failures: Mutex::new(HashMap::new()), loads: Mutex::new(HashMap::new()), last_auth_log: AtomicI64::new(0), open: AtomicUsize::new(0), claim_open: AtomicUsize::new(0), api_open: AtomicUsize::new(0), #[cfg(unix)] gate: Default::default() }
    }

    /// 버전 교대 때 연결 받기를 멈추는 스위치.
    #[cfg(unix)]
    pub fn gate(&self) -> &aam_protocol::handoff::Gate {
        &self.gate
    }

    /// 받은 요청을 모두 마쳤는지.
    #[cfg(unix)]
    pub fn idle(&self) -> bool {
        self.open.load(Ordering::SeqCst) == 0 && self.claim_open.load(Ordering::SeqCst) == 0
    }

    /// 기기용 연결을 받는 루프(Access + 기기 키). 돌려주지 않아요.
    pub fn serve(self: &Arc<Self>, listener: TcpListener) {
        self.accept_loop(listener, false);
    }

    /// 승인 요청 전용 listener의 루프(Access 없음, 공개 경로 셋만). 돌려주지 않아요.
    pub fn serve_claims(self: &Arc<Self>, listener: TcpListener) {
        self.accept_loop(listener, true);
    }

    fn accept_loop(self: &Arc<Self>, listener: TcpListener, claims: bool) {
        loop {
            #[cfg(unix)]
            let incoming = self.gate.accept_tcp(&listener);
            #[cfg(not(unix))]
            let incoming = listener.accept().map(|(stream, _)| stream);
            let Ok(mut stream) = incoming else { continue };
            let open = if claims { &self.claim_open } else { &self.open };
            if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                open.fetch_sub(1, Ordering::SeqCst);
                respond_error(&mut stream, 503, "HUB_BUSY", "허브 연결이 가득 찼어요. 잠시 뒤에 다시 시도해 주세요.");
                continue;
            }
            let hub = Arc::clone(self);
            let spawned = std::thread::Builder::new().name("hub-conn".into()).spawn(move || {
                if claims {
                    hub.handle_claims(stream);
                    hub.claim_open.fetch_sub(1, Ordering::SeqCst);
                } else {
                    hub.handle(stream);
                    hub.open.fetch_sub(1, Ordering::SeqCst);
                }
            });
            if spawned.is_err() {
                open.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    pub fn handle(&self, mut stream: TcpStream) {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
        let socket_peer = stream.peer_addr().map(|address| address.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let mut request = match read_request(&mut stream, deadline, device_body_limit) {
            Ok(request) => request,
            Err(Refusal::Reply(status, code, message)) => return respond_error(&mut stream, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let route = request.path.strip_prefix("/hub/v1/").map(str::to_string);
        let Some(route) = route else {
            return respond_error(&mut stream, 404, "HUB_NOT_FOUND", "없는 주소예요.");
        };
        match (request.method.as_str(), route.as_str()) {
            ("GET", "healthz") => return respond(&mut stream, 200, &json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "worker": if cfg!(unix) { Some(std::process::id()) } else { None }})),
            (_, "healthz") => return respond_error(&mut stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 GET만 받아요."),
            _ => {}
        }
        if self.access_check && request.header("cf-access-jwt-assertion").is_none_or(|value| value.trim().is_empty()) {
            self.log_throttled("hub access-missing");
            return respond_error(&mut stream, 403, "HUB_ACCESS_REQUIRED", "Cloudflare Access를 거치지 않은 요청이에요. 허브 주소에 Access 애플리케이션과 Service Auth 정책이 걸려 있는지 확인해 주세요.");
        }
        // 연결은 모두 같은 기기의 cloudflared에서 오므로, 틀린 코드 잠금은 Cloudflare가 적어 준 실제 기기 주소로 나눠요.
        let peer = request.header("cf-connecting-ip").and_then(|value| value.trim().parse().ok()).unwrap_or(socket_peer);
        match (request.method.as_str(), route.as_str()) {
            ("POST", "pair") => return self.pair(&mut stream, &mut request, peer, deadline),
            (_, "pair") => return respond_error(&mut stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 POST만 받아요."),
            _ => {}
        }
        let device = match self.authenticate(&request) {
            Ok(device) => device,
            Err((status, code, message)) => return respond_error(&mut stream, status, code, &message),
        };
        if route == "approvals" {
            return self.approvals(&mut stream, &mut request, &device, deadline);
        }
        if route == "usage" {
            return self.usage(&mut stream, &mut request, &device, deadline);
        }
        if route == "load" {
            return self.load(&mut stream, &mut request, &device, deadline);
        }
        if route == "accounts" {
            if request.method != "GET" {
                return respond_error(&mut stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 GET만 받아요.");
            }
            return match self.listing() {
                Ok(listing) => {
                    let mut body = json!({"accounts": listing.accounts, "apiAccounts": listing.api_accounts});
                    if let Some(billing) = listing.billing {
                        body["billing"] = billing;
                    }
                    respond(&mut stream, 200, &body)
                }
                Err((status, code, message)) => respond_error(&mut stream, status, code, &message),
            };
        }
        if let Some(rest) = route.strip_prefix("native/") {
            return self.proxy(&mut stream, &mut request, rest, deadline);
        }
        if let Some(rest) = route.strip_prefix("api/") {
            return self.api_proxy(&mut stream, &mut request, rest);
        }
        respond_error(&mut stream, 404, "HUB_NOT_FOUND", "없는 주소예요.");
    }

    /// 승인 요청 전용 listener의 연결 하나. 공개 경로 셋(`claims`, `claims/<32 hex>`)만 받고 나머지는 404예요.
    /// Access 헤더는 보지 않아요(Bypass 앱 아래라 Access가 JWT를 주지 않아요).
    pub fn handle_claims(&self, mut stream: TcpStream) {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
        let socket_peer = stream.peer_addr().map(|address| address.ip()).unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let mut request = match read_request(&mut stream, deadline, |_| CLAIM_BODY_LIMIT) {
            Ok(request) => request,
            Err(Refusal::Reply(status, code, message)) => return respond_error(&mut stream, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let not_found = |stream: &mut TcpStream| respond_error(stream, 404, "HUB_NOT_FOUND", "없는 주소예요.");
        let Some(route) = request.path.strip_prefix("/hub/v1/claims") else { return not_found(&mut stream) };
        let id = match route.strip_prefix('/') {
            None if route.is_empty() => None,
            Some(id) if claim_id(id) => Some(id.to_string()),
            _ => return not_found(&mut stream),
        };
        let peer = request.header("cf-connecting-ip").and_then(|value| value.trim().parse().ok()).unwrap_or(socket_peer);
        match (request.method.as_str(), id) {
            ("POST", None) => self.claim_create(&mut stream, &mut request, peer, deadline),
            ("GET", Some(id)) => self.claim_collect(&mut stream, &request, &id),
            ("DELETE", Some(id)) => self.claim_cancel(&mut stream, &request, &id),
            (_, None) => respond_error(&mut stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 POST만 받아요."),
            (_, Some(_)) => respond_error(&mut stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 GET과 DELETE만 받아요."),
        }
    }

    fn claim_create(&self, stream: &mut TcpStream, request: &mut Request, peer: IpAddr, deadline: Instant) {
        let body = match read_body(stream, request, deadline) {
            Ok(body) => body,
            Err(Refusal::Reply(status, code, message)) => return respond_error(stream, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let Ok(value) = serde_json::from_slice::<Value>(&body) else {
            return respond_error(stream, 400, "HUB_BAD_REQUEST", "요청 본문은 {\"name\":…} 형식의 JSON이어야 해요.");
        };
        let Some(name) = value.get("name").and_then(Value::as_str).and_then(validate_name) else {
            return respond_error(stream, 400, "HUB_NAME_INVALID", "기기 이름은 제어 문자 없이 1자에서 60자 사이여야 해요.");
        };
        match self.store.create_claim(&name, &peer.to_string(), now_ms()) {
            Ok(claim) => {
                self.log_throttled("hub claim-created");
                respond(stream, 201, &json!({"claimId": claim.id, "secret": claim.secret, "code": claim.code, "expiresAt": claim.expires_at}));
            }
            Err(failure) if failure.code == "HUB_CLAIM_LIMITED" => respond_error(stream, 429, "HUB_CLAIM_LIMITED", &failure.message),
            Err(failure) => respond_error(stream, 500, &failure.code, &failure.message),
        }
    }

    fn claim_missing(stream: &mut TcpStream) {
        respond_error(stream, 404, "HUB_CLAIM_NOT_FOUND", "이 승인 요청을 찾지 못했어요. 만료됐거나 이미 받았거나 취소됐을 수 있어요. 새로 요청해 주세요.");
    }

    fn claim_collect(&self, stream: &mut TcpStream, request: &Request, id: &str) {
        let Some(secret) = bearer(request) else { return Self::claim_missing(stream) };
        match self.store.collect_claim(id, secret, now_ms()) {
            Ok(Collected::Missing) => Self::claim_missing(stream),
            Ok(Collected::Pending { expires_at }) => respond(stream, 200, &json!({"state": "pending", "expiresAt": expires_at})),
            Ok(Collected::Approved { device_id, key, config }) => {
                eprintln!("hub claim-joined device={device_id}");
                respond(
                    stream,
                    200,
                    &json!({"state": "approved", "deviceId": device_id, "token": key, "url": config.url, "accessClientId": config.access_client_id, "accessClientSecret": config.access_client_secret}),
                );
            }
            Err(failure) if failure.code == "HUB_NOT_SET_UP" => respond_error(stream, 503, "HUB_NOT_SET_UP", &failure.message),
            Err(failure) => respond_error(stream, 500, &failure.code, &failure.message),
        }
    }

    fn claim_cancel(&self, stream: &mut TcpStream, request: &Request, id: &str) {
        let Some(secret) = bearer(request) else { return Self::claim_missing(stream) };
        match self.store.cancel_claim(id, secret, now_ms()) {
            Ok(true) => respond_empty(stream, 204),
            Ok(false) => Self::claim_missing(stream),
            Err(failure) => respond_error(stream, 500, &failure.code, &failure.message),
        }
    }

    /// 기기 인증 뒤의 승인 경로. 목록에는 코드가 없고, 승인은 승인하는 기기마다 틀린 코드 5번에 잠겨요.
    fn approvals(&self, stream: &mut TcpStream, request: &mut Request, device: &str, deadline: Instant) {
        match request.method.as_str() {
            "GET" => match self.store.pending_claims(now_ms()) {
                Ok(claims) => respond(stream, 200, &json!({"claims": claims})),
                Err(failure) => respond_error(stream, 500, &failure.code, &failure.message),
            },
            "POST" => {
                let body = match read_body(stream, request, deadline) {
                    Ok(body) => body,
                    Err(Refusal::Reply(status, code, message)) => return respond_error(stream, status, code, message),
                    Err(Refusal::Drop) => return,
                };
                let Some(code) = serde_json::from_slice::<Value>(&body).ok().and_then(|value| value.get("code").and_then(Value::as_str).map(str::to_string)) else {
                    return respond_error(stream, 400, "HUB_BAD_REQUEST", "요청 본문은 {\"code\":…} 형식의 JSON이어야 해요.");
                };
                match self.store.approve_claim(device, &code, now_ms()) {
                    Ok(name) => {
                        eprintln!("hub claim-approved by={device}");
                        respond(stream, 200, &json!({"name": name}));
                    }
                    Err(failure) if failure.code == "HUB_CLAIM_NOT_FOUND" => respond_error(stream, 404, &failure.code, &failure.message),
                    Err(failure) if failure.code == "HUB_CLAIM_LOCKED" => respond_error(stream, 429, &failure.code, &failure.message),
                    Err(failure) => respond_error(stream, 500, &failure.code, &failure.message),
                }
            }
            _ => respond_error(stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 GET과 POST만 받아요."),
        }
    }

    /// `POST usage`: 이 기기의 응답 단위 사용량 행을 저장해요. 본문 전체를 먼저 검증하고, 하나라도 어긋나면 아무것도 저장하지 않아요.
    fn usage(&self, stream: &mut TcpStream, request: &mut Request, device: &str, deadline: Instant) {
        if request.method != "POST" {
            return respond_error(stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 POST만 받아요.");
        }
        let body = match read_body(stream, request, deadline) {
            Ok(body) => body,
            Err(Refusal::Reply(status, code, message)) => return respond_error(stream, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let Some(upload) = usage::parse_upload(&body) else {
            return respond_error(stream, 400, "HUB_BAD_REQUEST", "요청 본문은 {\"v\":1,\"reset\":…,\"rows\":[…]} 형식이고 행은 4000개 이하여야 해요.");
        };
        match usage::store(self.store.home(), device, &upload, now_ms()) {
            Ok(stored) => respond(stream, 200, &json!({"ok": true, "stored": stored})),
            Err(failure) => respond_error(stream, 503, &failure.code, &failure.message),
        }
    }

    /// `POST load`: 이 기기의 계정별 대화 수를 적어 두고, 허브 기기와 나머지 기기의 합계를 돌려줘요.
    fn load(&self, stream: &mut TcpStream, request: &mut Request, device: &str, deadline: Instant) {
        if request.method != "POST" {
            return respond_error(stream, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 POST만 받아요.");
        }
        let body = match read_body(stream, request, deadline) {
            Ok(body) => body,
            Err(Refusal::Reply(status, code, message)) => return respond_error(stream, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let Some(mut own) = serde_json::from_slice::<Value>(&body).ok().as_ref().and_then(parse_load) else {
            return respond_error(stream, 400, "HUB_BAD_REQUEST", "요청 본문은 {\"active\":{\"계정 별칭\":대화 수}} 형식이어야 해요.");
        };
        // 허브가 내주는 구독 계정만 세요. 기기들의 합집합이 상한을 넘으면 받는 쪽이 합계 전체를 버려요.
        let shared: std::collections::BTreeSet<String> = match self.listing() {
            Ok(listing) => listing.accounts.into_iter().map(|account| account.account_key).take(LOAD_KEYS).collect(),
            Err((status, code, message)) => return respond_error(stream, status, code, &message),
        };
        own.retain(|key, _| shared.contains(key));
        let (devices, mut others) = {
            let mut loads = self.loads.lock().unwrap_or_else(|e| e.into_inner());
            loads.insert(device.to_owned(), (Instant::now(), own));
            loads.retain(|_, (at, _)| at.elapsed() < LOAD_TTL);
            let (mut devices, mut others) = (Load::new(), Load::new());
            for (id, (_, load)) in loads.iter() {
                add_load(&mut devices, load);
                if id != device {
                    add_load(&mut others, load);
                }
            }
            devices.retain(|key, _| shared.contains(key));
            (devices, others)
        };
        // 서비스가 답하지 않거나 예전 버전이면 다른 기기의 합계만 돌려줘요.
        if let Ok(host) = self.backend.exchange_load(&devices) {
            add_load(&mut others, &host);
        }
        // 그사이 허브에서 빠진 계정과 허브 기기만 쓰는 계정도 빼요.
        others.retain(|key, _| shared.contains(key));
        respond(stream, 200, &json!({"active": others}))
    }

    fn authenticate(&self, request: &Request) -> Result<String, (u16, &'static str, String)> {
        let unauthorized = || (401, "HUB_DEVICE_UNAUTHORIZED", "이 기기는 허브에 등록돼 있지 않거나 폐기됐어요. 허브에서 새 초대 문자열을 받아 aam hub join으로 다시 등록해 주세요.".to_string());
        let Some(key) = bearer(request) else {
            self.log_auth_failure(None);
            return Err(unauthorized());
        };
        match self.store.authenticate(key, now_ms()) {
            Ok(Auth::Device(id)) => Ok(id),
            Ok(Auth::Revoked(id)) => {
                self.log_auth_failure(Some(&id));
                Err(unauthorized())
            }
            Ok(Auth::Unknown) => {
                self.log_auth_failure(None);
                Err(unauthorized())
            }
            Err(failure) => Err((500, "HUB_STATE_UNREADABLE", failure.message)),
        }
    }

    /// 인증 실패 로그는 기기 번호만 남기고, 같은 종류가 몰려도 5초에 한 줄만 써요.
    fn log_auth_failure(&self, device: Option<&str>) {
        match device {
            Some(id) => self.log_throttled(&format!("hub auth-failure reason=revoked device={id}")),
            None => self.log_throttled("hub auth-failure reason=unknown-key"),
        }
    }

    /// 거절 로그 전체를 5초에 한 줄로 묶어요. 인터넷에서 오는 요청이 로그를 채우지 못하게 해요.
    fn log_throttled(&self, line: &str) {
        let now = now_ms();
        let last = self.last_auth_log.load(Ordering::Relaxed);
        if now - last >= AUTH_LOG_INTERVAL_MS && self.last_auth_log.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            eprintln!("{line}");
        }
    }

    fn listing(&self) -> Result<Listing, (u16, &'static str, String)> {
        self.backend.listing().map_err(|failure| {
            let message = if failure.code == "METHOD_NOT_FOUND" {
                "이 허브 기기의 Ojak 서비스가 허브 기능을 몰라요. 허브 기기에서 Ojak을 최신 버전으로 업데이트해 주세요."
            } else {
                "허브 기기의 Ojak 서비스에 연결하지 못했어요. 서비스가 켜져 있는지 확인해 주세요."
            };
            (503, "HUB_SERVICE_UNAVAILABLE", message.to_string())
        })
    }

    fn pair_locked(&self, ip: IpAddr, now: i64) -> bool {
        let mut table = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        match table.get_mut(&ip) {
            Some(times) => {
                times.retain(|at| now - *at < PAIR_WINDOW_MS);
                times.len() >= PAIR_FAILURE_LIMIT
            }
            None => false,
        }
    }

    fn pair_failed(&self, ip: IpAddr, now: i64) {
        let mut table = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if table.len() >= FAILURE_TABLE_LIMIT {
            table.retain(|_, times| times.iter().any(|at| now - *at < PAIR_WINDOW_MS));
        }
        if table.len() < FAILURE_TABLE_LIMIT || table.contains_key(&ip) {
            table.entry(ip).or_default().push(now);
        }
    }

    fn pair(&self, stream: &mut TcpStream, request: &mut Request, peer: IpAddr, deadline: Instant) {
        let now = now_ms();
        if self.pair_locked(peer, now) {
            return respond_error(stream, 429, "HUB_PAIR_LOCKED", "틀린 시도가 너무 많아 잠시 막았어요. 10분쯤 뒤에 다시 시도해 주세요.");
        }
        let body = match read_body(stream, request, deadline) {
            Ok(body) => body,
            Err(Refusal::Reply(status, code, message)) => return respond_error(stream, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let rejected = |hub: &Hub, stream: &mut TcpStream| {
            hub.pair_failed(peer, now);
            hub.log_throttled("hub pair-rejected");
            respond_error(stream, 403, "HUB_PAIR_REJECTED", "초대 문자열이 맞지 않거나 이미 썼거나 10분이 지났어요. 허브에서 aam-hub pair로 새로 만들어 다시 시도해 주세요.");
        };
        let Ok(value) = serde_json::from_slice::<Value>(&body) else {
            return respond_error(stream, 400, "HUB_BAD_REQUEST", "요청 본문은 {\"code\":…,\"name\":…} 형식의 JSON이어야 해요.");
        };
        let Some(code) = value.get("code").and_then(Value::as_str).and_then(normalize_code) else {
            return rejected(self, stream);
        };
        let Some(name) = value.get("name").and_then(Value::as_str).and_then(validate_name) else {
            return respond_error(stream, 400, "HUB_NAME_INVALID", "기기 이름은 제어 문자 없이 1자에서 60자 사이여야 해요.");
        };
        match self.store.redeem(&code, &name, now) {
            Ok(Some((id, key))) => {
                eprintln!("hub pair device={id}");
                respond(stream, 200, &json!({"deviceId": id, "token": key}));
            }
            Ok(None) => rejected(self, stream),
            Err(failure) => respond_error(stream, 500, "HUB_STATE_WRITE_FAILED", &failure.message),
        }
    }

    fn proxy(&self, client: &mut TcpStream, request: &mut Request, rest: &str, deadline: Instant) {
        let Some((id, suffix)) = rest.split_once('/') else {
            return respond_error(client, 404, "HUB_NOT_FOUND", "없는 주소예요.");
        };
        if !safe_rest(suffix) || request.query.bytes().any(|byte| byte <= b' ' || byte == 0x7f) {
            return respond_error(client, 400, "HUB_BAD_REQUEST", "요청 형식이 맞지 않아요.");
        }
        let listing = match self.listing() {
            Ok(listing) => listing,
            Err((status, code, message)) => return respond_error(client, status, code, &message),
        };
        // 구독 계정만 받아요. `listing.api_accounts`는 일부러 보지 않아요: 서비스의 `/native/<API 키 계정>`은 키를 내줘요.
        if listing.native_port == 0 || !listing.accounts.iter().any(|account| account.id == id) {
            return respond_error(client, 404, "HUB_ACCOUNT_UNAVAILABLE", "이 계정은 지금 허브에서 쓸 수 없어요.");
        }
        let body = match read_body(client, request, deadline) {
            Ok(body) => body,
            Err(Refusal::Reply(status, code, message)) => return respond_error(client, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let Some(token) = self.backend.native_token() else {
            return respond_error(client, 503, "HUB_SERVICE_UNAVAILABLE", "허브 기기의 Ojak 서비스에 연결하지 못했어요. 서비스가 켜져 있는지 확인해 주세요.");
        };
        let target = if request.query.is_empty() { format!("/native/{id}/{suffix}") } else { format!("/native/{id}/{suffix}?{}", request.query) };
        let headers: Vec<(String, String)> = request.headers.iter().filter(|(name, _)| FORWARDED.contains(&name.to_ascii_lowercase().as_str())).cloned().collect();
        let send_length = !body.is_empty() || request.content_length > 0 || request.method == "POST" || request.method == "PUT";
        let sent = send_to_service(listing.native_port, &token, &request.method, &target, &headers, &body, send_length, UPSTREAM_READ_TIMEOUT);
        drop(token);
        match sent {
            Ok(mut upstream) => forward_response(client, &mut upstream, Sent::Native),
            Err(_) => respond_error(client, 503, "HUB_SERVICE_UNAVAILABLE", "허브 기기의 Ojak 서비스에 연결하지 못했어요. 서비스가 켜져 있는지 확인해 주세요."),
        }
    }

    /// `POST /hub/v1/api/<API 키 계정>/<gateway 경로>`: 허브의 API 키로 모델 요청을 중계해요. 요청·응답은 서비스의 `/relay/<계정>/…`가 처리해요.
    /// 서비스에 쓰기 전에 거절한 응답에는 `submitted: false`가 있고, 쓴 뒤의 이상은 `submitted: true`(결과 알 수 없음)예요. 다시 보내지 않아요.
    fn api_proxy(&self, client: &mut TcpStream, request: &mut Request, rest: &str) {
        if request.method != "POST" {
            return respond_error(client, 405, "HUB_METHOD_NOT_ALLOWED", "이 주소는 POST만 받아요.");
        }
        let Some((id, suffix)) = rest.split_once('/') else {
            return respond_error(client, 404, "HUB_NOT_FOUND", "없는 주소예요.");
        };
        if !safe_rest(suffix) || !request.query.is_empty() {
            return respond_error(client, 400, "HUB_BAD_REQUEST", "요청 형식이 맞지 않아요.");
        }
        let Some(_slot) = ApiSlot::take(&self.api_open) else {
            return respond_error(client, 503, "HUB_BUSY", "허브가 처리 중인 모델 요청이 너무 많아요. 잠시 뒤에 다시 시도해 주세요.");
        };
        let listing = match self.listing() {
            Ok(listing) => listing,
            Err((status, code, message)) => return respond_error(client, status, code, &message),
        };
        // API 키 계정 ID만 받아요. 구독 계정 ID는 여기서 404예요(구독은 `native/` 경로가 맡아요).
        if listing.native_port == 0 || !listing.api_accounts.iter().any(|account| account.id == id) {
            return respond_error(client, 404, "HUB_ACCOUNT_UNAVAILABLE", "이 API 키는 지금 허브에서 쓸 수 없어요.");
        }
        let body = match read_body(client, request, Instant::now() + API_BODY_TIMEOUT) {
            Ok(body) => body,
            Err(Refusal::Reply(status, code, message)) => return respond_error(client, status, code, message),
            Err(Refusal::Drop) => return,
        };
        let Some(token) = self.backend.native_token() else {
            return respond_error(client, 503, "HUB_SERVICE_UNAVAILABLE", "허브 기기의 Ojak 서비스에 연결하지 못했어요. 서비스가 켜져 있는지 확인해 주세요.");
        };
        let headers: Vec<(String, String)> = request
            .headers
            .iter()
            .filter(|(name, _)| {
                let lower = name.to_ascii_lowercase();
                lower == "content-type" || lower == "accept" || lower == "user-agent" || lower.starts_with("x-omp-")
            })
            .cloned()
            .collect();
        // 응답은 몇 분에 걸쳐 흘러요. 읽는 쪽(기기)이 느려도 그 사이 끊지 않게 쓰기 대기를 늘려요.
        let _ = client.set_write_timeout(Some(API_WRITE_TIMEOUT));
        let sent = send_to_service(listing.native_port, &token, "POST", &format!("/relay/{id}/{suffix}"), &headers, &body, true, API_UPSTREAM_READ_TIMEOUT);
        drop(token);
        drop(body);
        match sent {
            Ok(mut upstream) => forward_response(client, &mut upstream, Sent::Api),
            Err(SendFailure::NotSent) => respond_error(client, 503, "HUB_SERVICE_UNAVAILABLE", "허브 기기의 Ojak 서비스에 연결하지 못했어요. 서비스가 켜져 있는지 확인해 주세요."),
            Err(SendFailure::Unknown) => respond_error_sent(client, 502, "HUB_UPSTREAM_UNKNOWN", "요청을 허브 서비스에 넘기다 끊겼어요. 모델에 전달됐는지 알 수 없어 다시 보내지 않았어요."),
        }
    }
}

fn device_body_limit(path: &str) -> usize {
    if path.starts_with("/hub/v1/api/") {
        API_BODY_LIMIT
    } else if path == "/hub/v1/usage" {
        USAGE_BODY_LIMIT
    } else {
        BODY_LIMIT
    }
}

/// `api/` 경로의 동시 연결 자리. 놓으면 돌려줘요.
struct ApiSlot<'a>(&'a AtomicUsize);
impl<'a> ApiSlot<'a> {
    fn take(open: &'a AtomicUsize) -> Option<Self> {
        if open.fetch_add(1, Ordering::SeqCst) >= MAX_API_CONNECTIONS {
            open.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(open))
    }
}
impl Drop for ApiSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

enum SendFailure {
    /// 서비스에 한 바이트도 쓰기 전에 실패했어요.
    NotSent,
    /// 쓰다 실패했어요. 서비스가 일부 또는 전부 받았을 수 있어요.
    Unknown,
}

/// 같은 기기의 서비스 내부 listener에 요청 하나를 써요. 내부 토큰만 붙이고 `headers`(이미 거른 것)는 제어 문자가 없는 것만 넘겨요.
#[allow(clippy::too_many_arguments)]
fn send_to_service(port: u16, token: &str, method: &str, target: &str, headers: &[(String, String)], body: &[u8], send_length: bool, read_timeout: Duration) -> Result<TcpStream, SendFailure> {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut upstream = TcpStream::connect_timeout(&address, UPSTREAM_CONNECT_TIMEOUT).map_err(|_| SendFailure::NotSent)?;
    let _ = upstream.set_read_timeout(Some(read_timeout));
    let _ = upstream.set_write_timeout(Some(REQUEST_TIMEOUT));
    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n");
    for (name, value) in headers {
        if !value.bytes().any(|byte| byte < b' ' && byte != b'\t' || byte == 0x7f) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    if send_length {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    upstream.write_all(head.as_bytes()).and_then(|_| upstream.write_all(body)).and_then(|_| upstream.flush()).map_err(|_| SendFailure::Unknown)?;
    Ok(upstream)
}

/// 서비스 응답이 어느 경로의 것인지. 머리를 받기 전에 실패했을 때 알려 줄 말이 달라요.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sent {
    Native,
    Api,
}

/// 상대 응답을 머리만 걸러서 그대로 흘려요. 머리를 받기 전에 실패하면 503(api는 결과를 알 수 없는 502), 본문 도중 실패하면 그냥 닫아요.
fn forward_response(client: &mut TcpStream, upstream: &mut TcpStream, sent: Sent) {
    let invalid = |client: &mut TcpStream| match sent {
        Sent::Native => respond_error_sent(client, 503, "HUB_SERVICE_UNAVAILABLE", "허브 기기의 Ojak 서비스에서 올바른 응답을 받지 못했어요."),
        Sent::Api => respond_error_sent(client, 502, "HUB_UPSTREAM_UNKNOWN", "허브 서비스에서 올바른 응답을 받지 못했어요. 모델에 전달됐는지 알 수 없어 다시 보내지 않았어요."),
    };
    let mut buffer = Vec::with_capacity(4096);
    let end = loop {
        if let Some(end) = head_end(&buffer) {
            break end;
        }
        let mut chunk = [0u8; 4096];
        let failed = buffer.len() > UPSTREAM_HEAD_LIMIT;
        match upstream.read(&mut chunk) {
            Ok(count) if count > 0 && !failed => buffer.extend_from_slice(&chunk[..count]),
            _ => return invalid(client),
        }
    };
    let Ok(head) = std::str::from_utf8(&buffer[..end - 4]) else { return invalid(client) };
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let (version, code, text) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    if !version.starts_with("HTTP/1.") || code.len() != 3 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return invalid(client);
    }
    let mut out = format!("HTTP/1.1 {code} {text}\r\n");
    for line in lines {
        let Some((name, _)) = line.split_once(':') else { return invalid(client) };
        let lower = name.trim().to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) || lower == "cache-control" || lower == MARKER_HEADER {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    // access token이 Cloudflare나 중간 캐시에 남지 않게 항상 no-store로 내보내요.
    out.push_str(&format!("Cache-Control: no-store\r\n{MARKER_HEADER}: 1\r\nConnection: close\r\n\r\n"));
    if client.write_all(out.as_bytes()).is_err() || client.write_all(&buffer[end..]).is_err() || client.flush().is_err() {
        return;
    }
    let mut chunk = [0u8; 8192];
    loop {
        match upstream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                if client.write_all(&chunk[..count]).is_err() || client.flush().is_err() {
                    return;
                }
            }
            Err(failure) if failure.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    finish(client);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{sha256_hex, TempHome};
    use std::{net::TcpListener, sync::Mutex as StdMutex, thread};

    struct Fixed {
        listing: Result<Listing, &'static str>,
        token: Option<String>,
    }
    impl Backend for Fixed {
        fn listing(&self) -> Result<Listing, ApiError> {
            self.listing.clone().map_err(|code| ApiError::new(code, "내부 메시지"))
        }
        fn native_token(&self) -> Option<String> {
            self.token.clone()
        }
        fn exchange_load(&self, others: &Load) -> Result<Load, ApiError> {
            // 받은 합계를 그대로 확인할 수 있게, 허브 기기는 별칭 ffffffffffff에 받은 총 대화 수를 적어 준다.
            Ok(Load::from([("ffffffffffff".to_string(), others.values().sum())]))
        }
    }

    fn account(id: &str) -> HubAccount {
        HubAccount { id: id.into(), provider: "anthropic".into(), identity_key: "email:a@b.c".into(), account_key: "0123456789ab".into(), auth: "ok".into(), credits: None, coupon_expires_at: None }
    }

    struct Fixture {
        addr: SocketAddr,
        claim_addr: SocketAddr,
        hub: Arc<Hub>,
        home: TempHome,
    }

    fn start(listing: Result<Listing, &'static str>, token: Option<&str>) -> Fixture {
        let home = TempHome::new();
        let hub = Arc::new(Hub::new(Store::new(&home.0), Box::new(Fixed { listing, token: token.map(str::to_string) }), false));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::clone(&hub);
        thread::spawn(move || server.serve(listener));
        let claim_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let claim_addr = claim_listener.local_addr().unwrap();
        let claims = Arc::clone(&hub);
        thread::spawn(move || claims.serve_claims(claim_listener));
        crate::state::write_hub_config(&home.0, &crate::state::HubConfig::new("https://hub.example.com".into(), "0a1b.access".into(), "cfast_Secret9".into())).unwrap();
        Fixture { addr, claim_addr, hub, home }
    }

    struct Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }
    impl Reply {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&self.body)))
        }
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
        }
    }

    fn send(addr: SocketAddr, raw: &str) -> Reply {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream.write_all(raw.as_bytes()).unwrap();
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        let end = head_end(&bytes).expect("응답 머리");
        let head = String::from_utf8(bytes[..end - 4].to_vec()).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
        let headers = lines.map(|line| line.split_once(':').map(|(k, v)| (k.to_string(), v.trim().to_string())).unwrap()).collect();
        Reply { status, headers, body: bytes[end..].to_vec() }
    }

    fn get(addr: SocketAddr, path: &str, key: Option<&str>) -> Reply {
        let auth = key.map(|key| format!("Authorization: Bearer {key}\r\n")).unwrap_or_default();
        send(addr, &format!("GET {path} HTTP/1.1\r\nHost: hub\r\n{auth}Connection: close\r\n\r\n"))
    }

    fn post_pair(addr: SocketAddr, code: &str, name: &str) -> Reply {
        let body = json!({"code": code, "name": name}).to_string();
        send(addr, &format!("POST /hub/v1/pair HTTP/1.1\r\nHost: hub\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
    }

    fn pair_device(fixture: &Fixture) -> (String, String) {
        let code = fixture.hub.store.create_code(now_ms()).unwrap();
        let reply = post_pair(fixture.addr, &code, "시험 기기");
        assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&reply.body));
        let body = reply.json();
        (body["deviceId"].as_str().unwrap().to_string(), body["token"].as_str().unwrap().to_string())
    }

    /// 각 기기는 자기 것을 뺀 나머지 기기와 허브 기기의 합계를 받는다. 같은 기기가 다시 알리면 더하지 않고 바꾼다.
    #[test]
    fn load_returns_every_other_device_and_the_host_but_never_the_caller() {
        let shared = |key: &str| HubAccount { account_key: key.into(), ..account("a") };
        let listing = Listing { native_port: 1, accounts: ["0123456789ab", "aaaaaaaaaaaa", "ffffffffffff"].map(shared).to_vec(), api_accounts: vec![], billing: None };
        let fixture = start(Ok(listing), None);
        let ((_, first), (_, second)) = (pair_device(&fixture), pair_device(&fixture));
        let post = |key: Option<&str>, body: &str| {
            let auth = key.map(|key| format!("Authorization: Bearer {key}\r\n")).unwrap_or_default();
            send(fixture.addr, &format!("POST /hub/v1/load HTTP/1.1\r\nHost: hub\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
        };
        assert_eq!(post(None, r#"{"active":{}}"#).status, 401);
        assert_eq!(post(Some(&first), r#"{"active":{"0123456789ab":9}}"#).json(), json!({"active": {"ffffffffffff": 9}}));
        assert_eq!(post(Some(&first), r#"{"active":{"0123456789ab":3}}"#).json(), json!({"active": {"ffffffffffff": 3}}));
        assert_eq!(post(Some(&second), r#"{"active":{"0123456789ab":1,"aaaaaaaaaaaa":2}}"#).json(), json!({"active": {"0123456789ab": 3, "ffffffffffff": 6}}));
        for bad in [r#"{"active":{"a@b.c":1}}"#, r#"{"active":{"0123456789ab":-1}}"#, "[]", "x"] {
            assert_eq!(post(Some(&first), bad).status, 400);
        }
        // 두 기기가 각각 상한까지 서로 다른 계정을 알려도, 허브가 내주는 계정만 남아 합계가 상한을 넘지 않는다.
        let full = |start: usize, count: u32| {
            let mut load: Load = (start..start + LOAD_KEYS - 1).map(|index| (format!("{index:012x}"), 1)).collect();
            load.insert("0123456789ab".into(), count);
            json!({"active": load}).to_string()
        };
        assert_eq!(post(Some(&first), &full(0, 4)).status, 200);
        assert_eq!(post(Some(&second), &full(1000, 5)).json(), json!({"active": {"0123456789ab": 4, "ffffffffffff": 9}}));
        // 계정 목록을 모르면 거절하고, 기기는 자기 대화만 보고 고른다.
        let down = start(Err("IPC_ERROR"), None);
        let (_, key) = pair_device(&down);
        let body = r#"{"active":{}}"#;
        assert_eq!(send(down.addr, &format!("POST /hub/v1/load HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {key}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())).status, 503);
    }

    #[test]
    fn healthz_needs_no_auth_and_other_routes_do() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let reply = get(fixture.addr, "/hub/v1/healthz", None);
        assert_eq!(reply.status, 200);
        assert_eq!((&reply.json()["ok"], &reply.json()["version"]), (&json!(true), &json!(env!("CARGO_PKG_VERSION"))));
        let reply = get(fixture.addr, "/hub/v1/accounts", None);
        assert_eq!(reply.status, 401);
        assert_eq!(reply.json()["error"]["code"], "HUB_DEVICE_UNAUTHORIZED");
        assert_eq!(get(fixture.addr, "/hub/v1/accounts", Some("not-a-key")).status, 401);
        assert_eq!(get(fixture.addr, "/hub/v1/native/acct/v1/snapshot", Some("bad")).status, 401);
        assert_eq!(get(fixture.addr, "/hub/v1/unknown", Some("bad")).status, 401);
    }

    fn post_usage(addr: SocketAddr, key: Option<&str>, body: &str) -> Reply {
        let auth = key.map(|key| format!("Authorization: Bearer {key}\r\n")).unwrap_or_default();
        send(addr, &format!("POST /hub/v1/usage HTTP/1.1\r\nHost: hub\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
    }

    #[test]
    fn usage_upload_needs_a_device_key_stores_rows_and_rejects_bad_batches_whole() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let good = json!({"v": 1, "reset": true, "rows": [[1, 1000, 1, "claude-sonnet", 10, 20, 0, 0, 0.25, 0], [2, 2000, 0, "m", 1, 2, 3, 4, null, 0]]}).to_string();
        let reply = post_usage(fixture.addr, None, &good);
        assert_eq!(reply.status, 401);
        assert_eq!(reply.json()["error"]["code"], "HUB_DEVICE_UNAUTHORIZED");
        assert_eq!(post_usage(fixture.addr, Some("not-a-key"), &good).status, 401);
        assert!(!fixture.home.0.join(usage::USAGE_FILE).exists(), "인증 실패는 저장소를 만들지 않아요");

        let (id, key) = pair_device(&fixture);
        let reply = post_usage(fixture.addr, Some(&key), &good);
        assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&reply.body));
        assert_eq!(reply.json(), json!({"ok": true, "stored": 2}));
        assert_eq!(post_usage(fixture.addr, Some(&key), &good).json(), json!({"ok": true, "stored": 2}));
        let stored = |home: &std::path::Path| -> i64 {
            rusqlite::Connection::open(home.join(usage::USAGE_FILE)).unwrap().query_row("SELECT COUNT(*) FROM usage WHERE device = ?1", [&id], |r| r.get(0)).unwrap()
        };
        assert_eq!(stored(&fixture.home.0), 2);

        // 행 하나가 틀리면 배치 전체가 거절되고, reset이어도 기존 행이 지워지지 않아요.
        let bad = json!({"v": 1, "reset": true, "rows": [[3, 3000, 1, "m", 1, 1, 1, 1, null, 0], [4, 4000, 9, "m", 1, 1, 1, 1, null, 0]]}).to_string();
        let reply = post_usage(fixture.addr, Some(&key), &bad);
        assert_eq!(reply.status, 400);
        assert_eq!(reply.json()["error"]["code"], "HUB_BAD_REQUEST");
        assert_eq!(post_usage(fixture.addr, Some(&key), "not json").status, 400);
        assert_eq!(stored(&fixture.home.0), 2);

        let reply = get(fixture.addr, "/hub/v1/usage", Some(&key));
        assert_eq!(reply.status, 405);
        assert_eq!(reply.json()["error"]["code"], "HUB_METHOD_NOT_ALLOWED");
    }

    #[test]
    fn usage_body_limit_is_four_mib_only_on_that_route() {
        assert_eq!(device_body_limit("/hub/v1/usage"), 4 * 1024 * 1024);
        assert_eq!(device_body_limit("/hub/v1/accounts"), BODY_LIMIT);
        assert_eq!(device_body_limit("/hub/v1/api/x/y"), API_BODY_LIMIT);
    }

    #[test]
    fn pairing_flow_accounts_and_revoke() {
        let accounts = vec![account("acct-1"), account("acct-2")];
        let fixture = start(Ok(Listing { native_port: 4999, accounts: accounts.clone(), api_accounts: vec![], billing: None }), Some("N"));
        let (id, key) = pair_device(&fixture);
        assert_eq!(id.len(), 8);
        let reply = get(fixture.addr, "/hub/v1/accounts", Some(&key));
        assert_eq!(reply.status, 200);
        assert_eq!(reply.json(), json!({"apiAccounts": [], "accounts": [
            {"id":"acct-1","provider":"anthropic","identityKey":"email:a@b.c","accountKey":"0123456789ab","auth":"ok"},
            {"id":"acct-2","provider":"anthropic","identityKey":"email:a@b.c","accountKey":"0123456789ab","auth":"ok"}]}));
        assert!(!String::from_utf8_lossy(&reply.body).contains("nativePort"));
        fixture.hub.store.revoke(&id).unwrap();
        let reply = get(fixture.addr, "/hub/v1/accounts", Some(&key));
        assert_eq!(reply.status, 401, "폐기는 재시작 없이 바로 적용돼야 해요");
        assert_eq!(reply.json()["error"]["code"], "HUB_DEVICE_UNAUTHORIZED");
    }

    /// 예전 서비스는 `auth`·`email`을 주지 않는다. 목록 전체를 실패로 읽지 않고 `unknown`으로 받는다(`email`은 허브가 쓰지 않아 버린다).
    #[test]
    fn listing_from_an_older_service_reads_auth_as_unknown() {
        let old: Listing = serde_json::from_value(json!({"nativePort": 4999, "accounts": [
            {"id":"acct-1","provider":"anthropic","identityKey":"email:a@b.c","accountKey":"0123456789ab"}]})).unwrap();
        assert_eq!(old.accounts[0].auth, "unknown");
        let new: Listing = serde_json::from_value(json!({"nativePort": 4999, "accounts": [
            {"id":"acct-1","provider":"anthropic","identityKey":"email:a@b.c","accountKey":"0123456789ab","email":"a@b.c","auth":"failing"}]})).unwrap();
        assert_eq!(new.accounts[0].auth, "failing");
        let coupon: HubAccount = serde_json::from_value(json!({"id": "a", "provider": "openai-codex", "identityKey": "x", "accountKey": "k", "couponExpiresAt": 42})).unwrap();
        assert_eq!(serde_json::to_value(&coupon).unwrap()["couponExpiresAt"], 42);
    }

    /// 예전 서비스(0.36.x)는 `apiAccounts`를 주지 않는다. 구독 목록은 그대로 읽고 API 계정은 0개다.
    #[test]
    fn listing_without_api_accounts_reads_as_empty_and_new_one_is_served() {
        let old: Listing = serde_json::from_value(json!({"nativePort": 4999, "accounts": []})).unwrap();
        assert!(old.api_accounts.is_empty());
        let new: Listing = serde_json::from_value(json!({"nativePort": 4999, "accounts": [], "apiAccounts": [
            {"id":"api-1","provider":"openai","accountKey":"0123456789ab"}]})).unwrap();
        assert_eq!(new.api_accounts, vec![api_account("api-1", "openai")]);
    }

    #[test]
    fn accounts_response_lists_api_accounts_separately_without_key_material() {
        let listing = Listing { native_port: 4999, accounts: vec![account("acct-1")], api_accounts: vec![api_account("api-1", "anthropic")], billing: None };
        let fixture = start(Ok(listing), Some("N"));
        let (_, key) = pair_device(&fixture);
        let reply = get(fixture.addr, "/hub/v1/accounts", Some(&key));
        assert_eq!(reply.status, 200);
        let body = reply.json();
        // 구독 계정 배열에는 구독만: 예전 기기(0.36.x)가 API 계정을 구독 계정으로 읽지 않는다.
        assert_eq!(body["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(body["accounts"][0]["id"], "acct-1");
        assert_eq!(body["apiAccounts"], json!([{"id":"api-1","provider":"anthropic","accountKey":"0123456789ab"}]));
    }

    #[test]
    fn pair_code_is_single_use_and_bad_name_does_not_burn_it() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let code = fixture.hub.store.create_code(now_ms()).unwrap();
        assert_eq!(post_pair(fixture.addr, &code, "a\nb").status, 400);
        assert_eq!(post_pair(fixture.addr, &code.to_ascii_lowercase(), "맥북").status, 200);
        let again = post_pair(fixture.addr, &code, "맥북");
        assert_eq!(again.status, 403);
        assert_eq!(again.json()["error"]["code"], "HUB_PAIR_REJECTED");
    }

    #[test]
    fn pair_lockout_after_five_failures() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let code = fixture.hub.store.create_code(now_ms()).unwrap();
        for _ in 0..5 {
            let reply = post_pair(fixture.addr, "AAAAA-AAAAA", "기기");
            assert_eq!(reply.status, 403);
        }
        let locked = post_pair(fixture.addr, &code, "기기");
        assert_eq!(locked.status, 429);
        assert_eq!(locked.json()["error"]["code"], "HUB_PAIR_LOCKED");
        assert_eq!(fixture.hub.store.devices().unwrap().len(), 0, "잠긴 동안은 맞는 코드도 쓰지 않아요");
    }

    #[test]
    fn lockout_window_expires_per_ip() {
        let home = TempHome::new();
        let hub = Hub::new(Store::new(&home.0), Box::new(Fixed { listing: Err("X"), token: None }), false);
        let ip: IpAddr = "100.64.0.9".parse().unwrap();
        let other: IpAddr = "100.64.0.10".parse().unwrap();
        for _ in 0..5 {
            hub.pair_failed(ip, 1_000);
        }
        assert!(hub.pair_locked(ip, 1_000 + PAIR_WINDOW_MS - 1));
        assert!(!hub.pair_locked(ip, 1_000 + PAIR_WINDOW_MS));
        assert!(!hub.pair_locked(other, 1_000));
    }

    struct Upstream {
        port: u16,
        seen: Arc<StdMutex<Vec<Vec<u8>>>>,
    }

    /// 요청 하나를 받아 기록하고 `respond`가 만든 바이트를 돌려주는 가짜 내부 listener.
    fn upstream(respond: impl Fn(&mut TcpStream) + Send + 'static) -> Upstream {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    if let Some(end) = head_end(&bytes) {
                        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                        let length = head.lines().find_map(|line| line.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        if bytes.len() >= end + length {
                            break;
                        }
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => bytes.extend_from_slice(&chunk[..count]),
                    }
                }
                log.lock().unwrap().push(bytes);
                respond(&mut stream);
                let _ = stream.shutdown(Shutdown::Both);
            }
        });
        Upstream { port, seen }
    }

    #[test]
    fn proxy_forwards_request_swaps_authorization_and_preserves_response() {
        let up = upstream(|stream| {
            let body = r#"{"generation":7}"#;
            let _ = write!(stream, "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nETag: \"7\"\r\nContent-Length: {}\r\nConnection: close\r\nKeep-Alive: x\r\n\r\n{body}", body.len());
        });
        let fixture = start(Ok(Listing { native_port: up.port, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), Some("NATIVE-SECRET"));
        let (_, key) = pair_device(&fixture);
        let body = r#"{"credentialId":"c1"}"#;
        let reply = send(
            fixture.addr,
            &format!(
                "POST /hub/v1/native/acct-1/v1/refresh?wait=5&x=y HTTP/1.1\r\nHost: hub.example\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nIf-None-Match: \"6\"\r\nCF-Access-Client-Secret: cf-secret\r\nCf-Access-Jwt-Assertion: jwt-value\r\nCF-Connecting-IP: 203.0.113.9\r\nCookie: a=b\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(reply.status, 201);
        assert_eq!(reply.body, br#"{"generation":7}"#);
        assert_eq!(reply.header("etag"), Some("\"7\""));
        assert_eq!(reply.header("connection"), Some("close"));
        assert!(reply.header("keep-alive").is_none());
        assert_eq!((reply.header("cache-control"), reply.header(MARKER_HEADER)), (Some("no-store"), Some("1")));
        let seen = up.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let raw = String::from_utf8(seen[0].clone()).unwrap();
        assert!(raw.starts_with("POST /native/acct-1/v1/refresh?wait=5&x=y HTTP/1.1\r\n"), "{raw}");
        let lower = raw.to_ascii_lowercase();
        assert!(lower.contains("authorization: bearer native-secret\r\n"), "{raw}");
        assert!(!raw.contains(&key), "기기 키가 내부 listener로 넘어가면 안 돼요");
        assert!(lower.contains("host: 127.0.0.1:") && !lower.contains("hub.example"));
        assert!(lower.contains("if-none-match: \"6\"") && lower.contains("content-type: application/json"));
        assert_eq!(lower.matches("authorization:").count(), 1);
        assert!(raw.ends_with(body), "{raw}");
        assert!(!raw.contains(&sha256_hex(&key)));
        for leaked in ["cf-secret", "jwt-value", "203.0.113.9", "cookie"] {
            assert!(!lower.contains(leaked), "Cloudflare가 붙인 헤더가 내부 listener로 넘어갔어요: {leaked}");
        }
    }

    #[test]
    fn proxy_passes_error_status_and_streams_unframed_body() {
        let up = upstream(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 409 Conflict\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nfirst-");
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(100));
            let _ = stream.write_all(b"second");
        });
        let fixture = start(Ok(Listing { native_port: up.port, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), Some("N"));
        let (_, key) = pair_device(&fixture);
        let reply = get(fixture.addr, "/hub/v1/native/acct-1/v1/snapshot?wait=25000", Some(&key));
        assert_eq!(reply.status, 409);
        assert_eq!(reply.body, b"first-second");
        assert_eq!(String::from_utf8(up.seen.lock().unwrap()[0].clone()).unwrap().lines().next().unwrap(), "GET /native/acct-1/v1/snapshot?wait=25000 HTTP/1.1");
    }

    #[test]
    fn proxy_refuses_accounts_outside_the_allowed_list_without_calling_upstream() {
        let up = upstream(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let fixture = start(Ok(Listing { native_port: up.port, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), Some("N"));
        let (_, key) = pair_device(&fixture);
        for path in ["/hub/v1/native/acct-2/v1/snapshot", "/hub/v1/native/acct-1x/v1/snapshot"] {
            let reply = get(fixture.addr, path, Some(&key));
            assert_eq!(reply.status, 404, "{path}");
            assert_eq!(reply.json()["error"]["code"], "HUB_ACCOUNT_UNAVAILABLE");
        }
        for path in ["/hub/v1/native/acct-1/../acct-2/v1/snapshot", "/hub/v1/native/acct-1/v1//x", "/hub/v1/native/acct-1/"] {
            assert_eq!(get(fixture.addr, path, Some(&key)).status, 400, "{path}");
        }
        assert_eq!(get(fixture.addr, "/hub/v1/native/acct-1", Some(&key)).status, 404);
        assert!(up.seen.lock().unwrap().is_empty(), "거절한 요청이 내부 listener에 닿았어요");
    }

    #[test]
    fn proxy_without_listener_or_service_is_503() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let fixture = start(Ok(Listing { native_port: closed, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), Some("N"));
        let (_, key) = pair_device(&fixture);
        let reply = get(fixture.addr, "/hub/v1/native/acct-1/v1/snapshot", Some(&key));
        assert_eq!(reply.status, 503);
        assert_eq!(reply.json()["error"]["code"], "HUB_SERVICE_UNAVAILABLE");

        let outdated = start(Err("METHOD_NOT_FOUND"), None);
        let (_, key) = pair_device(&outdated);
        let reply = get(outdated.addr, "/hub/v1/accounts", Some(&key));
        assert_eq!(reply.status, 503);
        assert_eq!(reply.json()["error"]["code"], "HUB_SERVICE_UNAVAILABLE");
        assert!(reply.json()["error"]["message"].as_str().unwrap().contains("업데이트"));
        assert!(!String::from_utf8_lossy(&reply.body).contains("내부 메시지"));

        let off = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let (_, key) = pair_device(&off);
        assert_eq!(get(off.addr, "/hub/v1/accounts", Some(&key)).json(), json!({"accounts": [], "apiAccounts": []}));
        assert_eq!(get(off.addr, "/hub/v1/native/acct-1/v1/snapshot", Some(&key)).status, 404);

        let no_token = start(Ok(Listing { native_port: closed, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), None);
        let (_, key) = pair_device(&no_token);
        assert_eq!(get(no_token.addr, "/hub/v1/native/acct-1/v1/snapshot", Some(&key)).status, 503);
    }

    fn api_account(id: &str, provider: &str) -> ApiAccount {
        ApiAccount { id: id.into(), provider: provider.into(), account_key: "0123456789ab".into() }
    }

    fn post_api(addr: SocketAddr, key: &str, path: &str, body: &[u8]) -> Reply {
        let mut raw = format!("POST {path} HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).into_bytes();
        raw.extend_from_slice(body);
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream.write_all(&raw).unwrap();
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        let end = head_end(&bytes).expect("응답 머리");
        let head = String::from_utf8(bytes[..end - 4].to_vec()).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
        let headers = lines.map(|line| line.split_once(':').map(|(k, v)| (k.to_string(), v.trim().to_string())).unwrap()).collect();
        Reply { status, headers, body: bytes[end..].to_vec() }
    }

    /// 불변식: `native/` 경로는 API 키 계정 ID를 절대 받지 않는다(서비스의 `/native/<API 키 계정>`은 키를 내준다). 서비스에는 닿지도 않는다.
    #[test]
    fn native_route_never_accepts_an_api_account_id_so_keys_cannot_leak() {
        let up = upstream(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let listing = Listing { native_port: up.port, accounts: vec![account("acct-1")], api_accounts: vec![api_account("api-1", "anthropic")], billing: None };
        let fixture = start(Ok(listing), Some("N"));
        let (_, key) = pair_device(&fixture);
        for path in ["/hub/v1/native/api-1/v1/snapshot", "/hub/v1/native/api-1/v1/credential/1/refresh"] {
            let reply = get(fixture.addr, path, Some(&key));
            assert_eq!(reply.status, 404, "{path}");
            assert_eq!(reply.json()["error"]["code"], "HUB_ACCOUNT_UNAVAILABLE");
        }
        assert!(up.seen.lock().unwrap().is_empty(), "API 키 계정 요청이 서비스에 닿았어요");
    }

    #[test]
    fn api_route_takes_only_api_account_ids_and_posts() {
        let up = upstream(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        });
        let listing = Listing { native_port: up.port, accounts: vec![account("acct-1")], api_accounts: vec![api_account("api-1", "anthropic")], billing: None };
        let fixture = start(Ok(listing), Some("N"));
        let (_, key) = pair_device(&fixture);
        // 구독 계정 ID와 모르는 ID는 404, 어느 쪽도 서비스에 닿지 않는다. 거절은 "보내지 않았다"를 알려 준다.
        for path in ["/hub/v1/api/acct-1/v1/messages", "/hub/v1/api/nope/v1/messages", "/hub/v1/api/api-1x/v1/messages"] {
            let reply = post_api(fixture.addr, &key, path, b"{}");
            assert_eq!(reply.status, 404, "{path}");
            assert_eq!(reply.json()["error"]["code"], "HUB_ACCOUNT_UNAVAILABLE");
            assert_eq!(reply.json()["error"]["submitted"], false);
            assert_eq!(reply.header(MARKER_HEADER), Some("1"));
        }
        assert_eq!(get(fixture.addr, "/hub/v1/api/api-1/v1/messages", Some(&key)).status, 405);
        for path in ["/hub/v1/api/api-1/../acct-1/v1/x", "/hub/v1/api/api-1/v1//x", "/hub/v1/api/api-1/v1/x?a=b"] {
            assert_eq!(post_api(fixture.addr, &key, path, b"{}").status, 400, "{path}");
        }
        assert_eq!(post_api(fixture.addr, "bad-key", "/hub/v1/api/api-1/v1/messages", b"{}").status, 401);
        assert!(up.seen.lock().unwrap().is_empty(), "거절한 요청이 서비스에 닿았어요");
        // 목록에 있는 API 계정은 서비스의 /relay 경로로 넘어간다.
        let reply = post_api(fixture.addr, &key, "/hub/v1/api/api-1/v1/messages", b"{}");
        assert_eq!(reply.status, 200);
        let seen = up.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(String::from_utf8_lossy(&seen[0]).starts_with("POST /relay/api-1/v1/messages HTTP/1.1\r\n"));
    }

    /// 1 MiB를 넘는 본문을 받고, 서비스의 느린 스트림을 끝까지 흘리며, `Authorization`은 내부 토큰으로 바뀌고 Cloudflare 헤더는 넘기지 않는다.
    #[test]
    fn api_route_accepts_big_bodies_streams_to_the_end_and_swaps_authorization() {
        let up = upstream(|stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: max-age=5\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nfirst-\r\n");
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(150));
            let _ = stream.write_all(b"6\r\nsecond\r\n0\r\n\r\n");
        });
        let fixture = start(Ok(Listing { native_port: up.port, accounts: vec![], api_accounts: vec![api_account("api-1", "anthropic")], billing: None }), Some("NATIVE-SECRET"));
        let (_, key) = pair_device(&fixture);
        let body = vec![b'a'; 3 * 1024 * 1024];
        let mut raw = format!(
            "POST /hub/v1/api/api-1/v1/pi/stream HTTP/1.1\r\nHost: hub.example\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nUser-Agent: omp/1\r\nX-Omp-Session: s1\r\nCookie: a=b\r\nCf-Access-Jwt-Assertion: jwt-value\r\nCF-Connecting-IP: 203.0.113.9\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        raw.extend_from_slice(&body);
        let mut stream = TcpStream::connect(fixture.addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        stream.write_all(&raw).unwrap();
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes);
        let end = head_end(&bytes).expect("응답 머리");
        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200 "), "{head}");
        assert!(head.contains("x-ojak-hub: 1") && head.contains("cache-control: no-store") && !head.contains("max-age"), "{head}");
        assert_eq!(&bytes[end..], b"6\r\nfirst-\r\n6\r\nsecond\r\n0\r\n\r\n");
        let seen = up.seen.lock().unwrap();
        let request = &seen[0];
        let split = head_end(request).unwrap();
        let sent_head = String::from_utf8_lossy(&request[..split]).to_string();
        let lower = sent_head.to_ascii_lowercase();
        assert!(sent_head.starts_with("POST /relay/api-1/v1/pi/stream HTTP/1.1\r\n"), "{sent_head}");
        assert!(lower.contains("authorization: bearer native-secret\r\n") && lower.matches("authorization:").count() == 1);
        assert!(!sent_head.contains(&key), "기기 키가 내부 listener로 넘어갔어요");
        for wanted in ["content-type: application/json", "accept: text/event-stream", "user-agent: omp/1", "x-omp-session: s1"] {
            assert!(lower.contains(wanted), "{wanted}: {sent_head}");
        }
        for leaked in ["cookie", "jwt-value", "203.0.113.9", "hub.example"] {
            assert!(!lower.contains(leaked), "{leaked}");
        }
        assert_eq!(request.len() - split, body.len(), "본문이 그대로 가야 해요");
    }

    /// 서비스에 쓰기 전 실패는 `submitted:false`, 응답 머리 전에 서비스가 끊기면 `submitted:true`(결과 알 수 없음)다.
    #[test]
    fn api_route_tells_not_sent_from_unknown() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let fixture = start(Ok(Listing { native_port: closed, accounts: vec![], api_accounts: vec![api_account("api-1", "anthropic")], billing: None }), Some("N"));
        let (_, key) = pair_device(&fixture);
        let reply = post_api(fixture.addr, &key, "/hub/v1/api/api-1/v1/messages", b"{}");
        assert_eq!((reply.status, reply.json()["error"]["code"].as_str(), reply.json()["error"]["submitted"].as_bool()), (503, Some("HUB_SERVICE_UNAVAILABLE"), Some(false)));
        assert_eq!(reply.header(MARKER_HEADER), Some("1"));
        let no_token = start(Ok(Listing { native_port: closed, accounts: vec![], api_accounts: vec![api_account("api-1", "anthropic")], billing: None }), None);
        let (_, key) = pair_device(&no_token);
        assert_eq!(post_api(no_token.addr, &key, "/hub/v1/api/api-1/v1/messages", b"{}").json()["error"]["submitted"], false);

        let hangup = upstream(|_| {});
        let fixture = start(Ok(Listing { native_port: hangup.port, accounts: vec![], api_accounts: vec![api_account("api-1", "anthropic")], billing: None }), Some("N"));
        let (_, key) = pair_device(&fixture);
        let reply = post_api(fixture.addr, &key, "/hub/v1/api/api-1/v1/messages", b"{}");
        assert_eq!((reply.status, reply.json()["error"]["code"].as_str(), reply.json()["error"]["submitted"].as_bool()), (502, Some("HUB_UPSTREAM_UNKNOWN"), Some(true)));
        assert_eq!(reply.header(MARKER_HEADER), Some("1"));
        assert_eq!(hangup.seen.lock().unwrap().len(), 1, "다시 보내지 않아요");
    }

    /// api 경로의 동시 연결은 따로 센다: 가득 차면 `HUB_BUSY`(submitted:false)이고, 다른 경로는 굶지 않는다.
    #[test]
    fn api_route_has_its_own_connection_cap_and_does_not_starve_other_routes() {
        let fixture = start(Ok(Listing { native_port: 4999, accounts: vec![account("acct-1")], api_accounts: vec![api_account("api-1", "anthropic")], billing: None }), Some("N"));
        let (_, key) = pair_device(&fixture);
        // 본문을 다 보내지 않는 연결 32개가 자리를 쥔다(자리는 목록 확인 앞에서 잡는다).
        let mut holders = Vec::new();
        for _ in 0..MAX_API_CONNECTIONS {
            let mut stream = TcpStream::connect(fixture.addr).unwrap();
            write!(stream, "POST /hub/v1/api/api-1/v1/messages HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {key}\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx").unwrap();
            holders.push(stream);
        }
        let started = Instant::now();
        while fixture.hub.api_open.load(Ordering::SeqCst) < MAX_API_CONNECTIONS {
            assert!(started.elapsed() < Duration::from_secs(10), "자리를 쥐지 못했어요");
            thread::sleep(Duration::from_millis(20));
        }
        let busy = post_api(fixture.addr, &key, "/hub/v1/api/api-1/v1/messages", b"{}");
        assert_eq!((busy.status, busy.json()["error"]["code"].as_str(), busy.json()["error"]["submitted"].as_bool()), (503, Some("HUB_BUSY"), Some(false)));
        assert_eq!(busy.header(MARKER_HEADER), Some("1"));
        assert_eq!(get(fixture.addr, "/hub/v1/accounts", Some(&key)).status, 200, "다른 경로가 굶으면 안 돼요");
        drop(holders);
    }

    #[test]
    fn rejects_oversized_and_chunked_requests() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let huge = "a".repeat(HEAD_LIMIT + 10);
        assert_eq!(send(fixture.addr, &format!("GET /hub/v1/healthz HTTP/1.1\r\nX-Pad: {huge}\r\n\r\n")).status, 431);
        assert_eq!(send(fixture.addr, &format!("POST /hub/v1/pair HTTP/1.1\r\nContent-Length: {}\r\n\r\n", BODY_LIMIT + 1)).status, 413);
        assert_eq!(send(fixture.addr, &format!("POST /hub/v1/api/a/v1/x HTTP/1.1\r\nContent-Length: {}\r\n\r\n", API_BODY_LIMIT + 1)).status, 413);
        assert_eq!(send(fixture.addr, "POST /hub/v1/pair HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n").status, 411);
        assert_eq!(send(fixture.addr, "POST /hub/v1/healthz HTTP/1.1\r\n\r\n").status, 405);
        assert_eq!(send(fixture.addr, "GET /other HTTP/1.1\r\n\r\n").status, 404);
    }

    /// 운영 모드: Cloudflare Access가 붙이는 헤더가 없는 요청은 기기 키가 맞아도 받지 않아요(Access가 꺼졌거나 우회 정책인 상태).
    #[test]
    fn requests_that_did_not_pass_cloudflare_access_are_refused() {
        let home = TempHome::new();
        let hub = Arc::new(Hub::new(Store::new(&home.0), Box::new(Fixed { listing: Ok(Listing { native_port: 0, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), token: None }), true));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::clone(&hub);
        thread::spawn(move || server.serve(listener));
        let code = hub.store.create_code(now_ms()).unwrap();
        let pair = |extra: &str| {
            let body = json!({"code": code, "name": "기기"}).to_string();
            send(addr, &format!("POST /hub/v1/pair HTTP/1.1\r\nHost: hub\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
        };
        let refused = pair("");
        assert_eq!((refused.status, refused.json()["error"]["code"].as_str()), (403, Some("HUB_ACCESS_REQUIRED")));
        assert_eq!(refused.header(MARKER_HEADER), Some("1"));
        assert_eq!(pair("Cf-Access-Jwt-Assertion:  \r\n").status, 403);
        assert!(hub.store.devices().unwrap().is_empty(), "Access를 거치지 않은 요청이 코드를 썼어요");
        let paired = pair("Cf-Access-Jwt-Assertion: jwt\r\n");
        assert_eq!(paired.status, 200);
        let key = paired.json()["token"].as_str().unwrap().to_owned();
        assert_eq!(get(addr, "/hub/v1/accounts", Some(&key)).status, 403);
        let accounts = send(addr, &format!("GET /hub/v1/accounts HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {key}\r\nCf-Access-Jwt-Assertion: jwt\r\nConnection: close\r\n\r\n"));
        assert_eq!(accounts.status, 200);
        // healthz는 터널이 살아 있는지 보는 용도라 Access 헤더 없이도 답해요(비밀이 없어요).
        assert_eq!(get(addr, "/hub/v1/healthz", None).status, 200);
    }

    /// cloudflared 뒤에서는 모든 연결이 같은 기기에서 와요. 틀린 코드 잠금은 Cloudflare가 적어 준 주소별로 걸려요.
    #[test]
    fn pair_lockout_follows_the_address_cloudflare_reports() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let code = fixture.hub.store.create_code(now_ms()).unwrap();
        let pair = |ip: &str, code: &str| {
            let body = json!({"code": code, "name": "기기"}).to_string();
            send(fixture.addr, &format!("POST /hub/v1/pair HTTP/1.1\r\nHost: hub\r\nCF-Connecting-IP: {ip}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
        };
        for _ in 0..5 {
            assert_eq!(pair("203.0.113.9", "AAAAA-AAAAA").status, 403);
        }
        assert_eq!(pair("203.0.113.9", &code).status, 429);
        assert_eq!(pair("198.51.100.4", &code).status, 200, "다른 기기까지 잠기면 안 돼요");
    }
    fn claim_post(addr: SocketAddr, name: &str, ip: Option<&str>) -> Reply {
        let body = json!({"name": name}).to_string();
        let ip = ip.map(|ip| format!("CF-Connecting-IP: {ip}\r\n")).unwrap_or_default();
        send(addr, &format!("POST /hub/v1/claims HTTP/1.1\r\nHost: hub\r\n{ip}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
    }

    fn claim_call(addr: SocketAddr, method: &str, id: &str, secret: Option<&str>) -> Reply {
        let auth = secret.map(|secret| format!("Authorization: Bearer {secret}\r\n")).unwrap_or_default();
        send(addr, &format!("{method} /hub/v1/claims/{id} HTTP/1.1\r\nHost: hub\r\n{auth}Connection: close\r\n\r\n"))
    }

    fn approve_post(addr: SocketAddr, key: &str, code: &str) -> Reply {
        let body = json!({"code": code}).to_string();
        send(addr, &format!("POST /hub/v1/approvals HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
    }

    #[test]
    fn claim_flow_request_wait_approve_collect_once() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), None);
        let (_, approver_key) = pair_device(&fixture);
        let created = claim_post(fixture.claim_addr, "  새 맥북 ", Some("203.0.113.7"));
        assert_eq!(created.status, 201, "{}", String::from_utf8_lossy(&created.body));
        assert_eq!(created.header(MARKER_HEADER), Some("1"));
        let body = created.json();
        let (id, secret, code) = (body["claimId"].as_str().unwrap(), body["secret"].as_str().unwrap(), body["code"].as_str().unwrap());
        assert_eq!(id.len(), 32);
        assert_eq!(secret.len(), 43);
        assert!(code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit()), "{code}");
        assert!(body["expiresAt"].as_i64().unwrap() > now_ms());

        // 대기 중: 아직 아무 자격도 주지 않아요.
        let pending = claim_call(fixture.claim_addr, "GET", id, Some(secret));
        assert_eq!(pending.status, 200);
        assert_eq!(pending.json()["state"], "pending");
        assert!(pending.json().get("token").is_none());

        // 승인 목록에는 코드가 없고, 틀린 코드로는 승인되지 않아요.
        let list = get(fixture.addr, "/hub/v1/approvals", Some(&approver_key));
        assert_eq!(list.status, 200);
        let text = String::from_utf8_lossy(&list.body).to_string();
        assert!(!text.contains(code) && !text.contains(secret) && !text.contains(id), "{text}");
        assert_eq!(list.json()["claims"][0]["name"], "새 맥북");
        assert!(list.json()["claims"][0].get("code").is_none());
        let wrong = approve_post(fixture.addr, &approver_key, if code == "000000" { "000001" } else { "000000" });
        assert_eq!((wrong.status, wrong.json()["error"]["code"].as_str()), (404, Some("HUB_CLAIM_NOT_FOUND")));
        assert_eq!(claim_call(fixture.claim_addr, "GET", id, Some(secret)).json()["state"], "pending");

        // 기기 키 없이는 승인할 수 없어요.
        assert_eq!(approve_post(fixture.addr, "bad", code).status, 401);
        assert_eq!(claim_call(fixture.claim_addr, "GET", id, Some(secret)).json()["state"], "pending");

        let approved = approve_post(fixture.addr, &approver_key, code);
        assert_eq!(approved.status, 200);
        assert_eq!(approved.json(), json!({"name": "새 맥북"}));
        assert!(get(fixture.addr, "/hub/v1/approvals", Some(&approver_key)).json()["claims"].as_array().unwrap().is_empty(), "승인된 요청은 대기 목록에 없어요");

        // 파일에는 비밀·코드·기기 키 평문이 없어요(기기 키는 아직 만들지도 않았어요).
        let raw = std::fs::read_to_string(fixture.home.0.join("hub-claims.json")).unwrap();
        assert!(!raw.contains(secret) && !raw.contains(&format!("\"{code}\"")) && !raw.contains("203.0.113.7"), "{raw}");
        assert_eq!(fixture.hub.store.devices().unwrap().len(), 1, "받아 가기 전에는 기기를 등록하지 않아요");

        let taken = claim_call(fixture.claim_addr, "GET", id, Some(secret));
        assert_eq!(taken.status, 200);
        let taken = taken.json();
        assert_eq!(taken["state"], "approved");
        assert_eq!(taken["url"], "https://hub.example.com");
        assert_eq!((taken["accessClientId"].as_str(), taken["accessClientSecret"].as_str()), (Some("0a1b.access"), Some("cfast_Secret9")));
        let (device_id, key) = (taken["deviceId"].as_str().unwrap(), taken["token"].as_str().unwrap());
        assert_eq!(device_id.len(), 8);
        let devices = fixture.hub.store.devices().unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().any(|device| device.id == device_id && device.name == "새 맥북" && !device.revoked));
        let raw = std::fs::read_to_string(fixture.home.0.join("hub-devices.json")).unwrap();
        assert!(!raw.contains(key), "기기 키 평문이 파일에 있어요");
        assert!(!std::fs::read_to_string(fixture.home.0.join("hub-claims.json")).unwrap().contains(key));
        // 응답이 도중에 끊긴 경우: 다시 받으면 쓰인 적 없는 이전 기기를 지우고 새 키를 줘요.
        let retry = claim_call(fixture.claim_addr, "GET", id, Some(secret));
        assert_eq!((retry.status, retry.json()["state"].as_str()), (200, Some("approved")));
        let retry = retry.json();
        let (device_id, key) = (retry["deviceId"].as_str().unwrap(), retry["token"].as_str().unwrap());
        assert_eq!(get(fixture.addr, "/hub/v1/accounts", Some(taken["token"].as_str().unwrap())).status, 401, "버린 첫 키는 더는 통하지 않아요");
        let devices = fixture.hub.store.devices().unwrap();
        assert_eq!(devices.len(), 2, "쓰인 적 없는 첫 기기는 남지 않아요");
        assert!(devices.iter().any(|device| device.id == device_id));
        // 받은 기기 키로 계정 목록이 열려요.
        assert_eq!(get(fixture.addr, "/hub/v1/accounts", Some(key)).status, 200);

        // 받았다는 알림(DELETE) 뒤에는 요청이 사라지고 기기는 남아요.
        assert_eq!(claim_call(fixture.claim_addr, "DELETE", id, Some(secret)).status, 204);
        let again = claim_call(fixture.claim_addr, "GET", id, Some(secret));
        assert_eq!((again.status, again.json()["error"]["code"].as_str()), (404, Some("HUB_CLAIM_NOT_FOUND")));
        assert_eq!(claim_call(fixture.claim_addr, "DELETE", id, Some(secret)).status, 404);
        assert_eq!(fixture.hub.store.devices().unwrap().len(), 2);
        assert_eq!(get(fixture.addr, "/hub/v1/accounts", Some(key)).status, 200);
    }

    #[test]
    fn claim_lookup_hides_why_it_failed_and_cancel_works() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let body = claim_post(fixture.claim_addr, "기기", None).json();
        let (id, secret) = (body["claimId"].as_str().unwrap().to_string(), body["secret"].as_str().unwrap().to_string());
        let not_found = |reply: Reply| {
            assert_eq!((reply.status, reply.json()["error"]["code"].as_str()), (404, Some("HUB_CLAIM_NOT_FOUND")));
            assert_eq!(reply.header(MARKER_HEADER), Some("1"));
        };
        not_found(claim_call(fixture.claim_addr, "GET", &id, Some("wrong-secret")));
        not_found(claim_call(fixture.claim_addr, "GET", &id, None));
        not_found(claim_call(fixture.claim_addr, "GET", &"0".repeat(32), Some(&secret)));
        not_found(claim_call(fixture.claim_addr, "DELETE", &id, Some("wrong-secret")));
        assert_eq!(claim_call(fixture.claim_addr, "GET", &id, Some(&secret)).status, 200, "틀린 시도가 요청을 지우면 안 돼요");

        let cancelled = claim_call(fixture.claim_addr, "DELETE", &id, Some(&secret));
        assert_eq!(cancelled.status, 204);
        assert!(cancelled.body.is_empty());
        assert_eq!(cancelled.header(MARKER_HEADER), Some("1"));
        not_found(claim_call(fixture.claim_addr, "GET", &id, Some(&secret)));
        assert!(fixture.hub.store.pending_claims(now_ms()).unwrap().is_empty());
    }

    #[test]
    fn expired_claim_is_gone_and_cannot_be_approved() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let past = now_ms() - crate::state::CODE_TTL_MS - 1_000;
        let old = fixture.hub.store.create_claim("옛 기기", "203.0.113.1", past).unwrap();
        assert_eq!(claim_call(fixture.claim_addr, "GET", &old.id, Some(&old.secret)).status, 404);
        let old = fixture.hub.store.create_claim("옛 기기", "203.0.113.1", past).unwrap();
        let (_, key) = pair_device(&fixture);
        let rejected = approve_post(fixture.addr, &key, &old.code);
        assert_eq!(rejected.status, 404, "만료된 요청은 승인할 수 없어요");
        assert!(fixture.hub.store.pending_claims(now_ms()).unwrap().is_empty());
    }

    #[test]
    fn claim_creation_is_limited_per_address_and_overall() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        for _ in 0..3 {
            assert_eq!(claim_post(fixture.claim_addr, "기기", Some("203.0.113.9")).status, 201);
        }
        let limited = claim_post(fixture.claim_addr, "기기", Some("203.0.113.9"));
        assert_eq!((limited.status, limited.json()["error"]["code"].as_str()), (429, Some("HUB_CLAIM_LIMITED")));
        assert_eq!(limited.header(MARKER_HEADER), Some("1"));
        assert_eq!(claim_post(fixture.claim_addr, "기기", Some("198.51.100.4")).status, 201, "다른 주소까지 막으면 안 돼요");
        // 지금까지 4개. 주소를 바꿔 가며 20개를 채우면 그다음은 누구라도 429예요.
        for index in 0..16 {
            assert_eq!(claim_post(fixture.claim_addr, "기기", Some(&format!("192.0.2.{index}"))).status, 201, "{index}");
        }
        assert_eq!(fixture.hub.store.pending_claims(now_ms()).unwrap().len(), 20);
        assert_eq!(claim_post(fixture.claim_addr, "기기", Some("192.0.2.200")).status, 429);
        // 헤더가 없으면 소켓 주소로 센다.
        assert_eq!(claim_post(fixture.claim_addr, "기기", None).status, 429);
    }

    #[test]
    fn claim_codes_do_not_collide_while_pending() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let mut codes = std::collections::HashSet::new();
        for index in 0..20 {
            let claim = fixture.hub.store.create_claim("기기", &format!("10.0.0.{}", index / 3), now_ms()).unwrap();
            assert!(codes.insert(claim.code), "대기 중 코드가 겹쳤어요");
        }
    }

    #[test]
    fn wrong_approval_codes_lock_the_approving_device_after_five() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let (_, first) = pair_device(&fixture);
        let (_, second) = pair_device(&fixture);
        let claim = claim_post(fixture.claim_addr, "기기", None).json();
        let code = claim["code"].as_str().unwrap().to_string();
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..5 {
            assert_eq!(approve_post(fixture.addr, &first, wrong).status, 404);
        }
        let locked = approve_post(fixture.addr, &first, &code);
        assert_eq!((locked.status, locked.json()["error"]["code"].as_str()), (429, Some("HUB_CLAIM_LOCKED")));
        assert_eq!(locked.header(MARKER_HEADER), Some("1"));
        assert_eq!(fixture.hub.store.pending_claims(now_ms()).unwrap().len(), 1, "잠긴 동안은 맞는 코드도 승인하지 않아요");
        // 다른 기기와 허브 CLI(`host`)는 따로 센다.
        assert_eq!(approve_post(fixture.addr, &second, &code).status, 200);
        assert_eq!(fixture.hub.store.approve_claim(HOST_APPROVER, "12ab", now_ms()).unwrap_err().code, "HUB_CLAIM_NOT_FOUND");
    }

    #[test]
    fn host_approver_is_locked_separately_from_devices() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![], api_accounts: vec![], billing: None }), None);
        let claim = fixture.hub.store.create_claim("기기", "10.0.0.1", now_ms()).unwrap();
        for _ in 0..5 {
            assert_eq!(fixture.hub.store.approve_claim(HOST_APPROVER, "999999", now_ms()).unwrap_err().code, "HUB_CLAIM_NOT_FOUND");
        }
        assert_eq!(fixture.hub.store.approve_claim(HOST_APPROVER, &claim.code, now_ms()).unwrap_err().code, "HUB_CLAIM_LOCKED");
        let other = Store::new(&fixture.home.0);
        assert_eq!(other.approve_claim(HOST_APPROVER, &claim.code, now_ms()).unwrap(), "기기", "잠금은 승인하는 프로세스 안에서만 세요");
    }

    #[test]
    fn claim_listener_only_serves_the_three_public_routes() {
        let fixture = start(Ok(Listing { native_port: 0, accounts: vec![account("acct-1")], api_accounts: vec![], billing: None }), Some("N"));
        let (_, key) = pair_device(&fixture);
        for (method, path) in [
            ("GET", "/hub/v1/accounts"),
            ("GET", "/hub/v1/native/acct-1/v1/snapshot"),
            ("POST", "/hub/v1/pair"),
            ("GET", "/hub/v1/approvals"),
            ("POST", "/hub/v1/approvals"),
            ("GET", "/hub/v1/healthz"),
            ("GET", "/hub/v1/claims/not-hex"),
            ("GET", "/hub/v1/claims/0123456789abcdef0123456789ABCDEF"),
            ("GET", "/hub/v1/claims/0123456789abcdef0123456789abcdef/x"),
            ("GET", "/hub/v1/claimsx"),
            ("GET", "/"),
        ] {
            let reply = send(fixture.claim_addr, &format!("{method} {path} HTTP/1.1\r\nHost: hub\r\nAuthorization: Bearer {key}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"));
            assert_eq!(reply.status, 404, "{method} {path}");
            assert_eq!(reply.header(MARKER_HEADER), Some("1"));
        }
        assert_eq!(claim_call(fixture.claim_addr, "PUT", &"a".repeat(32), Some("s")).status, 405);
        assert_eq!(send(fixture.claim_addr, "GET /hub/v1/claims HTTP/1.1\r\nHost: hub\r\nConnection: close\r\n\r\n").status, 405);
        // 본문은 4 KiB까지.
        let big = "x".repeat(CLAIM_BODY_LIMIT + 1);
        let reply = send(fixture.claim_addr, &format!("POST /hub/v1/claims HTTP/1.1\r\nHost: hub\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{big}", big.len()));
        assert_eq!(reply.status, 413);
        assert_eq!(claim_post(fixture.claim_addr, &"가".repeat(61), None).status, 400);
        // 기기용 listener는 승인 요청 경로를 열지 않아요(공개 경로는 4031 하나뿐).
        assert_eq!(get(fixture.addr, "/hub/v1/claims/0123456789abcdef0123456789abcdef", Some(&key)).status, 404);
    }

    /// 운영에서는 4031이 Access 헤더 없이 받고, 4030은 계속 헤더를 요구해요.
    #[test]
    fn claim_listener_needs_no_access_header_while_device_listener_still_does() {
        let home = TempHome::new();
        crate::state::write_hub_config(&home.0, &crate::state::HubConfig::new("https://hub.example.com".into(), "0a1b.access".into(), "cfast_Secret9".into())).unwrap();
        let hub = Arc::new(Hub::new(Store::new(&home.0), Box::new(Fixed { listing: Err("X"), token: None }), true));
        let (device_listener, claim_listener) = (TcpListener::bind("127.0.0.1:0").unwrap(), TcpListener::bind("127.0.0.1:0").unwrap());
        let (device_addr, claim_addr) = (device_listener.local_addr().unwrap(), claim_listener.local_addr().unwrap());
        let (a, b) = (Arc::clone(&hub), Arc::clone(&hub));
        thread::spawn(move || a.serve(device_listener));
        thread::spawn(move || b.serve_claims(claim_listener));
        assert_eq!(claim_post(claim_addr, "기기", None).status, 201);
        assert_eq!(get(device_addr, "/hub/v1/approvals", Some("k")).status, 403);
    }
}
