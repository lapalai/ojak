//! `aam-hub`: 이 기기(허브)의 구독 로그인을 내 다른 기기에 빌려주는 프로그램.
//!
//! 이 기기 안 주소(127.0.0.1)에만 열어요. 밖에서는 Cloudflare Tunnel과 Access(서비스 토큰)를 거쳐서만 들어와요.
//! 토큰과 키는 직접 읽지 않아요. 같은 기기의 `aam-service` 내부 listener 앞에서 기기 인증과 계정 거르기만 해요.

mod server;
mod state;
mod usage;

use aam_protocol::{
    call,
    hub::{access_value, normalize_url, Invite},
    now_ms, secure, ApiError, Paths,
};
#[cfg(unix)]
use aam_protocol::handoff::{into_fd, Generation, Link, Supervisor};
use clap::{Parser, Subcommand};
use serde_json::json;
use server::{Backend, Hub, Listing, HOST_APPROVER};
use state::{read_hub_config, write_hub_config, ClaimInfo, DeviceInfo, HubConfig, Store, CODE_TTL_MS};
use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const LISTING_CACHE: Duration = Duration::from_secs(2);
const DEFAULT_PORT: u16 = 4030;
const DEFAULT_CLAIM_PORT: u16 = 4031;

#[derive(Parser)]
#[command(
    name = "aam-hub",
    version,
    about = "내 다른 기기가 이 기기의 구독 로그인을 빌려 쓰게 해 주는 허브예요.",
    after_help = "허브는 이 기기 안 주소(127.0.0.1)에만 열려요. 다른 기기는 Cloudflare Tunnel과 Access 서비스 토큰을 거쳐 들어와요. refresh token과 API 키는 이 기기 밖으로 나가지 않아요."
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    #[command(about = "기기가 접속할 공개 주소와 Cloudflare Access 서비스 토큰을 저장해요. Client Secret은 실행한 뒤 붙여 넣어요(화면에 보이지 않아요).")]
    Setup {
        #[arg(long, help = "Cloudflare Tunnel에 연결한 공개 주소(예: https://hub.example.com)")]
        url: String,
        #[arg(long, help = "서비스 토큰의 Client ID(예: 0123abcd.access)")]
        access_client_id: String,
    },
    #[command(about = "허브를 시작해요. 이 기기 안 주소(127.0.0.1)에만 열어요.")]
    Serve {
        #[arg(long, default_value_t = DEFAULT_PORT, help = "열 포트. cloudflared ingress의 service 포트와 같아야 해요")]
        port: u16,
        #[arg(long, default_value_t = DEFAULT_CLAIM_PORT, help = "새 기기의 승인 요청만 받는 포트. cloudflared ingress의 /hub/v1/claims 규칙 포트와 같아야 해요")]
        claim_port: u16,
        /// 시험과 이 기기 안 확인용. Cloudflare Access를 거치지 않은 요청도 받아요. 운영에서는 쓰지 않아요.
        #[arg(long, hide = true)]
        no_access_check: bool,
        /// 관리자가 띄운 작업자. 직접 쓰지 않아요.
        #[arg(long, hide = true)]
        worker: bool,
    },
    #[command(about = "돌고 있는 허브를 지금 설치된 버전으로 바꿔요. 연결된 기기의 요청은 끊기지 않아요.")]
    Reload {
        #[arg(long, default_value_t = DEFAULT_PORT, help = "허브가 연 포트")]
        port: u16,
    },
    #[command(about = "새 기기를 등록할 초대 문자열을 만들어요. 10분 안에 한 번만 쓸 수 있어요.")]
    Pair {
        #[arg(long, help = "초대 문자열을 받을 기기를 기억하기 위한 메모(화면에만 보여요)")]
        name_hint: Option<String>,
        #[arg(long, help = "앱이 읽을 수 있게 {\"invite\":\"…\",\"expiresAt\":<ms>} 한 줄만 출력해요. 오류는 `<메시지> (<코드>)`로 내요")]
        json: bool,
    },
    #[command(about = "허브 주소와 등록된 기기를 보여 줘요. 서비스 토큰은 보여 주지 않아요.")]
    Info {
        #[arg(long, help = "{\"url\":\"…\",\"devices\":[…]} 한 줄로 출력해요. 오류는 `<메시지> (<코드>)`로 내요")]
        json: bool,
    },
    #[command(about = "승인을 기다리는 새 기기 요청을 보여 줘요. 코드는 보여 주지 않아요(새 기기 화면의 코드를 직접 넣어야 해요).")]
    Approvals {
        #[arg(long, help = "{\"claims\":[{name,createdAt,expiresAt}]} 한 줄로 출력해요. 오류는 `<메시지> (<코드>)`로 내요")]
        json: bool,
    },
    #[command(about = "새 기기 화면에 뜬 6자리 코드로 그 기기의 연결 요청을 승인해요.")]
    Approve {
        #[arg(help = "새 기기 화면의 6자리 코드")]
        code: String,
        #[arg(long, help = "{\"name\":\"…\"} 한 줄로 출력해요. 오류는 `<메시지> (<코드>)`로 내요")]
        json: bool,
    },
    #[command(about = "등록된 기기를 보여 줘요.")]
    Devices {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "허브 + 모든 기기의 토큰 사용량 합계를 보여 줘요. 같은 응답은 기기 사이에서도 한 번만 세요.")]
    Usage {
        #[arg(long, help = "한 줄 JSON으로 출력해요. 오류는 `<메시지> (<코드>)`로 내요")]
        json: bool,
        #[arg(long, help = "이 시각(ms, 포함) 이후만 세요. 없으면 처음부터")]
        since: Option<i64>,
        #[arg(long, help = "이 시각(ms, 제외) 이전만 세요")]
        until: i64,
    },
    #[command(about = "기기를 폐기해요. 이미 받은 access token은 만료될 때까지 쓸 수 있어요.")]
    Revoke {
        #[arg(help = "aam-hub devices에 보이는 8자리 기기 번호")]
        device_id: String,
        #[arg(long, help = "{\"revoked\":true|false} 한 줄로 출력해요. 오류는 `<메시지> (<코드>)`로 내요")]
        json: bool,
    },
}

/// 실제 `aam-service`에 묻는 백엔드. 계정 목록은 2초만 들고 있고, 토큰 파일은 쓸 때마다 읽어요.
struct ServiceBackend {
    paths: Paths,
    cache: Mutex<Option<(Instant, Listing)>>,
}

impl Backend for ServiceBackend {
    fn listing(&self) -> Result<Listing, ApiError> {
        // 호출 동안 잠가 두어 동시 요청이 같은 RPC를 여러 번 부르지 않게 해요.
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, listing)) = cache.as_ref() {
            if at.elapsed() < LISTING_CACHE {
                return Ok(listing.clone());
            }
        }
        let value = call(&self.paths, "hub.accounts", json!({}))?;
        let listing: Listing = serde_json::from_value(value).map_err(|_| ApiError::new("IPC_ERROR", "계정 목록 응답 형식이 맞지 않아요."))?;
        *cache = Some((Instant::now(), listing.clone()));
        Ok(listing)
    }

    fn exchange_load(&self, others: &server::Load) -> Result<server::Load, ApiError> {
        let value = call(&self.paths, "hub.load", json!({"active": others}))?;
        serde_json::from_value(value["active"].clone()).map_err(|_| ApiError::new("IPC_ERROR", "대화 수 응답 형식이 맞지 않아요."))
    }

    fn native_token(&self) -> Option<String> {
        std::fs::read_to_string(self.paths.home.join("bridge-native.token")).ok().map(|text| text.trim().to_owned()).filter(|text| !text.is_empty())
    }
}

fn format_time(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    let days = seconds / 86_400;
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

fn device_table(devices: &[DeviceInfo]) -> String {
    if devices.is_empty() {
        return "등록된 기기가 없어요. aam-hub pair로 초대 문자열을 만들어 기기에서 aam hub join을 실행해 주세요.".to_string();
    }
    let mut lines = vec!["번호      이름  /  등록  /  마지막 사용  /  상태".to_string()];
    for device in devices {
        let seen = device.last_seen_at.map(format_time).unwrap_or_else(|| "아직 없음".to_string());
        let status = if device.revoked { "폐기됨" } else { "사용 중" };
        lines.push(format!("{}  {}  /  {}  /  {}  /  {}", device.id, device.name, format_time(device.created_at), seen, status));
    }
    lines.join("\n")
}

fn setup(paths: &Paths, url: &str, access_client_id: &str) -> Result<(), ApiError> {
    let url = normalize_url(url).ok_or_else(|| {
        ApiError::new("HUB_URL_INVALID", "허브 주소는 https://hub.example.com 처럼 적어 주세요. 경로는 쓸 수 없고, http는 이 기기 안 주소(시험용)만 받아요.")
    })?;
    let invalid = |what: &str| ApiError::new("HUB_ACCESS_TOKEN_INVALID", format!("{what}이 비었거나 쓸 수 없는 글자가 있어요. Cloudflare에서 복사한 값을 그대로 넣어 주세요."));
    let access_client_id = access_client_id.trim();
    if !access_value(access_client_id) {
        return Err(invalid("Client ID"));
    }
    let access_client_secret = secure::read_secret_line("서비스 토큰 Client Secret(입력은 보이지 않아요): ")
        .map_err(|_| ApiError::new("HUB_ACCESS_TOKEN_INVALID", "표준 입력에서 Client Secret을 읽지 못했어요."))?;
    if !access_value(&access_client_secret) {
        return Err(invalid("Client Secret"));
    }
    write_hub_config(&paths.home, &HubConfig::new(url.clone(), access_client_id.to_owned(), access_client_secret))?;
    println!("허브 주소 {url}와 서비스 토큰을 저장했어요. aam-hub pair로 기기를 등록할 수 있어요.");
    Ok(())
}

fn bind(port: u16, flag: &str) -> Result<TcpListener, ApiError> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).map_err(|_| {
        ApiError::new("HUB_BIND_FAILED", format!("127.0.0.1:{port}를 열지 못했어요. 이미 쓰는 프로그램이 있어요. {flag}로 다른 포트를 적고 cloudflared 설정의 포트도 같게 맞춰 주세요."))
    })
}

/// Unix에서는 먼저 관리자가 되어 두 포트를 쥐고, 실제 허브는 `--worker`로 띄운다(`aam_protocol::handoff`). 그래서 포트를 놓지 않고 버전을 바꾼다.
#[cfg(unix)]
fn listeners(port: u16, claim_port: u16, worker: bool) -> Result<(TcpListener, TcpListener, Option<Arc<Link>>), ApiError> {
    if !worker {
        Supervisor::new("--worker", || {
            let (main, claims) = (bind(port, "--port")?, bind(claim_port, "--claim-port")?);
            Ok((None, [("hub".to_owned(), into_fd(main)), ("claims".to_owned(), into_fd(claims))].into()))
        })?
        .run();
    }
    let lost = || ApiError::new("HUB_BIND_FAILED", "물려받을 허브 연결이 없어요. --worker 없이 실행해 주세요.");
    let link = Link::from_env()?.ok_or_else(lost)?;
    link.wait_activation()?;
    let take = |name: &str| link.take(name).map(TcpListener::from).ok_or_else(lost);
    let (main, claims) = (take("hub")?, take("claims")?);
    for listener in [&main, &claims] {
        listener.set_nonblocking(true).map_err(|_| lost())?;
    }
    Ok((main, claims, Some(link)))
}

#[cfg(unix)]
struct Member(Arc<Hub>);
#[cfg(unix)]
impl Generation for Member {
    // 허브는 파일 잠금 아래에서만 상태를 바꾸고 배경 작업이 없다. 연결 받기만 멈추면 된다.
    fn drain(&self) -> bool {
        self.0.gate().close();
        true
    }
    fn resume(&self) {
        self.0.gate().open();
    }
    fn idle(&self) -> bool {
        self.0.idle()
    }
}

/// launchd가 띄운 허브의 관리자에게 교대를 알린다. 교대를 모르는 예전 허브에 신호를 보내면 그냥 끝나므로 먼저 확인한다.
fn reload(port: u16) -> Result<(), ApiError> {
    let health = || -> Option<serde_json::Value> {
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
        stream.write_all(b"GET /hub/v1/healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").ok()?;
        let mut text = String::new();
        stream.read_to_string(&mut text).ok()?;
        serde_json::from_str(text.split_once("\r\n\r\n")?.1).ok()
    };
    let before = health().ok_or_else(|| ApiError::new("HUB_NOT_RUNNING", "이 포트에서 돌고 있는 허브를 찾지 못했어요."))?;
    let Some(worker) = before["worker"].as_u64() else {
        return Err(ApiError::new("HUB_RELOAD_UNSUPPORTED", "지금 도는 허브는 끊지 않고 바꿀 수 없는 버전이에요. 작업이 없을 때 자동 실행을 다시 시작해 주세요."));
    };
    #[cfg(target_os = "macos")]
    let signalled = {
        // SAFETY: 인자가 없고 실패하지 않는다.
        let uid = unsafe { libc::geteuid() };
        std::process::Command::new("/bin/launchctl").args(["kill", "SIGHUP", &format!("gui/{uid}/ai.aam.hub")]).status().is_ok_and(|status| status.success())
    };
    #[cfg(not(target_os = "macos"))]
    let signalled = false;
    if !signalled {
        return Err(ApiError::new("HUB_RELOAD_FAILED", "허브 자동 실행(ai.aam.hub)에 신호를 보내지 못했어요. 허브는 그대로예요. 직접 띄웠다면 관리자 프로세스에 SIGHUP을 보내 주세요."));
    }
    for _ in 0..300 {
        std::thread::sleep(Duration::from_millis(200));
        if let Some(now) = health().filter(|now| now["worker"].as_u64().is_some_and(|pid| pid != worker)) {
            println!("연결을 끊지 않고 허브를 버전 {}으로 바꿨어요.", now["version"].as_str().unwrap_or("?"));
            return Ok(());
        }
    }
    Err(ApiError::new("HUB_RELOAD_PENDING", "새 허브로 바꾸지 못해 예전 허브가 그대로 일하고 있어요. 끊긴 요청은 없어요."))
}

fn serve(paths: &Paths, port: u16, claim_port: u16, access_check: bool, #[cfg_attr(windows, allow(unused_variables))] worker: bool) -> Result<(), ApiError> {
    #[cfg(unix)]
    let (listener, claim_listener, link) = listeners(port, claim_port, worker)?;
    #[cfg(not(unix))]
    let (listener, claim_listener) = (bind(port, "--port")?, bind(claim_port, "--claim-port")?);
    let address = listener.local_addr().map_err(|_| ApiError::new("HUB_BIND_FAILED", "열린 주소를 확인하지 못했어요."))?;
    let claim_address = claim_listener.local_addr().map_err(|_| ApiError::new("HUB_BIND_FAILED", "열린 주소를 확인하지 못했어요."))?;
    eprintln!("hub start bind={address} claim-bind={claim_address} access-check={access_check} version={}", env!("CARGO_PKG_VERSION"));
    let hub = Arc::new(Hub::new(Store::new(&paths.home), Box::new(ServiceBackend { paths: paths.clone(), cache: Mutex::new(None) }), access_check));
    let claims = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("hub-claims".into())
        .spawn(move || claims.serve_claims(claim_listener))
        .map_err(|_| ApiError::new("HUB_BIND_FAILED", "승인 요청 listener를 시작하지 못했어요."))?;
    #[cfg(unix)]
    if let Some(link) = link {
        link.follow(Arc::new(Member(Arc::clone(&hub))));
        link.active();
    }
    hub.serve(listener);
    Ok(())
}

/// 새 1회용 코드를 만들어 초대 문자열을 짠다. 초대 문자열에는 서비스 토큰이 들어 있으니 다른 곳에 쓰지 않아요.
fn new_invite(paths: &Paths, now: i64) -> Result<Invite, ApiError> {
    let config = read_hub_config(&paths.home)?;
    let code = Store::new(&paths.home).create_code(now)?;
    Ok(Invite { url: config.url, code, access_client_id: config.access_client_id, access_client_secret: config.access_client_secret })
}

/// `pair --json`의 출력 한 줄.
fn pair_json(paths: &Paths, now: i64) -> Result<String, ApiError> {
    Ok(json!({"invite": new_invite(paths, now)?.encode(), "expiresAt": now + CODE_TTL_MS}).to_string())
}

fn pair(paths: &Paths, name_hint: Option<&str>, as_json: bool) -> Result<(), ApiError> {
    if as_json {
        println!("{}", pair_json(paths, now_ms())?);
        return Ok(());
    }
    let invite = new_invite(paths, now_ms())?;
    if let Some(hint) = name_hint.map(str::trim).filter(|hint| !hint.is_empty()) {
        println!("{hint}에서 등록할 초대 문자열이에요.");
    }
    println!("10분 안에, 등록할 기기에서 aam hub join 을 실행한 뒤 아래 한 줄을 붙여 넣어 주세요.");
    println!("한 번만 쓸 수 있고 다시 보여 주지 않아요. 서비스 토큰이 들어 있으니 다른 곳에 남기지 마세요.");
    println!("{}", invite.encode());
    Ok(())
}

/// 허브 주소와 기기 목록. 서비스 토큰(Client ID·Secret)과 키 해시는 담지 않아요.
fn info_value(paths: &Paths) -> Result<serde_json::Value, ApiError> {
    let config = read_hub_config(&paths.home)?;
    let devices = Store::new(&paths.home).devices()?;
    Ok(json!({"url": config.url, "devices": devices}))
}

fn info(paths: &Paths, as_json: bool) -> Result<(), ApiError> {
    let value = info_value(paths)?;
    if as_json {
        println!("{value}");
    } else {
        println!("허브 주소: {}", value["url"].as_str().unwrap_or_default());
        println!("{}", device_table(&Store::new(&paths.home).devices()?));
    }
    Ok(())
}

fn devices(paths: &Paths, as_json: bool) -> Result<(), ApiError> {
    let devices = Store::new(&paths.home).devices()?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&devices).unwrap_or_default());
    } else {
        println!("{}", device_table(&devices));
    }
    Ok(())
}

fn revoke(paths: &Paths, id: &str, as_json: bool) -> Result<(), ApiError> {
    let id = id.trim().to_ascii_lowercase();
    let newly = Store::new(&paths.home).revoke(&id)?;
    if newly {
        eprintln!("hub revoke device={id}");
    }
    if as_json {
        println!("{}", json!({"revoked": newly}));
    } else if newly {
        println!("기기 {id}를 폐기했어요. 새 요청부터 막혀요. 이미 받은 access token은 만료될 때까지 쓸 수 있어요.");
    } else {
        println!("기기 {id}는 이미 폐기돼 있어요.");
    }
    Ok(())
}

/// 승인을 기다리는 요청 목록(코드 없이).
fn approvals_value(paths: &Paths, now: i64) -> Result<serde_json::Value, ApiError> {
    Ok(json!({"claims": Store::new(&paths.home).pending_claims(now)?}))
}

fn claim_table(claims: &[ClaimInfo], now: i64) -> String {
    if claims.is_empty() {
        return "승인을 기다리는 요청이 없어요. 새 기기에서 연결 요청을 먼저 보내 주세요.".to_string();
    }
    let mut lines = vec!["이름  /  요청  /  남은 시간".to_string()];
    for claim in claims {
        lines.push(format!("{}  /  {}  /  {}분", claim.name, format_time(claim.created_at), ((claim.expires_at - now).max(0) + 59_999) / 60_000));
    }
    lines.push("새 기기 화면의 6자리 코드를 aam-hub approve <코드>로 넣어 승인해 주세요.".to_string());
    lines.join("\n")
}

fn approvals(paths: &Paths, as_json: bool) -> Result<(), ApiError> {
    let now = now_ms();
    let value = approvals_value(paths, now)?;
    if as_json {
        println!("{value}");
    } else {
        let claims = Store::new(&paths.home).pending_claims(now)?;
        println!("{}", claim_table(&claims, now));
    }
    Ok(())
}

/// 허브 기기 자신이 승인해요. 승인자는 `host` 하나로 봐요.
fn approve(paths: &Paths, code: &str, as_json: bool) -> Result<(), ApiError> {
    let name = Store::new(&paths.home).approve_claim(HOST_APPROVER, code, now_ms())?;
    eprintln!("hub claim-approved by={HOST_APPROVER}");
    if as_json {
        println!("{}", json!({"name": name}));
    } else {
        println!("{name}의 연결 요청을 승인했어요. 그 기기가 곧 연결돼요. 기기 이름이 맞지 않으면 aam-hub devices로 확인해 바로 폐기하세요.");
    }
    Ok(())
}

/// 허브 + 모든 기기 합계. 기기 이름은 등록된 기기 목록에서, 허브는 "허브"로 보여요.
fn usage_value(paths: &Paths, since: Option<i64>, until: i64, now: i64) -> Result<serde_json::Value, ApiError> {
    let mut labels = vec![usage::DeviceLabel { id: usage::HUB_DEVICE.into(), name: "허브".into(), revoked: false }];
    labels.extend(Store::new(&paths.home).devices()?.into_iter().map(|device| usage::DeviceLabel { id: device.id, name: device.name, revoked: device.revoked }));
    let summary = usage::summary(&paths.home, &labels, since, until, now)?;
    serde_json::to_value(summary).map_err(|_| ApiError::new("HUB_USAGE_QUERY_FAILED", "사용량 합계를 만들지 못했어요."))
}

fn usage_command(paths: &Paths, since: Option<i64>, until: i64, as_json: bool) -> Result<(), ApiError> {
    let value = usage_value(paths, since, until, now_ms())?;
    if as_json {
        println!("{value}");
        return Ok(());
    }
    println!("허브 + 모든 기기 합계 토큰: {}", value["totals"]["totalTokens"]);
    for device in value["devices"].as_array().into_iter().flatten() {
        println!("{}  {}  /  {}토큰", device["id"].as_str().unwrap_or(""), device["name"].as_str().unwrap_or(""), device["totals"]["totalTokens"]);
    }
    Ok(())
}

/// `--json`을 준 명령만 코드를 함께 낸다(앱이 코드를 되살려 안내를 고른다). 사람이 읽는 출력은 문장만 둔다.
fn failure_line(failure: &ApiError, as_json: bool) -> String {
    if as_json { format!("{} ({})", failure.message, failure.code) } else { failure.message.clone() }
}

fn main() {
    #[cfg(unix)]
    // SAFETY: `aam-hub devices | head`처럼 읽는 쪽이 먼저 닫혀도 panic하지 않게 기본 동작을 되살려요.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let as_json = matches!(cli.command, Action::Pair { json: true, .. } | Action::Info { json: true } | Action::Revoke { json: true, .. } | Action::Approvals { json: true } | Action::Approve { json: true, .. } | Action::Usage { json: true, .. });
    let result = Paths::discover()
        .map_err(|_| ApiError::new("PATHS_UNAVAILABLE", "앱 폴더를 확인하지 못했어요."))
        .and_then(|paths| match cli.command {
            Action::Setup { url, access_client_id } => setup(&paths, &url, &access_client_id),
            Action::Serve { port, claim_port, no_access_check, worker } => serve(&paths, port, claim_port, !no_access_check, worker),
            Action::Reload { port } => reload(port),
            Action::Pair { name_hint, json } => pair(&paths, name_hint.as_deref(), json),
            Action::Info { json } => info(&paths, json),
            Action::Approvals { json } => approvals(&paths, json),
            Action::Approve { code, json } => approve(&paths, &code, json),
            Action::Devices { json } => devices(&paths, json),
            Action::Usage { json, since, until } => usage_command(&paths, since, until, json),
            Action::Revoke { device_id, json } => revoke(&paths, &device_id, json),
        });
    if let Err(failure) = result {
        eprintln!("{}", failure_line(&failure, as_json));
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_format_is_utc() {
        assert_eq!(format_time(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_time(1_764_547_200_000 + 90 * 60_000), "2025-12-01 01:30 UTC");
    }

    #[test]
    fn device_listing_has_no_key_material() {
        let devices = vec![DeviceInfo { id: "abcd1234".into(), name: "맥북".into(), created_at: 0, last_seen_at: None, revoked: false }];
        let table = device_table(&devices);
        assert!(table.contains("abcd1234") && table.contains("아직 없음") && table.contains("사용 중"));
        let json = serde_json::to_string(&devices).unwrap();
        assert!(!json.to_lowercase().contains("sha") && !json.contains("key"), "{json}");
    }

    fn configured_home() -> state::TempHome {
        let home = state::TempHome::new();
        write_hub_config(&home.0, &HubConfig::new("https://hub.example.com".into(), "0a1b.access".into(), "cfast_Secret9".into())).unwrap();
        home
    }
    fn paths_for(home: &state::TempHome) -> Paths {
        Paths { socket: home.0.join("service.sock"), database: home.0.join("state.db"), profiles: home.0.join("profiles"), home: home.0.clone() }
    }

    /// `pair --json`: 한 줄에 초대 문자열과 만료 시각만. 초대 문자열은 서비스 토큰을 담고 `aam hub join`이 읽을 수 있다.
    #[test]
    fn pair_json_is_one_line_with_the_invite_and_its_expiry() {
        let home = configured_home();
        let now = now_ms();
        let line = pair_json(&paths_for(&home), now).unwrap();
        assert!(!line.contains('\n'));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 2);
        assert_eq!(value["expiresAt"], now + CODE_TTL_MS);
        let invite = Invite::parse(value["invite"].as_str().unwrap()).unwrap();
        assert_eq!((invite.url.as_str(), invite.access_client_id.as_str(), invite.access_client_secret.as_str()), ("https://hub.example.com", "0a1b.access", "cfast_Secret9"));
        // 부를 때마다 새 1회용 코드다.
        let other = Invite::parse(serde_json::from_str::<serde_json::Value>(&pair_json(&paths_for(&home), now).unwrap()).unwrap()["invite"].as_str().unwrap()).unwrap();
        assert_ne!(invite.code, other.code);
    }

    /// `info --json`: 주소와 기기 목록뿐이다. 서비스 토큰·키 해시·코드 해시는 나오지 않는다. 설정이 없으면 `HUB_NOT_SET_UP`.
    #[test]
    fn info_json_lists_devices_without_service_token_or_key_hashes() {
        let empty = state::TempHome::new();
        let missing = info_value(&paths_for(&empty)).unwrap_err();
        assert_eq!(missing.code, "HUB_NOT_SET_UP");
        assert!(failure_line(&missing, true).ends_with(" (HUB_NOT_SET_UP)"));

        let home = configured_home();
        let store = Store::new(&home.0);
        let code = state::normalize_code(&store.create_code(now_ms()).unwrap()).unwrap();
        let (id, key) = store.redeem(&code, "맥북", now_ms()).unwrap().unwrap();
        store.create_code(now_ms()).unwrap();
        let value = info_value(&paths_for(&home)).unwrap();
        assert_eq!(value["url"], "https://hub.example.com");
        assert_eq!(value["devices"][0]["id"], id.as_str());
        assert_eq!(value["devices"][0]["revoked"], false);
        let text = value.to_string();
        let hash = state::sha256_hex(&key);
        for secret in ["cfast_Secret9", "0a1b.access", "accessClient", key.as_str(), hash.as_str(), "keySha256", "codeSha256"] {
            assert!(!text.contains(secret), "info가 {secret}을 내보내요: {text}");
        }
    }

    /// `--json`을 준 명령만 오류에 코드를 붙인다(앱이 코드를 되살린다).
    #[test]
    fn json_failures_carry_the_code_for_the_app_and_plain_ones_do_not() {
        let failure = ApiError::new("HUB_NOT_SET_UP", "허브 주소와 서비스 토큰이 없어요.");
        assert_eq!(failure_line(&failure, true), "허브 주소와 서비스 토큰이 없어요. (HUB_NOT_SET_UP)");
        assert_eq!(failure_line(&failure, false), "허브 주소와 서비스 토큰이 없어요.");
    }
    /// `approvals --json`은 이름·시각만(코드·비밀 없음), `approve`는 코드로 승인하고 이름만 돌려준다. 실패는 코드 꼬리가 붙는다.
    #[test]
    fn approvals_and_approve_json_never_show_codes() {
        let home = configured_home();
        let paths = paths_for(&home);
        let store = Store::new(&home.0);
        assert_eq!(approvals_value(&paths, now_ms()).unwrap(), json!({"claims": []}));
        let claim = store.create_claim("새 PC", "203.0.113.5", now_ms()).unwrap();
        let value = approvals_value(&paths, now_ms()).unwrap();
        assert_eq!(value["claims"][0]["name"], "새 PC");
        assert_eq!(value["claims"][0].as_object().unwrap().len(), 3);
        let text = value.to_string();
        for secret in [claim.code.as_str(), claim.secret.as_str(), claim.id.as_str()] {
            assert!(!text.contains(secret), "{text}");
        }
        let missing = approve(&paths, "abc", true).unwrap_err();
        assert_eq!(missing.code, "HUB_CLAIM_NOT_FOUND");
        assert!(failure_line(&missing, true).ends_with(" (HUB_CLAIM_NOT_FOUND)"));
        approve(&paths, &claim.code, true).unwrap();
        assert!(approvals_value(&paths, now_ms()).unwrap()["claims"].as_array().unwrap().is_empty());
    }

    /// `usage --json`: 기기 이름은 등록 목록에서, 허브는 "허브"로 나온다. 한 줄 JSON이고 키 해시·서비스 토큰은 없다.
    #[test]
    fn usage_json_names_devices_from_the_registry() {
        let home = configured_home();
        let store = Store::new(&home.0);
        let code = state::normalize_code(&store.create_code(now_ms()).unwrap()).unwrap();
        let (id, key) = store.redeem(&code, "맥북", now_ms()).unwrap().unwrap();
        let body = json!({"v": 1, "reset": true, "rows": [[1, 1000, 1, "claude-sonnet", 10, 20, 0, 0, 0.5, 0]]}).to_string();
        usage::store(&home.0, &id, &usage::parse_upload(body.as_bytes()).unwrap(), 5).unwrap();
        let value = usage_value(&paths_for(&home), None, 2000, 6).unwrap();
        assert!(!value.to_string().contains('\n'));
        assert_eq!(value["totals"]["totalTokens"], 30);
        assert_eq!(value["devices"][0]["name"], "허브");
        assert_eq!(value["devices"][1]["id"], id.as_str());
        assert_eq!(value["devices"][1]["name"], "맥북");
        assert_eq!(value["devices"][1]["lastSyncAt"], 5);
        assert_eq!(value["overlapRecords"], 0);
        assert_eq!(value["warnings"], json!(["HUB_LOCAL_INDEX_MISSING", "PARTIAL_DEDUPE"]));
        assert!(!value.to_string().contains(&key));
    }
}
