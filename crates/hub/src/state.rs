//! `hub-devices.json`: 등록된 기기와 아직 쓰지 않은 페어링 코드. 키와 코드는 sha256만 저장해요.
//! `hub-claims.json`: 새 기기가 코드로 올린 승인 요청. 비밀·코드는 sha256만, 기기 키는 받아 갈 때 처음 만들어요.
//!
//! 쓰기는 같은 프로세스 mutex와 파일 잠금(`hub-devices.lock`·`hub-claims.lock`)으로 막고, 항상 읽은 뒤 고쳐서
//! 임시 파일에 쓰고 바꿔치기해요. 그래서 실행 중인 `serve`와 `pair`·`revoke`·`approve`가 서로의 변경을 잃지 않아요.

use aam_protocol::{secure, ApiError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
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
pub const CLAIM_CODE_LENGTH: usize = 6;
const CLAIM_TOTAL_LIMIT: usize = 20;
const CLAIM_ADDRESS_LIMIT: usize = 3;
const CLAIM_WINDOW_MS: i64 = 10 * 60 * 1000;
const APPROVE_FAILURE_LIMIT: usize = 5;
/// 승인된 요청을 받아 간 뒤에도 다시 받을 수 있는 최소 시간(응답이 끊긴 경우).
const COLLECT_GRACE_MS: i64 = 2 * 60 * 1000;
const CLAIMS_FILE: &str = "hub-claims.json";
const CLAIMS_LOCK_FILE: &str = "hub-claims.lock";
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
    claims_guard: Mutex<()>,
    /// 승인하는 쪽(기기 ID, 허브 CLI는 `host`)별 틀린 코드 시각. 프로세스 메모리에만 둬요.
    approve_failures: Mutex<HashMap<String, Vec<i64>>>,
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
        Self { home: home.to_path_buf(), guard: Mutex::new(()), claims_guard: Mutex::new(()), approve_failures: Mutex::new(HashMap::new()) }
    }

    /// 앱 폴더(`AAM_HOME`). 사용량 저장소도 여기에 둬요.
    pub fn home(&self) -> &Path {
        &self.home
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
            let (id, key) = add_device(state, name, now);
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

/// 기기 레코드를 만들고 기기 키 평문을 돌려줘요. 평문은 디스크에 쓰지 않아요.
fn add_device(state: &mut State, name: &str, now: i64) -> (String, String) {
    let key = new_key();
    let id = new_id(&state.devices);
    state.devices.push(Device { id: id.clone(), name: name.to_string(), key_sha256: sha256_hex(&key), created_at: now, last_seen_at: None, revoked: false });
    (id, key)
}

/// 6자리 승인 코드에서 공백을 빼요. 숫자 6자리가 아니면 `None`.
pub fn normalize_claim_code(input: &str) -> Option<String> {
    let code: String = input.chars().filter(|ch| !ch.is_whitespace()).collect();
    (code.len() == CLAIM_CODE_LENGTH && code.bytes().all(|byte| byte.is_ascii_digit())).then_some(code)
}

fn new_claim_code() -> String {
    loop {
        let bytes = *uuid::Uuid::new_v4().as_bytes();
        let number = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        // 10^6의 배수 경계 밖은 버려서 쏠림을 없애요.
        if number < 4_294_000_000 {
            return format!("{:06}", number % 1_000_000);
        }
    }
}

/// base64url(패딩 없음).
fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 2);
    for chunk in bytes.chunks(3) {
        let value = (u32::from(chunk[0]) << 16) | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8) | u32::from(*chunk.get(2).unwrap_or(&0));
        let emit = chunk.len() + 1;
        for index in 0..emit {
            out.push(TABLE[((value >> (18 - 6 * index)) & 63) as usize] as char);
        }
    }
    out
}

fn new_claim_secret() -> String {
    let first = uuid::Uuid::new_v4();
    let second = uuid::Uuid::new_v4();
    let bytes: Vec<u8> = first.as_bytes().iter().chain(second.as_bytes()).copied().collect();
    base64url(&bytes)
}

fn claim_code_hash(id: &str, code: &str) -> String {
    sha256_hex(&format!("{id}:{code}"))
}

/// 새 기기의 승인 요청 하나. 비밀·코드는 해시만 있고 기기 키는 아직 없어요.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Claim {
    id: String,
    secret_sha256: String,
    code_sha256: String,
    name: String,
    created_at: i64,
    expires_at: i64,
    approved: bool,
    address_sha256: String,
    /// 받아 간 뒤의 기기 ID. "받았다"는 알림(DELETE) 전까지 남아 다시 받을 때 쓰인 적 없는 기기를 바꾸는 데 써요.
    #[serde(default)]
    device_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaimState {
    version: u32,
    #[serde(default)]
    claims: Vec<Claim>,
}

impl Default for ClaimState {
    fn default() -> Self {
        Self { version: 1, claims: Vec::new() }
    }
}

/// 새 승인 요청을 만든 결과. 비밀과 코드는 이때만 평문으로 나가요.
pub struct NewClaim {
    pub id: String,
    pub secret: String,
    pub code: String,
    pub expires_at: i64,
}

/// 승인을 기다리는 요청 목록의 한 줄. 코드는 담지 않아요(승인하는 사람이 새 기기 화면의 코드를 직접 넣어요).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ClaimInfo {
    pub name: String,
    pub created_at: i64,
    pub expires_at: i64,
}

/// 요청을 만든 쪽이 조회한 결과. 모르는 ID·틀린 비밀·만료·이미 받아 감은 모두 `Missing`이에요.
pub enum Collected {
    Missing,
    Pending { expires_at: i64 },
    Approved { device_id: String, key: String, config: HubConfig },
}

impl Store {
    fn claims_path(&self) -> PathBuf {
        self.home.join(CLAIMS_FILE)
    }

    fn read_claims(&self) -> Result<ClaimState, ApiError> {
        let unreadable = || error("HUB_STATE_UNREADABLE", "hub-claims.json을 읽지 못했어요. 앱 폴더 권한과 파일 내용을 확인해 주세요.");
        let text = match fs::read_to_string(self.claims_path()) {
            Ok(text) => text,
            Err(failure) if failure.kind() == std::io::ErrorKind::NotFound => return Ok(ClaimState::default()),
            Err(_) => return Err(unreadable()),
        };
        let state: ClaimState = serde_json::from_str(&text).map_err(|_| unreadable())?;
        if state.version != 1 {
            return Err(unreadable());
        }
        Ok(state)
    }

    /// `mutate`와 같은 방식으로 `hub-claims.json`만 잠그고 고쳐요. 기기 파일 잠금과 겹치지 않게 이 잠금을 먼저 잡아요.
    fn mutate_claims<T>(&self, change: impl FnOnce(&mut ClaimState) -> Result<(T, bool), ApiError>) -> Result<T, ApiError> {
        let _guard = self.claims_guard.lock().unwrap_or_else(|e| e.into_inner());
        if !self.home.exists() {
            secure::restrict_dir(&self.home).map_err(|_| error("HUB_STATE_WRITE_FAILED", "앱 폴더를 만들지 못했어요. 폴더 권한을 확인해 주세요."))?;
        }
        let _file = lock_file(&self.home.join(CLAIMS_LOCK_FILE)).map_err(|_| error("HUB_STATE_WRITE_FAILED", "hub-claims.json을 잠그지 못했어요. 앱 폴더 권한을 확인해 주세요."))?;
        let mut state = self.read_claims()?;
        let (value, changed) = change(&mut state)?;
        if changed {
            let failed = || error("HUB_STATE_WRITE_FAILED", "hub-claims.json을 쓰지 못했어요. 앱 폴더 권한을 확인해 주세요.");
            let text = serde_json::to_string_pretty(&state).map_err(|_| failed())?;
            atomic_write(&self.home, CLAIMS_FILE, &text).map_err(|_| failed())?;
        }
        Ok(value)
    }

    /// 새 승인 요청을 만들어요. `address`는 요청한 곳의 주소(해시만 저장해요). 한도를 넘으면 `HUB_CLAIM_LIMITED`.
    pub fn create_claim(&self, name: &str, address: &str, now: i64) -> Result<NewClaim, ApiError> {
        let limited = || error("HUB_CLAIM_LIMITED", "승인 요청이 너무 많아요. 10분쯤 뒤에 다시 시도해 주세요.");
        let address_hash = sha256_hex(address);
        let created = self.mutate_claims(|state| {
            let pruned = self.prune_claims(state, now)?;
            let from_address = state.claims.iter().filter(|claim| claim.address_sha256 == address_hash && now - claim.created_at < CLAIM_WINDOW_MS).count();
            if state.claims.len() >= CLAIM_TOTAL_LIMIT || from_address >= CLAIM_ADDRESS_LIMIT {
                return Ok((None, pruned));
            }
            let id = uuid::Uuid::new_v4().simple().to_string();
            let code = loop {
                let candidate = new_claim_code();
                let hash = claim_code_hash(&id, &candidate);
                // 코드는 해시에 ID를 섞어 저장하므로, 겹치는지는 기존 요청마다 같은 코드로 다시 계산해 봐요.
                if !state.claims.iter().any(|claim| constant_eq(&claim.code_sha256, &claim_code_hash(&claim.id, &candidate))) {
                    break (candidate, hash);
                }
            };
            let secret = new_claim_secret();
            let expires_at = now + CODE_TTL_MS;
            state.claims.push(Claim {
                id: id.clone(),
                secret_sha256: sha256_hex(&secret),
                code_sha256: code.1,
                name: name.to_string(),
                created_at: now,
                expires_at,
                approved: false,
                address_sha256: address_hash.clone(),
                device_id: None,
            });
            Ok((Some(NewClaim { id, secret, code: code.0, expires_at }), true))
        })?;
        created.ok_or_else(limited)
    }

    /// 요청을 만든 쪽의 조회. 승인됐으면 이때 기기를 등록하고(기기 키는 지금 처음 만들어요) 요청을 지워요.
    /// `hub.json`을 읽지 못하거나 기기 파일을 쓰지 못하면 요청을 그대로 두고 오류를 돌려줘요(다시 조회할 수 있어요).
    /// 요청 잠금을 잡은 채 기기 잠금을 잡아요. 기기 쪽은 요청 잠금을 잡지 않으니 서로 기다리지 않아요.
    pub fn collect_claim(&self, id: &str, secret: &str, now: i64) -> Result<Collected, ApiError> {
        let secret_hash = sha256_hex(secret);
        self.mutate_claims(|state| {
            let pruned = self.prune_claims(state, now)?;
            let mut matched = None;
            for (index, claim) in state.claims.iter().enumerate() {
                if claim.id == id && constant_eq(&claim.secret_sha256, &secret_hash) {
                    matched = Some(index);
                }
            }
            let Some(index) = matched else { return Ok((Collected::Missing, pruned)) };
            if !state.claims[index].approved {
                return Ok((Collected::Pending { expires_at: state.claims[index].expires_at }, pruned));
            }
            let config = read_hub_config(&self.home)?;
            let claim = &state.claims[index];
            let (name, previous) = (claim.name.clone(), claim.device_id.clone());
            // 받아 간 응답이 도중에 끊겨도 다시 받을 수 있게 요청은 남겨 둬요. 다시 받으면 쓰인 적 없는 이전 기기를 지우고 새 키를 줘요.
            // 요청을 만든 PC는 `hub-client.json`을 쓴 뒤 DELETE로 받았다고 알리고, 알리지 못해도 만료 때 쓰인 적 없는 기기만 지워져요.
            let (device_id, key) = self.mutate(|devices| {
                if let Some(previous) = previous.as_deref() {
                    devices.devices.retain(|device| device.id != previous || device.last_seen_at.is_some());
                }
                Ok((add_device(devices, &name, now), true))
            })?;
            let claim = &mut state.claims[index];
            claim.device_id = Some(device_id.clone());
            claim.expires_at = claim.expires_at.max(now + COLLECT_GRACE_MS);
            Ok((Collected::Approved { device_id, key, config }, true))
        })
    }

    /// 만료된 요청을 지워요. 받아 갔지만 받았다는 알림이 없었고 한 번도 쓰이지 않은 기기는 함께 지워요(응답이 끊겨 주인 없는 기기).
    /// 요청 잠금을 잡은 채 기기 잠금을 잡아요(`collect_claim`과 같은 순서).
    fn prune_claims(&self, state: &mut ClaimState, now: i64) -> Result<bool, ApiError> {
        let expired: Vec<Option<String>> = state.claims.iter().filter(|claim| claim.expires_at <= now).map(|claim| claim.device_id.clone()).collect();
        if expired.is_empty() {
            return Ok(false);
        }
        let orphans: Vec<String> = expired.into_iter().flatten().collect();
        if !orphans.is_empty() {
            self.mutate(|devices| {
                let before = devices.devices.len();
                devices.devices.retain(|device| !orphans.contains(&device.id) || device.last_seen_at.is_some());
                Ok(((), devices.devices.len() != before))
            })?;
        }
        state.claims.retain(|claim| claim.expires_at > now);
        Ok(true)
    }

    /// 요청을 만든 쪽의 취소. 이미 받아 간 요청이면 "받았다"는 알림이라 기기는 그대로 두고 요청만 지워요. 없으면 `false`.
    pub fn cancel_claim(&self, id: &str, secret: &str, now: i64) -> Result<bool, ApiError> {
        let secret_hash = sha256_hex(secret);
        self.mutate_claims(|state| {
            let pruned = self.prune_claims(state, now)?;
            let matched = state.claims.iter().position(|claim| claim.id == id && constant_eq(&claim.secret_sha256, &secret_hash));
            match matched {
                Some(index) => {
                    state.claims.remove(index);
                    Ok((true, true))
                }
                None => Ok((false, pruned)),
            }
        })
    }

    /// 승인을 기다리는 요청(코드 없이). 쓰기 없이 읽기만 해요.
    pub fn pending_claims(&self, now: i64) -> Result<Vec<ClaimInfo>, ApiError> {
        Ok(self
            .read_claims()?
            .claims
            .into_iter()
            .filter(|claim| claim.expires_at > now && !claim.approved)
            .map(|claim| ClaimInfo { name: claim.name, created_at: claim.created_at, expires_at: claim.expires_at })
            .collect())
    }

    /// 승인하는 쪽이 넣은 코드로 요청을 승인하고 그 기기 이름을 돌려줘요. 승인하는 기기마다 10분에 5번 틀리면 잠가요
    /// (잠긴 동안은 맞는 코드도 받지 않아요). 이미 승인한 요청에 같은 코드를 다시 넣으면 이름만 다시 돌려줘요.
    pub fn approve_claim(&self, approver: &str, code: &str, now: i64) -> Result<String, ApiError> {
        {
            let mut table = self.approve_failures.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(times) = table.get_mut(approver) {
                times.retain(|at| now - *at < CLAIM_WINDOW_MS);
                if times.len() >= APPROVE_FAILURE_LIMIT {
                    return Err(error("HUB_CLAIM_LOCKED", "틀린 코드를 너무 많이 넣어 잠시 막았어요. 10분쯤 뒤에 다시 시도해 주세요."));
                }
            }
        }
        let code = normalize_claim_code(code);
        let name = self.mutate_claims(|state| {
            let pruned = self.prune_claims(state, now)?;
            let Some(code) = code.as_deref() else { return Ok((None, pruned)) };
            let mut matched = None;
            for (index, claim) in state.claims.iter().enumerate() {
                if constant_eq(&claim.code_sha256, &claim_code_hash(&claim.id, code)) {
                    matched = Some(index);
                }
            }
            let Some(index) = matched else { return Ok((None, pruned)) };
            let claim = &mut state.claims[index];
            let newly = !claim.approved;
            claim.approved = true;
            Ok((Some(claim.name.clone()), newly || pruned))
        })?;
        match name {
            Some(name) => Ok(name),
            None => {
                let mut table = self.approve_failures.lock().unwrap_or_else(|e| e.into_inner());
                if table.len() >= 4096 {
                    table.retain(|_, times| times.iter().any(|at| now - *at < CLAIM_WINDOW_MS));
                }
                table.entry(approver.to_string()).or_default().push(now);
                Err(error("HUB_CLAIM_NOT_FOUND", "그 코드의 승인 요청이 없어요. 새 기기 화면의 코드를 다시 확인해 주세요."))
            }
        }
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
    fn a_collected_claim_nobody_acknowledged_drops_its_device_at_expiry_only_if_unused() {
        let home = TempHome::new();
        write_hub_config(&home.0, &HubConfig::new("https://hub.example.com".into(), "0a1b.access".into(), "cfast_Secret9".into())).unwrap();
        let store = Store::new(&home.0);
        let collect = |store: &Store, name: &str, used: bool| {
            let claim = store.create_claim(name, name, 0).unwrap();
            store.approve_claim("host", &claim.code, 1).unwrap();
            let Collected::Approved { key, .. } = store.collect_claim(&claim.id, &claim.secret, 2).unwrap() else { panic!("approved") };
            if used {
                assert!(matches!(store.authenticate(&key, 3).unwrap(), Auth::Device(_)));
            }
        };
        // 응답이 끊겨 아무도 쓰지 않은 기기와, 받은 뒤 알림만 못 보낸 채 쓰이고 있는 기기.
        collect(&store, "lost", false);
        collect(&store, "working", true);
        assert_eq!(store.devices().unwrap().len(), 2);
        // 만료 뒤 다음 요청 처리 때 정리돼요. 쓰인 기기는 남아요.
        store.create_claim("later", "later", CODE_TTL_MS + COLLECT_GRACE_MS + 10).unwrap();
        let names: Vec<String> = store.devices().unwrap().into_iter().map(|device| device.name).collect();
        assert_eq!(names, vec!["working".to_string()]);
    }

    #[test]
    fn name_validation() {
        assert_eq!(validate_name("  맥북 프로 ").unwrap(), "맥북 프로");
        assert!(validate_name("").is_none());
        assert!(validate_name(&"가".repeat(61)).is_none());
        assert!(validate_name("a\nb").is_none());
    }
}
