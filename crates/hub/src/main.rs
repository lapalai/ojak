//! `aam-hub`: 이 기기(허브)의 구독 로그인을 Tailscale 안의 내 다른 기기에 빌려주는 프로그램.
//!
//! 토큰과 키는 직접 읽지 않아요. 같은 기기의 `aam-service` 내부 listener 앞에서 기기 인증과 계정 거르기만 해요.

mod bind;
mod server;
mod state;

use aam_protocol::{call, now_ms, ApiError, Paths};
use clap::{Parser, Subcommand};
use serde_json::json;
use server::{Backend, Hub, Listing};
use state::{read_hub_bind, write_hub_file, DeviceInfo, Store};
use std::{
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const LISTING_CACHE: Duration = Duration::from_secs(2);

#[derive(Parser)]
#[command(
    name = "aam-hub",
    version,
    about = "내 다른 기기가 이 기기의 구독 로그인을 빌려 쓰게 해 주는 허브예요.",
    after_help = "허브는 Tailscale 주소에만 열려요. refresh token과 API 키는 이 기기 밖으로 나가지 않아요."
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    #[command(about = "허브를 시작해요. Tailscale 주소에만 열어요.")]
    Serve {
        #[arg(long, help = "열 주소(예: 100.64.1.2 또는 100.64.1.2:4030). 비우면 tailscale ip -4의 첫 주소, 포트는 4030")]
        bind: Option<String>,
        /// 시험과 이 기기 안 확인용. 운영에서는 쓰지 않아요.
        #[arg(long, hide = true)]
        allow_loopback: bool,
    },
    #[command(about = "새 기기를 등록할 1회용 코드를 만들어요. 코드는 10분 안에 한 번만 쓸 수 있어요.")]
    Pair {
        #[arg(long, help = "코드를 받을 기기를 기억하기 위한 메모(화면에만 보여요)")]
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
        return "등록된 기기가 없어요. aam-hub pair로 코드를 만들어 기기에서 aam hub join을 실행해 주세요.".to_string();
    }
    let mut lines = vec!["번호      이름  /  등록  /  마지막 사용  /  상태".to_string()];
    for device in devices {
        let seen = device.last_seen_at.map(format_time).unwrap_or_else(|| "아직 없음".to_string());
        let status = if device.revoked { "폐기됨" } else { "사용 중" };
        lines.push(format!("{}  {}  /  {}  /  {}  /  {}", device.id, device.name, format_time(device.created_at), seen, status));
    }
    lines.join("\n")
}

fn serve(paths: &Paths, bind: Option<&str>, allow_loopback: bool) -> Result<(), ApiError> {
    let address = match bind {
        Some(text) => bind::parse_bind(text, allow_loopback)?,
        None => bind::tailscale_address(allow_loopback)?,
    };
    let listener = TcpListener::bind(address).map_err(|_| {
        ApiError::new("HUB_BIND_FAILED", "그 주소와 포트를 열지 못했어요. 이미 쓰는 프로그램이 있거나 Tailscale 주소가 이 기기에 없어요. --bind로 다른 포트를 적어 보세요.")
    })?;
    // 포트 0 대신 실제로 열린 주소를 기록해요.
    let address = listener.local_addr().unwrap_or(address);
    write_hub_file(&paths.home, address)?;
    eprintln!("hub start bind={address} version={}", env!("CARGO_PKG_VERSION"));
    let hub = Arc::new(Hub::new(Store::new(&paths.home), Box::new(ServiceBackend { paths: paths.clone(), cache: Mutex::new(None) })));
    hub.serve(listener);
    Ok(())
}

fn pair(paths: &Paths, name_hint: Option<&str>) -> Result<(), ApiError> {
    let bind = read_hub_bind(&paths.home)?;
    let code = Store::new(&paths.home).create_code(now_ms())?;
    if let Some(hint) = name_hint.map(str::trim).filter(|hint| !hint.is_empty()) {
        println!("{hint}에서 등록할 코드예요.");
    }
    println!("1회용 코드: {code}");
    println!("10분 안에, 등록할 기기에서 아래 명령을 실행해 주세요. 코드는 한 번만 쓸 수 있고 다시 보여 주지 않아요.");
    println!("  aam hub join http://{bind} {code}");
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
            Action::Serve { bind, allow_loopback } => serve(&paths, bind.as_deref(), allow_loopback),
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
