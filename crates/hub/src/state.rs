//! `hub-devices.json`: 등록된 기기와 아직 쓰지 않은 페어링 코드. 키와 코드는 sha256만 저장해요.
//!
//! 쓰기는 같은 프로세스 mutex와 파일 잠금(`hub-devices.lock`)으로 막고, 항상 읽은 뒤 고쳐서
//! 임시 파일에 쓰고 바꿔치기해요. 그래서 실행 중인 `serve`와 `pair`·`revoke`가 서로의 변경을 잃지 않아요.

use aam_protocol::{secure, ApiError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const CODE_TTL_MS: i64 = 10 * 60 * 1000;
pub const CODE_LENGTH: usize = 10;
pub const NAME_LIMIT: usize = 60;
const SEEN_INTERVAL_MS: i64 = 60_000;
const PENDING_LIMIT: usize = 20;
const STATE_FILE: &str = "hub-devices.json";
const LOCK_FILE: &str = "hub-devices.lock";
const HUB_FILE: &str = "hub.json";
/// 헷갈리는 글자(0 O 1 I)를 뺀 32자.
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

fn error(code: &str, message: &str) -> ApiError {
    ApiError::new(code, message)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pending {
    code_sha256: String,
    expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    id: String,
    name: String,
    key_sha256: String,
    created_at: i64,
    last_seen_at: Option<i64>,
    revoked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct State {
    version: u32,
    #[serde(default)]
    pending: Vec<Pending>,
    #[serde(default)]
    devices: Vec<Device>,
}

impl Default for State {
    fn default() -> Self {
        Self { version: 1, pending: Vec::new(), devices: Vec::new() }
    }
}

/// 화면·JSON에 내보내는 기기 정보. 키 해시는 담지 않아요.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_seen_at: Option<i64>,
    pub revoked: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Auth {
    Device(String),
    Revoked(String),
    Unknown,
}

pub struct Store {
    home: PathBuf,
    guard: Mutex<()>,
}

pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn constant_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.bytes().zip(right.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// 페어링 코드에서 구분선·공백을 빼고 대문자로 맞춰요. 형식이 틀리면 `None`.
pub fn normalize_code(input: &str) -> Option<String> {
    let code: String = input.chars().filter(|ch| !ch.is_whitespace() && *ch != '-').collect::<String>().to_ascii_uppercase();
    (code.len() == CODE_LENGTH && code.chars().all(|ch| ch.is_ascii_alphanumeric())).then_some(code)
}

/// 기기 이름은 1~60자, 제어 문자 없이. 앞뒤 공백은 지워요.
pub fn validate_name(input: &str) -> Option<String> {
    let name = input.trim();
    (!name.is_empty() && name.chars().count() <= NAME_LIMIT && !name.chars().any(char::is_control)).then(|| name.to_string())
}

fn new_code() -> String {
    let uuid = uuid::Uuid::new_v4();
    // UUID v4의 6번째·8번째 바이트에는 고정 비트가 있어 코드에 쓰지 않아요.
    uuid.as_bytes()
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != 6 && *index != 8)
        .take(CODE_LENGTH)
        .map(|(_, byte)| ALPHABET[(byte & 31) as usize] as char)
        .collect()
}

fn group_code(code: &str) -> String {
    format!("{}-{}", &code[..CODE_LENGTH / 2], &code[CODE_LENGTH / 2..])
}

fn new_key() -> String {
    let first = uuid::Uuid::new_v4();
    let second = uuid::Uuid::new_v4();
    first.as_bytes().iter().chain(second.as_bytes()).map(|byte| format!("{byte:02x}")).collect()
}

fn new_id(taken: &[Device]) -> String {
    loop {
        let id: String = uuid::Uuid::new_v4().simple().to_string().chars().take(8).collect();
        if !taken.iter().any(|device| device.id == id) {
            return id;
        }
    }
}

/// 임시 파일에 현재 사용자 전용으로 쓴 뒤 바꿔치기해요.
fn atomic_write(home: &Path, file: &str, text: &str) -> std::io::Result<()> {
    if !home.exists() {
        secure::restrict_dir(home)?;
    }
    let temp = home.join(format!("{file}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&temp);
    let result = (|| {
        let mut handle = secure::private_options(fs::OpenOptions::new().write(true).create_new(true)).open(&temp)?;
        handle.write_all(text.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        secure::restrict_file(&temp)?;
        fs::rename(&temp, home.join(file))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// `aam-hub setup`이 적는 공개 주소와 Cloudflare Access 서비스 토큰(`hub.json`, 사용자 전용).
/// `pair`가 초대 문자열을 만들 때만 읽어요. 서비스 토큰이 들어 있어 `Debug`를 두지 않아요.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubConfig {
    version: u32,
    pub url: String,
    pub access_client_id: String,
    pub access_client_secret: String,
}

impl HubConfig {
    pub fn new(url: String, access_client_id: String, access_client_secret: String) -> Self {
        Self { version: 1, url, access_client_id, access_client_secret }
    }
}

pub fn write_hub_config(home: &Path, config: &HubConfig) -> Result<(), ApiError> {
    let failed = || error("HUB_STATE_WRITE_FAILED", "hub.json을 쓰지 못했어요. 앱 폴더 권한을 확인해 주세요.");
    let text = serde_json::to_string(config).map_err(|_| failed())?;
    atomic_write(home, HUB_FILE, &text).map_err(|_| failed())
}

/// `setup`을 하지 않았거나 내용이 맞지 않으면 오류예요.
pub fn read_hub_config(home: &Path) -> Result<HubConfig, ApiError> {
    let missing = || error("HUB_NOT_SET_UP", "허브 주소와 서비스 토큰이 없어요. 먼저 aam-hub setup --url <주소> --access-client-id <ID>를 실행해 주세요.");
    let text = fs::read_to_string(home.join(HUB_FILE)).map_err(|_| missing())?;
    let config: HubConfig = serde_json::from_str(&text).map_err(|_| missing())?;
    let valid = config.version == 1
        && aam_protocol::hub::normalize_url(&config.url).as_deref() == Some(config.url.as_str())
        && aam_protocol::hub::access_value(&config.access_client_id)
        && aam_protocol::hub::access_value(&config.access_client_secret);
    valid.then_some(config).ok_or_else(missing)
}

#[cfg(unix)]
struct FileLock(#[allow(dead_code)] fs::File);
#[cfg(not(unix))]
struct FileLock;

#[cfg(unix)]
fn lock_file(path: &Path) -> std::io::Result<FileLock> {
    use std::os::unix::io::AsRawFd;
    let file = secure::private_options(fs::OpenOptions::new().write(true).create(true).truncate(false)).open(path)?;
    // SAFETY: 열린 파일의 유효한 fd를 넘겨요. 파일을 닫으면 잠금도 풀려요.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(FileLock(file))
}
#[cfg(not(unix))]
fn lock_file(_path: &Path) -> std::io::Result<FileLock> {
    Ok(FileLock)
}

impl Store {
    pub fn new(home: &Path) -> Self {
        Self { home: home.to_path_buf(), guard: Mutex::new(()) }
    }

    fn path(&self) -> PathBuf {
        self.home.join(STATE_FILE)
    }

    fn read(&self) -> Result<State, ApiError> {
        let unreadable = || error("HUB_STATE_UNREADABLE", "hub-devices.json을 읽지 못했어요. 앱 폴더 권한과 파일 내용을 확인해 주세요.");
        let text = match fs::read_to_string(self.path()) {
            Ok(text) => text,
            Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return Ok(State::default()),
            Err(_) => return Err(unreadable()),
        };
        let state: State = serde_json::from_str(&text).map_err(|_| unreadable())?;
        if state.version != 1 {
            return Err(unreadable());
        }
        Ok(state)
    }

    fn write(&self, state: &State) -> Result<(), ApiError> {
        let failed = || error("HUB_STATE_WRITE_FAILED", "hub-devices.json을 쓰지 못했어요. 앱 폴더 권한을 확인해 주세요.");
        let text = serde_json::to_string_pretty(state).map_err(|_| failed())?;
        atomic_write(&self.home, STATE_FILE, &text).map_err(|_| failed())
    }

    /// 잠그고, 읽고, 고치고, 바뀌었으면 쓴다. `change`가 `(결과, 바뀜)`을 돌려줘요.
    fn mutate<T>(&self, change: impl FnOnce(&mut State) -> Result<(T, bool), ApiError>) -> Result<T, ApiError> {
        let _guard = self.guard.lock().unwrap_or_else(|e| e.into_inner());
        if !self.home.exists() {
            secure::restrict_dir(&self.home).map_err(|_| error("HUB_STATE_WRITE_FAILED", "앱 폴더를 만들지 못했어요. 폴더 권한을 확인해 주세요."))?;
        }
        let _file = lock_file(&self.home.join(LOCK_FILE)).map_err(|_| error("HUB_STATE_WRITE_FAILED", "hub-devices.json을 잠그지 못했어요. 앱 폴더 권한을 확인해 주세요."))?;
        let mut state = self.read()?;
        let (value, changed) = change(&mut state)?;
        if changed {
            self.write(&state)?;
        }
        Ok(value)
    }

    /// 새 페어링 코드를 만들어 해시와 만료 시각만 저장하고, 코드는 `ABCDE-FGHJK` 모양으로 돌려줘요.
    pub fn create_code(&self, now: i64) -> Result<String, ApiError> {
        let code = new_code();
        let hash = sha256_hex(&code);
        self.mutate(|state| {
            state.pending.retain(|pending| pending.expires_at > now);
            state.pending.push(Pending { code_sha256: hash, expires_at: now + CODE_TTL_MS });
            if state.pending.len() > PENDING_LIMIT {
                let excess = state.pending.len() - PENDING_LIMIT;
                state.pending.drain(..excess);
            }
            Ok(((), true))
        })?;
        Ok(group_code(&code))
    }

    /// 맞는 1회용 코드를 쓰고 기기를 등록해요. 코드가 없거나 만료됐거나 이미 쓴 것이면 `None`.
    pub fn redeem(&self, code: &str, name: &str, now: i64) -> Result<Option<(String, String)>, ApiError> {
        let hash = sha256_hex(code);
        self.mutate(|state| {
            let before = state.pending.len();
            state.pending.retain(|pending| pending.expires_at > now);
            let mut matched = None;
            for (index, pending) in state.pending.iter().enumerate() {
                if constant_eq(&pending.code_sha256, &hash) {
                    matched = Some(index);
                }
            }
            let Some(index) = matched else { return Ok((None, state.pending.len() != before)) };
            state.pending.remove(index);
            let key = new_key();
            let id = new_id(&state.devices);
            state.devices.push(Device { id: id.clone(), name: name.to_string(), key_sha256: sha256_hex(&key), created_at: now, last_seen_at: None, revoked: false });
            Ok((Some((id, key)), true))
        })
    }

    /// 기기 키를 확인해요. 요청마다 파일을 다시 읽어서 폐기가 곧바로 적용돼요.
    pub fn authenticate(&self, key: &str, now: i64) -> Result<Auth, ApiError> {
        let hash = sha256_hex(key);
        let state = self.read()?;
        let mut found: Option<&Device> = None;
        for device in &state.devices {
            if constant_eq(&device.key_sha256, &hash) {
                found = Some(device);
            }
        }
        let Some(device) = found else { return Ok(Auth::Unknown) };
        if device.revoked {
            return Ok(Auth::Revoked(device.id.clone()));
        }
        if device.last_seen_at.is_none_or(|seen| now - seen >= SEEN_INTERVAL_MS) {
            let id = device.id.clone();
            // 마지막 사용 시각은 참고용이라 쓰기에 실패해도 요청은 막지 않아요.
            let _ = self.mutate(|state| {
                let target = state.devices.iter_mut().find(|device| device.id == id && !device.revoked);
                Ok(match target {
                    Some(device) if device.last_seen_at.is_none_or(|seen| now - seen >= SEEN_INTERVAL_MS) => {
                        device.last_seen_at = Some(now);
                        ((), true)
                    }
                    _ => ((), false),
                })
            });
        }
        Ok(Auth::Device(device.id.clone()))
    }

    pub fn devices(&self) -> Result<Vec<DeviceInfo>, ApiError> {
        Ok(self
            .read()?
            .devices
            .into_iter()
            .map(|device| DeviceInfo { id: device.id, name: device.name, created_at: device.created_at, last_seen_at: device.last_seen_at, revoked: device.revoked })
            .collect())
    }

    /// 기기를 폐기해요. 이미 폐기됐으면 `false`, 없는 기기면 오류예요.
    pub fn revoke(&self, id: &str) -> Result<bool, ApiError> {
        let id = id.trim().to_ascii_lowercase();
        self.mutate(|state| {
            let Some(device) = state.devices.iter_mut().find(|device| device.id == id) else {
                return Err(error("HUB_DEVICE_NOT_FOUND", "그 기기 번호를 찾지 못했어요. aam-hub devices로 번호를 확인해 주세요."));
            };
            if device.revoked {
                return Ok((false, false));
            }
            device.revoked = true;
            Ok((true, true))
        })
    }
}

#[cfg(test)]
pub(crate) struct TempHome(pub PathBuf);
#[cfg(test)]
impl TempHome {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!("aam-hub-test-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
#[cfg(test)]
impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_uses_unambiguous_alphabet_and_groups() {
        for _ in 0..50 {
            let code = new_code();
            assert_eq!(code.len(), CODE_LENGTH);
            assert!(code.bytes().all(|byte| ALPHABET.contains(&byte)), "{code}");
            assert!(!code.contains(['0', 'O', '1', 'I']));
        }
        let home = TempHome::new();
        let grouped = Store::new(&home.0).create_code(1_000).unwrap();
        assert_eq!(grouped.len(), 11);
        assert_eq!(grouped.as_bytes()[5], b'-');
        assert_eq!(normalize_code(&grouped.to_ascii_lowercase()).unwrap(), grouped.replace('-', ""));
    }

    #[test]
    fn code_is_single_use_and_stored_only_as_hash() {
        let home = TempHome::new();
        let store = Store::new(&home.0);
        let grouped = store.create_code(1_000).unwrap();
        let code = normalize_code(&grouped).unwrap();
        let raw = fs::read_to_string(home.0.join(STATE_FILE)).unwrap();
        assert!(!raw.contains(&code), "코드 원문이 파일에 있어요");
        assert!(raw.contains(&sha256_hex(&code)));
        let (id, key) = store.redeem(&code, "맥북", 2_000).unwrap().expect("첫 사용은 통과");
        assert_eq!(id.len(), 8);
        assert_eq!(key.len(), 64);
        let raw = fs::read_to_string(home.0.join(STATE_FILE)).unwrap();
        assert!(!raw.contains(&key), "기기 키 원문이 파일에 있어요");
        assert!(store.redeem(&code, "또 다른", 3_000).unwrap().is_none(), "두 번째는 거절");
        assert_eq!(store.devices().unwrap().len(), 1);
    }

    #[test]
    fn code_expires_after_ten_minutes() {
        let home = TempHome::new();
        let store = Store::new(&home.0);
        let code = normalize_code(&store.create_code(1_000).unwrap()).unwrap();
        assert!(store.redeem(&code, "늦음", 1_000 + CODE_TTL_MS).unwrap().is_none());
        let code = normalize_code(&store.create_code(1_000).unwrap()).unwrap();
        assert!(store.redeem(&code, "제때", 1_000 + CODE_TTL_MS - 1).unwrap().is_some());
        assert!(store.redeem("AAAAAAAAAA", "엉터리", 2_000).unwrap().is_none());
    }

    #[test]
    fn authenticate_unknown_revoked_and_last_seen_throttle() {
        let home = TempHome::new();
        let store = Store::new(&home.0);
        let code = normalize_code(&store.create_code(0).unwrap()).unwrap();
        let (id, key) = store.redeem(&code, "기기", 10).unwrap().unwrap();
        assert_eq!(store.authenticate("nope", 20).unwrap(), Auth::Unknown);
        assert_eq!(store.authenticate(&key, 100_000).unwrap(), Auth::Device(id.clone()));
        assert_eq!(store.devices().unwrap()[0].last_seen_at, Some(100_000));
        // 1분 안에는 다시 쓰지 않아요.
        store.authenticate(&key, 100_000 + 59_999).unwrap();
        assert_eq!(store.devices().unwrap()[0].last_seen_at, Some(100_000));
        store.authenticate(&key, 100_000 + 60_000).unwrap();
        assert_eq!(store.devices().unwrap()[0].last_seen_at, Some(160_000));
        assert!(store.revoke(&id).unwrap());
        assert!(!store.revoke(&id).unwrap());
        assert_eq!(store.authenticate(&key, 999_999).unwrap(), Auth::Revoked(id));
        assert_eq!(store.revoke("deadbeef").unwrap_err().code, "HUB_DEVICE_NOT_FOUND");
        assert_eq!(store.devices().unwrap()[0].last_seen_at, Some(160_000), "폐기 뒤에는 갱신하지 않아요");
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_private_and_corrupt_state_is_never_overwritten() {
        use std::os::unix::fs::PermissionsExt;
        let home = TempHome::new();
        let store = Store::new(&home.0);
        store.create_code(0).unwrap();
        assert_eq!(fs::metadata(home.0.join(STATE_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        fs::write(home.0.join(STATE_FILE), "{깨짐").unwrap();
        assert_eq!(store.create_code(1).unwrap_err().code, "HUB_STATE_UNREADABLE");
        assert_eq!(fs::read_to_string(home.0.join(STATE_FILE)).unwrap(), "{깨짐");
    }

    #[test]
    fn hub_config_round_trips_privately_and_rejects_a_stale_or_edited_file() {
        let home = TempHome::new();
        assert_eq!(read_hub_config(&home.0).err().unwrap().code, "HUB_NOT_SET_UP");
        let config = HubConfig::new("https://hub.example.com".into(), "0a1b.access".into(), "cfast_Secret9".into());
        write_hub_config(&home.0, &config).unwrap();
        assert!(read_hub_config(&home.0).ok() == Some(config));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(home.0.join(HUB_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        }
        for stale in [
            r#"{"version":1,"bind":"100.64.1.2:4030"}"#,
            r#"{"version":1,"url":"http://hub.example.com","accessClientId":"a","accessClientSecret":"b"}"#,
            r#"{"version":1,"url":"https://hub.example.com","accessClientId":"a","accessClientSecret":"b\r\nX: 1"}"#,
        ] {
            fs::write(home.0.join(HUB_FILE), stale).unwrap();
            assert_eq!(read_hub_config(&home.0).err().unwrap().code, "HUB_NOT_SET_UP", "{stale}");
        }
    }

    #[test]
    fn name_validation() {
        assert_eq!(validate_name("  맥북 프로 ").unwrap(), "맥북 프로");
        assert!(validate_name("").is_none());
        assert!(validate_name(&"가".repeat(61)).is_none());
        assert!(validate_name("a\nb").is_none());
    }
}
