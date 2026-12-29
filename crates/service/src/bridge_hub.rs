//! 기기 쪽 허브 연결: `hub-client.json` 읽기, 허브 계정 목록 조회, gateway의 인증 요청 중계.
//!
//! 허브는 Cloudflare Tunnel과 Access 뒤에 있어 모든 요청에 서비스 토큰 헤더가 필요하다. omp gateway는 broker 요청에
//! 헤더를 더할 수 없으므로, 허브 계정의 gateway는 이 서비스의 내부 listener(`/hub/<계정>/…`)를 broker로 쓴다.
//! 여기서 서비스 토큰과 기기 키를 붙여 허브로 한 번만 넘기고 응답을 그대로 돌려준다. access token은 응답 본문으로
//! 지나갈 뿐 저장하지 않는다. 환경 변수의 프록시는 쓰지 않고 리다이렉트는 따라가지 않는다.

use super::{finish, respond, ForwardFailure, Request};
use aam_protocol::{
    hub::{access_value, normalize_url, ACCESS_ID_HEADER, ACCESS_SECRET_HEADER, MARKER_HEADER},
    ApiError, CreditsState, Paths,
};
use reqwest::{
    blocking::{Client, RequestBuilder, Response},
    Method,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::LazyLock,
    time::{Duration, Instant},
};

/// 허브 응답으로 받는 최대 본문. 계정 목록과 계정 하나의 snapshot은 이보다 훨씬 작다.
const BODY_LIMIT: u64 = 1 << 20;
/// 허브로 넘기는 gateway 요청 헤더. 나머지는 버린다.
const FORWARDED: [&str; 4] = ["accept", "content-type", "if-none-match", "omp-auth-broker-capabilities"];

/// 기기 허브 연결 하나(`AAM_HOME/hub-client.json`). 기기 키와 서비스 토큰은 로그·상태·오류에 넣지 않는다.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct HubClient {
    pub url: String,
    pub device_id: String,
    pub token: String,
    pub access_id: String,
    pub access_secret: String,
    /// 등록한 시각(ms). 화면 표시용이다. 없으면 `None`.
    pub joined_at: Option<i64>,
}

/// 허브가 알려 준 계정 하나. 이메일이 든 identity는 화면 표시와 gateway 계정 풀에만 쓰고 로그에는 `account_key`만 남긴다.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct HubAccount {
    pub id: String,
    pub provider: String,
    pub identity: String,
    /// 허브가 알려 준 로그인 상태: `ok` · `unknown` · `failing`. 예전 허브라 값이 없거나 모르는 값이면 `unknown`.
    /// gateway를 다시 띄울지 정하는 연결 정보(`HubBinding`)에는 넣지 않는다.
    pub auth: String,
    /// 허브 기기가 조회한 Codex 크레딧 관측. 예전 허브이거나 형식이 틀리면 `None`(크레딧으로 넘어가지 않는다).
    pub credits: Option<CreditsState>,
    /// 허브가 자동으로 쓸 초기화권 중 가장 이른 만료 시각. 허브가 자동 사용을 껐거나 예전 허브면 `None`.
    pub coupon_expires_at: Option<i64>,
}

/// 허브가 알려 준 API 키 계정 하나. 키·지문·이메일은 오지 않는다. `account_key`는 허브가 계산한 비식별 별칭이다.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct HubApiAccount {
    pub id: String,
    /// `anthropic` · `openai`(gateway 공급자 ID).
    pub provider: String,
    pub account_key: String,
}

pub(super) enum HubFailure {
    /// 허브가 이 기기 키를 거절했다(폐기 또는 다른 허브). 허브가 직접 만든 401만 여기에 든다.
    Unauthorized,
    /// Cloudflare Access가 막았다(서비스 토큰 만료·삭제·정책 누락). 기기 폐기와 달리 받아 둔 연결은 유지한다.
    AccessDenied,
    /// 닿지 못했거나 응답을 읽지 못했다. 일시 장애로 본다.
    Unreachable,
}

/// 이 기기가 허브인지: `aam-hub setup`이 쓴 `AAM_HOME/hub.json`이 있다. 내용은 `aam-hub`만 읽는다.
pub(crate) fn is_hub_host(paths: &Paths) -> bool {
    paths.home.join("hub.json").is_file()
}

/// `AAM_HOME/hub-client.json`. 없거나 형식이 틀리면 허브를 쓰지 않는다.
/// 기기 키와 서비스 토큰은 요청 헤더에 그대로 들어가므로 줄바꿈 같은 제어 문자를 받지 않는다.
pub(crate) fn read_hub_client(paths: &Paths) -> Option<HubClient> {
    let value: Value = serde_json::from_slice(&fs::read(paths.home.join("hub-client.json")).ok()?).ok()?;
    let text = |name: &str| value.get(name).and_then(Value::as_str).filter(|text| !text.is_empty()).map(str::to_owned);
    let client = HubClient { url: text("url")?, device_id: text("deviceId")?, token: text("token")?, access_id: text("accessClientId")?, access_secret: text("accessClientSecret")?, joined_at: value.get("joinedAt").and_then(Value::as_i64) };
    (value.get("version").and_then(Value::as_u64) == Some(1)
        && normalize_url(&client.url).as_deref() == Some(client.url.as_str())
        && client.token.bytes().all(|byte| byte.is_ascii_graphic())
        && client.device_id.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && access_value(&client.access_id)
        && access_value(&client.access_secret))
    .then_some(client)
}

fn hub_request(hub: &HubClient, method: Method, path: &str) -> Option<RequestBuilder> {
    static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
        Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .build()
            .ok()
    });
    Some(authorize(CLIENT.as_ref()?, hub, method, path))
}

fn authorize(client: &Client, hub: &HubClient, method: Method, path: &str) -> RequestBuilder {
    client
        .request(method, format!("{}{path}", hub.url))
        .bearer_auth(&hub.token)
        .header(ACCESS_ID_HEADER, &hub.access_id)
        .header(ACCESS_SECRET_HEADER, &hub.access_secret)
}

fn read_limited(response: Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    response.take(BODY_LIMIT + 1).read_to_end(&mut body).ok()?;
    (body.len() as u64 <= BODY_LIMIT).then_some(body)
}

/// 허브 기기의 Codex·API 추가 과금 정책. 허브 계정(구독 계정의 크레딧, 허브 API 키)을 쓸지는 그 계정을 가진 허브가 정하고,
/// 받는 기기는 자기 정책 대신 이 값을 따른다. 예전 허브라 값이 없거나 형식이 틀리면 `None`이고 받는 기기의 정책을 쓴다.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(super) struct HubBilling {
    /// `useCreditsAfterLimit`: 한도를 다 쓴 허브 Codex 계정의 크레딧으로 넘어가도 되는지.
    pub credits: bool,
    /// `codexCreditsParallel` && `useCreditsAfterLimit`: 한도가 남은 구독과 함께 크레딧 계정에 새 대화를 나눠 줘도 되는지.
    pub credits_parallel: bool,
    /// `useApiCreditAfterLimit`: 허브 Anthropic API 키로 넘어가도 되는지.
    pub api: bool,
    /// `useOpenaiApiAfterLimit`: 허브 OpenAI API 키로 넘어가도 되는지.
    pub openai_api: bool,
    /// `codexApiParallel` && `useOpenaiApiAfterLimit`: 한도가 남은 구독과 함께 허브 OpenAI API 키에 새 대화를 나눠 줘도 되는지.
    pub openai_api_parallel: bool,
}

/// 허브 응답의 `billing`. 키가 없을 때만 예전 허브로 보고 `None`(받는 기기 정책)이다.
/// 키는 있는데 형식이 틀렸거나 값이 빠졌으면 현행 허브의 읽기·전달 실패로 보고 모두 꺼짐(fail closed)이다.
pub(super) fn parse_hub_billing(body: &Value) -> Option<HubBilling> {
    let billing = body.get("billing")?;
    let flag = |name: &str| billing.get(name).and_then(Value::as_bool);
    let parsed = (|| {
        let credits = flag("useCreditsAfterLimit")?;
        let api = flag("useApiCreditAfterLimit")?;
        let openai_api = flag("useOpenaiApiAfterLimit")?;
        Some(HubBilling {
            credits,
            credits_parallel: flag("codexCreditsParallel")? && credits,
            api,
            openai_api,
            openai_api_parallel: flag("codexApiParallel")? && openai_api,
        })
    })();
    Some(parsed.unwrap_or_default())
}

/// 허브가 지금 내줄 수 있는 구독 계정과 API 키 계정 목록, 허브의 추가 과금 정책. 구독 목록 해석은 나머지 모양과 무관하다.
pub(super) fn hub_accounts(hub: &HubClient) -> Result<(Vec<HubAccount>, Vec<HubApiAccount>, Option<HubBilling>), HubFailure> {
    let response = hub_request(hub, Method::GET, "/hub/v1/accounts")
        .ok_or(HubFailure::Unreachable)?
        .timeout(Duration::from_secs(10))
        .send()
        .map_err(|_| HubFailure::Unreachable)?;
    // 허브가 만든 응답에만 표시 헤더가 있다. Cloudflare가 만든 401·403·로그인 리다이렉트를 기기 폐기로 읽지 않는다.
    let from_hub = response.headers().contains_key(MARKER_HEADER);
    match (response.status().as_u16(), from_hub) {
        (200, true) => {}
        (401, true) => return Err(HubFailure::Unauthorized),
        (403, true) | (300..=399 | 401 | 403, false) => return Err(HubFailure::AccessDenied),
        _ => return Err(HubFailure::Unreachable),
    }
    let body = read_limited(response).ok_or(HubFailure::Unreachable)?;
    let value: Value = serde_json::from_slice(&body).map_err(|_| HubFailure::Unreachable)?;
    let accounts = parse_hub_accounts(&value).ok_or(HubFailure::Unreachable)?;
    Ok((accounts, parse_hub_api_accounts(&value), parse_hub_billing(&value)))
}

/// 허브에 요청 하나를 보내고 허브가 직접 만든 200 응답의 JSON을 돌려준다(`hub_accounts`와 같은 해석 규칙).
/// 허브의 오류는 코드를 그대로 쓰고, 닿지 못하면 `HUB_UNREACHABLE`, Access 거절은 `HUB_ACCESS_DENIED`다.
fn hub_call(hub: &HubClient, method: Method, path: &str, body: Option<&Value>) -> Result<Value, ApiError> {
    hub_call_within(hub, method, path, body, Duration::from_secs(10))
}

/// 기기 사용량 묶음 하나를 허브에 올린다(`POST /hub/v1/usage`). 본문이 수백 KB라 다른 호출보다 오래 기다린다.
/// 허브가 직접 만든 200 응답만 성공이다. 형식 거절(`HUB_BAD_REQUEST`)도 실패로 돌려주므로 호출자는 묶음을 지우지 않는다.
pub(crate) fn hub_post_usage(hub: &HubClient, body: &Value) -> Result<(), ApiError> {
    hub_call_within(hub, Method::POST, "/hub/v1/usage", Some(body), Duration::from_secs(60)).map(|_| ())
}

/// 이 기기에서 진행 중인 계정별 대화 수를 알리고, 나머지 기기의 합계를 받는다(`POST /hub/v1/load`). 계정 별칭과 숫자만 오간다.
pub(super) fn hub_exchange_load(hub: &HubClient, active: &Load) -> Option<Load> {
    parse_load(hub_call(hub, Method::POST, "/hub/v1/load", Some(&json!({"active": active}))).ok()?.get("active")?)
}

/// 계정 별칭(`account_key`)별 진행 중 대화 수.
pub(super) type Load = std::collections::BTreeMap<String, u32>;

/// 형식이 틀리면 전체를 버린다.
pub(super) fn parse_load(value: &Value) -> Option<Load> {
    let rows = value.as_object().filter(|rows| rows.len() <= 256)?;
    rows.iter()
        .map(|(key, count)| {
            let known = key.len() == 12 && key.bytes().all(|byte| byte.is_ascii_hexdigit());
            Some((key.clone(), count.as_u64().filter(|count| known && *count <= 10_000)? as u32))
        })
        .collect()
}

fn hub_call_within(hub: &HubClient, method: Method, path: &str, body: Option<&Value>, timeout: Duration) -> Result<Value, ApiError> {
    let unreachable = || ApiError::new("HUB_UNREACHABLE", "허브에 닿지 못했어요. 이 기기의 인터넷 연결과 허브 기기의 aam-hub serve, cloudflared가 켜져 있는지 확인해 주세요.");
    let mut request = hub_request(hub, method, path).ok_or_else(unreachable)?.timeout(timeout);
    if let Some(body) = body {
        request = request.header("Content-Type", "application/json").body(body.to_string());
    }
    let response = request.send().map_err(|_| unreachable())?;
    // 허브가 만든 응답에만 표시 헤더가 있다. Cloudflare가 만든 401·403·로그인 리다이렉트는 허브의 답이 아니다.
    let from_hub = response.headers().contains_key(MARKER_HEADER);
    let status = response.status().as_u16();
    let body = read_limited(response);
    let error_code = || -> Option<String> {
        let value: Value = serde_json::from_slice(body.as_ref()?).ok()?;
        value.pointer("/error/code")?.as_str().map(str::to_owned)
    };
    let denied = || ApiError::new("HUB_ACCESS_DENIED", "Cloudflare Access가 이 기기의 서비스 토큰을 받아 주지 않았어요. 토큰이 만료됐거나 지워졌는지 확인해 주세요.");
    match (status, from_hub) {
        (200, true) => {}
        (403, true) if error_code().as_deref() == Some("HUB_ACCESS_REQUIRED") => return Err(denied()),
        (300..=399 | 401 | 403, false) => return Err(denied()),
        (401, true) => {
            return Err(ApiError::new("HUB_DEVICE_UNAUTHORIZED", "허브가 이 기기를 받아 주지 않아요. 허브에서 폐기됐다면 aam hub leave 뒤 다시 연결해 주세요."))
        }
        (404, true) if error_code().as_deref() == Some("HUB_CLAIM_NOT_FOUND") => {
            return Err(ApiError::new("HUB_CLAIM_NOT_FOUND", "이 코드의 승인 요청을 찾지 못했어요. 새 기기 화면의 코드가 맞는지, 10분이 지나지 않았는지 확인해 주세요."))
        }
        (429, true) if error_code().as_deref() == Some("HUB_CLAIM_LOCKED") => {
            return Err(ApiError::new("HUB_CLAIM_LOCKED", "틀린 코드를 너무 많이 넣어 잠시 막혔어요. 10분쯤 뒤에 다시 시도해 주세요."))
        }
        (400, true) if error_code().as_deref() == Some("HUB_BAD_REQUEST") => {
            return Err(ApiError::new("HUB_BAD_REQUEST", "허브가 요청 형식을 받아 주지 않았어요. 허브와 이 기기의 Ojak 버전을 확인해 주세요."))
        }
        _ => return Err(unreachable()),
    }
    body.and_then(|bytes| serde_json::from_slice(&bytes).ok()).ok_or_else(unreachable)
}

fn display_text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty() && text.chars().count() <= 200 && !text.chars().any(char::is_control)).map(str::to_owned)
}

/// `hub.approvals`: 허브에서 승인을 기다리는 새 기기. 코드는 허브도 알려 주지 않는다.
pub(super) fn hub_approvals(paths: &Paths) -> Result<Value, ApiError> {
    let hub = read_hub_client(paths).ok_or_else(not_joined)?;
    let body = hub_call(&hub, Method::GET, "/hub/v1/approvals", None)?;
    let invalid = || ApiError::new("HUB_RESPONSE_INVALID", "허브 응답 형식이 맞지 않아요. 허브와 이 기기의 Ojak 버전을 확인해 주세요.");
    let claims = body
        .get("claims")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?
        .iter()
        .map(|row| {
            Some(json!({"name": display_text(row.get("name")?)?, "createdAt": row.get("createdAt")?.as_u64()?, "expiresAt": row.get("expiresAt")?.as_u64()?}))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    Ok(json!({"claims": claims}))
}

/// `hub.approve {code}`: 새 기기 화면의 6자리 코드를 허브에 넘겨 승인한다. 승인된 기기 이름을 돌려준다.
pub(super) fn hub_approve(paths: &Paths, code: &str) -> Result<Value, ApiError> {
    let hub = read_hub_client(paths).ok_or_else(not_joined)?;
    // 6자리 숫자가 아니면 어떤 요청과도 맞을 수 없다. 허브의 잠금 횟수를 쓰지 않고 같은 오류로 답한다.
    if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::new("HUB_CLAIM_NOT_FOUND", "이 코드의 승인 요청을 찾지 못했어요. 새 기기 화면의 6자리 코드를 확인해 주세요."));
    }
    let body = hub_call(&hub, Method::POST, "/hub/v1/approvals", Some(&json!({"code": code})))?;
    let name = body
        .get("name")
        .and_then(display_text)
        .ok_or_else(|| ApiError::new("HUB_RESPONSE_INVALID", "허브 응답 형식이 맞지 않아요. 허브와 이 기기의 Ojak 버전을 확인해 주세요."))?;
    Ok(json!({"name": name}))
}

fn not_joined() -> ApiError {
    ApiError::new("HUB_NOT_JOINED", "이 기기는 아직 허브에 연결돼 있지 않아요. 먼저 허브에 연결해 주세요.")
}

/// 형식이 맞지 않는 응답은 빈 목록이 아니라 실패다(빈 목록으로 보면 떠 있는 gateway를 모두 내린다).
pub(super) fn parse_hub_accounts(body: &Value) -> Option<Vec<HubAccount>> {
    body.get("accounts")?.as_array()?.iter().map(|row| {
        let text = |name: &str| row.get(name).and_then(Value::as_str).filter(|text| !text.is_empty() && text.len() <= 512 && !text.chars().any(char::is_control)).map(str::to_owned);
        let id = text("id")?;
        // 계정 ID는 허브 URL 경로에 들어간다.
        id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_').then_some(())?;
        // 허브가 알려 주는 로그인 상태. 없거나 모르는 값이어도 목록 전체를 실패로 만들지 않는다.
        let auth = match row.get("auth").and_then(Value::as_str) {
            Some(state @ ("ok" | "unknown" | "failing")) => state,
            _ => "unknown",
        };
        let credits = row.get("credits").and_then(|value| serde_json::from_value(value.clone()).ok());
        let coupon_expires_at = row.get("couponExpiresAt").and_then(Value::as_i64);
        Some(HubAccount { id, provider: text("provider")?, identity: text("identityKey")?, auth: auth.to_owned(), credits, coupon_expires_at })
    }).collect()
}

/// 허브의 `apiAccounts`. 없거나(예전 허브) 형식이 틀리면 빈 목록이다. 구독 계정 해석과 섞이지 않는다.
/// 한 행이라도 틀리면 목록 전체를 버린다(일부만 믿고 요청을 보내지 않는다).
fn parse_hub_api_accounts(body: &Value) -> Vec<HubApiAccount> {
    let Some(rows) = body.get("apiAccounts").and_then(Value::as_array) else { return Vec::new() };
    let safe = |text: &str| !text.is_empty() && text.len() <= 128 && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    rows.iter()
        .map(|row| {
            let text = |name: &str| row.get(name).and_then(Value::as_str).filter(|text| safe(text)).map(str::to_owned);
            let provider = text("provider").filter(|provider| matches!(provider.as_str(), "anthropic" | "openai"))?;
            Some(HubApiAccount { id: text("id")?, provider, account_key: text("accountKey")? })
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// broker 경로(`v1/snapshot?wait=…`)로 허브 URL을 만들어도 되는 글자뿐인지.
pub(super) fn safe_route(route: &str) -> bool {
    let (path, query) = route.split_once('?').unwrap_or((route, ""));
    path.split('/').all(|segment| !segment.is_empty() && segment != "." && segment != ".." && segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)))
        && query.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'#')
}

/// gateway의 broker 요청 하나를 허브의 `/hub/v1/native/<account>/<route>`로 넘기고 응답을 돌려준다.
/// 한 번만 보낸다. 허브가 만든 응답이 아니면(Cloudflare 오류·Access 거절·연결 실패) 일시 장애인 503으로 답해,
/// gateway가 Cloudflare의 401·403을 "로그인이 거절됐다"로 읽지 않게 한다.
pub(super) fn relay(client: &mut TcpStream, hub: &HubClient, account: &str, request: Request, route: &str, deadline: Instant) {
    let unavailable = |client: &mut TcpStream| respond(client, 503, &json!({"error":"기기 허브에 닿지 못했어요. 잠시 뒤에 다시 시도해요."}));
    let method = match request.method.as_str() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "DELETE" => Method::DELETE,
        _ => return respond(client, 404, &json!({"error":"This hub credential source does not support that broker operation."})),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if !safe_route(route) || left.is_zero() {
        return respond(client, 400, &json!({"error":"Invalid hub broker request."}));
    }
    let Some(mut outgoing) = hub_request(hub, method, &format!("/hub/v1/native/{account}/{route}")) else { return unavailable(client) };
    outgoing = outgoing.timeout(left);
    for name in FORWARDED {
        if let Some(value) = request.header(name) {
            outgoing = outgoing.header(name, value);
        }
    }
    if !request.body.is_empty() {
        outgoing = outgoing.body(request.body);
    }
    let Ok(response) = outgoing.send() else { return unavailable(client) };
    if !response.headers().contains_key(MARKER_HEADER) {
        return unavailable(client);
    }
    let status = response.status();
    let header = |name: &str| {
        response.headers().get(name).and_then(|value| value.to_str().ok()).filter(|value| !value.chars().any(char::is_control)).map(|value| format!("{name}: {value}\r\n")).unwrap_or_default()
    };
    let (content_type, etag) = (header("Content-Type"), header("ETag"));
    let Some(body) = read_limited(response) else { return unavailable(client) };
    let head = format!(
        "HTTP/1.1 {} {}\r\n{content_type}{etag}Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Status"),
        body.len()
    );
    let _ = client.write_all(head.as_bytes()).and_then(|_| client.write_all(&body));
    finish(client);
}

/// 허브 모델 요청은 허브가 응답 머리를 줄 때까지 길게 기다릴 수 있고, 스트림은 토큰 사이 간격만 본다(전체 시간 제한 없음).
/// reqwest blocking의 `timeout`은 머리를 기다리는 동안과 본문 `read` 한 번마다 따로 적용된다.
const API_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
const API_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 오류 응답에서 "허브가 공급자에 보내지 않았다" 표시를 찾으려고 미리 읽는 최대 바이트.
const API_REJECT_PEEK: usize = 16 * 1024;

fn api_client() -> Option<&'static Client> {
    static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
        Client::builder()
            .connect_timeout(API_CONNECT_TIMEOUT)
            .timeout(API_IDLE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .build()
            .ok()
    });
    CLIENT.as_ref()
}

/// 허브의 API 키로 모델 요청 하나를 보내고, 응답을 `TcpStream`으로 돌려준다(기존 `peek_response`·`copy_metered`가 그대로 쓴다).
/// 허브 응답 머리를 받으면 loopback 소켓 한 쌍을 만들어 다른 스레드가 상태줄·안전한 머리·chunked로 다시 싼 본문을 써 넣는다.
///
/// 재시도 규칙(유료 요청이 두 번 실행되지 않게): `NotSent`는 다른 후보로 넘어가도 되는 경우뿐이다 —
/// (1) 요청 바이트를 보내기 전 실패(요청 생성·허브 연결·TLS 실패), (2) 허브가 표시 헤더와 `"submitted": false`로 "공급자에 보내지 않았다"고 보장한 거절.
/// 그 밖의 모든 이상(표시 없는 응답 = Cloudflare 오류, 머리 전 단절, 읽기 실패)은 `Unknown`이다.
pub(super) fn relay_api(hub: &HubClient, account: &str, route: &str, request: &Request, body: &[u8]) -> Result<TcpStream, ForwardFailure> {
    if !safe_route(route) || route.contains('?') {
        return Err(ForwardFailure::NotSent);
    }
    let client = api_client().ok_or(ForwardFailure::NotSent)?;
    let mut outgoing = authorize(client, hub, Method::POST, &format!("/hub/v1/api/{account}/{route}"));
    for (name, value) in &request.headers {
        let lower = name.to_ascii_lowercase();
        if lower == "content-type" || lower == "accept" || lower == "user-agent" || lower.starts_with("x-omp-") {
            outgoing = outgoing.header(name.as_str(), value.as_str());
        }
    }
    let mut response = match outgoing.body(body.to_vec()).send() {
        Ok(response) => response,
        Err(error) if error.is_connect() || error.is_builder() => return Err(ForwardFailure::NotSent),
        Err(_) => return Err(ForwardFailure::Unknown),
    };
    // 허브가 만든 응답에만 표시 헤더가 있다. 없으면(Cloudflare 오류 등) 요청이 어디까지 갔는지 알 수 없다.
    if !response.headers().contains_key(MARKER_HEADER) {
        return Err(ForwardFailure::Unknown);
    }
    let mut prefix = Vec::new();
    if response.status().as_u16() >= 400 {
        if (&mut response).take(API_REJECT_PEEK as u64).read_to_end(&mut prefix).is_err() {
            return Err(ForwardFailure::Unknown);
        }
        // 허브·서비스가 만든 오류(`HUB_*` 코드)는 "보내지 않았다"는 보장이 없으면 요청이 어디까지 갔는지 모른다. 공급자가 낸 오류(키 거절·한도·과부하)는 그대로 넘긴다.
        let error = serde_json::from_slice::<Value>(&prefix).ok();
        let code = error.as_ref().and_then(|value| value.pointer("/error/code")).and_then(Value::as_str).unwrap_or_default();
        let submitted = error.as_ref().and_then(|value| value.pointer("/error/submitted")).and_then(Value::as_bool);
        if submitted == Some(false) {
            return Err(ForwardFailure::NotSent);
        }
        if code.starts_with("HUB_") || submitted == Some(true) {
            return Err(ForwardFailure::Unknown);
        }
    }
    // 요청은 이미 나갔다. 이후 실패는 모두 Unknown이다.
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|_| ForwardFailure::Unknown)?;
    let address = listener.local_addr().map_err(|_| ForwardFailure::Unknown)?;
    let upstream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).map_err(|_| ForwardFailure::Unknown)?;
    let local = upstream.local_addr().map_err(|_| ForwardFailure::Unknown)?;
    let _ = upstream.set_read_timeout(Some(API_IDLE_TIMEOUT));
    std::thread::Builder::new()
        .name("hub-api-pump".into())
        .spawn(move || pump(listener, local, response, &prefix))
        .map_err(|_| ForwardFailure::Unknown)?;
    Ok(upstream)
}

/// 허브 응답을 loopback 소켓에 HTTP/1.1 chunked로 써 넣는다. 우리가 연결한 소켓(`local`)만 받는다. 읽기가 실패하면 마침 chunk 없이 닫는다.
fn pump(listener: TcpListener, local: SocketAddr, mut response: reqwest::blocking::Response, prefix: &[u8]) {
    let mut sink = loop {
        match listener.accept() {
            Ok((stream, peer)) if peer == local => break stream,
            Ok(_) => continue,
            Err(_) => return,
        }
    };
    drop(listener);
    let status = response.status();
    let mut head = format!("HTTP/1.1 {} {}\r\n", status.as_u16(), status.canonical_reason().unwrap_or("Status"));
    for name in ["content-type", "retry-after", "retry-after-ms"] {
        if let Some(value) = response.headers().get(name).and_then(|value| value.to_str().ok()).filter(|value| !value.chars().any(char::is_control)) {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    if sink.write_all(head.as_bytes()).is_err() {
        return;
    }
    let write_chunk = |sink: &mut TcpStream, data: &[u8]| -> std::io::Result<()> {
        let mut framed = Vec::with_capacity(data.len() + 12);
        framed.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
        framed.extend_from_slice(data);
        framed.extend_from_slice(b"\r\n");
        sink.write_all(&framed)
    };
    if !prefix.is_empty() && write_chunk(&mut sink, prefix).is_err() {
        return;
    }
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match response.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if write_chunk(&mut sink, &buffer[..read]).is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
    let _ = sink.write_all(b"0\r\n\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_client_file_needs_a_valid_address_and_header_safe_secrets() {
        let home = std::env::temp_dir().join(format!("ojak-hub-client-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let paths = Paths { socket: home.join("service.sock"), database: home.join("state.db"), profiles: home.join("profiles"), home: home.clone() };
        assert!(read_hub_client(&paths).is_none());
        let write = |url: &str, token: &str, secret: &str| {
            fs::write(home.join("hub-client.json"), json!({"version":1,"url":url,"deviceId":"ab12cd34","token":token,"accessClientId":"0a1b.access","accessClientSecret":secret,"joinedAt":1}).to_string()).unwrap()
        };
        write("https://hub.example.com", "k3y", "cfast_Secret9");
        let client = read_hub_client(&paths).unwrap();
        assert_eq!((client.url.as_str(), client.device_id.as_str(), client.access_id.as_str()), ("https://hub.example.com", "ab12cd34", "0a1b.access"));
        // 평문 http는 이 기기 안 주소만. 경로·정규화되지 않은 주소, 헤더를 깨는 값은 허브를 쓰지 않는다.
        for url in ["http://hub.example.com", "http://100.64.0.7:4030", "https://hub.example.com/x", "https://HUB.example.com", "https://192.168.0.110", "hub.example.com"] {
            write(url, "k3y", "cfast_Secret9");
            assert!(read_hub_client(&paths).is_none(), "{url}");
        }
        write("https://hub.example.com", "bad\r\nX-Injected: 1", "cfast_Secret9");
        assert!(read_hub_client(&paths).is_none());
        write("https://hub.example.com", "k3y", "bad\r\nX-Injected: 1");
        assert!(read_hub_client(&paths).is_none());
        // 서비스 토큰이 없는 예전 형식.
        fs::write(home.join("hub-client.json"), json!({"version":1,"url":"https://hub.example.com","deviceId":"ab12cd34","token":"k3y","joinedAt":1}).to_string()).unwrap();
        assert!(read_hub_client(&paths).is_none());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn routes_are_checked_before_they_become_a_hub_url() {
        for ok in ["v1/snapshot", "v1/snapshot?wait=25000", "v1/credential/1/refresh", "v1/snapshot/stream"] {
            assert!(safe_route(ok), "{ok}");
        }
        for bad in ["", "v1//x", "v1/../../accounts", "v1/./x", "v1/x y", "v1/x?a=1#b", "v1/x?a=1 b", "v1/%2e%2e/x"] {
            assert!(!safe_route(bad), "{bad}");
        }
    }
}
