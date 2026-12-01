//! `aam-hub`: 이 기기(허브)의 구독 로그인을 내 다른 기기에 빌려주는 프로그램.
//!
//! 이 기기 안 주소(127.0.0.1)에만 열어요. 밖에서는 Cloudflare Tunnel과 Access(서비스 토큰)를 거쳐서만 들어와요.
//! 토큰과 키는 직접 읽지 않아요. 같은 기기의 `aam-service` 내부 listener 앞에서 기기 인증과 계정 거르기만 해요.

mod server;
mod state;

use aam_protocol::{
    call,
    hub::{access_value, normalize_url, Invite},
    now_ms, secure, ApiError, Paths,
};
use clap::{Parser, Subcommand};
use serde_json::json;
use server::{Backend, Hub, Listing};
use state::{read_hub_config, write_hub_config, DeviceInfo, HubConfig, Store};
use std::{
    net::{Ipv4Addr, SocketAddr, TcpListener},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const LISTING_CACHE: Duration = Duration::from_secs(2);
const DEFAULT_PORT: u16 = 4030;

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
        /// 시험과 이 기기 안 확인용. Cloudflare Access를 거치지 않은 요청도 받아요. 운영에서는 쓰지 않아요.
        #[arg(long, hide = true)]
        no_access_check: bool,
    },
    #[command(about = "새 기기를 등록할 초대 문자열을 만들어요. 10분 안에 한 번만 쓸 수 있어요.")]
    Pair {
        #[arg(long, help = "초대 문자열을 받을 기기를 기억하기 위한 메모(화면에만 보여요)")]
        name_hint: Option<String>,
    },
    #[command(about = "등록된 기기를 보여 줘요.")]
    Devices {
        #[arg(long)]
        json: bool,
    },
    #[command(about = "기기를 폐기해요. 이미 받은 access token은 만료될 때까지 쓸 수 있어요.")]
    Revoke {
        #[arg(help = "aam-hub devices에 보이는 8자리 기기 번호")]
        device_id: String,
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

fn serve(paths: &Paths, port: u16, access_check: bool) -> Result<(), ApiError> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let listener = TcpListener::bind(address).map_err(|_| {
        ApiError::new("HUB_BIND_FAILED", format!("127.0.0.1:{port}를 열지 못했어요. 이미 쓰는 프로그램이 있어요. --port로 다른 포트를 적고 cloudflared 설정의 포트도 같게 맞춰 주세요."))
    })?;
    let address = listener.local_addr().unwrap_or(address);
    eprintln!("hub start bind={address} access-check={access_check} version={}", env!("CARGO_PKG_VERSION"));
    let hub = Arc::new(Hub::new(Store::new(&paths.home), Box::new(ServiceBackend { paths: paths.clone(), cache: Mutex::new(None) }), access_check));
    hub.serve(listener);
    Ok(())
}

fn pair(paths: &Paths, name_hint: Option<&str>) -> Result<(), ApiError> {
    let config = read_hub_config(&paths.home)?;
    let code = Store::new(&paths.home).create_code(now_ms())?;
    let invite = Invite { url: config.url, code, access_client_id: config.access_client_id, access_client_secret: config.access_client_secret };
    if let Some(hint) = name_hint.map(str::trim).filter(|hint| !hint.is_empty()) {
        println!("{hint}에서 등록할 초대 문자열이에요.");
    }
    println!("10분 안에, 등록할 기기에서 aam hub join 을 실행한 뒤 아래 한 줄을 붙여 넣어 주세요.");
    println!("한 번만 쓸 수 있고 다시 보여 주지 않아요. 서비스 토큰이 들어 있으니 다른 곳에 남기지 마세요.");
    println!("{}", invite.encode());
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

fn revoke(paths: &Paths, id: &str) -> Result<(), ApiError> {
    let id = id.trim().to_ascii_lowercase();
    if Store::new(&paths.home).revoke(&id)? {
        eprintln!("hub revoke device={id}");
        println!("기기 {id}를 폐기했어요. 새 요청부터 막혀요. 이미 받은 access token은 만료될 때까지 쓸 수 있어요.");
    } else {
        println!("기기 {id}는 이미 폐기돼 있어요.");
    }
    Ok(())
}

fn main() {
    #[cfg(unix)]
    // SAFETY: `aam-hub devices | head`처럼 읽는 쪽이 먼저 닫혀도 panic하지 않게 기본 동작을 되살려요.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let result = Paths::discover()
        .map_err(|_| ApiError::new("PATHS_UNAVAILABLE", "앱 폴더를 확인하지 못했어요."))
        .and_then(|paths| match cli.command {
            Action::Setup { url, access_client_id } => setup(&paths, &url, &access_client_id),
            Action::Serve { port, no_access_check } => serve(&paths, port, !no_access_check),
            Action::Pair { name_hint } => pair(&paths, name_hint.as_deref()),
            Action::Devices { json } => devices(&paths, json),
            Action::Revoke { device_id } => revoke(&paths, &device_id),
        });
    if let Err(failure) = result {
        eprintln!("{}", failure.message);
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
}
