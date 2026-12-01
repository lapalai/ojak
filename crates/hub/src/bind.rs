//! 허브가 열 수 있는 주소 규칙. Tailscale 주소가 아니면 시작하지 않아요.

use aam_protocol::ApiError;
use std::{
    net::{IpAddr, SocketAddr},
    process::Command,
};

pub const DEFAULT_PORT: u16 = 4030;
#[cfg(target_os = "macos")]
const TAILSCALE_APP: &str = "/Applications/Tailscale.app/Contents/MacOS/Tailscale";

fn error(code: &str, message: impl Into<String>) -> ApiError {
    ApiError::new(code, message)
}

/// Tailscale 범위: IPv4 `100.64.0.0/10`, IPv6 `fd7a:115c:a1e0::/48`.
pub fn in_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 100 && octets[1] & 0xC0 == 64
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            segments[0] == 0xfd7a && segments[1] == 0x115c && segments[2] == 0xa1e0
        }
    }
}

/// 주소가 Tailscale 범위 안인지 확인해요. `allow_loopback`은 시험용이에요.
pub fn check_bind(address: SocketAddr, allow_loopback: bool) -> Result<SocketAddr, ApiError> {
    let ip = address.ip();
    if in_tailnet(ip) || (allow_loopback && ip.is_loopback()) {
        return Ok(address);
    }
    let reason = if ip.is_unspecified() {
        "모든 주소(0.0.0.0, ::)에는 열 수 없어요."
    } else if ip.is_loopback() {
        "이 기기 안에서만 닿는 주소(127.0.0.1, ::1)는 허브로 쓸 수 없어요."
    } else {
        "Tailscale 주소가 아니에요(공유기 안쪽 주소나 공인 주소는 쓸 수 없어요)."
    };
    Err(error(
        "HUB_BIND_REFUSED",
        format!("{reason} 허브는 Tailscale 주소(100.64.0.0/10 또는 fd7a:115c:a1e0::/48)에만 열어요. Tailscale을 켜고 --bind로 그 주소를 적어 주세요."),
    ))
}

/// `--bind` 값: `ip` 또는 `ip:port`(IPv6는 `[ip]:port`). 포트를 안 적으면 4030이에요.
pub fn parse_bind(text: &str, allow_loopback: bool) -> Result<SocketAddr, ApiError> {
    let text = text.trim();
    let address = match text.parse::<SocketAddr>() {
        Ok(address) => address,
        Err(_) => text
            .parse::<IpAddr>()
            .map(|ip| SocketAddr::new(ip, DEFAULT_PORT))
            .map_err(|_| error("HUB_BIND_INVALID", "--bind는 IP 주소 또는 IP주소:포트 형식으로 적어 주세요(예: 100.64.1.2:4030)."))?,
    };
    if address.port() == 0 {
        return Err(error("HUB_BIND_INVALID", "포트는 1에서 65535 사이로 적어 주세요."));
    }
    check_bind(address, allow_loopback)
}

/// `--bind`를 안 적었을 때: Tailscale의 첫 IPv4 주소를 써요.
pub fn tailscale_address(allow_loopback: bool) -> Result<SocketAddr, ApiError> {
    let missing = || {
        error(
            "HUB_TAILSCALE_MISSING",
            "Tailscale을 찾지 못했어요. Tailscale을 설치하고 로그인해 켜거나, --bind로 Tailscale 주소를 직접 적어 주세요.",
        )
    };
    let mut candidates = vec!["tailscale"];
    #[cfg(target_os = "macos")]
    candidates.push(TAILSCALE_APP);
    let mut output = None;
    for program in candidates {
        match Command::new(program).args(["ip", "-4"]).output() {
            Ok(result) => {
                output = Some(result);
                break;
            }
            Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(missing()),
        }
    }
    let output = output.ok_or_else(missing)?;
    if !output.status.success() {
        return Err(error(
            "HUB_TAILSCALE_DOWN",
            "Tailscale이 꺼져 있거나 로그인되지 않았어요. Tailscale을 켠 뒤 다시 실행하거나, --bind로 Tailscale 주소를 직접 적어 주세요.",
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let ip = text
        .lines()
        .next()
        .and_then(|line| line.trim().parse::<IpAddr>().ok())
        .ok_or_else(|| error("HUB_TAILSCALE_DOWN", "Tailscale에서 IPv4 주소를 받지 못했어요. Tailscale 상태를 확인하거나 --bind로 주소를 직접 적어 주세요."))?;
    check_bind(SocketAddr::new(ip, DEFAULT_PORT), allow_loopback)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bind(text: &str, allow_loopback: bool) -> Result<SocketAddr, ApiError> {
        parse_bind(text, allow_loopback)
    }

    #[test]
    fn accepts_only_tailscale_ranges() {
        for ok in ["100.64.0.1", "100.127.255.254", "fd7a:115c:a1e0::1", "100.64.1.2:4100", "[fd7a:115c:a1e0:ab12::5]:4031"] {
            assert!(bind(ok, false).is_ok(), "{ok}");
        }
        for refused in ["0.0.0.0", "127.0.0.1", "192.168.0.110", "100.128.0.1", "100.63.255.255", "::", "::1", "[::]:4030", "fd7a:115c:a1e1::1", "10.0.0.5"] {
            let failure = bind(refused, false).unwrap_err();
            assert_eq!(failure.code, "HUB_BIND_REFUSED", "{refused}");
        }
    }

    #[test]
    fn default_port_and_invalid_input() {
        assert_eq!(bind("100.64.0.1", false).unwrap().port(), DEFAULT_PORT);
        assert_eq!(bind("hub.example", false).unwrap_err().code, "HUB_BIND_INVALID");
        assert_eq!(bind("100.64.0.1:0", false).unwrap_err().code, "HUB_BIND_INVALID");
    }

    #[test]
    fn loopback_flag_only_permits_loopback() {
        assert!(bind("127.0.0.1:4030", true).is_ok());
        assert!(bind("::1", true).is_ok());
        assert!(bind("0.0.0.0", true).is_err());
        assert!(bind("192.168.0.110", true).is_err());
    }
}
