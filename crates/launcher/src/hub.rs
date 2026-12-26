//! `aam hub join|leave|status`: 이 기기를 다른 기기(허브)의 구독 로그인에 연결해요.
//!
//! 기기는 한 번만 초대 문자열로 등록하고, 이후 `aam-service` 브릿지가 `hub-client.json`의 기기 키로
//! 허브에서 만료가 짧은 access token만 받아요. refresh token과 API 키는 허브 밖으로 나오지 않아요.
//! 허브는 Cloudflare Tunnel과 Access 뒤에 있어서, 모든 요청에 초대 문자열로 받은 서비스 토큰을 헤더로 붙여요.
//!
//! 안전 규칙:
//! - 허브 주소는 `https://<호스트 이름>`만 받아요. 평문 http는 이 기기 안 주소(시험용)만 받아요.
//! - 초대 문자열은 명령 인자가 아니라 표준 입력으로 받아요(셸 기록과 프로세스 목록에 남지 않게).
//! - 기기 키·서비스 토큰·초대 문자열은 화면·오류·로그에 쓰지 않아요. 기기는 `deviceId`로만 가리켜요.
//! - `hub-client.json`은 임시 파일에 현재 사용자 전용으로 쓴 뒤 바꿔치기해요. 이미 있으면 덮어쓰지 않아요.
//! - 프록시 환경 변수는 쓰지 않고 리다이렉트는 따라가지 않아요. 응답은 64 KiB까지만 읽어요.
//! - 허브가 직접 만든 응답(`x-ojak-hub` 표시)만 허브의 답으로 읽어요. Cloudflare가 만든 401·403을 "폐기"로 읽지 않아요.

use aam_protocol::{
    hub::{access_value, normalize_url, Invite, ACCESS_ID_HEADER, ACCESS_SECRET_HEADER, MARKER_HEADER},
    secure, ApiError, Paths,
};
use reqwest::{blocking::Client, redirect::Policy, Method};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const CLIENT_FILE: &str = "hub-client.json";
const RESPONSE_LIMIT: u64 = 64 * 1024;
const NAME_LIMIT: usize = 60;
const CODE_LENGTH: usize = 10;

fn error(code: &str, message: impl Into<String>) -> ApiError {
    ApiError::new(code, message)
}

/// 기기 키와 서비스 토큰이 들어 있어 `Debug`를 두지 않아요.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct HubClient {
    version: u32,
    url: String,
    device_id: String,
    token: String,
    access_client_id: String,
    access_client_secret: String,
    joined_at: u64,
}

/// 허브 요청에 붙이는 Cloudflare Access 서비스 토큰.
#[derive(Clone, Copy)]
struct Access<'a> {
    id: &'a str,
    secret: &'a str,
}

impl HubClient {
    fn access(&self) -> Access<'_> {
        Access { id: &self.access_client_id, secret: &self.access_client_secret }
    }
}

fn client_path(paths: &Paths) -> PathBuf {
    paths.home.join(CLIENT_FILE)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as u64)
}

// ---- 순수 helper ----

/// 페어링 코드에서 구분선·공백을 빼고 대문자로 맞춰요. 영문·숫자 10자가 아니면 거절해요.
fn normalize_code(input: &str) -> Result<String, ApiError> {
    let code: String = input.chars().filter(|ch| !ch.is_whitespace() && *ch != '-').collect::<String>().to_ascii_uppercase();
    if code.len() != CODE_LENGTH || !code.chars().all(|ch| ch.is_ascii_alphanumeric()) {
        return Err(error("HUB_INVITE_INVALID", "초대 문자열의 코드가 맞지 않아요. 허브에서 aam-hub pair가 출력한 한 줄을 그대로 붙여 넣어 주세요."));
    }
    Ok(code)
}

/// 기기 이름은 1~60자, 제어 문자 없이. 앞뒤 공백은 지워요.
fn validate_name(input: &str) -> Result<String, ApiError> {
    let name = input.trim();
    if name.is_empty() || name.chars().count() > NAME_LIMIT || name.chars().any(char::is_control) {
        return Err(error("HUB_NAME_INVALID", "기기 이름은 제어 문자 없이 1자에서 60자 사이여야 해요."));
    }
    Ok(name.to_string())
}

fn truncate_name(raw: &str) -> String {
    raw.trim().chars().filter(|ch| !ch.is_control()).take(NAME_LIMIT).collect()
}

#[cfg(unix)]
fn raw_hostname() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: 버퍼 길이를 그대로 넘기고, 마지막 칸은 항상 0으로 끝내요.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
    if status != 0 {
        return None;
    }
    let end = buffer.iter().position(|byte| *byte == 0).unwrap_or(buffer.len());
    Some(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

#[cfg(not(unix))]
fn raw_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

fn default_name() -> String {
    let name = raw_hostname().map(|raw| truncate_name(&raw)).unwrap_or_default();
    if name.is_empty() {
        "device".into()
    } else {
        name
    }
}

fn is_device_id(value: &str) -> bool {
    value.len() == 8 && value.chars().all(|ch| ch.is_ascii_hexdigit())
}

/// 헤더에 넣어도 안전한 기기 키인지(64자 이하 안전한 문자만). 값은 오류에 쓰지 않아요.
fn is_device_key(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.chars().all(|ch| ch.is_ascii_alphanumeric() || "-_.~+/=".contains(ch))
}

/// epoch 밀리초를 `YYYY-MM-DD HH:MM UTC`로 바꿔요(표준 시간대 정보를 따로 읽지 않아요).
fn format_time(ms: u64) -> String {
    let seconds = ms / 1000;
    let days = (seconds / 86_400) as i64;
    let minutes = (seconds % 86_400) / 60;
    // Howard Hinnant의 civil_from_days.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era = (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02} UTC", minutes / 60, minutes % 60)
}

fn provider_label(provider: &str) -> &str {
    match provider {
        "anthropic" => "Claude",
        "openai-codex" => "Codex",
        other => other,
    }
}

/// API 키 공급자 이름. 허브는 gateway 공급자(`anthropic`·`openai`)를 준다.
fn api_provider_label(provider: &str) -> &str {
    match provider {
        "anthropic" => "Anthropic",
        "openai" => "OpenAI",
        other => other,
    }
}

// ---- HTTP ----

struct Reply {
    status: u16,
    /// 허브가 직접 만든 응답인지. Cloudflare가 대신 만든 응답(Access 거절, 터널 오류)은 `false`예요.
    from_hub: bool,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
    fn error_code(&self) -> Option<String> {
        self.json()?.pointer("/error/code")?.as_str().map(str::to_string)
    }
    /// Cloudflare Access가 서비스 토큰을 받아 주지 않았거나, 허브가 Access를 거치지 않은 요청이라고 거절했어요.
    fn access_denied(&self) -> bool {
        (!self.from_hub && matches!(self.status, 300..=399 | 401 | 403)) || (self.from_hub && self.error_code().as_deref() == Some("HUB_ACCESS_REQUIRED"))
    }
}

fn http_client() -> Result<Client, ApiError> {
    Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("aam-launcher/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| error("HUB_CLIENT_FAILED", "허브 연결을 준비하지 못했어요."))
}

fn unreachable_error() -> ApiError {
    error("HUB_UNREACHABLE", "허브에 닿지 못했어요. 이 기기의 인터넷 연결과, 허브 기기에서 aam-hub serve와 cloudflared가 켜져 있는지 확인해 주세요.")
}

fn access_denied_error() -> ApiError {
    error(
        "HUB_ACCESS_DENIED",
        "Cloudflare Access가 서비스 토큰을 받아 주지 않았어요. 토큰이 만료됐거나 지워졌는지, 허브 주소의 Access 정책(Service Auth)에 이 토큰이 들어 있는지 확인해 주세요.",
    )
}

/// 본문은 64 KiB까지만 읽고, 넘으면 응답이 아닌 것으로 봐요.
fn send(client: &Client, url: &str, access: Access<'_>, token: Option<&str>, body: Option<&Value>) -> Result<Reply, ApiError> {
    let method = if body.is_some() { Method::POST } else { Method::GET };
    send_as(client, method, url, Some(access), token, body)
}

/// `access`가 없으면 Access 헤더를 붙이지 않아요(공개 승인 요청 경로).
fn send_as(client: &Client, method: Method, url: &str, access: Option<Access<'_>>, token: Option<&str>, body: Option<&Value>) -> Result<Reply, ApiError> {
    let mut request = client.request(method, url);
    if let Some(access) = access {
        request = request.header(ACCESS_ID_HEADER, access.id).header(ACCESS_SECRET_HEADER, access.secret);
    }
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.header("Content-Type", "application/json").body(body.to_string());
    }
    let response = request.send().map_err(|_| unreachable_error())?;
    let status = response.status().as_u16();
    let from_hub = response.headers().contains_key(MARKER_HEADER);
    let mut bytes = Vec::new();
    response
        .take(RESPONSE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error("HUB_RESPONSE_INVALID", "허브 응답을 끝까지 읽지 못했어요."))?;
    if bytes.len() as u64 > RESPONSE_LIMIT {
        return Err(error("HUB_RESPONSE_INVALID", "허브 응답이 너무 커요. 허브 주소가 맞는지 확인해 주세요."));
    }
    Ok(Reply { status, from_hub, body: bytes })
}

fn healthz(client: &Client, url: &str, access: Access<'_>) -> Result<(), ApiError> {
    let reply = send(client, &format!("{url}/hub/v1/healthz"), access, None, None)?;
    if reply.access_denied() {
        return Err(access_denied_error());
    }
    let ok = reply.from_hub && reply.status == 200 && reply.json().and_then(|value| value.get("ok").and_then(Value::as_bool)) == Some(true);
    if ok {
        Ok(())
    } else if reply.from_hub || reply.status == 200 {
        Err(error("HUB_RESPONSE_INVALID", "이 주소는 Ojak 허브가 아닌 것 같아요. 허브 기기의 Ojak 버전과 주소를 확인해 주세요."))
    } else {
        // Cloudflare가 만든 5xx: 터널은 있지만 허브 프로그램이 꺼져 있어요.
        Err(unreachable_error())
    }
}

// ---- 파일 ----

fn read_client(paths: &Paths) -> Result<Option<HubClient>, ApiError> {
    let path = client_path(paths);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(error("HUB_CLIENT_UNREADABLE", "hub-client.json을 읽지 못했어요.")),
    };
    let client: HubClient = serde_json::from_str(&text)
        .map_err(|_| error("HUB_CLIENT_UNREADABLE", "hub-client.json 형식이 맞지 않아요. aam hub leave로 지우고 다시 등록해 주세요."))?;
    let valid = client.version == 1
        && normalize_url(&client.url).as_deref() == Some(client.url.as_str())
        && is_device_id(&client.device_id)
        && is_device_key(&client.token)
        && access_value(&client.access_client_id)
        && access_value(&client.access_client_secret);
    if !valid {
        return Err(error("HUB_CLIENT_UNREADABLE", "hub-client.json 내용이 맞지 않아요. aam hub leave로 지우고 다시 등록해 주세요."));
    }
    Ok(Some(client))
}

/// 임시 파일(사용자 전용) → 쓰기 → 동기화 → 이름 바꾸기. 이미 있으면 덮어쓰지 않도록 호출 전에 확인해요.
fn write_client(paths: &Paths, client: &HubClient) -> Result<(), ApiError> {
    let failed = || error("HUB_CLIENT_WRITE_FAILED", "hub-client.json을 쓰지 못했어요. 앱 폴더 권한을 확인해 주세요.");
    secure::restrict_dir(&paths.home).map_err(|_| failed())?;
    let path = client_path(paths);
    let temporary = paths.home.join(format!(".{CLIENT_FILE}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let mut bytes = serde_json::to_vec_pretty(client).map_err(|_| failed())?;
    bytes.push(b'\n');
    let written = (|| -> std::io::Result<()> {
        let mut file = secure::private_options(fs::OpenOptions::new().write(true).create_new(true)).open(&temporary)?;
        secure::restrict_file(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(failed());
    }
    Ok(())
}

// ---- 명령 ----

pub(crate) fn join(paths: &Paths, name: Option<&str>) -> Result<(), ApiError> {
    if client_path(paths).exists() {
        return Err(error("HUB_ALREADY_JOINED", "이미 허브에 연결돼 있어요. 다른 허브에 등록하려면 먼저 aam hub leave를 실행해 주세요."));
    }
    let invite = secure::read_secret_line("허브에서 받은 초대 문자열(입력은 보이지 않아요): ")
        .map_err(|_| error("HUB_INVITE_INVALID", "표준 입력에서 초대 문자열을 읽지 못했어요."))?;
    join_with(paths, &invite, name)
}

fn join_with(paths: &Paths, invite: &str, name: Option<&str>) -> Result<(), ApiError> {
    let invite = Invite::parse(invite).ok_or_else(|| {
        error("HUB_INVITE_INVALID", "초대 문자열 형식이 맞지 않아요. 허브에서 aam-hub pair가 출력한 한 줄을 그대로 붙여 넣어 주세요.")
    })?;
    let code = normalize_code(&invite.code)?;
    let name = match name {
        Some(name) => validate_name(name)?,
        None => default_name(),
    };
    if client_path(paths).exists() {
        return Err(error("HUB_ALREADY_JOINED", "이미 허브에 연결돼 있어요. 다른 허브에 등록하려면 먼저 aam hub leave를 실행해 주세요."));
    }
    let access = Access { id: &invite.access_client_id, secret: &invite.access_client_secret };
    let url = &invite.url;
    let client = http_client()?;
    healthz(&client, url, access)?;
    let reply = send(&client, &format!("{url}/hub/v1/pair"), access, None, Some(&json!({"code": code, "name": name})))?;
    if reply.access_denied() {
        return Err(access_denied_error());
    }
    match (reply.status, reply.error_code().as_deref()) {
        (200, _) if reply.from_hub => {}
        (_, Some("HUB_PAIR_REJECTED")) => {
            return Err(error("HUB_PAIR_REJECTED", "초대 문자열이 맞지 않거나 이미 썼거나 10분이 지났어요. 허브에서 aam-hub pair로 새로 만들어 다시 시도해 주세요."))
        }
        (_, Some("HUB_PAIR_LOCKED")) => {
            return Err(error("HUB_PAIR_LOCKED", "틀린 시도가 너무 많아 잠시 막혔어요. 10분쯤 뒤에 허브에서 aam-hub pair로 새로 만들어 다시 시도해 주세요."))
        }
        _ => return Err(error("HUB_PAIR_FAILED", "허브가 등록을 받아들이지 않았어요. 허브 상태를 확인해 주세요.")),
    }
    let body = reply.json().unwrap_or(Value::Null);
    let device_id = body.get("deviceId").and_then(Value::as_str).unwrap_or_default();
    let token = body.get("token").and_then(Value::as_str).unwrap_or_default();
    if !is_device_id(device_id) || !is_device_key(token) {
        return Err(error("HUB_RESPONSE_INVALID", "허브 응답 형식이 맞지 않아요. 허브와 이 기기의 Ojak 버전을 확인해 주세요."));
    }
    let record = HubClient {
        version: 1,
        url: url.clone(),
        device_id: device_id.to_string(),
        token: token.to_string(),
        access_client_id: invite.access_client_id.clone(),
        access_client_secret: invite.access_client_secret.clone(),
        joined_at: now_ms(),
    };
    write_client(paths, &record)?;
    println!("허브 {url}에 기기 {} 로 등록했어요. 계정은 1분쯤 안에 omp에 나타나요.", record.device_id);
    Ok(())
}

// ---- 승인 코드로 붙이기 ----

const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// 허브가 알려 준 만료 시각을 믿을 수 없을 때(기기 시계 차이) 쓰는 기본 대기 시간.
const DEFAULT_CLAIM_WAIT: Duration = Duration::from_secs(10 * 60);
const MAX_CLAIM_WAIT: Duration = Duration::from_secs(15 * 60);

/// Ctrl+C·종료 신호가 오면 켜져요.
static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_stop_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_stop_handlers() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: 핸들러는 원자 변수 하나만 바꾸는 async-signal-safe 함수예요.
        unsafe {
            libc::signal(signal, on_stop_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
}

#[cfg(not(unix))]
fn install_stop_handlers() {}

/// `https://`를 빼고 넣은 주소도 받아요.
fn parse_hub_url(input: &str) -> Result<String, ApiError> {
    let text = input.trim();
    let full = if text.starts_with("https://") || text.starts_with("http://") { text.to_string() } else { format!("https://{text}") };
    normalize_url(&full).ok_or_else(|| {
        error("HUB_URL_INVALID", "허브 주소 형식이 맞지 않아요. ojak-hub.lapal.ai처럼 호스트 이름만 넣어 주세요(IP 주소·경로는 받지 않아요).")
    })
}

fn is_claim_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_claim_secret(value: &str) -> bool {
    (20..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn response_invalid() -> ApiError {
    error("HUB_RESPONSE_INVALID", "허브 응답 형식이 맞지 않아요. 허브와 이 기기의 Ojak 버전, 주소를 확인해 주세요.")
}

fn claim_expired() -> ApiError {
    error("HUB_CLAIM_EXPIRED", "승인 요청이 만료됐거나 거절됐어요. 새로 연결 요청을 만들어 주세요.")
}

struct Claim {
    id: String,
    secret: String,
    code: String,
    expires_at: u64,
}

fn create_claim(client: &Client, url: &str, name: &str) -> Result<Claim, ApiError> {
    let reply = send_as(client, Method::POST, &format!("{url}/hub/v1/claims"), None, None, Some(&json!({"name": name})))?;
    if !reply.from_hub {
        // Cloudflare가 대신 만든 응답이거나 다른 서버예요.
        return Err(if reply.status == 200 || reply.status == 201 { response_invalid() } else { unreachable_error() });
    }
    if reply.status == 429 && reply.error_code().as_deref() == Some("HUB_CLAIM_LIMITED") {
        return Err(error("HUB_CLAIM_LIMITED", "승인 요청이 너무 많아요. 10분쯤 뒤에 다시 시도해 주세요."));
    }
    if reply.status != 201 {
        return Err(response_invalid());
    }
    let body = reply.json().unwrap_or(Value::Null);
    let text = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let claim = Claim { id: text("claimId"), secret: text("secret"), code: text("code"), expires_at: body.get("expiresAt").and_then(Value::as_u64).unwrap_or(0) };
    let valid = is_claim_id(&claim.id) && is_claim_secret(&claim.secret) && claim.code.len() == 6 && claim.code.bytes().all(|byte| byte.is_ascii_digit()) && claim.expires_at > 0;
    if !valid {
        return Err(response_invalid());
    }
    Ok(claim)
}

/// 승인을 기다리는 최대 시간. 허브의 만료 시각이 기기 시계와 어긋나 쓸 수 없으면 기본값을 써요.
fn claim_wait(expires_at: u64, now: u64) -> Duration {
    let remaining = expires_at.saturating_sub(now);
    if remaining == 0 || remaining > MAX_CLAIM_WAIT.as_millis() as u64 {
        DEFAULT_CLAIM_WAIT
    } else {
        Duration::from_millis(remaining)
    }
}

enum Poll {
    Pending,
    Approved(Box<HubClient>),
}

fn poll_claim(client: &Client, url: &str, claim: &Claim) -> Result<Poll, ApiError> {
    // 일시적 실패(닿지 않음, Cloudflare·허브의 5xx)는 계속 시도해요.
    let Ok(reply) = send_as(client, Method::GET, &format!("{url}/hub/v1/claims/{}", claim.id), None, Some(&claim.secret), None) else {
        return Ok(Poll::Pending);
    };
    if !reply.from_hub {
        // 표시 없는 200은 다른 서버라서 기기 키로 받지 않아요.
        return if reply.status == 200 { Err(response_invalid()) } else { Ok(Poll::Pending) };
    }
    match reply.status {
        404 => return Err(claim_expired()),
        200 => {}
        _ => return Ok(Poll::Pending),
    }
    let body = reply.json().unwrap_or(Value::Null);
    match body.get("state").and_then(Value::as_str) {
        Some("pending") => Ok(Poll::Pending),
        Some("approved") => {
            let text = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default();
            let hub_url = normalize_url(text("url")).ok_or_else(response_invalid)?;
            let record = HubClient {
                version: 1,
                url: hub_url,
                device_id: text("deviceId").to_string(),
                token: text("token").to_string(),
                access_client_id: text("accessClientId").to_string(),
                access_client_secret: text("accessClientSecret").to_string(),
                joined_at: now_ms(),
            };
            if !is_device_id(&record.device_id) || !is_device_key(&record.token) || !access_value(&record.access_client_id) || !access_value(&record.access_client_secret) {
                return Err(response_invalid());
            }
            Ok(Poll::Approved(Box::new(record)))
        }
        _ => Err(response_invalid()),
    }
}

/// 기다리는 동안 멈춤 신호를 자주 확인해요. 신호가 오면 `true`.
fn sleep_unless_stopped(duration: Duration, stop: &AtomicBool) -> bool {
    let end = Instant::now() + duration;
    while Instant::now() < end {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        thread::sleep(Duration::from_millis(50).min(end.saturating_duration_since(Instant::now())));
    }
    stop.load(Ordering::SeqCst)
}

fn cancel_claim(client: &Client, url: &str, claim: &Claim) {
    let _ = send_as(client, Method::DELETE, &format!("{url}/hub/v1/claims/{}", claim.id), None, Some(&claim.secret), None);
}

pub(crate) enum RequestEvent<'a> {
    Code { code: &'a str, expires_at: u64 },
    Joined { device_id: &'a str, url: &'a str },
}

/// `aam hub request`: 승인 코드를 만들고, 이미 붙은 기기가 승인할 때까지 기다려요.
pub(crate) fn request(paths: &Paths, url: &str, name: Option<&str>, as_json: bool) -> Result<(), ApiError> {
    install_stop_handlers();
    request_with(paths, url, name, POLL_INTERVAL, &STOP, &mut |event| {
        let line = match (&event, as_json) {
            (RequestEvent::Code { code, expires_at }, true) => json!({"event": "code", "code": code, "expiresAt": expires_at}).to_string(),
            (RequestEvent::Joined { device_id, url }, true) => json!({"event": "joined", "deviceId": device_id, "url": url}).to_string(),
            (RequestEvent::Code { code, expires_at }, false) => format!(
                "승인 코드: {code}\n이미 연결된 기기의 Ojak › 연결 › 기기 허브 › 새 기기 승인에 이 코드를 넣어 주세요. {}까지 유효해요. 승인을 기다리는 중이에요(Ctrl+C로 취소).",
                format_time(*expires_at)
            ),
            (RequestEvent::Joined { device_id, url }, false) => format!("허브 {url}에 기기 {device_id} 로 등록했어요. 계정은 1분쯤 안에 omp에 나타나요."),
        };
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    })
}

fn request_with(paths: &Paths, url: &str, name: Option<&str>, interval: Duration, stop: &AtomicBool, emit: &mut dyn FnMut(RequestEvent<'_>)) -> Result<(), ApiError> {
    let url = parse_hub_url(url)?;
    let name = match name {
        Some(name) => validate_name(name)?,
        None => default_name(),
    };
    let already = || error("HUB_ALREADY_JOINED", "이미 허브에 연결돼 있어요. 다른 허브에 등록하려면 먼저 aam hub leave를 실행해 주세요.");
    if client_path(paths).exists() {
        return Err(already());
    }
    let client = http_client()?;
    let claim = create_claim(&client, &url, &name)?;
    emit(RequestEvent::Code { code: &claim.code, expires_at: claim.expires_at });
    let deadline = Instant::now() + claim_wait(claim.expires_at, now_ms()) + Duration::from_secs(5);
    loop {
        if sleep_unless_stopped(interval, stop) {
            cancel_claim(&client, &url, &claim);
            return Err(error("HUB_REQUEST_CANCELLED", "연결 요청을 취소했어요."));
        }
        match poll_claim(&client, &url, &claim)? {
            Poll::Approved(record) => {
                if client_path(paths).exists() {
                    return Err(already());
                }
                write_client(paths, &record)?;
                // 받았다고 알린다. 알리지 못해도 허브는 이 기기가 한 번 쓰이면 그대로 두고, 만료 때 쓰이지 않은 기기만 지운다.
                cancel_claim(&client, &url, &claim);
                emit(RequestEvent::Joined { device_id: &record.device_id, url: &record.url });
                return Ok(());
            }
            Poll::Pending if Instant::now() >= deadline => return Err(claim_expired()),
            Poll::Pending => {}
        }
    }
}

pub(crate) fn leave(paths: &Paths) -> Result<(), ApiError> {
    let known = read_client(paths).ok().flatten();
    match fs::remove_file(client_path(paths)) {
        Ok(()) => {}
        Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => {
            println!("허브에 연결돼 있지 않아요.");
            return Ok(());
        }
        Err(_) => return Err(error("HUB_CLIENT_WRITE_FAILED", "hub-client.json을 지우지 못했어요. 앱 폴더 권한을 확인해 주세요.")),
    }
    println!("이 기기의 허브 연결을 지웠어요. 허브 계정은 1분쯤 안에 멈춰요.");
    match known {
        Some(client) => println!("허브에서도 이 기기를 폐기해 주세요: aam-hub revoke {}", client.device_id),
        None => println!("허브에서도 이 기기를 폐기해 주세요: aam-hub devices로 기기 ID를 찾아 aam-hub revoke <ID>를 실행해요."),
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct StatusReport {
    joined: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    joined_at: Option<u64>,
    reachable: bool,
    /// 허브가 이 기기 키를 거절했는지(폐기됨).
    revoked: bool,
    /// 공급자별 허브 계정 수. 허브에 닿지 못했거나 폐기된 경우 `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    accounts: Option<BTreeMap<String, u64>>,
    /// 허브가 중계해 주는 API 키 수(공급자별). 예전 허브는 `apiAccounts`를 주지 않아 `None`이다.
    #[serde(skip_serializing_if = "Option::is_none")]
    api_accounts: Option<BTreeMap<String, u64>>,
    /// 허브가 알려 준 추가 과금 옵트인(허브 계정의 크레딧·API 키에 적용). 예전 허브는 주지 않아 `None`이고, 그때 기기는 자기 설정을 쓴다.
    #[serde(skip_serializing_if = "Option::is_none")]
    billing: Option<BTreeMap<String, bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// 허브 응답의 `billing` 중 불리언 값만. 없거나 객체가 아니면 `None`.
fn hub_billing(body: &Value) -> Option<BTreeMap<String, bool>> {
    let flags: BTreeMap<String, bool> = body.get("billing")?.as_object()?.iter().filter_map(|(name, value)| Some((name.clone(), value.as_bool()?))).collect();
    (!flags.is_empty()).then_some(flags)
}

/// `hub status` 사람용 줄. 받는 기기가 허브 계정에 적용하는 값만 보여 준다.
fn billing_line(flags: &BTreeMap<String, bool>) -> String {
    let on = |name: &str| if flags.get(name).copied().unwrap_or(false) { "켜짐" } else { "꺼짐" };
    let both = |opt_in: &str, parallel: &str| if flags.get(opt_in).copied().unwrap_or(false) && flags.get(parallel).copied().unwrap_or(false) { "켜짐" } else { "꺼짐" };
    format!(
        "허브 추가 과금(허브 계정에 적용): Codex 크레딧 {} · 크레딧 병행 {} · OpenAI API {} · API 병행 {} · Claude API {}",
        on("useCreditsAfterLimit"),
        both("useCreditsAfterLimit", "codexCreditsParallel"),
        on("useOpenaiApiAfterLimit"),
        both("useOpenaiApiAfterLimit", "codexApiParallel"),
        on("useApiCreditAfterLimit"),
    )
}

fn count_by_provider(body: &Value) -> Option<BTreeMap<String, u64>> {
    let mut counts = BTreeMap::new();
    for account in body.get("accounts")?.as_array()? {
        let provider = account.get("provider").and_then(Value::as_str)?;
        *counts.entry(provider.to_string()).or_insert(0) += 1;
    }
    Some(counts)
}

/// `apiAccounts`의 공급자별 수. 없거나 배열이 아니거나 형식이 틀린 행이 있으면 `None`(구독 계정 수에는 영향이 없다).
fn count_api_by_provider(body: &Value) -> Option<BTreeMap<String, u64>> {
    let mut counts = BTreeMap::new();
    for account in body.get("apiAccounts")?.as_array()? {
        let provider = account.get("provider").and_then(Value::as_str)?;
        *counts.entry(provider.to_string()).or_insert(0) += 1;
    }
    Some(counts)
}

fn format_status(report: &StatusReport) -> String {
    if !report.joined {
        return "허브에 연결돼 있지 않아요. 허브에서 aam-hub pair로 초대 문자열을 만든 뒤, 이 기기에서 aam hub join을 실행해 붙여 넣어 주세요.".into();
    }
    let mut lines = vec![
        format!("허브: {}", report.url.as_deref().unwrap_or("-")),
        format!("기기 ID: {}", report.device_id.as_deref().unwrap_or("-")),
    ];
    if let Some(joined) = report.joined_at {
        lines.push(format!("등록한 때: {}", format_time(joined)));
    }
    lines.push(format!("허브 연결: {}", if report.reachable { "닿아요" } else { "닿지 않아요" }));
    if report.revoked {
        lines.push("이 기기는 허브에서 폐기됐어요. aam hub leave 뒤 허브에서 aam-hub pair로 새 초대 문자열을 받아 다시 등록해 주세요.".into());
    } else if let Some(accounts) = &report.accounts {
        let total: u64 = accounts.values().sum();
        if total == 0 {
            lines.push("허브 계정: 0개".into());
        } else {
            let parts: Vec<String> = accounts.iter().map(|(provider, count)| format!("{} {count}개", provider_label(provider))).collect();
            lines.push(format!("허브 계정: {total}개 ({})", parts.join(", ")));
        }
    }
    if !report.revoked {
        if let Some(api) = report.api_accounts.as_ref().filter(|api| !api.is_empty()) {
            let total: u64 = api.values().sum();
            let parts: Vec<String> = api.iter().map(|(provider, count)| format!("{} {count}개", api_provider_label(provider))).collect();
            lines.push(format!("허브 API 키: {total}개 ({})", parts.join(", ")));
        }
        if let Some(flags) = &report.billing {
            lines.push(billing_line(flags));
        }
    }
    if let Some(message) = &report.error {
        lines.push(message.clone());
    }
    lines.join("\n")
}

fn build_status(paths: &Paths) -> Result<StatusReport, ApiError> {
    let Some(record) = read_client(paths)? else {
        return Ok(StatusReport { joined: false, url: None, device_id: None, joined_at: None, reachable: false, revoked: false, accounts: None, api_accounts: None, billing: None, error: None });
    };
    let mut report = StatusReport {
        joined: true,
        url: Some(record.url.clone()),
        device_id: Some(record.device_id.clone()),
        joined_at: Some(record.joined_at),
        reachable: false,
        revoked: false,
        accounts: None,
        api_accounts: None,
        billing: None,
        error: None,
    };
    let client = http_client()?;
    if let Err(failure) = healthz(&client, &record.url, record.access()) {
        report.error = Some(failure.message);
        return Ok(report);
    }
    report.reachable = true;
    match send(&client, &format!("{}/hub/v1/accounts", record.url), record.access(), Some(&record.token), None) {
        Ok(reply) if reply.access_denied() => report.error = Some(access_denied_error().message),
        Ok(reply) if reply.from_hub && reply.status == 200 => match reply.json().as_ref().and_then(count_by_provider) {
            Some(counts) => {
                report.accounts = Some(counts);
                report.api_accounts = reply.json().as_ref().and_then(count_api_by_provider);
                report.billing = reply.json().as_ref().and_then(hub_billing);
            }
            None => report.error = Some("허브 계정 목록 형식이 맞지 않아요.".into()),
        },
        Ok(reply) if reply.from_hub && reply.status == 401 => report.revoked = true,
        Ok(_) => report.error = Some("허브에서 계정 목록을 받지 못했어요.".into()),
        Err(failure) => report.error = Some(failure.message),
    }
    Ok(report)
}

pub(crate) fn status(paths: &Paths, as_json: bool) -> Result<(), ApiError> {
    let report = build_status(paths)?;
    if as_json {
        let text = serde_json::to_string_pretty(&report).map_err(|_| error("SERIALIZATION_FAILED", "결과를 만들지 못했어요."))?;
        println!("{text}");
    } else {
        println!("{}", format_status(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    fn temp_paths() -> Paths {
        let home = std::env::temp_dir().join(format!("aam-hub-test-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&home).unwrap();
        Paths { profiles: home.join("profiles"), socket: home.join("socket"), database: home.join("state.sqlite"), home }
    }

    #[test]
    fn code_is_normalised() {
        assert_eq!(normalize_code("abcde-fghjk").unwrap(), "ABCDEFGHJK");
        assert_eq!(normalize_code(" ABCDEFGHJK ").unwrap(), "ABCDEFGHJK");
        assert_eq!(normalize_code("aBcDe - 2345K").unwrap(), "ABCDE2345K");
        for bad in ["", "ABCDE", "ABCDE-FGHJK-L", "ABCDE-FGHJ!", "ABCDE-FGHJ한"] {
            assert_eq!(normalize_code(bad).unwrap_err().code, "HUB_INVITE_INVALID", "{bad}");
        }
    }

    #[test]
    fn names_are_checked_and_truncated() {
        assert_eq!(validate_name("  내 맥북 ").unwrap(), "내 맥북");
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name(&"a".repeat(61)).is_err());
        assert!(validate_name("a\nb").is_err());
        assert_eq!(truncate_name(&"가".repeat(80)).chars().count(), 60);
        assert_eq!(truncate_name(" host\n"), "host");
        assert!(!default_name().is_empty());
        assert!(default_name().chars().count() <= 60);
    }

    #[test]
    fn time_is_formatted_in_utc() {
        assert_eq!(format_time(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_time(1_700_000_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(format_time(951_782_400_000 + 60_000 * 61), "2000-02-29 01:01 UTC");
    }

    #[test]
    fn status_text_never_contains_token_and_explains_states() {
        let not_joined = StatusReport { joined: false, url: None, device_id: None, joined_at: None, reachable: false, revoked: false, accounts: None, api_accounts: None, billing: None, error: None };
        assert!(format_status(&not_joined).contains("연결돼 있지 않아요"));
        let mut accounts = BTreeMap::new();
        accounts.insert("anthropic".to_string(), 2);
        accounts.insert("openai-codex".to_string(), 1);
        let ok = StatusReport {
            joined: true,
            url: Some("https://hub.example.com".into()),
            device_id: Some("0a1b2c3d".into()),
            joined_at: Some(0),
            reachable: true,
            revoked: false,
            accounts: Some(accounts),
            api_accounts: Some(BTreeMap::from([("anthropic".to_string(), 2), ("openai".to_string(), 1)])),
            billing: None,
            error: None,
        };
        let text = format_status(&ok);
        assert!(text.contains("기기 ID: 0a1b2c3d") && text.contains("닿아요") && text.contains("3개 (Claude 2개, Codex 1개)"), "{text}");
        assert!(text.contains("허브 API 키: 3개 (Anthropic 2개, OpenAI 1개)"), "{text}");
        // 예전 허브(apiAccounts 없음)나 0개면 줄이 없다.
        assert!(!format_status(&StatusReport { api_accounts: None, ..ok.clone() }).contains("허브 API 키"));
        assert!(!format_status(&StatusReport { api_accounts: Some(BTreeMap::new()), ..ok.clone() }).contains("허브 API 키"));
        assert!(!text.contains("허브 추가 과금"), "예전 허브는 과금 줄이 없다");
        // 병행은 기존 옵트인과 함께 켜져야 켜짐이다.
        let billing = hub_billing(&json!({"billing": {"useCreditsAfterLimit": true, "codexCreditsParallel": true, "useOpenaiApiAfterLimit": false, "codexApiParallel": true, "useApiCreditAfterLimit": false}}));
        let with_billing = format_status(&StatusReport { billing, ..ok.clone() });
        assert!(with_billing.contains("Codex 크레딧 켜짐 · 크레딧 병행 켜짐 · OpenAI API 꺼짐 · API 병행 꺼짐 · Claude API 꺼짐"), "{with_billing}");
        assert!(hub_billing(&json!({})).is_none());
        let revoked = StatusReport { revoked: true, accounts: None, api_accounts: None, ..ok };
        assert!(format_status(&revoked).contains("폐기됐어요"));
        let value = serde_json::to_value(&revoked).unwrap();
        assert!(value.get("token").is_none() && value["deviceId"] == "0a1b2c3d" && value["revoked"] == true);
    }

    #[test]
    fn counts_accounts_by_provider() {
        let body = json!({"accounts": [{"provider": "anthropic"}, {"provider": "anthropic"}, {"provider": "openai-codex"}]});
        let counts = count_by_provider(&body).unwrap();
        assert_eq!((counts["anthropic"], counts["openai-codex"]), (2, 1));
        assert!(count_by_provider(&json!({"accounts": [{"id": "x"}]})).is_none());
        assert!(count_by_provider(&json!({})).is_none());
    }

    /// 요청 하나씩 읽고 `(상태, 허브 표시 여부, 본문)` 응답을 돌려주는 가짜 허브. 받은 요청(헤더+본문)을 채널로 넘겨요.
    /// 표시가 없는 응답은 Cloudflare가 대신 만든 응답을 흉내 내요.
    fn fake_hub(replies: Vec<(u16, bool, String)>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for (status, marked, body) in replies {
                let Ok((stream, _)) = listener.accept() else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    let done = line == "\r\n";
                    head.push_str(&line);
                    if done {
                        break;
                    }
                }
                let mut payload = vec![0u8; length];
                reader.read_exact(&mut payload).unwrap();
                head.push_str(&String::from_utf8_lossy(&payload));
                let _ = sender.send(head);
                let mut stream = stream;
                let marker = if marked { "x-ojak-hub: 1\r\n" } else { "" };
                let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{marker}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        (format!("http://{address}"), receiver)
    }

    const ACCESS_ID: &str = "0a1b.access";
    const ACCESS_SECRET: &str = "cfast_Secret9";

    fn invite(url: &str, code: &str) -> String {
        format!("ojak-hub-1,{url},{code},{ACCESS_ID},{ACCESS_SECRET}")
    }

    fn client(url: &str, key: &str) -> HubClient {
        HubClient { version: 1, url: url.into(), device_id: "0a1b2c3d".into(), token: key.into(), access_client_id: ACCESS_ID.into(), access_client_secret: ACCESS_SECRET.into(), joined_at: 0 }
    }

    fn carries_access_token(request: &str) -> bool {
        let lower = request.to_ascii_lowercase();
        lower.contains("cf-access-client-id: 0a1b.access\r\n") && lower.contains("cf-access-client-secret: cfast_secret9\r\n")
    }

    #[test]
    fn join_sends_the_service_token_and_writes_a_private_file() {
        let paths = temp_paths();
        let key = "ab".repeat(32);
        let (url, requests) = fake_hub(vec![
            (200, true, r#"{"ok":true,"version":"1"}"#.into()),
            (200, true, format!(r#"{{"deviceId":"0a1b2c3d","token":"{key}"}}"#)),
        ]);
        join_with(&paths, &invite(&url, "abcde-fghjk"), Some("테스트 기기")).unwrap();
        let health = requests.recv().unwrap();
        assert!(health.starts_with("GET /hub/v1/healthz ") && carries_access_token(&health), "{health}");
        let pair = requests.recv().unwrap();
        assert!(pair.starts_with("POST /hub/v1/pair ") && carries_access_token(&pair), "{pair}");
        assert!(pair.contains(r#""code":"ABCDEFGHJK""#) && pair.contains("테스트 기기"), "{pair}");
        let record = read_client(&paths).unwrap().unwrap();
        assert!(record == HubClient { joined_at: record.joined_at, ..client(&url, &key) });
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(client_path(&paths)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&paths.home).unwrap().flatten().filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
        // 이미 연결돼 있으면 서버에 묻기 전에 거절한다.
        assert_eq!(join_with(&paths, &invite(&url, "ABCDEFGHJK"), None).unwrap_err().code, "HUB_ALREADY_JOINED");
        leave(&paths).unwrap();
        assert!(!client_path(&paths).exists());
        leave(&paths).unwrap();
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn join_refuses_a_malformed_invite_before_contacting_anything() {
        let paths = temp_paths();
        for bad in [
            "",
            "ABCDE-FGHJK",
            "https://hub.example.com ABCDE-FGHJK",
            "ojak-hub-1,http://hub.example.com,ABCDE-FGHJK,id,secret",
            "ojak-hub-1,https://hub.example.com,ABCDE,id,secret",
            "ojak-hub-1,https://hub.example.com,ABCDE-FGHJK,id",
        ] {
            let failure = join_with(&paths, bad, Some("n")).unwrap_err();
            assert_eq!(failure.code, "HUB_INVITE_INVALID", "{bad}");
            assert!(bad.is_empty() || !failure.message.contains(bad), "오류에 초대 문자열이 들어갔어요");
        }
        assert!(!client_path(&paths).exists());
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn join_maps_rejections_and_leaves_no_file() {
        for (body, code) in [
            (r#"{"error":{"code":"HUB_PAIR_REJECTED","message":"x"}}"#, "HUB_PAIR_REJECTED"),
            (r#"{"error":{"code":"HUB_PAIR_LOCKED","message":"x"}}"#, "HUB_PAIR_LOCKED"),
            (r#"{"error":{"code":"HUB_ACCESS_REQUIRED","message":"x"}}"#, "HUB_ACCESS_DENIED"),
            (r#"{"error":{"code":"OTHER","message":"x"}}"#, "HUB_PAIR_FAILED"),
        ] {
            let paths = temp_paths();
            let status = if code == "HUB_PAIR_LOCKED" { 429 } else { 403 };
            let (url, _requests) = fake_hub(vec![(200, true, r#"{"ok":true}"#.into()), (status, true, body.into())]);
            let failure = join_with(&paths, &invite(&url, "ABCDEFGHJK"), Some("n")).unwrap_err();
            assert_eq!(failure.code, code);
            assert!(!client_path(&paths).exists());
            let _ = fs::remove_dir_all(&paths.home);
        }
    }

    /// Cloudflare가 대신 만든 응답(표시 없음)은 허브의 답으로 읽지 않아요.
    #[test]
    fn join_tells_cloudflare_denial_and_outage_apart_from_the_hub() {
        let paths = temp_paths();
        for (status, body, code) in [
            (403, "<html>forbidden</html>", "HUB_ACCESS_DENIED"),
            (302, "", "HUB_ACCESS_DENIED"),
            (502, "error code: 502", "HUB_UNREACHABLE"),
            (530, "error code: 1033", "HUB_UNREACHABLE"),
            // 표시 없는 200은 다른 서버예요.
            (200, r#"{"ok":true}"#, "HUB_RESPONSE_INVALID"),
        ] {
            let (url, _requests) = fake_hub(vec![(status, false, body.into())]);
            assert_eq!(join_with(&paths, &invite(&url, "ABCDEFGHJK"), Some("n")).unwrap_err().code, code, "{status}");
        }
        // healthz는 지났는데 pair에서 Access가 막는 경우.
        let (url, _requests) = fake_hub(vec![(200, true, r#"{"ok":true}"#.into()), (403, false, "<html>".into())]);
        assert_eq!(join_with(&paths, &invite(&url, "ABCDEFGHJK"), Some("n")).unwrap_err().code, "HUB_ACCESS_DENIED");
        // 표시 없는 200 pair 응답은 기기 키로 받지 않아요.
        let (url, _requests) = fake_hub(vec![(200, true, r#"{"ok":true}"#.into()), (200, false, format!(r#"{{"deviceId":"0a1b2c3d","token":"{}"}}"#, "ab".repeat(32)))]);
        assert_eq!(join_with(&paths, &invite(&url, "ABCDEFGHJK"), Some("n")).unwrap_err().code, "HUB_PAIR_FAILED");
        assert!(!client_path(&paths).exists());
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn join_rejects_bad_pair_response_and_unreachable_hub() {
        let paths = temp_paths();
        let (url, _requests) = fake_hub(vec![(200, true, r#"{"ok":true}"#.into()), (200, true, r#"{"deviceId":"zz","token":"t"}"#.into())]);
        assert_eq!(join_with(&paths, &invite(&url, "ABCDEFGHJK"), Some("n")).unwrap_err().code, "HUB_RESPONSE_INVALID");
        assert!(!client_path(&paths).exists());
        // 아무도 듣지 않는 포트.
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        assert_eq!(join_with(&paths, &invite(&format!("http://{closed}"), "ABCDEFGHJK"), Some("n")).unwrap_err().code, "HUB_UNREACHABLE");
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn status_reports_accounts_revocation_and_access_denial_without_secrets() {
        let paths = temp_paths();
        let key = "cd".repeat(32);
        let (url, requests) = fake_hub(vec![
            (200, true, r#"{"ok":true}"#.into()),
            (200, true, r#"{"accounts":[{"provider":"anthropic"},{"provider":"openai-codex"}],"apiAccounts":[{"id":"k1","provider":"anthropic","accountKey":"0123456789ab"}]}"#.into()),
            (200, true, r#"{"ok":true}"#.into()),
            (401, true, r#"{"error":{"code":"HUB_DEVICE_UNAUTHORIZED","message":"x"}}"#.into()),
            // Cloudflare Access가 만든 401은 폐기가 아니에요.
            (200, true, r#"{"ok":true}"#.into()),
            (401, false, "{}".into()),
        ]);
        write_client(&paths, &client(&url, &key)).unwrap();
        let report = build_status(&paths).unwrap();
        assert!(report.reachable && !report.revoked);
        assert_eq!(report.accounts.as_ref().unwrap().len(), 2);
        assert_eq!(report.api_accounts.as_ref().unwrap().get("anthropic"), Some(&1));
        let _health = requests.recv().unwrap();
        let accounts = requests.recv().unwrap();
        assert!(accounts.starts_with("GET /hub/v1/accounts ") && accounts.contains(&format!("Bearer {key}")) && carries_access_token(&accounts), "{accounts}");
        let json_text = serde_json::to_string(&report).unwrap();
        for secret in [key.as_str(), ACCESS_SECRET, ACCESS_ID] {
            assert!(!json_text.contains(secret) && !format_status(&report).contains(secret));
        }
        let revoked = build_status(&paths).unwrap();
        assert!(revoked.reachable && revoked.revoked && revoked.accounts.is_none());
        let denied = build_status(&paths).unwrap();
        assert!(denied.reachable && !denied.revoked && denied.accounts.is_none());
        assert!(denied.error.as_deref().is_some_and(|message| message.contains("Cloudflare Access")), "{:?}", denied.error);
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn status_without_file_is_not_joined_and_corrupt_file_is_reported() {
        let paths = temp_paths();
        assert!(!build_status(&paths).unwrap().joined);
        fs::write(client_path(&paths), "{not json").unwrap();
        assert_eq!(build_status(&paths).unwrap_err().code, "HUB_CLIENT_UNREADABLE");
        // 깨진 파일도 leave로 지울 수 있다.
        leave(&paths).unwrap();
        assert!(!client_path(&paths).exists());
        let _ = fs::remove_dir_all(&paths.home);
    }

    const PUBLIC_URL: &str = "https://ojak-hub.lapal.ai";
    const CLAIM_ID: &str = "0123456789abcdef0123456789abcdef";
    const CLAIM_SECRET: &str = "AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde";
    const DEVICE_KEY: &str = "ef01ef01ef01ef01ef01ef01ef01ef01ef01ef01ef01ef01ef01ef01ef01ef01";

    fn created() -> (u16, bool, String) {
        (201, true, json!({"claimId": CLAIM_ID, "secret": CLAIM_SECRET, "code": "123456", "expiresAt": now_ms() + 600_000}).to_string())
    }

    fn approved(url: &str) -> (u16, bool, String) {
        (
            200,
            true,
            json!({"state": "approved", "deviceId": "0a1b2c3d", "token": DEVICE_KEY, "url": url, "accessClientId": "0a1b.access", "accessClientSecret": "cfast_Secret9"}).to_string(),
        )
    }

    fn pending() -> (u16, bool, String) {
        (200, true, json!({"state": "pending", "expiresAt": now_ms() + 500_000}).to_string())
    }

    fn run(paths: &Paths, url: &str, stop: &AtomicBool) -> (Result<(), ApiError>, Vec<String>) {
        let mut events = Vec::new();
        let result = request_with(paths, url, Some("새 맥북"), Duration::from_millis(10), stop, &mut |event| {
            events.push(match event {
                RequestEvent::Code { code, .. } => format!("code:{code}"),
                RequestEvent::Joined { device_id, url } => format!("joined:{device_id}:{url}"),
            });
        });
        (result, events)
    }

    #[test]
    fn request_without_scheme_gets_https_and_bad_addresses_are_refused() {
        assert_eq!(parse_hub_url("ojak-hub.lapal.ai").unwrap(), "https://ojak-hub.lapal.ai");
        assert_eq!(parse_hub_url(" https://Ojak-Hub.lapal.ai/ ").unwrap(), "https://ojak-hub.lapal.ai");
        assert_eq!(parse_hub_url("http://127.0.0.1:4031").unwrap(), "http://127.0.0.1:4031");
        for bad in ["", "192.168.0.110", "http://hub.example.com", "hub.example.com/path", "hub", "https://user@hub.example.com"] {
            assert_eq!(parse_hub_url(bad).unwrap_err().code, "HUB_URL_INVALID", "{bad}");
        }
    }

    #[test]
    fn approved_request_writes_the_client_file_without_sending_access_headers() {
        let paths = temp_paths();
        let stop = AtomicBool::new(false);
        let (url, requests) = fake_hub(vec![created(), pending(), (502, false, "error code: 502".into()), approved(PUBLIC_URL)]);
        let (result, events) = run(&paths, &url, &stop);
        result.unwrap();
        assert_eq!(events, vec!["code:123456".to_string(), format!("joined:0a1b2c3d:{PUBLIC_URL}")]);
        let create = requests.recv().unwrap();
        assert!(create.starts_with("POST /hub/v1/claims ") && create.contains("새 맥북"), "{create}");
        let poll = requests.recv().unwrap();
        assert!(poll.starts_with(&format!("GET /hub/v1/claims/{CLAIM_ID} ")) && poll.contains(&format!("Bearer {CLAIM_SECRET}")), "{poll}");
        let all = [create, poll, requests.recv().unwrap(), requests.recv().unwrap()];
        for request in &all {
            let lower = request.to_ascii_lowercase();
            assert!(!lower.contains("cf-access-client-id") && !lower.contains("cf-access-client-secret"), "{request}");
        }
        let record = read_client(&paths).unwrap().unwrap();
        assert_eq!((record.device_id.as_str(), record.token.as_str(), record.url.as_str()), ("0a1b2c3d", DEVICE_KEY, PUBLIC_URL));
        assert_eq!((record.access_client_id.as_str(), record.access_client_secret.as_str()), ("0a1b.access", "cfast_Secret9"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(client_path(&paths)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // 이미 붙어 있으면 허브에 묻기 전에 거절한다.
        assert_eq!(run(&paths, &url, &stop).0.unwrap_err().code, "HUB_ALREADY_JOINED");
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn expired_or_rejected_request_ends_with_claim_expired_and_no_file() {
        let paths = temp_paths();
        let stop = AtomicBool::new(false);
        let (url, _requests) = fake_hub(vec![created(), pending(), (404, true, r#"{"error":{"code":"HUB_CLAIM_NOT_FOUND","message":"x"}}"#.into())]);
        let (result, events) = run(&paths, &url, &stop);
        assert_eq!(result.unwrap_err().code, "HUB_CLAIM_EXPIRED");
        assert_eq!(events, vec!["code:123456".to_string()]);
        assert!(!client_path(&paths).exists());
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn unmarked_responses_are_not_trusted() {
        let paths = temp_paths();
        let stop = AtomicBool::new(false);
        // 표시 없는 201은 허브의 답이 아니에요.
        let (url, _requests) = fake_hub(vec![(201, false, created().2)]);
        assert_eq!(run(&paths, &url, &stop).0.unwrap_err().code, "HUB_RESPONSE_INVALID");
        // 표시 없는 200 승인 응답으로는 기기 키를 받지 않아요.
        let (url, _requests) = fake_hub(vec![created(), (200, false, approved("http://127.0.0.1:9").2)]);
        assert_eq!(run(&paths, &url, &stop).0.unwrap_err().code, "HUB_RESPONSE_INVALID");
        assert!(!client_path(&paths).exists());
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn creation_failures_are_mapped() {
        let paths = temp_paths();
        let stop = AtomicBool::new(false);
        let (url, _requests) = fake_hub(vec![(429, true, r#"{"error":{"code":"HUB_CLAIM_LIMITED","message":"x"}}"#.into())]);
        assert_eq!(run(&paths, &url, &stop).0.unwrap_err().code, "HUB_CLAIM_LIMITED");
        let (url, _requests) = fake_hub(vec![(502, false, "error code: 502".into())]);
        assert_eq!(run(&paths, &url, &stop).0.unwrap_err().code, "HUB_UNREACHABLE");
        let (url, _requests) = fake_hub(vec![(201, true, r#"{"claimId":"zz","secret":"s","code":"12","expiresAt":1}"#.into())]);
        assert_eq!(run(&paths, &url, &stop).0.unwrap_err().code, "HUB_RESPONSE_INVALID");
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        assert_eq!(run(&paths, &format!("http://{closed}"), &stop).0.unwrap_err().code, "HUB_UNREACHABLE");
        assert!(!client_path(&paths).exists());
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn stopping_cancels_the_claim_on_the_hub() {
        let paths = temp_paths();
        let stop = AtomicBool::new(true);
        let (url, requests) = fake_hub(vec![created(), (204, true, String::new())]);
        let (result, _) = run(&paths, &url, &stop);
        assert_eq!(result.unwrap_err().code, "HUB_REQUEST_CANCELLED");
        let _create = requests.recv().unwrap();
        let cancel = requests.recv().unwrap();
        assert!(cancel.starts_with(&format!("DELETE /hub/v1/claims/{CLAIM_ID} ")) && cancel.contains(&format!("Bearer {CLAIM_SECRET}")), "{cancel}");
        assert!(!client_path(&paths).exists());
        let _ = fs::remove_dir_all(&paths.home);
    }

    #[test]
    fn wait_uses_the_hub_expiry_only_when_it_is_plausible() {
        assert_eq!(claim_wait(1_000_000, 400_000), Duration::from_millis(600_000));
        assert_eq!(claim_wait(1_000, 5_000), DEFAULT_CLAIM_WAIT);
        assert_eq!(claim_wait(u64::MAX, 0), DEFAULT_CLAIM_WAIT);
    }
}
