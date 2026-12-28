#[cfg(unix)]
pub mod handoff;
mod ipc;
mod process;
mod reset;
pub use reset::{ResetCredit, ResetInventory, ResetOperation, ResetWebConnection, ResetWebJob, ResetWebStatus};
pub mod secure;
pub mod ports;
pub mod hub;
#[cfg(windows)]
pub mod winutil;
pub use ipc::{connect, peer_is_self, LocalListener, LocalStream};
pub use process::{process_alive, process_identity};
#[cfg(target_os = "linux")]
pub use process::linux as proc_linux;
#[cfg(windows)]
pub use winutil::{job_name, process_parent, spawn_in_job, ProcessJob};

/// Windows: 이 경로의 서비스 프로세스 ID(같은 사용자 확인 후). 서비스 중지에 쓴다.
#[cfg(windows)]
pub fn service_pid(paths: &Paths) -> io::Result<u32> {
    winutil::pipe_server_pid(&winutil::pipe_name_for(&paths.socket))
}

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_FRAME: usize = 1024 * 1024;
// 모델을 덮어쓰지 않고 공식 CLI가 기존 설정으로 결정하게 합니다.
pub const NATIVE_DEFAULT_MODEL: &str = "native-default";

/// 공식 CLI가 실행 시점에 모델을 결정하는 요청인지.
pub fn is_default_model(model: &str) -> bool {
    matches!(model, NATIVE_DEFAULT_MODEL | "default" | "best" | "opusplan")
}

/// 한도 버킷이 요청 모델에 걸리는 정도. 서비스의 입장 판정과 트레이 표시가 같은 규칙을 쓴다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketScope {
    /// 요청한 모델에 확실히 적용되는 한도(공용 한도와 해당 모델 전용 한도).
    Applies,
    /// 실제 모델을 모르는 요청에 걸린 모델 전용 한도. 안내만 하고 실행을 막지 않는다.
    ModelOnly,
}

/// 버킷이 `model` 요청에 걸리는지. 걸리지 않으면 `None`.
pub fn bucket_scope(bucket: &QuotaBucket, model: &str) -> Option<BucketScope> {
    // 공식 CLI가 모델을 결정하는 요청에서는 모델 전용 한도를 요청 모델로 단정하지 않는다.
    if is_default_model(model) {
        return Some(if bucket.model.is_none() { BucketScope::Applies } else { BucketScope::ModelOnly });
    }
    let model = model.split_once('/').map_or(model, |(_, id)| id);
    match bucket.model.as_deref() {
        None => Some(BucketScope::Applies),
        Some(scoped) => (scoped == model
            || (["fable", "opus", "sonnet", "haiku"].contains(&scoped)
                && model
                    .strip_prefix("claude-")
                    .unwrap_or(model)
                    .strip_prefix(scoped)
                    .is_some_and(|suffix| suffix.starts_with('-'))))
            .then_some(BucketScope::Applies),
    }
}
/// integration.json 형식 판. 2부터 원본 CLI의 진입 경로(symlink)를 저장하고 실행할 때마다 해석합니다.
/// 판이 없는 기록은 해석된 버전별 경로를 고정했으므로 원본 CLI 탐색에 사용하지 않습니다.
pub const INTEGRATION_VERSION: u32 = 2;
/// omp 계정 브릿지가 듣는 기본 loopback 포트. 실제 포트는 사용자별 묶음(`ports::read`)이 정한다.
pub const BRIDGE_PORT: u16 = 4020;
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Paths {
    pub home: PathBuf,
    pub socket: PathBuf,
    pub database: PathBuf,
    pub profiles: PathBuf,
}
/// 사용자 홈 절대 경로. Windows는 `USERPROFILE`(일반 로그온에는 `HOME`이 없다), 그 밖은 `HOME`.
/// 도구·gateway 공급자 이름을 수동 배정 키(공급자)로 바꾼다.
pub fn pin_provider(name: &str) -> &str {
    match name {
        "claude" | "anthropic" => "anthropic",
        "codex" | "openai" | "openai-codex" => "openai",
        "google" | "google-antigravity" => "google",
        "xai" | "xai-oauth" => "xai",
        other => other,
    }
}

/// 원래 omp 실행 파일. `OMP_NATIVE_BIN`이 있으면 그 경로다. 없으면 기본 설치 위치(macOS·Linux `~/.local/bin/omp`,
/// Windows `%LOCALAPPDATA%\\omp\\omp.exe`)를 쓰고, 거기 파일이 없을 때만 `PATH`와 흔한 설치 폴더에서 찾는다.
/// 어디에도 없으면 기본 위치를 돌려줘 호출자가 그 경로로 "없음"을 보고하게 한다. 상대 경로는 돌려주지 않는다.
pub fn native_omp() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("OMP_NATIVE_BIN") {
        return Some(PathBuf::from(path)).filter(|path| path.is_absolute());
    }
    #[cfg(windows)]
    let (default, name, extra): (Option<PathBuf>, &str, [&str; 0]) =
        (std::env::var_os("LOCALAPPDATA").map(PathBuf::from).map(|home| home.join("omp/omp.exe")), "omp.exe", []);
    #[cfg(not(windows))]
    let (default, name, extra) = (user_home().map(|home| home.join(".local/bin/omp")), "omp", ["/usr/local/bin", "/opt/homebrew/bin"]);
    let default = default.filter(|path| path.is_absolute());
    if default.as_ref().is_some_and(|path| path.is_file()) {
        return default;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    find_omp(std::env::split_paths(&path).chain(extra.iter().map(PathBuf::from)), name).or(default)
}

/// 절대 경로 폴더만 본다(현재 폴더에 놓인 `omp`를 고르지 않는다).
fn find_omp(dirs: impl Iterator<Item = PathBuf>, name: &str) -> Option<PathBuf> {
    dirs.filter(|dir| dir.is_absolute()).map(|dir| dir.join(name)).find(|candidate| candidate.is_file())
}

pub fn user_home() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.map(PathBuf::from).filter(|path| path.is_absolute())
}
impl Paths {
    pub fn discover() -> io::Result<Self> {
        #[cfg(windows)]
        let user_home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .ok_or_else(|| io::Error::other("사용자 홈 경로가 없습니다"))?;
        #[cfg(not(windows))]
        let user_home = std::env::var_os("HOME")
            .ok_or_else(|| io::Error::other("HOME 경로가 없습니다"))?;
        let home = std::env::var_os("AAM_HOME").map(PathBuf::from).unwrap_or_else(|| {
            #[cfg(windows)]
            {
                std::env::var_os("APPDATA")
                    .map(|dir| PathBuf::from(dir).join("AI Account Manager"))
                    .unwrap_or_else(|| {
                        PathBuf::from(&user_home)
                            .join("AppData")
                            .join("Roaming")
                            .join("AI Account Manager")
                    })
            }
            #[cfg(target_os = "macos")]
            {
                PathBuf::from(user_home).join("Library/Application Support/AI Account Manager")
            }
            // Linux: XDG 규칙. `XDG_DATA_HOME`이 절대 경로일 때만 쓰고, 아니면 `~/.local/share`다.
            #[cfg(all(not(windows), not(target_os = "macos")))]
            {
                std::env::var_os("XDG_DATA_HOME")
                    .map(PathBuf::from)
                    .filter(|dir| dir.is_absolute())
                    .unwrap_or_else(|| PathBuf::from(user_home).join(".local/share"))
                    .join("AI Account Manager")
            }
        });
        let suffix = home.to_string_lossy().bytes().fold(14695981039346656037u64, |h, b| {
            (h ^ b as u64).wrapping_mul(1099511628211)
        });
        #[cfg(windows)]
        let socket = PathBuf::from(format!(r"\\.\pipe\aam-{suffix:x}"));
        #[cfg(not(windows))]
        let socket = home.join("run").join(format!("{suffix:x}.sock"));
        Ok(Self {
            database: home.join("state.sqlite3"),
            profiles: home.join("profiles"),
            home,
            socket,
        })
    }
    pub fn prepare(&self) -> io::Result<()> {
        secure::restrict_dir(&self.home)?;
        secure::restrict_dir(&self.profiles)?;
        #[cfg(not(windows))]
        if let Some(parent) = self.socket.parent() {
            secure::restrict_dir(parent)?;
        }
        Ok(())
    }
    /// omp 계정 브릿지 켜기/끄기 설정. 서비스가 주기적으로 읽는다.
    pub fn bridge_settings(&self) -> PathBuf {
        self.home.join("bridge.json")
    }
    /// omp가 `models.yml`의 `!cat` 명령으로 읽는 브릿지 인증 토큰.
    pub fn bridge_token(&self) -> PathBuf {
        self.home.join("bridge.token")
    }
    /// 이 사용자의 omp 연결 포트 묶음. 정해 둔 것이 없으면 기본 묶음이다.
    pub fn omp_ports(&self) -> ports::OmpPorts {
        ports::read(&self.home)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuotaBucket {
    pub id: String,
    pub label: String,
    pub model: Option<String>,
    pub used_percent: Option<f64>,
    pub resets_at: Option<i64>,
    pub observed_at: i64,
    pub source: String,
    pub status: String,
}
/// Codex app-server `account/rateLimits/read`가 명시한 크레딧 상태. 공급자가 `hasCredits`/`unlimited`를 직접
/// 알려 준 경우에만 `available`이 true다. 값은 조회 시각의 사실이며 계속 유효하다고 보장하지 않는다.
/// 실제 크레딧을 쓰는 상태는 이 계정에서 한 번도 관측하지 못해 문서화된 필드만으로 만들었다(미검증).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreditsState {
    /// `hasCredits || unlimited`. 응답에 없거나 오래되면 쓰지 않는다.
    pub available: bool,
    pub unlimited: bool,
    /// 숫자로 읽히는 값만 보관한다(ChatGPT 크레딧 단위, 금액 아님). 읽을 수 없으면 `None`.
    pub balance: Option<String>,
    /// 공급자가 알려 준 "기본 포함 사용량 허용" 여부. `Some(true)`면 크레딧 전환으로 보지 않는다.
    #[serde(default)]
    pub ordinary_usage_allowed: Option<bool>,
    pub observed_at: i64,
}
impl CreditsState {
    /// 크레딧 fallback에 쓸 수 있는 신선한 관측인지. 오래됐거나 미래 시각이면 쓰지 않는다.
    pub fn usable(&self, now: i64, stale_after_seconds: u64) -> bool {
        let freshness = stale_after_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64;
        self.available
            && self.ordinary_usage_allowed != Some(true)
            && self.observed_at > 0
            && self.observed_at <= now.saturating_add(30_000)
            && now.saturating_sub(self.observed_at) <= freshness
    }
}
/// Claude 사용량 응답의 추가 사용량(extra usage, API 요금으로 과금). omp가 USD로 풀어 준 값만 읽으며
/// 이 Mac에서 켜진 상태를 직접 관측한 적은 없다(소스의 필드 형태 기준, 미관측). 퍼센트 한도와 섞지 않는다.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExtraUsageState {
    pub enabled: bool,
    /// 이번 기간에 쓴 금액(USD). 통화가 USD가 아니면 이 상태 자체를 만들지 않는다.
    pub used_usd: f64,
    /// 월 상한(USD). 없으면 상한 없음.
    pub limit_usd: Option<f64>,
    pub observed_at: i64,
}
impl ExtraUsageState {
    /// 추가 사용량 fallback에 쓸 수 있는 신선한 관측인지. 켜져 있고 상한이 없거나 아직 안 찼을 때만 true.
    pub fn usable(&self, now: i64, stale_after_seconds: u64) -> bool {
        let freshness = stale_after_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64;
        self.enabled
            && self.used_usd.is_finite()
            && self.used_usd >= 0.0
            && self.limit_usd.is_none_or(|limit| limit.is_finite() && limit > 0.0 && self.used_usd < limit)
            && self.observed_at > 0
            && self.observed_at <= now.saturating_add(30_000)
            && now.saturating_sub(self.observed_at) <= freshness
    }
}
/// Ojak에 등록한 Claude Console API 키 계정(`tool == "api"`)의 이번 달 추정 사용액. 키 값은 담지 않는다.
/// 금액은 Ojak이 응답 usage와 공개 단가로 계산한 추정치이며 Console 청구액과 다를 수 있다.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditState {
    /// 집계 기간(UTC 달력월) 시작 시각(ms).
    pub period_start: i64,
    pub used_usd: f64,
    /// usage를 읽지 못해 금액에 넣지 못한 요청 수. 0이 아니면 실제 사용액이 더 클 수 있다.
    pub unmetered_requests: u64,
    pub updated_at: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
pub struct OmpCredentialPin {
    pub provider: String,
    pub hash: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    pub provider: String,
    pub tool: String,
    pub label: String,
    pub email: Option<String>,
    pub organization: Option<String>,
    pub plan: Option<String>,
    pub profile_path: Option<String>,
    pub binary_path: Option<String>,
    pub identity_key: Option<String>,
    pub auth_status: String,
    pub verification: String,
    pub can_launch: bool,
    pub reason: Option<String>,
    pub enabled: bool,
    /// Maximum managed conversations for this identity; 0 means no count limit.
    pub max_concurrency: u32,
    pub buckets: Vec<QuotaBucket>,
    pub last_checked_at: i64,
    /// Codex 크레딧 관측. 없으면 크레딧을 쓸 수 있다고 보지 않는다.
    #[serde(default)]
    pub credits: Option<CreditsState>,
    /// Claude 추가 사용량 관측(USD). 없으면 추가 사용량을 쓸 수 있다고 보지 않는다.
    #[serde(default)]
    pub extra_usage: Option<ExtraUsageState>,
    /// 원본 OMP usage identity의 scope/case를 보존한 관측용 digest입니다.
    #[serde(default)]
    pub omp_credential_pins: Vec<OmpCredentialPin>,
    /// `tool == "api"` 계정의 이번 달 추정 사용액. 구독 계정에는 없다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_credit: Option<ApiCreditState>,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatus {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    pub installed: bool,
    pub isolation: String,
    pub reason: Option<String>,
    /// 마지막으로 확인한 최신 버전(Claude Code·Codex는 npm `latest`, omp는 게시된 Ojak 호환판). 확인하지 못했으면 없다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    /// 설치된 버전이 `latest_version`보다 낮다. 둘 중 하나라도 읽지 못하면 false(모름)다.
    #[serde(default)]
    pub outdated: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RouteScope {
    Directory,
    Repository,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RouteMode {
    Pinned,
    Automatic,
    Unmanaged,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectRoute {
    pub path: String,
    pub scope: RouteScope,
    pub tool: String,
    pub mode: RouteMode,
    pub account_id: Option<String>,
    pub model: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteResolution {
    pub mode: RouteMode,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub source: String,
    pub policy_revision: u64,
    /// 이어가기에서 배정하면 안 되는 원래 계정.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excluded_account_id: Option<String>,
}
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AllocationMode {
    #[default]
    Smart,
    Priority,
    /// 곧 사라질 허용량(구독 주간 한도·사용자가 확인한 API 크레딧 기간)을 새 대화에서 먼저 쓴다. 진행 중 대화·고정 계정·안전 장치는 그대로다.
    #[serde(rename = "expiry-balanced")]
    ExpiryBalanced,
}
/// 사용자가 직접 확인해 입력한 API 크레딧 풀 하나(같은 조직 잔액을 나눠 쓰는 키 묶음과 그 금액·기간). Claude Console 조직 또는 OpenAI API 조직이며 한 풀에는 한 공급자의 키만 있다.
/// 공급자 잔액을 조회한 값이 아니다. `budget_usd`는 저장 시점에 사용자가 확인한 남은 금액이고, Ojak은 저장 뒤
/// 이 풀의 키(`account_ids`)로 기록한 추정 사용액만 뺀다. 키 하나는 풀 하나에만 속한다. 정본은 항상 공급자 화면이며 자동 충전이 꺼져 있어야 한다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditGrant {
    pub id: String,
    /// 이 풀의 잔액을 쓰는 API 키 계정 ID(모두 같은 공급자). 비어 있지 않다.
    pub account_ids: Vec<String>,
    pub budget_usd: f64,
    pub starts_at: i64,
    pub expires_at: i64,
    pub confirmed_at: i64,
    #[serde(default = "manual_source")]
    pub source: String,
    /// 만료일의 근거. 저장된 값이 없으면(이전 버전) 직접 확인한 정확한 날짜(`exact`)다.
    #[serde(default)]
    pub expiry_source: ExpirySource,
    /// `expiry_source == billing-estimate`일 때 추정에 쓴 결제 정보. 이후 결제 정보가 바뀌어도 이 값과 `expires_at`은 그대로다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_estimate: Option<ApiCreditBillingBasis>,
}
fn manual_source() -> String {
    "manual".into()
}
/// 허용 기간 만료일의 근거. `billing-estimate`는 Console에서 확인한 날짜가 아니라 구독 결제일에서 추정한 값이다.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ExpirySource {
    #[default]
    Exact,
    BillingEstimate,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BillingCycle {
    Monthly,
    Annual,
}
/// 사용자가 직접 입력한 구독 결제 정보(Anthropic 구독 계정 하나에 하나). 결제 API를 조회한 값이 아니다.
/// 월 결제만 만료일 추정의 근거가 되며, 연 결제의 갱신일은 월 크레딧 만료일로 쓰지 않는다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditBilling {
    pub account_id: String,
    pub cycle: BillingCycle,
    pub next_billing_at: i64,
    pub updated_at: i64,
}
/// 추정 만료일을 만들 때 쓴 결제 정보(계정·다음 결제 시각).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditBillingBasis {
    pub account_id: String,
    pub next_billing_at: i64,
}
/// 스냅샷의 결제 정보 상태. `estimated_expires_at`은 월 결제이고 다음 결제일이 미래일 때만 있으며, 서비스는 날짜를 굴려 앞으로 옮기지 않는다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditBillingStatus {
    pub account_id: String,
    pub cycle: BillingCycle,
    pub next_billing_at: i64,
    pub estimated_expires_at: Option<i64>,
    /// 추정 만료일이 없는 이유: `ANNUAL`·`DATE_PASSED`·`ACCOUNT_INVALID`.
    pub estimate_blocked_by: Option<String>,
}
/// 서비스가 계산하는 크레딧 풀 하나의 상태. 저장하지 않고 스냅샷마다 다시 계산한다.
/// API 크레딧의 추정 잔액. 사람이 Console에서 확인해 넣은 금액에서 Ojak이 센 사용액만 뺀 값이라 실시간 확정 잔액이 아니다.
/// 앱·트레이·팝오버는 서비스가 계산한 이 값만 보여 주고 따로 계산하지 않는다. `usd`가 없으면 금액을 말하지 않고 "잔액 확인 필요"로 보인다.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CreditEstimate {
    pub usd: Option<f64>,
    /// `usd`의 근거가 된 입력의 확인 시각(여러 풀이면 가장 오래된 값). `usd`가 없으면 없다.
    pub confirmed_at: Option<i64>,
}
impl CreditEstimate {
    /// 풀 하나의 추정 잔액(확인한 금액 - Ojak이 센 사용액). 사용량을 읽지 못한 요청이 있으면 금액을 모른다. 상태(시작 전·만료)와 무관하게 값 자체를 말한다.
    pub fn of_pool(pool: &ApiCreditGrantStatus) -> Self {
        if pool.unmetered || !pool.remaining_usd.is_finite() || pool.confirmed_at <= 0 {
            return Self::default();
        }
        Self { usd: Some(pool.remaining_usd), confirmed_at: Some(pool.confirmed_at) }
    }
    /// 공급자의 지금 쓸 수 있는 풀(진행 중·소진)의 추정 잔액 합. 그런 풀이 없거나 하나라도 금액을 모르면 금액을 모른다.
    /// 확인 시각은 합에 들어간 풀 중 가장 오래된 값이다.
    pub fn of_pools<'a>(pools: impl IntoIterator<Item = &'a ApiCreditGrantStatus>) -> Self {
        let mut usd = 0.0;
        let mut confirmed_at: Option<i64> = None;
        for pool in pools.into_iter().filter(|pool| matches!(pool.state.as_str(), "active" | "exhausted")) {
            let Self { usd: Some(amount), confirmed_at: Some(at) } = Self::of_pool(pool) else {
                return Self::default();
            };
            usd += amount;
            confirmed_at = Some(confirmed_at.map_or(at, |current| current.min(at)));
        }
        confirmed_at.map_or_else(Self::default, |at| Self { usd: Some(usd), confirmed_at: Some(at) })
    }
}
/// API 키가 등록된 공급자 하나의 추정 잔액(`anthropic`·`openai`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditProviderEstimate {
    pub provider: String,
    pub estimate: CreditEstimate,
}
/// 모델 라우트가 가리키는 한도 하나. 구독 계정의 버킷에서 그대로 옮긴 값이다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RouteLimit {
    pub remaining_percent: f64,
    /// 모델 전용 한도면 그 모델(`fable`·`opus`…). 공용 한도는 없다.
    pub model: Option<String>,
    /// `weekly`·`five-hour`·`other`. `other`는 `label`을 그대로 쓴다.
    pub window: String,
    /// 서비스가 받은 한도 라벨 원문.
    pub label: String,
    pub resets_at: Option<i64>,
}
/// 지금 쓰는 모델 하나가 새 대화에서 갈 경로. 서비스가 브릿지 배정(`choose`)과 같은 후보·같은 규칙으로 계산한다.
/// 앱과 트레이는 이 값만 믿고 경로를 다시 추정하지 않는다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoute {
    /// omp 업스트림 공급자 ID(`anthropic`·`openai-codex`…). 계정 공급자와 다를 수 있다.
    pub provider: String,
    pub model: String,
    /// `subscription`(구독 계정)·`paid`(Codex 크레딧·Claude 추가 사용량)·`api-credit`(API 키)·`none`(쓸 수 있는 경로 없음).
    pub path: String,
    /// 이 모델을 지금 받을 수 있는 구독 계정 수(소진·차단·장애가 아닌 것)와 배정에 포함된 구독 계정 수.
    pub usable: u32,
    pub total: u32,
    /// 받을 수 있는 구독 계정 중 가장 여유 있는 한도와 가장 적게 남은 한도. 신선한 관측이 없으면 없다.
    pub roomiest: Option<RouteLimit>,
    pub tightest: Option<RouteLimit>,
    /// 받을 수 있는 구독이 없을 때(`usable == 0`) 그 모델을 막고 있는 한도 중 가장 먼저 풀리는 것.
    pub blocked_by: Option<RouteLimit>,
    /// 다음 초기화 시각. 받을 수 있는 계정이 있으면 가장 적게 남은 한도의 리셋, 없으면 막고 있는 한도의 리셋이다.
    pub next_reset_at: Option<i64>,
    /// 이 모델을 마지막으로 쓴 시각(ms).
    pub last_used_at: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditGrantStatus {
    pub id: String,
    pub account_ids: Vec<String>,
    /// 풀의 키 공급자(`anthropic`·`openai`). 이전 서비스는 없으므로 `anthropic`으로 읽는다.
    #[serde(default = "anthropic_provider")]
    pub provider: String,
    /// 사람이 이 금액을 확인해 저장한 시각.
    #[serde(default)]
    pub confirmed_at: i64,
    /// 이 풀의 추정 잔액(`CreditEstimate`).
    #[serde(default)]
    pub estimate: CreditEstimate,
    #[serde(default)]
    pub expiry_source: ExpirySource,
    #[serde(default)]
    pub billing_estimate: Option<ApiCreditBillingBasis>,
    /// 추정 만료일의 근거가 된 결제 정보가 지금 저장된 결제 정보와 달라졌다. 풀 자체는 바뀌지 않는다.
    #[serde(default)]
    pub estimate_drift: bool,
    pub source: String,
    /// `upcoming`·`active`·`exhausted`·`expired`.
    pub state: String,
    pub budget_usd: f64,
    pub used_usd: f64,
    pub remaining_usd: f64,
    pub starts_at: i64,
    pub expires_at: i64,
    pub unmetered_requests: u64,
    /// 사용량을 읽지 못한 요청이 있어 남은 금액을 믿을 수 없다. 선제 사용은 막힌다.
    pub unmetered: bool,
    pub per_day_usd: Option<f64>,
    pub monthly_limit_reached: bool,
    pub proactive: ApiCreditProactive,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditProactive {
    pub allowed: bool,
    /// `MODE`·`OPT_IN_OFF`·`GRANT_PENDING`·`GRANT_EXPIRED`·`GRANT_EXHAUSTED`·`GRANT_UNMETERED`·`NO_KEY`·`MONTHLY_LIMIT`·`AHEAD_OF_PACE`.
    pub blocked_by: Option<String>,
}
/// 구버전 저장 정책에는 이 필드가 없습니다. 자동 인계를 기본값으로 읽습니다.
fn enabled() -> bool {
    true
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub revision: u64,
    pub automatic: bool,
    #[serde(default)]
    pub allocation_mode: AllocationMode,
    #[serde(default = "enabled")]
    pub auto_takeover: bool,
    #[serde(default)]
    pub account_priority: Vec<String>,
    /// 공급자(`anthropic`·`openai`·`google`·`xai`)별 수동 배정 계정. 없으면 그 공급자는 자동 배정이다.
    /// 고정 계정을 쓸 수 없으면(소진·여유량 부족·로그인 필요 등) 새 작업은 자동 배정으로 넘어간다.
    #[serde(default)]
    pub provider_pins: std::collections::BTreeMap<String, String>,
    pub safety_reserve_percent: f64,
    pub stale_after_seconds: u64,
    #[serde(default)]
    pub project_allowlist: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub project_routes: Vec<ProjectRoute>,
    /// 리셋 전에 쓰지 않으면 사라질 주간 한도가 있는 계정을 스마트 배정에서 먼저 고른다.
    #[serde(default)]
    pub expiring_boost: bool,
    /// 리셋까지 이 시간 이내인 긴 주기 한도만 "곧 리셋"으로 본다.
    #[serde(default = "default_expiring_window_hours")]
    pub expiring_window_hours: u32,
    /// 안전 여유량을 뺀 남은 한도가 이 % 이상일 때만 알린다.
    #[serde(default = "default_expiring_min_percent")]
    pub expiring_min_percent: f64,
    /// 구독 한도를 다 쓴 Codex 계정에서 크레딧(과금될 수 있음)을 쓰도록 배정할지. 기본 꺼짐.
    /// 구독 한도가 남은 계정이 하나라도 있으면 켜져 있어도 크레딧 계정은 고르지 않는다.
    #[serde(default)]
    pub use_credits_after_limit: bool,
    /// 구독 한도를 다 쓴 Claude 계정에서 추가 사용량(API 요금으로 과금될 수 있음)을 쓰도록 배정할지. 기본 꺼짐.
    /// 구독 한도가 남은 계정이 하나라도 있으면 켜져 있어도 추가 사용량 계정은 고르지 않는다.
    #[serde(default)]
    pub use_extra_usage_after_limit: bool,
    /// Claude Console API 전환 허용. 기본 꺼짐. omp는 요청 모델 한도 소진 또는 활성 구독 없음에도 API를 쓴다.
    /// 비대화형 `claude -p`는 기존 공용 한도 소진 조건을 유지한다. 대화형 Claude Code에는 API 키를 쓰지 않는다.
    #[serde(default)]
    pub use_api_credit_after_limit: bool,
    /// API 크레딧 fallback의 월(UTC 달력월) 추정 사용액 상한(USD). **Anthropic API 키마다 따로** 적용한다(키들의 합계가 아니다). Ojak의 보조 장치이며 실제 청구 상한이 아니다.
    #[serde(default = "default_api_credit_monthly_limit_usd")]
    pub api_credit_monthly_limit_usd: f64,
    /// 사용자가 확인한 API 크레딧 풀 목록(풀마다 키 묶음·금액·기간). 어느 풀에도 없는 키는 기간을 모르는 상태이며 선제 사용이 없다.
    #[serde(default)]
    pub api_credit_grants: Vec<ApiCreditGrant>,
    /// 소비 균형 모드에서 구독이 남아 있어도 새 대화에 API 크레딧을 선제적으로 쓸지. 기본 꺼짐.
    /// `use_api_credit_after_limit`·유효한 허용 기간·모델 단가·사용량 확인이 모두 필요하다.
    #[serde(default)]
    pub balance_api_credit: bool,
    /// 사용자가 직접 입력한 구독 결제 정보(구독 계정마다 하나). 없으면 결제일 기반 추정 만료일은 없다. 이 값을 바꿔도 저장된 풀은 바뀌지 않는다.
    #[serde(default)]
    pub api_credit_billings: Vec<ApiCreditBilling>,
    /// 구독 한도를 모두 쓴 뒤 Ojak에 등록한 OpenAI API 키로 이어 쓸지. 기본 꺼짐. Claude의 `use_api_credit_after_limit`와 따로다.
    /// OpenAI API 사용은 포함 크레딧 없이 실제 요금이 청구된다. omp 브릿지(`ojak-codex`)와 비대화형 `codex exec`·`codex review`에만 쓰고
    /// 대화형 `codex`에는 쓰지 않는다. 구독이 남아 있으면(선제·소비 균형 사용 없음) 켜져 있어도 쓰지 않는다.
    #[serde(default)]
    pub use_openai_api_after_limit: bool,
    /// OpenAI API 키 fallback의 월(UTC 달력월) 추정 사용액 상한(USD). Ojak의 보조 장치이며 OpenAI가 강제하는 청구 상한이 아니다.
    #[serde(default = "default_openai_api_monthly_limit_usd")]
    pub openai_api_monthly_limit_usd: f64,
    /// Codex 크레딧 병행 사용. 기본 꺼짐. `use_credits_after_limit`도 켜져 있어야 효과가 있다.
    /// 켜면 omp 브릿지(`ojak-codex`)가 한도를 다 썼지만 신선한 크레딧 관측이 있는 Codex 계정을, 한도가 남은 구독 계정과 함께
    /// 새 대화 후보로 올린다. 새 대화는 진행 중인 대화가 적은 쪽이 받고, 같으면 구독 → 크레딧 → API 순이다.
    /// 구독 후보가 하나도 없으면 지금처럼 구독 → 크레딧 → API 순서로 넘어간다. 비대화형 `codex` 실행의 배정은 바꾸지 않는다.
    #[serde(default)]
    pub codex_credits_parallel: bool,
    /// OpenAI API 키 병행 사용. 기본 꺼짐. `use_openai_api_after_limit`도 켜져 있어야 효과가 있고, 월 상한·차단·모델 단가 조건은 그대로다.
    /// 켜면 omp 브릿지(`ojak-codex`)가 OpenAI API 키를 구독 계정과 함께 새 대화 후보로 올린다(순위는 `codex_credits_parallel`과 같다).
    #[serde(default)]
    pub codex_api_parallel: bool,
    /// Codex 초기화권 자동 사용. 기본 꺼짐. 이 기기의 공식 Codex 로그인에만 적용하며, 여러 기기 중 허브 한 곳에서만 켠다.
    /// 켜면 만료가 가까운 초기화권이 있는 계정에 새 대화를 먼저 주고, 주간 한도를 다 쓰면 초기화권을 쓴다.
    #[serde(default)]
    pub codex_auto_reset: bool,
}
fn default_api_credit_monthly_limit_usd() -> f64 {
    200.0
}
fn default_openai_api_monthly_limit_usd() -> f64 {
    50.0
}
fn default_expiring_window_hours() -> u32 {
    48
}
fn default_expiring_min_percent() -> f64 {
    30.0
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            revision: 1,
            automatic: true,
            allocation_mode: AllocationMode::default(),
            auto_takeover: true,
            account_priority: Vec::new(),
            provider_pins: Default::default(),
            safety_reserve_percent: 5.0,
            stale_after_seconds: 900,
            project_allowlist: Default::default(),
            project_routes: Vec::new(),
            expiring_boost: false,
            expiring_window_hours: default_expiring_window_hours(),
            expiring_min_percent: default_expiring_min_percent(),
            use_credits_after_limit: false,
            use_extra_usage_after_limit: false,
            use_api_credit_after_limit: false,
            api_credit_monthly_limit_usd: default_api_credit_monthly_limit_usd(),
            api_credit_grants: Vec::new(),
            api_credit_billings: Vec::new(),
            balance_api_credit: false,
            use_openai_api_after_limit: false,
            openai_api_monthly_limit_usd: default_openai_api_monthly_limit_usd(),
            codex_credits_parallel: false,
            codex_api_parallel: false,
            codex_auto_reset: false,
        }
    }
}

/// Shared project authorization for admission and unmanaged native continuation.
pub fn project_allowed(policy: &Policy, account_id: &str, cwd: &Path) -> bool {
    policy.project_allowlist.get(account_id).is_none_or(|roots| {
        roots.iter().any(|root| {
            let stored = Path::new(root);
            stored.canonicalize().is_ok_and(|resolved| {
                resolved == stored && resolved.is_dir() && cwd.starts_with(&resolved)
            })
        })
    })
}
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ProcessIdentity {
    pub pid: u32,
    pub started_at: String,
    pub boot_id: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub request_id: String,
    pub account_id: String,
    pub tool: String,
    pub model: String,
    pub cwd: String,
    pub state: String,
    pub verification: String,
    pub started_at: i64,
    pub updated_at: i64,
    pub process: Option<ProcessIdentity>,
    pub supervisor: Option<ProcessIdentity>,
    pub spawn_attempt_id: Option<String>,
    pub generation: String,
    pub exit_code: Option<i32>,
    pub reason: Option<String>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub background_processes: Option<Vec<ProcessIdentity>>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// 다른 계정에서 이어 간 세션이면 원래 관리 세션 ID. 같은 native 대화가 계정을 옮긴 근거다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continued_from: Option<String>,
    /// API 키로 배정된 세션이면 입장 때 그 키가 속했던 크레딧 풀 id. 사용액은 실행 중 풀이 바뀌어도 이 풀에 쌓인다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_credit_pool: Option<String>,
}
/// 외부 실행의 읽기 전용 관측이며 lease·계정 예약·제어 권한이 아닙니다.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedSession {
    pub id: String,
    pub tool: String,
    pub process: ProcessIdentity,
    pub parent_process: Option<ProcessIdentity>,
    pub host: String,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub account_id: Option<String>,
    pub verification: String,
    pub reason: Option<String>,
    #[serde(default)]
    pub attributions: Vec<ObservedAttribution>,
    /// 인계 대상으로 사용할 수 있는 실제 대화 파일 경로입니다. 확정할 수 없으면 비웁니다.
    #[serde(default)]
    pub native_session_id: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedAttribution {
    pub session_id: String,
    pub role: String,
    pub provider: String,
    pub model: Option<String>,
    pub account_id: Option<String>,
    pub verification: String,
    pub recorded_at: i64,
    pub stop_reason: Option<String>,
    pub source: String,
    /// 요청별 hook에서 확인한 경로. 응답 완료·계정 identity의 증거가 아니며, 과거 기록에는 없을 수 있습니다.
    #[serde(default)]
    pub route: Option<String>,
    pub reason: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Notice {
    pub id: String,
    pub level: String,
    pub title: String,
    pub message: String,
}
/// 사용자가 연결을 끊은 native 프로필. 자동 탐색이 같은 폴더를 다시 연결하지 않게 서비스가 기억합니다.
/// `path`는 등록 때 canonicalize한 프로필 경로입니다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DismissedProfile {
    pub tool: String,
    pub path: String,
}
/// 외부에서 시작한 대화를 확인된 소유 계정으로 관리 실행에 인계하는 등록입니다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Takeover {
    pub tool: String,
    pub native_session_id: String,
    pub account_id: String,
    pub cwd: Option<String>,
    pub adopted_at: i64,
    /// `manual`은 사용자가 지정한 인계, `automatic`은 정책에 따른 인계입니다.
    pub source: String,
    pub evidence: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub version: u32,
    pub generated_at: i64,
    pub service_started_at: i64,
    pub accounts: Vec<Account>,
    pub tools: Vec<ToolStatus>,
    pub sessions: Vec<Session>,
    #[serde(default)]
    pub observed_sessions: Vec<ObservedSession>,
    pub policy: Policy,
    pub notices: Vec<Notice>,
    pub refreshing: bool,
    pub last_refresh_at: Option<i64>,
    #[serde(default)]
    pub takeovers: Vec<Takeover>,
    /// 서비스가 계산한 계정 그룹별 한도 요약. 특정 실행의 허용 여부는 route.explain으로 확인한다.
    #[serde(default)]
    pub quota_summaries: Vec<AccountQuotaSummary>,
    /// 연결을 해제한 API 키(`tool == "api"`)가 이번 달(UTC 달력월)에 쓴 추정 사용액의 원장. 표시용이며 Claude 키의 월 상한 판정에는 쓰지 않는다(상한은 키마다 따로).
    /// 계정 목록의 `apiCredit` 합계에 더해 쓴다. 값이 없으면(이전 서비스·지운 키 없음) 0으로 본다. 같은 키를 다시 등록하면 사용액이 그 계정으로 돌아온다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_credit_removed: Option<ApiCreditState>,
    /// 연결을 해제한 OpenAI API 키가 이번 달(UTC 달력월)에 쓴 추정 사용액의 원장(`api_credit_removed`와 같은 뜻, 공급자만 다르다).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_api_removed: Option<ApiCreditState>,
    /// 서비스가 계산한 API 크레딧 풀별 상태(정책의 `api_credit_grants`와 같은 순서).
    #[serde(default)]
    pub api_credit_grants: Vec<ApiCreditGrantStatus>,
    /// 저장된 결제 정보별 추정 가능 여부(정책의 `api_credit_billings`와 같은 순서).
    #[serde(default)]
    pub api_credit_billings: Vec<ApiCreditBillingStatus>,
    /// API 키가 등록된 공급자별 추정 잔액. 앱·트레이가 같은 값을 보여 준다. 키가 없는 공급자는 없다.
    #[serde(default)]
    pub api_credit_estimates: Vec<ApiCreditProviderEstimate>,
    /// 최근 쓴 모델별 경로(브릿지 요청과 실행 중인 관리 세션). 경로를 계산할 수 없는 모델은 없다.
    #[serde(default)]
    pub model_routes: Vec<ModelRoute>,
    /// 서비스 실행 파일의 버전. 이 필드가 없던 이전 서비스는 `None`이라 앱이 '알 수 없음'(재시작 필요)으로 본다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountQuotaSummary {
    pub account_ids: Vec<String>,
    pub kind: String,
    pub until: Option<i64>,
    pub models: Vec<String>,
    pub label: Option<String>,
    pub rate: bool,
    /// 곧 리셋되는데 많이 남은 긴 주기 한도. 리셋 전에 쓰면 한도를 아낄 수 있다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiring: Option<ExpiringQuota>,
    /// Codex 크레딧 표시용 사실. 구독 한도를 쓰는 중이면 `active`가 false다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<CreditsSummary>,
    /// Claude 추가 사용량(USD) 표시용 사실. 구독 한도를 쓰는 중이면 `active`가 false다.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra_usage: Option<ExtraUsageSummary>,
    /// API 키(`tool == "api"`) 묶음의 표시 사실. 공급자는 `provider`가 가린다. kind는 `api-credit`(지금 배정 중) 또는 `available`(대기).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_credit: Option<ApiCreditSummary>,
}
/// API 키 표시 사실. 금액은 Ojak 추정치(USD)다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ApiCreditSummary {
    /// 이 키 묶음의 공급자(`anthropic`·`openai`). 이전 서비스는 없으므로 `anthropic`으로 읽는다.
    #[serde(default = "anthropic_provider")]
    pub provider: String,
    /// 구독 한도가 모두 소진돼 지금 새 요청이 이 키로 배정되는 상태.
    pub active: bool,
    pub used_usd: f64,
    pub limit_usd: f64,
    pub limit_reached: bool,
    /// 금액에 넣지 못한 요청이 있어 실제 사용액이 더 클 수 있는지.
    pub unmetered: bool,
}
fn anthropic_provider() -> String {
    "anthropic".into()
}
/// 신선한 관측에서 켜져 있는 Claude 추가 사용량의 표시 사실. 금액은 USD뿐이다.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExtraUsageSummary {
    /// 지금 이 계정이 구독 한도 대신 추가 사용량으로 배정되는 상태(kind == "extra").
    pub active: bool,
    pub used_usd: f64,
    pub limit_usd: Option<f64>,
    /// 월 상한에 이미 닿아 쓸 수 없는지.
    pub limit_reached: bool,
}
/// 신선한 크레딧 관측이 있는 계정 묶음의 표시 사실.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreditsSummary {
    /// 지금 이 계정이 구독 한도 대신 크레딧으로 배정되는 상태(kind == "credits").
    pub active: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExpiringQuota {
    pub label: String,
    pub resets_at: i64,
    /// 안전 여유량을 뺀, 리셋 전에 쓸 수 있는 남은 %.
    pub usable_percent: f64,
    /// 리셋 전에 다 쓰려면 시간당 필요한 %.
    pub per_hour: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LaunchIntent {
    pub tool: String,
    pub model: String,
    pub cwd: String,
    pub account_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub resume_session_id: Option<String>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    /// 서비스가 인계 대상으로 확인한 재개입니다. 클라이언트 지정값은 무시하고 매 요청에서 다시 확인합니다.
    #[serde(default)]
    pub adopted: bool,
    /// `resume_session_id`의 대화를 원래 계정이 아닌 다른 계정에서 이어 간다(한도 소진 뒤 이어가기).
    /// 원래 계정과 같은 실제 계정은 배정에서 뺀다. 대화 기록 복사는 실행기가 한다.
    #[serde(default)]
    pub continue_elsewhere: bool,
    /// 실행기가 확인한 비대화형 실행(`claude -p` 등). API 크레딧 fallback은 이 값이 true일 때만 고른다.
    #[serde(default)]
    pub non_interactive: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdentityEvidence {
    pub identity_key: String,
    pub tier: String,
    pub observed_at: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchPlan {
    pub program: String,
    pub args: Vec<String>,
    pub env: std::collections::BTreeMap<String, String>,
    pub account: Account,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseGrant {
    pub session: Session,
    pub capability: String,
    pub account: Account,
    /// 공급자 수동 배정 계정을 지금 쓸 수 없어 다른 계정을 배정했는지.
    #[serde(default)]
    pub pin_unavailable: bool,
    /// 구독 한도가 남은 계정이 없어 크레딧 fallback으로 배정했는지.
    #[serde(default)]
    pub credits_fallback: bool,
    /// 구독 한도가 남은 계정이 없어 추가 사용량 fallback으로 배정했는지.
    #[serde(default)]
    pub extra_usage_fallback: bool,
    /// 구독 한도가 남은 계정이 없어 Ojak에 등록한 API 키(월 API 크레딧)로 배정했는지.
    #[serde(default)]
    pub api_credit_fallback: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub account_id: String,
    pub eligible: bool,
    pub score: Option<f64>,
    pub reasons: Vec<String>,
}
impl Candidate {
    /// 제외된 후보가 가진 사유 코드(`CODE: 설명`의 CODE)를 빌려 온 조각으로 돌려준다(중복·정렬 없음).
    /// 적격 후보의 안내 문장과 모델 한도·여유량 안내(`MODEL_LIMIT_*`, `RESERVE_*`)는 배정을 막는 사유가 아니므로 넣지 않는다.
    pub fn exclusion_codes(&self) -> impl Iterator<Item = &str> {
        self.reasons
            .iter()
            .filter(|_| !self.eligible)
            .filter_map(|reason| reason.split_once(':').map(|(code, _)| code))
            .filter(|code| !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_uppercase() || byte == b'_'))
            .filter(|code| !code.starts_with("MODEL_LIMIT") && !code.starts_with("RESERVE_"))
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub selected_account_id: Option<String>,
    /// 공급자 수동 배정 계정이 있었지만 지금 쓸 수 없어 다른 계정을 고른 경우 그 고정 계정 ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_unavailable: Option<String>,
    pub candidates: Vec<Candidate>,
    pub policy_revision: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequest {
    pub version: u32,
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}
impl RpcRequest {
    pub fn new(method: &str, params: Value) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            id: new_id(),
            method: method.into(),
            params,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}
impl ApiError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse {
    pub version: u32,
    pub id: String,
    pub result: Option<Value>,
    pub error: Option<ApiError>,
}
impl RpcResponse {
    pub fn ok(id: String, result: Value) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            id,
            result: Some(result),
            error: None,
        }
    }
    pub fn err(id: String, error: ApiError) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            id,
            result: None,
            error: Some(error),
        }
    }
}
pub fn read_frame<R: Read, T: serde::de::DeserializeOwned>(reader: &mut R) -> io::Result<T> {
    let mut size = [0; 4];
    reader.read_exact(&mut size)?;
    let len = u32::from_be_bytes(size) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::other(
            "IPC 프레임 크기가 허용 범위를 벗어났습니다",
        ));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map_err(|_| io::Error::other("IPC JSON 형식이 올바르지 않습니다"))
}
pub fn write_frame<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::other("IPC 응답 크기가 너무 큽니다"));
    }
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}
pub fn call(paths: &Paths, method: &str, params: Value) -> Result<Value, ApiError> {
    call_inner(paths, method, params, None)
}

/// 설치 복구는 승인한 프로세스와 같은 pipe 연결에만 안전 RPC를 전송한다.
#[cfg(windows)]
pub fn call_for_process(paths: &Paths, method: &str, params: Value, pid: u32) -> Result<Value, ApiError> {
    call_inner(paths, method, params, Some(pid))
}

fn call_inner(paths: &Paths, method: &str, params: Value, expected_pid: Option<u32>) -> Result<Value, ApiError> {
    let stream = connect(&paths.socket).map_err(|_| {
        ApiError::new(
            "DAEMON_UNAVAILABLE",
            "관리 서비스에 연결할 수 없습니다. 연결 설정에서 서비스를 시작하세요.",
        )
    })?;
    // 서비스가 검증하듯 클라이언트도 상대가 같은 사용자인지 확인한다. 다른 사용자가 경로를
    // 선점해 가짜 응답(실행 파일 경로 등)을 주는 것을 막는다.
    #[cfg(windows)]
    let trusted = match expected_pid {
        Some(pid) => stream.server_process_id().ok() == Some(pid),
        None => peer_is_self(&stream),
    };
    #[cfg(not(windows))]
    let trusted = peer_is_self(&stream);
    if !trusted {
        return Err(ApiError::new(
            "DAEMON_UNTRUSTED",
            "관리 서비스 연결의 상대가 현재 사용자가 아닙니다. 연결하지 않았습니다.",
        ));
    }
    #[cfg(not(windows))]
    let _ = expected_pid;
    let mut stream = stream;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(if matches!(method, "resetCredits.read" | "resetCredits.redeem") { 90 } else { 60 })))
        .map_err(|e| ApiError::new("IPC_ERROR", e.to_string()))?;
    stream
        .set_write_timeout(Some(std::time::Duration::from_secs(5)))
        .map_err(|e| ApiError::new("IPC_ERROR", e.to_string()))?;
    let request = RpcRequest::new(method, params);
    write_frame(&mut stream, &request).map_err(|e| ApiError::new("IPC_ERROR", e.to_string()))?;
    let response: RpcResponse =
        read_frame(&mut stream).map_err(|e| ApiError::new("IPC_ERROR", e.to_string()))?;
    if response.version != PROTOCOL_VERSION || response.id != request.id {
        return Err(ApiError::new(
            "PROTOCOL_MISMATCH",
            "관리 서비스 응답이 요청과 일치하지 않습니다",
        ));
    }
    if let Some(error) = response.error {
        Err(error)
    } else {
        response
            .result
            .ok_or_else(|| ApiError::new("IPC_ERROR", "관리 서비스 응답이 비어 있습니다"))
    }
}

#[cfg(test)]
mod attribution_compatibility_tests {
    use super::*;

    #[test]
    fn persisted_accounts_and_observations_without_attribution_fields_still_load() {
        let mut legacy_account = serde_json::to_value(Account::default()).unwrap();
        legacy_account
            .as_object_mut()
            .unwrap()
            .remove("ompCredentialPins");
        let account: Account = serde_json::from_value(legacy_account).unwrap();
        assert!(account.omp_credential_pins.is_empty());
        let observed: ObservedSession = serde_json::from_value(serde_json::json!({
            "id":"external","tool":"omp","process":{"pid":12,"startedAt":"100:000000","bootId":"boot"},
            "host":"terminal","verification":"observed"
        })).unwrap();
        assert!(observed.attributions.is_empty());
        assert!(observed.account_id.is_none());
    }
}

#[cfg(test)]
mod native_omp_tests {
    use super::*;

    #[test]
    fn omp_is_found_in_a_later_absolute_folder_and_relative_folders_are_ignored() {
        let dir = std::env::temp_dir().join(format!("aam-omp-find-{}", new_id()));
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        std::fs::write(dir.join("b/omp"), b"").unwrap();
        std::fs::create_dir_all(dir.join("c/omp")).unwrap();
        let found = find_omp([PathBuf::from("."), dir.join("a"), dir.join("c"), dir.join("b")].into_iter(), "omp");
        assert_eq!(found, Some(dir.join("b/omp")));
        assert_eq!(find_omp([PathBuf::from("b")].into_iter(), "omp"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
