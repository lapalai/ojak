//! 기기 쪽 허브 연결: `hub-client.json` 읽기, 허브 계정 목록 조회, gateway의 인증 요청 중계.
//!
//! 허브는 Cloudflare Tunnel과 Access 뒤에 있어 모든 요청에 서비스 토큰 헤더가 필요하다. omp gateway는 broker 요청에
//! 헤더를 더할 수 없으므로, 허브 계정의 gateway는 이 서비스의 내부 listener(`/hub/<계정>/…`)를 broker로 쓴다.
//! 여기서 서비스 토큰과 기기 키를 붙여 허브로 한 번만 넘기고 응답을 그대로 돌려준다. access token은 응답 본문으로
//! 지나갈 뿐 저장하지 않는다. 환경 변수의 프록시는 쓰지 않고 리다이렉트는 따라가지 않는다.

use super::{finish, respond, Request};
use aam_protocol::{
    hub::{access_value, normalize_url, ACCESS_ID_HEADER, ACCESS_SECRET_HEADER, MARKER_HEADER},
    Paths,
};
use reqwest::{
    blocking::{Client, RequestBuilder, Response},
    Method,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    net::TcpStream,
    sync::LazyLock,
    time::{Duration, Instant},
};

/// 허브 응답으로 받는 최대 본문. 계정 목록과 계정 하나의 snapshot은 이보다 훨씬 작다.
const BODY_LIMIT: u64 = 1 << 20;
/// 허브로 넘기는 gateway 요청 헤더. 나머지는 버린다.
const FORWARDED: [&str; 4] = ["accept", "content-type", "if-none-match", "omp-auth-broker-capabilities"];

/// 기기 허브 연결 하나(`AAM_HOME/hub-client.json`). 기기 키와 서비스 토큰은 로그·상태·오류에 넣지 않는다.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct HubClient {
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
pub(super) fn is_hub_host(paths: &Paths) -> bool {
    paths.home.join("hub.json").is_file()
}

/// `AAM_HOME/hub-client.json`. 없거나 형식이 틀리면 허브를 쓰지 않는다.
/// 기기 키와 서비스 토큰은 요청 헤더에 그대로 들어가므로 줄바꿈 같은 제어 문자를 받지 않는다.
pub(super) fn read_hub_client(paths: &Paths) -> Option<HubClient> {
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
    Some(
        CLIENT
            .as_ref()?
            .request(method, format!("{}{path}", hub.url))
            .bearer_auth(&hub.token)
            .header(ACCESS_ID_HEADER, &hub.access_id)
            .header(ACCESS_SECRET_HEADER, &hub.access_secret),
    )
}

fn read_limited(response: Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    response.take(BODY_LIMIT + 1).read_to_end(&mut body).ok()?;
    (body.len() as u64 <= BODY_LIMIT).then_some(body)
}

/// 허브가 지금 내줄 수 있는 계정 목록.
pub(super) fn hub_accounts(hub: &HubClient) -> Result<Vec<HubAccount>, HubFailure> {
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
    parse_hub_accounts(&serde_json::from_slice(&body).map_err(|_| HubFailure::Unreachable)?).ok_or(HubFailure::Unreachable)
}

/// 형식이 맞지 않는 응답은 빈 목록이 아니라 실패다(빈 목록으로 보면 떠 있는 gateway를 모두 내린다).
fn parse_hub_accounts(body: &Value) -> Option<Vec<HubAccount>> {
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
        Some(HubAccount { id, provider: text("provider")?, identity: text("identityKey")?, auth: auth.to_owned() })
    }).collect()
}

/// broker 경로(`v1/snapshot?wait=…`)로 허브 URL을 만들어도 되는 글자뿐인지.
fn safe_route(route: &str) -> bool {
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
