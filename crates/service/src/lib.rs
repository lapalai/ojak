mod api_keys;
mod bridge;
mod generation;
mod diagnostics;
mod managed_sessions;
mod process;
mod quota_summary;
mod readiness;
mod reset_credits;
mod reset_provider;
mod reset_web;
mod routes;
pub mod runtime_health;
pub mod scheduler;
#[cfg(windows)]
pub mod supervisor;
mod server;
mod store;
mod tool_versions;
mod usage_sync;

use aam_protocol::*;
use process::Liveness;
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub use server::run;
#[cfg(unix)]
pub use server::supervise;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};
use store::*;

fn cancel_uninstall_metadata(connection: &rusqlite::Connection, permit: &str) -> Result<(), ApiError> {
    if metadata::<Option<String>>(connection, "uninstallPermit")?.flatten().as_deref() != Some(permit) {
        return Err(ApiError::new("UNINSTALL_PERMIT_MISMATCH", "서비스 해제 확인이 맞지 않아요."));
    }
    set_metadata(connection, "uninstallPermit", &Option::<String>::None)
}

/// 설치 도우미가 서비스의 시작 잠금을 잡고 저장소의 종료 승인을 변경한다.
/// 중지됐다는 사실만으로 lease를 만료시키거나 슬롯을 반환하지 않는다.
#[cfg(windows)]
fn stopped_uninstall<T>(
    paths: &Paths,
    operation: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    let _lifetime = server::service_lifetime_lock(paths)?;
    match service_pid(paths) {
        Err(failure) if failure.raw_os_error() == Some(2) => {}
        _ => return Err(ApiError::new("UNMANAGED_SERVICE", "서비스 종료를 확인하지 못해 설치 상태를 변경하지 않았습니다.")),
    }
    if !aam_protocol::secure::owned_by_current_user(&paths.database).unwrap_or(false) {
        return Err(ApiError::new("UNSAFE_PATH", "관리 저장소의 소유를 확인하지 못했습니다."));
    }
    let _database = aam_protocol::secure::open_read_no_follow(&paths.database)
        .map_err(|_| ApiError::new("UNSAFE_PATH", "관리 저장소의 파일 종류를 확인하지 못했습니다."))?;
    let mut connection = rusqlite::Connection::open_with_flags(&paths.database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_FULL_MUTEX).map_err(db_error)?;
    connection.busy_timeout(Duration::from_secs(5)).map_err(db_error)?;
    connection.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL;").map_err(db_error)?;
    let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0)).map_err(db_error)?;
    if version != 1 { return Err(ApiError::new("SCHEMA_VERSION_UNSUPPORTED", "관리 저장소 형식을 확인하지 못해 복구 기록을 보존했습니다.")); }
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_error)?;
    // 타임아웃으로 lease를 풀지 않는다. 다만 자손 기록이 없고 기록된 프로세스가 모두 이전 부팅의 것이라고
    // 부팅 ID로 증명되는 세션은 재부팅으로 모두 끝났으므로 반환한다(서비스 reconcile과 같은 규칙).
    // 0.11 등 이 규칙이 없던 서비스가 남긴 기록을 새 설치기가 꺼진 상태에서 정리하는 경로다. 나머지 불확실 상태는 보존한다.
    for mut record in leases(&tx)? {
        if scheduler::holds_capacity(&record.session.state)
            && record.session.state != "PREPARED"
            && record.session.background_processes.is_none()
            && process::all_from_previous_boot(&record.session.process.iter().chain(record.session.supervisor.iter()).collect::<Vec<_>>())
        {
            record.session.state = "EXITED".into();
            record.session.reason = Some("이전 부팅에서 시작된 세션입니다. 재부팅으로 실행기와 모든 자손이 종료되었으므로 슬롯을 반환합니다.".into());
            record.session.updated_at = now_ms();
            save_lease(&tx, &record)?;
        }
    }
    if leases(&tx)?.iter().any(|record| scheduler::holds_capacity(&record.session.state)) {
        return Err(ApiError::new("SESSION_BUSY", "활성·불확실 대화가 남아 설치 상태를 변경하지 않았습니다."));
    }
    let result = operation(&tx)?;
    tx.commit().map_err(db_error)?;
    Ok(result)
}

/// 실행 중인 이전 서비스(재부팅 규칙이 없던 판)가 `SESSION_BUSY`로 종료를 거절할 때만 쓴다.
/// 한 번의 쓰기 트랜잭션(IMMEDIATE) 안에서, 점유 lease가 하나 이상 있고 그 전부가 자손 기록 없이 이전 부팅에서 시작됐다고
/// 부팅 ID로 증명되면 종료 승인(`uninstallPermit`)을 저장한다. 실행 중인 이전 서비스도 배정마다 이 값을 읽어 거절하므로,
/// 검사와 신규 배정 차단이 원자적이다. 증명되지 않으면 아무것도 쓰지 않는다. 승인은 서비스를 멈춘 뒤
/// `prepare_stopped_uninstall`이 시작 잠금 아래에서 다시 검증하면서 그대로 이어 쓴다. 종료하지 못하면 호출자가 취소한다.
#[cfg(windows)]
pub fn close_admission_if_busy_only_from_previous_boot(paths: &Paths) -> Result<Option<String>, ApiError> {
    let mut connection = rusqlite::Connection::open_with_flags(&paths.database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_FULL_MUTEX).map_err(db_error)?;
    connection.busy_timeout(Duration::from_secs(5)).map_err(db_error)?;
    let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0)).map_err(db_error)?;
    if version != 1 { return Ok(None); }
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_error)?;
    let records = leases(&tx)?;
    let busy: Vec<_> = records.iter().filter(|record| scheduler::holds_capacity(&record.session.state)).collect();
    let proven = !busy.is_empty() && busy.iter().all(|record| {
        record.session.state != "PREPARED"
            && record.session.background_processes.is_none()
            && process::all_from_previous_boot(&record.session.process.iter().chain(record.session.supervisor.iter()).collect::<Vec<_>>())
    });
    if !proven { return Ok(None); }
    let permit = metadata::<Option<String>>(&tx, "uninstallPermit")?.flatten().unwrap_or_else(new_id);
    set_metadata(&tx, "uninstallPermit", &Some(&permit))?;
    tx.commit().map_err(db_error)?;
    Ok(Some(permit))
}

/// 서비스가 꺼져 있어도 저장소에 점유 lease가 없음을 증명한 경우에만 종료를 승인한다.
/// 승인을 먼저 저장하므로 저장 직후 서비스가 시작돼도 새 배정은 닫혀 있다.
#[cfg(windows)]
pub fn prepare_stopped_uninstall(paths: &Paths) -> Result<String, ApiError> {
    stopped_uninstall(paths, |tx| {
        let permit = metadata::<Option<String>>(tx, "uninstallPermit")?
            .flatten().unwrap_or_else(new_id);
        set_metadata(tx, "uninstallPermit", &Some(&permit))?;
        Ok(permit)
    })
}

/// installer 전용: 서비스가 확실히 종료된 뒤 같은 승인만 취소한다. lease·계정·인증은 변경하지 않는다.
#[cfg(windows)]
pub fn cancel_stopped_uninstall(paths: &Paths, expected_permit: Option<&str>) -> Result<(), ApiError> {
    stopped_uninstall(paths, |tx| {
        let stored = metadata::<Option<String>>(tx, "uninstallPermit")?.flatten();
        match (expected_permit, stored.as_deref()) {
            (Some(expected), Some(_)) => cancel_uninstall_metadata(tx, expected)?,
            (None, Some(current)) => cancel_uninstall_metadata(tx, current)?,
            // DB 변경 뒤 receipt 저장이 중단돼도 같은 승인으로 다시 완료할 수 있다.
            (_, None) => {}
        }
        Ok(())
    })
}

pub struct Service {
    paths: Paths,
    store: Mutex<Store>,
    refreshing: AtomicBool,
    /// 마지막으로 배정 요청이 계정·한도 미확인 때문에 조회를 시작한 시각(ms). 전체 조회 시각과 별개이며 저장하지 않는다.
    last_probe_at: AtomicI64,
    started_at: i64,
    reset_instance_id: String,
    /// 웹 초기화권 작업 대기열(메모리 전용). 재시작 뒤에는 어떤 작업도 다시 쓸 수 없다.
    reset_web: reset_web::Runtime,
    prepared_ms: i64,
    suspect_ms: i64,
    /// 백그라운드 시작 뒤에만 생긴다. 테스트용 서비스는 브릿지를 띄우지 않는다.
    bridge: OnceLock<Arc<bridge::Bridge>>,
    /// API 키 추가와 계정 삭제를 직렬화해 재등록 시 같은 Keychain 항목의 쓰기·정리가 겹치지 않게 한다.
    api_key_add_gate: parking_lot::Mutex<()>,
    /// 버전 교대 때 배경 작업을 멈춘다.
    quiesce: generation::Quiesce,
    /// 연결 받기 스위치와 관리자와의 연결(버전 교대, Unix).
    #[cfg(unix)]
    gate: aam_protocol::handoff::Gate,
    #[cfg(unix)]
    link: OnceLock<Arc<aam_protocol::handoff::Link>>,
    /// 테스트에서만 API 키 확인 요청을 공급자별 로컬 서버로 돌린다. 릴리스에는 필드 자체가 없어 사용자가 바꿀 수 없다.
    #[cfg(test)]
    api_base_override: parking_lot::Mutex<std::collections::HashMap<String, String>>,
    /// 테스트에서만 Keychain 키 삭제를 실패시켜 `account.remove`의 순서(키 먼저, 행은 성공 뒤)를 확인한다.
    #[cfg(test)]
    api_key_delete_fails: AtomicBool,
    /// Windows: 세션별 Job 핸들. 이름 있는 Job은 마지막 핸들이 닫히면 이름이 사라지므로 실행기가 살아 있는
    /// lease.started 때 열어 둔다. 서비스가 재시작되어 잃으면 종료 근거가 없으므로 슬롯을 유지한다.
    #[cfg(windows)]
    jobs: Mutex<std::collections::HashMap<String, aam_protocol::ProcessJob>>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Acquire {
    request_id: String,
    client_instance_id: String,
    intent: LaunchIntent,
    #[serde(default)]
    parent_capability: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Starting {
    session_id: String,
    capability: String,
    generation: String,
    spawn_attempt_id: String,
    supervisor: ProcessIdentity,
    evidence: IdentityEvidence,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Started {
    session_id: String,
    capability: String,
    spawn_attempt_id: String,
    process: ProcessIdentity,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LeaseAction {
    session_id: String,
    capability: String,
    exit_code: Option<i32>,
    reason: Option<String>,
    session_persisted: Option<bool>,
    background_processes: Option<Vec<ProcessIdentity>>,
    /// Codex는 시작 때 대화 ID를 정할 수 없어 실행기가 종료 뒤 찾아 보고한다(`adapters::codex_session_for`).
    #[serde(default)]
    native_session_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PolicyUpdate {
    expected_revision: u64,
    automatic: Option<bool>,
    allocation_mode: Option<AllocationMode>,
    account_priority: Option<Vec<String>>,
    provider_pins: Option<BTreeMap<String, String>>,
    safety_reserve_percent: Option<f64>,
    auto_takeover: Option<bool>,
    project_allowlist: Option<BTreeMap<String, Vec<String>>>,
    project_routes: Option<Vec<ProjectRoute>>,
    expiring_boost: Option<bool>,
    expiring_window_hours: Option<u32>,
    expiring_min_percent: Option<f64>,
    use_credits_after_limit: Option<bool>,
    use_extra_usage_after_limit: Option<bool>,
    use_api_credit_after_limit: Option<bool>,
    api_credit_monthly_limit_usd: Option<f64>,
    balance_api_credit: Option<bool>,
    use_openai_api_after_limit: Option<bool>,
    openai_api_monthly_limit_usd: Option<f64>,
    codex_credits_parallel: Option<bool>,
    codex_api_parallel: Option<bool>,
    codex_auto_reset: Option<bool>,
    /// 풀 하나 추가(`id` 생략) 또는 같은 `id` 수정.
    api_credit_grant: Option<GrantInput>,
    api_credit_grant_remove: Option<String>,
    /// 구독 계정 하나의 결제 정보 추가·수정(직접 입력). 저장된 풀은 바꾸지 않는다.
    api_credit_billing: Option<BillingInput>,
    api_credit_billing_remove: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BillingInput {
    account_id: String,
    cycle: aam_protocol::BillingCycle,
    next_billing_at: i64,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GrantInput {
    /// 이 풀의 잔액을 쓰는 API 키 계정 ID(같은 Claude Console 조직 또는 같은 OpenAI API 조직의 키). 한 풀에는 한 공급자의 키만, 다른 풀에 있는 키는 넣을 수 없다.
    account_ids: Vec<String>,
    budget_usd: f64,
    starts_at: i64,
    expires_at: i64,
    /// 사용자가 Console에서 남은 크레딧·만료일을 직접 확인했다는 표시. `true`가 아니면 거절한다.
    #[serde(default)]
    confirmed: bool,
    #[serde(default)]
    id: Option<String>,
    /// 생략하면 `exact`(사용자가 만료일을 직접 확인). `billing-estimate`는 `estimate_confirmed`와 결제 정보가 필요하다.
    #[serde(default)]
    expiry_source: aam_protocol::ExpirySource,
    /// 만료일이 결제일에서 추정한 값임을 사용자가 이해하고 동의했다는 표시.
    #[serde(default)]
    estimate_confirmed: bool,
    /// `billing-estimate`일 때 근거로 쓸 결제 정보의 구독 계정 ID.
    #[serde(default)]
    billing_account_id: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TakeoverRequest {
    tool: String,
    native_session_id: String,
}
impl TakeoverRequest {
    /// 도구와 대화 식별자의 형태만 확인합니다. 소유 계정은 실제 파일 근거로 따로 확인합니다.
    fn checked(&self) -> Result<String, ApiError> {
        if self.tool != "claude" {
            return Err(ApiError::new(
                "TAKEOVER_UNSUPPORTED",
                "확인된 대화 넘기기는 claude만 지원해요.",
            ));
        }
        let native = self.native_session_id.trim();
        if native.is_empty() || native.len() > 4096 || native.chars().any(char::is_control) {
            return Err(ApiError::new(
                "INVALID_PARAMS",
                "넘길 대화 ID가 올바르지 않아요.",
            ));
        }
        Ok(uuid::Uuid::parse_str(native)
            .map_err(|_| {
                ApiError::new(
                    "TAKEOVER_UNSUPPORTED",
                    "Claude 대화는 완전한 UUID로만 넘길 수 있어요.",
                )
            })?
            .to_string())
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Register {
    tool: String,
    label: String,
    profile_path: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountUpdate {
    id: String,
    enabled: Option<bool>,
    max_concurrency: Option<u32>,
    label: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Reclaim {
    session_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AccountRemove {
    id: String,
    /// 같은 계정의 omp 로그인(원래 공급자 자격 증명)도 broker에서 끈다. 기본은 끄지 않는다.
    #[serde(default)]
    omp_login: bool,
}
/// `account.remove`가 지울 수 있는 계정인지 한 트랜잭션 안에서 확인한다. 용량을 쥔 세션이 있으면 슬롯을 유지하려고 거절하고,
/// 막는 세션이 모두 `SUSPECT`·`ORPHANED`면 프로세스가 이미 없을 수 있다는 해제 안내를 붙인다(코드는 `SESSION_BUSY` 그대로).
fn removable_account(tx: &rusqlite::Transaction<'_>, id: &str) -> Result<Account, ApiError> {
    let removed = account(tx, id)?;
    if !matches!(removed.tool.as_str(), "claude" | "codex" | aam_adapters::api_credit::API_TOOL) {
        return Err(ApiError::new(
            "INVALID_PARAMS",
            "이 계정은 omp가 보고한 것이라 Ojak에서 연결을 끊을 수 없어요.",
        ));
    }
    expire(tx, now_ms())?;
    let all = leases(tx)?;
    let blocking: Vec<&Session> = all
        .iter()
        .map(|record| &record.session)
        .filter(|session| session.account_id == removed.id && scheduler::holds_capacity(&session.state))
        .collect();
    if !blocking.is_empty() {
        let message = match uncertain_release_hint(&blocking) {
            Some(hint) => format!("이 계정을 쓰던 대화의 종료를 확인하지 못해 연결을 끊을 수 없어요. {hint}"),
            None => "이 계정을 쓰는 대화가 남아 있어 연결을 끊을 수 없어요. 해당 대화를 종료한 뒤 다시 시도해 주세요.".into(),
        };
        return Err(ApiError::new("SESSION_BUSY", message));
    }
    Ok(removed)
}
/// 지운 공식 CLI 계정의 이메일·워크스페이스. identity 키(`<공급자>|email:<e>|workspace:<w>`)에서 읽는다.
fn identity_parts(identity: &str) -> Option<(String, String)> {
    let email = identity.split('|').find_map(|part| part.strip_prefix("email:"))?;
    let workspace = identity.split('|').find_map(|part| part.strip_prefix("workspace:"))?;
    (!email.is_empty() && !workspace.is_empty()).then(|| (email.to_lowercase(), workspace.to_owned()))
}
/// omp가 보고한 같은 계정 관측 행인지. 이메일만 같은 다른 워크스페이스는 다른 계정이다.
fn same_omp_account(row: &Account, provider: &str, email: &str, workspace: &str) -> bool {
    let workspace = format!("workspace:{workspace}");
    row.tool == "omp"
        && row.provider == provider
        && row.email.as_deref().is_some_and(|value| value.eq_ignore_ascii_case(email))
        && row.identity_key.as_deref().is_some_and(|key| key.split('|').any(|part| part == workspace))
}
/// Ojak이 만든 관리 프로필이면 지우지 않고 `AAM_HOME/trash`로 옮긴다(대화 기록 보존). 기본 프로필은 건드리지 않는다.
fn trash_managed_profile(paths: &Paths, profile: &str) -> bool {
    let profile = std::path::Path::new(profile);
    let Some(managed) = paths.profiles.canonicalize().ok() else { return false };
    if profile.parent().and_then(|parent| parent.canonicalize().ok()).as_deref() != Some(managed.as_path()) {
        return false;
    }
    let Some(name) = profile.file_name() else { return false };
    let trash = paths.home.join("trash");
    if std::fs::create_dir_all(&trash).is_err() {
        return false;
    }
    std::fs::rename(profile, trash.join(format!("{}-{}", name.to_string_lossy(), now_ms()))).is_ok()
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Explain {
    intent: LaunchIntent,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ValidateChild {
    session_id: String,
    capability: String,
    account_id: String,
    process: ProcessIdentity,
    #[serde(default)]
    root_spawn: bool,
}

fn parse<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|_| {
        ApiError::new(
            "INVALID_PARAMS",
            "요청 항목이나 형식이 맞지 않아요.",
        )
    })
}
fn value<T: Serialize>(result: T) -> Result<Value, ApiError> {
    serde_json::to_value(result)
        .map_err(|_| ApiError::new("STATE_INVALID", "응답을 만들지 못했어요."))
}

/// 조회 시작 때 읽은 행(`original`)이 저장된 최신 행(`stored`)과 같은 등록·검증 상태인지 본다.
/// 다르면 사용자 재등록이나 다른 갱신이 끼어든 것이므로 낡은 기준의 결과를 덮어쓰지 않는다.
fn scan_baseline_matches(original: &Account, stored: &Account) -> bool {
    original.identity_key == stored.identity_key
        && original.profile_path == stored.profile_path
        && original.auth_status == stored.auth_status
        && original.can_launch == stored.can_launch
        && original.verification == stored.verification
        && original.last_checked_at == stored.last_checked_at
}
/// 조회 중 저장된 진행 결과만 다음 비교의 기준으로 쓰고, 사용자 재등록은 덮지 않는다.
fn merge_scan_account(incoming: &mut Account, previous: Option<&Account>, original: Option<&Account>) -> bool {
    let Some(previous) = previous else { return original.is_none() };
    let Some(original) = original else { return false };
    if !scan_baseline_matches(original, previous) {
        return false;
    }
    incoming.enabled = previous.enabled;
    incoming.max_concurrency = previous.max_concurrency;
    if !incoming.label.starts_with(&previous.label) {
        incoming.label = previous.label.clone();
    }
    if previous.identity_key.is_some() && previous.identity_key != incoming.identity_key {
        incoming.identity_key = previous.identity_key.clone();
        incoming.can_launch = false;
        incoming.verification = "observed".into();
        incoming.reason = Some("등록된 프로필의 identity 변경을 감지했습니다. 활성 세션을 유지하고 새 배정을 차단합니다.".into());
    }
    true
}
/// 저장 시점의 해제 기록에 이 프로필이 있는지. 새 행을 만들 때만 쓴다(이미 있는 행은 사용자가 다시 연결한 것이다).
fn is_dismissed(dismissed: &[DismissedProfile], incoming: &Account) -> bool {
    incoming.profile_path.as_deref().is_some_and(|path| {
        dismissed.iter().any(|entry| entry.tool == incoming.tool && entry.path == path)
    })
}
fn config_ms(name: &str, default: i64, min: i64, max: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}
fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_:./".contains(&byte))
}
fn validate_intent(intent: &LaunchIntent) -> Result<(), ApiError> {
    if !["claude", "codex"].contains(&intent.tool.as_str())
        || !safe_id(&intent.model)
        || intent.cwd.len() > 4096
        || !std::path::Path::new(&intent.cwd).is_absolute()
        || intent.cwd.contains('\0')
    {
        return Err(ApiError::new(
            "INVALID_INTENT",
            "지원 도구, 정확한 모델 ID, 절대 프로젝트 경로가 필요해요.",
        ));
    }
    Ok(())
}
/// 삭제한 계정을 가리키는 정책 항목(기본 계정·우선순위·프로젝트 허용)을 정리합니다.
/// 고정 규칙은 fail-closed로 남기고, 하나라도 바뀌면 true를 돌려 revision 증가를 맡깁니다.
/// API 키 계정은 정책의 고정·순서·프로젝트 허용 대상이 될 수 없다. 구독 소진 뒤 fallback으로만 배정된다.
fn reject_api_account(account: &Account) -> Result<(), ApiError> {
    if account.tool == aam_adapters::api_credit::API_TOOL {
        return Err(ApiError::new("INVALID_PARAMS", "API 키 계정은 직접 고르거나 순서를 정할 수 없어요. 구독 한도를 모두 쓴 뒤에만 쓰여요."));
    }
    Ok(())
}
fn forget_account(policy: &mut Policy, id: &str) -> bool {
    // 결제 정보는 연결한 구독 계정이 사라지면 근거를 잃는다. 이미 저장된 풀은 그대로 둔다(추정 근거는 `estimate_drift`로 드러난다).
    let billings = policy.api_credit_billings.len();
    policy.api_credit_billings.retain(|billing| billing.account_id != id);
    let billing = billings != policy.api_credit_billings.len();
    // 풀은 건드리지 않는다: 지운 키로 늦게 끝나는 요청도 그 풀의 잔액을 쓴 것이라 같은 풀에 계속 더한다. 화면은 없는 키를 표시하고,
    // 다음 수정 때 등록된 키만 다시 보내므로 그때 빠진다.
    let preferred = policy.provider_pins.len();
    policy.provider_pins.retain(|_, value| value != id);
    let priority = policy.account_priority.len();
    policy.account_priority.retain(|value| value != id);
    let allowlist = policy.project_allowlist.remove(id).is_some();
    billing
        || allowlist
        || preferred != policy.provider_pins.len()
        || priority != policy.account_priority.len()
}
fn authorize(record: &LeaseRecord, capability: &str) -> Result<(), ApiError> {
    let matches = record
        .capability
        .as_bytes()
        .iter()
        .zip(capability.as_bytes())
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
        && record.capability.len() == capability.len();
    if !matches {
        return Err(ApiError::new(
            "LEASE_FORBIDDEN",
            "이 대화를 제어할 권한이 없어요.",
        ));
    }
    Ok(())
}
fn terminal(session: &Session) -> bool {
    !scheduler::holds_capacity(&session.state)
}
/// 슬롯을 쥔 대화가 모두 `SUSPECT`·`ORPHANED`면 프로세스가 이미 사라졌는데 확인만 못 한 것일 수 있다.
/// 그때 `SESSION_BUSY` 문장에 덧붙일 해제 안내를 돌려준다(하나라도 진행 중이면 `None`). 해제는 `lease.reclaim`이 종료를 직접 확인한 뒤에만 받는다.
pub(crate) fn uncertain_release_hint(blocking: &[&Session]) -> Option<String> {
    let first = blocking.first()?;
    if !blocking.iter().all(|session| matches!(session.state.as_str(), "SUSPECT" | "ORPHANED")) {
        return None;
    }
    let rest = blocking.len() - 1;
    let more = if rest > 0 { format!(" 나머지 {rest}개도 같은 방법으로 해제해 주세요.") } else { String::new() };
    Some(format!(
        "대화의 프로세스가 이미 사라졌을 수 있어요. 터미널을 닫았다면 `aam session release {}`을 실행하거나 앱의 세션 화면에서 해제해 주세요.{more}",
        first.id
    ))
}
fn expire(connection: &rusqlite::Connection, now: i64) -> Result<(), ApiError> {
    for mut record in prepared_leases(connection)? {
        if record.session.state == "PREPARED" && now >= record.expires_at {
            record.session.state = "ABORTED".into();
            record.session.reason =
                Some("시작 전 예약이 끝났어요. 다시 요청해 주세요.".into());
            record.session.updated_at = now;
            save_lease(connection, &record)?;
        }
    }
    Ok(())
}

impl Service {
    pub fn open(paths: Paths) -> Result<Arc<Self>, ApiError> {
        let store = Store::open(&paths.database)?;
        Ok(Arc::new(Self {
            paths,
            store: Mutex::new(store),
            refreshing: AtomicBool::new(false),
            last_probe_at: AtomicI64::new(0),
            started_at: now_ms(),
            reset_instance_id: new_id(),
            reset_web: Default::default(),
            prepared_ms: config_ms("AAM_PREPARED_TIMEOUT_MS", 30_000, 1_000, 300_000),
            suspect_ms: config_ms("AAM_SUSPECT_THRESHOLD_MS", 45_000, 10_000, 600_000),
            bridge: OnceLock::new(),
            api_key_add_gate: parking_lot::Mutex::new(()),
            quiesce: Default::default(),
            #[cfg(unix)]
            gate: Default::default(),
            #[cfg(unix)]
            link: OnceLock::new(),
            #[cfg(test)]
            api_base_override: parking_lot::Mutex::new(Default::default()),
            #[cfg(test)]
            api_key_delete_fails: AtomicBool::new(false),
            #[cfg(windows)]
            jobs: Mutex::new(std::collections::HashMap::new()),
        }))
    }
    /// 저장소의 다른 소유자가 연 채 남은 API 요청 가운데, 그 프로세스가 이미 끝난 것을 확정한다.
    pub(crate) fn settle_dead_requests(&self) {
        let own = self.instance_owner();
        let alive = |owner: &str| owner == own || owner.split(':').next().and_then(|pid| pid.parse().ok()).is_some_and(generation::overlapping);
        if let Err(error) = self.lock().and_then(|mut store| store::settle_abandoned_api_requests(&mut store.connection, &alive, now_ms())) {
            eprintln!("{}: {}", error.code, error.message);
        }
    }
    /// 이 서비스 프로세스의 이름. API 요청을 연 프로세스가 아직 살아 있는지 가르는 데 쓴다.
    pub(crate) fn instance_owner(&self) -> String {
        format!("{}:{}", std::process::id(), self.reset_instance_id)
    }
    fn lock(&self) -> Result<MutexGuard<'_, Store>, ApiError> {
        self.store.lock().map_err(|_| {
            ApiError::new(
                "SERVICE_UNHEALTHY",
                "서비스 상태 잠금에 문제가 생겼어요. 서비스를 다시 시작해 주세요.",
            )
        })
    }
    pub fn snapshot(&self) -> Result<Snapshot, ApiError> {
        // 계정 카탈로그만 짧게 읽고 파일·OS 관측은 DB 잠금 밖에서 수행합니다.
        let catalog = {
            let store = self.lock()?;
            accounts(&store.connection)?
        };
        self.snapshot_with_observations(aam_adapters::discover_sessions(&self.paths, &catalog))
    }
    /// 관측 세션 없이 저장된 상태만 읽는다. 트레이처럼 관측 세션을 쓰지 않는 주기 조회용이다. 프로세스 관측은
    /// Windows에서 조회 한 번에 수십~수백 ms의 커널 호출이라, 쓰지 않는 쪽까지 돌리면 서비스가 쉬지 못한다.
    fn stored_snapshot(&self) -> Result<Snapshot, ApiError> {
        self.snapshot_with_observations(aam_adapters::ObservedScan::default())
    }
    fn snapshot_with_observations(
        &self,
        mut observed: aam_adapters::ObservedScan,
    ) -> Result<Snapshot, ApiError> {
        // Bridge는 서비스 DB도 사용한다. 두 잠금을 동시에 잡지 않는다.
        let bridge = self.bridge.get().map(|bridge| bridge.status());
        // DB 사실은 한 번의 잠금 안에서 일관되게 읽고, 잠금을 놓은 뒤에 변환·중복 제거·요약을 수행한다.
        let (policy, mut accounts, sessions, mut notices, uninstalling, stored_takeovers, tools, last_refresh_at, api_removed, openai_removed, ledger) = {
            let store = self.lock()?;
            let stored_policy = policy(&store.connection)?;
            let ledger = store::api_ledger(&store.connection, &stored_policy, now_ms())?;
            (
                stored_policy,
                accounts(&store.connection)?,
                snapshot_sessions(&store.connection, 200)?,
                notices(&store.connection)?,
                metadata::<Option<String>>(&store.connection, "uninstallPermit")?.flatten().is_some(),
                takeovers(&store.connection)?,
                tools(&store.connection)?,
                metadata(&store.connection, "lastRefreshAt")?,
                store::api_credit_removed(&store.connection, aam_adapters::api_credit::ApiProvider::Anthropic, now_ms())?,
                store::api_credit_removed(&store.connection, aam_adapters::api_credit::ApiProvider::OpenAi, now_ms())?,
                ledger,
            )
        };
        let now = now_ms();
        for account in &mut accounts {
            for bucket in &mut account.buckets {
                if bucket.status == "known"
                    && (bucket.observed_at <= 0
                        || now.saturating_sub(bucket.observed_at)
                            > policy
                                .stale_after_seconds
                                .saturating_mul(1000)
                                .min(i64::MAX as u64) as i64
                        || bucket.resets_at.is_some_and(|reset| reset <= now))
                {
                    bucket.status = "stale".into();
                }
            }
        }
        // 동일 PID만으로 합치지 않으며 관측값은 저장하거나 예약 용량에 넣지 않습니다.
        observed.sessions.retain(|observed| {
            !sessions.iter().any(|managed| {
                managed.process.as_ref() == Some(&observed.process)
                    || managed.supervisor.as_ref() == Some(&observed.process)
                    || managed
                        .background_processes
                        .as_ref()
                        .is_some_and(|background| background.contains(&observed.process))
            })
        });
        notices.extend(observed.notices);
        if uninstalling {
            notices.push(Notice { id: "admission-disabled".into(), level: "warning".into(), title: "서비스 해제 준비 중".into(), message: "새 배정을 잠시 멈췄어요. 해제를 취소하거나 서비스를 다시 설치하면 다시 열려요.".into() });
        }
        // 이미 관리 세션이 생긴 인계 기록은 화면에서 제외합니다.
        let adopted: Vec<Takeover> = stored_takeovers
            .into_iter()
            .filter(|record| {
                !sessions.iter().any(|session| {
                    session.tool == record.tool
                        && session.native_session_id.as_deref()
                            == Some(record.native_session_id.as_str())
                })
            })
            .collect();
        let quota_summaries = quota_summary::summaries_with(&accounts, &policy, bridge.as_ref().map_or(&[], |status| status.blocks.as_slice()), now, &ledger);
        let api_credit_grants = scheduler::grant_statuses(&policy, &ledger, &accounts, now);
        let api_credit_estimates = scheduler::credit_estimates(&api_credit_grants, &accounts);
        let managed: Vec<(String, String)> = sessions
            .iter()
            .filter(|session| session.state == "ACTIVE" && session.model != aam_protocol::NATIVE_DEFAULT_MODEL)
            .filter_map(|session| accounts.iter().find(|account| account.id == session.account_id).map(|account| (account.provider.clone(), session.model.clone())))
            .collect();
        let model_routes = self.bridge.get().map_or_else(Vec::new, |bridge| bridge.model_routes(&accounts, &policy, &ledger, &managed, now));
        let api_credit_billings = scheduler::billing_statuses(&policy, &accounts, now);
        Ok(Snapshot {
            version: PROTOCOL_VERSION,
            generated_at: now,
            service_started_at: self.started_at,
            accounts,
            tools,
            sessions,
            observed_sessions: observed.sessions,
            policy,
            notices,
            refreshing: self.refreshing.load(Ordering::Acquire),
            last_refresh_at,
            takeovers: adopted,
            quota_summaries,
            api_credit_removed: (api_removed.used_usd > 0.0 || api_removed.unmetered_requests > 0).then_some(api_removed),
            openai_api_removed: (openai_removed.used_usd > 0.0 || openai_removed.unmetered_requests > 0).then_some(openai_removed),
            api_credit_grants,
            api_credit_billings,
            api_credit_estimates,
            model_routes,
            service_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        })
    }
    pub fn dispatch(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, ApiError> {
        match method {
            // `observe: false`는 관측 세션을 건너뛴다(응답의 observedSessions가 비고 관측 알림도 없다).
            "status.read" if params.get("observe").and_then(Value::as_bool) == Some(false) => value(self.stored_snapshot()?),
            "status.read" => value(self.snapshot()?),
            "resetCredits.read" => value(self.reset_read(parse(params)?)?),
            "resetCredits.redeem" => value(self.reset_redeem(parse(params)?)?),
            "resetWeb.connect" | "resetWeb.disconnect" | "resetWeb.status" | "resetWeb.request" | "resetWeb.poll" | "resetWeb.complete" => self.reset_web_rpc(method, params),
            "quota.refresh" => {
                // 사용자가 직접 누른 새로고침만 omp의 5분 보고 캐시를 건너뛴다. 정기 조회는 캐시를 존중한다.
                self.start_refresh_with(params.get("force").and_then(Value::as_bool).unwrap_or(false));
                value(if params.get("observe").and_then(Value::as_bool) == Some(false) {
                    self.stored_snapshot()?
                } else {
                    self.snapshot()?
                })
            }
            "service.prepareUninstall" => self.prepare_uninstall(params),
            "service.cancelUninstall" => self.cancel_uninstall(params),
            "service.resumeAdmission" => {
                let store = self.lock()?;
                set_metadata(
                    &store.connection,
                    "uninstallPermit",
                    &Option::<String>::None,
                )?;
                Ok(serde_json::json!({"resumed": true}))
            }
            "route.resolve" | "route.explain" => {
                let mut request: Explain = parse(params)?;
                validate_intent(&request.intent)?;
                let configured = self.configured_for(&request.intent)?;
                let store = self.lock()?;
                let sessions: Vec<_> = leases(&store.connection)?
                    .into_iter()
                    .map(|record| record.session)
                    .collect();
                let accounts = accounts(&store.connection)?;
                let stored = policy(&store.connection)?;
                self.normalize_resume(
                    &mut request.intent,
                    &sessions,
                    &accounts,
                    &takeovers(&store.connection)?,
                    stored.auto_takeover,
                )?;
                if method == "route.resolve" {
                    return value(routes::resolve(
                        &accounts,
                        &sessions,
                        &policy(&store.connection)?,
                        &request.intent,
                    )?);
                }
                let current_policy = policy(&store.connection)?;
                let now = now_ms();
                let ledger = store::api_ledger(&store.connection, &current_policy, now)?;
                value(scheduler::decide_with(
                    &accounts,
                    &sessions,
                    &current_policy,
                    &request.intent,
                    now,
                    &configured,
                    &ledger,
                )?)
            }
            "takeover.adopt" => value(self.adopt_takeover(parse(params)?)?),
            "takeover.release" => self.release_takeover(parse(params)?),
            "lease.validate-child" => value(self.validate_child(parse(params)?)?),
            "policy.update" => value(self.update_policy(parse(params)?)?),
            "service.handoff" => self.request_handoff(),
            "bridge.status" => value(bridge::status_or_inactive(self.bridge.get())?),
            "hub.accounts" => Ok(bridge::hub_accounts_or_empty(self.bridge.get())),
            "hub.load" => bridge::hub_load(self.bridge.get(), &params),
            "hub.status" => Ok(bridge::hub_status(self.bridge.get(), &self.paths)),
            "hub.approvals" => bridge::hub_approvals_rpc(&self.paths),
            "hub.approve" => {
                let request: bridge::HubApprove = parse(params)?;
                bridge::hub_approve_rpc(&self.paths, request.code())
            }
            "hub.setAccountEnabled" => bridge::hub_set_account_enabled(self.bridge.get(), &self.paths, parse(params)?),
            "hub.failover" => bridge::hub_failover_answer(self.bridge.get(), &self.paths, parse(params)?),
            "bridge.restartGateways" => match self.bridge.get() {
                Some(bridge) => Ok(serde_json::json!({ "stopped": bridge.restart_gateways()? })),
                None => Ok(serde_json::json!({ "stopped": 0 })),
            },
            "diagnostics.export" => diagnostics::export(self, parse(params)?),
            "account.register" => value(self.register(parse(params)?)?),
            "account.remove" => self.remove_account(parse(params)?),
            "account.update" => value(self.update_account(parse(params)?)?),
            "account.apiKeyAdd" => value(self.api_key_add(parse(params)?)?),
            "apiCredit.record" => self.api_credit_record(parse(params)?),
            "lease.acquire" => {
                let request: Acquire = parse(params)?;
                validate_intent(&request.intent)?;
                let configured = self.configured_for(&request.intent)?;
                let planning = self.planning(&request)?;
                let refresh = self.refresh_plan(&request.request_id, planning.as_ref(), &configured)?;
                if refresh.start {
                    if refresh.probe {
                        self.last_probe_at.store(now_ms(), Ordering::Release);
                    }
                    self.start_refresh();
                }
                if refresh.wait {
                    // 스케줄러가 이 요청에 계정을 고를 수 있게 되면 다른 공급자의 느린 조회를 기다리지 않는다. 상한은 20초다.
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while self.refreshing.load(Ordering::Acquire)
                        && Instant::now() < deadline
                        && self.refresh_plan(&request.request_id, planning.as_ref(), &configured)?.wait
                    {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                value(self.acquire(request, now_ms())?)
            }
            "lease.starting" => value(self.starting(parse(params)?, now_ms())?),
            "lease.started" => value(self.started(parse(params)?, now_ms())?),
            "lease.heartbeat" => value(self.heartbeat(parse(params)?, now_ms())?),
            "lease.release" => value(self.finish(parse(params)?, false, now_ms())?),
            "lease.abort" => value(self.finish(parse(params)?, true, now_ms())?),
            "lease.reclaim" => value(self.reclaim(parse(params)?)?),
            _ => Err(ApiError::new(
                "METHOD_NOT_FOUND",
                "지원하지 않는 요청이에요.",
            )),
        }
    }
    /// 새 배정을 닫고 종료 승인(permit)을 저장한다. 기본은 점유 lease가 하나라도 있으면 `SESSION_BUSY`로 거절하고 아무것도 쓰지 않는다
    /// (설치 해제·중지·업데이트). `{"restart": true}`는 서비스를 다시 시작하려는 호출이 사용자 동의를 받은 경우에만 쓴다. 다시 시작은
    /// lease를 지우거나 반환하지 않고(프로세스는 실행기 소속이라 서비스와 함께 죽지 않는다) 새 서비스가 `reconcile(true)`로 이어받으므로,
    /// 점유 lease를 거절 사유로 보지 않고 새 배정만 막는다. 이 매개변수를 모르는 예전 서비스는 무시하고 기존대로 거절한다.
    fn prepare_uninstall(&self, params: Value) -> Result<Value, ApiError> {
        let restart = params.get("restart").and_then(Value::as_bool) == Some(true);
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        expire(&tx, now_ms())?;
        let all = leases(&tx)?;
        let blocking: Vec<&Session> = all.iter()
            .map(|record| &record.session)
            .filter(|session| scheduler::holds_capacity(&session.state))
            .collect();
        let active = blocking.iter().filter(|session| session.state == "ACTIVE").count();
        let uncertain = blocking.len() - active;
        if !restart && active + uncertain > 0 {
            let message = match uncertain_release_hint(&blocking) {
                Some(hint) => format!("Ojak이 관리하는 대화 {uncertain}개가 종료 확인 중이라 사용을 중지할 수 없어요. {hint}"),
                None => format!("Ojak이 관리하는 공식 CLI 대화가 남아 있어 사용을 중지할 수 없어요 (실행 중 {active}개, 시작·종료 확인 중 {uncertain}개). 해당 Claude·Codex 터미널에서 대화를 종료한 뒤 다시 시도해 주세요. 대화를 유지하려면 '앱만 닫기'를 선택해 주세요."),
            };
            return Err(ApiError::new("SESSION_BUSY", message));
        }
        let permit = metadata::<Option<String>>(&tx, "uninstallPermit")?
            .flatten()
            .unwrap_or_else(new_id);
        set_metadata(&tx, "uninstallPermit", &Some(&permit))?;
        tx.commit().map_err(db_error)?;
        Ok(serde_json::json!({"safe": true, "permit": permit}))
    }
    fn cancel_uninstall(&self, params: Value) -> Result<Value, ApiError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Cancel {
            permit: String,
        }
        let request: Cancel = parse(params)?;
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        cancel_uninstall_metadata(&tx, request.permit.as_str())?;
        tx.commit().map_err(db_error)?;
        Ok(serde_json::json!({"cancelled": true}))
    }
    fn update_policy(&self, request: PolicyUpdate) -> Result<Policy, ApiError> {
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let mut current = policy(&tx)?;
        let mut confirmed_keys: Option<Vec<String>> = None;
        if current.revision != request.expected_revision {
            return Err(ApiError::new(
                "POLICY_CONFLICT",
                "다른 창에서 설정을 바꿨어요. 최신 상태를 읽고 다시 시도해 주세요.",
            ));
        }
        if let Some(priority) = request.account_priority {
            let mut seen = std::collections::HashSet::with_capacity(priority.len());
            for id in &priority {
                if !seen.insert(id) {
                    return Err(ApiError::new(
                        "INVALID_PARAMS",
                        "계정 순서에 같은 계정을 두 번 넣을 수 없어요.",
                    ));
                }
                reject_api_account(&account(&tx, id)?)?;
            }
            current.account_priority = priority;
        }
        if let Some(mode) = request.allocation_mode {
            current.allocation_mode = mode;
        }
        if let Some(reserve) = request.safety_reserve_percent {
            if !reserve.is_finite() || !(0.0..100.0).contains(&reserve) {
                return Err(ApiError::new(
                    "INVALID_PARAMS",
                    "안전 잔여량은 0 이상 100 미만이어야 해요.",
                ));
            }
            current.safety_reserve_percent = reserve;
        }
        if let Some(use_credits) = request.use_credits_after_limit {
            current.use_credits_after_limit = use_credits;
        }
        if let Some(use_extra) = request.use_extra_usage_after_limit {
            current.use_extra_usage_after_limit = use_extra;
        }
        if let Some(use_api) = request.use_api_credit_after_limit {
            current.use_api_credit_after_limit = use_api;
        }
        if let Some(limit) = request.api_credit_monthly_limit_usd {
            if !limit.is_finite() || !(1.0..=100_000.0).contains(&limit) {
                return Err(ApiError::new(
                    "INVALID_PARAMS",
                    "API 크레딧 월 상한은 1~100,000달러여야 해요.",
                ));
            }
            current.api_credit_monthly_limit_usd = limit;
        }
        if let Some(use_openai) = request.use_openai_api_after_limit {
            current.use_openai_api_after_limit = use_openai;
        }
        if let Some(limit) = request.openai_api_monthly_limit_usd {
            if !limit.is_finite() || !(1.0..=100_000.0).contains(&limit) {
                return Err(ApiError::new(
                    "INVALID_PARAMS",
                    "OpenAI API 월 상한은 1~100,000달러여야 해요.",
                ));
            }
            current.openai_api_monthly_limit_usd = limit;
        }
        if let Some(balance) = request.balance_api_credit {
            current.balance_api_credit = balance;
        }
        if let Some(parallel) = request.codex_credits_parallel {
            current.codex_credits_parallel = parallel;
        }
        if let Some(parallel) = request.codex_api_parallel {
            current.codex_api_parallel = parallel;
        }
        if let Some(auto_reset) = request.codex_auto_reset {
            current.codex_auto_reset = auto_reset;
        }
        // 결제 정보는 풀보다 먼저 처리해 한 번의 요청에서 같이 보낸 값으로 추정 만료일을 검증한다.
        // 결제 정보를 바꿔도 이미 저장된 풀(만료일·예산·사용액)은 건드리지 않는다.
        if let Some(account_id) = request.api_credit_billing_remove {
            let before = current.api_credit_billings.len();
            current.api_credit_billings.retain(|billing| billing.account_id != account_id);
            if current.api_credit_billings.len() == before {
                return Err(ApiError::new("INVALID_PARAMS", "지울 결제 정보를 찾지 못했어요."));
            }
        }
        if let Some(input) = request.api_credit_billing {
            let now = now_ms();
            let linked = account(&tx, &input.account_id)?;
            if !scheduler::is_billing_account(&linked) {
                return Err(ApiError::new("INVALID_PARAMS", "결제 정보는 Anthropic 구독(Claude) 계정에만 연결할 수 있어요."));
            }
            let horizon_days: i64 = match input.cycle {
                aam_protocol::BillingCycle::Monthly => 35,
                aam_protocol::BillingCycle::Annual => 367,
            };
            if input.next_billing_at <= now || input.next_billing_at > now.saturating_add(horizon_days * 86_400_000) {
                return Err(ApiError::new(
                    "INVALID_PARAMS",
                    "다음 결제일은 지금 이후여야 하고 월 결제는 35일, 연 결제는 367일 안이어야 해요.",
                ));
            }
            let saved = aam_protocol::ApiCreditBilling { account_id: input.account_id, cycle: input.cycle, next_billing_at: input.next_billing_at, updated_at: now };
            match current.api_credit_billings.iter_mut().find(|billing| billing.account_id == saved.account_id) {
                Some(existing) => *existing = saved,
                None => current.api_credit_billings.push(saved),
            }
        }
        if let Some(id) = request.api_credit_grant_remove {
            let before = current.api_credit_grants.len();
            current.api_credit_grants.retain(|grant| grant.id != id);
            if current.api_credit_grants.len() == before {
                return Err(ApiError::new("INVALID_PARAMS", "지울 API 크레딧 풀을 찾지 못했어요."));
            }
        }
        if let Some(input) = request.api_credit_grant {
            let now = now_ms();
            if !input.confirmed {
                return Err(ApiError::new(
                    "API_CREDIT_GRANT_CONFIRM_REQUIRED",
                    "Console에서 남은 크레딧과 만료일을 직접 확인했다고 표시해야 저장할 수 있어요.",
                ));
            }
            const MAX_SPAN_MS: i64 = 366 * 86_400_000;
            if !input.budget_usd.is_finite() || !(0.01..=1_000_000.0).contains(&input.budget_usd) {
                return Err(ApiError::new("INVALID_PARAMS", "API 크레딧 예산은 0.01~1,000,000달러여야 해요."));
            }
            if input.starts_at < 0
                || input.expires_at <= input.starts_at
                || input.expires_at <= now
                || input.expires_at - input.starts_at > MAX_SPAN_MS
                || input.starts_at > now.saturating_add(MAX_SPAN_MS)
            {
                return Err(ApiError::new(
                    "INVALID_PARAMS",
                    "API 크레딧 기간은 아직 끝나지 않았고 시작이 만료보다 앞서며 366일을 넘지 않아야 해요.",
                ));
            }
            // 같은 id는 기존 풀의 수정이라 쓴 금액을 이어 간다. id를 생략하면 새 풀이고 0부터 센다.
            let id = match input.id {
                Some(id) if current.api_credit_grants.iter().any(|grant| grant.id == id) => id,
                Some(_) => return Err(ApiError::new("INVALID_PARAMS", "수정할 API 크레딧 풀을 찾지 못했어요. 새로 입력해 주세요.")),
                None => new_id(),
            };
            let mut account_ids = input.account_ids;
            account_ids.sort();
            account_ids.dedup();
            if account_ids.is_empty() {
                return Err(ApiError::new("INVALID_PARAMS", "풀에 넣을 API 키를 하나 이상 골라 주세요."));
            }
            let all = accounts(&tx)?;
            // 풀 하나는 한 조직의 잔액이라 한 공급자의 키만 담는다(Claude Console 조직 또는 OpenAI API 조직).
            let mut pool_provider: Option<aam_adapters::api_credit::ApiProvider> = None;
            for key in &account_ids {
                let Some(provider) = all
                    .iter()
                    .find(|account| &account.id == key && account.tool == aam_adapters::api_credit::API_TOOL)
                    .and_then(|account| aam_adapters::api_credit::ApiProvider::of(&account.provider))
                else {
                    return Err(ApiError::new("INVALID_PARAMS", "풀에는 등록된 API 키만 넣을 수 있어요."));
                };
                if pool_provider.replace(provider).is_some_and(|first| first != provider) {
                    return Err(ApiError::new("INVALID_PARAMS", "한 풀에는 같은 공급자의 API 키만 넣을 수 있어요."));
                }
                // 같은 잔액을 두 풀에서 세지 않도록 키 하나는 풀 하나에만 둔다.
                if current.api_credit_grants.iter().any(|grant| grant.id != id && grant.account_ids.contains(key)) {
                    return Err(ApiError::new("API_CREDIT_KEY_IN_OTHER_POOL", "이미 다른 API 크레딧 풀에 들어 있는 키예요. 그 풀에서 먼저 빼 주세요."));
                }
            }
            let revised = current.api_credit_grants.iter().find(|grant| grant.id == id);
            let billing_estimate = match input.expiry_source {
                aam_protocol::ExpirySource::Exact => {
                    // 추정 만료일이 사용자 확인 없이 정확한 날짜로 바뀌지 않게, 날짜를 그대로 둔 채 근거만 바꾸는 수정은 거절한다.
                    if revised.is_some_and(|grant| {
                        grant.expiry_source == aam_protocol::ExpirySource::BillingEstimate && grant.expires_at == input.expires_at
                    }) {
                        return Err(ApiError::new(
                            "API_CREDIT_EXPIRY_SOURCE_REQUIRED",
                            "추정한 만료일을 그대로 확정할 수 없어요. Console에서 확인한 만료일로 바꿔 입력하거나 추정으로 다시 동의해 주세요.",
                        ));
                    }
                    None
                }
                aam_protocol::ExpirySource::BillingEstimate => {
                    // 결제 정보는 Anthropic 구독 계정에만 있다. OpenAI 크레딧은 Platform의 Credit grants 화면에 만료일이 나오므로 추정하지 않는다.
                    if pool_provider != Some(aam_adapters::api_credit::ApiProvider::Anthropic) {
                        return Err(ApiError::new(
                            "API_CREDIT_ESTIMATE_UNAVAILABLE",
                            "OpenAI 크레딧의 만료일은 결제일로 추정하지 않아요. OpenAI Platform의 Credit grants에 나온 만료일을 직접 입력해 주세요.",
                        ));
                    }
                    let unavailable = || ApiError::new(
                        "API_CREDIT_ESTIMATE_UNAVAILABLE",
                        "월 결제 구독 계정의 미래 결제일이 저장돼 있어야 추정할 수 있어요. 연 결제 갱신일은 월 크레딧 만료일로 쓰지 않아요.",
                    );
                    let billing = input
                        .billing_account_id
                        .as_deref()
                        .and_then(|account_id| current.api_credit_billings.iter().find(|billing| billing.account_id == account_id))
                        .ok_or_else(unavailable)?;
                    if scheduler::billing_estimate_block(billing, &all, now).is_some() {
                        return Err(unavailable());
                    }
                    if !input.estimate_confirmed {
                        return Err(ApiError::new(
                            "API_CREDIT_ESTIMATE_CONFIRM_REQUIRED",
                            "만료일이 결제일에서 추정한 값임을 확인하고 동의해야 저장할 수 있어요.",
                        ));
                    }
                    if input.expires_at != billing.next_billing_at {
                        return Err(ApiError::new("INVALID_PARAMS", "추정 만료일은 저장된 다음 결제 시각과 같아야 해요."));
                    }
                    Some(aam_protocol::ApiCreditBillingBasis { account_id: billing.account_id.clone(), next_billing_at: billing.next_billing_at })
                }
            };
            confirmed_keys = Some(account_ids.clone());
            let saved = ApiCreditGrant {
                id: id.clone(),
                account_ids,
                budget_usd: input.budget_usd,
                starts_at: input.starts_at,
                expires_at: input.expires_at,
                confirmed_at: now,
                source: "manual".into(),
                expiry_source: input.expiry_source,
                billing_estimate,
            };
            match current.api_credit_grants.iter_mut().find(|grant| grant.id == id) {
                Some(existing) => *existing = saved,
                None => current.api_credit_grants.push(saved),
            }
        }
        // 지금 풀 목록에 없는 풀의 사용액은 더 쓰이지 않는다(삭제한 풀). 새 풀은 행이 없어 0부터 센다.
        let live: Vec<&str> = current.api_credit_grants.iter().map(|grant| grant.id.as_str()).collect();
        let stale: Vec<String> = {
            let mut statement = tx.prepare("SELECT grant_id FROM api_credit_grant_usage").map_err(db_error)?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0)).map_err(db_error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(db_error)?.into_iter().filter(|id| !live.contains(&id.as_str())).collect()
        };
        for id in stale {
            tx.execute("DELETE FROM api_credit_grant_usage WHERE grant_id=?1", [&id]).map_err(db_error)?;
        }
        if let Some(boost) = request.expiring_boost {
            current.expiring_boost = boost;
        }
        if let Some(hours) = request.expiring_window_hours {
            if !(1..=168).contains(&hours) {
                return Err(ApiError::new("INVALID_PARAMS", "곧 리셋 기준은 1~168시간이어야 해요."));
            }
            current.expiring_window_hours = hours;
        }
        if let Some(percent) = request.expiring_min_percent {
            if !percent.is_finite() || !(1.0..=100.0).contains(&percent) {
                return Err(ApiError::new("INVALID_PARAMS", "알림 기준 잔여량은 1~100%여야 해요."));
            }
            current.expiring_min_percent = percent;
        }
        if let Some(pins) = request.provider_pins {
            for (provider, id) in &pins {
                let account = account(&tx, id)?;
                reject_api_account(&account)?;
                if aam_protocol::pin_provider(&account.provider) != provider
                    || aam_protocol::pin_provider(provider) != provider
                {
                    return Err(ApiError::new(
                        "INVALID_PARAMS",
                        "직접 고른 계정과 공급자가 맞지 않아요.",
                    ));
                }
            }
            current.provider_pins = pins;
        }
        if let Some(allowlist) = request.project_allowlist {
            if allowlist.len() > 1024 {
                return Err(ApiError::new(
                    "INVALID_PARAMS",
                    "프로젝트 제한은 계정 1,024개까지 설정할 수 있어요.",
                ));
            }
            let mut canonical = BTreeMap::new();
            for (id, roots) in allowlist {
                reject_api_account(&account(&tx, &id)?)?;
                if roots.len() > 64 {
                    return Err(ApiError::new(
                        "INVALID_PARAMS",
                        "계정별 프로젝트 허용 폴더는 최대 64개입니다.",
                    ));
                }
                let mut directories = Vec::with_capacity(roots.len());
                for root in roots {
                    let resolved = scheduler::canonical_directory(&root)?;
                    let directory = resolved.to_str().ok_or_else(|| {
                        ApiError::new(
                            "INVALID_PROJECT",
                            "프로젝트 경로를 문자로 표현할 수 없습니다.",
                        )
                    })?;
                    if directory.len() > 4096 {
                        return Err(ApiError::new(
                            "INVALID_PROJECT",
                            "프로젝트 경로가 너무 깁니다.",
                        ));
                    }
                    directories.push(directory.to_owned());
                }
                directories.sort();
                directories.dedup();
                canonical.insert(id, directories);
            }
            current.project_allowlist = canonical;
        }
        if let Some(project_routes) = request.project_routes {
            current.project_routes = routes::validate(project_routes, &accounts(&tx)?)?;
        }
        if let Some(automatic) = request.automatic {
            current.automatic = automatic;
        }
        if let Some(auto) = request.auto_takeover {
            current.auto_takeover = auto;
        }
        current.revision = current.revision.checked_add(1).ok_or_else(|| {
            ApiError::new("POLICY_CONFLICT", "설정 버전 범위를 넘었어요.")
        })?;
        set_metadata(&tx, "policy", &current)?;
        tx.commit().map_err(db_error)?;
        // 브릿지도 서비스 DB를 쓴다. 두 잠금을 동시에 잡지 않는다.
        drop(store);
        // 사용자가 방금 확인한 크레딧의 키는 이전 잔액 소진 응답으로 건 차단을 푼다(새 결제 주기의 크레딧이 다음 달 1일 전에 들어올 수 있다).
        if let (Some(keys), Some(bridge)) = (confirmed_keys, self.bridge.get()) {
            bridge.credit_confirmed(&keys);
        }
        Ok(current)
    }
    /// 외부 대화를 확인된 소유 계정으로 인계 등록합니다. 계정을 추정하거나 대화를 옮기지 않습니다.
    fn adopt_takeover(&self, request: TakeoverRequest) -> Result<Takeover, ApiError> {
        let native = request.checked()?;
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let sessions: Vec<_> = leases(&tx)?
            .into_iter()
            .map(|record| record.session)
            .collect();
        let managed = |tool: &str, id: &str| {
            sessions.iter().any(|session| {
                session.tool == tool && session.native_session_id.as_deref() == Some(id)
            })
        };
        if managed(&request.tool, &native) {
            return Err(ApiError::new(
                "TAKEOVER_UNSUPPORTED",
                "이미 관리 중인 대화입니다. 인계가 필요하지 않습니다.",
            ));
        }
        let accounts = accounts(&tx)?;
        let owner = aam_adapters::session_owner(&accounts, &request.tool, &native)?;
        if managed(&request.tool, &owner.native_session_id) {
            return Err(ApiError::new(
                "TAKEOVER_UNSUPPORTED",
                "이미 관리 중인 대화입니다. 인계가 필요하지 않습니다.",
            ));
        }
        let record = Takeover {
            tool: request.tool,
            native_session_id: owner.native_session_id,
            account_id: owner.account_id,
            cwd: owner.cwd,
            adopted_at: now_ms(),
            source: "manual".into(),
            evidence: owner.evidence,
        };
        // 이미 관리 세션이 생긴 인계 기록은 함께 정리합니다.
        let mut stored: Vec<Takeover> = takeovers(&tx)?
            .into_iter()
            .filter(|other| {
                !(other.tool == record.tool && other.native_session_id == record.native_session_id)
                    && !managed(&other.tool, &other.native_session_id)
            })
            .collect();
        if stored.len() >= 512 {
            stored.sort_by_key(|other| other.adopted_at);
            stored.remove(0);
        }
        stored.push(record.clone());
        set_takeovers(&tx, &stored)?;
        tx.commit().map_err(db_error)?;
        Ok(record)
    }
    fn release_takeover(&self, request: TakeoverRequest) -> Result<Value, ApiError> {
        let native = request.checked()?;
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let stored = takeovers(&tx)?;
        let remaining: Vec<Takeover> = stored
            .iter()
            .filter(|other| {
                !(other.tool == request.tool && other.native_session_id == native)
            })
            .cloned()
            .collect();
        if remaining.len() == stored.len() {
            return Err(ApiError::new(
                "TAKEOVER_NOT_FOUND",
                "해제할 인계 등록을 찾을 수 없습니다.",
            ));
        }
        set_takeovers(&tx, &remaining)?;
        tx.commit().map_err(db_error)?;
        Ok(serde_json::json!({"released": true}))
    }
    fn update_account(&self, request: AccountUpdate) -> Result<Account, ApiError> {
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let mut current = account(&tx, &request.id)?;
        if let Some(enabled) = request.enabled {
            current.enabled = enabled;
        }
        if let Some(label) = request.label {
            // 이름 변경은 Ojak이 만든 API 키 계정에만 연다. 구독 계정 이름은 공식 CLI 프로필에서 온다.
            if current.tool != aam_adapters::api_credit::API_TOOL {
                return Err(ApiError::new("INVALID_PARAMS", "이름은 API 키 계정에서만 바꿀 수 있어요."));
            }
            let label = label.trim().to_owned();
            if label.is_empty() || label.chars().count() > 120 || label.chars().any(char::is_control) {
                return Err(ApiError::new("INVALID_PARAMS", "계정 이름은 제어 문자 없이 1~120자로 입력하세요."));
            }
            current.label = label;
        }
        if let Some(limit) = request.max_concurrency {
            if current.tool == aam_adapters::api_credit::API_TOOL {
                return Err(ApiError::new("INVALID_PARAMS", "API 키 계정에는 동시 실행 개수를 정할 수 없어요."));
            }
            if limit > 32 {
                return Err(ApiError::new(
                    "INVALID_PARAMS",
                    "동시 실행 개수는 0(제한 없음) 또는 1~32로 지정해 주세요.",
                ));
            }
            if limit != 1 && !aam_adapters::supports_shared_profile_concurrency(&current) {
                return Err(ApiError::new("ADAPTER_UNVERIFIED", "이 도구는 같은 로그인으로 여러 대화를 동시에 여는 방식이 확인되지 않았어요."));
            }
            current.max_concurrency = limit;
        }
        save_account(&tx, &current)?;
        tx.commit().map_err(db_error)?;
        Ok(current)
    }
    /// 사용자가 연결을 끊은 claude·codex 계정 하나를 지운다. 세션 이력(`leases`)과 omp가 보고하는 행은 건드리지 않는다.
    /// 지운 프로필은 `dismissedProfiles`에 남겨 자동 탐색이 다시 연결하지 않게 하고, 같은 경로의 명시적 등록만 이를 푼다.
    /// 용량을 쥔 세션(불확실 상태 포함)이 있으면 슬롯을 유지하려고 거절한다.
    fn remove_account(&self, request: AccountRemove) -> Result<Value, ApiError> {
        // 키 재등록은 기존 id를 이어 쓰므로, 검증부터 Keychain 삭제·DB 삭제까지 추가 요청과 직렬화한다.
        // 계정 존재 여부를 읽기 전 잠가, 삭제된 id가 재등록되는 사이의 경쟁도 막는다. 잠금 순서는 gate → store다.
        let _api_key_gate = self.api_key_add_gate.lock();
        // API 키는 Keychain 항목을 먼저 지우고 그다음 계정 행을 지운다. 순서가 반대면 키 삭제가 실패했을 때 행만 사라져
        // 비밀이 Keychain에 남고 앱에서 지울 방법이 없어진다. 그래서 첫 트랜잭션에서 계정과 슬롯 점유만 검증하고 서비스 잠금을 놓은 뒤
        // (Keychain 승인 대기가 다른 RPC·heartbeat를 막지 않게) 키를 지운다. 실패하면 아무것도 바뀌지 않은 채 오류를 돌려주고 사용자는 다시 시도할 수 있다.
        // 키를 지운 뒤 아래 DB 단계가 실패해도 계정은 키가 없어 인증 필요 상태일 뿐이고, 같은 요청을 다시 보내면 마저 지워진다.
        let key_to_delete = {
            let mut store = self.lock()?;
            let tx = store
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            let candidate = removable_account(&tx, &request.id)?;
            tx.commit().map_err(db_error)?;
            (candidate.tool == aam_adapters::api_credit::API_TOOL).then_some(candidate.id)
        };
        if let Some(id) = key_to_delete {
            self.delete_api_key(&id)?;
        }
        // 키를 지우는 동안 상태가 바뀔 수 있으므로 같은 검증을 새 트랜잭션에서 다시 한다.
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let removed = removable_account(&tx, &request.id)?;
        if removed.tool == aam_adapters::api_credit::API_TOOL {
            // 키를 지워도 이번 달 사용액은 원장에 남는다. 원장 행을 확인해 두고(없으면 0으로 만들어), 계정 행만 지운다.
            // 같은 키를 다시 등록하면 같은 계정 id·사용액·풀 소속을 이어 받도록 식별자 → id를 남긴다(키별 월 상한 우회 방지).
            store::retain_api_credit_ledger(&tx, &removed, now_ms())?;
            if let Some(identity) = removed.identity_key.as_deref() {
                store::set_api_key_tombstone(&tx, identity, &removed.id)?;
            }
        }
        tx.execute("DELETE FROM accounts WHERE id=?1", [&removed.id]).map_err(db_error)?;
        let mut current_policy = policy(&tx)?;
        let mut changed = forget_account(&mut current_policy, &removed.id);
        // 같은 계정을 omp가 보고한 관측 행도 함께 지운다(이메일+워크스페이스가 같을 때만).
        let parts = removed.identity_key.as_deref().and_then(identity_parts);
        let mut removed_observations = 0;
        if let Some((email, workspace)) = &parts {
            for row in accounts(&tx)?.iter().filter(|row| same_omp_account(row, &removed.provider, email, workspace)) {
                removed_observations += tx.execute("DELETE FROM accounts WHERE id=?1", [&row.id]).map_err(db_error)?;
                changed |= forget_account(&mut current_policy, &row.id);
            }
        }
        let routes = current_policy.project_routes.len();
        current_policy
            .project_routes
            .retain(|route| route.account_id.as_ref() != Some(&removed.id));
        let removed_routes = routes - current_policy.project_routes.len();
        changed |= removed_routes > 0;
        if changed {
            current_policy.revision = current_policy.revision.checked_add(1).ok_or_else(|| {
                ApiError::new("POLICY_CONFLICT", "설정 버전 범위를 넘었어요.")
            })?;
            set_metadata(&tx, "policy", &current_policy)?;
        }
        // 지운 계정을 가리키는 인계 등록과 초기화권 조회 캐시는 더 이상 쓸 수 없으므로 함께 정리한다.
        // 초기화권 사용 기록(resetRequest·resetGate)은 중복 사용 방지 근거라 남긴다.
        let stored = takeovers(&tx)?;
        let remaining: Vec<Takeover> = stored
            .iter()
            .filter(|record| record.account_id != removed.id)
            .cloned()
            .collect();
        if remaining.len() != stored.len() {
            set_takeovers(&tx, &remaining)?;
        }
        reset_credits::forget_quote(&tx, &removed.id)?;
        reset_web::forget(&tx, &removed.id)?;
        if let Some(path) = removed.profile_path.clone() {
            let mut dismissed = dismissed_profiles(&tx)?;
            let entry = DismissedProfile { tool: removed.tool.clone(), path };
            if !dismissed.contains(&entry) {
                dismissed.push(entry);
                set_dismissed_profiles(&tx, &dismissed)?;
            }
        }
        // 같은 공급자 계열에서 남는 키 수와 구독 계정이 마지막이었는지는 지운 결과 기준으로 센다(화면이 안내를 고르는 데 쓴다).
        let remaining = accounts(&tx)?;
        let api_keys_left = aam_adapters::api_credit::ApiProvider::of_tool(&removed.tool)
            .map_or(0, |provider| remaining.iter().filter(|row| provider.owns(row)).count());
        let last_subscription = matches!(removed.tool.as_str(), "claude" | "codex")
            && !remaining.iter().any(|row| row.tool == removed.tool && row.enabled);
        tx.commit().map_err(db_error)?;
        drop(store);
        self.reset_web.drop_account(&removed.id);
        let profile_trashed = removed.profile_path.as_deref().is_some_and(|path| trash_managed_profile(&self.paths, path));
        let omp_logins = match (&parts, request.omp_login) {
            (Some((email, workspace)), true) => bridge::disable_omp_logins(&removed.provider, email, workspace),
            _ => 0,
        };
        Ok(serde_json::json!({
            "id": removed.id,
            "removedRoutes": removed_routes,
            "removedObservations": removed_observations,
            "profileTrashed": profile_trashed,
            "ompLoginsRemoved": omp_logins,
            "apiKeysLeft": api_keys_left,
            "lastSubscription": last_subscription,
        }))
    }
    fn register(&self, request: Register) -> Result<Account, ApiError> {
        if request.label.is_empty()
            || request.label.chars().count() > 120
            || request.label.chars().any(char::is_control)
        {
            return Err(ApiError::new(
                "INVALID_PARAMS",
                "계정 이름은 제어 문자 없이 1~120자로 입력하세요.",
            ));
        }
        // 공식 CLI 검사에는 DB 잠금을 유지하지 않습니다.
        let mut registered = aam_adapters::register(
            &self.paths,
            &request.tool,
            &request.label,
            &request.profile_path,
        )?;
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        admission_allowed(&tx)?;
        let existing = accounts(&tx)?;
        reject_duplicate_profile(&registered, &existing)?;
        // 같은 프로필의 기존 binding만 갱신합니다. 다른 프로필의 동일 계정은 위에서 거절합니다.
        let related: Vec<_> = existing
            .into_iter()
            .filter(|item| {
                item.tool == registered.tool
                    && (item.profile_path == registered.profile_path
                        || supersedes(&registered, item))
            })
            .collect();
        if leases(&tx)?.iter().any(|record| {
            related
                .iter()
                .any(|previous| previous.id == record.session.account_id)
                && scheduler::holds_capacity(&record.session.state)
        }) {
            return Err(ApiError::new(
                "SESSION_BUSY",
                "이 프로필을 사용하는 세션이 남아 있어 계정 등록을 변경할 수 없습니다.",
            ));
        }
        for mut previous in related {
            let replaced = supersedes(&registered, &previous);
            if previous.id == registered.id
                || (replaced && previous.profile_path == registered.profile_path)
            {
                registered.enabled = previous.enabled;
                registered.max_concurrency = previous.max_concurrency;
            }
            if replaced {
                tx.execute("DELETE FROM accounts WHERE id=?1", [&previous.id])
                    .map_err(db_error)?;
                let mut current_policy = policy(&tx)?;
                let mut changed = false;
                if current_policy.account_priority.contains(&previous.id) {
                    for id in &mut current_policy.account_priority {
                        if id == &previous.id {
                            *id = registered.id.clone();
                        }
                    }
                    // 기존·새 binding이 모두 있으면 먼저 지정된 순서를 보존합니다.
                    let mut registered_seen = false;
                    current_policy.account_priority.retain(|id| {
                        if id != &registered.id {
                            return true;
                        }
                        let first = !registered_seen;
                        registered_seen = true;
                        first
                    });
                    changed = true;
                }
                for id in current_policy.provider_pins.values_mut() {
                    if id == &previous.id {
                        *id = registered.id.clone();
                        changed = true;
                    }
                }
                if let Some(roots) = current_policy.project_allowlist.remove(&previous.id) {
                    current_policy
                        .project_allowlist
                        .entry(registered.id.clone())
                        .or_insert(roots);
                    changed = true;
                }
                for route in &mut current_policy.project_routes {
                    if route.account_id.as_ref() == Some(&previous.id) {
                        route.account_id = Some(registered.id.clone());
                        changed = true;
                    }
                }
                if changed {
                    current_policy.revision =
                        current_policy.revision.checked_add(1).ok_or_else(|| {
                            ApiError::new("POLICY_CONFLICT", "설정 버전 범위를 넘었어요.")
                        })?;
                    set_metadata(&tx, "policy", &current_policy)?;
                }
            } else if previous.id != registered.id {
                previous.can_launch = false;
                previous.auth_status = "unverified".into();
                previous.verification = "observed".into();
                previous.reason = Some("이 프로필에 다른 identity가 등록되었습니다. 과거 binding은 이력으로 보존합니다.".into());
                for bucket in &mut previous.buckets {
                    bucket.status = "stale".into();
                }
                save_account(&tx, &previous)?;
            }
        }
        save_account(&tx, &registered)?;
        // 같은 프로필을 명시적으로 다시 연결하면 끊어 둔 기록을 푼다.
        let dismissed = dismissed_profiles(&tx)?;
        let kept: Vec<DismissedProfile> = dismissed
            .iter()
            .filter(|entry| {
                !(entry.tool == registered.tool && Some(entry.path.as_str()) == registered.profile_path.as_deref())
            })
            .cloned()
            .collect();
        if kept.len() != dismissed.len() {
            set_dismissed_profiles(&tx, &kept)?;
        }
        tx.commit().map_err(db_error)?;
        Ok(registered)
    }
    /// 조회 계획에 쓸 의도와 고정 계정. 이어 가기·인계는 원래 계정에 묶이므로 `normalize_resume`/`routes::resolve`로 그 계정을 구한다
    /// (원래 세션 기록은 이때 한 번만 읽는다). 판단할 수 없으면 `None`이라 기다리지 않고 배정이 정확한 오류를 낸다.
    fn planning(&self, request: &Acquire) -> Result<Option<(LaunchIntent, Option<String>)>, ApiError> {
        let mut intent = request.intent.clone();
        if intent.resume_session_id.is_none() {
            let pin = intent.account_id.clone();
            return Ok(Some((intent, pin)));
        }
        let store = self.lock()?;
        if by_request(&store.connection, &request.request_id)?.is_some() {
            return Ok(None);
        }
        let sessions: Vec<_> = leases(&store.connection)?.into_iter().map(|record| record.session).collect();
        let accounts = accounts(&store.connection)?;
        let policy = policy(&store.connection)?;
        if self
            .normalize_resume(&mut intent, &sessions, &accounts, &takeovers(&store.connection)?, policy.auto_takeover)
            .is_err()
        {
            return Ok(None);
        }
        let Ok(resolution) = routes::resolve(&accounts, &sessions, &policy, &intent) else {
            return Ok(None);
        };
        Ok(Some((intent, resolution.account_id)))
    }
    /// 조회를 시작·대기할지 정한다. 선택 가능 여부는 배정과 같은 `scheduler::decide_with`로 구한다.
    /// 새 배정은 용량을 쥔 세션만 필요하므로 종료 이력은 읽지 않는다. 이어 가기는 원래 기록이 필요해 전체 세션을 읽는다.
    fn refresh_plan(&self, request_id: &str, planning: Option<&(LaunchIntent, Option<String>)>, configured: &scheduler::Configured) -> Result<readiness::RefreshPlan, ApiError> {
        let Some((intent, pin)) = planning else { return Ok(readiness::RefreshPlan::default()) };
        let store = self.lock()?;
        if by_request(&store.connection, request_id)?.is_some() {
            return Ok(readiness::RefreshPlan::default());
        }
        let accounts = accounts(&store.connection)?;
        let policy = policy(&store.connection)?;
        let now = now_ms();
        let sessions = if intent.resume_session_id.is_some() {
            leases(&store.connection)?.into_iter().map(|record| record.session).collect()
        } else {
            snapshot_sessions(&store.connection, 0)?
        };
        let ledger = store::api_ledger(&store.connection, &policy, now)?;
        let selectable = scheduler::decide_with(&accounts, &sessions, &policy, intent, now, configured, &ledger)
            .ok()
            .map(|decision| decision.selected_account_id.is_some());
        Ok(readiness::plan(
            &accounts,
            &policy,
            &intent.tool,
            pin.as_deref(),
            selectable,
            metadata::<i64>(&store.connection, "lastRefreshAt")?,
            self.last_probe_at.load(Ordering::Acquire),
            self.refreshing.load(Ordering::Acquire),
            now,
        ))
    }
    fn acquire(&self, mut request: Acquire, now: i64) -> Result<LeaseGrant, ApiError> {
        validate_intent(&request.intent)?;
        if !safe_id(&request.request_id) || !safe_id(&request.client_instance_id) {
            return Err(ApiError::new(
                "INVALID_PARAMS",
                "유효한 요청 ID와 실행기 ID가 필요합니다.",
            ));
        }
        let payload_hash = fingerprint(&request)?;
        let configured = self.configured_for(&request.intent)?;
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        expire(&tx, now)?;
        if let Some(record) = by_request(&tx, &request.request_id)? {
            if record.payload_hash != payload_hash {
                return Err(ApiError::new(
                    "IDEMPOTENCY_CONFLICT",
                    "같은 요청 ID에 다른 실행 내용을 사용할 수 없습니다.",
                ));
            }
            tx.commit().map_err(db_error)?;
            let api_credit_fallback = record.account.tool == aam_adapters::api_credit::API_TOOL;
            return Ok(LeaseGrant {
                session: record.session,
                capability: record.capability,
                account: record.account,
                pin_unavailable: false,
                credits_fallback: false,
                extra_usage_fallback: false,
                api_credit_fallback,
            });
        }
        admission_allowed(&tx)?;
        let accounts = accounts(&tx)?;
        let sessions: Vec<_> = leases(&tx)?
            .into_iter()
            .map(|record| record.session)
            .collect();
        let takeover_records = takeovers(&tx)?;
        let auto_takeover = policy(&tx)?.auto_takeover;
        self.normalize_resume(
            &mut request.intent,
            &sessions,
            &accounts,
            &takeover_records,
            auto_takeover,
        )?;
        if let Some(id) = &request.intent.parent_session_id {
            let parent = lease(&tx, id)?;
            if !accounts.iter().any(|account| {
                account.id == parent.account.id
                    && account.identity_key == parent.account.identity_key
                    && account.omp_credential_pins == parent.account.omp_credential_pins
            }) {
                return Err(ApiError::new(
                    "PARENT_IDENTITY_UNVERIFIED",
                    "부모 실행 이후 계정 identity 연결이 바뀌었습니다.",
                ));
            }
            authorize(&parent, request.parent_capability.as_deref().unwrap_or(""))?;
            if parent.session.state != "ACTIVE" || parent.session.process.is_none() {
                return Err(ApiError::new(
                    "PARENT_SESSION_UNKNOWN",
                    "실행 중인 부모 관리 프로세스를 확인할 수 없습니다.",
                ));
            }
        }
        if let Some(original) = routes::original(&sessions, &request.intent)? {
            let original = lease(&tx, &original.id)?;
            if !accounts.iter().any(|account| {
                account.id == original.account.id
                    && account.identity_key == original.account.identity_key
                    && account.omp_credential_pins == original.account.omp_credential_pins
            }) {
                return Err(ApiError::new(
                    "RESUME_UNVERIFIED",
                    "원래 실행 이후 계정 identity 연결이 바뀌었습니다.",
                ));
            }
        }
        let policy = policy(&tx)?;
        let resolution = routes::resolve(&accounts, &sessions, &policy, &request.intent)?;
        let effective = routes::effective(&request.intent, &resolution);
        let ledger = store::api_ledger(&tx, &policy, now)?;
        let decision = scheduler::decide_with(&accounts, &sessions, &policy, &request.intent, now, &configured, &ledger)?;
        let pin_unavailable = decision.pin_unavailable.is_some();
        let credits_fallback = scheduler::chose_credits(&decision);
        let extra_usage_fallback = scheduler::chose_extra_usage(&decision);
        let api_credit_fallback = scheduler::chose_api_credit(&decision);
        let selected = decision
            .selected_account_id
            .as_ref()
            .and_then(|id| accounts.iter().find(|account| &account.id == id));
        let Some(account) = selected else {
            let explicit = resolution.account_id.as_ref();
            let code = explicit
                .and_then(|id| {
                    decision
                        .candidates
                        .iter()
                        .find(|candidate| &candidate.account_id == id)
                })
                .and_then(|candidate| candidate.reasons.first())
                .and_then(|reason| reason.split_once(':'))
                .map(|(code, _)| code)
                .unwrap_or("NO_ELIGIBLE_ACCOUNT");
            // 코드는 지정 계정의 첫 사유를 따르고, 없으면 NO_ELIGIBLE_ACCOUNT를 유지한다(실행기의 원본 통과 판단이 이 코드에 의존한다).
            // 메시지에는 제외 사유 코드만 덧붙인다. 설명 문장·계정 정보는 넣지 않는다.
            let mut codes: Vec<&str> = decision.candidates.iter().flat_map(Candidate::exclusion_codes).collect();
            codes.sort_unstable();
            codes.dedup();
            let observing = codes.iter().any(|code| matches!(*code, "QUOTA_UNKNOWN" | "QUOTA_STALE" | "RESET_UNCONFIRMED"))
                || decision.candidates.is_empty();
            let detail = if decision.candidates.is_empty() {
                format!("이 도구로 쓸 수 있는 계정이 아직 없어요. 처음 계정을 찾는 중이거나 공식 CLI 로그인이 필요해요. aam explain --tool {}로 확인해 주세요.", request.intent.tool)
            } else {
                format!("배정할 수 있는 계정이 없어요 (제외 사유: {}). aam explain --tool {}로 제외 이유를 확인해 주세요.", codes.join(", "), request.intent.tool)
            };
            let mut error = ApiError::new(code, detail);
            // 조회가 진행 중이거나 한도를 새로 받으면 달라질 수 있는 경우만 다시 시도할 수 있다고 알린다. 인증·제외·용량 사유는 그대로다.
            error.retryable = observing && (self.refreshing.load(Ordering::Acquire) || codes.iter().all(|code| matches!(*code, "QUOTA_UNKNOWN" | "QUOTA_STALE" | "RESET_UNCONFIRMED")));
            return Err(error);
        };
        let manual = resolution.account_id.is_some();
        let id = new_id();
        let resumed = routes::original(&sessions, &request.intent)?;
        let continued_from = resumed
            .filter(|_| request.intent.continue_elsewhere)
            .map(|original| original.id.clone());
        let native_session_id =
            if let Some(original) = resumed {
                original.native_session_id.clone()
            } else if request.intent.adopted {
                // 인계 대화는 새 식별자를 만들지 않고 확인된 외부 대화를 그대로 이어받습니다.
                request.intent.resume_session_id.clone()
            } else if request.intent.tool == "claude" {
                let native = uuid::Uuid::parse_str(
                    request.intent.native_session_id.as_deref().unwrap_or(&id),
                )
                .map_err(|_| {
                    ApiError::new(
                        "NATIVE_SESSION_CONFLICT",
                        "새 native 세션 ID는 유효한 UUID여야 합니다.",
                    )
                })?;
                if sessions
                    .iter()
                    .flat_map(|session| {
                        session.native_session_id.as_deref().into_iter().chain(
                            (session.tool == request.intent.tool).then_some(session.id.as_str()),
                        )
                    })
                    .filter_map(|id| uuid::Uuid::parse_str(id).ok())
                    .any(|id| id == native)
                {
                    return Err(ApiError::new(
                        "NATIVE_SESSION_CONFLICT",
                        "새 native 세션 ID는 사용되지 않은 UUID여야 합니다.",
                    ));
                }
                Some(native.to_string())
            } else {
                None
            };
        let session = Session {
            id,
            request_id: request.request_id,
            account_id: account.id.clone(),
            tool: request.intent.tool,
            model: effective.model,
            cwd: scheduler::canonical_directory(&request.intent.cwd)?
                .to_string_lossy()
                .into_owned(),
            state: "PREPARED".into(),
            verification: "configured".into(),
            started_at: now,
            updated_at: now,
            process: None,
            supervisor: None,
            spawn_attempt_id: None,
            generation: new_id(),
            exit_code: None,
            reason: Some("시작 전 identity 확인과 내구성 시작 승인을 기다립니다.".into()),
            native_session_id,
            background_processes: None,
            parent_session_id: request.intent.parent_session_id,
            continued_from,
            // 입장 때의 풀을 고정한다. 실행 중 키를 다른 풀로 옮기거나 풀을 다시 만들어도 이 세션의 사용액은 시작한 풀에 쌓는다.
            api_credit_pool: api_credit_fallback
                .then(|| scheduler::pool_of(&policy, &account.id).map(|grant| grant.id.clone()))
                .flatten(),
        };
        let record = LeaseRecord {
            session,
            capability: format!("{}{}", new_id(), new_id()),
            payload_hash,
            policy_revision: policy.revision,
            binding_hash: binding_fingerprint(account)?,
            account: account.clone(),
            expires_at: now.saturating_add(self.prepared_ms),
            heartbeat_at: now,
            manual,
        };
        insert_lease(&tx, &record, &request.client_instance_id)?;
        tx.commit().map_err(db_error)?;
        Ok(LeaseGrant {
            session: record.session,
            capability: record.capability,
            account: record.account,
            pin_unavailable,
            credits_fallback,
            extra_usage_fallback,
            api_credit_fallback,
        })
    }
    /// 계정별 기본 모델 설정을 서비스 잠금 밖에서 읽는다. 계정 목록만 짧게 잠가 가져온다.
    fn configured_for(&self, intent: &LaunchIntent) -> Result<scheduler::Configured, ApiError> {
        let catalog = {
            let store = self.lock()?;
            accounts(&store.connection)?
        };
        Ok(scheduler::configured_models(&catalog, intent))
    }
    fn starting(&self, request: Starting, now: i64) -> Result<Session, ApiError> {
        // 입장 재검사에 쓸 기본 모델 설정을 잠금 밖에서 먼저 읽는다.
        let configured = {
            let pending = {
                let store = self.lock()?;
                lease(&store.connection, &request.session_id)?.session
            };
            self.configured_for(&LaunchIntent {
                tool: pending.tool,
                model: pending.model,
                cwd: pending.cwd,
                ..Default::default()
            })?
        };
        if !safe_id(&request.spawn_attempt_id) {
            return Err(ApiError::new(
                "INVALID_PARAMS",
                "유효한 실행 시도 ID가 필요합니다.",
            ));
        }
        if process::inspect(&request.supervisor) != Liveness::Alive {
            return Err(ApiError::new(
                "PROCESS_IDENTITY_UNVERIFIED",
                "실행기 프로세스의 시작 identity를 확인할 수 없습니다.",
            ));
        }
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let now = now.max(now_ms());
        admission_allowed(&tx)?;
        let mut record = lease(&tx, &request.session_id)?;
        authorize(&record, &request.capability)?;
        if record.session.generation != request.generation {
            return Err(ApiError::new(
                "LEASE_FENCED",
                "이전 예약 세대로 실행할 수 없습니다.",
            ));
        }
        if record.session.state != "PREPARED" {
            if matches!(
                record.session.state.as_str(),
                "STARTING" | "ACTIVE" | "SUSPECT" | "ORPHANED"
            ) && record.session.spawn_attempt_id.as_deref()
                == Some(request.spawn_attempt_id.as_str())
                && record.session.supervisor.as_ref() == Some(&request.supervisor)
            {
                return Ok(record.session);
            }
            return Err(ApiError::new(
                "LEASE_NOT_PREPARED",
                "이 예약은 실행할 수 없습니다. 새 요청으로 다시 배정하세요.",
            ));
        }
        if now >= record.expires_at {
            record.session.state = "ABORTED".into();
            record.session.updated_at = now;
            record.session.reason = Some("시작 전 예약이 만료되었습니다.".into());
            save_lease(&tx, &record)?;
            tx.commit().map_err(db_error)?;
            return Err(ApiError::new(
                "LEASE_EXPIRED",
                "예약 유효 시간이 지났습니다. 새 요청으로 다시 배정하세요.",
            ));
        }
        let current = account(&tx, &record.session.account_id)?;
        if policy(&tx)?.revision != record.policy_revision
            || binding_fingerprint(&current)? != record.binding_hash
        {
            return Err(ApiError::new(
                "POLICY_CONFLICT",
                "예약 이후 정책 또는 계정 설정이 바뀌었습니다. 새 요청으로 다시 배정하세요.",
            ));
        }
        if let Some(id) = &record.session.parent_session_id {
            let parent = lease(&tx, id)?;
            self.check_child(&parent, &request.supervisor)?;
        }
        let intent = LaunchIntent {
            tool: record.session.tool.clone(),
            model: record.session.model.clone(),
            cwd: record.session.cwd.clone(),
            account_id: record.manual.then(|| current.id.clone()),
            parent_session_id: record.session.parent_session_id.clone(),
            resume_session_id: None,
            native_session_id: None,
            adopted: false,
            continue_elsewhere: false,
            // API 키 계정은 비대화형 실행에만 배정된다. 시작 직전 재검사도 같은 조건으로 한다.
            non_interactive: current.tool == aam_adapters::api_credit::API_TOOL,
        };
        let other_sessions: Vec<_> = leases(&tx)?
            .into_iter()
            .filter(|other| other.session.id != record.session.id)
            .map(|other| other.session)
            .collect();
        // 취득 시 확정한 경로·재개 identity는 유지하고 최신 안전 조건만 다시 검사합니다.
        let mut admission_policy = policy(&tx)?;
        admission_policy.project_routes.clear();
        admission_policy.provider_pins.clear();
        admission_policy.automatic = true;
        let ledger = store::api_ledger(&tx, &admission_policy, now)?;
        let checked = scheduler::decide_with(
            &accounts(&tx)?,
            &other_sessions,
            &admission_policy,
            &intent,
            now,
            &configured,
            &ledger,
        )?;
        if !checked
            .candidates
            .iter()
            .any(|candidate| candidate.account_id == current.id && candidate.eligible)
        {
            return Err(ApiError::new("ADMISSION_CHANGED", "예약한 뒤 로그인·한도·동시 사용 조건이 바뀌어 시작을 멈췄어요. 새 배정 설명을 확인해 주세요."));
        }
        if request.evidence.tier != "preflight-verified"
            || current.identity_key.as_deref() != Some(request.evidence.identity_key.as_str())
            || request.evidence.observed_at < record.session.started_at
            || request.evidence.observed_at > now.saturating_add(5_000)
            || now.saturating_sub(request.evidence.observed_at) > self.prepared_ms
        {
            return Err(ApiError::new(
                "IDENTITY_MISMATCH",
                "최종 실행 환경에서 등록 계정을 확인한 최신 근거가 필요합니다.",
            ));
        }
        record.session.state = "STARTING".into();
        record.session.supervisor = Some(request.supervisor);
        record.session.spawn_attempt_id = Some(request.spawn_attempt_id);
        record.session.verification = request.evidence.tier;
        record.session.updated_at = now;
        record.heartbeat_at = now;
        record.session.reason = Some(
            "실행 시도가 승인되었습니다. 프로세스 보고 전에는 슬롯을 반환하지 않습니다.".into(),
        );
        save_lease(&tx, &record)?;
        tx.commit().map_err(db_error)?;
        Ok(record.session)
    }
    /// Windows: 실행기가 만든 Job을 열어 둔다. 실패하면 아무것도 쥐지 않아 종료 근거가 없고 슬롯을 유지한다.
    #[cfg(windows)]
    fn hold_job(&self, session_id: &str, process: &ProcessIdentity) {
        if let Ok(job) = aam_protocol::ProcessJob::open(&aam_protocol::job_name(process.pid, &process.started_at)) {
            if let Ok(mut jobs) = self.jobs.lock() {
                jobs.entry(session_id.to_owned()).or_insert(job);
            }
        }
    }

    /// Windows: 쥔 Job 안에 살아 있는 프로세스가 하나도 없으면 참. 핸들이 없거나 조회에 실패하면 거짓이다.
    #[cfg(windows)]
    fn job_finished(&self, session_id: &str) -> bool {
        self.jobs.lock().ok().is_some_and(|jobs| {
            jobs.get(session_id)
                .is_some_and(|job| job.active_processes().is_ok_and(|active| active == 0))
        })
    }
    #[cfg(not(windows))]
    fn job_finished(&self, _session_id: &str) -> bool {
        false
    }

    fn started(&self, request: Started, now: i64) -> Result<Session, ApiError> {
        let previous = {
            let store = self.lock()?;
            lease(&store.connection, &request.session_id)?
        };
        authorize(&previous, &request.capability)?;
        #[cfg(windows)]
        self.hold_job(&request.session_id, &request.process);
        let child_verified = previous
            .session
            .supervisor
            .as_ref()
            .is_some_and(|supervisor| process::is_child(&request.process, supervisor));
        let liveness = process::inspect(&request.process);
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let mut record = lease(&tx, &request.session_id)?;
        authorize(&record, &request.capability)?;
        if record.session.spawn_attempt_id.as_deref() != Some(request.spawn_attempt_id.as_str())
            || terminal(&record.session)
        {
            return Err(ApiError::new(
                "LEASE_FENCED",
                "승인된 실행 시도와 일치하지 않습니다.",
            ));
        }
        if let Some(process) = &record.session.process {
            if process != &request.process {
                return Err(ApiError::new(
                    "PROCESS_IDENTITY_MISMATCH",
                    "이미 등록한 실행 프로세스와 다릅니다.",
                ));
            }
            return Ok(record.session);
        }
        if !matches!(
            record.session.state.as_str(),
            "STARTING" | "SUSPECT" | "ORPHANED"
        ) || !child_verified
            || liveness != Liveness::Alive
        {
            record.session.state = "SUSPECT".into();
            record.session.updated_at = now;
            // 매우 짧은 child는 실행기가 birth identity를 읽은 뒤 보고 전에 종료할 수 있습니다.
            if liveness == Liveness::Dead
                && request.process.pid > 0
                && !request.process.started_at.is_empty()
                && record
                    .session
                    .supervisor
                    .as_ref()
                    .is_some_and(|supervisor| {
                        supervisor.pid != request.process.pid
                            && supervisor.boot_id == request.process.boot_id
                    })
            {
                record.session.process = Some(request.process);
            }
            record.session.reason =
                Some("실행 결과 또는 프로세스 identity를 확인할 수 없어 슬롯을 유지합니다.".into());
            save_lease(&tx, &record)?;
            tx.commit().map_err(db_error)?;
            return Err(ApiError::new(
                "PROCESS_IDENTITY_UNVERIFIED",
                "실행기 자식의 시작 identity를 확인하지 못했습니다. 실행을 반복하지 마세요.",
            ));
        }
        record.session.process = Some(request.process);
        record.session.state = "ACTIVE".into();
        record.session.updated_at = now;
        record.heartbeat_at = now;
        record.session.reason = Some(
            "시작 전 계정을 확인했습니다. 실행 중 upstream identity는 별도 검증 대상입니다.".into(),
        );
        save_lease(&tx, &record)?;
        tx.commit().map_err(db_error)?;
        Ok(record.session)
    }
    /// 사용자가 터미널을 닫았는데 서비스가 종료를 확인하지 못해 `SUSPECT`·`ORPHANED`로 남은 슬롯을 직접 해제한다.
    /// 기록된 모든 프로세스(`process`·`supervisor`·`backgroundProcesses`)가 reconcile과 같은 생존 확인(`process::inspect`)으로
    /// 종료로 확정될 때만 `EXITED`로 바꾼다. 살아 있거나 확인하지 못했거나 기록된 identity가 없으면 거절하고 아무것도 쓰지 않는다.
    /// 확인은 DB 쓰기 잠금을 쥔 채로 하지만 프로세스 조회만 하므로 짧고, 그래서 상태 읽기와 쓰기 사이에 끼어드는 전이가 없다.
    fn reclaim(&self, request: Reclaim) -> Result<Session, ApiError> {
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let mut record = lease(&tx, &request.session_id)?;
        if !matches!(record.session.state.as_str(), "SUSPECT" | "ORPHANED") {
            return Err(ApiError::new(
                "LEASE_NOT_RECLAIMABLE",
                "종료 확인 중인 대화만 직접 해제할 수 있어요.",
            ));
        }
        let identities: Vec<&ProcessIdentity> = record
            .session
            .process
            .iter()
            .chain(record.session.supervisor.iter())
            .chain(record.session.background_processes.iter().flatten())
            .collect();
        let recorded = record.session.process.is_some() || record.session.supervisor.is_some();
        if !recorded || identities.iter().any(|identity| process::inspect(identity) != Liveness::Dead) {
            return Err(ApiError::new(
                "LEASE_PROCESS_ALIVE",
                "이 대화의 프로세스가 아직 실행 중이거나 종료를 확인하지 못했어요. 해당 터미널을 닫은 뒤 다시 시도해 주세요.",
            ));
        }
        record.session.state = "EXITED".into();
        record.session.reason = Some("사용자가 프로세스 종료를 확인한 뒤 직접 해제했어요.".into());
        record.session.updated_at = now_ms();
        save_lease(&tx, &record)?;
        tx.commit().map_err(db_error)?;
        Ok(record.session)
    }
    fn heartbeat(&self, request: LeaseAction, now: i64) -> Result<Session, ApiError> {
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let mut record = lease(&tx, &request.session_id)?;
        authorize(&record, &request.capability)?;
        if !terminal(&record.session) {
            record.heartbeat_at = now;
            record.session.updated_at = now;
            save_lease(&tx, &record)?;
        }
        tx.commit().map_err(db_error)?;
        Ok(record.session)
    }
    fn finish(&self, request: LeaseAction, abort: bool, now: i64) -> Result<Session, ApiError> {
        let previous = {
            let store = self.lock()?;
            lease(&store.connection, &request.session_id)?
        };
        authorize(&previous, &request.capability)?;
        let liveness = previous.session.process.as_ref().map(process::inspect);
        let native_completion = !abort
            && matches!(previous.session.tool.as_str(), "claude" | "codex")
            && matches!(
                request.reason.as_deref(),
                Some("native-exit-foreground-confirmed" | "native-exit-background-unverified")
            );
        let foreground_confirmed = native_completion
            && request.reason.as_deref() == Some("native-exit-foreground-confirmed")
            && request
                .background_processes
                .as_ref()
                .is_some_and(|background| {
                    // Windows는 프로세스 그룹이 없으므로 서비스가 쥔 Job의 활성 프로세스 0으로 확인한다.
                    background.is_empty()
                        && (self.job_finished(&request.session_id)
                            || previous.session.process.as_ref().is_some_and(|native| {
                                process::background_exit_confirmed(native, background)
                            }))
                });
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let mut record = lease(&tx, &request.session_id)?;
        authorize(&record, &request.capability)?;
        if terminal(&record.session) {
            return Ok(record.session);
        }
        if record.session.process != previous.session.process
            || record.session.background_processes != previous.session.background_processes
            || record.session.updated_at != previous.session.updated_at
            || record.session.state != previous.session.state
        {
            return Err(ApiError::new(
                "SESSION_CONFLICT",
                "실행 상태가 바뀌었습니다. 최신 세션을 확인하세요.",
            ));
        }
        let background_unknown =
            request.reason.as_deref() == Some("native-exit-background-unverified");
        if native_completion {
            record.session.background_processes = request.background_processes;
        }
        if record.session.state == "PREPARED" {
            record.session.state = "ABORTED".into();
            record.session.reason = Some("시작 전에 예약을 취소했습니다.".into());
        } else if abort
            && matches!(record.session.state.as_str(), "STARTING" | "SUSPECT")
            && record.session.process.is_none()
            && request.reason.as_deref() == Some("spawn-failed")
        {
            record.session.state = "FAILED".into();
            record.session.reason = Some("실행기가 OS 프로세스 생성 실패를 확인했습니다.".into());
        } else if foreground_confirmed {
            record.session.state = "EXITED".into();
            record.session.reason = Some("등록된 실행 프로세스의 종료를 확인했습니다.".into());
        } else {
            record.session.state = if background_unknown || liveness == Some(Liveness::Alive) {
                "ORPHANED"
            } else {
                "SUSPECT"
            }
            .into();
            record.session.reason = Some(if background_unknown { "전경 프로세스는 종료했지만 native 백그라운드 작업 소멸을 확인하지 못해 슬롯을 유지합니다." } else { "실행 결과가 불확실하거나 프로세스가 살아 있어 슬롯을 유지합니다." }.into());
        }
        if request.session_persisted == Some(false) {
            record.session.native_session_id = None;
        } else if record.session.tool == "codex" && record.session.native_session_id.is_none() {
            // 다른 관리 세션이 이미 쓰는 대화 ID는 기록하지 않는다(이어 간 대화는 시작 때 이미 ID가 있다).
            let reported = request
                .native_session_id
                .as_deref()
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .map(|id| id.to_string());
            if let Some(id) = reported {
                let taken = leases(&tx)?.iter().any(|other| {
                    other.session.id != record.session.id
                        && other.session.tool == "codex"
                        && other.session.native_session_id.as_deref() == Some(id.as_str())
                });
                if !taken {
                    record.session.native_session_id = Some(id);
                }
            }
        }
        record.session.updated_at = now;
        record.session.exit_code = request.exit_code;
        save_lease(&tx, &record)?;
        tx.commit().map_err(db_error)?;
        Ok(record.session)
    }
    pub fn start_refresh(self: &Arc<Self>) {
        self.start_refresh_with(false);
    }
    fn start_refresh_with(self: &Arc<Self>, force: bool) {
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let service = Arc::clone(self);
        std::thread::spawn(move || {
            let Some(_work) = service.quiesce.begin() else {
                service.refreshing.store(false, Ordering::Release);
                return;
            };
            let result = service.refresh_inner(force);
            if result.is_err() {
                if let Ok(store) = service.lock() {
                    let _ = set_metadata(&store.connection, "notices", &vec![Notice { id: "refresh-failed".into(), level: "warning".into(), title: "사용량 조회 실패".into(), message: "마지막 실제 관측을 유지합니다. 조회 실패를 새 관측으로 표시하지 않습니다.".into() }]);
                }
            }
            service.refreshing.store(false, Ordering::Release);
        });
    }
    fn refresh_inner(&self, force: bool) -> Result<(), ApiError> {
        let (mut before, dismissed) = {
            let store = self.lock()?;
            (accounts(&store.connection)?, dismissed_profiles(&store.connection)?)
        };
        let mut published: Vec<Account> = Vec::new();
        let scan = aam_adapters::scan(&self.paths, &before, &dismissed, force,
            || bridge::account_inventory(&before), |incoming| {
            let original = published.iter().find(|account| account.id == incoming.id)
                .or_else(|| before.iter().find(|account| account.id == incoming.id));
            if let Some(saved) = self.publish_account(original, incoming)? {
                if let Some(previous) = published.iter_mut().find(|account| account.id == saved.id) {
                    *previous = saved;
                } else {
                    published.push(saved);
                }
            }
            Ok(())
        })?;
        for saved in published {
            if let Some(previous) = before.iter_mut().find(|account| account.id == saved.id) {
                *previous = saved;
            } else {
                before.push(saved);
            }
        }
        self.apply_scan(before, scan)
    }

    fn publish_account(&self, original: Option<&Account>, incoming: &Account) -> Result<Option<Account>, ApiError> {
        let mut store = self.lock()?;
        let tx = store.connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_error)?;
        let previous = match account(&tx, &incoming.id) {
            Ok(account) => Some(account),
            Err(error) if error.code == "ACCOUNT_NOT_FOUND" => None,
            Err(error) => return Err(error),
        };
        let mut incoming = incoming.clone();
        if previous.is_none() && is_dismissed(&dismissed_profiles(&tx)?, &incoming) {
            return Ok(None);
        }
        if !merge_scan_account(&mut incoming, previous.as_ref(), original) {
            return Ok(None);
        }
        if previous.as_ref() == Some(&incoming) { return Ok(Some(incoming)); }
        save_account(&tx, &incoming)?;
        tx.commit().map_err(db_error)?;
        Ok(Some(incoming))
    }

    fn apply_scan(
        &self,
        before: Vec<Account>,
        scan: aam_adapters::ScanResult,
    ) -> Result<(), ApiError> {
        let found_ids: std::collections::HashSet<String> = scan
            .accounts
            .iter()
            .map(|account| account.id.clone())
            .collect();
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let current = accounts(&tx)?;
        // 조회 도중 사용자가 연결을 해제한 프로필은 늦게 도착한 결과로 되살리지 않는다.
        let dismissed = dismissed_profiles(&tx)?;
        for mut incoming in scan.accounts {
            let previous = current.iter().find(|account| account.id == incoming.id);
            let original = before.iter().find(|account| account.id == incoming.id);
            if previous.is_none() && is_dismissed(&dismissed, &incoming) {
                continue;
            }
            if !merge_scan_account(&mut incoming, previous, original) {
                continue;
            }
            // 사용자 설정을 보존한 결과가 저장된 최신 행과 같으면 쓰지 않는다(동기 FULL 커밋은 그대로 유지).
            if previous == Some(&incoming) {
                continue;
            }
            save_account(&tx, &incoming)?;
        }
        // 스캔에서 누락된 기존 identity는 삭제하지 않고 비활성 관측으로 남깁니다.
        let mut current_policy = policy(&tx)?;
        let mut policy_changed = false;
        for mut previous in current {
            // API 키 계정은 스캔 대상이 아니다. 조회에 나타나지 않는다는 이유로 건드리지 않는다.
            if previous.tool == aam_adapters::api_credit::API_TOOL {
                continue;
            }
            // native binding에 명시적으로 통합된 읽기 전용 관측과, 실행 어댑터가 제거된 도구(grok·agy)의
            // 행만 제거하고 세션 이력은 보존합니다.
            let original = before.iter().find(|account| account.id == previous.id);
            let obsolete = matches!(previous.tool.as_str(), "grok" | "agy")
                || (previous.tool == "omp" && scan.merged_observation_ids.contains(&previous.id));
            if obsolete {
                // omp 병합 관측은 어댑터가 조회 시작 때의 행을 기준으로 골랐다. 그 뒤 사용자가 제외·동시 실행 수를
                // 바꾸거나 재등록했다면 최신 행이므로 지우지도, 낡은 기준으로 덮지도 않는다.
                if previous.tool == "omp"
                    && !original.is_some_and(|original| {
                        scan_baseline_matches(original, &previous)
                            && previous.enabled
                            && previous.max_concurrency == original.max_concurrency
                    })
                {
                    continue;
                }
                let removed = tx.execute(
                    "DELETE FROM accounts WHERE id=?1 AND NOT EXISTS (SELECT 1 FROM leases WHERE account_id=?1)",
                    [&previous.id],
                ).map_err(db_error)?;
                if removed > 0 {
                    policy_changed |= forget_account(&mut current_policy, &previous.id);
                    continue;
                }
            }
            if !found_ids.contains(&previous.id) && original.is_some_and(|original| scan_baseline_matches(original, &previous)) {
                previous.can_launch = false;
                if !matches!(previous.auth_status.as_str(), "auth-required" | "error") {
                    previous.auth_status = "unverified".into();
                    previous.reason = Some("마지막 조회에서 이 identity가 관측되지 않았습니다. 이전 사용량은 오래된 자료로만 보존합니다.".into());
                }
                previous.verification = "observed".into();
                for bucket in &mut previous.buckets {
                    bucket.status = "stale".into();
                }
                save_account(&tx, &previous)?;
            }
        }
        // 실행 도구가 아닌 규칙(grok·agy·omp)은 검증을 통과하지 못하므로 함께 정리합니다.
        let routes = current_policy.project_routes.len();
        current_policy
            .project_routes
            .retain(|route| matches!(route.tool.as_str(), "claude" | "codex"));
        policy_changed |= routes != current_policy.project_routes.len();
        if policy_changed {
            current_policy.revision = current_policy.revision.checked_add(1).ok_or_else(|| {
                ApiError::new("POLICY_CONFLICT", "설정 버전 범위를 넘었어요.")
            })?;
            set_metadata(&tx, "policy", &current_policy)?;
        }
        set_metadata(&tx, "tools", &scan.tools)?;
        set_metadata(&tx, "notices", &scan.notices)?;
        set_metadata(&tx, "lastRefreshAt", &now_ms())?;
        tx.commit().map_err(db_error)?;
        Ok(())
    }
    pub fn reconcile(&self, restarting: bool) -> Result<(), ApiError> {
        let records = {
            let store = self.lock()?;
            capacity_leases(&store.connection)?
        };
        // 할 일이 있는 임대가 없으면(용량을 쥔 세션도, 만료될 예약도 없음) 2초마다 쓰기 트랜잭션을 열지 않는다.
        // 바꿀 임대가 없으므로 "불확실하면 유지" 규칙과 무관하다.
        if !records.iter().any(|record| record.session.state == "PREPARED" || scheduler::holds_capacity(&record.session.state)) {
            #[cfg(windows)]
            if let Ok(mut jobs) = self.jobs.lock() {
                jobs.clear();
            }
            return Ok(());
        }
        // Windows: 더 이상 용량을 쥐지 않는 세션의 Job 핸들은 놓는다.
        #[cfg(windows)]
        if let Ok(mut jobs) = self.jobs.lock() {
            let live: std::collections::HashSet<&str> = records
                .iter()
                .filter(|record| scheduler::holds_capacity(&record.session.state))
                .map(|record| record.session.id.as_str())
                .collect();
            jobs.retain(|id, _| live.contains(id.as_str()));
        }
        let observations: Vec<_> = records
            .into_iter()
            .filter(|record| scheduler::holds_capacity(&record.session.state))
            .map(|record| {
                let child = record.session.process.as_ref().map(process::inspect);
                let supervisor = record.session.supervisor.as_ref().map(process::inspect);
                let background_finished = record
                    .session
                    .background_processes
                    .as_ref()
                    .zip(record.session.process.as_ref())
                    .is_some_and(|(background, native)| {
                        process::background_exit_confirmed(native, background)
                    });
                let job_finished = self.job_finished(&record.session.id);
                (record, child, supervisor, background_finished, job_finished)
            })
            .collect();
        let now = now_ms();
        let mut store = self.lock()?;
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        expire(&tx, now)?;
        for (previous, child, supervisor, background_finished, job_finished) in observations {
            let mut record = lease(&tx, &previous.session.id)?;
            if terminal(&record.session)
                || record.session.updated_at != previous.session.updated_at
                || record.session.process != previous.session.process
                || record.session.background_processes != previous.session.background_processes
                || record.session.state != previous.session.state
            {
                continue;
            }
            let next = if record.session.state == "PREPARED" {
                if restarting {
                    Some((
                        "ABORTED",
                        "서비스 재시작 전 미실행 예약을 취소했습니다. 새 요청으로 시작하세요.",
                    ))
                } else {
                    None
                }
            } else if job_finished {
                // Windows: 실행기가 native를 넣은 Job은 자손이 벗어날 수 없다. 활성 프로세스 0이 전체 종료의 근거다.
                Some(("EXITED", "실행 Job 안의 native 프로세스와 모든 자손의 종료를 확인했습니다."))
            } else if record.session.background_processes.is_none()
                && process::all_from_previous_boot(
                    &record
                        .session
                        .process
                        .iter()
                        .chain(record.session.supervisor.iter())
                        .collect::<Vec<_>>(),
                )
            {
                // 자손 기록이 없는 세션은 같은 부팅 안에서는 정리 근거가 없어 유지하고, 재부팅만 종료 근거로 쓴다.
                Some(("EXITED", "이전 부팅에서 시작된 세션입니다. 재부팅으로 실행기와 모든 자손이 종료되었으므로 슬롯을 반환합니다."))
            } else if record.session.background_processes.is_some() {
                if background_finished {
                    Some(("EXITED", "등록된 native 프로세스와 백그라운드 자손 및 원래 프로세스 그룹의 종료를 확인했습니다."))
                } else {
                    Some(("ORPHANED", "백그라운드 프로세스 또는 원래 프로세스 그룹의 종료가 확인되지 않아 슬롯을 유지합니다."))
                }
            } else if record.session.state == "ORPHANED"
                && record
                    .session
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("백그라운드"))
            {
                None
            } else if child == Some(Liveness::Dead) && supervisor == Some(Liveness::Alive) {
                Some(("SUSPECT", "전경 프로세스 종료를 확인했습니다. 실행기의 자손 프로세스 정리 근거를 기다립니다."))
            } else if child == Some(Liveness::Dead) {
                Some(("ORPHANED", "전경 프로세스는 종료했지만 실행기와 백그라운드 작업 정리 근거가 없어 슬롯을 유지합니다."))
            } else if child == Some(Liveness::Alive) && supervisor == Some(Liveness::Dead) {
                Some((
                    "ORPHANED",
                    "실행기가 종료되었지만 자식 프로세스는 살아 있습니다. 슬롯을 유지합니다.",
                ))
            } else if child == Some(Liveness::Alive)
                && supervisor == Some(Liveness::Alive)
                && now.saturating_sub(record.heartbeat_at) <= self.suspect_ms
            {
                Some(("ACTIVE", "프로세스 identity와 실행기 생존을 확인했습니다."))
            } else if restarting || now.saturating_sub(record.heartbeat_at) > self.suspect_ms {
                Some(("SUSPECT", "시작 결과 또는 생존 확인이 불확실합니다. 시간 초과만으로 슬롯을 반환하지 않습니다."))
            } else {
                None
            };
            if let Some((state, reason)) = next {
                if record.session.state != state {
                    record.session.state = state.into();
                    record.session.reason = Some(reason.into());
                    record.session.updated_at = now;
                    save_lease(&tx, &record)?;
                }
            }
        }
        tx.commit().map_err(db_error)?;
        Ok(())
    }
    pub fn start_background(self: &Arc<Self>) {
        self.start_refresh();
        self.settle_dead_requests();
        self.bridge.get_or_init(|| bridge::Bridge::prepare(self)).start();
        usage_sync::start(Arc::clone(self));
        let resets = Arc::clone(self);
        std::thread::spawn(move || {
            let mut auto = reset_credits::auto::Auto::default();
            loop {
                std::thread::sleep(Duration::from_millis(reset_credits::auto::TICK_MS));
                let Some(_work) = resets.quiesce.begin() else { continue };
                resets.reset_auto_tick(&mut auto);
            }
        });
        let service = Arc::clone(self);
        std::thread::spawn(move || {
            // 벽시계로 잰다. macOS의 Instant는 잠자기 동안 멈춰서, 노트북을 깨운 뒤에도
            // 남은 간격만큼 조회가 밀리고 그동안 사용량이 오래된 값으로 남았다.
            let mut refresh_at = aam_protocol::now_ms() + refresh_interval_ms();
            // 시작 직후 한 번, 그 뒤 6시간마다 설치된 CLI의 최신 버전을 본다. 네트워크 조회는 DB 잠금 밖의 별도 스레드에서 한다.
            let mut versions_at = 0;
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let Some(_work) = service.quiesce.begin() else { continue };
                let _ = service.reconcile(false);
                let _ = service.reset_web_tick();
                let now = aam_protocol::now_ms();
                if now >= versions_at {
                    versions_at = now + tool_versions::REFRESH_MS;
                    let service = Arc::clone(&service);
                    std::thread::spawn(move || {
                        let latest = tool_versions::fetch(aam_protocol::now_ms());
                        // 아무것도 읽지 못했으면(오프라인) 이전 기록을 지우지 않는다.
                        if latest.versions.is_empty() { return; }
                        if let Ok(store) = service.lock() {
                            let mut merged: tool_versions::Latest = metadata(&store.connection, tool_versions::METADATA_KEY).ok().flatten().unwrap_or_default();
                            merged.checked_at = latest.checked_at;
                            merged.versions.extend(latest.versions);
                            let _ = store::set_metadata(&store.connection, tool_versions::METADATA_KEY, &merged);
                        }
                    });
                }
                if now >= refresh_at {
                    service.settle_dead_requests();
                    service.start_refresh();
                    refresh_at = now + refresh_interval_ms();
                }
            }
        });
    }
}

fn reject_duplicate_profile(registered: &Account, existing: &[Account]) -> Result<(), ApiError> {
    let Some(identity) = registered.identity_key.as_deref().filter(|key| !key.is_empty()) else {
        return Ok(());
    };
    if existing.iter().any(|previous| {
        previous.tool == registered.tool
            && previous.profile_path == registered.profile_path
            && previous.identity_key.as_deref() == Some(identity)
    }) {
        return Ok(());
    }
    if existing.iter().any(|previous| {
        previous.tool == registered.tool
            && previous.identity_key.as_deref() == Some(identity)
            && previous.profile_path != registered.profile_path
    }) {
        return Err(ApiError::new(
            "ACCOUNT_ALREADY_CONNECTED",
            "이미 연결된 계정입니다. 다른 프로필로 연결해도 한도는 늘어나지 않아요. 새 폴더로 옮기려면 기존 연결을 먼저 끊은 뒤 새 폴더를 연결해 주세요. 그렇지 않으면 기존 계정을 사용하거나 공식 로그인에서 다른 계정을 선택해 주세요.",
        ));
    }
    Ok(())
}

/// 같은 프로필의 미로그인 binding만 등록된 identity로 대체합니다.
/// 다른 identity의 과거 binding은 이력으로 보존합니다.
fn supersedes(registered: &Account, previous: &Account) -> bool {
    previous.id != registered.id
        && previous.tool == registered.tool
        && previous.profile_path == registered.profile_path
        && previous.identity_key.is_none()
}
fn refresh_interval_ms() -> i64 {
    let random = uuid::Uuid::new_v4();
    let jitter = u16::from_be_bytes([random.as_bytes()[0], random.as_bytes()[1]]) as i64 % 151;
    (225 + jitter) * 1000
}
fn admission_allowed(connection: &rusqlite::Connection) -> Result<(), ApiError> {
    if metadata::<Option<String>>(connection, "uninstallPermit")?
        .flatten()
        .is_some()
    {
        return Err(ApiError::new(
            "ADMISSION_DISABLED",
            "서비스 해제가 준비되어 신규 배정을 중지했습니다. 다시 설치하거나 해제를 취소하세요.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
