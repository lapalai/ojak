use aam_protocol::{ApiError, Paths};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs::{self, OpenOptions}, io::{Read, Write}, net::TcpStream, path::{Path, PathBuf}, time::Duration};
#[cfg(unix)]
use std::{os::unix::fs::PermissionsExt, time::Instant};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
#[cfg(windows)]
#[path = "omp_broker_windows.rs"]
mod windows;

/// 이 사용자의 broker 포트. 연결할 때 정해 `AAM_HOME/ports.json`에 적어 둔 묶음이고, 없으면 기본(8765)이다.
fn broker_port() -> u16 {
    Paths::discover().map(|paths| paths.omp_ports().broker).unwrap_or_else(|_| aam_protocol::ports::OmpPorts::default().broker)
}
fn broker_url() -> String { format!("http://127.0.0.1:{}", broker_port()) }
const CONFIG_BEGIN: &str = "# >>> ai-account-manager omp broker >>>";
const CONFIG_END: &str = "# <<< ai-account-manager omp broker <<<";
#[cfg(target_os = "macos")]
const AGENT_LABEL: &str = "ai.aam.omp-broker";

/// broker는 기본 프로필의 기존 인증 저장소를 그대로 서빙한다.
/// 계정을 복사하지 않으므로 재로그인도, 중복 refresh 정본도 발생하지 않는다.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub supported: bool,
    pub connected: bool,
    pub config_path: String,
    pub token_path: String,
    pub url: String,
    pub managed_block: bool,
    pub source_digest: String,
    /// launchd가 broker를 감독 중인지. 재부팅 후 자동 복구 여부를 뜻한다.
    pub supervised: bool,
    /// 인증된 조회로 확인한 사용 가능한 계정 수. 서버 정상과 구분한다.
    pub account_count: Option<usize>,
    /// 계정 provider 목록. token 등 비밀은 포함하지 않는다.
    pub providers: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt { applied_digest: String }

#[cfg(unix)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentReceipt { plist_digest: String }

/// snapshot에서 비밀을 제외하고 필요한 metadata만 추출한다.
struct Snapshot { accounts: usize, providers: Vec<String> }

fn home() -> Result<PathBuf, ApiError> {
    aam_protocol::user_home().filter(|p| p.is_absolute()).ok_or_else(|| ApiError::new("HOME_UNAVAILABLE", "사용자 홈 경로를 확인하지 못했어요."))
}
fn config_path() -> Result<PathBuf, ApiError> { Ok(home()?.join(".omp/agent/config.yml")) }
fn yaml_path() -> Result<PathBuf, ApiError> { Ok(home()?.join(".omp/agent/config.yaml")) }
fn token_path() -> Result<PathBuf, ApiError> { Ok(home()?.join(".omp/auth-broker.token")) }
fn receipt_path(paths: &Paths) -> PathBuf { paths.home.join("omp-broker.receipt.json") }
fn native_omp() -> PathBuf {
    aam_protocol::native_omp().unwrap_or_else(|| PathBuf::from("omp"))
}
fn digest(bytes: &[u8]) -> String { let mut h = Sha256::new(); h.update(bytes); format!("sha256:{:x}", h.finalize()) }

/// 터미널에서만 진행을 보여 준다. 앱이 출력을 받으면(파이프) 오류 문장에 진행 줄이 섞이지 않게 한다.
pub(crate) fn cli_progress(message: &str) {
    use std::io::IsTerminal;
    if std::io::stderr().is_terminal() {
        let _ = writeln!(std::io::stderr(), "{message}");
    }
}


fn managed_block(text: &str) -> Result<Option<(usize, usize)>, ApiError> {
    let starts: Vec<_> = text.match_indices(CONFIG_BEGIN).map(|(i, _)| i).collect();
    let ends: Vec<_> = text.match_indices(CONFIG_END).map(|(i, _)| i).collect();
    if starts.len() > 1 || ends.len() > 1 || starts.len() != ends.len() || starts.first().zip(ends.first()).is_some_and(|(s, e)| s > e) {
        return Err(ApiError::new("CONFIG_CONFLICT", "omp 설정의 Ojak 관리 구간이 겹치거나 손상돼 자동으로 바꾸지 않아요."));
    }
    Ok(starts.first().zip(ends.first()).map(|(start, end)| (*start, *end + CONFIG_END.len())))
}

fn has_top_level_auth(text: &str) -> bool {
    text.lines().any(|line| line.trim_end() == "auth:")
}

/// OMP가 설정을 재작성하면 주석 마커가 사라지고 값만 남는다.
/// 마커가 없어도 최상위 `auth:` 아래에 우리가 적용한 `broker.url`이 있으면 연결로 인정하고, 해제할 때 지울 범위를 돌려준다.
/// `auth:`에 다른 자식(`unpausedProviders` 등)이 있으면 `broker` 두 줄만, 없으면 `auth:` 줄까지가 범위다.
/// 다른 자식은 `broker` 앞에 있어도 뒤에 있어도 된다. `broker`에 `url` 말고 다른 값이 있으면 우리 것이 아니다.
fn applied_block(text: &str) -> Option<(usize, usize)> {
    let url = format!("    url: {}", broker_url());
    let mut offset = 0;
    let lines: Vec<(usize, &str)> = text.split_inclusive('\n').map(|line| {
        let start = offset;
        offset += line.len();
        (start, line)
    }).collect();
    let blank = |index: usize| lines[index].1.trim().is_empty();
    let auth = lines.iter().position(|(_, line)| line.trim_end() == "auth:")?;
    // `auth:`의 본문은 들여쓴 줄과 빈 줄이다. 들여쓰지 않은 첫 줄에서 끝난다.
    let body_end = (auth + 1..lines.len()).find(|&index| !blank(index) && !lines[index].1.starts_with(' ')).unwrap_or(lines.len());
    let broker = (auth + 1..body_end.saturating_sub(1)).find(|&index| lines[index].1.trim_end() == "  broker:" && lines[index + 1].1.trim_end() == url)?;
    if (broker + 2..body_end).find(|&index| !blank(index)).is_some_and(|index| lines[index].1.starts_with("   ")) {
        return None;
    }
    let siblings = (auth + 1..body_end).any(|index| index != broker && index != broker + 1 && !blank(index));
    let end = lines[broker + 1].0 + lines[broker + 1].1.len();
    Some((lines[if siblings { broker } else { auth }].0, end))
}

fn without_block(text: &str, (start, end): (usize, usize)) -> String {
    let mut next = String::with_capacity(text.len());
    next.push_str(&text[..start]);
    next.push_str(&text[end..]);
    next
}

/// 연결 판정에 쓰는 설정 범위. 관리 블록이 우선이고, 없으면 적용된 값을 본다.
fn connected_block(text: &str) -> Result<Option<(usize, usize)>, ApiError> {
    Ok(managed_block(text)?.or_else(|| applied_block(text)))
}
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), ApiError> {
    let parent = path.parent().ok_or_else(|| ApiError::new("INVALID_PATH", "omp 설정 경로가 올바르지 않아요."))?;
    fs::create_dir_all(parent).map_err(|_| ApiError::new("CONFIG_WRITE_FAILED", "omp 설정 폴더를 만들지 못했어요."))?;
    let existing = fs::symlink_metadata(path);
    if existing.as_ref().is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(ApiError::new("CONFIG_CONFLICT", "omp 설정 파일이 바로가기라 자동으로 바꾸지 않아요."));
    }
    #[cfg(unix)]
    let mode = existing.as_ref().ok().filter(|meta| meta.is_file()).map(|meta| meta.permissions().mode() & 0o777).unwrap_or(0o600);
    let tmp = parent.join(format!(".aam-write-{}.tmp", aam_protocol::new_id()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = aam_protocol::secure::private_options(&mut options).open(&tmp)
            .map_err(|_| ApiError::new("CONFIG_WRITE_FAILED", "omp 설정 임시 파일을 쓰지 못했어요."))?;
        file.write_all(bytes).map_err(|_| ApiError::new("CONFIG_WRITE_FAILED", "omp 설정 임시 파일을 쓰지 못했어요."))?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(mode)).map_err(|_| ApiError::new("CONFIG_WRITE_FAILED", "omp 설정 권한을 그대로 두지 못했어요."))?;
        #[cfg(windows)]
        aam_protocol::secure::restrict_file(&tmp).map_err(|_| ApiError::new("CONFIG_WRITE_FAILED", "omp 설정 권한을 보호하지 못했어요."))?;
        file.sync_all().map_err(|_| ApiError::new("CONFIG_WRITE_FAILED", "omp 설정 임시 파일을 쓰지 못했어요."))?;
        fs::rename(&tmp, path).map_err(|_| ApiError::new("CONFIG_WRITE_FAILED", "omp 설정을 안전하게 바꾸지 못했어요."))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn read_config() -> Result<(PathBuf, String), ApiError> {
    let path = config_path()?;
    if fs::symlink_metadata(yaml_path()?).is_ok() { return Err(ApiError::new("CONFIG_CONFLICT", "omp config.yml과 config.yaml이 같이 있어 자동으로 바꾸지 않아요.")); }
    let text = match fs::read_to_string(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err(ApiError::new("CONFIG_READ_FAILED", "omp 설정을 읽지 못했어요. 기존 파일은 그대로 둬요.")),
    };
    managed_block(&text)?;
    Ok((path, text))
}

fn load_receipt(paths: &Paths) -> Option<Receipt> { serde_json::from_slice(&fs::read(receipt_path(paths)).ok()?).ok() }

fn save_receipt(paths: &Paths, receipt: &Receipt) -> Result<(), ApiError> {
    fs::create_dir_all(&paths.home).map_err(|_| ApiError::new("BROKER_STATE_FAILED", "로그인 연결 기록 폴더를 만들지 못했어요."))?;
    let path = receipt_path(paths);
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) { return Err(ApiError::new("BROKER_STATE_CONFLICT", "로그인 연결 기록이 바로가기라 바꾸지 않아요.")); }
    let bytes = serde_json::to_vec(receipt).map_err(|_| ApiError::new("BROKER_STATE_FAILED", "로그인 연결 기록을 만들지 못했어요."))?;
    fs::write(&path, bytes).map_err(|_| ApiError::new("BROKER_STATE_FAILED", "로그인 연결 기록을 쓰지 못했어요."))?;
    // 승격 실행에서도 소유자가 현재 사용자로 남도록 명시한다(Windows의 기본 소유자는 Administrators일 수 있다).
    aam_protocol::secure::restrict_file(&path).map_err(|_| ApiError::new("BROKER_STATE_FAILED", "로그인 연결 기록을 보호하지 못했어요."))
}

/// 인증된 broker 요청. 성공 응답 본문만 돌려주며 비밀을 저장하거나 오류에 담지 않는다.
fn broker_request(method: &str, path: &str, body: Option<&str>) -> Result<Vec<u8>, ApiError> {
    let token = fs::read_to_string(token_path()?).map_err(|_| ApiError::new("BROKER_NOT_READY", "omp 로그인 연결 토큰을 읽지 못했어요."))?;
    let mut stream = TcpStream::connect(("127.0.0.1", broker_port())).map_err(|_| ApiError::new("BROKER_UNAVAILABLE", "omp 로그인 연결에 닿지 못했어요."))?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let payload = body.map(|body| format!("Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())).unwrap_or_else(|| "\r\n".to_owned());
    let request = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\nConnection: close\r\n{payload}", token.trim());
    stream.write_all(request.as_bytes()).map_err(|_| ApiError::new("BROKER_UNAVAILABLE", "OMP broker 인증 요청을 보내지 못했습니다."))?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).map_err(|_| ApiError::new("BROKER_UNAVAILABLE", "OMP broker 인증 응답을 읽지 못했습니다."))?;
    // 전송 계층은 바이트로 다룬다. 멀티바이트 문자가 chunk 경계에서 갈려도 손상되지 않는다.
    let split = response.windows(4).position(|window| window == b"\r\n\r\n").ok_or_else(|| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker 응답 형식을 해석하지 못했습니다."))?;
    let head = String::from_utf8_lossy(&response[..split]).into_owned();
    let body = &response[split + 4..];
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") { return Err(ApiError::new("BROKER_AUTH_FAILED", "OMP broker 인증 요청에 실패했습니다.")); }
    let chunked = head.lines().any(|line| {
        let (name, value) = line.split_once(':').unwrap_or(("", ""));
        name.trim().eq_ignore_ascii_case("transfer-encoding") && value.to_ascii_lowercase().contains("chunked")
    });
    decode_body(body, chunked)
}

/// 인증된 snapshot 조회. 응답 본문의 비밀은 저장하거나 반환하지 않는다.
fn authenticated_snapshot() -> Result<Snapshot, ApiError> {
    let decoded = broker_request("GET", "/v1/snapshot", None)?;
    let text = std::str::from_utf8(&decoded).map_err(|_| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker 응답이 UTF-8이 아닙니다."))?;
    parse_snapshot(text)
}

/// broker에 로그인 정보가 있는 공급자 ID 목록.
pub(crate) fn logged_in_providers() -> Result<Vec<String>, ApiError> {
    authenticated_snapshot().map(|snapshot| snapshot.providers)
}

/// 로그인 직후 새 항목을 계정으로 확인하기 위한 비밀 없는 항목 정보. access·refresh 값은 읽지 않는다.
pub(crate) struct Credential {
    pub provider: String,
    pub identity_key: Option<String>,
    pub email: Option<String>,
    pub account_id: Option<String>,
    pub org_id: Option<String>,
    pub project_id: Option<String>,
    pub authorized_at: i64,
}

pub(crate) fn credentials() -> Result<Vec<Credential>, ApiError> {
    let body = broker_request("GET", "/v1/snapshot", None)?;
    let parsed: serde_json::Value = serde_json::from_slice(&body).map_err(|_| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker snapshot을 해석하지 못했습니다."))?;
    let rows = parsed.get("credentials").and_then(|value| value.as_array()).ok_or_else(|| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker snapshot 응답이 올바르지 않습니다."))?;
    let text = |value: &serde_json::Value, key: &str| value.get(key).and_then(|item| item.as_str()).filter(|item| !item.is_empty() && item.len() <= 512 && !item.chars().any(char::is_control)).map(str::to_owned);
    Ok(rows
        .iter()
        .filter(|row| row.pointer("/credential/type").and_then(|kind| kind.as_str()) == Some("oauth"))
        .filter_map(|row| {
            let credential = row.get("credential")?;
            Some(Credential {
                provider: row.get("provider")?.as_str()?.to_owned(),
                identity_key: text(row, "identityKey"),
                email: text(credential, "email"),
                account_id: text(credential, "accountId"),
                org_id: text(credential, "orgId"),
                project_id: text(credential, "projectId"),
                authorized_at: credential.get("authorizedAt").and_then(|value| value.as_i64()).unwrap_or(0),
            })
        })
        .collect())
}


/// HTTP chunked 전송을 바이트 단위로 해제한다. 결합이 끝난 뒤에만 UTF-8로 해석한다.
fn decode_body(body: &[u8], chunked: bool) -> Result<Vec<u8>, ApiError> {
    if !chunked { return Ok(body.to_vec()); }
    let truncated = || ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker chunked 응답이 잘렸습니다.");
    let mut rest = body;
    let mut decoded = Vec::with_capacity(body.len());
    loop {
        let line_end = rest.windows(2).position(|window| window == b"\r\n").ok_or_else(truncated)?;
        let header = std::str::from_utf8(&rest[..line_end]).map_err(|_| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker chunk 헤더를 해석하지 못했습니다."))?;
        let size = usize::from_str_radix(header.split(';').next().unwrap_or("").trim(), 16).map_err(|_| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker chunk 크기를 해석하지 못했습니다."))?;
        let tail = &rest[line_end + 2..];
        if size == 0 { return Ok(decoded); }
        if tail.len() < size + 2 { return Err(truncated()); }
        decoded.extend_from_slice(&tail[..size]);
        if &tail[size..size + 2] != b"\r\n" { return Err(ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker chunk 구분자가 올바르지 않습니다.")); }
        rest = &tail[size + 2..];
    }
}

/// snapshot 본문에서 계정 수와 provider 목록만 추출한다. 같은 provider의 여러 계정을 하나로 합치지 않는다.
fn parse_snapshot(body: &str) -> Result<Snapshot, ApiError> {
    let json = body.trim();
    let parsed: serde_json::Value = serde_json::Deserializer::from_str(json)
        .into_iter::<serde_json::Value>()
        .next()
        .and_then(Result::ok)
        .ok_or_else(|| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker snapshot을 해석하지 못했습니다."))?;
    let credentials = parsed.get("credentials").and_then(|value| value.as_array()).ok_or_else(|| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker snapshot 응답이 올바르지 않습니다."))?;
    let accounts = credentials.iter().filter(|entry| entry.get("provider").and_then(|value| value.as_str()).is_some_and(|value| !value.is_empty())).count();
    let mut providers: Vec<String> = credentials
        .iter()
        .filter_map(|entry| entry.get("provider").and_then(|value| value.as_str()).filter(|value| !value.is_empty()).map(str::to_owned))
        .collect();
    providers.sort();
    providers.dedup();
    Ok(Snapshot { accounts, providers })
}

pub fn status(paths: &Paths) -> Result<Status, ApiError> {
    let (config, text) = read_config()?;
    let block = connected_block(&text)?;
    let token = token_path()?;
    let snapshot = if block.is_some() { authenticated_snapshot().ok() } else { None };
    #[cfg(unix)]
    let supervised = { let _ = paths; agent_loaded().unwrap_or(false) };
    #[cfg(windows)]
    let supervised = windows::supervised(paths);
    Ok(Status {
        supported: true,
        connected: snapshot.is_some(),
        config_path: config.display().to_string(),
        token_path: token.display().to_string(),
        url: broker_url(),
        managed_block: block.is_some(),
        source_digest: digest(text.as_bytes()),
        supervised,
        account_count: snapshot.as_ref().map(|value| value.accounts),
        providers: snapshot.map(|value| value.providers).unwrap_or_default(),
    })
}

/// 재부팅·종료 후에도 기존 OMP 실행이 끊기지 않도록 LaunchAgent로 broker를 감독한다.
#[cfg(target_os = "macos")]
fn agent_plist_path() -> Result<PathBuf, ApiError> {
    Ok(home()?.join(format!("Library/LaunchAgents/{AGENT_LABEL}.plist")))
}

/// Linux: broker를 감독하는 `systemd --user` 유닛 경로.
#[cfg(target_os = "linux")]
fn agent_plist_path() -> Result<PathBuf, ApiError> {
    Ok(crate::install::systemd_unit_dir()?.join("aam-omp-broker.service"))
}

#[cfg(target_os = "macos")]
fn xml_escape(value: &str) -> String {
    value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(target_os = "macos")]
fn launchctl(args: &[String]) -> Result<bool, ApiError> {
    let status = Command::new("/bin/launchctl")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| ApiError::new("BROKER_AGENT_FAILED", "launchctl을 실행하지 못했습니다."))?;
    Ok(status.success())
}

#[cfg(target_os = "macos")]
fn agent_target() -> String { format!("gui/{}/{AGENT_LABEL}", unsafe { libc::geteuid() }) }

/// broker 감독 작업이 등록돼 있는지(macOS: launchd, Linux: systemd 사용자 유닛이 활성).
#[cfg(target_os = "macos")]
fn agent_loaded() -> Result<bool, ApiError> { launchctl(&["print".into(), agent_target()]) }
#[cfg(target_os = "linux")]
fn agent_loaded() -> Result<bool, ApiError> { crate::install::systemd_user(&["is-active", "--quiet", "aam-omp-broker.service"]) }

/// 감독 작업을 등록하고 시작한다. 이미 등록돼 있으면 성공이다.
#[cfg(target_os = "macos")]
fn agent_bootstrap(plist_path: &Path) -> Result<bool, ApiError> {
    Ok(launchctl(&["bootstrap".into(), format!("gui/{}", unsafe { libc::geteuid() }), plist_path.to_string_lossy().into_owned()])? || agent_loaded()?)
}
#[cfg(target_os = "linux")]
fn agent_bootstrap(_plist_path: &Path) -> Result<bool, ApiError> {
    Ok(crate::install::systemd_user(&["daemon-reload"])?
        && crate::install::systemd_user(&["enable", "aam-omp-broker.service"])?
        && crate::install::systemd_user(&["start", "aam-omp-broker.service"])?)
}

fn require_executable(path: &Path) -> Result<PathBuf, ApiError> {
    if !path.is_absolute() {
        return Err(ApiError::new("BROKER_RUNTIME_UNVERIFIED", "원본 OMP 실행 파일의 절대 경로를 확인하지 못했습니다."));
    }
    let meta = fs::metadata(path).map_err(|_| ApiError::new("BROKER_RUNTIME_UNVERIFIED", "원본 OMP 실행 파일을 확인하지 못했습니다."))?;
    #[cfg(unix)]
    let executable = meta.permissions().mode() & 0o111 != 0;
    #[cfg(windows)]
    let executable = path.extension().and_then(|extension| extension.to_str()).is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if !meta.is_file() || !executable {
        return Err(ApiError::new("BROKER_RUNTIME_UNVERIFIED", "원본 OMP 실행 파일이 실행 가능하지 않습니다."));
    }
    Ok(path.to_path_buf())
}

#[cfg(target_os = "linux")]
fn agent_plist(paths: &Paths) -> Result<String, ApiError> {
    let omp = require_executable(&native_omp())?;
    Ok(linux_unit(&omp, &home()?, paths))
}

/// Linux broker 유닛 내용. 값은 따옴표로 감싸고 `%`·`$`를 이스케이프한다.
#[cfg(target_os = "linux")]
fn linux_unit(omp: &Path, home: &Path, paths: &Paths) -> String {
    let quote = |value: &str, command_line: bool| {
        let mut out = String::from("\"");
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '%' => out.push_str("%%"),
                '$' if command_line => out.push_str("$$"),
                '\n' | '\r' => out.push(' '),
                other => out.push(other),
            }
        }
        out.push('"');
        out
    };
    // 기본 묶음이면 인자를 붙이지 않는다(macOS 유닛과 같은 규칙).
    let ports = paths.omp_ports();
    let bind = if ports.is_default() { String::new() } else { format!(" {}", quote(&format!("--bind=127.0.0.1:{}", ports.broker), true)) };
    format!(
        "[Unit]\nDescription=Ojak omp auth broker\n\n[Service]\nType=simple\nExecStart={} \"auth-broker\" \"serve\"{}\nRestart=always\nRestartSec=2\nEnvironment={}\nEnvironment={}\n\n[Install]\nWantedBy=default.target\n",
        quote(&omp.to_string_lossy(), true),
        bind,
        quote(&format!("HOME={}", home.display()), false),
        quote(&format!("AAM_HOME={}", paths.home.display()), false),
    )
}

#[cfg(target_os = "macos")]
fn agent_plist(paths: &Paths) -> Result<String, ApiError> {
    let omp = require_executable(&native_omp())?;
    // 기본 묶음이면 인자를 붙이지 않는다. 이전 판이 만든 plist와 내용이 같아야 앱 소유로 인정해 그대로 둔다.
    let ports = paths.omp_ports();
    let bind = if ports.is_default() { String::new() } else { format!("<string>--bind=127.0.0.1:{}</string>", ports.broker) };
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n<key>Label</key><string>{AGENT_LABEL}</string>\n<key>ProgramArguments</key><array><string>{}</string><string>auth-broker</string><string>serve</string>{}</array>\n<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>\n<key>ProcessType</key><string>Standard</string>\n<key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string><key>AAM_HOME</key><string>{}</string></dict>\n</dict></plist>\n",
        xml_escape(&omp.to_string_lossy()),
        bind,
        xml_escape(&home()?.to_string_lossy()),
        xml_escape(&paths.home.to_string_lossy()),
    ))
}

#[cfg(unix)]
fn agent_receipt_path(paths: &Paths) -> PathBuf { paths.home.join("omp-broker-agent.json") }

#[cfg(unix)]
fn load_agent_receipt(paths: &Paths) -> Option<AgentReceipt> { serde_json::from_slice(&fs::read(agent_receipt_path(paths)).ok()?).ok() }

#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum AgentDisposition { Absent, Owned, Foreign }

/// plist가 앱 소유인지. 앱이 만드는 내용과 같거나, 소유 기록의 digest와 같을 때만 소유로 본다.
#[cfg(unix)]
fn agent_disposition(installed: Option<&str>, generated: Option<&str>, recorded_digest: Option<&str>) -> AgentDisposition {
    let Some(text) = installed else { return AgentDisposition::Absent };
    if generated == Some(text) || recorded_digest == Some(digest(text.as_bytes()).as_str()) { AgentDisposition::Owned } else { AgentDisposition::Foreign }
}

/// 앱이 만든 broker LaunchAgent가 예전 우선순위로 남아 있는지.
#[cfg(target_os = "macos")]
fn agent_stale(paths: &Paths) -> bool {
    let recorded = load_agent_receipt(paths).map(|receipt| receipt.plist_digest);
    agent_plist_path().ok().and_then(|path| fs::read_to_string(path).ok()).is_some_and(|installed| {
        aam_launcher::install::standard_priority(&installed).is_some()
            && agent_disposition(Some(&installed), None, recorded.as_deref()) == AgentDisposition::Owned
    })
}

/// 예전 우선순위의 broker를 다시 등록한다. 로그인·omp 설정은 바꾸지 않는다.
#[cfg(target_os = "macos")]
pub(crate) fn refresh_agent(paths: &Paths) -> Result<(), ApiError> {
    if agent_stale(paths) { ensure_broker(paths) } else { Ok(()) }
}

/// LaunchAgent를 내리고 등록이 사라질 때까지 기다린다. bootout은 비동기라 기다려야 다음 bootstrap이 성공한다.
#[cfg(target_os = "macos")]
fn boot_out_agent() {
    let _ = launchctl(&["bootout".into(), agent_target()]);
    for _ in 0..50 {
        if !launchctl(&["print".into(), agent_target()]).unwrap_or(false) { break; }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Linux: 유닛을 멈추고 등록을 해제한다. `stop`은 끝날 때까지 기다린다.
#[cfg(target_os = "linux")]
fn boot_out_agent() {
    let _ = crate::install::systemd_user(&["stop", "aam-omp-broker.service"]);
    let _ = crate::install::systemd_user(&["disable", "aam-omp-broker.service"]);
}

/// 기존 로그인을 유지한 채 broker를 준비한다. 계정 복사·재로그인은 하지 않는다.
/// 앱이 만들지 않은 LaunchAgent는 내리거나 지우지 않는다.
#[cfg(unix)]
fn ensure_broker(paths: &Paths) -> Result<(), ApiError> {
    let plist_path = agent_plist_path()?;
    let contents = agent_plist(paths)?;
    if fs::symlink_metadata(&plist_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(ApiError::new("BROKER_AGENT_CONFLICT", "broker LaunchAgent 파일이 symlink라 변경하지 않습니다."));
    }
    let installed = fs::read_to_string(&plist_path).ok();
    // 소유 기록이 있거나, 내용이 앱이 생성하는 것과 정확히 같으면 앱 소유로 본다.
    let recorded = load_agent_receipt(paths).map(|receipt| receipt.plist_digest);
    if agent_disposition(installed.as_deref(), Some(contents.as_str()), recorded.as_deref()) == AgentDisposition::Foreign {
        return Err(ApiError::new("BROKER_AGENT_CONFLICT", "앱 소유가 아닌 broker LaunchAgent가 이미 있어 변경하지 않습니다. 해당 LaunchAgent를 직접 정리한 뒤 다시 시도해 주세요."));
    }
    let created = installed.is_none();
    if installed.as_deref() != Some(contents.as_str()) || load_agent_receipt(paths).is_none() {
        if let Some(parent) = plist_path.parent() {
            fs::create_dir_all(parent).map_err(|_| ApiError::new("BROKER_AGENT_FAILED", "LaunchAgents 폴더를 만들지 못했습니다."))?;
        }
        if installed.is_some() {
            boot_out_agent();
        }
        atomic_write(&plist_path, contents.as_bytes())?;
        fs::create_dir_all(&paths.home).map_err(|_| ApiError::new("BROKER_STATE_FAILED", "broker 상태 폴더를 만들지 못했습니다."))?;
        let receipt = AgentReceipt { plist_digest: digest(contents.as_bytes()) };
        let bytes = serde_json::to_vec(&receipt).map_err(|_| ApiError::new("BROKER_STATE_FAILED", "broker LaunchAgent 소유 기록을 만들지 못했습니다."))?;
        fs::write(agent_receipt_path(paths), bytes).map_err(|_| ApiError::new("BROKER_STATE_FAILED", "broker LaunchAgent 소유 기록을 쓰지 못했습니다."))?;
    }
    if !agent_loaded()? {
        let mut bootstrapped = false;
        for _ in 0..30 {
            if agent_bootstrap(&plist_path)? {
                bootstrapped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        if !bootstrapped {
            return Err(ApiError::new("BROKER_AGENT_FAILED", "broker LaunchAgent 등록에 실패했습니다. 기존 설정은 그대로 두었습니다."));
        }
    }
    let started = Instant::now();
    let mut announced = false;
    let mut noted = 0u64;
    for _ in 0..100 {
        if authenticated_snapshot().is_ok() { return Ok(()); }
        if !announced {
            cli_progress("omp broker를 기다리는 중…");
            announced = true;
        }
        let elapsed = started.elapsed().as_secs();
        if elapsed >= 5 && elapsed / 5 > noted {
            noted = elapsed / 5;
            cli_progress(&format!("omp broker를 기다리는 중… {elapsed}초"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // 이번 호출이 새로 만든 agent만 정리한다. 기존 agent는 보존한다.
    if created {
        boot_out_agent();
        let _ = fs::remove_file(&plist_path);
        let _ = fs::remove_file(agent_receipt_path(paths));
    }
    Err(ApiError::new("BROKER_NOT_READY", "OMP auth broker가 인증 조회 가능 상태가 되지 못했습니다."))
}

#[cfg(windows)]
fn ensure_broker(paths: &Paths) -> Result<(), ApiError> {
    windows::ensure(paths)
}

/// omp 연결을 처음 켤 때 이 사용자의 포트 묶음을 정한다. 이미 정했으면 그대로다.
/// 이 사용자가 이미 기본 포트로 연결돼 있으면(이전 판에서 올라온 설치) 기본 묶음을 그대로 적는다.
/// 그렇지 않고 기본 포트를 다른 OS 사용자가 쓰고 있으면 빈 묶음을 고른다.
pub(crate) fn assign_ports(paths: &Paths) -> Result<aam_protocol::ports::OmpPorts, ApiError> {
    let failed = |_| ApiError::new("PORTS_UNAVAILABLE", "omp 연결에 쓸 포트를 정하지 못했어요. 다른 사용자가 포트를 모두 쓰고 있는지 확인해 주세요.");
    let mine = load_receipt(paths).is_some() || paths.bridge_settings().is_file();
    aam_protocol::ports::assign(&paths.home, mine).map_err(failed)
}

pub fn connect(paths: &Paths) -> Result<Status, ApiError> {
    assign_ports(paths)?;
    let (path, current) = read_config()?;
    let existing = connected_block(&current)?;
    if has_top_level_auth(&current) && existing.is_none() { return Err(ApiError::new("CONFIG_CONFLICT", "기존 OMP auth 설정이 있어 자동으로 중첩하지 않습니다.")); }
    let owned = load_receipt(paths).is_some();
    if existing.is_some() && !owned {
        return Err(ApiError::new("CONFIG_CONFLICT", "AAM 연결 소유권 기록이 없어 기존 설정을 교체하지 않습니다."));
    }
    // OMP가 설정을 재작성해 마커가 사라졌어도 값이 우리 것이면 그대로 인정한다. 다시 쓰지 않는다.
    if managed_block(&current)?.is_none() && applied_block(&current).is_some() && owned {
        ensure_broker(paths)?;
        save_receipt(paths, &Receipt { applied_digest: digest(current.as_bytes()) })?;
        return status(paths);
    }
    if let Some(receipt) = load_receipt(paths) {
        if existing.is_some() && receipt.applied_digest != digest(current.as_bytes()) {
            return Err(ApiError::new("CONFIG_CONFLICT", "AAM 관리 설정이 연결 후 변경되어 자동 교체하지 않습니다."));
        }
    }
    ensure_broker(paths)?;
    let managed = format!("{CONFIG_BEGIN}\nauth:\n  broker:\n    url: {}\n{CONFIG_END}", broker_url());
    let next = match existing {
        Some((start, end)) => format!("{}{}{}", &current[..start], managed, &current[end..]),
        None if current.is_empty() => format!("{managed}\n"),
        None => format!("{}\n\n{managed}\n", current),
    };
    atomic_write(&path, next.as_bytes())?;
    save_receipt(paths, &Receipt { applied_digest: digest(next.as_bytes()) })?;
    status(paths)
}

/// 연결 해제 뒤 앱이 만든 broker LaunchAgent를 내리고 지운다. 사람에게 알릴 말이 있으면 돌려준다.
/// 소유 기록의 digest나 앱이 만드는 내용과 같은 plist만 지운다. 바뀐 파일·symlink·소유 기록 없는 파일은 그대로 둔다.
#[cfg(unix)]
fn retire_agent(plist_path: &Path, receipt_path: &Path, generated: Option<&str>, recorded: Option<&str>, bootout: &mut dyn FnMut()) -> Option<String> {
    if fs::symlink_metadata(plist_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Some("broker LaunchAgent 파일이 바로가기라 그대로 뒀어요. 필요 없다면 직접 정리해 주세요.".into());
    }
    let installed = fs::read_to_string(plist_path).ok();
    match agent_disposition(installed.as_deref(), generated, recorded) {
        AgentDisposition::Absent => None,
        AgentDisposition::Foreign => Some("앱이 만들지 않았거나 만든 뒤 바뀐 broker LaunchAgent(ai.aam.omp-broker)는 그대로 뒀어요. 필요 없다면 직접 정리해 주세요.".into()),
        AgentDisposition::Owned => {
            bootout();
            if fs::remove_file(plist_path).is_err() {
                return Some("broker LaunchAgent 파일을 지우지 못해 소유 기록을 남겨 뒀어요. 다시 해제하면 이어서 정리해요.".into());
            }
            let _ = fs::remove_file(receipt_path);
            None
        }
    }
}

/// 연결 해제 뒤 broker LaunchAgent 정리. macOS에서만 한다. Windows는 서비스가 감독 기록을 따라가므로 그대로 둔다.
#[cfg(unix)]
fn retire_broker_agent(paths: &Paths) {
    let Ok(plist_path) = agent_plist_path() else { return };
    let generated = agent_plist(paths).ok();
    let recorded = load_agent_receipt(paths).map(|receipt| receipt.plist_digest);
    if let Some(notice) = retire_agent(&plist_path, &agent_receipt_path(paths), generated.as_deref(), recorded.as_deref(), &mut boot_out_agent) {
        let _ = writeln!(std::io::stderr(), "{notice}");
    }
}

#[cfg(windows)]
fn retire_broker_agent(_paths: &Paths) {}

pub fn disconnect(paths: &Paths) -> Result<Status, ApiError> {
    let (path, current) = read_config()?;
    // 설정은 이미 풀렸어도(이전 해제가 에이전트 정리 전에 멈췄을 수 있다) 앱이 만든 agent는 남기지 않는다.
    let Some((start, end)) = connected_block(&current)? else { retire_broker_agent(paths); return status(paths); };
    let receipt = load_receipt(paths).ok_or_else(|| ApiError::new("CONFIG_CONFLICT", "AAM 연결 소유권 기록이 없어 설정을 변경하지 않습니다."))?;
    // 마커가 남아 있으면 적용 당시와 동일해야 한다. 마커가 사라진 경우는 우리가 적용한 값 자체를 근거로 삼는다.
    if managed_block(&current)?.is_some() && receipt.applied_digest != digest(current.as_bytes()) {
        return Err(ApiError::new("CONFIG_CONFLICT", "OMP 설정이 연결 후 변경되어 자동 제거하지 않습니다."));
    }
    atomic_write(&path, without_block(&current, (start, end)).as_bytes())?;
    let _ = fs::remove_file(receipt_path(paths));
    retire_broker_agent(paths);
    status(paths)
}

/// Ojak 로그인을 끈다. 끈 자격 증명은 omp가 더 쓰지 않고 snapshot에도 나오지 않는다. 비밀은 읽거나 남기지 않는다.
pub(crate) fn disable_credential(id: u64, cause: &str) -> Result<(), ApiError> {
    let body = serde_json::json!({ "cause": cause }).to_string();
    broker_request("POST", &format!("/v1/credential/{id}/disable"), Some(&body)).map(|_| ())
}

/// broker snapshot 원문(JSON). 호출자는 필요한 필드만 읽고 저장하지 않는다.
pub(crate) fn snapshot_json() -> Result<serde_json::Value, ApiError> {
    let body = broker_request("GET", "/v1/snapshot", None)?;
    serde_json::from_slice(&body).map_err(|_| ApiError::new("BROKER_PROTOCOL_MISMATCH", "OMP broker snapshot을 해석하지 못했습니다."))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 시험은 `AAM_HOME`을 건드리지 않으므로 기본 묶음의 주소다.
    const BROKER_URL: &str = "http://127.0.0.1:8765";
    #[test] fn duplicate_markers_are_rejected() { let text = format!("{CONFIG_BEGIN}{CONFIG_END}{CONFIG_BEGIN}{CONFIG_END}"); assert!(managed_block(text.as_str()).is_err()); }
    #[test] fn malformed_markers_are_rejected() { assert!(managed_block(CONFIG_BEGIN).is_err()); }
    #[test] fn same_provider_accounts_are_counted_separately() {
        let body = r#"{"credentials":[{"id":1,"provider":"anthropic"},{"id":2,"provider":"anthropic"},{"id":3,"provider":"zai"}]}"#;
        let snapshot = parse_snapshot(body).unwrap();
        assert_eq!(snapshot.accounts, 3);
        assert_eq!(snapshot.providers, vec!["anthropic".to_string(), "zai".to_string()]);
    }
    #[test] fn json_split_across_chunks_is_decoded() {
        let body = b"14\r\n{\x22credentials\x22:[{\x22pr\r\n3d\r\novider\x22:\x22anthropic\x22,\x22id\x22:1},{\x22provider\x22:\x22anthropic\x22,\x22id\x22:2}]}\r\n0\r\n\r\n";
        let decoded = decode_body(body, true).unwrap();
        assert_eq!(decoded, b"{\x22credentials\x22:[{\x22provider\x22:\x22anthropic\x22,\x22id\x22:1},{\x22provider\x22:\x22anthropic\x22,\x22id\x22:2}]}");
        assert_eq!(parse_snapshot(std::str::from_utf8(&decoded).unwrap()).unwrap().accounts, 2);
    }
    #[test] fn chunk_split_inside_multibyte_character_is_decoded() {
        let body = b"39\r\n{\x22credentials\x22:[{\x22provider\x22:\x22anthropic\x22,\x22id\x22:1,\x22email\x22:\x22\xed\r\nf\r\n\x95\x9c\xea\xb8\x80\xec\x9d\xb4\xeb\xa6\x84\x22}]}\r\n0\r\n\r\n";
        let decoded = decode_body(body, true).unwrap();
        assert_eq!(decoded, b"{\x22credentials\x22:[{\x22provider\x22:\x22anthropic\x22,\x22id\x22:1,\x22email\x22:\x22\xed\x95\x9c\xea\xb8\x80\xec\x9d\xb4\xeb\xa6\x84\x22}]}");
        let snapshot = parse_snapshot(std::str::from_utf8(&decoded).unwrap()).unwrap();
        assert_eq!(snapshot.accounts, 1);
    }
    #[test] fn empty_snapshot_reports_no_accounts() {
        let snapshot = parse_snapshot(r#"{"credentials":[]}"#).unwrap();
        assert_eq!(snapshot.accounts, 0);
        assert!(snapshot.providers.is_empty());
    }
    #[test] fn rewritten_config_is_recognized() {
        // OMP가 설정을 재작성하면 주석 마커가 사라진다. 값이 남아 있으면 연결로 인정해야 한다.
        let text = format!("theme: dark\nauth:\n  broker:\n    url: {BROKER_URL}\n");
        let (start, end) = connected_block(&text).unwrap().unwrap();
        assert_eq!(&text[start..end], format!("auth:\n  broker:\n    url: {BROKER_URL}\n"));
        assert!(managed_block(&text).unwrap().is_none());
    }
    #[test] fn foreign_broker_url_is_not_recognized() {
        let text = "auth:\n  broker:\n    url: http://127.0.0.1:9999\n";
        assert!(connected_block(text).unwrap().is_none());
    }
    /// 해제는 `auth.broker`만 지운다. 사용자가 넣은 다른 `auth` 값은 `broker` 앞에 있든 뒤에 있든 부모 `auth:`와 함께 남는다.
    #[test] fn disconnect_keeps_other_auth_settings_on_either_side_of_the_broker() {
        let kept = "theme: dark\nauth:\n  unpausedProviders:\n    - google-antigravity\nother: 1\n";
        let after = format!("theme: dark\nauth:\n  broker:\n    url: {BROKER_URL}\n  unpausedProviders:\n    - google-antigravity\nother: 1\n");
        let before = format!("theme: dark\nauth:\n  unpausedProviders:\n    - google-antigravity\n  broker:\n    url: {BROKER_URL}\nother: 1\n");
        let at_end = format!("theme: dark\nauth:\n  unpausedProviders:\n    - google-antigravity\n  broker:\n    url: {BROKER_URL}");
        for (text, expected) in [(after.as_str(), kept), (before.as_str(), kept), (at_end.as_str(), "theme: dark\nauth:\n  unpausedProviders:\n    - google-antigravity\n")] {
            let range = connected_block(text).unwrap().expect(text);
            assert_eq!(without_block(text, range), expected, "{text}");
        }
        // 다른 값이 없으면 빈 `auth:`를 남기지 않는다.
        let alone = format!("theme: dark\nauth:\n  broker:\n    url: {BROKER_URL}\nother: 1\n");
        assert_eq!(without_block(&alone, connected_block(&alone).unwrap().unwrap()), "theme: dark\nother: 1\n");
    }
    #[test] fn a_broker_with_extra_settings_or_a_nested_auth_is_not_ours() {
        let extra = format!("auth:\n  broker:\n    url: {BROKER_URL}\n    token: file\n");
        assert!(connected_block(&extra).unwrap().is_none());
        let nested = format!("providers:\n  auth:\n    broker:\n      url: {BROKER_URL}\n");
        assert!(connected_block(&nested).unwrap().is_none());
    }
    #[test] fn nested_auth_key_is_not_top_level() { assert!(!has_top_level_auth("providers:\n  auth:\n")); assert!(has_top_level_auth("auth:\n  broker:\n")); }
    #[cfg(unix)]
    #[test]
    fn config_write_preserves_mode_and_refuses_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aam-broker-{}", aam_protocol::new_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yml");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
        let link = dir.join("link.yml");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(atomic_write(&link, b"nope").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
        let created = dir.join("fresh.yml");
        atomic_write(&created, b"fresh").unwrap();
        assert_eq!(fs::metadata(&created).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn omp_binary_must_be_absolute_and_executable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aam-omp-{}", aam_protocol::new_id()));
        fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("omp");
        fs::write(&bin, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(require_executable(&bin).unwrap(), bin);
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(require_executable(&bin).unwrap_err().code, "BROKER_RUNTIME_UNVERIFIED");
        assert!(require_executable(Path::new("omp")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

}

#[cfg(all(test, target_os = "linux"))]
mod linux_unit_tests {
    use super::*;

    #[test]
    fn broker_unit_runs_the_native_omp_broker_with_a_quoted_fixed_environment() {
        let dir = PathBuf::from("/home/a/.local/share/AI Account Manager");
        let paths = Paths { home: dir.clone(), socket: dir.join("run/x.sock"), database: dir.join("state.sqlite3"), profiles: dir.join("profiles") };
        let text = linux_unit(Path::new("/home/a/.local/bin/omp"), Path::new("/home/a"), &paths);
        assert!(text.contains("ExecStart=\"/home/a/.local/bin/omp\" \"auth-broker\" \"serve\"\n"), "{text}");
        assert!(text.contains("Environment=\"HOME=/home/a\"\n") && text.contains("Environment=\"AAM_HOME=/home/a/.local/share/AI Account Manager\"\n"));
        assert!(text.contains("Restart=always") && text.contains("WantedBy=default.target"));
    }
}

#[cfg(all(test, unix))]
mod agent_tests {
    use super::*;
    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aam-agent-{}", aam_protocol::new_id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn ownership_needs_generated_content_or_recorded_digest() {
        let text = "<plist>mine</plist>";
        let recorded = digest(text.as_bytes());
        assert_eq!(agent_disposition(None, Some(text), Some(recorded.as_str())), AgentDisposition::Absent);
        assert_eq!(agent_disposition(Some(text), Some(text), None), AgentDisposition::Owned);
        assert_eq!(agent_disposition(Some(text), None, Some(recorded.as_str())), AgentDisposition::Owned);
        assert_eq!(agent_disposition(Some("<plist>edited</plist>"), Some(text), Some(recorded.as_str())), AgentDisposition::Foreign);
        assert_eq!(agent_disposition(Some(text), None, None), AgentDisposition::Foreign);
    }
    #[test]
    fn foreign_agent_is_left_alone_and_reported() {
        let dir = dir();
        let (plist, receipt) = (dir.join("agent.plist"), dir.join("receipt.json"));
        fs::write(&plist, "<plist>user's</plist>").unwrap();
        fs::write(&receipt, "{}").unwrap();
        let mut booted = false;
        let notice = retire_agent(&plist, &receipt, Some("<plist>mine</plist>"), Some(digest(b"<plist>mine</plist>").as_str()), &mut || booted = true);
        assert!(notice.is_some());
        assert!(!booted);
        assert!(plist.exists() && receipt.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn owned_agent_is_booted_out_and_removed_with_its_receipt() {
        let dir = dir();
        let (plist, receipt) = (dir.join("agent.plist"), dir.join("receipt.json"));
        let text = "<plist>mine</plist>";
        fs::write(&plist, text).unwrap();
        fs::write(&receipt, "{}").unwrap();
        let mut booted = false;
        assert!(retire_agent(&plist, &receipt, None, Some(digest(text.as_bytes()).as_str()), &mut || booted = true).is_none());
        assert!(booted);
        assert!(!plist.exists() && !receipt.exists());
        // 이미 없으면 아무것도 하지 않는다.
        booted = false;
        assert!(retire_agent(&plist, &receipt, None, None, &mut || booted = true).is_none());
        assert!(!booted);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn symlinked_agent_is_never_followed() {
        let dir = dir();
        let (target, link, receipt) = (dir.join("target.plist"), dir.join("link.plist"), dir.join("receipt.json"));
        fs::write(&target, "<plist>mine</plist>").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut booted = false;
        assert!(retire_agent(&link, &receipt, Some("<plist>mine</plist>"), None, &mut || booted = true).is_some());
        assert!(!booted && target.exists() && link.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
