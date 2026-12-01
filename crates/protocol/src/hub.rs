//! 기기 허브에서 허브(`aam-hub`)·서비스·실행기가 함께 쓰는 규칙: 허브 주소 형식, 초대 문자열, 응답 표시 헤더.

use std::net::SocketAddr;

/// 허브가 직접 만든 응답에 붙는 헤더. Cloudflare가 대신 만든 응답(Access 거절, 터널 오류)에는 없다.
/// 기기는 이 헤더가 없는 401·403을 "기기 폐기"로 읽지 않는다.
pub const MARKER_HEADER: &str = "x-ojak-hub";
/// Cloudflare Access 서비스 토큰을 싣는 요청 헤더.
pub const ACCESS_ID_HEADER: &str = "cf-access-client-id";
pub const ACCESS_SECRET_HEADER: &str = "cf-access-client-secret";

const INVITE_PREFIX: &str = "ojak-hub-1";

/// 허브 주소를 확인해 정규화한다. 받는 형식은 둘뿐이다.
/// - `https://<호스트 이름>[:포트]`: Cloudflare Tunnel 뒤의 공개 주소.
/// - `http://<이 기기 안 IP>:<포트>`: 같은 기기(시험, SSH 포워딩). 평문 http는 기기 밖 주소로는 받지 않는다.
///
/// 경로·질의·계정 정보·IP 주소로 된 https는 거절한다. 끝의 `/` 하나는 지운다.
pub fn normalize_url(input: &str) -> Option<String> {
    let text = input.trim();
    let text = text.strip_suffix('/').unwrap_or(text);
    if let Some(rest) = text.strip_prefix("http://") {
        let address: SocketAddr = rest.parse().ok()?;
        return (address.ip().is_loopback() && address.port() != 0).then(|| format!("http://{address}"));
    }
    let rest = text.strip_prefix("https://")?;
    let (host, port) = match rest.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    let port = match port {
        Some(port) if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) => Some(port.parse::<u16>().ok().filter(|port| *port != 0)?),
        Some(_) => return None,
        None => None,
    };
    let host = host.to_ascii_lowercase();
    let label = |label: &str| {
        !label.is_empty() && label.len() <= 63 && !label.starts_with('-') && !label.ends_with('-') && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    // 마지막 label이 숫자뿐이면 IP 주소다. 인증서를 확인할 수 없으므로 받지 않는다.
    let numeric_tld = host.rsplit('.').next().is_some_and(|last| last.bytes().all(|byte| byte.is_ascii_digit()));
    if host.len() > 253 || !host.contains('.') || numeric_tld || !host.split('.').all(label) {
        return None;
    }
    Some(match port {
        Some(port) => format!("https://{host}:{port}"),
        None => format!("https://{host}"),
    })
}

/// Cloudflare Access 서비스 토큰의 Client ID·Secret으로 쓸 수 있는 글자인지. 요청 헤더와 초대 문자열에 그대로 들어간다.
pub fn access_value(text: &str) -> bool {
    !text.is_empty() && text.len() <= 256 && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// 허브가 `aam-hub pair`로 만들어 기기에 한 번 넘기는 한 줄. 서비스 토큰이 들어 있으므로 `Debug`를 두지 않는다.
#[derive(Clone, PartialEq, Eq)]
pub struct Invite {
    pub url: String,
    /// 1회용 페어링 코드.
    pub code: String,
    pub access_client_id: String,
    pub access_client_secret: String,
}

impl Invite {
    pub fn encode(&self) -> String {
        format!("{INVITE_PREFIX},{},{},{},{}", self.url, self.code, self.access_client_id, self.access_client_secret)
    }

    /// 칸 수·주소·글자가 하나라도 맞지 않으면 `None`이다. 코드의 자릿수는 받는 쪽이 확인한다.
    pub fn parse(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text.trim().split(',').collect();
        let [prefix, url, code, id, secret] = parts.as_slice() else { return None };
        let code_ok = !code.is_empty() && code.len() <= 32 && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        (*prefix == INVITE_PREFIX && code_ok && access_value(id) && access_value(secret)).then_some(())?;
        Some(Self { url: normalize_url(url)?, code: (*code).to_owned(), access_client_id: (*id).to_owned(), access_client_secret: (*secret).to_owned() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_is_https_hostname_or_plain_http_on_this_machine_only() {
        assert_eq!(normalize_url(" https://Hub.Lapal.ai/ ").as_deref(), Some("https://hub.lapal.ai"));
        assert_eq!(normalize_url("https://hub.lapal.ai:8443").as_deref(), Some("https://hub.lapal.ai:8443"));
        assert_eq!(normalize_url("http://127.0.0.1:4030").as_deref(), Some("http://127.0.0.1:4030"));
        assert_eq!(normalize_url("http://[::1]:4030").as_deref(), Some("http://[::1]:4030"));
        for bad in [
            "http://hub.lapal.ai",
            "http://hub.lapal.ai:4030",
            "http://192.168.0.110:4030",
            "http://100.64.1.2:4030",
            "http://0.0.0.0:4030",
            "http://127.0.0.1",
            "http://127.0.0.1:0",
            "https://192.168.0.110",
            "https://[::1]:4030",
            "https://localhost",
            "https://hub.lapal.ai/x",
            "https://hub.lapal.ai?x=1",
            "https://hub.lapal.ai#x",
            "https://user@hub.lapal.ai",
            "https://hub.lapal.ai:0",
            "https://hub.lapal.ai:+443",
            "https://hub.lapal.ai:",
            "https://-hub.lapal.ai",
            "https://hub..lapal.ai",
            "https://hub lapal.ai",
            "hub.lapal.ai",
            "",
        ] {
            assert!(normalize_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn invite_round_trips_and_rejects_anything_malformed() {
        let invite = Invite { url: "https://hub.lapal.ai".into(), code: "ABCDE-FGHJK".into(), access_client_id: "0a1b.access".into(), access_client_secret: "cfast_Secret9".into() };
        let text = invite.encode();
        assert_eq!(text, "ojak-hub-1,https://hub.lapal.ai,ABCDE-FGHJK,0a1b.access,cfast_Secret9");
        assert!(Invite::parse(&format!("  {text}\n")) == Some(invite));
        for bad in [
            "ojak-hub-2,https://hub.lapal.ai,ABCDE-FGHJK,id,secret",
            "ojak-hub-1,http://hub.lapal.ai,ABCDE-FGHJK,id,secret",
            "ojak-hub-1,https://hub.lapal.ai,ABCDE-FGHJK,id",
            "ojak-hub-1,https://hub.lapal.ai,ABCDE-FGHJK,id,secret,extra",
            "ojak-hub-1,https://hub.lapal.ai,,id,secret",
            "ojak-hub-1,https://hub.lapal.ai,ABCDE-FGHJK,id,se cret",
            "ojak-hub-1,https://hub.lapal.ai,ABCDE-FGHJK,i\rd,secret",
            "https://hub.lapal.ai",
            "",
        ] {
            assert!(Invite::parse(bad).is_none(), "{bad}");
        }
    }
}
