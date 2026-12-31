//! omp 계정 브릿지.
//!
//! omp는 `anthropic`·`openai-codex` 요청을 pi-native 형식으로 이 브릿지에 보낸다.
//! 브릿지는 계정마다 하나씩 띄운 `omp auth-gateway`(계정 풀 1개로 고정) 중 하나를 골라 전달한다.
//! 계정 선택은 AAM이 관측한 사용량과 브릿지가 직접 본 한도 응답으로 결정하고, omp 세션 단위로 고정한다.

#[path = "bridge_native.rs"]
mod native;
#[path = "bridge_admission.rs"]
mod admission;
#[path = "bridge_api_key.rs"]
mod api_key;
#[path = "bridge_hub.rs"]
pub(crate) mod hub;
#[path = "bridge_failover.rs"]
mod failover;

use crate::{scheduler, store::{accounts, metadata, policy, set_metadata}, Service};
use hub::{hub_accounts, hub_exchange_load, parse_load, read_hub_client, Load, HubAccount, HubApiAccount, HubBilling, HubClient, HubFailure};
use crate::runtime_health::{self, ResourceGuard, ResourceStatus};
use aam_protocol::{now_ms, Account, ApiError, Paths, QuotaBucket};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU16, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant, SystemTime},
};

/// 기본 브릿지 포트. 브릿지가 아직 없을 때의 상태 표시에만 쓴다. 실제 포트는 `ports()`다.
pub const PORT: u16 = aam_protocol::BRIDGE_PORT;

/// 이 서비스가 쓰는 omp 연결 포트 묶음(`AAM_HOME/ports.json`, 없으면 기본). 한 기계에서 OS 사용자마다 다르다.
/// `aam omp-broker connect`가 처음 연결할 때 정해 적는다. 묶음은 한 번 정하면 바뀌지 않지만, 서비스가 연결보다 먼저
/// 떠 있을 수 있으므로 매번 읽는다(작은 파일 하나).
fn ports() -> aam_protocol::ports::OmpPorts {
    static HOME: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    HOME.get_or_init(|| Paths::discover().ok().map(|paths| paths.home))
        .as_deref()
        .map(aam_protocol::ports::read)
        .unwrap_or_default()
}
/// 인증 전 자원 소모 상한: 한 요청(헤더+본문)을 받는 전체 마감. 연결 수 상한은 `admission`이 관리한다.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// native broker 요청 하나의 전체 마감(헤더 수신부터). long-poll 최대 25초에 인증 확인 여유를 더한다.
const NATIVE_REQUEST_DEADLINE: Duration = Duration::from_secs(45);
/// 허브 계정 gateway의 long-poll을 이 서비스가 대신 재우는 최대 시간과, 깨어나 허브에 한 번 묻는 데 남겨 두는 시간.
/// omp는 `wait + 1초`(최소 10초) 뒤 요청을 끊으므로, 재우는 시간과 묻는 시간의 합이 `wait`를 넘지 않게 한다.
const HUB_POLL_MAX: Duration = Duration::from_secs(25);
const HUB_POLL_FETCH: Duration = Duration::from_secs(5);
const HUB_POLL_SLICE: Duration = Duration::from_millis(500);
/// 같은 종류의 포화 로그 최소 간격.
const OVERLOAD_LOG_INTERVAL_MS: i64 = 5_000;
/// gateway 응답 대기. 긴 추론에서도 토큰 사이 간격은 이보다 짧다.
const UPSTREAM_READ_TIMEOUT: Duration = Duration::from_secs(300);
/// omp 확장(integrations/omp/aam-accounts.js)이 `/login`에 등록하는 Ojak 공급자와 원래 공급자.
/// 두 파일이 같은 표를 쓴다. 브릿지는 원래 공급자마다 계정 gateway를 띄운다.
pub const ALIASES: [(&str, &str); 5] = [
    ("ojak-claude", "anthropic"),
    ("ojak-codex", "openai-codex"),
    ("ojak-antigravity", "google-antigravity"),
    ("ojak-grok", "xai-oauth"),
    ("ojak-zai", "zai"),
];
/// 이름을 바꾸기 전 공급자 ID. 이미 이 이름으로 모델을 불러 둔 실행 중인 omp 세션이 끊기지 않도록 요청만 받는다.
const LEGACY_ALIASES: [(&str, &str); 5] = [
    ("aam-claude", "anthropic"),
    ("aam-codex", "openai-codex"),
    ("aam-antigravity", "google-antigravity"),
    ("aam-grok", "xai-oauth"),
    ("aam-zai", "zai"),
];
/// 브릿지 토큰은 만료되지 않는다. omp 확장의 로그인과 같은 먼 만료 시각을 준다.
const LOGIN_LIFETIME_MS: u128 = 10 * 365 * 24 * 60 * 60 * 1000;


/// Ojak 공급자 이름이나 원래 공급자 이름을 원래 공급자로 바꾼다. 브릿지가 맡지 않는 공급자면 `None`.
fn upstream(provider: &str) -> Option<&'static str> {
    ALIASES
        .iter()
        .chain(&LEGACY_ALIASES)
        .find(|(alias, original)| *alias == provider || *original == provider)
        .map(|(_, original)| *original)
}

/// 아직 broker에 없는 Ojak 공급자. 원래 공급자 gateway가 실행 중이거나 이전 ID로 로그인돼 있으면 올린다.
/// 이미 있는 항목은 다시 쓰지 않고, 어떤 자격 증명도 지우지 않는다.
pub(crate) fn missing_ojak_logins(logged_in: &[String], running: &[String]) -> Vec<&'static str> {
    let has = |name: &str| logged_in.iter().any(|item| item == name);
    ALIASES
        .iter()
        .filter(|(ojak, upstream)| {
            if has(ojak) {
                return false;
            }
            let legacy = LEGACY_ALIASES.iter().any(|(old, original)| original == upstream && has(old));
            legacy || running.iter().any(|item| item == *upstream)
        })
        .map(|(ojak, _)| *ojak)
        .collect()
}

/// Anthropic 프롬프트 캐시 수명과 맞춘 세션 고정 유지 시간.
const STICKY_MS: i64 = 60 * 60_000;
/// 메뉴바·앱이 "지금 쓰는 모델"로 보는 기간(ms).
const RECENT_MODEL_MS: i64 = 15 * 60_000;
/// 고정된 대화를 다른 계정으로 옮길 수 있는 최소 휴지 시간. 공급자 프롬프트 캐시의 기본 유지 시간(5분)과 같아서,
/// 이만큼 쉰 대화는 옮겨도 따뜻한 캐시를 잃지 않는다.
const STICKY_MOVE_IDLE_MS: i64 = 5 * 60_000;
/// 동시 세션 분산에 쓰는 "사용 중" 판정 시간.
const ACTIVE_MS: i64 = 15 * 60_000;
/// omp와 같은 기준: 5시간 한도를 이만큼 쓴 계정은 뒤로 미룬다.
const HOT_PRIMARY_PERCENT: f64 = 85.0;
/// 한도 여유(`weekly_pace`)가 다른 계정의 몇 배까지 새 대화를 더 받게 할지. 리셋 직전에는 여유가 수십 배로 커져 상한이 없으면 한 계정에 몰린다.
const PACE_SHARE_MAX: f64 = 4.0;
/// 다른 기기의 대화 수를 허브와 주고받는 간격. 이 기기에 진행 중인 대화가 없으면 뜸하게 묻는다.
const LOAD_EXCHANGE_BUSY: Duration = Duration::from_secs(10);
const LOAD_EXCHANGE_IDLE: Duration = Duration::from_secs(30);
/// 이보다 오래된 다른 기기의 대화 수는 쓰지 않는다. 허브가 끊기면 이 기기 대화만 보고 고른다.
const LOAD_FRESH_MS: i64 = 75_000;
const SYNC_MS: i64 = 60_000;
const RESPAWN_BACKOFF_MS: i64 = 10_000;
/// gateway 재시작 뒤 새 모델 요청을 닫아 두는 최대 시간. omp gateway는 Windows 첫 기동에 1분 넘게 걸릴 수 있다.
const GATEWAY_RESTART_FENCE_MS: i64 = 120_000;
const UNHEALTHY_MS: i64 = 15_000;
const QUOTA_BLOCK_MS: i64 = 30 * 60_000;
const RATE_BLOCK_MS: i64 = 60_000;
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 64 * 1024 * 1024;
/// 응답 뒤 연결을 닫기 전에 상대가 아직 보내는 바이트를 버리는 한도(`finish`). 바이트·전체 시간·무소식 시간 모두 유한하다.
const CLOSE_DRAIN_MAX: usize = MAX_BODY + MAX_HEAD;
const CLOSE_DRAIN_DEADLINE: Duration = Duration::from_secs(3);
const CLOSE_DRAIN_IDLE: Duration = Duration::from_millis(250);
const PEEK_LIMIT: usize = 64 * 1024;
/// bridge.log·gateway 로그가 이 크기를 넘으면 회전한다.
const LOG_ROTATE_BYTES: u64 = 4 * 1024 * 1024;
/// sticky 세션 맵 상한. 넘으면 last_used가 오래된 항목부터 버린다.
const MAX_STICKY_SESSIONS: usize = 512;
/// 로그에 남기는 계정 별칭. identity의 sha256 앞 12 hex. 이메일·조직 ID는 넣지 않는다.
const ACCOUNT_KEY_HEX: usize = 12;
/// 로그 한 칸에 허용하는 모델 문자열 길이.
const LOG_MODEL_LIMIT: usize = 128;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub enabled: bool,
}

fn read_settings(paths: &Paths) -> Settings {
    fs::read(paths.bridge_settings())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn user_home() -> Option<PathBuf> {
    aam_protocol::user_home()
}
fn native_omp() -> Option<PathBuf> {
    aam_protocol::native_omp()
}
fn read_secret(path: PathBuf) -> Option<String> {
    fs::read_to_string(path).ok().map(|text| text.trim().to_owned()).filter(|text| !text.is_empty())
}
fn broker_token() -> Option<String> {
    read_secret(user_home()?.join(".omp/auth-broker.token"))
}

/// 브릿지 인증 토큰. omp는 `models.yml`의 `!cat` 명령으로 읽으므로 파일에 평문 복사하지 않는다.
fn ensure_token(paths: &Paths) -> io::Result<String> {
    ensure_secret(&paths.bridge_token())
}

fn ensure_secret(path: &Path) -> io::Result<String> {
    let path = path.to_path_buf();
    if let Some(token) = read_secret(path.clone()) {
        return Ok(token);
    }
    if let Some(parent) = path.parent() { fs::create_dir_all(parent)?; }
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let mut file = aam_protocol::secure::private_options(fs::OpenOptions::new().write(true).create_new(true)).open(&path)?;
    file.write_all(token.as_bytes())?;
    Ok(token)
}

// ───────────────────────────── 계정 선택 ─────────────────────────────

/// 선택기에 넘기는 계정 후보 한 개.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub key: String,
    pub buckets: Vec<QuotaBucket>,
    pub healthy: bool,
    /// AAM 배정 정책의 "배정 포함". 끈 계정은 omp 요청에도 쓰지 않는다.
    pub enabled: bool,
    /// 공급자 수동 배정 계정. 새 대화는 이 계정이 받을 수 있으면 먼저 준다.
    pub pinned: bool,
    /// 정책이 추가 과금 경로(Codex 크레딧·Claude 추가 사용량)를 켰고, 이 계정에 신선한 관측이 그 경로를 명시하면
    /// 관측 신선도 기준(ms). 구독 한도가 남은 계정이 하나도 없을 때만 `choose`가 쓴다. 선택 상태는 저장하지 않는다.
    pub paid_fallback: Option<i64>,
    /// API 크레딧 키 후보(`tool == "api"`). 한도 버킷이 없어 일반 규칙으로는 "여유 있는 계정"으로 보이므로 `choose`가 일반 후보·
    /// "모두 소진" 판정·추가 과금 fallback에서 처음부터 뺀다. Claude는 활성 구독이 없거나 모두 해당 모델 한도를 소진했을 때 쓴다.
    /// 이 후보의 `paid_fallback`은 정책이 켜져 있고 키가 사용 가능(월 상한 미만)할 때만 `Some(관측 신선도 ms)`다.
    pub api_credit: bool,
    /// API 키 후보의 이번 달 추정 사용액(USD). 새 대화에서 덜 쓴 키를 먼저 고르는 데만 쓴다(진행 중 대화는 고정 유지). 구독 후보는 0.
    pub api_used: f64,
    /// API 키 후보가 후보를 만들 때(입장 시점) 속한 크레딧 풀 id. 응답이 끝난 뒤 사용액을 이 풀에 쌓는다(도중 풀 이동과 무관). 구독 후보·풀 밖 키는 `None`.
    pub api_pool: Option<String>,
    /// 소비 균형 모드에서 구독이 남아 있어도 새 대화에 선제적으로 쓸 수 있는 API 키 후보일 때만 `Some`. 구독 후보는 `None`.
    /// 허용 기간이 진행 중이고, 사용량 미확인 요청이 없고, 남은 예산이 있고, 월 상한 아래일 때만 채운다.
    pub proactive: Option<Proactive>,
    /// 소비 균형 모드. 켜져 있으면 새 대화는 (남은 허용량 ÷ 남은 기간)이 큰 후보를 먼저 받는다.
    pub balanced: bool,
    /// 소비 균형 모드의 "리셋 전 사용" 기준(ms, 정책 `expiringWindowHours`). 0이면 꺼짐(다른 모드·API 키 후보).
    /// 안전 여유량 안쪽이어도 가장 빡빡한 긴 주기 한도가 이 시간 안에 리셋되면 새 대화를 먼저 받는다. `scheduler::use_before_reset` 참고.
    pub use_before_reset_ms: i64,
    /// 병행 사용 옵트인(Codex 전용, `codexCreditsParallel`·`codexApiParallel`)이 이 후보의 추가 과금 경로를 열었는지.
    /// 켜져 있으면 한도가 남은 구독 후보가 있을 때도 `choose`가 이 후보를 새 대화 후보에 함께 올린다(`parallel_pool`).
    pub parallel: bool,
    /// 이 계정에서 곧 만료되는 초기화권의 만료 시각(`codexAutoReset`). 있으면 만료 전에 한도를 쓰도록 새 대화를 먼저 받는다.
    pub coupon_expires_at: Option<i64>,
    /// 다른 기기에서 이 구독 계정으로 진행 중인 대화 수. 구독 계정끼리 비교할 때만 쓴다. API 키에는 이 값이 없어, 구독과 유료 경로를
    /// 비교하는 데 쓰면 구독만 바빠 보여 돈이 드는 쪽으로 샌다.
    pub elsewhere: usize,
}

/// 초기화권 만료가 이 시간 안이면 그 계정을 먼저 쓴다(주간 한도 한 주기).
const COUPON_WINDOW_MS: i64 = 7 * 86_400_000;
/// 초기화권 우선 배정으로 한 계정에 몰아 주는 진행 중 대화 수. 넘으면 기존 순서로 나눠 요청 속도 제한을 피한다.
const COUPON_ACTIVE_MAX: usize = 4;

/// 선제 사용이 열린 API 크레딧 후보의 판정 입력. 그 키가 속한 풀 기준의 값이며 Console 잔액이 아니다.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Proactive {
    /// 키가 속한 풀 id. 같은 풀의 키는 잔액을 나눠 쓰므로 진행 중 대화 예약도 풀 단위로 센다.
    pub pool: String,
    /// (남은 예산 비율) ÷ (남은 기간 비율). 구독 한도의 같은 비율과 직접 비교한다.
    pub pace: f64,
    /// 풀에 남은 추정 예산(USD).
    pub remaining_usd: f64,
}
/// 선제 사용으로 새 대화를 받으려면 남아 있어야 하는 최소 예산(USD). 한 요청의 실제 비용은 미리 알 수 없어서 보수적 여유를 둔다.
/// 이미 진행 중인 대화는 이 값과 무관하게 같은 키를 유지한다.
const PROACTIVE_MIN_REMAINING_USD: f64 = 5.0;

/// 정책의 추가 과금 경로 옵트인. 모두 꺼져 있으면(기본) 브릿지 선택은 바뀌지 않는다.
#[derive(Debug, Clone, Default)]
pub(crate) struct PaidPolicy {
    pub credits: bool,
    pub extra: bool,
    /// 두 옵트인 중 하나라도 켜졌을 때만 관측 신선도 기준(ms).
    pub fresh_ms: Option<i64>,
    pub stale_seconds: u64,
    /// API 크레딧 fallback 옵트인, 월 상한(USD), 소진 관측 신선도 기준(ms). 옵트인과 무관하게 정책 값을 그대로 담는다.
    pub api: bool,
    /// Claude 키마다 따로 적용하는 월 상한(USD). 합계가 아니다.
    pub api_limit_usd: f64,
    pub api_fresh_ms: i64,
    /// 소비 균형 모드이고 `balanceApiCredit`·`useApiCreditAfterLimit`가 모두 켜졌는지(Claude 풀의 선제 사용).
    pub balance: bool,
    /// 소비 균형 모드이고 `balanceApiCredit`·`useOpenaiApiAfterLimit`가 모두 켜졌는지(OpenAI 풀의 선제 사용).
    pub openai_balance: bool,
    /// 사용자가 확인한 크레딧 풀. 키가 풀에 속하면 한도 뒤 fallback도 그 풀이 진행 중일 때만 열린다.
    pub grants: Vec<aam_protocol::ApiCreditGrant>,
    pub balanced_mode: bool,
    /// 소비 균형 모드일 때만 `expiringWindowHours`를 ms로 담는다. 그 밖의 모드는 0(리셋 전 사용 꺼짐).
    pub use_before_reset_ms: i64,
    /// OpenAI API 키 fallback 옵트인과 월 상한(USD, 모든 OpenAI 키 합계). Claude 쪽 `api`·`api_limit_usd`와 독립이다.
    pub openai_api: bool,
    pub openai_api_limit_usd: f64,
    /// Codex 크레딧 병행 사용(`codexCreditsParallel`). 크레딧 fallback 옵트인(`credits`)도 켜져 있을 때만 참이다.
    pub credits_parallel: bool,
    /// OpenAI API 키 병행 사용(`codexApiParallel`). OpenAI API fallback 옵트인(`openai_api`)도 켜져 있을 때만 참이다.
    pub openai_api_parallel: bool,
    /// 지운 키의 이번 달 사용액(공급자별)과 풀별 사용액·미확인 요청 수.
    pub ledger: scheduler::ApiLedger,
}
impl PaidPolicy {
    pub(crate) fn of(policy: &aam_protocol::Policy, ledger: scheduler::ApiLedger) -> Self {
        let fresh = policy.stale_after_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64;
        Self {
            credits: policy.use_credits_after_limit,
            extra: policy.use_extra_usage_after_limit,
            fresh_ms: (policy.use_credits_after_limit || policy.use_extra_usage_after_limit).then_some(fresh),
            stale_seconds: policy.stale_after_seconds,
            api: policy.use_api_credit_after_limit,
            api_limit_usd: policy.api_credit_monthly_limit_usd,
            api_fresh_ms: fresh,
            balanced_mode: policy.allocation_mode == aam_protocol::AllocationMode::ExpiryBalanced,
            use_before_reset_ms: if policy.allocation_mode == aam_protocol::AllocationMode::ExpiryBalanced { i64::from(policy.expiring_window_hours).saturating_mul(3_600_000) } else { 0 },
            balance: policy.allocation_mode == aam_protocol::AllocationMode::ExpiryBalanced && policy.balance_api_credit && policy.use_api_credit_after_limit,
            openai_balance: policy.allocation_mode == aam_protocol::AllocationMode::ExpiryBalanced && policy.balance_api_credit && policy.use_openai_api_after_limit,
            openai_api: policy.use_openai_api_after_limit,
            openai_api_limit_usd: policy.openai_api_monthly_limit_usd,
            credits_parallel: policy.codex_credits_parallel && policy.use_credits_after_limit,
            openai_api_parallel: policy.codex_api_parallel && policy.use_openai_api_after_limit,
            grants: policy.api_credit_grants.clone(),
            ledger,
        }
    }
}

/// 호출 단위 과금 제한(`X-Ojak-Billing` 헤더, 확장이 `OJAK_BILLING` 환경 변수나 경로 범위 파일로 붙인다).
/// 헤더가 없으면 기존 정책 그대로다. 모르는 값은 외부 호출 전에 거절한다(조용히 무시하지 않는다).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Billing {
    Any,
    /// 기존 구독만. 크레딧·추가 사용량·API 키(기기·허브)·안전 여유량 안쪽·한도 미확인 계정은 이 요청의 후보에서 뺀다.
    SubscriptionOnly,
}
/// `GET /v1/admission`이 알리는 지원 값. 확장은 이 목록에 요청한 값이 없으면 보내지 않는다(오래된 서비스 = fail closed).
pub(crate) const BILLING_MODES: [&str; 1] = ["subscription-only"];
/// 구독 전용 요청의 최소 여유(%). 한 요청 도중 한도를 넘어 공급자 쪽 크레딧·추가 사용량으로 넘어갈 여지를 줄인다. 정책 안전 여유량이 더 크면 그 값을 쓴다.
const SUBSCRIPTION_ONLY_HEADROOM: f64 = 5.0;

fn billing_mode(value: Option<&str>) -> Option<Billing> {
    match value.map(str::trim) {
        None => Some(Billing::Any),
        Some("subscription-only") => Some(Billing::SubscriptionOnly),
        Some(_) => None,
    }
}

/// 구독 전용 요청이 쓸 수 있는 후보인지. 구독 계정(API 키 아님)이고, 요청 모델에 걸리는 한도가 하나 이상 있으며,
/// 그 한도가 모두 사용률이 알려져 있고 관측이 신선하며(`fresh_ms`), 여유(`SUBSCRIPTION_ONLY_HEADROOM`·안전 여유량 중 큰 값)가 남았을 때만 참이다.
/// 하나라도 모르면 거짓이다(fail closed).
fn subscription_verified(candidate: &Candidate, model: &str, reserve: f64, fresh_ms: i64, now: i64) -> bool {
    if candidate.api_credit {
        return false;
    }
    let headroom = reserve.max(SUBSCRIPTION_ONLY_HEADROOM);
    let mut seen = false;
    for bucket in candidate.buckets.iter().filter(|bucket| scheduler::applies(bucket, model)) {
        let Some(used) = bucket.used_percent else { return false };
        if bucket.observed_at > now || now - bucket.observed_at > fresh_ms || used >= 100.0 - headroom || exhausted(bucket, now) {
            return false;
        }
        seen = true;
    }
    seen
}

/// 구독 전용 요청의 후보 목록. 검증되지 않은 후보는 배정 제외와 같게 끄고, 모든 후보의 추가 과금 경로(크레딧 fallback·병행·선제 API)를 닫는다.
/// `choose`는 그대로 쓰며, 끈 후보는 어느 경로로도 고르지 않는다.
fn restrict_to_subscription(candidates: &mut [(Candidate, u16)], model: &str, reserve: f64, fresh_ms: i64, now: i64) {
    for (candidate, _) in candidates.iter_mut() {
        let verified = subscription_verified(candidate, model, reserve, fresh_ms, now);
        candidate.enabled &= verified;
        candidate.paid_fallback = None;
        candidate.parallel = false;
        candidate.proactive = None;
    }
}

/// 고른 후보의 과금 경로 이름(시험 판정 응답용). 사용 기록 줄의 `reserve-fallback`·`api-credit` 표식과 같은 기준이다.
fn route_name(candidate: &Candidate, model: &str, reserve: f64, now: i64) -> &'static str {
    if candidate.api_credit {
        "api"
    } else if candidate.paid_fallback.is_some() && candidate.buckets.iter().any(|bucket| scheduler::applies(bucket, model) && exhausted(bucket, now)) {
        "credit"
    } else if in_reserve(&candidate.buckets, model, reserve) {
        "reserve"
    } else {
        "subscription"
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Sticky {
    pub key: String,
    pub model: String,
    /// omp가 요청에 싣는 작업 폴더. 프로젝트별 사용 현황 표시에 쓴다.
    pub cwd: Option<String>,
    pub last_used: i64,
    pub requests: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Block {
    pub key: String,
    /// `None`이면 계정 전체, `Some`이면 그 모델 계열만 막는다.
    pub scope: Option<String>,
    pub until: i64,
    pub observed_at: i64,
    pub reason: String,
    /// 사용량 한도 응답이면 참, 요청 속도 제한이면 거짓.
    pub quota: bool,
    /// `until`이 Ojak의 추정(응답이 리셋 시각을 알려 주지 않아 쓴 기본 대기)이면 참. 공급자가 알려 준 시각이면 거짓.
    pub estimate: bool,
}
/// 조직 크레딧 잔액이 바닥났다는 응답으로 건 차단의 사유. 이 차단만 새 크레딧 확인으로 풀린다(`Bridge::credit_confirmed`).
const CREDIT_EXHAUSTED_REASON: &str = "API 크레딧 잔액 소진";

/// 요청 모델의 한도 범위. Claude의 응답만으로 공용 한도 소진을 단정하지 않고 모델 계열에 한정한다.
pub(crate) fn block_scope(provider: &str, model: &str) -> Option<String> {
    let model = model.to_ascii_lowercase();
    match provider {
        "anthropic" => ["fable", "mythos", "sonnet", "opus", "haiku"].into_iter().find(|tier| model.contains(tier)).map(str::to_owned),
        "openai-codex" => Some(if model.contains("spark") { "spark" } else { "chat" }.to_owned()),
        "google-antigravity" => Some(if model.contains("gemini") { "gemini" } else { "claude-gpt" }.to_owned()),
        _ => None,
    }
}

fn exhausted(bucket: &QuotaBucket, now: i64) -> bool {
    let spent = bucket.status == "exhausted" || bucket.used_percent.is_some_and(|used| used >= 100.0);
    // 리셋 시각이 지난 소진 기록은 오래된 관측이므로 막지 않는다.
    spent && bucket.resets_at.is_none_or(|reset| reset > now)
}

/// 차단 범위가 이번 요청에 걸리는지. `None`은 계정 전체, `model:<id>`는 그 모델 하나만, 나머지는 모델 계열(`block_scope`)이다.
fn scope_applies(block: Option<&str>, scope: Option<&str>, model: &str) -> bool {
    match block {
        None => true,
        Some(block) => match block.strip_prefix("model:") {
            Some(blocked_model) => blocked_model.eq_ignore_ascii_case(model),
            None => Some(block) == scope,
        },
    }
}

fn blocked(blocks: &[Block], key: &str, scope: Option<&str>, model: &str, now: i64) -> bool {
    blocks
        .iter()
        .any(|block| block.key == key && block.until > now && scope_applies(block.scope.as_deref(), scope, model))
}

/// Codex의 "모델 수용량 초과"(turn_rate_limit_exceeded / at capacity)는 그 모델의 일시 제한이다. 같은 계정의 다른 모델은 쓸 수 있다.
fn model_capacity_limit(provider: &str, body: &[u8]) -> bool {
    if provider != "openai-codex" {
        return false;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    text.contains("turn_rate_limit") || text.contains("at capacity")
}

/// 응답 당시 공용 소진이 확인됐으면 공용 회복으로 해제할 수 있다. 모델 전용 소진도 있거나
/// 범위를 확인하지 못했다면 요청 모델 범위를 유지해 공용 잔량만으로 전용 차단을 풀지 않는다.
fn quota_response_scope(provider: &str, model: &str, buckets: &[QuotaBucket], now: i64, freshness_ms: i64) -> Option<String> {
    let relevant = |bucket: &&QuotaBucket| scheduler::applies(bucket, model) && exhausted(bucket, now);
    let shared = buckets.iter().filter(relevant).any(|bucket| bucket.model.is_none()
        && scheduler::exhausted_observation_fresh(bucket, now, freshness_ms));
    let model_only = buckets.iter().filter(relevant).any(|bucket| bucket.model.is_some());
    if provider == "anthropic" && shared && !model_only { None } else { block_scope(provider, model) }
}

fn quota_recovered(block: &Block, buckets: &[QuotaBucket], now: i64) -> bool {
    if !block.quota { return false; }
    let relevant = |bucket: &&QuotaBucket| match (block.scope.as_deref(), bucket.model.as_deref()) {
        (None, None) => true,
        (Some(_), None) => true,
        (Some(scope), Some(model)) => model.eq_ignore_ascii_case(scope),
        _ => false,
    };
    let mut found = false;
    for bucket in buckets.iter().filter(relevant) {
        found = true;
        if bucket.observed_at <= block.observed_at
            || bucket.observed_at > now
            || now.saturating_sub(bucket.observed_at) > 900_000
            || bucket.status != "known"
            || !bucket.used_percent.is_some_and(|used| used.is_finite() && (0.0..100.0).contains(&used))
            || bucket.resets_at.is_some_and(|reset| reset <= now)
        { return false; }
    }
    let scoped = block.scope.as_deref().is_none_or(|scope| scope == "chat"
        || buckets.iter().any(|bucket| bucket.model.as_deref().is_some_and(|model| model.eq_ignore_ascii_case(scope))));
    found && scoped
}

/// 허브 계정의 한도 차단을 다시 확인하는 간격. 이 기기는 허브 계정의 사용량을 조회하지 못해(`account_view`가 빈 버킷)
/// 한도가 실제로 풀려도 알 수 없다. 그래서 공급자가 알려 준 리셋 예상 시각까지 막지 않고, 이 간격이 지나면 차단을 풀어
/// 다음 요청 한 번으로 다시 확인한다. 아직 소진이면 공급자가 곧바로 거절해 새 차단이 생긴다(계정당 이 간격에 한 번).
const HUB_QUOTA_RECHECK_MS: i64 = 30 * 60_000;

fn retain_quota_blocks(blocks: &mut Vec<Block>, gateways: &[Gateway], accounts: Option<&[Account]>, now: i64) {
    blocks.retain(|block| {
        let gateway = gateways.iter().find(|gateway| gateway.key() == block.key);
        if block.quota && gateway.is_some_and(|gateway| gateway.hub.is_some()) && now - block.observed_at >= HUB_QUOTA_RECHECK_MS {
            return false;
        }
        block.until > now && !accounts.is_some_and(|accounts| {
            gateway.is_some_and(|gateway| {
                let (buckets, enabled, _, _) = account_view(gateway, accounts, None, &PaidPolicy::default(), now);
                enabled && quota_recovered(block, &buckets, now)
            })
        })
    });
}

/// 리셋 전까지 남은 한도를 시간당 얼마나 써야 다 쓰는지. 클수록 먼저 쓰는 게 이득이다.
/// 요청에 걸리는 주간 한도 중 가장 빡빡한 값을 쓴다.
fn weekly_drain(buckets: &[QuotaBucket], model: &str, now: i64) -> f64 {
    buckets
        .iter()
        .filter(|bucket| scheduler::applies(bucket, model) && !scheduler::short_window(bucket))
        .filter_map(|bucket| {
            let used = bucket.used_percent?;
            let remaining = ((100.0 - used) / 100.0).clamp(0.0, 1.0);
            let hours = bucket
                .resets_at
                .map_or(168.0, |reset| ((reset - now).max(60_000) as f64 / 3_600_000.0).min(168.0));
            Some(remaining / hours)
        })
        .fold(None, |min: Option<f64>, value| Some(min.map_or(value, |current| current.min(value))))
        .unwrap_or(0.0)
}

/// 소비 균형용 비율: (남은 허용량 비율) ÷ (리셋까지 남은 기간 비율, 주 168시간 기준). 클수록 일정보다 덜 써서 리셋 전에 쓰는 게 이득이다.
/// 요청에 걸리는 긴 주기 한도 중 가장 빡빡한 값이며, 한도 정보가 없으면 `None`(API와 비교하지 않는다).
fn weekly_pace(buckets: &[QuotaBucket], model: &str, now: i64) -> Option<f64> {
    buckets
        .iter()
        .filter(|bucket| scheduler::applies(bucket, model) && !scheduler::short_window(bucket))
        .filter_map(|bucket| {
            let used = bucket.used_percent.filter(|used| used.is_finite())?;
            let remaining = ((100.0 - used) / 100.0).clamp(0.0, 1.0);
            let hours = bucket
                .resets_at
                .map_or(168.0, |reset| ((reset - now).max(60_000) as f64 / 3_600_000.0).min(168.0));
            Some(remaining / (hours / 168.0))
        })
        .fold(None, |min: Option<f64>, value| Some(min.map_or(value, |current| current.min(value))))
}

/// 요청에 걸리는 5시간 한도 중 가장 많이 쓴 값(%). 5시간 한도가 없는 계정(인증된 Claude Ultra·ChatGPT Pro 등)은 단기 압박이 없는 것이므로 0이다.
fn primary_used(buckets: &[QuotaBucket], model: &str) -> f64 {
    buckets
        .iter()
        .filter(|bucket| scheduler::applies(bucket, model) && scheduler::short_window(bucket))
        .filter_map(|bucket| bucket.used_percent)
        .fold(0.0, f64::max)
}

/// 요청 모델에 걸리는 한도 중 하나라도 안전 여유량 안쪽까지 썼는지.
fn in_reserve(buckets: &[QuotaBucket], model: &str, reserve: f64) -> bool {
    reserve > 0.0 && buckets.iter().any(|bucket| scheduler::applies(bucket, model) && bucket.used_percent.is_some_and(|used| used >= 100.0 - reserve))
}

/// 요청에 걸리는 한도가 전부 "신선한 소진 관측"이고 공용 한도(모델 전용 아님)일 때만 추가 과금 경로가 받는다.
fn paid_cover(buckets: &[QuotaBucket], model: &str, now: i64, fresh_ms: i64) -> bool {
    let mut spent = false;
    for bucket in buckets.iter().filter(|bucket| scheduler::applies(bucket, model)) {
        if exhausted(bucket, now) {
            if bucket.model.is_some() || !scheduler::exhausted_observation_fresh(bucket, now, fresh_ms) {
                return false;
            }
            spent = true;
        }
    }
    spent
}

/// API 키 풀. 요청 공급자(`anthropic`·`openai-codex`)에 대응하는 API 키 공급자의 키만 본다(Claude 키는 Codex 요청에, OpenAI 키는 Claude 요청에 절대 쓰지 않는다).
/// Claude는 활성 구독이 없으면 명시된 API 옵트인으로만 사용한다. 활성 구독은 모두 건강하고 요청 모델에 적용되는
/// 신선한 소진 관측 또는 유효한 한도 오류 차단이 있어야 한다. 다른 모델의 한도·속도 제한·장애는 과금 전환 근거가 아니다.
/// OpenAI는 기존 공용 한도 소진 조건을 유지한다.
fn api_credit_pool(candidates: &[Candidate], provider: &str, model: &str, scope: Option<&str>, blocks: &[Block], tried: &[String], now: i64) -> Vec<usize> {
    let Some(api) = aam_adapters::api_credit::ApiProvider::of_request(provider).filter(|api| aam_adapters::api_credit::priced(*api, model)) else {
        return Vec::new();
    };
    let prefix = format!("{}|", api.id());
    if api != aam_adapters::api_credit::ApiProvider::Anthropic && !candidates.iter().any(|candidate| !candidate.api_credit && candidate.enabled) {
        return Vec::new();
    }
    let usable: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            candidate.api_credit
                && candidate.key.starts_with(&prefix)
                && candidate.healthy
                && candidate.enabled
                && !tried.contains(&candidate.key)
                && !blocked(blocks, &candidate.key, scope, model, now)
                && candidate.paid_fallback.is_some_and(|fresh_ms| {
                    candidates.iter().filter(|subscription| !subscription.api_credit && subscription.enabled).all(|subscription| {
                        subscription.healthy && if api == aam_adapters::api_credit::ApiProvider::Anthropic {
                            subscription.buckets.iter().any(|bucket| scheduler::applies(bucket, model)
                                && exhausted(bucket, now) && scheduler::exhausted_observation_fresh(bucket, now, fresh_ms))
                                || blocks.iter().any(|block| block.key == subscription.key && block.quota && block.until > now
                                    && block.observed_at <= now
                                    && scope_applies(block.scope.as_deref(), scope, model))
                        } else {
                            paid_cover(&subscription.buckets, model, now, fresh_ms)
                        }
                    })
                })
        })
        .map(|(index, _)| index)
        .collect();
    // 이 기기 자신의 API 키가 허브의 키보다 먼저다. 기기 키를 쓸 수 있는 동안에는 허브 키를 후보에 올리지 않고, 기기 키가 모두 막히거나 이미 시도했을 때만 허브 키로 넘어간다.
    let own: Vec<usize> = usable.iter().copied().filter(|index| !is_hub_api_key(&candidates[*index].key)).collect();
    if own.is_empty() { usable } else { own }
}

/// 병행 사용 후보(`Candidate::parallel`): 한도가 남은 구독 후보가 있을 때도 새 대화를 함께 받는 추가 과금 경로.
/// 크레딧 계정은 크레딧 fallback과 같은 조건(요청 모델의 공용 한도를 신선하게 소진, `paid_cover`)일 때만,
/// API 키는 요청 공급자에 대응하고 단가를 아는 모델일 때만 올린다. 기기 자신의 키가 있으면 허브 키보다 먼저다(`api_credit_pool`과 같다).
fn parallel_pool(candidates: &[Candidate], provider: &str, model: &str, scope: Option<&str>, blocks: &[Block], tried: &[String], now: i64) -> Vec<usize> {
    let open = |candidate: &Candidate| {
        candidate.parallel && candidate.healthy && candidate.enabled && !tried.contains(&candidate.key) && !blocked(blocks, &candidate.key, scope, model, now)
    };
    let mut found: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            !candidate.api_credit && open(candidate) && candidate.paid_fallback.is_some_and(|fresh_ms| paid_cover(&candidate.buckets, model, now, fresh_ms))
        })
        .map(|(index, _)| index)
        .collect();
    if let Some(api) = aam_adapters::api_credit::ApiProvider::of_request(provider).filter(|api| aam_adapters::api_credit::priced(*api, model)) {
        let prefix = format!("{}|", api.id());
        let keys: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate.api_credit && candidate.key.starts_with(&prefix) && open(candidate) && candidate.paid_fallback.is_some())
            .map(|(index, _)| index)
            .collect();
        let own: Vec<usize> = keys.iter().copied().filter(|index| !is_hub_api_key(&candidates[*index].key)).collect();
        found.extend(if own.is_empty() { keys } else { own });
    }
    found
}

/// 허브가 내주는 API 키 후보의 gateway 키(`<공급자>|hub-api:<허브가 계산한 별칭>`). 이 기기에는 gateway가 없고 키 값도 없다.
fn hub_api_key(account: &HubApiAccount) -> String {
    format!("{}|hub-api:{}", account.provider, account.account_key)
}

fn is_hub_api_key(key: &str) -> bool {
    identity_from_key(key).starts_with("hub-api:")
}

/// API 키 계정 하나를 이번 요청에 쓸 수 있는지와 그 키가 속한 풀. 후보를 만드는 `candidates()`와 허브가 다른 기기에 중계해도 되는지 보는
/// `relayable_api()`가 같은 판정을 쓴다(정책 옵트인·월 상한·사용자가 확인한 풀).
struct ApiGate {
    usable: bool,
    /// 이번 달 이 키의 추정 사용액(USD). 새 대화에서 덜 쓴 키를 먼저 고르는 데만 쓴다.
    used: f64,
    pool: Option<(String, scheduler::GrantView)>,
}

#[allow(clippy::too_many_arguments)]
fn api_gate(paid: &PaidPolicy, accounts: &[Account], native_account: Option<&str>, api: aam_adapters::api_credit::ApiProvider, missing_subscription: bool, openai_total: f64, openai_unmetered: bool, now: i64) -> ApiGate {
    use aam_adapters::api_credit::ApiProvider;
    // 키 계정은 한도 버킷이 없다. 정책이 켜져 있고 Claude 키는 그 키 자신의 이번 달 사용액이, OpenAI 키는 전체 키의 합계가 상한 미만일 때만 쓸 수 있으며,
    // 일반 후보로는 절대 쓰이지 않는다(`choose`). 키가 사용자가 확인한 풀에 속하면 그 풀이 진행 중일 때만(시작 전·만료·소진이면 한도 뒤 fallback도) 연다.
    let account = native_account.and_then(|id| accounts.iter().find(|account| account.id == id));
    let pool = native_account
        .and_then(|id| paid.grants.iter().find(|grant| grant.account_ids.iter().any(|key| key == id)))
        .map(|grant| (grant.id.clone(), scheduler::GrantView::of(grant, &paid.ledger, now)));
    let grant_open = pool.as_ref().is_none_or(|(_, view)| view.state == scheduler::GrantState::Active);
    let usable = account.is_some_and(|account| match api {
        ApiProvider::Anthropic => paid.api && !missing_subscription && grant_open && api_key::usable(api, account, scheduler::api_credit_used(account, now), paid.api_limit_usd),
        ApiProvider::OpenAi => paid.openai_api && match &pool {
            // 풀에 든 키는 사용자가 확인한 잔액과 만료일을 따른다(월 상한·이번 달 미계량은 보지 않는다).
            Some((_, view)) => view.openai_open() && api_key::usable(api, account, view.used, view.budget),
            // 풀 밖 키의 상한은 모든 키의 합계이고, 금액을 읽지 못한 요청이 한 번이라도 있으면 이번 달은 더 쓰지 않는다.
            None => !openai_unmetered && api_key::usable(api, account, openai_total, paid.openai_api_limit_usd),
        },
    });
    ApiGate { usable, used: account.map_or(0.0, |account| scheduler::api_credit_used(account, now)), pool }
}

/// 허브가 다른 기기에 중계해도 되는 API 키 gateway 하나.
struct RelayApi {
    id: String,
    provider: aam_adapters::api_credit::ApiProvider,
    key: String,
    identity: String,
    port: u16,
    pool: Option<String>,
}

/// 중계 본문(gateway 본문)에서 읽는 모델 ID와 대화 요청 여부. 읽지 못하면 모델 없음(허브가 보내지 않는다).
struct RelayHead {
    model: Option<String>,
    turn: bool,
}
impl RelayHead {
    /// 모델은 gateway가 실제로 실행하는 필드 그대로 읽는다(omp `pi-native-server.ts` `parseRequest`: `modelId` → 문자열 `model` → `model.id`).
    /// 요금 검사와 금액 기록이 실행 모델과 어긋나지 않게, 공급자 접두사가 이 키의 공급자가 아니거나 `options.model.id`가 실행 모델과 다르면 모델 없음으로 본다.
    fn read(body: &[u8], provider: &str) -> Self {
        let Ok(value) = serde_json::from_slice::<Value>(body) else { return Self { model: None, turn: false } };
        let text = |pointer: &str| value.pointer(pointer).and_then(Value::as_str).filter(|id| !id.is_empty());
        let executed = text("/modelId").or_else(|| text("/model")).or_else(|| text("/model/id"));
        let id = executed.and_then(|executed| match executed.split_once('/') {
            Some((prefix, id)) => (prefix == provider && !id.is_empty()).then_some(id),
            None => Some(executed),
        });
        let consistent = |id: &str| text("/options/model/id").is_none_or(|declared| declared == id);
        Self { model: id.filter(|id| consistent(id)).map(str::to_owned), turn: value.pointer("/options/model").is_some() }
    }
}

/// 활성 Claude 프로필이 연결 실패로 gateway 목록에서 빠졌다면 과금 전환으로 장애를 숨기지 않는다.
/// 단 허브가 이 기기에 Claude 구독을 내주고 있으면, 이 기기에서 로그인이 확인되지 않은 프로필은 세지 않는다.
/// 그 프로필은 구독 경로가 아니라(허브가 대신한다) 남은 설정일 뿐이고, 세면 허브 기기의 API 전환이 영영 막힌다(0.37.1).
fn missing_claude_gateway(accounts: &[Account], gateways: &[Gateway]) -> bool {
    let hub_claude = gateways.iter().any(|gateway| !gateway.api_credit && gateway.provider == "anthropic" && gateway.hub.is_some());
    accounts.iter().filter(|account| account.tool == "claude" && account.enabled && !(hub_claude && account.auth_status != "authenticated")).any(|account| {
        !gateways.iter().any(|gateway| !gateway.api_credit && gateway.provider == "anthropic"
            && (gateway.native_account.as_deref() == Some(account.id.as_str())
                || (account.email.as_deref().is_some_and(|email| email.eq_ignore_ascii_case(&gateway.email))
                    && account.identity_key.as_deref().and_then(|key| key.split('|').find_map(|part| part.strip_prefix("workspace:")))
                        .is_some_and(|org| org.eq_ignore_ascii_case(&gateway.org)))))
    })
}

/// API를 선택하지 못한 이유만 반환한다. 키·계정 이름·이메일·공급자 응답 본문은 포함하지 않는다.
fn claude_api_reasons(accounts: &[Account], paid: &PaidPolicy, candidates: &[(Candidate, u16)], model: &str, blocks: &[Block], tried: &[String], now: i64) -> Vec<(&'static str, &'static str)> {
    use aam_adapters::api_credit::ApiProvider;
    if !paid.api { return vec![("API_OPT_IN_OFF", "Claude API 전환 설정이 꺼져 있어요.")]; }
    if !aam_adapters::api_credit::priced(ApiProvider::Anthropic, model) {
        return vec![("API_MODEL_UNPRICED", "요청 모델의 API 단가를 확인할 수 없어요.")];
    }
    let scope = block_scope("anthropic", model);
    let mut reasons = Vec::new();
    for account in accounts.iter().filter(|account| ApiProvider::Anthropic.owns(account)) {
        let period = paid.grants.iter().find(|grant| grant.account_ids.contains(&account.id))
            .map(|grant| scheduler::GrantView::of(grant, &paid.ledger, now).state);
        let candidate = account.identity_key.as_deref().and_then(|identity| candidates.iter()
            .find(|(candidate, _)| candidate.api_credit && identity_from_key(&candidate.key) == identity).map(|(candidate, _)| candidate));
        let reason = if !account.enabled {
            ("API_KEY_DISABLED", "API 키가 사용 중지돼 있어요.")
        } else if account.auth_status != "authenticated" {
            ("API_AUTH_REQUIRED", "API 키 인증을 확인해야 해요.")
        } else if period == Some(scheduler::GrantState::Upcoming) {
            ("API_PERIOD_NOT_STARTED", "API 사용 허용 기간이 아직 시작되지 않았어요.")
        } else if period == Some(scheduler::GrantState::Expired) {
            ("API_PERIOD_EXPIRED", "API 사용 허용 기간이 만료됐어요. 연결 화면의 금액·기간을 확인해 주세요.")
        } else if period == Some(scheduler::GrantState::Exhausted) {
            ("API_BUDGET_EXHAUSTED", "API 크레딧 예산을 모두 사용했어요.")
        } else if !api_key::usable(ApiProvider::Anthropic, account, scheduler::api_credit_used(account, now), paid.api_limit_usd) {
            ("API_MONTHLY_CAP", "API 키의 월 추정 사용액 상한에 도달했어요.")
        } else if candidate.is_none_or(|candidate| !candidate.healthy) {
            ("API_GATEWAY_UNAVAILABLE", "API 연결이 준비되지 않았거나 연결에 실패했어요.")
        } else if candidate.is_some_and(|candidate| blocked(blocks, &candidate.key, scope.as_deref(), model, now) || tried.contains(&candidate.key)) {
            ("API_KEY_BLOCKED", "API 키가 요청을 거절했거나 한도·속도 제한으로 차단돼 있어요.")
        } else {
            ("SUBSCRIPTION_NOT_EXHAUSTED", "활성 구독의 연결 또는 해당 모델의 한도 소진을 확인할 수 없어 과금 전환을 멈췄어요.")
        };
        if !reasons.contains(&reason) { reasons.push(reason); }
    }
    if reasons.is_empty() { reasons.push(("API_KEY_MISSING", "등록된 Claude API 키가 없어요.")); }
    reasons
}

/// 요청에 쓸 계정을 고른다. 고를 수 없으면 `None`.
/// 순서: 세션 고정 → 안전 여유량이 남은 계정 우선 → (5시간 과열 여부, 동시 사용 세션 수, 주간 소진 급한 정도, 5시간 사용률).
/// 소비 균형에서는 동시 사용 수를 따로 보지 않고 `한도 여유 ÷ (진행 중 대화 + 1)`이 큰 계정부터 준다. 대화 수에는 허브가 알려 준 다른 기기의 대화도 넣는다.
/// 여유량 안쪽 계정은 여유 있는 계정이 하나도 없을 때만 새 세션을 받는다. 이미 고정된 세션은 소진 전까지 유지한다.
/// 예외: 고정 계정이 구독 계정이고 안전 여유량 안쪽이며(리셋 전 사용 후보 제외) 다른 구독 계정이 여유 있고,
/// 대화가 `STICKY_MOVE_IDLE_MS` 이상 쉬었을 때만 새 선택으로 옮긴다. 보조 요청(`turn == false`)은 옮기지 않고 고정 계정을 따른다.
/// 예외(소비 균형 한정): 가장 빡빡한 긴 주기 한도가 곧 리셋돼 남은 양이 어차피 사라질 여유량 안쪽 계정은 여유 있는 계정과 같은 풀에서, 리셋이 이른 순으로 먼저 받는다(`scheduler::use_before_reset`).
pub(crate) fn choose(
    candidates: &[Candidate],
    provider: &str,
    model: &str,
    session: Option<&str>,
    turn: bool,
    stickies: &HashMap<String, Sticky>,
    blocks: &[Block],
    tried: &[String],
    reserve: f64,
    now: i64,
) -> Option<usize> {
    let scope = block_scope(provider, model);
    // API 크레딧 키(`api_credit`)는 일반 후보가 아니다. 버킷이 비어 있으면 아래 규칙에서 정상 후보가 되므로 처음부터 뺀다.
    let eligible: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| {
            !candidate.api_credit
                && candidate.healthy
                && candidate.enabled
                && !tried.contains(&candidate.key)
                && !blocked(blocks, &candidate.key, scope.as_deref(), model, now)
                && !candidate
                    .buckets
                    .iter()
                    .any(|bucket| scheduler::applies(bucket, model) && exhausted(bucket, now))
        })
        .map(|(index, _)| index)
        .collect();
    // 병행 사용(Codex 전용 옵트인): 한도가 남은 구독 후보가 있어도 크레딧 계정·API 키를 새 대화 후보에 함께 올린다.
    // 구독 후보가 하나도 없으면 아래 기존 순서(구독 → 크레딧 → API)로 넘어가므로 여기서는 보지 않는다.
    let parallel: Vec<usize> = if eligible.is_empty() { Vec::new() } else { parallel_pool(candidates, provider, model, scope.as_deref(), blocks, tried, now) };
    // 크레딧 fallback: 구독 한도가 남아 쓸 수 있는 계정이 하나도 없을 때만, 한도가 막은 계정 중 신선한 소진 관측과
    // 명시된 추가 과금 경로(Codex 크레딧·Claude 추가 사용량)가 있는 계정을 후보로 삼는다. 매 요청마다 새로 계산하므로
    // 리셋·회복 관측이 들어오면 다음 요청부터 구독 계정이 이기고, 그 계정에 붙은 세션 고정도 그때 풀린다
    // (고정은 eligible 안에서만 유지된다). 한도가 남았지만 일시 차단·장애로 못 쓰는 구독 계정이 있으면 기다린다.
    let eligible = if eligible.is_empty()
        && candidates.iter().filter(|candidate| !candidate.api_credit).all(|candidate| {
            !candidate.enabled
                || candidate.buckets.iter().any(|bucket| scheduler::applies(bucket, model) && exhausted(bucket, now))
        })
    {
        candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                // 사용자가 제외한(enabled=false) 계정에는 절대 과금 경로를 쓰지 않는다. 일반 경로와 같은 조건이다.
                !candidate.api_credit
                    && candidate.healthy
                    && candidate.enabled
                    && !tried.contains(&candidate.key)
                    && !blocked(blocks, &candidate.key, scope.as_deref(), model, now)
                    && candidate.paid_fallback.is_some_and(|fresh_ms| paid_cover(&candidate.buckets, model, now, fresh_ms))
            })
            .map(|(index, _)| index)
            .collect()
    } else {
        eligible
    };
    // 구독 후보와 추가 과금 경로가 모두 비었을 때만 API 크레딧 키를 본다. 세션이 키에 고정돼 있어도 위에서 구독 후보가 생기면
    // 그쪽이 이긴다(고정은 eligible 안에서만 유지된다).
    let eligible = if eligible.is_empty() { api_credit_pool(candidates, provider, model, scope.as_deref(), blocks, tried, now) } else { eligible };
    let eligible: Vec<usize> = eligible.into_iter().chain(parallel.iter().copied()).collect();
    // 병행 순위의 동률 처리: 구독(0) → 크레딧(1) → API(2).
    let tier = |index: usize| -> u8 {
        if candidates[index].api_credit {
            2
        } else if parallel.contains(&index) {
            1
        } else {
            0
        }
    };
    // 소비 균형의 선제 API 후보: 구독 후보가 있고 단가를 아는 모델일 때만. 새 대화에서만 구독과 비교되고, 진행 중 대화는 아래 sticky가 이어 쓴다.
    // 허용 기간 상태·미확인 사용량·월 상한은 `candidates()`가 이미 걸러 `proactive`가 `Some`일 때만 여기 온다. 요청 공급자에 대응하는 키만 본다.
    let proactive_prefix = aam_adapters::api_credit::ApiProvider::of_request(provider).filter(|api| aam_adapters::api_credit::priced(*api, model)).map(|api| format!("{}|", api.id()));
    let proactive: Vec<usize> = if let Some(prefix) = proactive_prefix.filter(|_| eligible.iter().any(|index| !candidates[*index].api_credit)) {
        candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                candidate.api_credit
                    && candidate.key.starts_with(&prefix)
                    && candidate.proactive.is_some()
                    && candidate.healthy
                    && candidate.enabled
                    && !tried.contains(&candidate.key)
                    && !blocked(blocks, &candidate.key, scope.as_deref(), model, now)
            })
            .map(|(index, _)| index)
            .collect()
    } else {
        Vec::new()
    };
    // 소비 균형의 "리셋 전 사용": 안전 여유량 안쪽이어도 긴 주기 한도가 곧 리셋돼 남은 양이 사라질 계정은 여유 있는 계정처럼 새 대화를 받는다.
    // 5시간 한도·소진·차단·장애는 위 eligible에서 이미 걸러졌거나 `use_before_reset`이 거른다. 진행 중 대화(sticky)와 다른 모드에는 영향이 없다.
    let rush = |index: usize| -> Option<i64> {
        let candidate = &candidates[index];
        if !candidate.balanced || candidate.api_credit || candidate.use_before_reset_ms <= 0 || !in_reserve(&candidate.buckets, model, reserve) {
            return None;
        }
        scheduler::use_before_reset(candidate.buckets.iter().filter(|bucket| scheduler::applies(bucket, model)), reserve, candidate.use_before_reset_ms, now)
    };
    // 병행 후보는 한도를 이미 다 썼거나(크레딧) 한도가 없어서(API) 여유량으로 거르지 않는다.
    // 곧 만료되는 초기화권이 있는 구독 계정. 한도를 다 써야 초기화권이 값을 하므로 안전 여유량 안쪽까지 쓴다.
    let coupon = |index: usize| -> Option<i64> {
        candidates[index].coupon_expires_at.filter(|at| !parallel.contains(&index) && *at > now && *at - now <= COUPON_WINDOW_MS)
    };
    let roomy: Vec<usize> = eligible
        .iter()
        .copied()
        .filter(|index| !in_reserve(&candidates[*index].buckets, model, reserve) || rush(*index).is_some() || coupon(*index).is_some() || parallel.contains(index))
        .collect();
    if let Some(sticky) = session.and_then(|id| stickies.get(id)) {
        if now - sticky.last_used < STICKY_MS {
            // 진행 중인 대화는 프롬프트 캐시를 지키려고 안전 여유량 안쪽이어도 같은 계정에 둔다. 소진·차단·장애로
            // eligible에서 빠졌을 때만 옮긴다(그때는 어차피 캐시를 잃는다). 여유량은 새 대화의 순위에만 쓴다.
            // 예외: 캐시 수명만큼 쉰 대화는 옮겨도 잃을 캐시가 없으므로, 여유량 안쪽 구독 계정에서 여유 있는 다른 구독 계정으로 옮긴다.
            // 보조 요청은 고정을 갱신하지 않으므로 이 경로를 타지 않는다.
            if let Some(index) = eligible.iter().chain(proactive.iter()).copied().find(|index| candidates[*index].key == sticky.key) {
                let movable = turn
                    && now - sticky.last_used >= STICKY_MOVE_IDLE_MS
                    && !candidates[index].api_credit
                    && !parallel.contains(&index)
                    && in_reserve(&candidates[index].buckets, model, reserve)
                    && rush(index).is_none()
                    && coupon(index).is_none()
                    && roomy.iter().any(|other| *other != index && !candidates[*other].api_credit);
                if !movable {
                    return Some(index);
                }
            }
        }
    }
    let active = |key: &str| {
        stickies
            .iter()
            .filter(|(id, sticky)| Some(id.as_str()) != session && sticky.key == key && now - sticky.last_used < ACTIVE_MS)
            .count()
    };
    let busy = |candidate: &Candidate| active(&candidate.key) + candidate.elsewhere;
    let pool = if roomy.is_empty() { eligible } else { roomy };
    // 공급자 수동 배정: 진행 중인 대화(위 sticky)는 그대로 두고, 새 대화는 고정 계정이 받을 수 있으면 그 계정으로.
    // 고정 계정이 소진·차단·여유량 부족이면 pool에 없으므로 아래 자동 선택으로 넘어간다.
    if let Some(index) = pool.iter().copied().find(|index| candidates[*index].pinned) {
        return Some(index);
    }
    // 초기화권이 먼저 만료되는 계정부터 새 대화를 준다. 5시간 한도가 과열됐거나 이미 대화가 몰려 있으면 아래 기존 순서로 나눈다.
    if let Some(index) = pool
        .iter()
        .copied()
        .filter(|index| coupon(*index).is_some() && primary_used(&candidates[*index].buckets, model) < HOT_PRIMARY_PERCENT && active(&candidates[*index].key) < COUPON_ACTIVE_MAX)
        .min_by_key(|index| coupon(*index))
    {
        return Some(index);
    }
    let balanced = pool.iter().any(|index| candidates[*index].balanced);
    // 선제 API는 새 대화를 구독보다 먼저 받는 경우에만 고른다: 구독의 가장 큰 pace보다 그 키가 속한 풀의 pace가 크고(일정보다 덜 썼고),
    // 그 풀의 키로 이미 진행 중인 대화마다 최소 예산을 예약해 두고도 남을 때만(동시 입장 상한, 풀마다 따로). 예약은 보수적 휴리스틱이며 하드 상한이 아니다.
    // 여러 풀이 열려 있으면 pace가 가장 큰(만료 대비 가장 덜 쓴) 풀을 먼저 쓰고, 같은 풀 안에서는 이번 달 덜 쓴 키를 먼저 쓴다.
    // 리셋 전 사용 후보가 있으면 그 남은 양이 선제 API보다 먼저다(API 허용 기간은 아직 시간이 남는 반면 구독 잔량은 곧 사라진다).
    if balanced && !proactive.is_empty() && !pool.iter().any(|index| rush(*index).is_some()) {
        let best_subscription = pool.iter().filter(|index| !candidates[**index].api_credit).filter_map(|index| weekly_pace(&candidates[*index].buckets, model, now)).fold(None, |max: Option<f64>, value| Some(max.map_or(value, |current| current.max(value))));
        let in_flight = |pool_id: &str| {
            let keys: Vec<&str> = candidates
                .iter()
                .filter(|candidate| candidate.proactive.as_ref().is_some_and(|facts| facts.pool == pool_id))
                .map(|candidate| candidate.key.as_str())
                .collect();
            stickies
                .iter()
                .filter(|(id, sticky)| Some(id.as_str()) != session && keys.contains(&sticky.key.as_str()) && now - sticky.last_used < ACTIVE_MS)
                .count()
        };
        let best_api = proactive
            .iter()
            .copied()
            .filter(|index| {
                let facts = candidates[*index].proactive.as_ref().expect("filtered");
                facts.pace >= 1.0
                    && best_subscription.is_some_and(|pace| facts.pace > pace)
                    && facts.remaining_usd >= PROACTIVE_MIN_REMAINING_USD * (in_flight(&facts.pool) as f64 + 1.0)
            })
            .min_by(|a, b| {
                let pace = |index: usize| candidates[index].proactive.as_ref().map_or(0.0, |facts| facts.pace);
                pace(*b).total_cmp(&pace(*a)).then(candidates[*a].api_used.total_cmp(&candidates[*b].api_used)).then(candidates[*a].key.cmp(&candidates[*b].key))
            });
        if let Some(index) = best_api {
            return Some(index);
        }
    }
    // 병행 후보가 함께 있으면 새 대화를 진행 중인 대화가 적은 쪽에 먼저 준다(5시간 과열·소비 속도보다 먼저). 같으면 구독 → 크레딧 → API.
    let spread = pool.iter().any(|index| parallel.contains(index));
    pool.into_iter().min_by(|a, b| {
        let (left, right) = (&candidates[*a], &candidates[*b]);
        // 리셋 전 사용 후보가 먼저, 그중 리셋이 가장 이른 순서. 해당 없는 후보끼리는 기존 순서 그대로다.
        let urgent = |index: usize| rush(index).map_or((1, 0), |reset| (0, reset));
        let hot = |candidate: &Candidate| primary_used(&candidate.buckets, model) >= HOT_PRIMARY_PERCENT;
        // 여유가 큰 계정에 새 대화를 더 주되, 이미 받은 대화만큼 순서를 양보한다. 여유가 두 배면 대화도 두 배쯤 받는다.
        let share = |candidate: &Candidate| weekly_pace(&candidate.buckets, model, now).unwrap_or(0.0).min(PACE_SHARE_MAX) / (busy(candidate) + 1) as f64;
        let head = hot(left).cmp(&hot(right));
        // 소비 균형: 진행 중인 대화에 견줘 여유가 큰 계정부터. 그 밖의 모드는 대화 수를 먼저 본다.
        let ordering = if balanced {
            urgent(*a).cmp(&urgent(*b)).then(head).then(share(right).total_cmp(&share(left))).then(busy(left).cmp(&busy(right)))
        } else {
            head.then(busy(left).cmp(&busy(right)))
                .then(weekly_drain(&right.buckets, model, now).total_cmp(&weekly_drain(&left.buckets, model, now)))
        };
        let ordering = if spread { active(&left.key).cmp(&active(&right.key)).then(tier(*a).cmp(&tier(*b))).then(ordering) } else { ordering };
        ordering
            .then(primary_used(&left.buckets, model).total_cmp(&primary_used(&right.buckets, model)))
            .then(left.api_used.total_cmp(&right.api_used))
            .then(left.key.cmp(&right.key))
    })
}

/// 로그인이 없을 때의 401 안내. Claude API 전환 설정은 anthropic에만 있으므로 다른 공급자에는 말하지 않는다.
fn auth_required_message(provider: &str) -> String {
    let hint = if provider == "anthropic" { "구독 로그인 또는 Claude API 전환 설정을 확인해 주세요." } else { "로그인을 확인해 주세요." };
    format!("Ojak: {provider}에 사용할 수 있는 로그인이 없어요. {hint}")
}

/// 한도 응답을 받았을 때 막을 시각과, 그 시각이 Ojak의 추정인지. 관측 사용량에 소진된 한도가 있으면 그 리셋까지,
/// 없으면 기본 대기(`QUOTA_BLOCK_MS`/`RATE_BLOCK_MS`)를 쓴다. 응답이 알려 준 대기(`hinted`)가 더 늦으면 그 시각까지 막는다.
/// 기본 대기가 이겼을 때만 추정이다(공급자가 리셋 시각을 알려 주지 않았다는 뜻).
/// 요청 속도 제한(`quota == false`)은 관측된 한도 리셋과 무관하다. 크레딧 fallback 중에는 한도가 이미 소진돼 있으므로
/// 그 리셋 시각을 쓰면 짧은 속도 제한이 며칠짜리 차단이 된다.
fn block_until(buckets: &[QuotaBucket], model: &str, quota: bool, hinted: Option<i64>, now: i64) -> (i64, bool) {
    let observed = buckets
        .iter()
        .filter(|_| quota)
        .filter(|bucket| scheduler::applies(bucket, model) && exhausted(bucket, now))
        .filter_map(|bucket| bucket.resets_at)
        .max();
    match observed {
        Some(reset) => (reset.max(hinted.unwrap_or(0)), false),
        None => {
            let default = now + if quota { QUOTA_BLOCK_MS } else { RATE_BLOCK_MS };
            match hinted {
                Some(hint) if hint >= default => (hint, false),
                _ => (default, true),
            }
        }
    }
}

// ───────────────────────────── gateway 감독 ─────────────────────────────

/// Windows: gateway를 kill-on-close Job에 넣는다. 서비스가 어떤 식으로 끝나든(강제 종료 포함) 핸들이 닫히며
/// gateway와 그 자손도 함께 끝난다. 그렇지 않으면 서비스를 재시작할 때마다 고아 gateway가 포트를 쥐고 남는다.
#[cfg(windows)]
type GatewayJob = aam_protocol::ProcessJob;
/// Unix는 launchd가 서비스 종료 때 프로세스 그룹을 정리한다.
#[cfg(unix)]
type GatewayJob = ();

struct Gateway {
    provider: String,
    identity: String,
    email: String,
    org: String,
    /// None: omp broker owns this credential. Some: native CLI owns refresh.
    native_account: Option<String>,
    /// 등록된 API 키(`tool == "api"`)를 `api_key` 자격 증명으로 내주는 gateway. `native_account`가 그 계정 ID다.
    api_credit: bool,
    /// 공식 CLI 계정 gateway가 spawn될 때 쓴 내부 listener 포트. broker 계정은 0.
    native_port: u16,
    /// 이 기기에 로그인이 없고 기기 허브가 access token을 내주는 계정. spawn할 때의 허브 연결을 담는다.
    hub: Option<HubBinding>,
    port: u16,
    child: Option<GatewayProcess>,
    spawned_at: i64,
    unhealthy_until: i64,
    /// 이 gateway(계정 플랜)가 실제로 내주는 모델 ID(공급자 접두사 제외). sync가 gateway의 `/v1/models`로 채운다.
    /// 아직 모르면 `None`이고 그때는 거르지 않는다. 같은 공급자라도 플랜마다 모델이 달라(예: Codex free에는 gpt-6.2-astra 없음)
    /// 모르는 계정에 보내면 `Unknown model`이나 공급자 거절이 난다.
    models: Option<BTreeSet<String>>,
}
/// 떠 있는 gateway 프로세스. 버전 교대나 작업자 재시작 뒤에는 이전 서비스가 띄운 것을 이어 쓴다.
enum GatewayProcess {
    Owned(Child, GatewayJob),
    Adopted(aam_protocol::ProcessIdentity),
}

/// 다음 서비스가 이어 쓰는 데 필요한 gateway 기록. 토큰은 담지 않는다.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct GatewayRecord {
    provider: String,
    identity: String,
    native_account: Option<String>,
    api_credit: bool,
    native_port: u16,
    hub: Option<HubBinding>,
    port: u16,
    process: aam_protocol::ProcessIdentity,
    models: Option<BTreeSet<String>>,
}
impl GatewayRecord {
    /// 기록한 프로세스(PID와 시작 시각)가 지금도 그대로 살아 있을 때만 이어받는다.
    fn adopt(self) -> Option<Gateway> {
        if crate::process::inspect(&self.process) != crate::process::Liveness::Alive {
            return None;
        }
        let (email, org) = parse_identity(&self.identity);
        Some(Gateway {
            provider: self.provider,
            identity: self.identity,
            email,
            org,
            native_account: self.native_account,
            api_credit: self.api_credit,
            native_port: self.native_port,
            hub: self.hub,
            port: self.port,
            child: Some(GatewayProcess::Adopted(self.process)),
            spawned_at: 0,
            unhealthy_until: 0,
            models: self.models,
        })
    }
}

impl Gateway {
    /// 실행 중일 때만 기록한다.
    fn record(&mut self) -> Option<GatewayRecord> {
        if !self.running() {
            return None;
        }
        let process = match self.child.as_ref()? {
            GatewayProcess::Owned(child, _) => aam_protocol::process_identity(child.id()).ok()?,
            GatewayProcess::Adopted(process) => process.clone(),
        };
        Some(GatewayRecord {
            provider: self.provider.clone(),
            identity: self.identity.clone(),
            native_account: self.native_account.clone(),
            api_credit: self.api_credit,
            native_port: self.native_port,
            hub: self.hub.clone(),
            port: self.port,
            process,
            models: self.models.clone(),
        })
    }
    fn key(&self) -> String {
        format!("{}|{}", self.provider, self.identity)
    }
    fn running(&mut self) -> bool {
        let alive = match self.child.as_mut() {
            Some(GatewayProcess::Owned(child, _)) => matches!(child.try_wait(), Ok(None)),
            // 확인하지 못한 것은 살아 있는 것으로 둔다. 같은 포트에 하나를 더 띄우지 않는다.
            Some(GatewayProcess::Adopted(process)) => crate::process::inspect(process) != crate::process::Liveness::Dead,
            None => return false,
        };
        if !alive {
            self.child = None;
        }
        alive
    }
    fn stop(&mut self) {
        // job은 child를 끝낸 뒤 함께 버려진다(Windows: kill-on-close Job 핸들을 닫는다).
        match self.child.take() {
            Some(GatewayProcess::Owned(mut child, _job)) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            // 내 자식이 아니라 거둘 수 없다. 포트를 다시 쓸 수 있게 끝날 때까지 잠깐 기다린다.
            Some(GatewayProcess::Adopted(process)) => {
                #[cfg(unix)]
                if crate::process::inspect(&process) == crate::process::Liveness::Alive {
                    // SAFETY: 시작 시각까지 확인한 이 사용자의 gateway 프로세스다.
                    unsafe {
                        libc::kill(process.pid as libc::pid_t, libc::SIGKILL);
                    }
                    for _ in 0..100 {
                        if port_free(self.port) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                #[cfg(not(unix))]
                let _ = process;
            }
            None => {}
        }
    }
}

/// 허브가 내주는 계정 하나에 묶인 gateway의 연결 정보. 허브 주소·기기·계정이 바뀌면 gateway를 다시 띄운다.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct HubBinding {
    url: String,
    device_id: String,
    account: String,
}

/// 마지막 허브 조회 결과(`hub.status`). 조회한 연결(주소·기기)과 함께 두어 다시 등록하면 이어 붙이지 않는다.
#[derive(Clone)]
struct HubProbe {
    url: String,
    device_id: String,
    /// `ok` · `unreachable` · `access-denied` · `unauthorized`.
    state: &'static str,
    checked_at: i64,
    /// 실패가 이어진 첫 시각. 성공하면 `None`.
    failing_since: Option<i64>,
}

/// 이 기기에서 쓰지 않기로 한 허브 계정(`account_key` 목록)을 담는 서비스 metadata 키.
const HUB_DISABLED_KEY: &str = "hubDisabledAccounts";

/// 허브가 맡았던 계정의 `(공급자, identity)` 목록을 담는 서비스 metadata 키. 허브가 성공으로 답한 목록만 저장한다.
/// 이 목록에 있는 이 기기 로그인은 허브에 닿지 못하는 동안에도 쉰다(사용자가 로컬 전환을 허락할 때까지). 메모리의
/// `hub_known`은 서비스가 다시 시작하거나 허브 주소가 바뀌면 사라지므로, 그것만 보면 장애 중에 묻지 않고 로컬로 넘어간다.
/// 허브가 이 기기를 폐기했거나(`unauthorized`) 사용자가 허브를 떠나면(`hub-client.json` 없음) 지운다.
const HUB_COVERED_KEY: &str = "hubCoveredAccounts";
/// 한도·속도 제한 차단. 서비스가 다시 시작해도 막힌 계정을 다시 두드리지 않게 저장한다.
const BLOCKS_KEY: &str = "bridgeBlocks";
/// 떠 있는 gateway 프로세스. 다음 서비스가 이어 쓴다.
const GATEWAYS_KEY: &str = "bridgeGateways";
/// 창구(공식 CLI·API 키)를 연 계정 ID. 다음 서비스가 첫 동기화 전에 되살린다.
const SOURCES_KEY: &str = "bridgeSources";
/// 계정은 그대로이고 마지막 사용 시각만 바뀐 대화는 이 간격으로만 다시 쓴다.
const SESSION_SAVE_MS: i64 = 10_000;
/// 내부 인증 연결 자리가 날 때까지 기다리는 시간. 로그인 확인이 멈춘 상황까지 기다리지는 않는다.
const NATIVE_ADMIT_WAIT: Duration = Duration::from_secs(3);
/// 막 켜진 서비스가 계정 연결을 기다리는 최대 시간. 지나면 되는 계정만으로 답한다.
const STARTING_MAX: Duration = Duration::from_secs(30);

/// gateway가 로그인을 받는 곳. 같은 (공급자, identity)는 하나의 원천만 가진다.
#[derive(Clone, PartialEq, Eq)]
enum Origin {
    /// 이 기기의 omp broker.
    Broker,
    /// 이 기기의 공식 CLI 프로필 또는 등록된 API 키(계정 ID).
    Native(String),
    /// 기기 허브.
    Hub(HubBinding),
}
impl Origin {
    fn native(&self) -> Option<&String> {
        match self {
            Self::Native(id) => Some(id),
            _ => None,
        }
    }
    fn of(gateway: &Gateway) -> Self {
        match (&gateway.hub, &gateway.native_account) {
            (Some(hub), _) => Self::Hub(hub.clone()),
            (None, Some(id)) => Self::Native(id.clone()),
            (None, None) => Self::Broker,
        }
    }
}

#[derive(Default)]
struct State {
    gateways: Vec<Gateway>,
    sessions: HashMap<String, Sticky>,
    blocks: Vec<Block>,
    synced_at: i64,
    /// 성공한 broker 조회의 인증 공급자. None은 아직 인증 상태를 확인하지 못했다는 뜻이다.
    authenticated_providers: Option<BTreeSet<String>>,
    broker_known: Option<BrokerIdentities>,
    /// 허브에서 마지막으로 받은 계정 목록과 그때의 연결. 허브에 잠깐 닿지 못해도 떠 있는 gateway를 유지하는 데 쓴다.
    hub_known: Option<(HubClient, Vec<HubAccount>)>,
    /// 이 기기 로그인별(계정 ID) 가장 이른 초기화권 만료 시각. `codexAutoReset`이 켜진 동안만 채운다.
    coupons: HashMap<String, i64>,
    /// 허브가 마지막으로 알려 준 API 키 계정과 그때의 연결. 이 기기에는 gateway도 키도 없고, 요청마다 후보로만 올린다(`candidates`).
    /// 허브에 잠깐 닿지 못해도 유지하고, 허브가 이 기기를 거절하거나 허브를 떠나면 비운다.
    hub_api: Option<(HubClient, Vec<HubApiAccount>)>,
    /// 허브가 마지막으로 알려 준 추가 과금 정책. 있으면 허브 계정(허브 Codex 계정의 크레딧, 허브 API 키)은 이 기기 정책 대신 이 값을 따른다.
    /// `hub_api`와 함께 채우고 비운다. 예전 허브라 값이 없으면 `None`이고 이 기기 정책을 쓴다.
    hub_billing: Option<HubBilling>,
    /// 방금 보내지 못했거나 허브가 거절한 허브 API 키 후보를 잠깐 뺀다(gateway가 없어 `Gateway::unhealthy_until`을 쓸 수 없다).
    hub_api_unhealthy: BTreeMap<String, i64>,
    /// 다른 기기에서 진행 중인 계정별 대화 수와 받은 시각. 오래되면 쓰지 않는다(`LOAD_FRESH_MS`).
    elsewhere: (i64, Load),
    /// 마지막 허브 조회 결과. `hub-client.json`이 없어지면 지운다.
    hub_probe: Option<HubProbe>,
    /// 허브 우선·로컬 대체 결정(`bridge_failover.rs`).
    failover: failover::Failover,
    /// 허브 것에 가려 쉬고 있는 이 기기 로그인 수. 마지막 동기화가 정한다. 앱이 "로컬로 전환" 팝업을 띄울지 판단한다.
    shadowed: usize,
    /// 마지막으로 저장한 `HUB_COVERED_KEY` 값. 같으면 다시 쓰지 않는다. `None`이면 이 프로세스에서 아직 쓰지 않았다.
    hub_covered: Option<BTreeSet<(String, String)>>,
    native_errors: BTreeMap<String, String>,
    /// 서비스가 마지막으로 broker를 띄운 시각과 그 프로세스(Windows 작업 스케줄러 대체 경로).
    #[cfg(windows)]
    broker_spawned_at: i64,
    #[cfg(windows)]
    broker: Option<Child>,
    error: Option<String>,
    /// 마지막으로 읽은 계정 사용량·안전 여유량·공급자 수동 배정·지운 API 키의 이번 달 사용액(원장). 저장소를 읽지 못하면 빈 값 대신 이것을 쓴다.
    known: Option<(Vec<Account>, f64, BTreeMap<String, String>, PaidPolicy)>,
    /// omp 교체 뒤 gateway를 다시 띄우는 동안 새 모델 요청을 닫아 둔 마감. 0이면 닫아 둔 것이 없다.
    /// 이 시각이 지나면 gateway 상태와 상관없이 연다. 닫기·풀기는 이 값과 함께 상태 잠금 안에서만 한다.
    fenced_until: i64,
    /// 떠 있는 gateway가 쓰는 omp 실행 파일(`follow_omp_replacement`). `None`이면 아직 보지 않았다.
    omp_stamp: Option<OmpStamp>,
    /// 저장소에 있는 `sessions`·`blocks`의 사본. 바뀐 것만 쓰는 데 쓴다.
    saved_sessions: HashMap<String, Sticky>,
    saved_blocks: Vec<Block>,
    saved_gateways: Vec<GatewayRecord>,
    saved_sources: BTreeSet<String>,
}

/// 보내기 전에 저장소에 열어 둔 API 키 요청. 결과를 정하지 않고 사라지면(조기 반환·패닉) '금액 미확인'으로 확정한다.
struct ApiRequest<'a> {
    bridge: &'a Bridge,
    id: String,
    api: Option<aam_adapters::api_credit::ApiProvider>,
    settled: bool,
}
impl ApiRequest<'_> {
    fn settle(&mut self, charge: crate::store::ApiCharge) {
        self.settled = true;
        // 저장하지 못하면 행이 열린 채 남고, 다음 시작이 '금액 미확인'으로 확정한다.
        if let Ok(mut store) = self.bridge.service.lock() {
            let _ = crate::store::settle_api_request(&mut store.connection, &self.id, charge, now_ms());
        }
    }
    fn not_charged(mut self) {
        self.settle(crate::store::ApiCharge::NotCharged);
    }
    /// 성공 응답의 usage로 금액을 정한다. usage를 못 읽었거나 단가를 모르면 미확인이다. 다른 공급자의 단가는 쓰지 않는다.
    fn spent(mut self, model: &str, usage: Option<aam_adapters::api_credit::Usage>) {
        let cost = self.api.and_then(|api| usage.and_then(|usage| aam_adapters::api_credit::cost_usd(api, model, usage)));
        self.settle(crate::store::ApiCharge::Spent(cost));
    }
}
impl Drop for ApiRequest<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.settle(crate::store::ApiCharge::Spent(None));
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayStatus {
    pub provider: String,
    /// 화면 표시용 이메일 또는 `account:<id>`. 로그에는 넣지 않는다.
    pub email: String,
    /// `logs/bridge.log`의 계정 칸과 같은 값. identity sha256의 앞 12 hex.
    pub account_key: String,
    /// 이 계정의 로그인이 있는 곳: `broker`(이 기기의 omp) · `native`(이 기기의 공식 CLI) · `api`(등록한 API 키) · `hub`(기기 허브).
    pub source: &'static str,
    pub port: u16,
    pub running: bool,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    pub session: String,
    pub provider: String,
    pub email: String,
    pub model: String,
    pub cwd: Option<String>,
    pub last_used_at: i64,
    pub requests: u64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockStatus {
    pub provider: String,
    pub email: String,
    pub scope: Option<String>,
    pub until: i64,
    pub reason: String,
    pub quota: bool,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionLane {
    pub active: usize,
    pub limit: usize,
    /// 장기 연결(공개: 모델 스트림, native: long-poll)이 쥔 몫과 그 한도.
    pub long_active: usize,
    pub long_limit: usize,
    /// 서비스가 뜬 뒤 예산 초과로 거절한 연결 수.
    pub rejected: u64,
    pub listening: bool,
    pub port: u16,
}
impl ConnectionLane {
    fn idle(limit: usize, long_limit: usize, port: u16) -> Self {
        Self { active: 0, limit, long_active: 0, long_limit, rejected: 0, listening: false, port }
    }
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionsStatus {
    pub total_limit: usize,
    pub public: ConnectionLane,
    pub native: ConnectionLane,
    pub model_queue: ModelQueueStatus,
}
/// 모델 몫 대기열과 요청 본문 메모리 예산. 인증을 통과한 모델 요청만 기다리며, 기다리는 동안 본문은 읽지 않는다.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelQueueStatus {
    pub waiting: usize,
    pub waiting_limit: usize,
    /// 기다린 끝에 몫을 얻은 누적 수와 시간이 지나 거절된 누적 수.
    pub waited: u64,
    pub timeouts: u64,
    pub max_wait_ms: u64,
    /// 지금 본문을 읽는 중인 모델 요청들이 예약한 메모리와 그 한도(바이트).
    pub body_bytes: usize,
    pub body_limit: usize,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthRefreshStatus {
    pub active: usize,
    pub limit: usize,
    /// 전역 갱신 자리를 순서대로 기다리는 프로필 수.
    pub waiting: usize,
}
/// 프로필의 공식 CLI 인증 확인 진단. 별칭·코드·단계·시간·횟수만 담는다(토큰·이메일·경로·CLI 출력 없음).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAuthStatus {
    pub provider: String,
    /// `logs/bridge.log`의 계정 칸과 같은 값. identity sha256의 앞 12 hex.
    pub account_key: String,
    /// `unknown`(아직 확인 전) / `ok`(마지막 확인 성공) / `failing`(마지막 확인 실패).
    pub state: &'static str,
    /// 지금 도는 인증 확인이 있으면 그 단계와 경과 시간.
    pub activity: Option<NativeActivity>,
    pub last_failure: Option<NativeFailure>,
    pub last_success_at: Option<i64>,
    pub failures: u64,
    pub recoveries: u64,
    pub consecutive_failures: u64,
    /// 전역 갱신 자리가 나지 않아 거절된 누적 수.
    pub busy_rejections: u64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeActivity {
    pub stage: &'static str,
    pub elapsed_ms: u64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeFailure {
    pub code: String,
    /// 실패했을 때 마지막으로 시작한 단계. adapters의 `NATIVE_ACCESS_STAGES`와 서비스의 `state-check`/`state-recheck` 중 하나다.
    pub stage: &'static str,
    pub duration_ms: u64,
    pub at: i64,
    /// 일시적인 실패라 실행 중인 gateway를 내리지 않는 코드인지.
    pub transient: bool,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub enabled: bool,
    /// omp 연결은 꺼져 있고 허브 기기라서 토큰 창구만 연 상태. 이때 omp gateway는 뜨지 않는다.
    pub hub_only: bool,
    pub listening: bool,
    pub port: u16,
    pub error: Option<String>,
    pub gateways: Vec<GatewayStatus>,
    pub sessions: Vec<SessionStatus>,
    pub blocks: Vec<BlockStatus>,
    pub connections: ConnectionsStatus,
    pub auth_refresh: AuthRefreshStatus,
    /// 서비스 프로세스의 시스템 메모리(commit) 상태와 압박 보호 상태. 표본이 없거나 오래되면 `state`가 `unknown`이고 새 요청은 막히지 않는다.
    pub resources: ResourceStatus,
    /// 프로필별 공식 CLI 인증 진단(별칭순).
    pub native_auth: Vec<NativeAuthStatus>,
    /// 동기화가 마지막으로 정한 공급자별 차단 코드. 일시 실패로 gateway를 유지한 프로필은 여기 없다.
    pub native_errors: BTreeMap<String, String>,
}
impl Status {
    pub fn inactive() -> Self {
        let config = admission::Config::default();
        let limits = admission::Limits::derive(0, config.total);
        Self {
            enabled: false,
            hub_only: false,
            listening: false,
            port: PORT,
            error: None,
            gateways: vec![],
            sessions: vec![],
            blocks: vec![],
            connections: ConnectionsStatus {
                total_limit: limits.total,
                public: ConnectionLane::idle(limits.public, limits.models, PORT),
                native: ConnectionLane::idle(limits.native, limits.polls, 0),
                model_queue: ModelQueueStatus {
                    waiting: 0,
                    waiting_limit: limits.waiting,
                    waited: 0,
                    timeouts: 0,
                    max_wait_ms: config.model_wait.as_millis() as u64,
                    body_bytes: 0,
                    body_limit: config.body_budget,
                },
            },
            auth_refresh: AuthRefreshStatus { active: 0, limit: admission::REFRESH_PARALLELISM, waiting: 0 },
            resources: runtime_health::shared_guard().status(runtime_health::monotonic_ms()),
            native_auth: vec![],
            native_errors: BTreeMap::new(),
        }
    }
}

pub struct Bridge {
    service: Arc<Service>,
    paths: Paths,
    state: Mutex<State>,
    enabled: AtomicBool,
    hub_only: AtomicBool,
    /// 공개 모델 listener(`PORT`)가 열려 있는지.
    listening: AtomicBool,
    /// 내부 native broker listener(loopback, OS 할당 포트)가 열려 있는지와 그 포트.
    native_listening: AtomicBool,
    /// 감독 스레드가 listener를 한 번이라도 맞췄는지.
    ticked: AtomicBool,
    /// 막 켜져 계정 연결을 아직 만들지 못했다. 이 동안의 모델 요청은 "계정 없음"이 아니라 "잠시 대기"로 답한다.
    starting: AtomicBool,
    native_port: AtomicU16,
    admission: Arc<admission::Admission>,
    refresh_budget: Arc<native::RefreshBudget>,
    /// 한 요청(헤더+본문)을 받는 전체 마감과 응답 쓰기 timeout.
    request_timeout: Duration,
    /// 포화 로그 throttle: (listener, 종류) → (마지막 기록 시각, 그 뒤 건너뛴 수).
    overload_log: parking_lot::Mutex<HashMap<(&'static str, &'static str), (i64, u64)>>,
    native_sources: Mutex<HashMap<String, Arc<native::Source>>>,
    api_sources: Mutex<HashMap<String, Arc<api_key::ApiKeySource>>>,
    /// omp gateway에 거는 토큰 파일. 운영은 사용자 홈의 `.omp/auth-gateway.token`이고 테스트는 임시 경로를 쓴다.
    gateway_token_path: Option<PathBuf>,
}

impl Bridge {
    pub fn prepare(service: &Arc<Service>) -> Arc<Self> {
        Self::with_guard(service, REQUEST_TIMEOUT, admission::Config::from_env(), user_home().map(|home| home.join(".omp/auth-gateway.token")), runtime_health::shared_guard())
    }

    /// 상태를 이어받고 감독 스레드를 띄운다.
    pub fn start(self: &Arc<Self>) {
        self.reload_runtime();
        // 이어받은 gateway가 없으면 첫 동기화가 계정 연결을 만들 때까지 요청을 기다리게 한다.
        self.starting.store(self.state().gateways.is_empty(), Ordering::SeqCst);
        let worker = Arc::clone(self);
        let started = Instant::now();
        std::thread::spawn(move || loop {
            if let Some(_work) = worker.service.quiesce.begin() {
                worker.tick();
                if worker.starting.load(Ordering::SeqCst) && (started.elapsed() >= STARTING_MAX || worker.gateways_reachable()) {
                    worker.starting.store(false, Ordering::SeqCst);
                }
                worker.save_runtime(false);
            }
            std::thread::sleep(if worker.starting.load(Ordering::SeqCst) { Duration::from_millis(200) } else { Duration::from_secs(2) });
        });
        // 허브가 느려도 계정 동기화와 요청을 붙잡지 않게 따로 돈다.
        let worker = Arc::clone(self);
        std::thread::spawn(move || loop {
            // 물러나는 서비스는 알리지 않는다(새 서비스가 이어서 센다). 허브를 기다리는 동안 교대를 막지 않게 작업으로 잡아 두지는 않는다.
            if worker.enabled.load(Ordering::SeqCst) && worker.service.quiesce.begin().is_some() {
                worker.exchange_load();
            }
            std::thread::sleep(if worker.own_load(now_ms()).is_empty() { LOAD_EXCHANGE_IDLE } else { LOAD_EXCHANGE_BUSY });
        });
    }

    /// 이 기기에서 진행 중인 구독 계정별 대화 수. 허브에 올리는 값이라 계정은 별칭으로만 적는다.
    fn own_load(&self, now: i64) -> Load {
        let state = self.state();
        let subscriptions: BTreeMap<String, String> = state.gateways.iter().filter(|gateway| !gateway.api_credit).map(|gateway| (gateway.key(), account_key(&gateway.identity))).collect();
        let mut load = Load::new();
        for sticky in state.sessions.values().filter(|sticky| now - sticky.last_used < ACTIVE_MS) {
            if let Some(key) = subscriptions.get(&sticky.key) {
                *load.entry(key.clone()).or_default() += 1;
            }
        }
        load
    }

    /// 허브와 대화 수를 한 번 주고받는다. 허브에 붙지 않았거나 예전 허브이거나 닿지 못하면 이 기기 대화만 보고 고른다.
    fn exchange_load(&self) {
        let Some(client) = read_hub_client(&self.paths) else { return };
        if let Some(load) = hub_exchange_load(&client, &self.own_load(now_ms())) {
            self.state().elsewhere = (now_ms(), load);
        }
    }

    /// 띄운 gateway가 모두 연결을 받는지. 막 띄운 프로세스는 포트를 열기까지 몇 초 걸린다.
    fn gateways_reachable(&self) -> bool {
        let ports: Vec<u16> = self.state().gateways.iter_mut().filter_map(|gateway| gateway.running().then_some(gateway.port)).collect();
        ports.into_iter().all(|port| TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200)).is_ok())
    }

    /// 교대 준비: 권한을 받기 전에 허브 목록과 과금 정책만 읽어 둔다. 첫 요청이 허브 정책을 모른 채 판단하지 않게 한다. 로그인은 건드리지 않는다.
    #[cfg(unix)]
    pub(crate) fn warm_up(&self) {
        let _ = self.sync_hub(&mut Vec::new());
    }

    /// 연결을 받기 시작할 때까지 기다린다. 브릿지가 꺼져 있으면 바로 돌아온다.
    #[cfg(unix)]
    pub(crate) fn wait_listening(&self, limit: Duration) {
        let until = Instant::now() + limit;
        while Instant::now() < until && !self.ticked.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 진행 중인 로그인 갱신과 그 결과를 기다리는 짧은 내부 인증 요청이 없는지. 오래 기다리는 long-poll은 세지 않는다.
    #[cfg(unix)]
    pub(crate) fn refreshes_idle(&self) -> bool {
        let counts = self.admission.snapshot().counts;
        counts.native <= counts.polls && self.refresh_budget.active() == 0
    }

    /// 이미 받은 모델 응답과 내부 인증 요청을 모두 마쳤는지.
    #[cfg(unix)]
    pub(crate) fn connections_idle(&self) -> bool {
        let counts = self.admission.snapshot().counts;
        counts.public == 0 && counts.native == 0
    }

    /// 저장소에 있는 대화·차단·gateway로 되돌린다. 다른 서비스가 마지막으로 저장한 상태를 이어받을 때 쓴다.
    pub(crate) fn reload_runtime(&self) {
        let restored = restored_state(&self.service, now_ms());
        let mut state = self.state();
        state.sessions = restored.sessions;
        state.blocks = restored.blocks;
        state.saved_sessions = restored.saved_sessions;
        state.saved_blocks = restored.saved_blocks;
        // 내가 띄운 프로세스는 그대로 두고, 기록에만 있는 것을 더한다. 기록에 없는 내 것은 다른 서비스가 끝낸 것이라 running()이 거른다.
        for gateway in restored.gateways {
            state.gateways.retain_mut(|own| own.key() != gateway.key() || own.running());
            if !state.gateways.iter().any(|own| own.key() == gateway.key()) {
                state.gateways.push(gateway);
            }
        }
        state.saved_gateways = restored.saved_gateways;
        state.synced_at = 0;
        drop(state);
        self.restore_sources();
    }

    #[cfg(test)]
    fn with_config(service: &Arc<Service>, request_timeout: Duration, config: admission::Config, gateway_token_path: Option<PathBuf>) -> Arc<Self> {
        Self::with_guard(service, request_timeout, config, gateway_token_path, ResourceGuard::new())
    }

    /// listener도 감독 스레드도 띄우지 않은 Bridge. `serve`로 listener를 붙인다. `guard`는 새 모델 요청 admission이 읽는 시스템 메모리 상태다.
    fn with_guard(service: &Arc<Service>, request_timeout: Duration, config: admission::Config, gateway_token_path: Option<PathBuf>, guard: Arc<ResourceGuard>) -> Arc<Self> {
        let state = restored_state(service, now_ms());
        Arc::new(Self {
            service: Arc::clone(service),
            paths: service.paths.clone(),
            state: Mutex::new(state),
            enabled: AtomicBool::new(false),
            hub_only: AtomicBool::new(false),
            listening: AtomicBool::new(false),
            native_listening: AtomicBool::new(false),
            ticked: AtomicBool::new(false),
            starting: AtomicBool::new(false),
            native_port: AtomicU16::new(0),
            admission: admission::Admission::with_guard(config, guard),
            refresh_budget: Arc::new(native::RefreshBudget::new(admission::REFRESH_PARALLELISM)),
            request_timeout,
            overload_log: parking_lot::Mutex::new(HashMap::new()),
            native_sources: Mutex::new(HashMap::new()),
            api_sources: Mutex::new(HashMap::new()),
            gateway_token_path,
        })
    }

    /// 대화별 계정 고정과 차단을 저장한다. 바뀐 것이 없으면 디스크에 쓰지 않는다. 상태 잠금과 DB 잠금을 함께 잡지 않는다.
    /// `all`이면 마지막 사용 시각만 바뀐 대화도 쓴다(교대 직전).
    pub(crate) fn save_runtime(&self, all: bool) {
        let now = now_ms();
        let sources = self.source_ids();
        let (changed, removed, blocks, gateways, sources) = {
            let mut state = self.state();
            // 아직 한 번도 동기화하지 않았으면 이전 기록을 지우지 않는다.
            let sources = (state.synced_at > 0 && sources != state.saved_sources).then_some(sources);
            let gateways: Vec<GatewayRecord> = state.gateways.iter_mut().filter_map(Gateway::record).collect();
            let gateways = (gateways != state.saved_gateways).then_some(gateways);
            let changed: Vec<(String, Sticky)> = state
                .sessions
                .iter()
                .filter(|(id, sticky)| {
                    state.saved_sessions.get(*id).is_none_or(|saved| saved.key != sticky.key || saved.model != sticky.model || sticky.last_used - saved.last_used >= if all { 1 } else { SESSION_SAVE_MS })
                })
                .map(|(id, sticky)| (id.clone(), sticky.clone()))
                .collect();
            let removed: Vec<String> = state.saved_sessions.keys().filter(|id| !state.sessions.contains_key(*id)).cloned().collect();
            let blocks: Vec<Block> = state.blocks.iter().filter(|block| block.until > now).cloned().collect();
            let blocks = (blocks != state.saved_blocks).then_some(blocks);
            (changed, removed, blocks, gateways, sources)
        };
        if changed.is_empty() && removed.is_empty() && blocks.is_none() && gateways.is_none() && sources.is_none() {
            return;
        }
        let saved = self.service.lock().and_then(|mut store| {
            if let Some(blocks) = &blocks {
                set_metadata(&store.connection, BLOCKS_KEY, blocks)?;
            }
            if let Some(gateways) = &gateways {
                set_metadata(&store.connection, GATEWAYS_KEY, gateways)?;
            }
            if let Some(sources) = &sources {
                set_metadata(&store.connection, SOURCES_KEY, sources)?;
            }
            crate::store::save_bridge_sessions(&mut store.connection, &changed, &removed)
        });
        if saved.is_err() {
            return;
        }
        let mut state = self.state();
        for id in &removed {
            state.saved_sessions.remove(id);
        }
        state.saved_sessions.extend(changed);
        if let Some(blocks) = blocks {
            state.saved_blocks = blocks;
        }
        if let Some(gateways) = gateways {
            state.saved_gateways = gateways;
        }
        if let Some(sources) = sources {
            state.saved_sources = sources;
        }
    }

    fn gateway_token(&self) -> Option<String> {
        read_secret(self.gateway_token_path.clone()?)
    }

    /// native source가 실패·복구 한 줄을 bridge.log에 남기는 곳. 잠금을 쥔 채 부르지 않는다.
    fn native_log_sink(&self) -> native::LogSink {
        let home = self.paths.home.clone();
        Arc::new(move |line| append_log_line(&home, line))
    }

    fn native_port(&self) -> u16 {
        self.native_port.load(Ordering::SeqCst)
    }

    /// 이 기기에서 끈 허브 계정의 `account_key`. 저장소를 읽지 못하면 아무것도 끄지 않은 것으로 본다.
    fn hub_disabled(&self) -> BTreeSet<String> {
        self.service.lock().and_then(|store| metadata::<Vec<String>>(&store.connection, HUB_DISABLED_KEY)).ok().flatten().unwrap_or_default().into_iter().collect()
    }

    /// 허브가 맡는(맡았던) 계정의 `(공급자, identity)`. 저장소를 읽지 못하면 비어 있는 것으로 본다.
    fn hub_covered(&self) -> BTreeSet<(String, String)> {
        self.service.lock().and_then(|store| metadata::<Vec<(String, String)>>(&store.connection, HUB_COVERED_KEY)).ok().flatten().unwrap_or_default().into_iter().collect()
    }

    /// 바뀌었을 때만 쓴다. 평소의 60초 동기화는 같은 목록이라 디스크에 쓰지 않는다.
    fn store_hub_covered(&self, covered: &BTreeSet<(String, String)>) {
        if self.state().hub_covered.as_ref() == Some(covered) {
            return;
        }
        // 상태 잠금과 서비스 DB 잠금을 함께 잡지 않는다.
        let saved = self.service.lock().and_then(|store| set_metadata(&store.connection, HUB_COVERED_KEY, &covered.iter().collect::<Vec<_>>())).is_ok();
        // 저장에 실패하면 캐시를 채우지 않아 다음 동기화가 다시 쓴다.
        self.state().hub_covered = saved.then(|| covered.clone());
    }

    fn record_hub_probe(&self, client: &HubClient, outcome: &'static str) {
        let at = now_ms();
        let mut state = self.state();
        let failing_since = (outcome != "ok").then(|| {
            state.hub_probe.as_ref()
                .filter(|probe| probe.url == client.url && probe.device_id == client.device_id)
                .and_then(|probe| probe.failing_since)
                .unwrap_or(at)
        });
        state.hub_probe = Some(HubProbe { url: client.url.clone(), device_id: client.device_id.clone(), state: outcome, checked_at: at, failing_since });
    }

    /// `hub-client.json`이 있으면 허브에 계정 목록을 묻고, 이 기기에서 끄지 않은 허브 계정의 원천을 돌려준다.
    /// 조회 결과는 `hub_probe`에 남기고 허브 우선·로컬 대체 상태(`failover`)에 반영한다. 허브에 닿았는지도 돌려준다.
    /// 우선순위는 호출자(`sync`)가 정한다: 허브 계정이 이 기기 로그인보다 먼저다(로컬로 전환한 동안만 반대).
    fn sync_hub(&self, failures: &mut Vec<String>) -> (BTreeMap<(String, String), Origin>, bool) {
        let mut origins = BTreeMap::new();
        let Some(client) = read_hub_client(&self.paths) else {
            {
                let mut state = self.state();
                state.hub_known = None;
                state.hub_api = None;
                state.hub_billing = None;
                state.hub_probe = None;
            }
            // 허브를 떠났다: 이 기기 로그인을 더 쉬게 둘 이유가 없다.
            self.store_hub_covered(&BTreeSet::new());
            return (origins, false);
        };
        let known = self.state().hub_known.clone().filter(|(seen, _)| seen == &client).map(|(_, accounts)| accounts);
        let (accounts, outcome) = match hub_accounts(&client) {
            Ok((accounts, api_accounts, billing)) => {
                {
                    let mut state = self.state();
                    state.hub_known = Some((client.clone(), accounts.clone()));
                    state.hub_api = Some((client.clone(), api_accounts));
                    state.hub_billing = billing;
                }
                // 허브가 직접 알려 준 목록만 "허브가 맡는 계정"으로 기억한다. 허브에서 빠진 계정은 여기서 빠져 이 기기 로그인이 돌아온다.
                self.store_hub_covered(&accounts.iter().filter(|account| supported_hub_provider(&account.provider)).map(|account| (account.provider.clone(), account.identity.clone())).collect());
                (accounts, "ok")
            }
            Err(HubFailure::Unauthorized) => {
                {
                    let mut state = self.state();
                    state.hub_known = None;
                    state.hub_api = None;
                    state.hub_billing = None;
                }
                // 허브가 이 기기를 지웠다. 장애가 아니므로 이 기기 로그인으로 돌아간다.
                self.store_hub_covered(&BTreeSet::new());
                failures.push("HUB_DEVICE_UNAUTHORIZED: 기기 허브가 이 기기를 받아 주지 않았어요. 허브에서 폐기됐다면 `aam hub leave` 뒤 다시 등록해 주세요.".into());
                (Vec::new(), "unauthorized")
            }
            Err(HubFailure::AccessDenied) => {
                failures.push("HUB_ACCESS_DENIED: Cloudflare Access가 이 기기의 서비스 토큰을 받아 주지 않았어요. 토큰이 만료됐거나 지워졌는지 확인하고, 새 토큰을 만들었다면 `aam hub leave` 뒤 다시 등록해 주세요. 받아 둔 허브 계정 연결은 유지해요.".into());
                (known.unwrap_or_default(), "access-denied")
            }
            Err(HubFailure::Unreachable) => {
                failures.push("기기 허브에 닿지 못했어요. 인터넷 연결과 허브 기기의 터널 상태를 확인해 주세요. 받아 둔 허브 계정 연결은 유지해요.".into());
                (known.unwrap_or_default(), "unreachable")
            }
        };
        self.record_hub_probe(&client, outcome);
        let reached = outcome == "ok";
        if self.state().failover.observe(reached) {
            self.write_log_line(&format!("{} hub-failover returned-to-hub", now_ms()));
        }
        // 네트워크 조회가 끝난 뒤에 읽어, 조회 중에 끈 계정이 다시 살아나지 않게 한다.
        let disabled = self.hub_disabled();
        for account in accounts.into_iter().filter(|account| supported_hub_provider(&account.provider) && !disabled.contains(&account_key(&account.identity))) {
            origins.insert((account.provider, account.identity), Origin::Hub(HubBinding {
                url: client.url.clone(), device_id: client.device_id.clone(), account: account.id,
            }));
        }
        (origins, reached)
    }

    /// listener 하나를 받아 연결마다 예산(`admission`)을 확인하고 처리 스레드를 띄운다.
    fn serve(self: &Arc<Self>, listener: TcpListener, scope: admission::Scope) {
        match scope {
            admission::Scope::Public => self.listening.store(true, Ordering::SeqCst),
            admission::Scope::Native => {
                self.native_port.store(listener.local_addr().map_or(0, |address| address.port()), Ordering::SeqCst);
                self.native_listening.store(true, Ordering::SeqCst);
            }
        }
        let bridge = Arc::clone(self);
        std::thread::spawn(move || {
            loop {
                #[cfg(unix)]
                let stream = bridge.service.gate.accept_tcp(&listener);
                #[cfg(not(unix))]
                let stream = listener.accept().map(|(stream, _)| stream);
                match stream {
                    Ok(stream) => bridge.accept(stream, scope),
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        });
    }

    /// 인증 전 자원 소모를 막는다: 연결 종류별 예산, 요청 수신 전체 마감, 스레드 생성 실패 시 panic 없이 그 연결만 거절.
    /// 예산은 신규 admission에만 적용하며 이미 받은 연결을 끊지 않는다.
    fn accept(self: &Arc<Self>, mut stream: TcpStream, scope: admission::Scope) {
        // 내부 인증 요청은 대개 수 ms에 끝난다. 한꺼번에 몰려 자리가 찬 순간에는 거절하지 않고 잠깐 기다린다.
        // 그동안 다음 연결은 커널 대기열에 선다. 오래 걸리는 long-poll은 따로 한도가 있어 이 자리를 다 쓰지 못한다.
        let patience = Instant::now() + NATIVE_ADMIT_WAIT;
        while scope == admission::Scope::Native && self.admission.native_full() && Instant::now() < patience {
            std::thread::sleep(Duration::from_millis(5));
        }
        let permit = match self.admission.admit(scope) {
            Ok(permit) => permit,
            Err(overload) => {
                let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
                // accept 스레드는 하나뿐이라 오래 붙잡을 수 없다. 방금 도착한 요청 바이트를 한 번만 비운다(최대 20ms).
                // 읽지 않은 채 닫으면 RST로 503 응답이 사라질 수 있다. 쓰기 쪽만 닫고 바로 돌아온다.
                let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                let _ = stream.read(&mut [0u8; 4096]);
                self.log_overload(overload);
                write_response(&mut stream, 503, &json!({
                    "error": { "type": "admission_wait", "code": overload.code(),
                        "message": overload.message(), "submitted": false }
                }));
                let _ = stream.shutdown(Shutdown::Write);
                return;
            }
        };
        let _ = stream.set_write_timeout(Some(self.request_timeout));
        let worker = Arc::clone(self);
        // spawn이 실패하면 클로저와 함께 permit이 버려져 예산이 돌아온다.
        let _ = std::thread::Builder::new().name("bridge-conn".into()).spawn(move || worker.handle_connection(stream, permit, scope));
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Windows에서는 서비스가 omp broker를 띄운다(`omp-broker-service.json` 표시). 작업 스케줄러·`conhost --headless`는
    /// 서명 없는 프로그램에서 백신 행위 탐지를 부르므로 쓰지 않는다.
    /// 포트가 응답하거나 띄운 broker가 아직 살아 있으면(첫 기동은 수십 초 걸린다) 아무것도 하지 않는다.
    /// 띄운 broker가 끝났을 때만 30초 간격으로 다시 띄운다. 서비스가 끝나도 broker는 남겨 두어(실행 중인 omp가
    /// 쓰고 있음) 서비스 재시작이 omp 인증을 끊지 않게 한다.
    #[cfg(windows)]
    fn supervise_broker(&self) {
        // launcher가 검증해 기록한 omp 경로만 띄운다. 기록은 링크를 따라가지 않고, 내 소유·작은 파일만 읽는다.
        let Some(omp) = broker_marker_runtime(&self.paths.home.join("omp-broker-service.json")) else { return };
        if !port_free(ports().broker) {
            return;
        }
        let now = now_ms();
        let mut state = self.state();
        if let Some(child) = state.broker.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                return;
            }
            state.broker = None;
        }
        if now - state.broker_spawned_at < 30_000 {
            return;
        }
        state.broker_spawned_at = now;
        let log = open_bounded_log(&self.paths.home.join("logs").join("omp-broker.log"));
        let mut command = Command::new(omp);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("PI_") {
                command.env_remove(&key);
            }
        }
        command.args(["auth-broker", "serve"]).stdin(Stdio::null());
        // 기본 묶음이면 인자를 붙이지 않는다(이전 판과 같은 명령). 다른 묶음이면 그 포트에 묶는다.
        if !ports().is_default() {
            command.arg(format!("--bind=127.0.0.1:{}", ports().broker));
        }
        match log {
            Ok(log) => { command.stdout(log.try_clone().map(Stdio::from).unwrap_or_else(|_| Stdio::null())).stderr(log); }
            Err(_) => { command.stdout(Stdio::null()).stderr(Stdio::null()); }
        }
        // 창 없이, 서비스 Job 밖에서 독립 프로세스로 띄운다(DETACHED + NEW_GROUP + NO_WINDOW, 가능하면 BREAKAWAY).
        use std::os::windows::process::CommandExt;
        const FLAGS: u32 = 0x0000_0008 | 0x0000_0200 | 0x0800_0000;
        state.broker = command.creation_flags(FLAGS | 0x0100_0000).spawn()
            .or_else(|_| command.creation_flags(FLAGS).spawn())
            .ok();
    }

    /// omp 실행 파일이 바뀐 뒤 gateway를 새 파일로 다시 띄운다. 진행 중이거나 대기 중인 모델 요청이 하나라도 있으면
    /// 아무것도 멈추지 않고 거절한다(확인과 닫기는 `fence_models`의 한 잠금). 멈춘 gateway는 다음 `tick`이 띄우고,
    /// 모두 다시 listen하거나 마감이 지나면 `release_fence`가 요청을 다시 받는다. 그동안 온 요청은 보내지 않고 `BRIDGE_BUSY`로 기다리게 한다.
    ///
    /// 닫기와 마감 기록은 상태 잠금 하나 안에서 한다. `release_fence`도 같은 잠금에서만 풀므로, 닫은 직후 마감을 쓰기 전에
    /// 풀려서 새 요청이 시작된 뒤 gateway를 멈추는 일이 없다.
    pub(crate) fn restart_gateways(&self) -> Result<usize, ApiError> {
        let mut state = self.state();
        self.admission.fence_models().map_err(|_| ApiError::new(
            "BRIDGE_BUSY",
            "진행 중인 omp 모델 요청이 있어 연결을 다시 시작하지 않았어요. 요청이 끝난 뒤 다시 시도해 주세요.",
        ))?;
        state.fenced_until = now_ms() + GATEWAY_RESTART_FENCE_MS;
        let mut stopped = 0;
        for gateway in &mut state.gateways {
            if gateway.running() {
                gateway.stop();
                stopped += 1;
            }
            gateway.spawned_at = 0;
        }
        Ok(stopped)
    }

    fn release_fence(&self, now: i64) {
        let (ports, seen) = {
            let mut state = self.state();
            // `restart_gateways`가 기록한 마감이 없으면 풀 것도 없다.
            if state.fenced_until == 0 {
                return;
            }
            if now >= state.fenced_until {
                state.fenced_until = 0;
                self.admission.unfence_models();
                return;
            }
            (state.gateways.iter_mut().map(|gateway| gateway.running().then_some(gateway.port)).collect::<Vec<_>>(), state.fenced_until)
        };
        // 포트 확인은 잠금 밖에서 한다(포트마다 최대 200ms). 그사이 다시 닫혔으면(마감이 바뀜) 풀지 않는다.
        if !ports.iter().all(|port| port.is_some_and(|port| !port_free(port))) {
            return;
        }
        let mut state = self.state();
        if state.fenced_until == seen {
            state.fenced_until = 0;
            self.admission.unfence_models();
        }
    }

    /// 원본 omp는 `omp update`로 Ojak 밖에서 바뀐다. 떠 있는 gateway는 옛 파일로 계속 돌아 새 모델 목록을 받지 못한다
    /// (예: Codex는 클라이언트 버전에 따라 목록을 주므로 옛 omp는 gpt-6.3-astra를 모른다). 실행 파일이 바뀐 것을 보면
    /// `aam omp-bridge update-omp`와 같은 안전한 재시작(`restart_gateways`)을 한다. 진행 중인 모델 요청이 있으면 거절되므로 다음 tick에 다시 본다.
    /// `current`는 지금 omp 실행 파일의 정체(`omp_stamp`), `now`는 지금 시각이다(시험에서 바꿔 끼운다). 재시작했으면 참.
    fn follow_omp_replacement(&self, current: Option<OmpStamp>, now: SystemTime) -> bool {
        let Some(current) = current else { return false };
        let restart = {
            let mut state = self.state();
            let running = state.gateways.iter_mut().any(Gateway::running);
            let (restart, record) = omp_restart_due(state.omp_stamp.as_ref(), &current, running, now);
            if record {
                state.omp_stamp = Some(current.clone());
            }
            restart
        };
        // `restart_gateways`는 상태 잠금을 직접 잡으므로 잠금 밖에서 부른다. 거절되면(진행 중인 요청) 기록을 바꾸지 않아 다음 tick에 다시 시도한다.
        if restart && self.restart_gateways().is_ok() {
            self.state().omp_stamp = Some(current);
            return true;
        }
        false
    }

    /// listening 소켓. 관리자가 있으면 이전 서비스가 열어 둔 것을 물려받는다.
    fn listener(&self, scope: admission::Scope, port: u16) -> io::Result<TcpListener> {
        #[cfg(unix)]
        return aam_protocol::handoff::tcp_listener(self.service.link.get().map(Arc::as_ref), scope.name(), port);
        #[cfg(not(unix))]
        {
            let _ = scope;
            TcpListener::bind(("127.0.0.1", port))
        }
    }

    fn tick(self: &Arc<Self>) {
        self.supervise();
        self.ticked.store(true, Ordering::SeqCst);
        let now = now_ms();
        if !self.enabled.load(Ordering::SeqCst) || !self.native_listening.load(Ordering::SeqCst) {
            return;
        }
        let refreshed = self.service.lock().and_then(|store| accounts(&store.connection)).ok();
        let due = {
            let mut state = self.state();
            let State { blocks, gateways, .. } = &mut *state;
            retain_quota_blocks(blocks, gateways, refreshed.as_deref(), now);
            retain_sessions(&mut state.sessions, now);
            now - state.synced_at >= SYNC_MS || state.gateways.iter_mut().any(|gateway| !gateway.running())
        };
        if due {
            self.sync(now);
        }
    }

    /// 설정에 맞춰 listener를 연다. 로그인 확인처럼 오래 걸리는 일은 하지 않는다.
    fn supervise(self: &Arc<Self>) {
        self.release_fence(now_ms());
        // broker 감독은 브릿지가 꺼져 있어도 돈다. 첫 연결은 broker가 떠야 브릿지 설정까지 진행되기 때문이다.
        #[cfg(windows)]
        self.supervise_broker();
        // 허브 기기(`aam-hub setup`을 마친 기기)는 omp 연결을 켜지 않았어도 내부 인증 listener가 필요하다.
        // 그 경우 공개 포트와 gateway는 띄우지 않고, 공식 CLI 계정의 토큰 창구만 연다.
        let connected = read_settings(&self.paths).enabled;
        let hub_only = !connected && hub::is_hub_host(&self.paths);
        let enabled = connected || hub_only;
        self.enabled.store(enabled, Ordering::SeqCst);
        self.hub_only.store(hub_only, Ordering::SeqCst);
        if !enabled {
            let mut state = self.state();
            for gateway in &mut state.gateways {
                gateway.stop();
            }
            state.gateways.clear();
            state.sessions.clear();
            state.blocks.clear();
            return;
        }
        if let Err(error) = ensure_token(&self.paths) {
            self.state().error = Some(format!("Ojak 연결 토큰을 만들지 못했어요: {error}"));
            return;
        }
        // 허브 전용 기기는 gateway를 띄우지 않아 내부 listener 토큰을 만들 곳이 없다. `aam-hub`가 읽을 수 있게 여기서 만든다.
        if hub_only {
            if let Err(error) = ensure_secret(&self.paths.home.join("bridge-native.token")) {
                self.state().error = Some(format!("Ojak 내부 인증 토큰을 만들지 못했어요: {error}"));
                return;
            }
        }
        if !hub_only {
            self.follow_omp_replacement(omp_stamp(), SystemTime::now());
        }
        if !self.native_listening.load(Ordering::SeqCst) {
            // 내부 인증 broker는 loopback의 OS 할당 포트를 쓴다. gateway는 이 포트를 URL에 받는다.
            match self.listener(admission::Scope::Native, 0) {
                Ok(listener) => self.serve(listener, admission::Scope::Native),
                Err(error) => {
                    self.state().error = Some(format!("Ojak 내부 인증 연결을 열지 못했어요: {error}"));
                    return;
                }
            }
        }
        if !hub_only && !self.listening.load(Ordering::SeqCst) {
            let port = ports().bridge;
            match self.listener(admission::Scope::Public, port) {
                Ok(listener) => self.serve(listener, admission::Scope::Public),
                Err(error) => {
                    self.state().error = Some(format!("Ojak 연결 포트 {port}를 열지 못했어요: {error}"));
                }
            }
        }
    }

    /// 이 계정의 공식 CLI 창구. 없거나 연결이 바뀌었으면 새로 만든다(CLI는 부르지 않는다). 둘째 값은 연결이 바뀌었는지다.
    fn native_source(&self, account: Account, provider: &'static str, identity: String) -> (Arc<native::Source>, bool) {
        let mut sources = self.native_sources.lock().unwrap_or_else(|e| e.into_inner());
        let changed = sources.get(&account.id).is_some_and(|old| old.account.identity_key != account.identity_key
            || old.account.profile_path != account.profile_path || old.account.binary_path != account.binary_path);
        if changed {
            sources.remove(&account.id);
        }
        let source = Arc::clone(sources.entry(account.id.clone()).or_insert_with(|| {
            Arc::new(native::Source::new(account, provider, identity, Arc::downgrade(&self.service), Arc::clone(&self.refresh_budget)).with_log(self.native_log_sink()))
        }));
        (source, changed)
    }

    /// 이 API 키 계정의 창구. 키는 읽지 않는다.
    fn api_source(&self, id: &str, provider: aam_adapters::api_credit::ApiProvider, identity: &str) -> Arc<api_key::ApiKeySource> {
        let mut sources = self.api_sources.lock().unwrap_or_else(|e| e.into_inner());
        if sources.get(id).is_some_and(|old| old.identity != identity || old.provider != provider) {
            sources.remove(id);
        }
        Arc::clone(sources.entry(id.to_owned()).or_insert_with(|| {
            Arc::new(api_key::ApiKeySource::new(id.to_owned(), provider, identity.to_owned(), Arc::downgrade(&self.service)))
        }))
    }

    /// 지금 창구가 있는 계정 ID.
    fn source_ids(&self) -> BTreeSet<String> {
        let mut ids: BTreeSet<String> = self.native_sources.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect();
        ids.extend(self.api_sources.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned());
        ids
    }

    /// 이전 서비스가 맡던 계정의 창구를 연결을 받기 전에 되살린다. 비워 두면 첫 동기화까지 gateway는 "없는 계정"을, 허브의 다른 기기는
    /// 빈 계정 목록을 받아 멀쩡한 연결을 내린다. 로그인 확인은 첫 요청이나 동기화가 한다.
    fn restore_sources(&self) {
        let Ok((ids, registered)) = self.service.lock().and_then(|store| {
            Ok((metadata::<BTreeSet<String>>(&store.connection, SOURCES_KEY)?.unwrap_or_default(), accounts(&store.connection)?))
        }) else { return };
        for account in registered.into_iter().filter(|account| ids.contains(&account.id) && account.enabled && account.auth_status == "authenticated") {
            if account.tool == aam_adapters::api_credit::API_TOOL {
                if let (Some(provider), Some(identity)) = (aam_adapters::api_credit::ApiProvider::of(&account.provider), account.identity_key.as_deref()) {
                    self.api_source(&account.id, provider, identity);
                }
            } else if let Some((provider, identity)) = native::identity(&account) {
                self.native_source(account, provider, identity);
            }
        }
        let restored = self.source_ids();
        let hub_gateways = {
            let mut state = self.state();
            state.saved_sources = ids;
            state.gateways.iter().filter(|gateway| gateway.hub.is_some()).count()
        };
        // 연결 한도는 계정 수에서 나온다. 0으로 두면 교대 직후 한꺼번에 다시 붙는 gateway를 거절한다.
        self.admission.set_native_profiles(restored.len() + hub_gateways);
    }

    /// Combine broker accounts with native profiles without transferring refresh ownership.
    fn sync(&self, now: i64) {
        let native_port = self.native_port();
        let mut failures = Vec::new();
        let snapshot = match broker_identities() {
            Ok(value) => {
                self.state().broker_known = Some(value.clone());
                value
            }
            Err(message) => {
                // 허브 전용 기기에는 omp broker가 없는 것이 정상이다.
                if read_settings(&self.paths).enabled {
                    failures.push(message);
                }
                self.state().broker_known.clone().unwrap_or_default()
            }
        };
        let registered = match self.service.lock().and_then(|store| accounts(&store.connection)) {
            Ok(value) => value,
            Err(_) => {
                let mut state = self.state();
                state.error = Some("Ojak 계정 목록을 읽지 못했어요. 기존 연결은 유지해요.".into());
                state.synced_at = now;
                return;
            }
        };
        // 허브 우선: 허브가 내주는 계정은 이 기기 로그인(omp broker·공식 CLI)보다 먼저다. 그래서 허브를 먼저 묻는다.
        // 허브에 가려진 이 기기 로그인은 쉬게 둔다: gateway를 띄우지 않고, 공식 CLI 인증 조회(source)도 만들지 않는다.
        // 사용자가 장애 중에 로컬 전환을 허락했으면(`failover`) 이 기기 로그인이 이긴다.
        //
        // 쉬게 할 계정은 "지금 받은 허브 목록"이 아니라 "허브가 맡는다고 마지막으로 확인한 목록"(저장됨)으로 정한다.
        // 허브에 닿지 못해 목록이 비었을 때(서비스 재시작 직후의 장애 등) 이 기기 로그인이 묻지 않고 넘어가면 안 된다.
        let (hub_origins, hub_ok) = self.sync_hub(&mut failures);
        let local_first = self.state().failover.mode() == failover::Mode::Local;
        let covered = self.hub_covered();
        let hub_disabled = self.hub_disabled();
        let resting = |key: &(String, String)| {
            !local_first && !hub_disabled.contains(&account_key(&key.1)) && (hub_origins.contains_key(key) || covered.contains(key))
        };
        let mut shadowed = BTreeSet::new();
        let mut desired: BTreeMap<(String, String), Origin> = BTreeMap::new();
        for key in snapshot.oauth.iter().filter(|(provider, _)| ALIASES.iter().any(|(_, original)| original == provider)) {
            if resting(key) { shadowed.insert(key.clone()); } else { desired.insert(key.clone(), Origin::Broker); }
        }
        let mut native_ids = BTreeSet::new();
        let mut native_errors = BTreeMap::new();
        let mut api_ids = BTreeSet::new();
        for account in registered {
            if account.tool == aam_adapters::api_credit::API_TOOL {
                // API 키(Claude · OpenAI): 켜져 있고 인증된 키만 gateway를 둔다. 후보로 쓸지는 요청마다 `choose`가 정한다.
                // gateway 공급자는 omp 쪽 공급자 ID다(`anthropic`·`openai`). 모르는 공급자의 키 계정은 건드리지 않는다.
                let Some(api_provider) = aam_adapters::api_credit::ApiProvider::of(&account.provider) else { continue };
                let Some(identity) = account.identity_key.clone().filter(|_| account.enabled && account.auth_status == "authenticated") else { continue };
                let id = account.id.clone();
                let source = self.api_source(&id, api_provider, &identity);
                match source.ready() {
                    Ok(()) => {
                        api_ids.insert(id.clone());
                        desired.insert((api_provider.id().to_owned(), identity), Origin::Native(id));
                    }
                    Err(error) => {
                        // Keychain에 키가 없거나 등록된 키와 다르면 쓸 수 없는 계정이다. 잠금 같은 일시 실패는 표시만 하고 계정은 건드리지 않는다.
                        if matches!(error.code.as_str(), "AUTH_REQUIRED" | "PROFILE_IDENTITY_MISMATCH") {
                            api_key::mark_auth_required(&self.service, &id);
                        }
                        failures.push(format!("API 키({}): {}", api_provider.id(), api_key::failure(&error.code).1));
                    }
                }
                continue;
            }
            let native_provider = match account.tool.as_str() {
                "claude" => Some("anthropic"),
                "codex" => Some("openai-codex"),
                _ => None,
            };
            if let Some(provider) = native_provider {
                let code = if !account.enabled { Some("ACCOUNT_DISABLED") }
                    else if account.auth_status == "auth-required" { Some("AUTH_REQUIRED") }
                    else if account.auth_status != "authenticated" { Some("AUTH_STATUS_UNCONFIRMED") }
                    else { None };
                if let Some(code) = code {
                    native_errors.entry(provider.to_owned()).or_insert_with(|| code.to_owned());
                }
            }
            let Some((provider, identity)) = native::identity(&account) else {
                if let Some(provider) = native_provider.filter(|_| account.enabled && account.auth_status == "authenticated") {
                    native_errors.insert(provider.to_owned(), "PROFILE_UNVERIFIED".into());
                    failures.push(format!("{provider}: {}", native::failure("PROFILE_UNVERIFIED").1));
                }
                continue;
            };
            let key = (provider.to_owned(), identity.clone());
            if desired.contains_key(&key) { continue; }
            if resting(&key) {
                shadowed.insert(key);
                continue;
            }
            let id = account.id.clone();
            let (source, binding_changed) = self.native_source(account, provider, identity);
            native_ids.insert(id.clone());
            match source.ready() {
                Ok(()) => {
                    desired.insert(key, Origin::Native(id));
                }
                Err(error) => {
                    let (_, message) = native::failure(&error.code);
                    let has_gateway = self.state().gateways.iter().any(|gateway| {
                        gateway.provider == key.0 && gateway.identity == key.1
                            && gateway.native_account.as_deref() == Some(id.as_str()) && gateway.native_port == native_port
                    });
                    if keep_gateway_on_failure(&error.code, binding_changed, has_gateway) {
                        // 일시 오류만으로 살아 있는 gateway와 그 stream을 끊지 않는다. 요청은 계속 source가 최신 상태로 검증한다.
                        failures.push(format!("{provider}: {message} 기존 연결은 유지해요."));
                        desired.insert(key, Origin::Native(id));
                    } else {
                        failures.push(format!("{provider}: {message}"));
                        native_errors.insert(provider.to_owned(), error.code);
                    }
                }
            }
        }
        // 허브 계정을 채운다. 위에서 가린 키는 비어 있으므로 허브가 들어가고, 로컬 전환 중이면 이 기기 로그인이 이미 차지했다.
        for (key, origin) in hub_origins {
            desired.entry(key).or_insert(origin);
        }
        self.state().shadowed = shadowed.len();
        self.native_sources.lock().unwrap_or_else(|e| e.into_inner()).retain(|id, _| native_ids.contains(id));
        self.api_sources.lock().unwrap_or_else(|e| e.into_inner()).retain(|id, _| api_ids.contains(id));
        // 이후 신규 연결 admission의 내부 예약량에만 쓰인다. 이미 받은 연결은 끊지 않는다. 허브 계정 gateway도 내부 listener에 long-poll을 건다.
        let hub_gateways = desired.values().filter(|origin| matches!(origin, Origin::Hub(_))).count();
        self.admission.set_native_profiles(native_ids.len() + api_ids.len() + hub_gateways);
        // 허브 전용 기기(omp 연결 꺼짐): 토큰 창구(native source)만 유지하고 gateway는 띄우지 않는다.
        if !read_settings(&self.paths).enabled {
            let mut state = self.state();
            state.synced_at = now_ms();
            state.error = (!failures.is_empty()).then(|| failures.join(" "));
            state.native_errors = native_errors;
            for gateway in &mut state.gateways {
                gateway.stop();
            }
            state.gateways.clear();
            return;
        }
        let mut state = self.state();
        state.synced_at = now_ms();
        state.error = None;
        state.native_errors = native_errors;
        let mut providers = snapshot.providers.clone();
        // API 키 gateway는 구독 로그인이 아니므로 "이 공급자에 로그인이 있다"는 근거로 세지 않는다.
        providers.extend(desired.iter().filter(|(_, origin)| !origin.native().is_some_and(|id| api_ids.contains(id))).map(|((provider, _), _)| provider.clone()));
        state.authenticated_providers = (state.broker_known.is_some() || !native_ids.is_empty() || hub_ok).then(|| providers.clone());
        retain_gateways(&mut state.gateways, &desired, native_port);
        for ((provider, identity), origin) in &desired {
            if state.gateways.iter().any(|gateway| &gateway.provider == provider && &gateway.identity == identity) {
                continue;
            }
            let used: Vec<u16> = state.gateways.iter().map(|gateway| gateway.port).collect();
            let Some(port) = (ports().gateway_first..=ports().gateway_last).find(|port| !used.contains(port) && port_free(*port)) else {
                state.error = Some("계정 연결에 쓸 빈 포트가 없어요.".into());
                break;
            };
            let (email, org) = parse_identity(identity);
            state.gateways.push(Gateway {
                provider: provider.clone(),
                identity: identity.clone(),
                email,
                org,
                native_account: origin.native().cloned(),
                api_credit: origin.native().is_some_and(|id| api_ids.contains(id)),
                native_port: if matches!(origin, Origin::Broker) { 0 } else { native_port },
                hub: match origin { Origin::Hub(binding) => Some(binding.clone()), _ => None },
                port,
                child: None,
                spawned_at: 0,
                unhealthy_until: 0, models: None,
            });
        }
        for gateway in &mut state.gateways {
            if gateway.running() || now - gateway.spawned_at < RESPAWN_BACKOFF_MS {
                continue;
            }
            // 다른 프로세스가 이미 포트를 쓰면 계정이 다른 gateway일 수 있으므로 연결하지 않는다.
            if !port_free(gateway.port) {
                failures.push(format!("연결 포트 {}가 사용 중이에요.", gateway.port));
                continue;
            }
            gateway.spawned_at = now;
            match spawn_gateway(&self.paths, gateway, &providers) {
                Ok((child, job)) => gateway.child = Some(GatewayProcess::Owned(child, job)),
                Err(message) => failures.push(message),
            }
        }
        if !failures.is_empty() {
            state.error = Some(failures.join(" "));
        }
        // 방금 띄운 gateway도 이 동기화에서 실행 중이면 바로 올린다. 다음 60초를 기다리지 않는다.
        // Claude API 키만 연결한 경우에도 Ojak 진입점을 등록한다. 실제 과금 허용·기간·상한은 매 요청의 선택 단계에서 검사한다.
        let running: Vec<String> = state.gateways.iter_mut().filter_map(|gateway| (gateway.running() && (!gateway.api_credit || gateway.provider == "anthropic")).then(|| gateway.provider.clone())).collect();
        let logged_in: Vec<String> = snapshot.providers.iter().cloned().collect();
        let missing = missing_ojak_logins(&logged_in, &running);
        // 구독 gateway가 실제로 내주는 모델 목록. 잠금 밖에서 읽고(로컬 요청이라 짧다) 읽은 것만 반영한다. 실패하면 이전 값을 둔다.
        let catalog_targets: Vec<(String, String, u16)> = state.gateways.iter_mut()
            .filter_map(|gateway| (!gateway.api_credit && gateway.running()).then(|| (gateway.key(), gateway.provider.clone(), gateway.port)))
            .collect();
        drop(state);
        if let Some(token) = self.gateway_token() {
            let catalogs: Vec<(String, BTreeSet<String>)> = catalog_targets.into_iter()
                .filter_map(|(key, provider, port)| {
                    let body = http_get(port, "/v1/models", &token).ok()?;
                    let models = gateway_models(&body, &provider);
                    (!models.is_empty()).then_some((key, models))
                })
                .collect();
            let mut state = self.state();
            for (key, models) in catalogs {
                if let Some(gateway) = state.gateways.iter_mut().find(|gateway| gateway.key() == key) {
                    gateway.models = Some(models);
                }
            }
        }
        if let Err(message) = upload_ojak_logins(&self.paths, &missing) {
            let mut state = self.state();
            state.error = Some(match state.error.take() {
                Some(existing) => format!("{existing} {message}"),
                None => message,
            });
        }
        // 예전 버전이 sync마다 쌓은 같은 공급자의 Ojak 로그인 중복은 최신 하나만 남기고 끈다.
        // broker의 disable은 건당 수 초가 걸릴 수 있어(수천 건이면 수십 분) sync를 막지 않게 별도 스레드 하나에서만 처리한다.
        static CLEANING: AtomicBool = AtomicBool::new(false);
        if !snapshot.duplicate_ojak.is_empty() && !CLEANING.swap(true, Ordering::SeqCst) {
            let ids = snapshot.duplicate_ojak.clone();
            std::thread::spawn(move || {
                if let Some(token) = broker_token() {
                    let cause = json!({"cause": "duplicate Ojak login"}).to_string();
                    for id in ids {
                        let _ = broker_post(&format!("/v1/credential/{id}/disable"), &token, &cause);
                    }
                }
                CLEANING.store(false, Ordering::SeqCst);
            });
        }
    }

    pub fn status(&self) -> Status {
        let enabled = self.enabled.load(Ordering::SeqCst);
        // source 상태 잠금은 짧게 값만 복사한다. bridge 상태 잠금을 잡기 전에 모아 두 잠금을 겹치지 않는다.
        let mut native_auth: Vec<NativeAuthStatus> = {
            let sources: Vec<_> = self.native_sources.lock().unwrap_or_else(|e| e.into_inner()).values().cloned().collect();
            sources.iter().map(|source| source.auth_status()).collect()
        };
        native_auth.sort_by(|left, right| (&left.provider, &left.account_key).cmp(&(&right.provider, &right.account_key)));
        let mut state = self.state();
        let now = now_ms();
        let owner = |gateways: &[Gateway], key: &str| {
            gateways
                .iter()
                .find(|gateway| gateway.key() == key)
                .map(|gateway| (gateway.provider.clone(), gateway.email.clone()))
                .unwrap_or_default()
        };
        let gateways = state
            .gateways
            .iter_mut()
            .map(|gateway| GatewayStatus {
                provider: gateway.provider.clone(),
                email: gateway.email.clone(),
                account_key: account_key(&gateway.identity),
                source: match Origin::of(gateway) {
                    Origin::Hub(_) => "hub",
                    Origin::Native(_) if gateway.api_credit => "api",
                    Origin::Native(_) => "native",
                    Origin::Broker => "broker",
                },
                port: gateway.port,
                running: gateway.running(),
            })
            .collect();
        let mut sessions: Vec<SessionStatus> = state
            .sessions
            .iter()
            .filter(|(_, sticky)| now - sticky.last_used < STICKY_MS)
            .map(|(id, sticky)| {
                let (provider, email) = owner(&state.gateways, &sticky.key);
                SessionStatus {
                    // omp 세션 ID는 UUIDv7이라 앞부분이 시각이다. 구분되는 끝 8자리를 보여 준다.
                    session: tail(id).to_owned(),
                    provider,
                    email,
                    model: sticky.model.clone(),
                    cwd: sticky.cwd.clone(),
                    last_used_at: sticky.last_used,
                    requests: sticky.requests,
                }
            })
            .collect();
        sessions.sort_by_key(|session| std::cmp::Reverse(session.last_used_at));
        let blocks = state
            .blocks
            .iter()
            .filter(|block| block.until > now)
            .map(|block| {
                let (provider, email) = owner(&state.gateways, &block.key);
                BlockStatus { provider, email, scope: block.scope.clone(), until: block.until, reason: block.reason.clone(), quota: block.quota }
            })
            .collect();
        let snapshot = self.admission.snapshot();
        Status {
            enabled,
            hub_only: self.hub_only.load(Ordering::SeqCst),
            listening: self.listening.load(Ordering::SeqCst),
            port: ports().bridge,
            error: state.error.clone(),
            gateways,
            sessions,
            blocks,
            connections: ConnectionsStatus {
                total_limit: snapshot.limits.total,
                public: ConnectionLane {
                    active: snapshot.counts.public,
                    limit: snapshot.limits.public,
                    long_active: snapshot.counts.models,
                    long_limit: snapshot.limits.models,
                    rejected: snapshot.rejected_public,
                    listening: self.listening.load(Ordering::SeqCst),
                    port: ports().bridge,
                },
                native: ConnectionLane {
                    active: snapshot.counts.native,
                    limit: snapshot.limits.native,
                    long_active: snapshot.counts.polls,
                    long_limit: snapshot.limits.polls,
                    rejected: snapshot.rejected_native,
                    listening: self.native_listening.load(Ordering::SeqCst),
                    port: self.native_port(),
                },
                model_queue: ModelQueueStatus {
                    waiting: snapshot.counts.waiting,
                    waiting_limit: snapshot.limits.waiting,
                    waited: snapshot.waited,
                    timeouts: snapshot.wait_timeouts,
                    max_wait_ms: snapshot.model_wait.as_millis() as u64,
                    body_bytes: snapshot.body_bytes,
                    body_limit: snapshot.body_limit,
                },
            },
            auth_refresh: AuthRefreshStatus { active: self.refresh_budget.active(), limit: self.refresh_budget.limit(), waiting: self.refresh_budget.waiting() },
            resources: self.admission.resource_status(),
            native_auth,
            native_errors: state.native_errors.clone(),
        }
    }

    // ───────────────────────────── HTTP 처리 ─────────────────────────────

    /// 연결 하나를 끝까지 처리한다. `permit`은 이 함수가 어떻게 끝나든(오류·조기 반환·unwind) 예산으로 돌아간다.
    fn handle_connection(&self, mut client: TcpStream, mut permit: admission::Permit, scope: admission::Scope) {
        let started = Instant::now();
        let deadline = started + self.request_timeout;
        // 헤더만 먼저 읽고 토큰을 확인한 뒤에 본문(최대 64 MiB)을 읽는다. 인증 없는 연결이 메모리를 잡지 못하게.
        let (request, rest) = match read_head(&mut client, deadline) {
            Ok(head) => head,
            Err(message) => return respond(&mut client, 400, &json!({ "error": message })),
        };
        match scope {
            admission::Scope::Public => self.handle_public(&mut client, &mut permit, request, rest, deadline),
            admission::Scope::Native => self.handle_native(&mut client, &mut permit, request, rest, deadline, started + NATIVE_REQUEST_DEADLINE),
        }
    }

    /// 포화 응답. 503에 구조화 코드를 달고 비밀 없는 한 줄을 남긴다. 복구 시각을 모르므로 Retry-After는 붙이지 않는다.
    fn refuse(&self, client: &mut TcpStream, overload: admission::Overload) {
        self.log_overload(overload);
        respond(client, 503, &json!({
            "error": { "type": "admission_wait", "code": overload.code(),
                "message": overload.message(), "submitted": false }
        }));
    }

    /// 포화 한 줄: `<ms> bridge/overload session=- outcome=overload scope=<public|native> class=<connection|model|queue|queue_timeout|payload|poll|resource> active=<n> limit=<n> suppressed=<n>`.
    /// 사용량(`->`) 줄이 아니고 `outcome=blocked`도 아니라 집계와 한도 차단 표시에 들어가지 않는다. 같은 종류는 5초에 한 줄만 남긴다.
    fn log_overload(&self, overload: admission::Overload) {
        let now = now_ms();
        let suppressed = {
            let mut seen = self.overload_log.lock();
            let entry = seen.entry((overload.scope.name(), overload.class)).or_insert((i64::MIN / 2, 0));
            if now - entry.0 < OVERLOAD_LOG_INTERVAL_MS {
                entry.1 += 1;
                return;
            }
            let suppressed = entry.1;
            *entry = (now, 0);
            suppressed
        };
        self.write_log_line(&format_overload_line(now, overload, suppressed));
    }

    fn handle_public(&self, client: &mut TcpStream, permit: &mut admission::Permit, request: Request, rest: Vec<u8>, deadline: Instant) {
        if request.method == "GET" && request.path == "/healthz" {
            return respond(client, 200, &json!({ "ok": true, "enabled": self.enabled.load(Ordering::SeqCst) }));
        }
        // 공식 CLI broker는 내부 listener에만 있다. 공개 listener의 옛 /native 진입은 인증 전에 같은 응답으로 거절한다.
        if request.path == "/native" || request.path.starts_with("/native/") {
            return respond(client, 404, &json!({ "error": "Ojak은 pi-native 요청만 처리해요." }));
        }
        if !self.enabled.load(Ordering::SeqCst) {
            return respond(client, 503, &json!({ "error": "Ojak 계정 연결이 꺼져 있어요." }));
        }
        let expected = read_secret(self.paths.bridge_token());
        let presented = request.header("authorization").and_then(|value| value.strip_prefix("Bearer ")).map(str::trim);
        if expected.is_none() || !constant_eq(presented.unwrap_or(""), expected.as_deref().unwrap_or("")) {
            return respond(client, 401, &json!({ "error": "Ojak 연결 인증에 실패했어요." }));
        }
        // 모델 스트림만 장기 연결 몫을 쓴다. 짧은 제어 요청(models·providers)은 몫이 차도 남은 공개 연결 안에서 처리된다.
        if request.method == "POST" && request.path == "/v1/pi/stream" {
            return self.handle_model_request(client, permit, request, rest);
        }
        if request.method == "GET" && request.path == "/v1/admission" {
            let resources = self.admission.resource_status();
            let snapshot = self.admission.snapshot();
            let reason = if resources.state == "pressure" {
                "resource_pressure"
            } else if resources.platform_supported && resources.state != "normal" {
                "resource_unknown"
            } else if self.starting.load(Ordering::SeqCst) {
                "starting"
            } else if snapshot.counts.models >= snapshot.limits.models || snapshot.counts.waiting > 0 {
                "model_capacity"
            } else {
                "ready"
            };
            return respond(client, 200, &json!({
                "version": 1, "ready": reason == "ready", "reason": reason,
                "poll_after_ms": 2000, "resources": resources, "billing": BILLING_MODES
            }));
        }
        let request = match read_body(client, request, rest, deadline) {
            Ok(request) => request,
            Err(message) => return respond(client, 400, &json!({ "error": message })),
        };
        match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/v1/models") => self.models(client),
            ("GET", "/v1/providers") => self.providers(client),
            _ => respond(client, 404, &json!({ "error": "Ojak은 pi-native 요청만 처리해요." })),
        }
    }

    /// 인증을 통과한 모델 요청. 순서가 계약이다.
    /// 1) 선언된 본문 길이만 검사한다(본문은 읽지 않는다). 2) 모델 몫을 얻는다 — 없으면 유한한 FIFO 대기열에서 기다리고,
    /// 기다리는 동안 소켓이 끊기면 접는다. 3) 합계 본문 메모리 예산을 예약한 뒤에야 본문을 읽는다.
    /// 대기 중에는 본문 바이트·JSON을 하나도 잡지 않는다. 모든 거절은 구조화된 503이며 upstream 호출은 일어나지 않았다.
    /// 2)와 3)의 앞뒤(대기열 승격 직전 포함)에서 시스템 메모리 압박을 확인해 `BRIDGE_RESOURCE_PRESSURE`로 거절한다. 이미 쥔 몫·예약은 건드리지 않는다.
    fn handle_model_request(&self, client: &mut TcpStream, permit: &mut admission::Permit, request: Request, rest: Vec<u8>) {
        let length = match declared_length(&request) {
            Ok(length) => length,
            Err(message) => return respond(client, 400, &json!({ "error": message })),
        };
        if request.header("x-ojak-admission") != Some("1") {
            return respond(client, 409, &json!({
                "error": "설치된 Ojak omp 확장이 오래됐어요. Ojak 앱을 열거나 `aam omp-bridge connect`로 확장을 갱신한 뒤 omp를 다시 시작해 주세요. 요청은 보내지 않았어요.",
                "code": "BRIDGE_CLIENT_UPGRADE_REQUIRED"
            }));
        }
        if let Err(denied) = permit.promote_wait(&|| native::client_gone(client)) {
            match denied {
                // 기다리는 동안 상대가 떠났다. 응답할 곳이 없다.
                admission::Denied::Cancelled => return,
                admission::Denied::Overload(overload) => return self.refuse(client, overload),
            }
        }
        // 가중 본문 예산도 모자라면 같은 대기 시간 안에서 기다린다. 기다리는 동안 본문은 읽지 않는다.
        let mut reservation = match self.admission.reserve_body(length, &|| native::client_gone(client)) {
            Ok(reservation) => reservation,
            Err(admission::Denied::Cancelled) => return,
            Err(admission::Denied::Overload(overload)) => return self.refuse(client, overload),
        };
        // 기다린 시간은 본문 수신 마감에 넣지 않는다. 몫을 얻은 시점부터 새로 잰다.
        let request = match read_body(client, request, rest, Instant::now() + self.request_timeout) {
            Ok(request) => request,
            Err(message) => return respond(client, 400, &json!({ "error": message })),
        };
        // 모델 스트림에는 요청 전체 마감을 걸지 않는다. 응답은 upstream 읽기 idle timeout 기준으로만 끊긴다.
        self.stream(client, request, &mut reservation)
    }

    fn handle_native(&self, client: &mut TcpStream, permit: &mut admission::Permit, request: Request, rest: Vec<u8>, read_deadline: Instant, request_deadline: Instant) {
        if request.path.starts_with("/relay/") {
            return self.handle_relay(client, permit, request, rest);
        }
        if request.path.starts_with("/hub/") {
            return self.handle_hub(client, permit, request, rest, read_deadline, request_deadline);
        }
        let Some((id, suffix)) = request.path.strip_prefix("/native/").and_then(|path| path.split_once('/')) else {
            return respond(client, 404, &json!({"error":"Unknown native profile."}));
        };
        if request.method == "GET" && suffix == "v1/healthz" {
            return respond(client, 200, &json!({"ok":true}));
        }
        if !self.enabled.load(Ordering::SeqCst) {
            return respond(client, 503, &json!({ "error": "Ojak 계정 연결이 꺼져 있어요." }));
        }
        let token = read_secret(self.paths.home.join("bridge-native.token"));
        let presented = request.header("authorization").and_then(|s| s.strip_prefix("Bearer ")).unwrap_or("");
        if token.as_deref().is_none_or(|secret| !constant_eq(presented, secret)) {
            return respond(client, 401, &json!({"error":"Native broker authentication failed."}));
        }
        let source = self.native_sources.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
        let Some(source) = source else {
            // API 크레딧 키 계정은 같은 내부 listener의 `/native/<accountId>`로 키를 내준다.
            let api = self.api_sources.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned();
            let Some(api) = api else { return respond(client, 404, &json!({"error":"Native profile is unavailable."})); };
            if let Err(error) = api.validate() {
                let (status, message) = api_key::failure(&error.code);
                return respond(client, status, &json!({"code":error.code,"error":message}));
            }
            let long_poll = request.method == "GET" && suffix == "v1/snapshot" && wait_ms(&request.query) > 0;
            if long_poll {
                if let Err(overload) = permit.promote() {
                    return self.refuse(client, overload);
                }
            }
            let route = if request.query.is_empty() { format!("/{suffix}") } else { format!("/{suffix}?{}", request.query) };
            let request = match read_body(client, request, rest, read_deadline.min(request_deadline)) {
                Ok(request) => request,
                Err(_) => return respond(client, 400, &json!({"error":"Invalid native broker request."})),
            };
            return api.handle(client, &request, &route, request_deadline);
        };
        // 해당 계정 한 행만 읽는다. 모든 계정·한도 JSON을 매 인증 요청마다 다시 해석하지 않는다.
        if let Err(error) = source.validate() {
            let (status, message) = native::failure(&error.code);
            return respond(client, status, &json!({"code":error.code,"error":message}));
        }
        // `wait=`가 있는 snapshot만 오래 붙잡는 long-poll이다. 나머지(refresh·disable·block·healthz)는 짧은 제어 요청이다.
        let long_poll = request.method == "GET" && suffix == "v1/snapshot" && wait_ms(&request.query) > 0;
        if long_poll {
            if let Err(overload) = permit.promote() {
                return self.refuse(client, overload);
            }
        }
        // 쿼리를 함께 넘긴다. 빠지면 long-poll의 `wait=`가 0이 되어 omp gateway가 쉬지 않고 다시 요청한다.
        let route = if request.query.is_empty() { format!("/{suffix}") } else { format!("/{suffix}?{}", request.query) };
        let request = match read_body(client, request, rest, read_deadline.min(request_deadline)) {
            Ok(request) => request,
            Err(_) => return respond(client, 400, &json!({"error":"Invalid native broker request."})),
        };
        // 헤더 수신부터 같은 마감을 쓴다. 본문을 늦게 보낸 요청에 처리 시간을 새로 부여하지 않는다.
        source.handle(client, &request, &route, request_deadline)
    }

    /// 허브 계정 gateway의 broker 요청(`/hub/<허브 계정 ID>/v1/…`). 내부 listener 토큰을 확인하고 허브로 넘긴다(`bridge_hub.rs`).
    /// `wait=`가 있는 snapshot은 허브까지 붙잡지 않는다. 여기서 재운 뒤 짧은 요청 한 번으로 바꿔, 허브와 Cloudflare에
    /// 기기 수 × 계정 수만큼의 긴 연결이 쌓이지 않게 한다. 그래서 허브 쪽 변경은 기기에 최대 `HUB_POLL_MAX` 늦게 보인다.
    fn handle_hub(&self, client: &mut TcpStream, permit: &mut admission::Permit, request: Request, rest: Vec<u8>, read_deadline: Instant, request_deadline: Instant) {
        let Some((id, suffix)) = request.path.strip_prefix("/hub/").and_then(|path| path.split_once('/')).map(|(id, suffix)| (id.to_owned(), suffix.to_owned())) else {
            return respond(client, 404, &json!({"error":"Unknown hub profile."}));
        };
        if request.method == "GET" && suffix == "v1/healthz" {
            return respond(client, 200, &json!({"ok":true}));
        }
        if !self.enabled.load(Ordering::SeqCst) {
            return respond(client, 503, &json!({ "error": "Ojak 계정 연결이 꺼져 있어요." }));
        }
        let token = read_secret(self.paths.home.join("bridge-native.token"));
        let presented = request.header("authorization").and_then(|s| s.strip_prefix("Bearer ")).unwrap_or("");
        if token.as_deref().is_none_or(|secret| !constant_eq(presented, secret)) {
            return respond(client, 401, &json!({"error":"Native broker authentication failed."}));
        }
        // 이 계정으로 떠 있는 허브 gateway가 있고, 그때의 허브 연결이 그대로일 때만 넘긴다.
        let binding = self.state().gateways.iter().filter_map(|gateway| gateway.hub.as_ref()).find(|binding| binding.account == id).cloned();
        let hub = binding.and_then(|binding| read_hub_client(&self.paths).filter(|hub| hub.url == binding.url && hub.device_id == binding.device_id));
        let Some(hub) = hub else { return respond(client, 404, &json!({"error":"Hub profile is unavailable."})); };
        let wait = if request.method == "GET" && suffix == "v1/snapshot" { wait_ms(&request.query) } else { 0 };
        if wait > 0 {
            if let Err(overload) = permit.promote() {
                return self.refuse(client, overload);
            }
        }
        // long-poll은 `wait=`만 쓰므로 쿼리를 빼고 넘긴다. 허브는 바로 지금 상태를 돌려준다.
        let route = if wait > 0 || request.query.is_empty() { suffix } else { format!("{suffix}?{}", request.query) };
        let request = match read_body(client, request, rest, read_deadline.min(request_deadline)) {
            Ok(request) => request,
            Err(_) => return respond(client, 400, &json!({"error":"Invalid hub broker request."})),
        };
        let mut deadline = request_deadline;
        if wait > 0 {
            let budget = Duration::from_millis(wait).min(HUB_POLL_MAX);
            let started = Instant::now();
            // 처음 묻는 요청(`If-None-Match` 없음)은 내부 broker처럼 바로 답한다.
            if request.header("if-none-match").is_some() {
                let until = started + budget.saturating_sub(HUB_POLL_FETCH);
                while Instant::now() < until {
                    if native::client_gone(client) || !self.enabled.load(Ordering::SeqCst) || self.service.quiesce.retired() {
                        return;
                    }
                    std::thread::sleep(until.saturating_duration_since(Instant::now()).min(HUB_POLL_SLICE));
                }
            }
            deadline = deadline.min(started + budget.max(HUB_POLL_FETCH));
        }
        hub::relay(client, &hub, &id, request, &route, deadline)
    }

    /// 허브가 다른 기기에 내주는 API 키 gateway(`/relay/<API 키 계정 ID>/<gateway 경로>`). `aam-hub`가 `/hub/v1/api/…`를 받아 넘긴다.
    /// 기기가 이미 `for_gateway`/`rewrite_provider`를 거친 gateway 본문을 그대로 보내므로 본문은 건드리지 않고 이 허브의 키 gateway로 넘긴다.
    /// 응답 위의 키 거절·잔액 소진 판정과 금액 기록은 이 허브(정본)가 한다. 키 값은 어떤 응답에도 싣지 않는다.
    ///
    /// 재시도 계약(기기가 믿는다): `"submitted": false`가 든 응답은 gateway에 한 바이트도 보내기 전의 거절이다. gateway에 보낸 뒤의 이상은 모두
    /// 실행 여부를 알 수 없는 502(`BRIDGE_EXECUTION_UNKNOWN`)이며 어디서도 다시 보내지 않는다.
    fn handle_relay(&self, client: &mut TcpStream, permit: &mut admission::Permit, request: Request, rest: Vec<u8>) {
        let refuse = |client: &mut TcpStream, status: u16, code: &str, message: &str| respond(client, status, &json!({
            "code": code,
            "error": {"type": "hub_api_unavailable", "code": code, "message": message, "submitted": false}
        }));
        let Some((id, suffix)) = request.path.strip_prefix("/relay/").and_then(|path| path.split_once('/')).map(|(id, suffix)| (id.to_owned(), suffix.to_owned())) else {
            return refuse(client, 404, "HUB_API_NOT_FOUND", "Unknown relay profile.");
        };
        if !self.enabled.load(Ordering::SeqCst) {
            return refuse(client, 503, "HUB_API_UNAVAILABLE", "Ojak 계정 연결이 꺼져 있어요.");
        }
        let token = read_secret(self.paths.home.join("bridge-native.token"));
        let presented = request.header("authorization").and_then(|s| s.strip_prefix("Bearer ")).unwrap_or("");
        if token.as_deref().is_none_or(|secret| !constant_eq(presented, secret)) {
            return respond(client, 401, &json!({"error":"Native broker authentication failed."}));
        }
        if request.method != "POST" || !hub::safe_route(&suffix) || suffix.contains('?') {
            return refuse(client, 400, "HUB_API_BAD_REQUEST", "Invalid relay request.");
        }
        let length = match declared_length(&request) {
            Ok(length) => length,
            Err(message) => return refuse(client, 400, "HUB_API_BAD_REQUEST", &message),
        };
        // 목록에 올리는 조건을 지금 다시 만족하는 키만. 아니면 gateway에 닿기 전에 거절한다(409).
        let now = now_ms();
        let Some(api) = self.relayable_api(now).into_iter().find(|api| api.id == id) else {
            return refuse(client, 409, "HUB_API_UNAVAILABLE", "이 API 키는 지금 허브에서 쓸 수 없어요.");
        };
        let req_provider = if api.provider == aam_adapters::api_credit::ApiProvider::OpenAi { "openai-codex" } else { api.provider.id() };
        if blocked(&self.state().blocks, &api.key, None, "", now) {
            return refuse(client, 409, "HUB_API_UNAVAILABLE", "이 API 키는 지금 막혀 있어요.");
        }
        // 모델 요청과 같은 입장 순서: 연결 허가를 공개 몫으로 옮겨 모델 몫을 얻고, 본문 예산을 예약한 뒤에 본문을 읽는다.
        if let Err(overload) = permit.into_public() {
            return self.refuse(client, overload);
        }
        if let Err(denied) = permit.promote_wait(&|| native::client_gone(client)) {
            match denied {
                admission::Denied::Cancelled => return,
                admission::Denied::Overload(overload) => return self.refuse(client, overload),
            }
        }
        let mut reservation = match self.admission.reserve_body(length, &|| native::client_gone(client)) {
            Ok(reservation) => reservation,
            Err(admission::Denied::Cancelled) => return,
            Err(admission::Denied::Overload(overload)) => return self.refuse(client, overload),
        };
        let mut request = match read_body(client, request, rest, Instant::now() + self.request_timeout) {
            Ok(request) => request,
            Err(message) => return refuse(client, 400, "HUB_API_BAD_REQUEST", &message),
        };
        let body = std::mem::take(&mut request.body);
        let head_info = RelayHead::read(&body, api.provider.id());
        let model = head_info.model.clone().unwrap_or_default();
        // 허브가 정본이다: 기기의 검사를 믿지 않고, 요금을 모르는 모델(빈 값 포함)은 금액을 셀 수 없으니 보내지 않는다(`api_credit_pool`과 같은 규칙).
        // 허브와 기기의 요금표 버전이 다를 때도 여기서 막힌다.
        if !aam_adapters::api_credit::priced(api.provider, &model) {
            return refuse(client, 409, "HUB_API_UNPRICED", "허브가 이 모델의 요금을 몰라 API 키로 보내지 않았어요.");
        }
        let scope = block_scope(req_provider, &model);
        if blocked(&self.state().blocks, &api.key, scope.as_deref(), &model, now) {
            return refuse(client, 409, "HUB_API_UNAVAILABLE", "이 API 키는 지금 막혀 있어요.");
        }
        let Some(gateway_token) = self.gateway_token() else {
            return refuse(client, 409, "HUB_API_UNAVAILABLE", "허브의 omp 로그인 연결 토큰이 없어요.");
        };
        let gateway_request = Request { path: format!("/{suffix}"), query: String::new(), ..request };
        let Ok(charge) = self.open_api_request(&api.key, &api.id, api.pool.as_deref()) else {
            return refuse(client, 409, "HUB_API_UNAVAILABLE", "허브가 이 요청의 사용액을 기록할 수 없어 보내지 않았어요.");
        };
        let mut upstream = match forward(api.port, &gateway_token, &gateway_request, &body) {
            Ok(stream) => stream,
            Err(failure) => {
                self.mark_unhealthy(&api.key, now);
                if matches!(failure, ForwardFailure::NotSent) { charge.not_charged(); }
                return match failure {
                    ForwardFailure::NotSent => refuse(client, 409, "HUB_API_UNAVAILABLE", "허브의 API 키 연결에 닿지 못했어요."),
                    ForwardFailure::Unknown => respond_execution_unknown(client),
                };
            }
        };
        drop(body);
        reservation.shrink_to(0);
        let (head, peek) = match peek_response(&mut upstream) {
            Ok(value) => value,
            Err(_) => {
                self.mark_unhealthy(&api.key, now);
                return respond_execution_unknown(client);
            }
        };
        let decoded = peek_body(&head, &peek);
        let first = first_event_frame(&decoded).unwrap_or(&decoded);
        if self.block_rejected_api(&api.key, &head, first, req_provider, &model, "-", now) {
            charge.not_charged();
            // 키 거절·잔액 소진 응답은 그대로 돌려준다. 기기가 같은 응답으로 자기 쪽 차단을 건다.
            let mut bytes = head;
            bytes.extend_from_slice(&peek);
            let _ = (&mut upstream).take(PEEK_LIMIT as u64).read_to_end(&mut bytes);
            let _ = client.write_all(&bytes);
            return finish(client);
        }
        self.write_log_line(&format_usage_line(now_ms(), req_provider, &model, "-", head_info.turn, 0, &account_key(&api.identity), false, true));
        self.pass_api_stream(client, &mut upstream, &head, &peek, Some(charge), &model);
    }

    fn models(&self, client: &mut TcpStream) {
        let ports: Vec<u16> = self.state().gateways.iter_mut().filter_map(|gateway| gateway.running().then_some(gateway.port)).collect();
        let token = self.gateway_token().unwrap_or_default();
        let mut seen = BTreeSet::new();
        let mut data = Vec::new();
        for port in ports {
            let Ok(mut body) = get_json(port, "/v1/models", &token) else { continue };
            for model in body.get_mut("data").and_then(Value::as_array_mut).into_iter().flatten() {
                if let Some(id) = model.get("id").and_then(Value::as_str) {
                    if seen.insert(id.to_owned()) {
                        add_codex_efforts(model);
                        data.push(model.take());
                    }
                }
            }
        }
        respond(client, 200, &json!({ "object": "list", "data": data }));
    }

    /// omp 확장이 로그인할 때 확인하는 공급자별 실행 중인 계정 수.
    fn providers(&self, client: &mut TcpStream) {
        let mut counts: Vec<(&str, usize)> = ALIASES.iter().map(|(_, original)| (*original, 0)).collect();
        for gateway in &mut self.state().gateways {
            if gateway.running() && !gateway.api_credit {
                if let Some(entry) = counts.iter_mut().find(|(provider, _)| *provider == gateway.provider) {
                    entry.1 += 1;
                }
            }
        }
        let providers: Vec<Value> = counts.into_iter().map(|(provider, accounts)| json!({ "provider": provider, "accounts": accounts })).collect();
        respond(client, 200, &json!({ "providers": providers }));
    }

    fn candidates(&self, provider: &str, model: &str, accounts: &[Account], pins: &BTreeMap<String, String>, paid: &PaidPolicy, now: i64) -> Vec<(Candidate, u16)> {
        let pin = pins
            .get(aam_protocol::pin_provider(provider))
            .and_then(|id| accounts.iter().find(|account| &account.id == id));
        use aam_adapters::api_credit::ApiProvider;
        // 요청 공급자(`openai-codex`)와 API 키 gateway의 공급자(`openai`)는 이름이 다르다. 대응하는 API 키 공급자만 같은 풀에 올린다.
        let api_provider = ApiProvider::of_request(provider);
        // OpenAI 상한은 모든 OpenAI 키(지운 키 포함)의 합계로 본다. Anthropic 상한은 키마다 따로 적용하므로 합계를 만들지 않는다.
        let openai_total = scheduler::api_total_used(accounts, ApiProvider::OpenAi, paid.ledger.removed(ApiProvider::OpenAi), now);
        let openai_unmetered = scheduler::api_unmetered(accounts, ApiProvider::OpenAi, paid.ledger.openai_removed_unmetered, now);
        let mut state = self.state();
        let missing_subscription = provider == "anthropic" && missing_claude_gateway(accounts, &state.gateways);
        let state = &mut *state;
        let hub_known = state.hub_known.as_ref().map(|(_, accounts)| accounts);
        let coupons = &state.coupons;
        let elsewhere = Some(&state.elsewhere).filter(|(at, _)| now - at < LOAD_FRESH_MS).map(|(_, load)| load);
        // 허브 계정의 추가 과금(크레딧·API 키)은 그 계정을 가진 허브의 정책을 따른다. 예전 허브면 이 기기 정책을 쓴다.
        let hub_billing = state.hub_billing;
        let mut found: Vec<(Candidate, u16)> = state
            .gateways
            .iter_mut()
            .filter(|gateway| gateway.provider == provider || (gateway.api_credit && api_provider.is_some_and(|api| api.id() == gateway.provider)))
            .map(|gateway| {
                let healthy = gateway.running() && gateway.unhealthy_until <= now;
                let candidate = if gateway.api_credit {
                    // 키 계정은 한도 버킷이 없다. 후보로 올릴 조건은 `api_gate`가 정한다. 여러 키 중에서는 이번 달에 덜 쓴 키를 먼저 쓴다(`api_used`).
                    let api = ApiProvider::of(&gateway.provider).unwrap_or(ApiProvider::Anthropic);
                    let gate = api_gate(paid, accounts, gateway.native_account.as_deref(), api, missing_subscription, openai_total, openai_unmetered, now);
                    let usable = gate.usable;
                    // 소비 균형의 선제 사용: 모드·그 공급자의 옵트인·진행 중인 풀·사용량 확인(미확인 요청 없음)이 모두 맞을 때만 사실을 채운다.
                    let api_pool = gate.pool.as_ref().map(|(id, _)| id.clone());
                    let balance = match api {
                        ApiProvider::Anthropic => paid.balance,
                        ApiProvider::OpenAi => paid.openai_balance,
                    };
                    let proactive = gate
                        .pool
                        .filter(|(_, view)| balance && usable && view.state == scheduler::GrantState::Active && view.unmetered == 0)
                        .map(|(pool, view)| Proactive { pool, pace: view.pace(now), remaining_usd: view.remaining });
                    let parallel = usable && api == ApiProvider::OpenAi && paid.openai_api_parallel;
                    Candidate { key: gateway.key(), buckets: Vec::new(), healthy, enabled: usable, pinned: false, paid_fallback: usable.then_some(paid.api_fresh_ms), api_credit: true, api_used: gate.used, api_pool, proactive, balanced: paid.balanced_mode, use_before_reset_ms: 0, parallel, coupon_expires_at: None, elsewhere: 0 }
                } else {
                    let (buckets, enabled, pinned, paid_fallback) = account_view(gateway, accounts, pin, paid, now);
                    // 허브 Codex 계정의 크레딧은 허브 정책만 본다(이 기기의 같은 계정 관측·정책으로 열거나 닫지 않는다).
                    let hub_codex = hub_billing.filter(|_| gateway.hub.is_some() && gateway.provider == "openai-codex");
                    let (credits, credits_parallel) = hub_codex.map_or((paid.credits, paid.credits_parallel), |billing| (billing.credits, billing.credits_parallel));
                    let hub_fallback = || hub_credit_fallback(gateway, hub_known.map(Vec::as_slice), credits, paid, now);
                    let paid_fallback = if hub_codex.is_some() { hub_fallback() } else { paid_fallback.or_else(hub_fallback) };
                    // 이 계정 플랜이 요청 모델을 내주지 않으면 이 요청에서는 배정하지 않는다(배정 제외와 같게 다룬다).
                    let serves = gateway.models.as_ref().is_none_or(|models| models.contains(model));
                    // Codex 크레딧만 병행 대상이다(Claude 추가 사용량은 아니다).
                    let coupon_expires_at = match &gateway.hub {
                        Some(binding) => hub_known.and_then(|known| known.iter().find(|account| account.id == binding.account)).and_then(|account| account.coupon_expires_at),
                        None => gateway.native_account.as_ref().and_then(|id| coupons.get(id)).copied(),
                    };
                    let parallel = credits_parallel && gateway.provider == "openai-codex" && paid_fallback.is_some();
                    Candidate { key: gateway.key(), buckets, healthy, enabled: enabled && serves, pinned, paid_fallback, api_credit: false, api_used: 0.0, api_pool: None, proactive: None, balanced: paid.balanced_mode, use_before_reset_ms: paid.use_before_reset_ms, parallel, coupon_expires_at, elsewhere: elsewhere.and_then(|load| load.get(&account_key(&gateway.identity))).map_or(0, |count| *count as usize) }
                };
                (candidate, gateway.port)
            })
            .collect();
        // 허브가 내주는 API 키: gateway 프로세스 없이 후보로만 올린다(포트 0). 허브 정책(예전 허브면 이 기기 정책)이 그 공급자의 API 사용을 허용할 때만 열린다.
        // 기기 자신의 키가 있으면 `api_credit_pool`이 그것을 먼저 고른다. 허브의 월 상한·차단·잔액은 허브가 따로 판정한다.
        let hub_rows = match (&state.hub_api, &state.hub_probe) {
            (Some((seen, rows)), Some(probe)) if probe.url == seen.url && probe.device_id == seen.device_id => Some((rows.clone(), probe.state == "ok")),
            _ => None,
        };
        if let Some((rows, reached)) = hub_rows {
            for row in &rows {
                let Some(api) = ApiProvider::of(&row.provider) else { continue };
                if api_provider != Some(api) {
                    continue;
                }
                let key = hub_api_key(row);
                let (api_on, openai_on, openai_parallel) = hub_billing.map_or((paid.api, paid.openai_api, paid.openai_api_parallel), |billing| (billing.api, billing.openai_api, billing.openai_api_parallel));
                let enabled = match api {
                    ApiProvider::Anthropic => api_on && !missing_subscription,
                    ApiProvider::OpenAi => openai_on,
                };
                let healthy = reached && state.hub_api_unhealthy.get(&key).is_none_or(|until| *until <= now);
                found.push((
                    Candidate { key, buckets: Vec::new(), healthy, enabled, pinned: false, paid_fallback: enabled.then_some(paid.api_fresh_ms), api_credit: true, api_used: 0.0, api_pool: None, proactive: None, balanced: paid.balanced_mode, use_before_reset_ms: 0, parallel: enabled && api == ApiProvider::OpenAi && openai_parallel, coupon_expires_at: None, elsewhere: 0 },
                    0,
                ));
            }
        }
        found
    }

    fn stream(&self, client: &mut TcpStream, mut request: Request, reservation: &mut admission::BodyReservation) {
        // 과금 제한과 시험 판정은 본문을 읽기 전에 정한다. 모르는 값은 어떤 계정에도 보내지 않는다.
        let Some(billing) = billing_mode(request.header("x-ojak-billing")) else {
            self.write_log_line(&format!("{} bridge/billing session=- outcome=refused reason=unsupported", now_ms()));
            return respond(client, 400, &json!({ "error": {
                "code": "BRIDGE_BILLING_UNSUPPORTED",
                "message": format!("Ojak이 지원하지 않는 과금 제한 값이에요. 지원 값: {}. 요청은 보내지 않았어요.", BILLING_MODES.join(", ")),
                "submitted": false,
                "retryable": false
            }}));
        };
        if self.starting.load(Ordering::SeqCst) {
            // 설치된 omp 확장이 이미 기다렸다 다시 보내는 코드를 쓴다.
            return respond(client, 503, &json!({ "error": {
                "type": "admission_wait",
                "code": admission::Scope::Public.busy_code(),
                "message": "Ojak을 준비하고 있어요. 요청은 보내지 않았어요. 잠시 뒤 이어서 보낼게요.",
                "submitted": false
            }}));
        }
        let dry_run = request.header("x-ojak-dry-run") == Some("1");
        let mut raw = std::mem::take(&mut request.body);
        let body: Value = match parse_client_json(&mut raw) {
            Ok(value) => value,
            Err(error) => {
                // 파서의 원문 오류에는 입력 문자가 들어갈 수 있으므로 분류·위치·길이만 기록한다.
                let category = match error.classify() {
                    serde_json::error::Category::Eof => "Eof",
                    serde_json::error::Category::Syntax => "Syntax",
                    serde_json::error::Category::Data => "Data",
                    serde_json::error::Category::Io => "Io",
                };
                let declared = request.header("content-length").and_then(|value| value.parse::<usize>().ok());
                self.write_log_line(&format!(
                    "{} bridge/json session=- outcome=rejected category={} line={} column={} declared={} received={}",
                    now_ms(), category, error.line(), error.column(),
                    declared.map_or_else(|| "-".to_owned(), |length| length.to_string()), raw.len()
                ));
                return respond(client, 400, &json!({ "error": {
                    "code": "BRIDGE_INVALID_JSON",
                    "message": "Ojak이 요청 본문을 JSON으로 읽지 못했어요. 모델에는 전달하지 않았으며, 원인 분류를 bridge.log에 기록했어요.",
                    "submitted": false,
                    "retryable": false,
                    "category": category,
                    "line": error.line(),
                    "column": error.column(),
                    "declaredLength": declared,
                    "receivedLength": raw.len()
                }}));
            }
        };
        let Some(Target { provider, model, session, turn }) = request_target(&body) else {
            let named = body.get("modelId").and_then(Value::as_str).unwrap_or_default();
            return respond(client, 400, &json!({ "error": format!("Ojak이 처리하지 않는 모델이에요: {named}") }));
        };
        // omp 19.2부터 본문 options에 `model`·`cwd`가 실리지 않는다. 확장이 헤더로 알려 주면 그 값을 쓴다.
        let turn = turn || request.header("x-ojak-turn") == Some("1");
        let tools = body.pointer("/context/tools").and_then(Value::as_array).map_or(0, Vec::len);
        let cwd = body.pointer("/options/cwd").and_then(Value::as_str).map(str::to_owned)
            .or_else(|| request.header("x-ojak-cwd").and_then(percent_decoded));
        let upstream_body = for_gateway(body, &provider, &model);
        // 원본 바이트(`raw`)와 파싱한 `Value`(`for_gateway`가 소비)가 모두 해제된 뒤에야 예약을 줄인다.
        // 스트림이 이어지는 동안은 재시도용 게이트웨이 본문 하나만 쥔다.
        drop(raw);
        reservation.shrink_to(upstream_body.len());
        // 저장소를 못 읽었을 때 빈 계정 목록으로 고르면 모든 계정이 여유 있어 보인다. 마지막 값을 쓰고, 없으면 거절한다.
        let fresh = self
            .service
            .lock()
            .and_then(|store| {
                let policy = policy(&store.connection)?;
                let ledger = crate::store::api_ledger(&store.connection, &policy, now_ms())?;
                Ok((accounts(&store.connection)?, policy.safety_reserve_percent, policy.provider_pins.clone(), PaidPolicy::of(&policy, ledger)))
            });
        let (accounts, reserve, pins, paid) = match fresh {
            Ok(view) => {
                self.state().known = Some(view.clone());
                view
            }
            // 저장소를 읽지 못해 마지막 값을 쓸 때는 사용액이 낡았을 수 있다. 구독 선택은 그대로 하되 API 선제 사용은 막는다.
            Err(_) => match self.state().known.clone() {
                Some((accounts, reserve, pins, paid)) => (accounts, reserve, pins, PaidPolicy { balance: false, openai_balance: false, ..paid }),
                None => return respond_not_submitted(client, "Ojak이 계정 한도를 아직 읽지 못했어요. 계정 상태를 확인한 뒤 다시 시작해 주세요."),
            },
        };
        let Some(token) = self.gateway_token() else {
            return respond_not_submitted(client, "omp 로그인 연결 토큰이 없어요.");
        };
        let mut tried = Vec::new();
        let mut last_limited: Option<Vec<u8>> = None;
        loop {
            let now = now_ms();
            let mut candidates = self.candidates(&provider, &model, &accounts, &pins, &paid, now);
            // 구독을 모두 끄거나 API만 연결한 Claude 요청은 구독 로그인 없이 허용한다.
            // 활성 구독의 gateway가 사라진 것은 소진이 아니라 인증·연결 장애이므로 API로 가리지 않는다.
            let no_subscription = candidates.iter().all(|(candidate, _)| candidate.api_credit);
            if no_subscription {
                let active_native = accounts.iter().any(|account| account.enabled
                    && matches!((provider.as_str(), account.tool.as_str()), ("anthropic", "claude") | ("openai-codex", "codex")));
                let api_only = provider == "anthropic" && !active_native
                    && accounts.iter().any(|account| aam_adapters::api_credit::ApiProvider::Anthropic.owns(account));
                if !api_only {
                    let (native_error, unauthenticated) = {
                        let state = self.state();
                        (state.native_errors.get(&provider).cloned(), state.authenticated_providers.as_ref().is_some_and(|providers| !providers.contains(&provider)))
                    };
                    if let Some(code) = native_error {
                        let (status, message) = native::failure(&code);
                        return respond(client, status, &json!({"code":code,"error":format!("Ojak: {provider} · {message}")}));
                    }
                    if unauthenticated {
                        return respond(client, 401, &json!({
                            "error": auth_required_message(&provider),
                            "code": "UPSTREAM_AUTH_REQUIRED"
                        }));
                    }
                }
                if active_native {
                    return respond_not_submitted(client, "활성 구독의 연결을 확인할 수 없어 API 과금으로 전환하지 않았어요. 구독 연결을 복구하거나 구독 계정을 사용 중지해 주세요.");
                }
            }
            // 서비스 재시작 직후에는 계정 gateway가 아직 뜨는 중일 수 있다. 전부 준비될 때까지 최대 10초 기다린다.
            for _ in 0..20 {
                if tried.is_empty() && candidates.iter().any(|(c, _)| !c.healthy) && self.starting_up(now) {
                    std::thread::sleep(Duration::from_millis(500));
                    candidates = self.candidates(&provider, &model, &accounts, &pins, &paid, now_ms());
                } else {
                    break;
                }
            }
            if billing == Billing::SubscriptionOnly {
                restrict_to_subscription(&mut candidates, &model, reserve, paid.api_fresh_ms, now);
            }
            let pool: Vec<Candidate> = candidates.iter().map(|(candidate, _)| candidate.clone()).collect();
            // 고른 계정을 같은 잠금 안에서 세션에 기록한다. 응답을 기다리는 동안 들어온 다른 세션이
            // 이 배정을 보고 다른 계정으로 분산되게 하기 위함이다. 한도 응답이면 다음 반복에서 덮어쓴다.
            let chosen = {
                let mut state = self.state();
                let chosen = choose(&pool, &provider, &model, session.as_deref(), turn, &state.sessions, &state.blocks, &tried, reserve, now);
                // 시험 판정은 세션 고정을 남기지 않는다.
                if let (Some(index), Some(id), true, false) = (chosen, &session, turn, dry_run) {
                    if id.len() <= 128 {
                        let sticky = state.sessions.entry(id.clone()).or_insert_with(|| Sticky {
                            key: String::new(),
                            model: String::new(),
                            cwd: None,
                            last_used: now,
                            requests: 0,
                        });
                        sticky.key = pool[index].key.clone();
                        sticky.model = sanitize_log_model(&model);
                        if let Some(cwd) = &cwd {
                            sticky.cwd = Some(bounded_text(cwd, 1024));
                        }
                        sticky.last_used = now;
                        retain_sessions(&mut state.sessions, now);
                    }
                }
                chosen
            };
            let Some(index) = chosen else {
                // 왜 아무도 못 받는지 이 시점의 상태로 분류해 한 줄 남긴다. 사고 뒤에 원인을 다시 맞출 수 있어야 한다.
                let causes = {
                    let state = self.state();
                    classify_all(&pool, &provider, &model, &state.blocks, now)
                };
                let reset = summarize(&causes);
                self.write_log_line(&format_reject_line(now, &provider, &model, session.as_deref().map_or("-", tail), &causes, reset.as_ref()));
                if billing == Billing::SubscriptionOnly && last_limited.is_none() {
                    self.write_log_line(&format!(
                        "{now} bridge/billing {}/{} session={} outcome=refused reason=subscription-only dry_run={dry_run}",
                        sanitize_log_model(&provider), sanitize_log_model(&model), session.as_deref().map_or("-", tail)
                    ));
                    return respond(client, 409, &json!({"error": {
                        "type": "billing_refused",
                        "code": "BRIDGE_SUBSCRIPTION_ONLY_UNAVAILABLE",
                        "message": "Ojak: 구독 전용 요청인데 한도와 여유가 확인된 구독 계정이 없어요. 크레딧·추가 사용량·API 키로는 보내지 않았어요.",
                        "submitted": false,
                        "retryable": false,
                        "dryRun": dry_run,
                        "subscriptionResetAt": reset.map(|reset| reset.at)
                    }}));
                }
                if dry_run {
                    return respond(client, 409, &json!({"error": {
                        "type": "dry_run",
                        "code": "BRIDGE_DRY_RUN_NO_ROUTE",
                        "message": "시험 판정: 보낼 수 있는 계정이 없어요. 요청은 보내지 않았어요.",
                        "submitted": false,
                        "retryable": false,
                        "dryRun": true
                    }}));
                }
                if provider == "anthropic" && (paid.api || accounts.iter().any(|account| aam_adapters::api_credit::ApiProvider::Anthropic.owns(account))) {
                    let reasons = claude_api_reasons(&accounts, &paid, &candidates, &model, &self.state().blocks, &tried, now);
                    return respond(client, 409, &json!({"error": {
                        "type": "configuration_error",
                        "code": "BRIDGE_API_UNAVAILABLE",
                        "message": format!("사용 가능한 구독 또는 API 경로가 없어요. {}", reasons.iter().map(|(_, message)| *message).collect::<Vec<_>>().join(" ")),
                        "reasons": reasons.iter().map(|(code, _)| *code).collect::<Vec<_>>(),
                        "retryable": false,
                        "subscriptionResetAt": reset.map(|reset| reset.at)
                    }}));
                }
                if last_limited.is_none() {
                    if let Some(reset) = reset {
                        let alternatives = self.running_alternatives(&provider);
                        return respond_quota(client, &provider, &model, &reset, &alternatives, now);
                    }
                }
                break;
            };
            let (candidate, port) = &candidates[index];
            if dry_run {
                // 시험 판정: 고른 경로만 알리고 어떤 계정·허브에도 보내지 않는다.
                let route = route_name(candidate, &model, reserve, now);
                self.write_log_line(&format!(
                    "{now} bridge/dry-run {}/{} session={} outcome=decided route={route} billing={}",
                    sanitize_log_model(&provider), sanitize_log_model(&model), session.as_deref().map_or("-", tail),
                    if billing == Billing::SubscriptionOnly { "subscription-only" } else { "any" }
                ));
                return respond(client, 200, &json!({
                    "dryRun": true,
                    "submitted": false,
                    "billing": if billing == Billing::SubscriptionOnly { "subscription-only" } else { "any" },
                    "route": route,
                    "account": account_key(identity_from_key(&candidate.key)),
                }));
            }
            tried.push(candidate.key.clone());
            // API 키 gateway의 omp 공급자는 요청 공급자와 다를 수 있다(`openai-codex` 요청 → `openai` 키). 그때만 본문을 다시 쓴다(모델 ID는 그대로).
            let api = if candidate.api_credit { aam_adapters::api_credit::ApiProvider::of(key_provider(&candidate.key)) } else { None };
            let rewritten = api.filter(|api| api.id() != provider).map(|api| rewrite_provider(&upstream_body, api.id(), &model));
            let payload = rewritten.as_deref().unwrap_or(&upstream_body);
            // 이 기기의 API 키는 보내기 전에 돈이 나갈 계정을 저장한다. 저장하지 못하면 이 키로 보내지 않는다. 허브 API 키는 허브가 기록한다.
            let mut charge = None;
            if candidate.api_credit && !is_hub_api_key(&candidate.key) {
                let opened = self.api_account_id(&candidate.key).and_then(|id| self.open_api_request(&candidate.key, &id, candidate.api_pool.as_deref()).ok());
                if opened.is_none() { continue; }
                charge = opened;
            }
            // 허브 API 키는 이 기기에 gateway가 없다. 허브로 보낸다(`bridge_hub::relay_api`): 보내기 전 실패와 허브가 "보내지 않았다"고 보장한 거절만 `NotSent`다.
            let sent = if is_hub_api_key(&candidate.key) {
                match self.hub_api_target(&candidate.key) {
                    Some((hub_client, account)) => hub::relay_api(&hub_client, &account, request.path.trim_start_matches('/'), &request, payload),
                    None => Err(ForwardFailure::NotSent),
                }
            } else {
                forward(*port, &token, &request, payload)
            };
            let mut upstream = match sent {
                Ok(stream) => stream,
                Err(failure) => {
                    self.mark_unhealthy(&candidate.key, now);
                    if matches!(failure, ForwardFailure::NotSent) {
                        if let Some(charge) = charge { charge.not_charged(); }
                        continue;
                    }
                    return respond_execution_unknown(client);
                }
            };
            let (head, peek) = match peek_response(&mut upstream) {
                Ok(value) => value,
                Err(_) => {
                    self.mark_unhealthy(&candidate.key, now);
                    return respond_execution_unknown(client);
                }
            };
            // 준비 start는 출력이 아니다. 같은 read에 들어온 출력 뒤 오류를 재전송 근거로 쓰지 않는다.
            let decoded = peek_body(&head, &peek);
            let body = first_event_frame(&decoded).unwrap_or(&decoded);
            if candidate.api_credit {
                // 키 거절(401)이면 계정을 `auth-required`로 표시해 다른 요청이 쓰지 않게 하고, 조직 크레딧 잔액이 바닥났으면 다음 달까지 막는다
                // (그 전에 사용자가 새 크레딧 금액·기간을 확인해 저장하면 `credit_confirmed`가 푼다).
                // 어느 쪽이든 구독 계정으로 돌아가지 않고(구독이 회복됐으면 다음 요청 때 `choose`가 알아서 구독을 고른다) 다른 키만 본다.
                if self.block_rejected_api(&candidate.key, &head, body, &provider, &model, session.as_deref().map_or("-", tail), now) {
                    if let Some(charge) = charge { charge.not_charged(); }
                    let mut bytes = head;
                    bytes.extend_from_slice(&peek);
                    let _ = upstream.take(PEEK_LIMIT as u64).read_to_end(&mut bytes);
                    last_limited = Some(bytes);
                    continue;
                }
            }
            if let Some(Limit { quota, retry_ms }) = limit_signal(&head, body) {
                if let Some(charge) = charge { charge.not_charged(); }
                // 응답이 알려 준 대기가 관측 리셋보다 길면 그 시각까지 막는다(최대 8일).
                let hinted = retry_ms.map(|ms| now + ms.min(8 * 24 * 60 * 60_000));
                let (until, estimate) = block_until(&candidate.buckets, &model, quota, hinted, now);
                let scope = if quota {
                    quota_response_scope(&provider, &model, &candidate.buckets, now, paid.api_fresh_ms)
                } else if model_capacity_limit(&provider, body) {
                    Some(format!("model:{model}"))
                } else {
                    None
                };
                self.state().blocks.push(Block {
                    key: candidate.key.clone(),
                    scope: scope.clone(),
                    until,
                    observed_at: now_ms(),
                    reason: if quota { "사용량 한도 소진".into() } else { "요청 속도 제한".into() },
                    quota,
                    estimate,
                });
                self.write_log_line(&format_block_line(
                    now,
                    &provider,
                    &model,
                    session.as_deref().map_or("-", tail),
                    &account_key(identity_from_key(&candidate.key)),
                    quota,
                    scope.as_deref(),
                    until,
                    estimate,
                    limit_code(body),
                    capacity_signal(body),
                    retry_ms,
                ));
                let mut bytes = head;
                bytes.extend_from_slice(&peek);
                let _ = upstream.take(PEEK_LIMIT as u64).read_to_end(&mut bytes);
                last_limited = Some(bytes);
                continue;
            }
            if let (Some(id), true) = (&session, turn) {
                if let Some(sticky) = self.state().sessions.get_mut(id) {
                    sticky.requests += 1;
                }
            }
            let reserve_fallback = in_reserve(&candidate.buckets, &model, reserve);
            let alias = account_key(identity_from_key(&candidate.key));
            self.write_log_line(&format_usage_line(
                now_ms(),
                &provider,
                &model,
                session.as_deref().map_or("-", tail),
                turn,
                tools,
                &alias,
                reserve_fallback,
                candidate.api_credit,
            ));
            if candidate.api_credit {
                // API 크레딧 응답은 그대로 넘기면서 마지막 종료 이벤트의 usage만 읽어 월 누적 추정액에 더한다(프롬프트는 보관하지 않는다).
                // 허브 API 키는 이 기기에 계정이 없어 기록이 일어나지 않는다(금액 정본은 허브다).
                self.pass_api_stream(client, &mut upstream, &head, &peek, charge, &model);
                return;
            }
            if client.write_all(&head).and_then(|_| client.write_all(&peek)).is_ok() {
                let _ = io::copy(&mut upstream, client);
            }
            finish(client);
            return;
        }
        match last_limited {
            Some(bytes) => {
                let _ = client.write_all(&bytes);
                finish(client);
            }
            None => respond_not_submitted(client, &format!("Ojak: {model}에 쓸 수 있는 {provider} 계정이 없어요.")),
        }
    }

    /// 사용자가 이 API 키들의 크레딧 금액·기간을 방금 확인해 저장했다(`policy.update`의 `apiCreditGrant`).
    /// 잔액 소진 응답으로 건 차단은 다음 달 1일(UTC)까지인데, 크레딧은 구독 결제 주기에 다시 들어오므로 그 전에 새 기간이 시작될 수 있다.
    /// 시간 경과가 아니라 이 확인을 근거로 그 키들의 잔액 소진 차단만 푼다. 키 거절·속도 제한·다른 키의 차단은 그대로 둔다.
    /// 풀의 기간·예산·월 상한은 `candidates()`가 계속 지키고, 잔액이 여전히 없으면 다음 응답이 다시 막는다.
    pub(crate) fn credit_confirmed(&self, account_ids: &[String]) {
        let mut state = self.state();
        let State { blocks, gateways, .. } = &mut *state;
        let keys: Vec<String> = gateways
            .iter()
            .filter(|gateway| gateway.api_credit && gateway.native_account.as_ref().is_some_and(|id| account_ids.contains(id)))
            .map(|gateway| gateway.key())
            .collect();
        blocks.retain(|block| !(block.reason == CREDIT_EXHAUSTED_REASON && keys.contains(&block.key)));
        drop(state);
        // 푼 차단이 저장소에 남아 재시작 뒤 되살아나지 않게 바로 쓴다.
        self.save_runtime(false);
    }

    /// 이 gateway 키(`provider|identity`)가 가리키는 API 키 계정 ID.
    fn api_account_id(&self, key: &str) -> Option<String> {
        self.state().gateways.iter().find(|gateway| gateway.api_credit && gateway.key() == key).and_then(|gateway| gateway.native_account.clone())
    }

    /// API 키 요청을 보내기 전에 돈이 나갈 계정과 후보를 만들 때(입장 시점) 캡처한 풀(`pool`)을 저장한다. 끝날 때는 gateway 목록이
    /// 바뀌었어도 여기서 정한 계정에 더한다. 저장하지 못하면 오류이고 호출자는 보내지 않는다.
    fn open_api_request(&self, key: &str, account_id: &str, pool: Option<&str>) -> Result<ApiRequest<'_>, ApiError> {
        let id = aam_protocol::new_id();
        crate::store::open_api_request(&self.service.lock()?.connection, &id, &self.service.instance_owner(), account_id, pool, now_ms())?;
        Ok(ApiRequest { bridge: self, id, api: aam_adapters::api_credit::ApiProvider::of(key_provider(key)), settled: false })
    }
    #[cfg(test)]
    fn record_api_usage(&self, key: &str, pool: Option<&str>, model: &str, usage: Option<aam_adapters::api_credit::Usage>) {
        let Some(id) = self.api_account_id(key) else { return };
        self.open_api_request(key, &id, pool).unwrap().spent(model, usage);
    }

    /// API 키 gateway가 키를 거절했거나(401) 조직 크레딧 잔액이 바닥났다고(400/429) 답했으면 그 키에 차단을 걸고 참을 돌려준다.
    /// `stream`(이 기기의 키·허브 키)과 허브 중계(`handle_relay`)가 같은 규칙을 쓴다.
    /// 거절된 키는 계정이 `auth-required`가 되어 gateway가 내려가므로 짧게만 막는다(같은 키를 다시 등록해도 오래 남지 않게).
    /// 허브 키의 잔액 소진은 이 기기가 허브의 정책·잔액을 몰라 짧게만 막고 허브가 다시 판정하게 한다.
    #[allow(clippy::too_many_arguments)]
    fn block_rejected_api(&self, key: &str, head: &[u8], body: &[u8], provider: &str, model: &str, session: &str, now: i64) -> bool {
        let api = aam_adapters::api_credit::ApiProvider::of(key_provider(key)).unwrap_or(aam_adapters::api_credit::ApiProvider::Anthropic);
        let rejected = api_key::rejected(api, head, body);
        if !rejected && !api_key::credit_exhausted(api, head, body) {
            return false;
        }
        let until = if rejected || is_hub_api_key(key) { now + QUOTA_BLOCK_MS } else { api_key::next_period_start(now) };
        if rejected {
            if let Some(id) = self.api_account_id(key) {
                api_key::mark_auth_required(&self.service, &id);
            }
        }
        self.state().blocks.push(Block {
            key: key.to_owned(),
            scope: None,
            until,
            observed_at: now_ms(),
            reason: if rejected { "API 키 거절".into() } else { CREDIT_EXHAUSTED_REASON.into() },
            quota: !rejected,
            estimate: rejected,
        });
        self.write_log_line(&format_block_line(
            now,
            provider,
            model,
            session,
            &account_key(identity_from_key(key)),
            !rejected,
            None,
            until,
            rejected,
            Some(if rejected { "api_key_rejected" } else { "credit_exhausted" }),
            false,
            None,
        ));
        true
    }

    /// 받아 둔 API 크레딧 응답(머리 `head`, 미리 읽은 `peek`)을 클라이언트에 그대로 넘기면서 마지막 종료 이벤트의 usage만 읽고,
    /// 성공 응답이면 열어 둔 요청(`request`)을 그 금액으로 확정한다. 허브 API 키는 허브가 기록하므로 `None`이다. 클라이언트가 떠나면 upstream 읽기를 멈춘다.
    #[allow(clippy::too_many_arguments)]
    fn pass_api_stream(&self, client: &mut TcpStream, upstream: &mut TcpStream, head: &[u8], peek: &[u8], request: Option<ApiRequest<'_>>, model: &str) {
        let mut scanner = api_key::UsageScanner::new(api_key::UsageScanner::is_chunked(head));
        scanner.feed(peek);
        let usage = if client.write_all(head).and_then(|_| client.write_all(peek)).is_ok() {
            api_key::copy_metered(upstream, client, scanner)
        } else {
            None
        };
        finish(client);
        // 오류 응답(4xx·5xx)은 과금되지 않았으므로 요청 수에도 넣지 않는다.
        if let Some(request) = request {
            if api_key::succeeded(head) { request.spent(model, usage) } else { request.not_charged() }
        }
    }

    /// 지금 허브가 다른 기기에 중계해도 되는 API 키: 떠 있는 키 gateway 중 허브 정책이 그 공급자의 API 사용을 허용하고
    /// 월 상한 아래인 것(`api_gate`). `hub.accounts`의 `apiAccounts`와 `/relay`가 같은 판정을 쓴다. 정책을 읽지 못하면 아무것도 내주지 않는다.
    /// 이 허브 자신의 구독 gateway 장애(`missing_subscription`)는 보지 않는다: 그것은 이 기기의 요청을 API로 가리지 않으려는 규칙이다.
    fn relayable_api(&self, now: i64) -> Vec<RelayApi> {
        use aam_adapters::api_credit::ApiProvider;
        // 서비스 DB 잠금과 브릿지 상태 잠금을 함께 잡지 않는다.
        let view = self.service.lock().and_then(|store| {
            let policy = policy(&store.connection)?;
            let ledger = crate::store::api_ledger(&store.connection, &policy, now)?;
            Ok((accounts(&store.connection)?, PaidPolicy::of(&policy, ledger)))
        });
        let Ok((accounts, paid)) = view else { return Vec::new() };
        let openai_total = scheduler::api_total_used(&accounts, ApiProvider::OpenAi, paid.ledger.removed(ApiProvider::OpenAi), now);
        let openai_unmetered = scheduler::api_unmetered(&accounts, ApiProvider::OpenAi, paid.ledger.openai_removed_unmetered, now);
        let mut state = self.state();
        let mut found = Vec::new();
        for gateway in state.gateways.iter_mut().filter(|gateway| gateway.api_credit && gateway.hub.is_none()) {
            let (Some(api), Some(id)) = (ApiProvider::of(&gateway.provider), gateway.native_account.clone()) else { continue };
            if !gateway.running() {
                continue;
            }
            let gate = api_gate(&paid, &accounts, Some(&id), api, false, openai_total, openai_unmetered, now);
            if gate.usable {
                found.push(RelayApi { id, provider: api, key: gateway.key(), identity: gateway.identity.clone(), port: gateway.port, pool: gate.pool.map(|(pool, _)| pool) });
            }
        }
        found
    }

    /// 허브 API 키 후보(`gateway 키`)가 가리키는 허브 연결과 허브 쪽 계정 ID. 허브를 떠났거나 받아 둔 연결과 달라졌으면 `None`이다.
    fn hub_api_target(&self, key: &str) -> Option<(HubClient, String)> {
        let current = read_hub_client(&self.paths)?;
        let state = self.state();
        let (seen, accounts) = state.hub_api.as_ref()?;
        if seen != &current {
            return None;
        }
        accounts.iter().find(|account| hub_api_key(account) == key).map(|account| (current, account.id.clone()))
    }


    /// 요청 요약 한 줄. 이메일·조직·프롬프트·토큰은 기록하지 않는다.
    /// 초기화권 자동 사용이 켜진 이 기기 계정의 가장 이른 만료 시각을 통째로 바꾼다.
    pub(crate) fn set_coupons(&self, coupons: HashMap<String, i64>) {
        self.state().coupons = coupons;
    }

    /// 초기화권 자동 사용 결과 한 줄. 비식별 계정 별칭과 고정 코드만 남긴다.
    pub(crate) fn log_coupon(&self, account: &Account, state: &str, code: &str) {
        let key = native::identity(account).map_or_else(|| "-".to_owned(), |(_, identity)| account_key(&identity));
        self.write_log_line(&format!("{} bridge/coupon account={key} outcome={state} code={code}", now_ms()));
    }

    fn write_log_line(&self, line: &str) {
        append_log_line(&self.paths.home, line);
    }

    /// 최근 `RECENT_MODEL_MS` 안에 쓴 (업스트림 공급자, 모델)별 경로. `managed`는 실행 중인 관리 세션의 (계정 공급자, 모델)이다.
    /// 관리 세션의 모델이 `native-default`처럼 실제 모델을 모르는 값이면 공용 한도만으로 본다.
    pub(crate) fn model_routes(&self, accounts: &[Account], policy: &aam_protocol::Policy, ledger: &scheduler::ApiLedger, managed: &[(String, String)], now: i64) -> Vec<aam_protocol::ModelRoute> {
        let mut used: Vec<(String, String, i64)> = {
            let state = self.state();
            state
                .sessions
                .values()
                .filter(|sticky| now - sticky.last_used <= RECENT_MODEL_MS && !sticky.model.is_empty())
                .filter_map(|sticky| {
                    let gateway = state.gateways.iter().find(|gateway| gateway.key() == sticky.key)?;
                    Some((gateway.provider.clone(), sticky.model.clone(), sticky.last_used))
                })
                .collect()
        };
        for (account_provider, model) in managed {
            let upstream = match account_provider.as_str() {
                "anthropic" => "anthropic",
                "openai" => "openai-codex",
                "google" => "google-antigravity",
                "xai" => "xai-oauth",
                "other" => "zai",
                _ => continue,
            };
            used.push((upstream.to_owned(), model.clone(), now));
        }
        let mut merged: Vec<(String, String, i64)> = Vec::new();
        for (provider, model, last) in used {
            match merged.iter_mut().find(|(known_provider, known_model, _)| *known_provider == provider && *known_model == model) {
                Some(entry) => entry.2 = entry.2.max(last),
                None => merged.push((provider, model, last)),
            }
        }
        let pins = policy.provider_pins.clone();
        let paid = PaidPolicy::of(policy, ledger.clone());
        let blocks = self.state().blocks.clone();
        let fresh_ms = policy.stale_after_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64;
        merged
            .into_iter()
            .map(|(provider, model, last)| {
                let candidates: Vec<Candidate> = self.candidates(&provider, &model, accounts, &pins, &paid, now).into_iter().map(|(candidate, _)| candidate).collect();
                model_route(&candidates, &provider, &model, &blocks, policy.safety_reserve_percent, last, now, fresh_ms)
            })
            .collect()
    }

    /// 최근 10초 안에 띄운 gateway가 있으면 참.
    fn starting_up(&self, now: i64) -> bool {
        self.state().gateways.iter().any(|gateway| now - gateway.spawned_at < 10_000)
    }

    /// 지금 gateway가 떠 있는 다른 공급자의 Ojak 공급자 ID. 429 안내에서 "이쪽을 써 보세요"로 이름을 댈 수 있는 곳만 담는다.
    fn running_alternatives(&self, provider: &str) -> Vec<&'static str> {
        let mut state = self.state();
        ALIASES
            .iter()
            .filter(|(_, original)| *original != provider && state.gateways.iter_mut().any(|gateway| gateway.provider == *original && gateway.running()))
            .map(|(alias, _)| *alias)
            .collect()
    }

    fn mark_unhealthy(&self, key: &str, now: i64) {
        let mut state = self.state();
        if let Some(gateway) = state.gateways.iter_mut().find(|gateway| gateway.key() == key) {
            gateway.unhealthy_until = now + UNHEALTHY_MS;
        } else if is_hub_api_key(key) {
            state.hub_api_unhealthy.retain(|_, until| *until > now);
            state.hub_api_unhealthy.insert(key.to_owned(), now + UNHEALTHY_MS);
        }
    }
}

/// JS JSON.stringify preserves lone UTF-16 surrogates as escapes; Rust strings cannot.
/// Match UTF-8 encoding's replacement semantics only for those non-scalar values.
/// Normal requests take the original parser path; failed requests reuse their buffer.
fn parse_client_json(raw: &mut [u8]) -> serde_json::Result<Value> {
    let original = match serde_json::from_slice(raw) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let mut changed = false;
    let mut in_string = false;
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'"' => { in_string = !in_string; i += 1; }
            b'\\' if in_string => {
                if let Some(unit) = json_unicode_escape(&raw[i..]) {
                    if (0xD800..=0xDBFF).contains(&unit)
                        && json_unicode_escape(&raw[i + 6..]).is_some_and(|low| (0xDC00..=0xDFFF).contains(&low))
                    {
                        i += 12;
                        continue;
                    }
                    if (0xD800..=0xDFFF).contains(&unit) {
                        raw[i + 2..i + 6].copy_from_slice(b"fffd");
                        changed = true;
                    }
                    i += 6;
                } else {
                    // Skip the escaped byte, including an escaped backslash or quote.
                    i += 2;
                }
            }
            _ => i += 1,
        }
    }
    if changed { serde_json::from_slice(raw) } else { Err(original) }
}

fn json_unicode_escape(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 6 || &bytes[..2] != b"\\u" { return None; }
    let mut value = 0;
    for &byte in &bytes[2..6] {
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        };
        value = (value << 4) | u16::from(digit);
    }
    Some(value)
}

/// pi-native 본문에서 (공급자, 모델 ID, 세션 ID)를 꺼낸다.
/// 대화 요청은 `options.model`을 싣고, judge 같은 보조 요청은 `modelId: "<공급자>/<모델>"`만 싣는다.
/// 보조 요청이 대화와 같은 `options.sessionId`를 쓰면 대화와 같은 계정으로 간다.
pub(crate) fn request_target(body: &Value) -> Option<Target> {
    let options = body.get("options");
    let qualified = body.get("modelId").and_then(Value::as_str).and_then(|id| id.split_once('/'));
    let provider = options
        .and_then(|options| options.pointer("/model/provider"))
        .and_then(Value::as_str)
        .or(qualified.map(|(provider, _)| provider))?;
    let model = options
        .and_then(|options| options.pointer("/model/id"))
        .and_then(Value::as_str)
        .or(qualified.map(|(_, id)| id))
        .filter(|id| !id.is_empty())?;
    let provider = upstream(provider)?;
    let session = options.and_then(|options| options.get("sessionId")).and_then(Value::as_str).map(str::to_owned);
    let turn = options.and_then(|options| options.get("model")).is_some();
    Some(Target { provider: provider.to_owned(), model: model.to_owned(), session, turn })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub provider: String,
    pub model: String,
    pub session: Option<String>,
    /// 대화 요청이면 참. judge 같은 보조 요청은 세션 고정을 따르기만 하고 새로 만들지 않는다.
    pub turn: bool,
}

/// gateway는 `modelId`로 자기 모델 목록에서 모델을 찾는다. Ojak 공급자 이름(`ojak-claude`)으로 온 요청도
/// 원래 공급자 모델(`anthropic/<모델>`)을 쓰도록 공급자를 붙이고, `options.model.provider`도 원래 이름으로 바꾼다.
pub(crate) fn for_gateway(mut body: Value, provider: &str, model: &str) -> Vec<u8> {
    body["modelId"] = Value::String(format!("{provider}/{model}"));
    if let Some(options_model) = body.pointer_mut("/options/model").and_then(Value::as_object_mut) {
        options_model.insert("provider".into(), Value::String(provider.to_owned()));
    }
    serde_json::to_vec(&body).unwrap_or_default()
}

/// 이미 `for_gateway`를 거친 본문을 다른 공급자의 gateway용으로 다시 쓴다. 모델 ID는 그대로다. 파싱할 수 없으면 원본을 돌려준다(gateway가 거절한다).
fn rewrite_provider(body: &[u8], provider: &str, model: &str) -> Vec<u8> {
    match serde_json::from_slice::<Value>(body) {
        Ok(value) => for_gateway(value, provider, model),
        Err(_) => body.to_vec(),
    }
}

/// gateway 키(`<공급자>|<identity>`)의 공급자 부분.
fn key_provider(key: &str) -> &str {
    key.split_once('|').map_or(key, |(provider, _)| provider)
}

/// `logs/bridge.log`에 한 줄을 덧붙인다. 줄과 줄바꿈을 한 번에 쓴다(`writeln!`은 두 번에 나눠 써서 동시 요청의 줄이 한 줄로 붙었다).
fn append_log_line(home: &Path, line: &str) {
    let path = home.join("logs/bridge.log");
    if let Some(parent) = path.parent() { let _ = fs::create_dir_all(parent); }
    rotate_log(&path);
    if let Ok(mut file) = aam_protocol::secure::private_options(fs::OpenOptions::new().create(true).append(true)).open(&path) {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

fn tail(id: &str) -> &str {
    id.char_indices().rev().nth(7).map_or(id, |(index, _)| &id[index..])
}

fn port_free(port: u16) -> bool {
    TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200)).is_err()
}

/// broker identityKey `email:<email>|org:<org>`에서 이메일과 조직을 꺼낸다.
fn parse_identity(identity: &str) -> (String, String) {
    let field = |name: &str| {
        identity
            .split('|')
            .find_map(|part| part.strip_prefix(name))
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let email = field("email:");
    // 이메일 없이 계정 ID로만 식별되는 공급자(xAI 등)는 계정 ID를 표시 이름으로 쓴다.
    let label = if email.is_empty() { identity.split('|').next().unwrap_or_default().to_owned() } else { email };
    (label, field("org:"))
}

/// 허브 계정은 이 기기 DB에 없으므로 Codex 크레딧 전환을 허브가 보낸 관측(`hub.accounts`의 `credits`)으로 판단한다.
/// `enabled`는 그 계정에 적용할 크레딧 옵트인(허브 정책, 예전 허브면 이 기기 정책)이다. 꺼져 있거나 관측이 없거나 오래됐으면 `None`이다.
fn hub_credit_fallback(gateway: &Gateway, hub_known: Option<&[HubAccount]>, enabled: bool, paid: &PaidPolicy, now: i64) -> Option<i64> {
    if !enabled || gateway.provider != "openai-codex" {
        return None;
    }
    let binding = gateway.hub.as_ref()?;
    let credits = hub_known?.iter().find(|account| account.id == binding.account)?.credits.as_ref()?;
    credits.usable(now, paid.stale_seconds).then_some(paid.api_fresh_ms)
}

/// AAM이 관측한 같은 계정의 사용량 버킷과 배정 포함 여부.
/// 도구별 연결이 여러 개여도 같은 버킷은 최신 관측 하나만 쓰고, 연결 중 하나라도 배정에서 빼면 omp에서도 뺀다.
/// 세 번째 값은 이 gateway 계정이 공급자 수동 배정 계정(`pin`)과 같은 실제 계정인지다.
fn account_view(gateway: &Gateway, accounts: &[Account], pin: Option<&Account>, paid: &PaidPolicy, now: i64) -> (Vec<QuotaBucket>, bool, bool, Option<i64>) {
    let provider = match gateway.provider.as_str() {
        "openai-codex" => "openai",
        "google-antigravity" => "google",
        "xai-oauth" => "xai",
        "zai" => "other",
        other => other,
    };
    let mut rows: Vec<&[QuotaBucket]> = Vec::new();
    let mut enabled = true;
    let mut pinned = false;
    let mut paid_ok = false;
    for account in accounts {
        let same_account = if let Some(subject) = gateway.identity.split('|').find_map(|part| part.strip_prefix("account:")) {
            account.identity_key.as_deref().and_then(|key| key.split('|').find_map(|part| part.strip_prefix("subject:"))) == Some(subject)
        } else {
            account.email.as_deref().is_some_and(|email| email.eq_ignore_ascii_case(&gateway.email))
        };
        if account.provider != provider || !same_account {
            continue;
        }
        let workspace = account
            .identity_key
            .as_deref()
            .and_then(|key| key.split('|').find_map(|part| part.strip_prefix("workspace:")))
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);
        if workspace.is_some_and(|workspace| !gateway.org.is_empty() && workspace != gateway.org) {
            continue;
        }
        enabled &= account.enabled;
        pinned |= pin.is_some_and(|pin| scheduler::same_identity(pin, account));
        // Codex 크레딧(openai)과 Claude 추가 사용량(anthropic)은 단위가 달라 각 공급자에서만 본다.
        paid_ok |= (paid.credits && provider == "openai" && account.credits.as_ref().is_some_and(|credits| credits.usable(now, paid.stale_seconds)))
            || (paid.extra && provider == "anthropic" && account.extra_usage.as_ref().is_some_and(|extra| extra.usable(now, paid.stale_seconds)));
        rows.push(&account.buckets);
    }
    // 같은 계정을 본 다른 행에 더 새로운 관측이 있는데 5시간 창이 없다면(인증된 Claude Ultra·ChatGPT Pro, 플랜 변경) 예전 5시간 한도는 버린다.
    let freshness = if paid.stale_seconds > 0 { paid.stale_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64 } else { 900_000 };
    let mut merged: HashMap<&str, &QuotaBucket> = HashMap::new();
    for bucket in scheduler::without_vanished_short_windows(&rows, now, freshness) {
        if merged.get(bucket.id.as_str()).is_none_or(|current| bucket.observed_at > current.observed_at) {
            merged.insert(bucket.id.as_str(), bucket);
        }
    }
    // 추가 과금 경로는 이 gateway와 같은 계정으로 확인된 연결 중 하나라도 신선한 관측으로 명시할 때만 쓴다.
    let paid_fallback = paid.fresh_ms.filter(|_| paid_ok);
    (merged.into_values().cloned().collect(), enabled, pinned, paid_fallback)
}

#[derive(Clone, Default)]
struct BrokerIdentities {
    oauth: Vec<(String, String)>,
    providers: BTreeSet<String>,
    /// 같은 Ojak 공급자에 중복으로 쌓인 브릿지 로그인 id(최신 하나 제외).
    duplicate_ojak: Vec<u64>,
}

/// broker snapshot에서 공급자와 identityKey만 꺼낸다. 토큰 등 나머지 값은 보관하지 않는다.
fn broker_identities() -> Result<BrokerIdentities, String> {
    let token = broker_token().ok_or("omp 로그인 연결 토큰을 읽지 못했어요. `aam omp-broker connect`를 먼저 실행해 주세요.")?;
    let body = http_get(ports().broker, "/v1/snapshot", &token).map_err(|_| "omp 로그인 연결에 닿지 못했어요.".to_owned())?;
    parse_broker_identities(&body)
}

/// 원격 사용량 조회 없이 broker 로그인 목록의 비밀 없는 계정 정보만 읽는다.
/// 연결 토큰이 없으면 broker를 쓰지 않는 환경이므로 `Ok(None)`, 토큰은 있는데 읽기·해석에 실패하면 고정 문구의 오류다.
/// 오류에는 HTTP 응답·토큰·본문을 넣지 않는다.
pub(crate) fn account_inventory(existing: &[Account]) -> Result<Option<Vec<Account>>, ApiError> {
    let Some(token) = broker_token() else { return Ok(None) };
    let body = http_get(ports().broker, "/v1/snapshot", &token)
        .map_err(|_| ApiError::new("OMP_INVENTORY_UNAVAILABLE", "omp 로그인 목록에 닿지 못했어요."))?;
    aam_adapters::omp_inventory(&body, existing).map(Some)
}

impl Bridge {
    /// Use the same official-CLI refresh owner/budget as inference. Tokens remain in memory.
    pub(crate) fn reset_auth(&self, account: &Account, provider: &'static str) -> Result<crate::reset_provider::Auth, ApiError> {
        let credential = if matches!(account.tool.as_str(), "claude" | "codex") {
            let (native_provider, identity) = native::identity(account)
                .ok_or_else(|| ApiError::new("PROFILE_UNVERIFIED", "공식 CLI의 계정 연결을 확인해 주세요."))?;
            if native_provider != provider { return Err(ApiError::new("ACCOUNT_MISMATCH", "공급자 계정이 일치하지 않아요.")); }
            let source = {
                let mut sources = self.native_sources.lock().unwrap_or_else(|e| e.into_inner());
                if sources.get(&account.id).is_some_and(|old| old.account.identity_key != account.identity_key
                    || old.account.profile_path != account.profile_path || old.account.binary_path != account.binary_path) {
                    sources.remove(&account.id);
                }
                Arc::clone(sources.entry(account.id.clone()).or_insert_with(|| Arc::new(native::Source::new(
                    account.clone(), provider, identity, Arc::downgrade(&self.service), Arc::clone(&self.refresh_budget),
                ).with_log(self.native_log_sink()))))
            };
            source.reset_credential()?
        } else {
            let failure = || ApiError::new("AUTH_REQUIRED", "omp의 해당 구독 계정 로그인을 확인해 주세요.");
            let token = broker_token().ok_or_else(failure)?;
            let select = |body: Value| -> Result<(u64, Value), ApiError> {
                let rows = body["credentials"].as_array().ok_or_else(failure)?;
                let mut found = rows.iter().filter(|row| {
                    let c = &row["credential"];
                    row["provider"].as_str() == Some(provider) && c["type"].as_str() == Some("oauth")
                        && aam_adapters::omp_credential_identity(provider, c["email"].as_str(), c["accountId"].as_str(),
                            c["orgId"].as_str(), c["projectId"].as_str()).as_ref() == account.identity_key.as_ref()
                });
                let row = found.next().ok_or_else(failure)?;
                if found.next().is_some() { return Err(ApiError::new("ACCOUNT_AMBIGUOUS", "같은 계정의 로그인이 여러 개여서 초기화권을 사용하지 않았어요.")); }
                Ok((row["id"].as_u64().ok_or_else(failure)?, row["credential"].clone()))
            };
            let (id, mut credential) = select(http_get(ports().broker, "/v1/snapshot", &token).map_err(|_| failure())?)?;
            if credential["expires"].as_i64().unwrap_or(0) <= now_ms() + 60_000 {
                broker_post(&format!("/v1/credential/{id}/refresh"), &token, "{}").map_err(|_| failure())?;
                credential = select(http_get(ports().broker, "/v1/snapshot", &token).map_err(|_| failure())?)?.1;
            }
            credential
        };
        if credential["expires"].as_i64().unwrap_or(0) <= now_ms() {
            return Err(ApiError::new("AUTH_REQUIRED", "구독 로그인이 만료됐어요. 원래 공급자에서 갱신해 주세요."));
        }
        let access = credential["access"].as_str().filter(|s| !s.is_empty())
            .ok_or_else(|| ApiError::new("AUTH_REQUIRED", "구독 인증을 확인하지 못했어요."))?.to_owned();
        Ok(crate::reset_provider::Auth { provider, access,
            account_id: credential["accountId"].as_str().map(str::to_owned),
            email: credential["email"].as_str().map(str::to_owned),
            org_id: credential["orgId"].as_str().map(str::to_owned) })
    }
}

fn parse_broker_identities(body: &Value) -> Result<BrokerIdentities, String> {
    let rows = body.get("credentials").and_then(Value::as_array)
        .ok_or_else(|| "omp 로그인 연결의 계정 목록 형식을 확인하지 못했어요.".to_owned())?;
    let mut oauth = Vec::new();
    let mut providers = BTreeSet::new();
    for row in rows {
        let Some(provider) = row.get("provider").and_then(Value::as_str).filter(|value| !value.is_empty()) else {
            continue;
        };
        // Ojak 로그인은 공급자 계정 identity가 없는 브릿지 자격 증명이다.
        // identity 유무와 무관하게 기록해야 sync마다 같은 로그인을 추가하지 않는다.
        providers.insert(provider.to_owned());
        let kind = row.pointer("/credential/type").and_then(Value::as_str);
        if kind == Some("oauth") {
            if let Some(identity) = row.get("identityKey").and_then(Value::as_str).filter(|value| !value.is_empty()) {
                oauth.push((provider.to_owned(), identity.to_owned()));
            }
        }
    }
    oauth.sort();
    oauth.dedup();
    Ok(BrokerIdentities { oauth, providers, duplicate_ojak: duplicate_ojak_logins(rows) })
}

/// gateway가 쓸 broker URL과 토큰. 공식 CLI 계정은 서비스의 내부 loopback listener를 가리킨다.
/// 내부 포트를 아직 열지 못했으면 공개 포트로 대신하지 않고 실패한다.
fn gateway_broker(paths: &Paths, gateway: &Gateway) -> Result<(String, String), String> {
    if let Some(binding) = &gateway.hub {
        // 허브 연결은 spawn할 때 다시 읽는다. 연결을 끊었거나 다른 허브로 바꿨으면 이 gateway는 뜨지 않는다.
        read_hub_client(paths).filter(|client| client.url == binding.url && client.device_id == binding.device_id)
            .ok_or("기기 허브 연결 정보가 바뀌었어요.")?;
        if gateway.native_port == 0 {
            return Err("허브 인증 연결 포트가 아직 준비되지 않았어요.".into());
        }
        // gateway는 허브에 직접 가지 않는다. 기기 키와 서비스 토큰은 gateway 프로세스에 주지 않고,
        // 서비스의 내부 listener가 그것들을 붙여 대신 넘긴다(`handle_hub`).
        let token = ensure_secret(&paths.home.join("bridge-native.token"))
            .map_err(|_| "공식 CLI 연결 토큰을 만들지 못했어요.".to_owned())?;
        return Ok((format!("http://127.0.0.1:{}/hub/{}", gateway.native_port, binding.account), token));
    }
    if let Some(id) = &gateway.native_account {
        if gateway.native_port == 0 {
            return Err("공식 CLI 인증 연결 포트가 아직 준비되지 않았어요.".into());
        }
        let token = ensure_secret(&paths.home.join("bridge-native.token"))
            .map_err(|_| "공식 CLI 연결 토큰을 만들지 못했어요.".to_owned())?;
        Ok((format!("http://127.0.0.1:{}/native/{id}", gateway.native_port), token))
    } else {
        Ok((ports().broker_url(), broker_token().ok_or("omp 로그인 연결 토큰을 읽지 못했어요.")?))
    }
}

/// 이번 동기화의 desired와 맞지 않거나 내부 포트가 바뀐 gateway는 멈추고 뺀다.
fn retain_gateways(gateways: &mut Vec<Gateway>, desired: &BTreeMap<(String, String), Origin>, native_port: u16) {
    gateways.retain_mut(|gateway| {
        let keep = desired
            .get(&(gateway.provider.clone(), gateway.identity.clone()))
            .is_some_and(|origin| origin == &Origin::of(gateway))
            && (matches!(Origin::of(gateway), Origin::Broker) || gateway.native_port == native_port);
        if !keep {
            gateway.stop();
        }
        keep
    });
}

/// native probe가 실패했을 때 이미 떠 있는 같은 binding의 gateway를 유지할지.
/// 일시 오류(CLI 바쁨·timeout 등)만 유지하고, 명시 disable·인증 거절·identity·override 충돌은 차단을 유지한다.
fn keep_gateway_on_failure(code: &str, binding_changed: bool, has_gateway: bool) -> bool {
    has_gateway && !binding_changed && native::transient_failure(code)
}

/// omp 실행 파일의 정체: 링크를 따라간 경로·크기·수정 시각. 원본 `omp update`가 파일을 바꾸면 달라진다.
#[derive(Clone, PartialEq, Eq, Debug)]
struct OmpStamp {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

fn omp_stamp() -> Option<OmpStamp> {
    let path = fs::canonicalize(native_omp()?).ok()?;
    let meta = fs::metadata(&path).ok()?;
    Some(OmpStamp { path, len: meta.len(), modified: meta.modified().ok() })
}

/// 이 기기에서 omp 교체를 보고 할 일: (gateway를 다시 띄울지, 지금 값을 기록할지).
/// 처음 보면 기록만 한다. 바뀌었는데 떠 있는 gateway가 없으면 다시 띄울 것도 없으니 기록만 한다.
/// 쓰는 중인 파일로 띄우지 않게, 새 파일이 마지막으로 바뀐 지 `OMP_SETTLE`이 지나야 다시 띄운다.
fn omp_restart_due(seen: Option<&OmpStamp>, current: &OmpStamp, running: bool, now: SystemTime) -> (bool, bool) {
    const OMP_SETTLE: Duration = Duration::from_secs(5);
    match seen {
        None => (false, true),
        Some(seen) if seen == current => (false, false),
        Some(_) if !running => (false, true),
        Some(_) => {
            let settled = current.modified.is_none_or(|modified| now.duration_since(modified).is_ok_and(|age| age >= OMP_SETTLE));
            (settled, false)
        }
    }
}

fn spawn_gateway(paths: &Paths, gateway: &Gateway, providers: &BTreeSet<String>) -> Result<(Child, GatewayJob), String> {
    let omp = native_omp().ok_or("원래 omp 실행 파일 경로를 확인하지 못했어요.")?;
    let (broker_url, broker) = gateway_broker(paths, gateway)?;
    let root = paths.home.join("bridge");
    // 모델 목록 캐시(models.db)는 계정 플랜마다 다르다. 폴더를 같이 쓰면 한 계정(예: free)이 받은 짧은 목록이
    // 같은 공급자의 다른 계정(pro) gateway에도 쓰여 `Unknown model`이 난다. 그래서 gateway 계정마다 따로 둔다.
    let agent = root.join("agent").join(account_key(&gateway.key()));
    let pools = root.join("pools");
    let logs = paths.home.join("logs");
    for dir in [&agent, &pools, &logs] {
        fs::create_dir_all(dir).map_err(|_| "브릿지 작업 폴더를 만들지 못했습니다.".to_owned())?;
    }
    let _ = aam_protocol::secure::restrict_dir(&root);
    // 계정 풀: 이 gateway가 다룰 계정 하나만 보이고 나머지 공급자는 모두 숨긴다.
    let mut pool = serde_json::Map::new();
    for provider in providers.iter().map(String::as_str).chain(ALIASES.iter().flat_map(|(alias, original)| [*alias, *original])) {
        pool.insert(provider.to_owned(), json!([]));
    }
    // API 키 gateway는 omp가 `identityKey: null`인 api_key 자격 증명에 풀 필터를 걸지 않지만, 풀에 키 지문을 넣을 이유도 없다.
    if !gateway.api_credit {
        pool.insert(gateway.provider.clone(), json!([gateway.identity]));
    }
    let pool_path = pools.join(format!("{}.json", gateway.port));
    fs::write(&pool_path, serde_json::to_vec(&Value::Object(pool)).unwrap_or_default())
        .and_then(|_| aam_protocol::secure::restrict_file(&pool_path))
        .map_err(|_| "계정 풀 파일을 쓰지 못했습니다.".to_owned())?;
    let log = open_bounded_log(&logs.join(format!("bridge-gateway-{}.log", gateway.port)))
        .map_err(|_| "gateway 로그 파일을 열지 못했습니다.".to_owned())?;
    let mut command = Command::new(omp);
    // API 키 gateway는 실제 Console 키를 싣는다. 서비스 환경의 인증·엔드포인트 재정의는 고치지 않고 멈춘다(spawn하지 않는다).
    if gateway.api_credit {
        let api = aam_adapters::api_credit::ApiProvider::of(&gateway.provider).ok_or("API 키 gateway의 공급자를 알 수 없어요.")?;
        aam_adapters::check_api_credit_env(api).map_err(|error| format!("{}: {}", error.code, error.message))?;
    }
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("OMP_") || name.starts_with("PI_") {
            command.env_remove(&key);
        }
    }
    command
        .args(["auth-gateway", "serve", &format!("--bind=127.0.0.1:{}", gateway.port)])
        // 사용자 models.yml을 읽으면 anthropic 요청이 다시 브릿지로 돌아오므로 전용 설정 폴더를 쓴다.
        .env("PI_CODING_AGENT_DIR", &agent)
        .env("OMP_AUTH_BROKER_URL", broker_url)
        .env("OMP_AUTH_BROKER_TOKEN", broker)
        .env("OMP_AUTH_BROKER_ACCOUNT_POOL_FILE", &pool_path)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|_| "gateway 로그를 준비하지 못했습니다.".to_owned())?)
        .stderr(log);
    let failed = |_| format!("포트 {} gateway를 시작하지 못했습니다.", gateway.port);
    // 창 없는 서비스가 콘솔 프로그램을 띄우면 Windows는 새 콘솔 창을 연다. 출력은 로그 파일로 가므로 창을 만들지 않는다.
    #[cfg(windows)]
    return aam_protocol::spawn_in_job(&mut command, true, true, false).map_err(failed);
    #[cfg(unix)]
    return command.spawn().map(|child| (child, ())).map_err(failed);
}

/// gateway identity의 안정적인 비식별 별칭. 이메일·조직 ID를 로그에 남기지 않기 위함이다.
pub(crate) fn account_key(identity: &str) -> String {
    let digest = Sha256::digest(identity.as_bytes());
    digest.iter().take(ACCOUNT_KEY_HEX / 2).fold(String::new(), |mut out, byte| {
        out.push_str(&format!("{byte:02x}"));
        out
    })
}

fn identity_from_key(key: &str) -> &str {
    key.split_once('|').map(|(_, identity)| identity).unwrap_or(key)
}

fn bounded_text(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

/// 로그 칸을 깨는 문자와 이메일로 읽힐 문자를 빼고 길이를 제한한다.
pub(crate) fn sanitize_log_model(model: &str) -> String {
    let mut out = String::new();
    for ch in model.chars() {
        if out.len() >= LOG_MODEL_LIMIT {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '/' | '-') {
            out.push(ch);
        }
    }
    if out.is_empty() { "-".into() } else { out }
}

fn sanitize_log_token(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if out.len() >= 32 {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        }
    }
    if out.is_empty() { "-".into() } else { out }
}

/// `<ms> <provider>/<model> session=<id> turn=<bool> tools=<n> -> <accountKey> [reserve-fallback] [api-credit]`
/// 계정 칸은 identity sha256의 앞 12 hex다(API 키 계정은 `apikey:<12hex>` identity의 sha256). 끝 표식은 이 순서로만 붙는다.
/// `api-credit`: 이 요청을 구독이 아니라 Console API 키(월 API 크레딧)로 보냈다. 데스크톱 파서와 함께 바꾼다.
pub(crate) fn format_usage_line(
    at: i64,
    provider: &str,
    model: &str,
    session: &str,
    turn: bool,
    tools: usize,
    account_key: &str,
    reserve_fallback: bool,
    api_credit: bool,
) -> String {
    format!(
        "{at} {provider}/{} session={} turn={turn} tools={tools} -> {account_key}{}{}",
        sanitize_log_model(model),
        sanitize_log_token(session),
        if reserve_fallback { " reserve-fallback" } else { "" },
        if api_credit { " api-credit" } else { "" }
    )
}

/// 위 형식의 한 줄을 (시각, 공급자, 모델, 계정 별칭, 세션, 대화 요청 여부)로 나눈다.
/// 실제 파서는 데스크톱(`apps/desktop/src-tauri/src/main.rs`)에 있고, 이것은 쓰기 형식과 맞는지 확인하는 테스트용이다.
#[cfg(test)]
fn parse_usage_line(line: &str) -> Option<(i64, &str, &str, &str, &str, bool)> {
    let mut parts = line.split(' ').filter(|part| !part.is_empty());
    let at = parts.next()?.parse::<i64>().ok()?;
    let (provider, model) = parts.next()?.split_once('/')?;
    let mut session = "-";
    let mut turn = false;
    let mut key = None;
    let mut after_arrow = false;
    for part in parts {
        if after_arrow {
            key = Some(part);
            break;
        }
        if let Some(value) = part.strip_prefix("session=") {
            session = value;
        } else if let Some(value) = part.strip_prefix("turn=") {
            turn = value == "true";
        } else if part == "->" {
            after_arrow = true;
        }
    }
    let account = key?;
    if provider.is_empty() || model.is_empty() || account.is_empty() || account.contains('@') {
        return None;
    }
    Some((at, provider, model, account, session, turn))
}

/// 이전 서비스가 저장한 대화별 계정 고정과 아직 끝나지 않은 차단. 읽지 못하면 빈 상태로 시작한다.
fn restored_state(service: &Service, now: i64) -> State {
    let (mut sessions, blocks, saved_gateways) = service
        .lock()
        .and_then(|store| {
            Ok((
                crate::store::bridge_sessions::<Sticky>(&store.connection)?.into_iter().collect::<HashMap<_, _>>(),
                metadata::<Vec<Block>>(&store.connection, BLOCKS_KEY)?.unwrap_or_default(),
                metadata::<Vec<GatewayRecord>>(&store.connection, GATEWAYS_KEY).ok().flatten().unwrap_or_default(),
            ))
        })
        .unwrap_or_default();
    let saved_sessions = sessions.clone();
    retain_sessions(&mut sessions, now);
    let saved_blocks = blocks.clone();
    let blocks = blocks.into_iter().filter(|block| block.until > now).collect();
    let gateways = saved_gateways.iter().cloned().filter_map(GatewayRecord::adopt).collect();
    State { sessions, blocks, gateways, saved_sessions, saved_blocks, saved_gateways, ..State::default() }
}

fn retain_sessions(sessions: &mut HashMap<String, Sticky>, now: i64) {
    sessions.retain(|_, sticky| now.saturating_sub(sticky.last_used) < 24 * 60 * 60_000);
    if sessions.len() <= MAX_STICKY_SESSIONS {
        return;
    }
    let mut ranked: Vec<(String, i64)> = sessions.iter().map(|(id, sticky)| (id.clone(), sticky.last_used)).collect();
    ranked.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)));
    let drop_count = ranked.len() - MAX_STICKY_SESSIONS;
    for (id, _) in ranked.into_iter().take(drop_count) {
        sessions.remove(&id);
    }
}

fn rotate_log(path: &Path) {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink() && meta.len() > LOG_ROTATE_BYTES) {
        let _ = fs::rename(path, path.with_extension("log.1"));
    }
}

/// gateway stdout/stderr. 0600으로 만들고 bridge.log와 같이 크기를 제한한다. symlink는 열지 않는다.
fn open_bounded_log(path: &Path) -> io::Result<fs::File> {
    if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "symlink"));
    }
    rotate_log(path);
    let file = aam_protocol::secure::private_options(fs::OpenOptions::new().create(true).append(true)).open(path)?;
    aam_protocol::secure::restrict_file(path)?;
    Ok(file)
}

// ───────────────────────────── HTTP 도우미 ─────────────────────────────

struct Request {
    method: String,
    /// 경로만(쿼리 제외). 라우팅은 이것으로 한다.
    path: String,
    /// `?` 뒤의 쿼리 문자열(없으면 빈 문자열). native broker의 `wait=` 같은 매개변수가 여기 있다.
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}
impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }
}

/// `encodeURIComponent`로 보낸 헤더 값을 되돌린다. 깨진 escape나 UTF-8이 아니면 `None`이다(추정하지 않는다).
fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn head_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n").map(|index| index + 4)
}

/// 남은 전체 시간만큼만 다음 read를 기다리게 한다. read마다 timeout을 새로 주면 조금씩 흘리는 연결이 마감을 무력화한다.
fn arm_read(stream: &TcpStream, deadline: Instant) -> Result<(), String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("요청을 받는 제한 시간이 지났습니다.".into());
    }
    stream.set_read_timeout(Some(left)).map_err(|_| "요청을 읽지 못했습니다.".to_owned())
}

/// 요청 줄과 헤더만 읽는다. 헤더 뒤에 딸려 온 본문 바이트는 그대로 돌려준다. `deadline`은 헤더를 다 받기까지의 전체 마감이다.
fn read_head(stream: &mut TcpStream, deadline: Instant) -> Result<(Request, Vec<u8>), String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let end = loop {
        if let Some(end) = head_end(&buffer) {
            break end;
        }
        if buffer.len() > MAX_HEAD {
            return Err("요청 헤더가 너무 큽니다.".into());
        }
        arm_read(stream, deadline)?;
        let read = stream.read(&mut chunk).map_err(|_| "요청을 읽지 못했습니다.".to_owned())?;
        if read == 0 {
            return Err("요청이 끝나기 전에 연결이 닫혔습니다.".into());
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    if end > MAX_HEAD {
        return Err("요청 헤더가 너무 큽니다.".into());
    }
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_owned();
    let target = first.next().unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let (path, query) = (path.to_owned(), query.to_owned());
    // 헤더 값의 제어 문자는 upstream 요청에 줄을 끼워 넣을 수 있으므로 여기서 제거한다.
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().chars().filter(|c| !c.is_control()).collect()))
        .collect();
    let rest = buffer[end..].to_vec();
    Ok((Request { method, path, query, headers, body: Vec::new() }, rest))
}

/// 헤더가 선언한 본문 길이. 본문을 읽기 전에 형식과 상한만 검사한다.
fn declared_length(request: &Request) -> Result<usize, String> {
    if request.header("transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked")) {
        return Err("chunked 요청 본문은 지원하지 않습니다.".into());
    }
    let length: usize = request.header("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
    if length > MAX_BODY {
        return Err("요청 본문이 너무 큽니다.".into());
    }
    Ok(length)
}

/// 인증이 끝난 뒤 본문을 읽는다. `deadline`은 본문을 다 받기까지의 전체 마감이다(요청 수신 전체와 같은 시각).
fn read_body(stream: &mut TcpStream, request: Request, mut body: Vec<u8>, deadline: Instant) -> Result<Request, String> {
    let length = declared_length(&request)?;
    let mut chunk = [0u8; 16 * 1024];
    body.reserve(length.saturating_sub(body.len()));
    while body.len() < length {
        arm_read(stream, deadline)?;
        let read = stream.read(&mut chunk).map_err(|_| "요청 본문을 읽지 못했습니다.".to_owned())?;
        if read == 0 {
            return Err("요청 본문이 끝나기 전에 연결이 닫혔습니다.".into());
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(length);
    Ok(Request { body, ..request })
}

fn respond_not_submitted(client: &mut TcpStream, message: &str) {
    respond(client, 503, &json!({ "error": {
        "type": "admission_stopped", "code": "BRIDGE_ADMISSION_STOPPED",
        "message": message, "submitted": false
    }}));
}

fn respond_execution_unknown(client: &mut TcpStream) {
    respond(client, 502, &json!({ "error": {
        "type": "execution_unknown", "code": "BRIDGE_EXECUTION_UNKNOWN",
        "message": "요청 전달 결과를 확인할 수 없어 자동으로 다시 보내지 않았어요.",
        "submitted": true
    }}));
}

/// 오류 봉투를 입혀 응답 하나를 한 번에 쓴다. 닫지는 않는다.
fn write_response(stream: &mut TcpStream, status: u16, body: &Value) {
    // pi-native decodes error.message/type. A flat string makes omp print the
    // entire JSON envelope instead of the actionable message.
    let text = if let Some(message) = body.get("error").and_then(Value::as_str) {
        let kind = match status {
            401 => "authentication_error",
            403 => "permission_error",
            409 => "configuration_error",
            429 => "rate_limit_error",
            400..=499 => "invalid_request_error",
            _ => "upstream_error",
        };
        let mut error = json!({"type":kind, "message":message});
        if let Some(code) = body.get("code") { error["code"] = code.clone(); }
        json!({"error":error}).to_string()
    } else {
        body.to_string()
    };
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        409 => "Conflict",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        404 => "Not Found",
        _ => "Service Unavailable",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

/// 응답하고 연결을 닫는다(읽지 않은 요청 바이트가 있어도 응답이 살아남도록 `finish`).
fn respond(stream: &mut TcpStream, status: u16, body: &Value) {
    write_response(stream, status, body);
    finish(stream);
}

/// 응답을 다 쓴 뒤 연결을 닫는다. 읽지 않은 요청 바이트가 남은 채 소켓을 닫으면 OS가 RST를 보내고, 상대는 이미 받은 응답까지 잃어
/// `ECONNRESET`을 본다(본문을 읽기 전에 하는 거절은 모두 이 경우다). 그래서 쓰기 쪽만 닫아 응답 끝(FIN)을 알리고,
/// 상대가 닫거나 `CLOSE_DRAIN_*` 한도에 닿을 때까지 들어오는 바이트를 버린다. 버리기만 하며 할당하지 않고 해석하지 않는다.
/// 한도가 유한하므로 느리거나 악의적인 상대도 이 연결 스레드를 `CLOSE_DRAIN_DEADLINE` 넘게 잡지 못한다.
fn finish(stream: &mut TcpStream) {
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Write);
    drain(stream);
}

/// 상대가 닫거나(EOF) 오류·`CLOSE_DRAIN_DEADLINE`·`CLOSE_DRAIN_MAX` 바이트·`CLOSE_DRAIN_IDLE` 동안 무소식 중 먼저 오는 것까지 읽어 버린다.
fn drain(stream: &mut TcpStream) {
    let deadline = Instant::now() + CLOSE_DRAIN_DEADLINE;
    let mut chunk = [0u8; 32 * 1024];
    let mut total = 0usize;
    while total < CLOSE_DRAIN_MAX {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left.min(CLOSE_DRAIN_IDLE))).is_err() {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => total += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
}

/// 후보 한 개가 지금 요청을 못 받는 이유. 선택(`choose`)이 후보를 거르는 조건과 같은 순서로 판정한다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cause {
    /// 배정에서 뺀 계정. 쓸 수 없으므로 "한도를 다 썼다"는 판단에 넣지 않는다.
    Disabled,
    /// gateway가 꺼졌거나 최근 연결에 실패했다. 한도가 아니므로 재시도 시각을 단정하지 않는다.
    Down,
    /// `until`까지 기다려야 한다. `quota`: 사용량 한도(참) / 요청 속도 제한(거짓).
    /// `known`: 공급자가 알려 준 시각(참) / Ojak의 추정(거짓. 리셋 시각 없이 한도 응답을 받아 건 기본 대기 포함).
    Wait { until: i64, quota: bool, known: bool },
    /// 못 받을 이유가 없다(이 요청에서 이미 시도한 계정 등).
    Ready,
}

impl Cause {
    /// 로그의 원인 코드. 데스크톱은 읽지 않고 사람이 사고를 맞춰 볼 때 쓴다.
    fn code(self) -> &'static str {
        match self {
            Cause::Disabled => "disabled",
            Cause::Down => "down",
            Cause::Wait { quota: true, known: true, .. } => "quota",
            Cause::Wait { quota: true, known: false, .. } => "cooldown",
            Cause::Wait { quota: false, .. } => "rate",
            Cause::Ready => "ready",
        }
    }
}

/// 모든 후보가 기다려야 할 때 가장 먼저 풀리는 시각과 그 시각의 성격.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Recovery {
    pub at: i64,
    /// `at`이 공급자가 알려 준 리셋 시각이면 참, Ojak의 추정이면 거짓.
    pub known: bool,
    /// 기다리는 후보가 전부 사용량 한도 때문이면 참. 요청 속도 제한이 섞였으면 거짓.
    pub all_quota: bool,
}

/// 후보 한 개의 지금 상태. 관측한 한도 소진과 브릿지가 받은 한도 응답(`blocks`)을 함께 본다.
fn classify(candidate: &Candidate, scope: Option<&str>, model: &str, blocks: &[Block], now: i64) -> Cause {
    if !candidate.enabled {
        return Cause::Disabled;
    }
    if !candidate.healthy {
        return Cause::Down;
    }
    let observed = candidate
        .buckets
        .iter()
        .filter(|bucket| scheduler::applies(bucket, model) && exhausted(bucket, now))
        .map(|bucket| match bucket.resets_at {
            Some(reset) => (reset, true),
            None => (now + QUOTA_BLOCK_MS, false),
        })
        .map(|(until, known)| Cause::Wait { until, quota: true, known });
    let responded = blocks
        .iter()
        .filter(|block| block.key == candidate.key && block.until > now && scope_applies(block.scope.as_deref(), scope, model))
        .map(|block| Cause::Wait { until: block.until, quota: block.quota, known: !block.estimate });
    // 후보는 모든 대기가 끝나야 쓸 수 있으므로 가장 늦은 것이 결정한다. 같은 시각이면 공급자가 알려 준 쪽을 쓴다.
    observed
        .chain(responded)
        .max_by_key(|cause| match cause {
            Cause::Wait { until, known, .. } => (*until, *known),
            _ => (i64::MIN, false),
        })
        .unwrap_or(Cause::Ready)
}

/// 후보마다 (로그용 계정 별칭, 원인). 별칭은 identity sha256 앞 12 hex라 이메일이 나오지 않는다.
pub(crate) fn classify_all(candidates: &[Candidate], provider: &str, model: &str, blocks: &[Block], now: i64) -> Vec<(String, Cause)> {
    let scope = block_scope(provider, model);
    // API 크레딧 키는 구독 후보가 아니다. 대기 시각·"한도를 다 썼다" 안내는 구독 후보만으로 정한다(버킷 없는 키가 `Ready`로 분류돼 안내를 지우지 않게).
    candidates
        .iter()
        .filter(|candidate| !candidate.api_credit)
        .map(|candidate| (account_key(identity_from_key(&candidate.key)), classify(candidate, scope.as_deref(), model, blocks, now)))
        .collect()
}

/// 쓸 수 있는 후보가 전부 기다리는 중이면 가장 먼저 풀리는 시각. 장애·시도 안 한 후보 등 한도가 아닌 이유로 막힌 후보가
/// 있으면 `None`이라 호출자가 "한도를 다 썼다"고 말하지 않는다. 배정에서 뺀 계정은 어차피 못 쓰므로 세지 않는다.
pub(crate) fn summarize(causes: &[(String, Cause)]) -> Option<Recovery> {
    let mut earliest: Option<(i64, bool)> = None;
    let mut all_quota = true;
    for (_, cause) in causes {
        match cause {
            Cause::Disabled => {}
            Cause::Down | Cause::Ready => return None,
            Cause::Wait { until, quota, known } => {
                all_quota &= quota;
                // 같은 시각이면 공급자가 알려 준 쪽을 앞세운다.
                if earliest.is_none_or(|(at, was_known)| (*until, !*known) < (at, !was_known)) {
                    earliest = Some((*until, *known));
                }
            }
        }
    }
    earliest.map(|(at, known)| Recovery { at, known, all_quota })
}

/// 모든 후보가 한도 때문에 막혔으면 가장 먼저 풀리는 시각과 그 성격. 요청 경로는 로그에 원인도 남기려고
/// `classify_all`과 `summarize`를 직접 부르고, 이 함수는 둘을 합친 형태로 테스트가 쓴다.
#[cfg(test)]
pub(crate) fn quota_reset(candidates: &[Candidate], provider: &str, model: &str, blocks: &[Block], now: i64) -> Option<Recovery> {
    summarize(&classify_all(candidates, provider, model, blocks, now))
}

/// 시각을 로그에 남길 때 쓰는 꼬리표. 공급자가 알려 준 시각인지 Ojak의 추정인지.
fn reset_kind(known: bool) -> &'static str {
    if known { "provider" } else { "estimate" }
}

/// 모든 후보가 못 받아 요청을 거절한 한 줄. 데스크톱 사용량 파서는 `->`가 없는 이 줄을 건너뛴다.
/// `<ms> <provider>/<model> session=<tail> outcome=rejected reset=<ms>:<provider|estimate>|- causes=<alias>:<code>[:<until>],…`
pub(crate) fn format_reject_line(at: i64, provider: &str, model: &str, session: &str, causes: &[(String, Cause)], reset: Option<&Recovery>) -> String {
    let reset = reset.map_or_else(|| "-".to_owned(), |recovery| format!("{}:{}", recovery.at, reset_kind(recovery.known)));
    let causes = causes
        .iter()
        .map(|(alias, cause)| match cause {
            Cause::Wait { until, .. } => format!("{alias}:{}:{until}", cause.code()),
            _ => format!("{alias}:{}", cause.code()),
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{at} {provider}/{} session={} outcome=rejected reset={reset} causes={}",
        sanitize_log_model(model),
        sanitize_log_token(session),
        if causes.is_empty() { "-" } else { causes.as_str() }
    )
}

/// 연결 예산 초과 한 줄. 데스크톱 사용량 파서는 `outcome=`가 있는 줄을 건너뛰고, 차단·거절 집계(`blocked`/`rejected`)에도 들어가지 않는다.
/// `<ms> bridge/overload session=- outcome=overload scope=<public|native> class=<connection|model|queue|queue_timeout|payload|poll|resource> active=<n> limit=<n> suppressed=<n>`
/// `class=resource`는 시스템 commit 압박으로 새 모델 요청을 거절한 것이며 `active`는 그 시점 commit 여유, `limit`는 압박 진입 기준이고 둘 다 MiB다.
fn format_overload_line(at: i64, overload: admission::Overload, suppressed: u64) -> String {
    format!(
        "{at} bridge/overload session=- outcome=overload scope={} class={} active={} limit={} suppressed={suppressed}",
        overload.scope.name(),
        overload.class,
        overload.active,
        overload.limit
    )
}

/// native snapshot 쿼리의 `wait=`(ms). 없거나 해석하지 못하면 0이고 0이면 즉시 응답하는 짧은 요청이다.
fn wait_ms(query: &str) -> u64 {
    query.split('&').find_map(|value| value.strip_prefix("wait=")).and_then(|value| value.parse().ok()).unwrap_or(0)
}

/// 한도 응답을 받아 계정을 막은 한 줄. 사용량 파서는 건너뛴다.
/// `<ms> <provider>/<model> session=<tail> outcome=blocked account=<alias> kind=<quota|rate> scope=<scope|-> until=<ms>:<provider|estimate> code=<code|-> capacity=<yes|no> retry=<ms|->`
/// `code`는 응답 본문에서 찾은 고정 분류어(`limit_code`)뿐이고 본문 원문은 넣지 않는다. `capacity`는 본문에 수용량 문구("at capacity")가
/// 있었는지로 `code`와 따로 남긴다(Codex는 `turn_rate_limit_exceeded`와 "at capacity"를 한 응답에 함께 보낸다). 둘 다 공급자가 준 신호일 뿐
/// 계정 과사용의 증명이 아니다. `retry`는 응답이 알려 준 대기(ms)다.
#[allow(clippy::too_many_arguments)]
pub(crate) fn format_block_line(
    at: i64,
    provider: &str,
    model: &str,
    session: &str,
    alias: &str,
    quota: bool,
    scope: Option<&str>,
    until: i64,
    estimate: bool,
    code: Option<&str>,
    capacity: bool,
    retry_ms: Option<i64>,
) -> String {
    format!(
        "{at} {provider}/{} session={} outcome=blocked account={alias} kind={} scope={} until={until}:{} code={} capacity={} retry={}",
        sanitize_log_model(model),
        sanitize_log_token(session),
        if quota { "quota" } else { "rate" },
        scope.map_or_else(|| "-".to_owned(), sanitize_log_token),
        reset_kind(!estimate),
        code.unwrap_or("-"),
        if capacity { "yes" } else { "no" },
        retry_ms.map_or_else(|| "-".to_owned(), |ms| ms.to_string())
    )
}

/// 한도 응답 본문의 오류 코드 분류어(고정 목록). 앞에서부터 먼저 맞는 것 하나. 모르면 `None`. 수용량 문구는 `capacity_signal`이 따로 본다.
fn limit_code(body: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        ("turn_rate_limit", "turn_rate_limit"),
        ("usage_limit", "usage_limit"),
        ("usage limit", "usage_limit"),
        ("quota", "quota"),
        ("rate_limit", "rate_limit"),
        ("rate limit", "rate_limit"),
    ]
    .iter()
    .find(|(marker, _)| text.contains(marker))
    .map(|(_, code)| *code)
}

/// 한도 응답 본문에 공급자의 수용량 문구가 있는지. `limit_code`와 함께 있어도 버리지 않는다.
fn capacity_signal(body: &[u8]) -> bool {
    String::from_utf8_lossy(body).to_ascii_lowercase().contains("at capacity")
}

/// 지역 시각의 월·일·시·분. 메시지에 "몇 시부터"를 적을 때만 쓴다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Clock {
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

fn local_clock(ms: i64) -> Option<Clock> {
    let secs = ms.div_euclid(1000) as libc::time_t;
    // SAFETY: `tm`은 0으로 채운 순수 정수 구조체이고, 두 함수 모두 스레드 안전한 변환 함수(`localtime_r`/`localtime_s`)다.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    #[cfg(unix)]
    let ok = !unsafe { libc::localtime_r(&secs, &mut tm) }.is_null();
    #[cfg(windows)]
    let ok = unsafe { libc::localtime_s(&mut tm, &secs) } == 0;
    ok.then(|| Clock { month: (tm.tm_mon + 1) as u32, day: tm.tm_mday as u32, hour: tm.tm_hour as u32, minute: tm.tm_min as u32 })
}

/// 남은 시간을 사람이 읽는 말로. 정확히 아는 값이 아니므로 "약"을 붙인다.
fn wait_phrase(ms: i64) -> String {
    let ms = ms.max(0);
    if ms < 60_000 {
        format!("약 {}초", (ms + 999) / 1000)
    } else if ms < 120 * 60_000 {
        format!("약 {}분", (ms + 59_999) / 60_000)
    } else {
        format!("약 {}시간", (ms + 3_599_999) / 3_600_000)
    }
}

fn provider_label(provider: &str) -> &str {
    match provider {
        "anthropic" => "Claude",
        "openai-codex" => "Codex",
        "google-antigravity" => "Antigravity",
        "xai-oauth" => "Grok",
        "zai" => "Z.AI",
        other => other,
    }
}

/// omp가 429를 사용량 한도로 분류하려면 본문에 한도 문구가 있어야 한다(omp의 `usage.?limit` 판별).
/// 사용자가 읽는 한국어 문장 끝에 이 영어 꼬리표를 붙인다.
const OMP_LIMIT_TAG: &str = "(usage limit reached)";

/// 429 본문 메시지. 아는 것만 말한다: 공급자가 알려 준 시각이면 그 시각, Ojak의 추정이면 추정이라고 밝힌다.
/// `alternatives`는 지금 gateway가 떠 있는 다른 공급자의 Ojak 공급자 ID다(없는 공급자는 넣지 않는다).
pub(crate) fn quota_message(
    provider: &str,
    model: &str,
    recovery: &Recovery,
    now: i64,
    alternatives: &[&str],
    clock: impl Fn(i64) -> Option<Clock>,
) -> String {
    let label = provider_label(provider);
    let model = sanitize_log_model(model);
    let wait = wait_phrase(recovery.at - now);
    let hint = if alternatives.is_empty() {
        "지금은 /model로 다른 모델을 골라 보세요.".to_owned()
    } else {
        format!("지금은 /model로 다른 모델을 고르거나 {} 같은 다른 공급자를 써 보세요.", alternatives.join(", "))
    };
    if !recovery.all_quota {
        // 요청 속도 제한이 섞였으면 사용량 한도로 분류되지 않게 태그를 붙이지 않는다. omp가 짧은 Retry-After만큼 기다린다.
        return format!("Ojak: 쓸 수 있는 {label} 계정이 모두 한도나 요청 제한 때문에 잠시 쉬고 있어요. {wait} 뒤 다시 확인해 볼게요. {hint}");
    }
    if !recovery.known {
        return format!(
            "Ojak: 쓸 수 있는 {label} 계정이 모두 {model} 한도를 다 쓴 것 같아요. 리셋 시각을 몰라서 {wait} 뒤 다시 확인해 볼게요. {hint} {OMP_LIMIT_TAG}"
        );
    }
    let when = match (clock(recovery.at), clock(now)) {
        (Some(at), Some(today)) if (at.month, at.day) == (today.month, today.day) => format!("{:02}:{:02}부터", at.hour, at.minute),
        (Some(at), Some(_)) => format!("{}월 {}일 {:02}:{:02}부터", at.month, at.day, at.hour, at.minute),
        _ => format!("{wait} 뒤부터"),
    };
    format!("Ojak: 쓸 수 있는 {label} 계정이 모두 {model} 한도를 다 썼어요. {when} 다시 쓸 수 있어요. {hint} {OMP_LIMIT_TAG}")
}

/// omp가 사용량 한도로 분류하도록 429와 재시도 시각을 돌려준다. 503을 주면 일시 장애로 보고 재시도를 반복한다.
/// `Retry-After`는 아는 시각까지의 초다. 추정이어도 그 이상으로 늘리지 않는다.
fn respond_quota(stream: &mut TcpStream, provider: &str, model: &str, recovery: &Recovery, alternatives: &[&str], now: i64) {
    let seconds = ((recovery.at - now).max(0) + 999) / 1000;
    let body = json!({
        "error": {
            "type": "rate_limit_error",
            "message": quota_message(provider, model, recovery, now, alternatives, local_clock),
        }
    })
    .to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nRetry-After: {seconds}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    finish(stream);
}

#[derive(Debug)]
enum ForwardFailure {
    NotSent,
    Unknown,
}

fn forward(port: u16, token: &str, request: &Request, body: &[u8]) -> Result<TcpStream, ForwardFailure> {
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2))
        .map_err(|_| ForwardFailure::NotSent)?;
    // gateway가 멈춰도 이 연결의 스레드가 무기한 잠기지 않게 한다. 스트리밍 응답은 토큰 사이 간격 기준이다.
    stream.set_read_timeout(Some(UPSTREAM_READ_TIMEOUT)).map_err(|_| ForwardFailure::NotSent)?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT)).map_err(|_| ForwardFailure::NotSent)?;
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\nConnection: close\r\n",
        request.method,
        request.path,
        body.len()
    );
    for (key, value) in &request.headers {
        let lower = key.to_ascii_lowercase();
        if lower == "content-type" || lower == "accept" || lower.starts_with("x-omp-") || lower == "user-agent" {
            head.push_str(&format!("{key}: {value}\r\n"));
        }
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).map_err(|_| ForwardFailure::Unknown)?;
    stream.write_all(body).map_err(|_| ForwardFailure::Unknown)?;
    Ok(stream)
}

/// 받은 chunked 본문에서 끝까지 도착한 chunk의 데이터만 이어 붙인다. chunk extension(`;name=value`)은 무시하고,
/// 크기 줄이나 데이터가 아직 덜 왔으면 거기서 멈춘다(덜 온 데이터를 이벤트로 보지 않는다).
fn complete_chunks(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = raw.windows(2).position(|window| window == b"\r\n") {
        let size_text = String::from_utf8_lossy(&raw[..line_end]);
        let Ok(size) = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16) else { break };
        let rest = &raw[line_end + 2..];
        if size == 0 || rest.len() < size + 2 {
            break;
        }
        out.extend_from_slice(&rest[..size]);
        raw = &rest[size + 2..];
    }
    out
}

/// pi-native의 빈 start는 공급자 요청 결과 전에 생성되며, 최종 한도 오류 앞에도 전송된다.
/// 내용·사용량이 없다고 확인한 canonical start만 건너뛴다. 알 수 없는 형태는 재전송하지 않는다.
fn empty_start(line: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Start<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        partial: Partial,
    }
    #[derive(serde::Deserialize)]
    struct Partial {
        content: [serde::de::IgnoredAny; 0],
        usage: Usage,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Usage {
        input: u64,
        output: u64,
        cache_read: u64,
        cache_write: u64,
        total_tokens: u64,
    }
    let Some(data) = line.strip_prefix(b"data:") else { return false };
    let Ok(event) = serde_json::from_slice::<Start>(data) else { return false };
    let usage = event.partial.usage;
    // 고정 길이 0 배열로 content가 비었는지 검사하므로 JSON 트리를 할당하지 않는다.
    let _ = event.partial.content;
    event.kind == "start" && usage.input == 0 && usage.output == 0 && usage.cache_read == 0 && usage.cache_write == 0 && usage.total_tokens == 0
}

/// 주석과 검증된 빈 start를 제외한 첫 완성 프레임. 뒤따르는 프레임은 판정에 섞지 않는다.
fn first_event_frame(body: &[u8]) -> Option<&[u8]> {
    let mut start = 0;
    let mut end = 0;
    let mut payload = None;
    let mut multiple_lines = false;
    for line in body.split_inclusive(|byte| *byte == b'\n') {
        end += line.len();
        let line = line.strip_suffix(b"\n")?;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            if let Some(data) = payload {
                if multiple_lines || !empty_start(data) {
                    return Some(&body[start..end]);
                }
            }
            start = end;
            payload = None;
            multiple_lines = false;
        } else if !line.starts_with(b":") {
            multiple_lines |= payload.is_some();
            payload = Some(line);
        }
    }
    None
}

fn error_event(frame: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    struct Event<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
    }
    frame.split(|byte| *byte == b'\n').any(|line| {
        line.strip_prefix(b"event:").is_some_and(|name| name.trim_ascii() == b"error")
            || line.strip_prefix(b"data:").and_then(|data| serde_json::from_slice::<Event>(data).ok()).is_some_and(|event| event.kind == "error")
    })
}

/// 응답 머리의 `Transfer-Encoding`에 따라 chunk 틀을 걷어 낸 실제 본문. 판정용이며 전달할 원본 바이트는 바꾸지 않는다.
fn peek_body(head: &[u8], raw: &[u8]) -> Vec<u8> {
    if api_key::UsageScanner::is_chunked(head) { complete_chunks(raw) } else { raw.to_vec() }
}

/// 첫 확정 이벤트까지 읽는다. 준비 이벤트만 받았으면 아직 한도 거절 여부를 모른다.
fn first_event_ready(head: &[u8], raw: &[u8]) -> bool {
    first_event_frame(&peek_body(head, raw)).is_some()
}

/// 응답 헤더와 첫 확정 이벤트까지 읽는다. 명시적인 한도 거절만 다른 계정으로 다시 보낸다.
fn peek_response(stream: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    let end = loop {
        if let Some(end) = head_end(&buffer) {
            break end;
        }
        if buffer.len() > MAX_HEAD {
            return Err(io::Error::other("upstream head too large"));
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Err(io::Error::other("upstream closed"));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let mut peek = buffer.split_off(end);
    while !first_event_ready(&buffer, &peek) && peek.len() < PEEK_LIMIT {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        peek.extend_from_slice(&chunk[..read]);
    }
    Ok((buffer, peek))
}

/// 한도 응답 판정 결과. `quota`가 참이면 사용량 한도(모델 범위로 오래 막음), 거짓이면 일시적 속도 제한.
/// `retry_ms`는 응답이 알려 준 재시도 대기(ms).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Limit {
    pub quota: bool,
    pub retry_ms: Option<i64>,
}

/// 재시도 대기가 이보다 길면 속도 제한이 아니라 주간·모델 한도 소진으로 본다.
const LONG_RETRY_MS: i64 = 60 * 60_000;

/// 응답 헤더 `Retry-After`(초)나 본문의 `retry-after-ms=`/`"retry-after-ms":` 표기에서 재시도 대기(ms)를 읽는다.
fn retry_hint(head: &str, text: &str) -> Option<i64> {
    let header = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        match name.trim().to_ascii_lowercase().as_str() {
            "retry-after-ms" => value.trim().parse::<i64>().ok(),
            "retry-after" => value.trim().parse::<i64>().ok().map(|seconds| seconds.saturating_mul(1000)),
            _ => None,
        }
    });
    let body = text.find("retry-after-ms").and_then(|index| {
        let digits: String = text[index + "retry-after-ms".len()..]
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse::<i64>().ok()
    });
    header.or(body).filter(|ms| *ms > 0)
}

/// 한도 응답이면 `Some`. 상태 코드가 429이거나, 오류 응답(스트림 오류 이벤트 포함)에 사용량·속도 제한 문구가 있을 때.
/// Anthropic은 주간·모델 한도 소진도 `rate_limit_error`로 보내고 긴 재시도 대기로만 구분되므로 대기 길이로 판별한다.
fn limit_signal(head: &[u8], peek: &[u8]) -> Option<Limit> {
    let head = String::from_utf8_lossy(head);
    let status: u16 = head.split(' ').nth(1).and_then(|code| code.parse().ok()).unwrap_or(0);
    let frame = if status >= 400 { peek } else { first_event_frame(peek)? };
    let text = String::from_utf8_lossy(frame).to_ascii_lowercase();
    // Ojak 자신의 연결·인증 포화 응답은 공급자 한도가 아니다. 계정을 막거나 한도 소진으로 기록하지 않는다.
    if ["bridge_busy", "bridge_queue_timeout", "auth_broker_busy", "auth_refresh_"].iter().any(|code| text.contains(code)) {
        return None;
    }
    let usage = ["usage_limit", "usage limit", "quota", "limit has been reached", "hit your limit", "limit reached"]
        .iter()
        .any(|marker| text.contains(marker));
    let rate = text.contains("rate_limit") || text.contains("rate limit");
    let error = status >= 400 || error_event(frame);
    if status != 429 && !(error && (usage || rate)) {
        return None;
    }
    let retry_ms = retry_hint(&head, &text);
    Some(Limit { quota: usage || retry_ms.is_some_and(|ms| ms > LONG_RETRY_MS), retry_ms })
}

fn http_get(port: u16, path: &str, token: &str) -> io::Result<Value> {
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    write!(stream, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n")?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let end = head_end(&response).ok_or_else(|| io::Error::other("bad response"))?;
    let head = String::from_utf8_lossy(&response[..end]).to_ascii_lowercase();
    if !head.starts_with("http/1.1 200") {
        return Err(io::Error::other("non-200"));
    }
    let body = if head.contains("transfer-encoding: chunked") { dechunk(&response[end..]) } else { response[end..].to_vec() };
    serde_json::from_slice(&body).map_err(io::Error::other)
}
fn get_json(port: u16, path: &str, token: &str) -> io::Result<Value> {
    http_get(port, path, token)
}

/// broker에 Ojak 로그인만 올린다. 요청 본문과 토큰은 오류에 넣지 않는다. 기존 자격 증명은 지우지 않는다.
fn upload_ojak_logins(paths: &Paths, providers: &[&str]) -> Result<(), String> {
    if providers.is_empty() {
        return Ok(());
    }
    let token = read_secret(paths.bridge_token()).ok_or_else(|| "브릿지 토큰을 읽지 못해 Ojak 로그인을 맞추지 못했습니다.".to_owned())?;
    let broker = broker_token().ok_or_else(|| "OMP broker 토큰을 읽지 못해 Ojak 로그인을 맞추지 못했습니다.".to_owned())?;
    let expires = (now_ms().max(0) as u128).saturating_add(LOGIN_LIFETIME_MS) as u64;
    let mut failed = Vec::new();
    for provider in providers {
        let body = json!({
            "provider": provider,
            "credential": { "type": "oauth", "access": &token, "refresh": &token, "expires": expires }
        })
        .to_string();
        if broker_post("/v1/credential", &broker, &body).is_err() {
            failed.push(*provider);
        }
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("Ojak 로그인({})을 broker에 올리지 못했습니다.", failed.join(", ")))
    }
}

fn broker_post(path: &str, token: &str, body: &str) -> Result<(), ()> {
    let mut stream = TcpStream::connect_timeout(&([127, 0, 0, 1], ports().broker).into(), Duration::from_secs(2)).map_err(|_| ())?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).map_err(|_| ())?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).map_err(|_| ())?;
    let end = head_end(&response).ok_or(())?;
    let head = String::from_utf8_lossy(&response[..end]);
    if head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200") { Ok(()) } else { Err(()) }
}

/// 지운 계정과 같은 omp 원래 공급자 로그인(이메일+조직)을 broker에서 끈다. 끈 개수를 돌려준다.
/// 끈 자격 증명은 omp가 더 쓰지 않고 snapshot에도 나오지 않는다. 실패는 0으로 본다(계정 삭제는 이미 끝났다).
pub(crate) fn disable_omp_logins(provider: &str, email: &str, workspace: &str) -> usize {
    let broker_provider = match provider {
        "anthropic" => "anthropic",
        "openai" => "openai-codex",
        _ => return 0,
    };
    let Some(token) = broker_token() else { return 0 };
    let Ok(body) = http_get(ports().broker, "/v1/snapshot", &token) else { return 0 };
    let identity = format!("email:{email}|org:{workspace}");
    let ids = body.get("credentials").and_then(Value::as_array).into_iter().flatten()
        .filter(|row| row.get("provider").and_then(Value::as_str) == Some(broker_provider)
            && row.get("identityKey").and_then(Value::as_str).is_some_and(|key| key.eq_ignore_ascii_case(&identity)))
        .filter_map(|row| row.get("id").and_then(Value::as_u64));
    let cause = json!({"cause": "removed in Ojak"}).to_string();
    ids.filter(|id| broker_post(&format!("/v1/credential/{id}/disable"), &token, &cause).is_ok()).count()
}

// omp 19.1 gateway omits Codex's supported_reasoning_levels. Only supplement
// advertised models, never expand the account's roster or override newer gateways.
fn add_codex_efforts(model: &mut Value) {
    if model["owned_by"] != "openai-codex" || model.get("supported_reasoning_levels").is_some() {
        return;
    }
    let Some(id) = model["id"].as_str() else { return };
    match id.strip_prefix("openai-codex/").unwrap_or(id) {
        "gpt-6.2-astra" | "gpt-6.3-astra" => {
            // Codex models_cache.json (2026-12-31); omp 19.1 cannot send ultra.
            model["supported_reasoning_levels"] = json!(["low", "medium", "high", "xhigh", "max"]);
        }
        _ => {}
    }
}

/// gateway `/v1/models` 응답에서 그 gateway 공급자의 모델 ID만 접두사 없이 꺼낸다(`openai-codex/gpt-6.2-astra` → `gpt-6.2-astra`).
fn gateway_models(body: &Value, provider: &str) -> BTreeSet<String> {
    let prefix = format!("{provider}/");
    body.get("data").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|row| row.get("id").and_then(Value::as_str)?.strip_prefix(&prefix).map(str::to_owned))
        .collect()
}

/// 같은 Ojak 공급자의 브릿지 로그인이 여러 개면 가장 최근 것만 남길 id 목록(끌 대상). 브릿지 로그인은 같은 토큰이라 하나면 된다.
fn duplicate_ojak_logins(rows: &[Value]) -> Vec<u64> {
    let mut newest: BTreeMap<&str, u64> = BTreeMap::new();
    let mut all = Vec::new();
    for row in rows {
        let (Some(provider), Some(id)) = (row.get("provider").and_then(Value::as_str), row.get("id").and_then(Value::as_u64)) else { continue };
        if !ALIASES.iter().any(|(alias, _)| *alias == provider) {
            continue;
        }
        all.push((provider, id));
        let entry = newest.entry(provider).or_insert(id);
        *entry = (*entry).max(id);
    }
    all.into_iter().filter(|(provider, id)| newest.get(provider) != Some(id)).map(|(_, id)| id).collect()
}


fn dechunk(mut body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = body.windows(2).position(|window| window == b"\r\n") {
        let size = usize::from_str_radix(String::from_utf8_lossy(&body[..line_end]).split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        body = &body[line_end + 2..];
        if size == 0 || body.len() < size {
            break;
        }
        out.extend_from_slice(&body[..size]);
        body = body.get(size + 2..).unwrap_or_default();
    }
    out
}

fn constant_eq(left: &str, right: &str) -> bool {
    left.len() == right.len() && left.bytes().zip(right.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// 요청 모델에 걸리는 신선한 한도 중 가장 적게 남은 것. 관측이 오래됐거나 리셋이 지났으면 값으로 보지 않는다.
fn route_limit(buckets: &[QuotaBucket], model: &str, now: i64, fresh_ms: i64) -> Option<aam_protocol::RouteLimit> {
    buckets
        .iter()
        .filter(|bucket| scheduler::applies(bucket, model))
        .filter(|bucket| matches!(bucket.status.as_str(), "known" | "exhausted") && bucket.observed_at > 0 && now.saturating_sub(bucket.observed_at) <= fresh_ms && bucket.resets_at.is_none_or(|reset| reset > now))
        .filter_map(|bucket| {
            let used = if bucket.status == "exhausted" { 100.0 } else { bucket.used_percent.filter(|used| used.is_finite())? };
            let text = format!("{} {}", bucket.id, bucket.label).to_lowercase();
            let window = if scheduler::short_window(bucket) { "five-hour" } else if ["주간", "weekly", "7d", "7 day"].iter().any(|part| text.contains(part)) { "weekly" } else { "other" };
            Some(aam_protocol::RouteLimit { remaining_percent: (100.0 - used).clamp(0.0, 100.0), model: bucket.model.clone(), window: window.into(), label: bucket.label.clone(), resets_at: bucket.resets_at })
        })
        .min_by(|a, b| a.remaining_percent.total_cmp(&b.remaining_percent).then_with(|| a.resets_at.unwrap_or(i64::MAX).cmp(&b.resets_at.unwrap_or(i64::MAX))))
}

/// 모델 하나가 새 대화에서 갈 경로. `choose`와 같은 후보·같은 규칙으로 정하므로 브릿지가 실제로 보낼 곳과 어긋나지 않는다.
/// 구독 계정이 하나라도 받을 수 있으면 `subscription`이고, 하나도 없을 때만 `choose`가 고르는 유료 경로(`paid`·`api-credit`)를 본다. 그 경로도 없으면 `none`이다.
pub(crate) fn model_route(candidates: &[Candidate], provider: &str, model: &str, blocks: &[Block], reserve: f64, last_used_at: i64, now: i64, fresh_ms: i64) -> aam_protocol::ModelRoute {
    let scope = block_scope(provider, model);
    let serving: Vec<&Candidate> = candidates.iter().filter(|candidate| !candidate.api_credit && candidate.enabled).collect();
    let usable: Vec<&Candidate> = serving
        .iter()
        .copied()
        .filter(|candidate| candidate.healthy && !blocked(blocks, &candidate.key, scope.as_deref(), model, now) && !candidate.buckets.iter().any(|bucket| scheduler::applies(bucket, model) && exhausted(bucket, now)))
        .collect();
    let limits: Vec<aam_protocol::RouteLimit> = usable.iter().filter_map(|candidate| route_limit(&candidate.buckets, model, now, fresh_ms)).collect();
    let by_remaining = |a: &&aam_protocol::RouteLimit, b: &&aam_protocol::RouteLimit| a.remaining_percent.total_cmp(&b.remaining_percent);
    let tightest = limits.iter().min_by(by_remaining).cloned();
    let roomiest = limits.iter().max_by(by_remaining).cloned();
    let blocked_by = if usable.is_empty() {
        serving
            .iter()
            .flat_map(|candidate| candidate.buckets.iter())
            .filter(|bucket| scheduler::applies(bucket, model) && exhausted(bucket, now))
            .filter_map(|bucket| route_limit(std::slice::from_ref(bucket), model, now, fresh_ms))
            .min_by_key(|limit| limit.resets_at.unwrap_or(i64::MAX))
    } else {
        None
    };
    let path = if !usable.is_empty() {
        "subscription"
    } else {
        match choose(candidates, provider, model, None, false, &HashMap::new(), blocks, &[], reserve, now) {
            Some(index) if candidates[index].api_credit => "api-credit",
            Some(_) => "paid",
            None => "none",
        }
    };
    let next_reset_at = if usable.is_empty() { blocked_by.as_ref().and_then(|limit| limit.resets_at) } else { tightest.as_ref().and_then(|limit| limit.resets_at) };
    aam_protocol::ModelRoute { provider: provider.to_owned(), model: model.to_owned(), path: path.into(), usable: usable.len() as u32, total: serving.len() as u32, roomiest, tightest, blocked_by, next_reset_at, last_used_at }
}

pub(crate) fn status_or_inactive(bridge: Option<&Arc<Bridge>>) -> Result<Status, ApiError> {
    Ok(bridge.map(|bridge| bridge.status()).unwrap_or_else(Status::inactive))
}

/// 기기 허브(`aam-hub`)가 등록된 기기에 내줄 수 있는 계정. `accounts`는 이 기기의 공식 CLI 로그인으로 access token을 내주는 구독 계정뿐이다
/// (예전 기기가 API 계정을 구독 계정으로 읽지 않게 API 키 계정은 여기에 넣지 않는다).
/// `apiAccounts`는 허브가 요청을 대신 보내 줄 수 있는 API 키 계정이다(`relayable_api`: gateway가 떠 있고 허브 정책이 그 공급자의 API 사용을 허용하고
/// 월 상한 아래). 행에는 계정 ID·공급자·비식별 별칭만 있고 키 값·지문·이메일은 없다(키는 허브 밖으로 나가지 않는다).
/// 브릿지가 꺼져 있거나 내부 listener가 없으면 빈 목록이다.
pub(crate) fn hub_accounts_or_empty(bridge: Option<&Arc<Bridge>>) -> Value {
    let Some(bridge) = bridge.filter(|bridge| bridge.enabled.load(Ordering::SeqCst) && bridge.native_listening.load(Ordering::SeqCst)) else {
        return json!({"nativePort": 0, "accounts": [], "apiAccounts": []});
    };
    // Codex 크레딧은 허브 기기만 조회할 수 있다. 받는 기기가 크레딧 전환을 판단하도록 저장된 최신 관측을 함께 보낸다.
    // 허브 계정의 크레딧·API 키를 쓸지는 허브 정책이 정한다(`billing`). 정책을 못 읽으면 모두 꺼진 값을 보낸다(fail closed).
    // `billing`을 빼면 받는 기기가 예전 허브로 보고 자기 정책을 쓰므로, 현행 허브는 항상 보낸다.
    let stored = bridge.service.lock().and_then(|store| accounts(&store.connection)).unwrap_or_default();
    let billing = bridge.service.lock().and_then(|store| policy(&store.connection)).ok();
    let billing = hub_billing_json(billing.as_ref());
    let coupons = bridge.state().coupons.clone();
    let mut accounts: Vec<Value> = bridge.native_sources.lock().unwrap_or_else(|e| e.into_inner()).iter()
        .map(|(id, source)| {
            let mut row = json!({
                "id": id, "provider": source.provider, "identityKey": source.identity, "accountKey": account_key(&source.identity),
                "email": parse_identity(&source.identity).0, "auth": source.auth_status().state,
            });
            if let Some(credits) = stored.iter().find(|account| &account.id == id).and_then(|account| account.credits.as_ref()) {
                row["credits"] = json!(credits);
            }
            if let Some(expires_at) = coupons.get(id) {
                row["couponExpiresAt"] = json!(expires_at);
            }
            row
        })
        .collect();
    accounts.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    let mut api_accounts: Vec<Value> = bridge.relayable_api(now_ms()).into_iter()
        .map(|api| json!({"id": api.id, "provider": api.provider.id(), "accountKey": account_key(&api.identity)}))
        .collect();
    api_accounts.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    json!({"nativePort": bridge.native_port(), "accounts": accounts, "apiAccounts": api_accounts, "billing": billing})
}

/// `hub.load {active}`: 허브가 모은 다른 기기들의 계정별 대화 수를 받아 두고, 이 기기(허브)의 대화 수를 돌려준다.
pub(crate) fn hub_load(bridge: Option<&Arc<Bridge>>, params: &Value) -> Result<Value, ApiError> {
    let load = params.get("active").and_then(parse_load).ok_or_else(|| ApiError::new("INVALID_PARAMS", "대화 수 형식이 맞지 않아요."))?;
    let Some(bridge) = bridge.filter(|bridge| bridge.enabled.load(Ordering::SeqCst)) else { return Ok(json!({"active": {}})) };
    let now = now_ms();
    bridge.state().elsewhere = (now, load);
    Ok(json!({"active": bridge.own_load(now)}))
}

/// 허브 정책 중 받는 기기가 허브 계정에 적용할 추가 과금 옵트인(`bridge_hub::parse_hub_billing`이 읽는다). 정책을 못 읽었으면(`None`) 모두 꺼짐.
fn hub_billing_json(policy: Option<&aam_protocol::Policy>) -> Value {
    let on = |flag: fn(&aam_protocol::Policy) -> bool| policy.is_some_and(flag);
    json!({
        "useCreditsAfterLimit": on(|policy| policy.use_credits_after_limit),
        "codexCreditsParallel": on(|policy| policy.codex_credits_parallel),
        "useApiCreditAfterLimit": on(|policy| policy.use_api_credit_after_limit),
        "useOpenaiApiAfterLimit": on(|policy| policy.use_openai_api_after_limit),
        "codexApiParallel": on(|policy| policy.codex_api_parallel),
    })
}

fn supported_hub_provider(provider: &str) -> bool {
    ALIASES.iter().any(|(_, original)| *original == provider)
}

/// `hub.status`: 이 기기의 허브 연결과 마지막 조회 결과, 허브가 알려 준 계정. 이메일 외의 비밀(기기 키·서비스 토큰)은 담지 않는다.
/// 브릿지가 없거나 꺼져 있으면 허브를 조회하지 않으므로 `role`은 파일로만 판정하고 `state`는 `inactive`다.
pub(crate) fn hub_status(bridge: Option<&Arc<Bridge>>, paths: &Paths) -> Value {
    let host = hub::is_hub_host(paths);
    let Some(client) = read_hub_client(paths) else {
        return json!({"role": "none", "host": host, "url": null, "deviceId": null, "joinedAt": null, "state": "inactive", "checkedAt": null, "failingSince": null, "accounts": [], "apiAccounts": 0});
    };
    let mut outcome = "inactive";
    let (mut checked_at, mut failing_since) = (None, None);
    let mut accounts = Vec::new();
    let mut api_accounts = 0usize;
    let mut failover = failover::Prompt::None;
    if let Some(bridge) = bridge {
        let disabled = bridge.hub_disabled();
        let active = bridge.enabled.load(Ordering::SeqCst);
        let mut state = bridge.state();
        let probe = state.hub_probe.clone().filter(|probe| probe.url == client.url && probe.device_id == client.device_id);
        let known = state.hub_known.clone().filter(|(seen, _)| seen == &client).map(|(_, accounts)| accounts).unwrap_or_default();
        if active {
            outcome = probe.as_ref().map_or("pending", |probe| probe.state);
            if let Some(probe) = &probe {
                checked_at = Some(probe.checked_at);
                failing_since = probe.failing_since;
            }
        }
        failover = state.failover.prompt(failing_since, state.shadowed, now_ms());
        api_accounts = state.hub_api.as_ref().filter(|(seen, _)| seen == &client).map_or(0, |(_, rows)| rows.len());
        for account in known.into_iter().filter(|account| supported_hub_provider(&account.provider)) {
            let same = |gateway: &Gateway| gateway.provider == account.provider && gateway.identity == account.identity;
            let local = state.gateways.iter().any(|gateway| gateway.hub.is_none() && same(gateway));
            let running = state.gateways.iter_mut().any(|gateway| gateway.hub.is_some() && same(&*gateway) && gateway.running());
            let key = account_key(&account.identity);
            accounts.push(json!({
                "accountKey": key, "provider": account.provider, "email": parse_identity(&account.identity).0, "auth": account.auth,
                "enabled": !disabled.contains(&key), "local": local, "running": running,
            }));
        }
    }
    json!({
        "role": "device", "host": host, "url": client.url, "deviceId": client.device_id, "joinedAt": client.joined_at,
        "state": outcome, "checkedAt": checked_at, "failingSince": failing_since, "accounts": accounts, "apiAccounts": api_accounts,
        "failover": failover.as_str(),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HubFailoverAnswer {
    use_local: bool,
}

/// `hub.failover {useLocal}`: 허브 장애 팝업의 답. `true`면 허브에 가려 쉬던 이 기기 로그인으로 전환하고(다음 동기화가 띄운다),
/// `false`면 이번 장애 동안 허브를 기다린다. 로컬로 쓰는 중에 `false`면 허브 우선으로 돌아간다.
/// 물을 상태가 아니면(허브가 이미 돌아왔거나 이미 답함) `HUB_FAILOVER_STALE`이다. 응답은 새 `hub.status`다.
pub(crate) fn hub_failover_answer(bridge: Option<&Arc<Bridge>>, paths: &Paths, request: HubFailoverAnswer) -> Result<Value, ApiError> {
    let Some(bridge) = bridge else {
        return Err(ApiError::new("HUB_FAILOVER_STALE", "지금은 바꿀 것이 없어요."));
    };
    {
        let mut state = bridge.state();
        let failing_since = state.hub_probe.as_ref().and_then(|probe| probe.failing_since);
        let shadowed = state.shadowed;
        if !state.failover.answer(request.use_local, failing_since, shadowed, now_ms()) {
            return Err(ApiError::new("HUB_FAILOVER_STALE", "허브 상태가 그사이 바뀌었어요. 화면을 새로 불러와 주세요."));
        }
        // 다음 tick이 바로 동기화해 원천을 바꾼다.
        state.synced_at = 0;
    }
    bridge.write_log_line(&format!("{} hub-failover {}", now_ms(), if request.use_local { "use-local" } else { "wait-for-hub" }));
    Ok(hub_status(Some(bridge), paths))
}

/// `hub.approvals`: 이 기기가 붙은 허브에서 승인을 기다리는 새 기기(이름·시각만. 코드는 보여 주지 않는다).
pub(crate) fn hub_approvals_rpc(paths: &Paths) -> Result<Value, ApiError> {
    hub::hub_approvals(paths)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HubApprove {
    code: String,
}

impl HubApprove {
    pub(crate) fn code(&self) -> &str {
        &self.code
    }
}

/// `hub.approve {code}`: 새 기기 화면의 6자리 코드로 승인 요청을 승인한다. 응답은 `{name}`이다.
pub(crate) fn hub_approve_rpc(paths: &Paths, code: &str) -> Result<Value, ApiError> {
    hub::hub_approve(paths, code)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct HubSetAccountEnabled {
    account_key: String,
    enabled: bool,
}

/// `hub.setAccountEnabled`: 이 기기에서 허브 계정 하나를 쓰거나 쓰지 않는다. 끄면 그 gateway를 바로 내리고,
/// 켜면 다음 동기화(최대 몇 초 뒤)에 띄운다. 허브가 알려 준 적 없는 계정은 `HUB_ACCOUNT_UNKNOWN`이다.
pub(crate) fn hub_set_account_enabled(bridge: Option<&Arc<Bridge>>, paths: &Paths, request: HubSetAccountEnabled) -> Result<Value, ApiError> {
    let unknown = || ApiError::new("HUB_ACCOUNT_UNKNOWN", "이 허브 계정을 찾지 못했어요. 목록을 새로 불러온 뒤 다시 시도해 주세요.");
    let (Some(bridge), Some(client)) = (bridge, read_hub_client(paths)) else { return Err(unknown()) };
    let HubSetAccountEnabled { account_key: key, enabled } = request;
    let listed = bridge.state().hub_known.as_ref()
        .filter(|(seen, _)| seen == &client)
        .is_some_and(|(_, accounts)| accounts.iter().any(|account| supported_hub_provider(&account.provider) && account_key(&account.identity) == key));
    {
        let store = bridge.service.lock()?;
        let mut disabled = metadata::<Vec<String>>(&store.connection, HUB_DISABLED_KEY)?.unwrap_or_default();
        let was_disabled = disabled.contains(&key);
        // 허브 목록에서 사라진 계정도 이미 꺼 둔 것이면 다시 켜서 정리할 수 있다.
        if !listed && !was_disabled {
            return Err(unknown());
        }
        if enabled {
            disabled.retain(|stored| stored != &key);
        } else if !was_disabled {
            disabled.push(key.clone());
            disabled.sort();
        }
        set_metadata(&store.connection, HUB_DISABLED_KEY, &disabled)?;
    }
    let mut state = bridge.state();
    if enabled {
        // 다음 tick이 바로 동기화해 gateway를 띄운다.
        state.synced_at = 0;
    } else {
        state.gateways.retain_mut(|gateway| {
            let remove = gateway.hub.is_some() && account_key(&gateway.identity) == key;
            if remove {
                gateway.stop();
            }
            !remove
        });
    }
    drop(state);
    Ok(hub_status(Some(bridge), paths))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn public_model_token_cannot_read_native_credentials() {
        let h = harness(Duration::from_secs(5));
        // 공개 listener는 /native 경로를 인증 전에 거부하고, 공개 토큰은 내부 listener에서 통하지 않는다.
        let public = get(h.public, "/native/account/v1/snapshot", Some(&h.public_token));
        assert!(public.starts_with("HTTP/1.1 404 "), "{public}");
        let internal = get(h.native, "/native/account/v1/snapshot", Some(&h.public_token));
        assert!(internal.starts_with("HTTP/1.1 401 "), "{internal}");
        wait_idle(&h.bridge);
    }


    #[test]
    fn broker_logins_without_identity_are_not_registered_again() {
        for (alias, upstream) in ALIASES {
            let snapshot = parse_broker_identities(&json!({"credentials": [
                {"provider": alias, "identityKey": null, "credential": {"type": "oauth"}},
                {"provider": upstream, "identityKey": "account-one", "credential": {"type": "oauth"}}
            ]})).unwrap();
            assert_eq!(snapshot.oauth, vec![(upstream.into(), "account-one".into())]);
            let logged_in = snapshot.providers.into_iter().collect::<Vec<_>>();
            assert!(missing_ojak_logins(&logged_in, &[upstream.into()]).is_empty());
        }
    }

    #[test]
    fn malformed_broker_snapshot_does_not_clear_accounts() {
        assert!(parse_broker_identities(&json!({"error": "unavailable"})).is_err());
        assert!(parse_broker_identities(&json!({"credentials": null})).is_err());
        assert!(parse_broker_identities(&json!({"credentials": []})).unwrap().oauth.is_empty());
    }

    #[test]
    fn upstream_login_enables_each_supported_provider_without_an_ojak_login() {
        for (alias, upstream) in ALIASES {
            let snapshot = parse_broker_identities(&json!({"credentials": [
                {"provider": upstream, "identityKey": "account-one", "credential": {"type": "oauth"}}
            ]})).unwrap();
            let logged_in = snapshot.providers.into_iter().collect::<Vec<_>>();
            assert!(missing_ojak_logins(&logged_in, &[]).is_empty());
            assert_eq!(missing_ojak_logins(&logged_in, &[upstream.into()]), vec![alias]);
        }
    }

    fn bucket(id: &str, model: Option<&str>, used: f64, reset_in: i64, now: i64) -> QuotaBucket {
        QuotaBucket {
            id: id.into(),
            label: id.into(),
            model: model.map(str::to_owned),
            used_percent: Some(used),
            resets_at: Some(now + reset_in),
            observed_at: now,
            source: "test".into(),
            status: if used >= 100.0 { "exhausted".into() } else { "known".into() },
        }
    }
    fn candidate(key: &str, buckets: Vec<QuotaBucket>) -> Candidate {
        Candidate { key: key.into(), buckets, healthy: true, enabled: true, pinned: false, paid_fallback: None, api_credit: false, api_used: 0.0, api_pool: None, proactive: None, balanced: false, use_before_reset_ms: 0, parallel: false, coupon_expires_at: None, elsewhere: 0 }
    }
    const DAY: i64 = 86_400_000;

    fn route_of(candidates: &[Candidate], provider: &str, model: &str, blocks: &[Block], now: i64) -> aam_protocol::ModelRoute {
        model_route(candidates, provider, model, blocks, 5.0, now, now, FRESH)
    }

    /// 메뉴바·앱이 보여 줄 경로는 `choose`가 실제로 고르는 경로와 같다: Fable 주간이 바닥나도 다른 구독 계정이 받으면 구독이고,
    /// 모두 막혔는데 API 키가 받으면 API 크레딧이며, 아무도 받지 못할 때만 `none`이다. Opus는 Fable 전용 한도의 영향을 받지 않는다.
    #[test]
    fn model_route_follows_choose_and_only_reports_none_when_no_path_serves_the_model() {
        let now = 1_000_000_000_000;
        let fable_spent = |key: &str| candidate(key, vec![bucket("7d", None, 40.0, 3 * DAY, now), bucket("fable", Some("fable"), 100.0, 2 * DAY, now)]);
        let roomy = candidate("b", vec![bucket("7d", None, 40.0, 3 * DAY, now), bucket("fable", Some("fable"), 30.0, 4 * DAY, now)]);
        const FABLE: &str = "claude-fable-5-1";
        // 한 계정만 소진: 다른 구독 계정이 받는다.
        let some = route_of(&[fable_spent("a"), roomy.clone()], "anthropic", FABLE, &[], now);
        assert_eq!((some.path.as_str(), some.usable, some.total), ("subscription", 1, 2));
        assert_eq!(some.roomiest.as_ref().map(|limit| limit.remaining_percent), Some(60.0));
        // 그 계정에서 이 모델에 걸리는 한도 중 가장 적게 남은 것은 공용 주간(60%)이다(Fable 전용은 70%).
        assert_eq!(some.roomiest.as_ref().map(|limit| limit.model.clone()), Some(None));
        // 모두 소진: 막혔다. 막은 한도와 가장 이른 초기화 시각을 알려 준다.
        let blocked = route_of(&[fable_spent("a"), fable_spent("b")], "anthropic", FABLE, &[], now);
        assert_eq!((blocked.path.as_str(), blocked.usable), ("none", 0));
        let by = blocked.blocked_by.as_ref().unwrap();
        assert_eq!((by.remaining_percent, by.model.as_deref()), (0.0, Some("fable")));
        assert_eq!(blocked.next_reset_at, Some(now + 2 * DAY));
        // 같은 계정들도 Opus는 받는다.
        assert_eq!(route_of(&[fable_spent("a"), fable_spent("b")], "anthropic", "claude-opus-5-5", &[], now).path, "subscription");
        // 모두 소진인데 API 키가 받을 수 있으면 막힘이 아니라 API 크레딧이다. 정책이 꺼져 있으면(paid_fallback 없음) 그대로 막힘이다.
        let api = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH));
        let covered = route_of(&[fable_spent("a"), fable_spent("b"), api.clone()], "anthropic", FABLE, &[], now);
        assert_eq!(covered.path, "api-credit");
        assert_eq!(route_of(&[fable_spent("a"), fable_spent("b"), api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", None)], "anthropic", FABLE, &[], now).path, "none");
        // 소진된 계정 한도가 신선하지 않으면(옛 관측) 소진으로 보지 않고 받을 수 있다고 본다.
        let mut stale_bucket = bucket("fable", Some("fable"), 100.0, 2 * DAY, now - 2 * FRESH);
        stale_bucket.observed_at = now - 2 * FRESH;
        let stale = route_of(&[candidate("a", vec![bucket("7d", None, 40.0, 3 * DAY, now), stale_bucket])], "anthropic", FABLE, &[], now);
        assert_eq!(stale.path, "none", "소진 기록은 리셋 전까지 막힘으로 남지만 한도 값은 신선하지 않아 보이지 않는다");
        assert!(stale.blocked_by.is_none());
        // 요청 속도·모델 계열 차단은 해당 모델 경로만 막는다.
        let block = Block { key: "a".into(), scope: Some("fable".into()), until: now + DAY, observed_at: now, reason: "limit".into(), quota: true, estimate: false };
        let single = [candidate("a", vec![bucket("7d", None, 40.0, 3 * DAY, now)])];
        assert_eq!(route_of(&single, "anthropic", FABLE, &[block.clone()], now).path, "none");
        assert_eq!(route_of(&single, "anthropic", "claude-opus-5-5", &[block], now).path, "subscription");
    }

    #[test]
    fn exhausted_fable_tier_skips_account_only_for_fable() {
        let now = 1_000_000_000_000;
        let fable_spent = candidate(
            "a",
            vec![bucket("5h", None, 10.0, DAY / 5, now), bucket("7d", None, 40.0, 2 * DAY, now), bucket("fable", Some("fable"), 100.0, 2 * DAY, now)],
        );
        let other = candidate("b", vec![bucket("5h", None, 10.0, DAY / 5, now), bucket("7d", None, 40.0, 5 * DAY, now)]);
        let pool = [fable_spent, other];
        let none = HashMap::new();
        assert_eq!(choose(&pool, "anthropic", "claude-fable-5-1", None, true, &none, &[], &[], 0.0, now), Some(1));
        // Opus는 Fable 전용 한도의 영향을 받지 않으며, 리셋이 더 가까운 계정을 먼저 쓴다.
        assert_eq!(choose(&pool, "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 0.0, now), Some(0));
    }

    #[test]
    fn paid_fallback_is_last_resort_and_never_sticks_after_recovery() {
        let now = 1_000_000_000_000;
        let fresh = 900_000;
        let spent = |key: &str, paid: Option<i64>| Candidate { paid_fallback: paid, ..candidate(key, vec![bucket("7d", None, 100.0, DAY, now)]) };
        let roomy = candidate("roomy", vec![bucket("7d", None, 40.0, 5 * DAY, now)]);
        let none = HashMap::new();
        // 옵트인이 없으면(paid_fallback 없음) 소진 계정은 그대로 제외된다.
        assert_eq!(choose(&[spent("paid", None)], "openai-codex", "gpt-6-astra", None, true, &none, &[], &[], 0.0, now), None);
        // 구독 한도가 남은 계정이 있으면 크레딧·추가 사용량 계정은 고르지 않는다.
        let pool = [spent("paid", Some(fresh)), roomy.clone()];
        assert_eq!(choose(&pool, "openai-codex", "gpt-6-astra", None, true, &none, &[], &[], 0.0, now), Some(1));
        // 구독 계정이 하나도 없으면 마지막 수단으로 고른다.
        assert_eq!(choose(&[spent("paid", Some(fresh))], "openai-codex", "gpt-6-astra", None, true, &none, &[], &[], 0.0, now), Some(0));
        // 그 계정에 세션이 붙은 뒤 구독 한도가 회복되면 다음 요청부터 구독 계정으로 옮긴다.
        let mut stickies = HashMap::new();
        stickies.insert("s".to_owned(), Sticky { key: "paid".into(), model: "gpt-6-astra".into(), cwd: None, last_used: now, requests: 3 });
        assert_eq!(choose(&[spent("paid", Some(fresh))], "openai-codex", "gpt-6-astra", Some("s"), true, &stickies, &[], &[], 0.0, now), Some(0));
        assert_eq!(choose(&pool, "openai-codex", "gpt-6-astra", Some("s"), true, &stickies, &[], &[], 0.0, now), Some(1));
        // 같은 계정의 한도가 리셋되면(새 관측) 크레딧 계정이어도 구독 계정으로 돌아온다.
        let recovered = Candidate { paid_fallback: Some(fresh), ..candidate("paid", vec![bucket("7d", None, 20.0, 5 * DAY, now)]) };
        assert_eq!(choose(&[recovered], "openai-codex", "gpt-6-astra", Some("s"), true, &stickies, &[], &[], 0.0, now), Some(0));
        // 소진 관측이 낡았거나(관측 시각이 오래됨) 리셋 시각이 지났으면 크레딧 fallback을 고르지 않는다.
        let mut old = bucket("7d", None, 100.0, DAY, now - 2 * fresh);
        old.observed_at = now - 2 * fresh;
        let stale = Candidate { paid_fallback: Some(fresh), ..candidate("paid", vec![old]) };
        assert_eq!(choose(&[stale], "openai-codex", "gpt-6-astra", None, true, &none, &[], &[], 0.0, now), None);
        // 한도가 남았지만 일시 차단된 구독 계정이 있으면 기다리지 크레딧으로 넘어가지 않는다.
        let blocks = [Block { key: "roomy".into(), scope: None, until: now + 60_000, observed_at: now, reason: "test".into(), quota: false, estimate: false }];
        assert_eq!(choose(&pool, "openai-codex", "gpt-6-astra", None, true, &none, &blocks, &[], 0.0, now), None);
        // 모델 전용 한도 소진은 공용 크레딧이 대신 받지 않는다.
        let model_only = Candidate { paid_fallback: Some(fresh), ..candidate("paid", vec![bucket("7d", None, 20.0, 5 * DAY, now), bucket("spark", Some("fable"), 100.0, DAY, now)]) };
        assert_eq!(choose(&[model_only], "anthropic", "claude-fable-5-1", None, true, &none, &[], &[], 0.0, now), None);
    }

    #[test]
    fn an_expiring_coupon_pulls_new_conversations_until_it_is_busy_hot_or_exhausted() {
        let now = 1_000_000_000_000;
        let model = "gpt-6.3-astra";
        let coupon = |used: f64, after: i64| Candidate { coupon_expires_at: Some(now + after), ..candidate("z-coupon", vec![bucket("7d", None, used, 5 * DAY, now)]) };
        let plan = candidate("plan", vec![bucket("7d", None, 10.0, 2 * DAY, now)]);
        let pick = |candidates: &[Candidate], session: Option<&str>, stickies: &HashMap<String, Sticky>| choose(candidates, "openai-codex", model, session, true, stickies, &[], &[], 5.0, now);
        let none = HashMap::new();
        assert_eq!(pick(&[plan.clone(), coupon(60.0, 2 * DAY)], None, &none), Some(1));
        assert_eq!(pick(&[plan.clone(), coupon(97.0, 2 * DAY)], None, &none), Some(1), "안전 여유량 안쪽까지 쓴다");
        assert_eq!(pick(&[plan.clone(), coupon(60.0, 8 * DAY)], None, &none), Some(0), "만료가 멀다");
        assert_eq!(pick(&[plan.clone(), coupon(60.0, -1)], None, &none), Some(0), "이미 만료됐다");
        assert_eq!(pick(&[plan.clone(), coupon(100.0, 2 * DAY)], None, &none), Some(0), "한도를 다 썼다");
        let hot = Candidate { coupon_expires_at: Some(now + DAY), ..candidate("z-coupon", vec![bucket("5h", None, 95.0, 3_600_000, now), bucket("7d", None, 60.0, 5 * DAY, now)]) };
        assert_eq!(pick(&[plan.clone(), hot], None, &none), Some(0), "5시간 한도 과열");
        let sticky = |key: &str, idle: i64| Sticky { key: key.into(), model: model.into(), cwd: None, last_used: now - idle, requests: 1 };
        let busy: HashMap<String, Sticky> = (0..COUPON_ACTIVE_MAX).map(|n| (n.to_string(), sticky("z-coupon", 0))).collect();
        assert_eq!(pick(&[plan.clone(), coupon(60.0, 2 * DAY)], None, &busy), Some(0), "한 계정에 몰리지 않는다");
        let running = HashMap::from([("s".to_owned(), sticky("plan", 0))]);
        assert_eq!(pick(&[plan.clone(), coupon(60.0, 2 * DAY)], Some("s"), &running), Some(0), "진행 중 대화는 옮기지 않는다");
        let idle = HashMap::from([("s".to_owned(), sticky("z-coupon", STICKY_MOVE_IDLE_MS))]);
        assert_eq!(pick(&[plan, coupon(97.0, 2 * DAY)], Some("s"), &idle), Some(1), "여유량 안쪽이라고 옮기지 않는다");
        let parsed = hub::parse_hub_accounts(&json!({"accounts": [{"id": "a", "provider": "openai-codex", "identityKey": "x", "couponExpiresAt": 42}, {"id": "b", "provider": "openai-codex", "identityKey": "y"}]})).unwrap();
        assert_eq!((parsed[0].coupon_expires_at, parsed[1].coupon_expires_at), (Some(42), None));
    }

    #[test]
    fn codex_parallel_spreads_new_conversations_over_subscription_credits_and_api() {
        let now = 1_000_000_000_000;
        let fresh = 900_000;
        let none = HashMap::new();
        // plan은 82%(구독 여유), credit은 100% 소진 + 신선한 크레딧 관측.
        let plan = candidate("plan", vec![bucket("7d", None, 82.0, 5 * DAY, now)]);
        let credits = |parallel: bool| Candidate { paid_fallback: Some(fresh), parallel, ..candidate("credit", vec![bucket("7d", None, 100.0, DAY, now)]) };
        let model = "gpt-6.3-astra";
        // 병행이 꺼져 있으면 지금처럼 구독 계정만 받는다.
        let off = [plan.clone(), credits(false)];
        assert_eq!(choose(&off, "openai-codex", model, None, true, &none, &[], &[], 5.0, now), Some(0));
        let busy_plan = HashMap::from([("other".to_owned(), Sticky { key: "plan".into(), model: model.into(), cwd: None, last_used: now, requests: 1 })]);
        assert_eq!(choose(&off, "openai-codex", model, None, true, &busy_plan, &[], &[], 5.0, now), Some(0));
        // 켜면 두 계정 모두 새 대화를 받는다: 진행 중인 대화가 같으면 구독이 먼저, 구독 쪽이 더 바쁘면 크레딧.
        let on = [plan.clone(), credits(true)];
        assert_eq!(choose(&on, "openai-codex", model, None, true, &none, &[], &[], 5.0, now), Some(0));
        assert_eq!(choose(&on, "openai-codex", model, None, true, &busy_plan, &[], &[], 5.0, now), Some(1));
        let busy_credits = HashMap::from([("other".to_owned(), Sticky { key: "credit".into(), model: model.into(), cwd: None, last_used: now, requests: 1 })]);
        assert_eq!(choose(&on, "openai-codex", model, None, true, &busy_credits, &[], &[], 5.0, now), Some(0));
        // 5시간 과열인 구독 계정이어도 대화 수가 우선이다(번갈아 받는다).
        let hot = [candidate("plan", vec![bucket("5h", None, 90.0, 3_600_000, now), bucket("7d", None, 82.0, 5 * DAY, now)]), credits(true)];
        assert_eq!(choose(&hot, "openai-codex", model, None, true, &none, &[], &[], 5.0, now), Some(0));
        // 크레딧 계정에 붙은 대화는 쉬었다 와도 그 계정에 남는다(여유량 이동 대상이 아니다).
        let idle = HashMap::from([("s".to_owned(), Sticky { key: "credit".into(), model: model.into(), cwd: None, last_used: now - STICKY_MOVE_IDLE_MS, requests: 4 })]);
        assert_eq!(choose(&on, "openai-codex", model, Some("s"), true, &idle, &[], &[], 5.0, now), Some(1));
        // 크레딧 관측이 낡았거나(paid_cover 실패) 크레딧 계정이 차단됐으면 병행하지 않는다.
        let mut old = bucket("7d", None, 100.0, DAY, now - 2 * fresh);
        old.observed_at = now - 2 * fresh;
        let stale = [plan.clone(), Candidate { paid_fallback: Some(fresh), parallel: true, ..candidate("credit", vec![old]) }];
        assert_eq!(choose(&stale, "openai-codex", model, None, true, &busy_plan, &[], &[], 5.0, now), Some(0));
        let blocks = [Block { key: "credit".into(), scope: None, until: now + 60_000, observed_at: now, reason: "test".into(), quota: false, estimate: false }];
        assert_eq!(choose(&on, "openai-codex", model, None, true, &busy_plan, &blocks, &[], 5.0, now), Some(0));
        // 구독 후보가 하나도 없으면 병행과 무관하게 기존 순서(크레딧 → API)다.
        let key = |parallel: bool| Candidate { parallel, ..api_key_candidate("openai|openai-apikey:aaaaaaaaaaaa", Some(fresh)) };
        let priced = "gpt-6.2-astra";
        assert_eq!(choose(&[key(true), credits(true)], "openai-codex", priced, None, true, &none, &[], &[], 5.0, now), Some(1));
        // API 병행: 구독·크레딧·API 셋이 같은 대화 수면 구독 → 크레딧 → API, 나머지가 바쁘면 API도 받는다.
        let all = [key(true), credits(true), plan.clone()];
        assert_eq!(choose(&all, "openai-codex", priced, None, true, &none, &[], &[], 5.0, now), Some(2));
        let mut both_busy = busy_plan.clone();
        both_busy.insert("third".to_owned(), Sticky { key: "credit".into(), model: priced.into(), cwd: None, last_used: now, requests: 1 });
        assert_eq!(choose(&all, "openai-codex", priced, None, true, &both_busy, &[], &[], 5.0, now), Some(0));
        // API 병행이 꺼진 키는 구독이 있으면 받지 않고, 단가를 모르는 모델에도 쓰지 않는다.
        let no_api = [key(false), plan.clone()];
        assert_eq!(choose(&no_api, "openai-codex", priced, None, true, &busy_plan, &[], &[], 5.0, now), Some(1));
        let unpriced = [key(true), plan.clone()];
        assert_eq!(choose(&unpriced, "openai-codex", "gpt-unpriced", None, true, &busy_plan, &[], &[], 5.0, now), Some(1));
        // gpt-6.3-astra는 단가가 있으므로 API 병행을 받는다.
        assert_eq!(choose(&unpriced, "openai-codex", model, None, true, &busy_plan, &[], &[], 5.0, now), Some(0));
    }

    /// 구독 전용(`X-Ojak-Billing: subscription-only`): 한도가 확인된 여유 있는 구독만 받는다. 크레딧 fallback·크레딧 병행·API 키(기기·허브)·
    /// 선제 API·안전 여유량 안쪽·한도 미확인·오래된 관측은 모두 후보에서 빠지고, 남는 게 없으면 `choose`가 None(외부 호출 전 거절)이다.
    #[test]
    fn subscription_only_refuses_every_paid_or_unverified_route() {
        let now = 1_000_000_000_000;
        let fresh = 900_000;
        let none = HashMap::new();
        let model = "gpt-6.2-astra";
        let pick = |pool: &[Candidate], reserve: f64, stickies: &HashMap<String, Sticky>| {
            let mut rows: Vec<(Candidate, u16)> = pool.iter().cloned().map(|candidate| (candidate, 0)).collect();
            restrict_to_subscription(&mut rows, model, reserve, fresh, now);
            let pool: Vec<Candidate> = rows.into_iter().map(|(candidate, _)| candidate).collect();
            choose(&pool, "openai-codex", model, Some("s"), true, stickies, &[], &[], reserve, now).map(|index| pool[index].key.clone())
        };
        let roomy = candidate("plan", vec![bucket("7d", None, 40.0, 5 * DAY, now)]);
        let credits = Candidate { paid_fallback: Some(fresh), parallel: true, ..candidate("credit", vec![bucket("7d", None, 100.0, DAY, now)]) };
        let device_key = Candidate { parallel: true, ..api_key_candidate("openai|openai-apikey:aaaaaaaaaaaa", Some(fresh)) };
        let hub_key = Candidate { key: "openai|hub-api:bbbbbbbbbbbb".into(), ..device_key.clone() };
        let proactive = Candidate { proactive: Some(Proactive { pool: "p".into(), pace: 9.0, remaining_usd: 100.0 }), balanced: true, ..device_key.clone() };
        // 허용: 여유 있고 신선한 구독 계정. 크레딧·API가 함께 있어도 구독만 받는다(병행이 켜져 있어도).
        assert_eq!(pick(&[credits.clone(), device_key.clone(), hub_key.clone(), proactive.clone(), roomy.clone()], 0.0, &none).as_deref(), Some("plan"));
        // 진행 중 대화가 크레딧 계정에 붙어 있어도 구독 전용 요청은 그 계정을 쓰지 않는다.
        let stuck = HashMap::from([("s".to_owned(), Sticky { key: "credit".into(), model: model.into(), cwd: None, last_used: now, requests: 3 })]);
        assert_eq!(pick(&[credits.clone(), roomy.clone()], 0.0, &stuck).as_deref(), Some("plan"));
        // 거절: 구독이 모두 소진이면 크레딧·기기 API·허브 API·선제 API 어느 것으로도 넘어가지 않는다.
        assert_eq!(pick(&[credits.clone(), device_key.clone(), hub_key.clone(), proactive.clone()], 0.0, &none), None);
        assert_eq!(pick(&[credits.clone()], 0.0, &stuck), None);
        // 거절: 안전 여유량(또는 최소 5%) 안쪽, 한도 미확인(버킷 없음·사용률 모름), 오래된 관측, 미래 관측.
        assert_eq!(pick(&[candidate("tight", vec![bucket("7d", None, 96.0, DAY, now)])], 0.0, &none), None);
        assert_eq!(pick(&[candidate("reserve", vec![bucket("7d", None, 85.0, DAY, now)])], 20.0, &none), None);
        assert_eq!(pick(&[candidate("unknown", Vec::new())], 0.0, &none), None);
        let mut unread = bucket("7d", None, 10.0, DAY, now);
        unread.used_percent = None;
        assert_eq!(pick(&[candidate("unread", vec![unread])], 0.0, &none), None);
        let mut old = bucket("7d", None, 10.0, DAY, now);
        old.observed_at = now - fresh - 1;
        assert_eq!(pick(&[candidate("old", vec![old])], 0.0, &none), None);
        let mut future = bucket("7d", None, 10.0, DAY, now);
        future.observed_at = now + 1;
        assert_eq!(pick(&[candidate("future", vec![future])], 0.0, &none), None);
        // 요청 모델에 걸리는 한도 하나라도 모르면(5시간 신선·주간 오래됨) 거절한다.
        let mut weekly_old = bucket("7d", None, 10.0, DAY, now);
        weekly_old.observed_at = now - 2 * fresh;
        assert_eq!(pick(&[candidate("mixed", vec![bucket("5h", None, 10.0, 3_600_000, now), weekly_old])], 0.0, &none), None);
        // 과금 제한 헤더 값: 없음은 기존 정책, 지원 값만 구독 전용, 그 밖의 값은 거절(None).
        assert_eq!(billing_mode(None), Some(Billing::Any));
        assert_eq!(billing_mode(Some("subscription-only")), Some(Billing::SubscriptionOnly));
        assert_eq!(billing_mode(Some("credits")), None);
        assert_eq!(billing_mode(Some("")), None);
    }

    #[test]
    fn parallel_switches_need_their_paid_opt_in() {
        let ledger = scheduler::ApiLedger::default();
        let both = aam_protocol::Policy { codex_credits_parallel: true, codex_api_parallel: true, ..Default::default() };
        let paid = PaidPolicy::of(&both, ledger.clone());
        assert!(!paid.credits_parallel && !paid.openai_api_parallel, "옵트인이 꺼져 있으면 병행도 꺼짐");
        let opted = aam_protocol::Policy { use_credits_after_limit: true, use_openai_api_after_limit: true, ..both };
        let paid = PaidPolicy::of(&opted, ledger);
        assert!(paid.credits_parallel && paid.openai_api_parallel);
    }

    #[test]
    fn disabled_accounts_are_never_billed_through_paid_fallback() {
        let now = 1_000_000_000_000;
        let fresh = 900_000;
        let none = HashMap::new();
        let spent = |key: &str, enabled: bool| Candidate {
            enabled,
            paid_fallback: Some(fresh),
            ..candidate(key, vec![bucket("7d", None, 100.0, DAY, now)])
        };
        // 사용자가 제외한 계정 하나뿐이면 크레딧이 있어도 고르지 않는다.
        assert_eq!(choose(&[spent("off", false)], "openai-codex", "gpt-6-astra", None, true, &none, &[], &[], 0.0, now), None);
        // 제외한 계정과 쓸 수 있는 소진 계정이 섞여 있으면 활성 계정만 고른다(순서와 무관하게).
        let pool = [spent("off", false), spent("on", true)];
        assert_eq!(choose(&pool, "openai-codex", "gpt-6-astra", None, true, &none, &[], &[], 0.0, now), Some(1));
        let reversed = [spent("on", true), spent("off", false)];
        assert_eq!(choose(&reversed, "openai-codex", "gpt-6-astra", None, true, &none, &[], &[], 0.0, now), Some(0));
        // 제외한 계정에 세션이 붙어 있어도 그 계정으로 계속 보내지 않는다.
        let mut stickies = HashMap::new();
        stickies.insert("s".to_owned(), Sticky { key: "off".into(), model: "gpt-6-astra".into(), cwd: None, last_used: now, requests: 2 });
        assert_eq!(choose(&pool, "openai-codex", "gpt-6-astra", Some("s"), true, &stickies, &[], &[], 0.0, now), Some(1));
        assert_eq!(choose(&[spent("off", false)], "openai-codex", "gpt-6-astra", Some("s"), true, &stickies, &[], &[], 0.0, now), None);
        // 추가 사용량(Claude)도 같다.
        let claude_off = Candidate { enabled: false, paid_fallback: Some(fresh), ..candidate("off", vec![bucket("7d", None, 100.0, DAY, now)]) };
        assert_eq!(choose(&[claude_off], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 0.0, now), None);
    }

    #[test]
    fn session_stays_on_its_account_until_that_account_is_unusable() {
        let now = 1_000_000_000_000;
        let pool = [
            candidate("a", vec![bucket("7d", None, 90.0, 5 * DAY, now)]),
            candidate("b", vec![bucket("7d", None, 10.0, DAY, now)]),
        ];
        let mut stickies = HashMap::new();
        stickies.insert("s1".into(), Sticky { key: "a".into(), model: "claude-opus-5-5".into(), cwd: None, last_used: now - 60_000, requests: 3 });
        assert_eq!(choose(&pool, "anthropic", "claude-opus-5-5", Some("s1"), true, &stickies, &[], &[], 0.0, now), Some(0));
        let blocks = [Block { key: "a".into(), scope: None, until: now + 60_000, observed_at: now, reason: "test".into(), quota: false, estimate: false }];
        assert_eq!(choose(&pool, "anthropic", "claude-opus-5-5", Some("s1"), true, &stickies, &blocks, &[], 0.0, now), Some(1));
        // 고정이 오래되면 다시 순위를 매긴다.
        stickies.get_mut("s1").unwrap().last_used = now - STICKY_MS - 1;
        assert_eq!(choose(&pool, "anthropic", "claude-opus-5-5", Some("s1"), true, &stickies, &[], &[], 0.0, now), Some(1));
    }

    #[test]
    fn scoped_block_does_not_leak_to_other_models_but_account_block_does() {
        let now = 1_000_000_000_000;
        let pool = [candidate("a", vec![]), candidate("b", vec![])];
        let fable_block = [Block { key: "a".into(), scope: Some("fable".into()), until: now + 60_000, observed_at: now, reason: "q".into(), quota: true, estimate: false }];
        let none = HashMap::new();
        assert_eq!(choose(&pool, "anthropic", "claude-fable-5-1", None, true, &none, &fable_block, &[], 0.0, now), Some(1));
        assert_eq!(choose(&pool, "anthropic", "claude-opus-5-5", None, true, &none, &fable_block, &[], 0.0, now), Some(0));
        // Codex는 chat 한도와 spark 한도가 따로다.
        let chat_block = [Block { key: "a".into(), scope: block_scope("openai-codex", "gpt-6-astra"), until: now + 60_000, observed_at: now, reason: "q".into(), quota: true, estimate: false }];
        assert_eq!(choose(&pool, "openai-codex", "gpt-6-astra", None, true, &none, &chat_block, &[], 0.0, now), Some(1));
        // Codex 모델 수용량 초과는 그 모델만 막는다. 같은 계정의 다른 모델(sol)은 계속 받는다.
        assert!(model_capacity_limit("openai-codex", b"{\"code\":\"turn_rate_limit_exceeded\",\"message\":\"Codex is at capacity\"}"));
        assert!(!model_capacity_limit("openai-codex", b"{\"error\":\"slow down\"}"));
        let astra_block = [Block { key: "a".into(), scope: Some("model:gpt-6.2-astra".into()), until: now + 60_000, observed_at: now, reason: "r".into(), quota: false, estimate: false }];
        assert_eq!(choose(&[candidate("a", vec![])], "openai-codex", "gpt-6.2-astra", None, true, &none, &astra_block, &[], 0.0, now), None);
        assert_eq!(choose(&[candidate("a", vec![])], "openai-codex", "gpt-6.2-sol", None, true, &none, &astra_block, &[], 0.0, now), Some(0));
        // 공급자 수동 배정: 새 대화는 고정 계정이 받을 수 있으면 그 계정. 소진·차단이면 다른 계정으로 넘어간다.
        let mut pinned_pool = vec![candidate("a", vec![]), candidate("b", vec![])];
        pinned_pool[1].pinned = true;
        assert_eq!(choose(&pinned_pool, "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 0.0, now), Some(1));
        let pinned_block = [Block { key: "b".into(), scope: None, until: now + 60_000, observed_at: now, reason: "q".into(), quota: false, estimate: false }];
        assert_eq!(choose(&pinned_pool, "anthropic", "claude-opus-5-5", None, true, &none, &pinned_block, &[], 0.0, now), Some(0));
        // 진행 중인 대화(sticky)는 고정을 바꿔도 원래 계정을 유지한다.
        let mut kept = HashMap::new();
        kept.insert("s1".to_owned(), Sticky { key: "a".into(), model: String::new(), cwd: None, last_used: now, requests: 1 });
        assert_eq!(choose(&pinned_pool, "anthropic", "claude-opus-5-5", Some("s1"), true, &kept, &[], &[], 0.0, now), Some(0));
        assert_eq!(choose(&pool, "openai-codex", "gpt-5.3-codex-spark", None, true, &none, &chat_block, &[], 0.0, now), Some(0));
    }

    #[test]
    fn concurrent_sessions_spread_and_hot_five_hour_account_goes_last() {
        let now = 1_000_000_000_000;
        let pool = [
            candidate("a", vec![bucket("5h", None, 20.0, DAY / 5, now), bucket("7d", None, 30.0, DAY, now)]),
            candidate("b", vec![bucket("5h", None, 20.0, DAY / 5, now), bucket("7d", None, 30.0, 3 * DAY, now)]),
        ];
        let mut stickies = HashMap::new();
        stickies.insert("other".into(), Sticky { key: "a".into(), model: "m".into(), cwd: None, last_used: now, requests: 1 });
        // a가 소진 급한 계정이지만 이미 다른 세션이 쓰고 있어 새 세션은 b로 간다.
        assert_eq!(choose(&pool, "anthropic", "claude-opus-5-5", Some("new"), true, &stickies, &[], &[], 0.0, now), Some(1));
        let hot = [
            candidate("a", vec![bucket("5h", None, 90.0, DAY / 5, now), bucket("7d", None, 30.0, DAY, now)]),
            candidate("b", vec![bucket("5h", None, 20.0, DAY / 5, now), bucket("7d", None, 30.0, 3 * DAY, now)]),
        ];
        assert_eq!(choose(&hot, "anthropic", "claude-opus-5-5", None, true, &HashMap::new(), &[], &[], 0.0, now), Some(1));
    }

    fn block(key: &str, scope: Option<String>, until: i64, quota: bool, estimate: bool) -> Block {
        Block { key: key.into(), scope, until, observed_at: until - 60_000, reason: "test".into(), quota, estimate }
    }

    #[test]
    fn quota_recovery_requires_new_known_scoped_usage_not_rate_or_stale_data() {
        let now = 1_000_000_000_000;
        let blocked = block("a", None, now + 50_000, true, false);
        let mut usage = bucket("weekly", None, 0.0, DAY, now);
        assert!(quota_recovered(&blocked, &[usage.clone()], now));
        usage.observed_at = blocked.observed_at;
        assert!(!quota_recovered(&blocked, &[usage.clone()], now));
        usage.observed_at = now;
        usage.status = "stale".into();
        assert!(!quota_recovered(&blocked, &[usage.clone()], now));
        usage.status = "known".into();
        assert!(!quota_recovered(&block("a", None, now + 50_000, false, false), &[usage.clone()], now));
        let scoped = block("a", Some("fable".into()), now + 50_000, true, false);
        assert!(!quota_recovered(&scoped, &[usage.clone()], now));
        let model = bucket("fable", Some("fable"), 0.0, DAY, now);
        assert!(quota_recovered(&scoped, &[usage.clone(), model], now));
        usage.used_percent = Some(100.0);
        assert!(!quota_recovered(&blocked, &[usage], now));
        assert!(!quota_recovered(&blocked, &[], now));
    }

    #[test]
    fn quota_reset_reports_earliest_recovery_only_when_every_account_is_quota_blocked() {
        let now = 1_000_000_000_000;
        let spent = |key: &str, reset_in: i64| candidate(key, vec![bucket("7d", None, 100.0, reset_in, now)]);
        let pool = [spent("a", 3 * DAY), spent("b", DAY)];
        // 둘 다 관측한 공급자 리셋이 있으면 가장 빠른 시각이고, 공급자가 알려 준 시각이다.
        assert_eq!(
            quota_reset(&pool, "openai-codex", "gpt-6-astra", &[], now),
            Some(Recovery { at: now + DAY, known: true, all_quota: true })
        );
        // 한 계정은 한도가 아니라 장애로 빠졌다면 재시도 시각을 단정하지 않는다.
        let mixed = [spent("a", 3 * DAY), candidate("b", vec![bucket("7d", None, 10.0, DAY, now)])];
        assert_eq!(quota_reset(&mixed, "openai-codex", "gpt-6-astra", &[], now), None);
        // 브릿지가 직접 본 한도 응답도 막힘 근거가 된다.
        let scope = block_scope("openai-codex", "gpt-6-astra");
        let blocks = [block("b", scope, now + 60_000, true, false)];
        assert_eq!(
            quota_reset(&mixed, "openai-codex", "gpt-6-astra", &blocks, now),
            Some(Recovery { at: now + 60_000, known: true, all_quota: true })
        );
    }

    #[test]
    fn unavailable_causes_are_classified_with_known_or_estimated_times() {
        let now = 1_000_000_000_000;
        let model = "claude-opus-5-5";
        let scope = block_scope("anthropic", model);
        let classify_one = |candidate: &Candidate, blocks: &[Block]| classify(candidate, scope.as_deref(), model, blocks, now);
        // 관측한 소진 + 공급자 리셋 시각.
        let spent = candidate("a", vec![bucket("7d", None, 100.0, DAY, now)]);
        assert_eq!(classify_one(&spent, &[]), Cause::Wait { until: now + DAY, quota: true, known: true });
        // 소진됐다고만 알고 리셋 시각이 없으면 Ojak의 30분 대기를 쓰는 추정이다.
        let mut unknown_reset = bucket("7d", None, 100.0, DAY, now);
        unknown_reset.resets_at = None;
        assert_eq!(
            classify_one(&candidate("a", vec![unknown_reset]), &[]),
            Cause::Wait { until: now + QUOTA_BLOCK_MS, quota: true, known: false }
        );
        // 한도 응답을 받았지만 리셋 시각을 모른 채 건 대기(2026-10-07 사고의 1618초)도 추정이다.
        let cooldown = block("a", scope.clone(), now + 1_618_000, true, true);
        let cause = classify_one(&candidate("a", vec![]), std::slice::from_ref(&cooldown));
        assert_eq!(cause, Cause::Wait { until: now + 1_618_000, quota: true, known: false });
        assert_eq!(cause.code(), "cooldown");
        // 속도 제한 차단은 한도가 아니다. 계정 전체를 막고 모델 범위 밖에도 적용된다.
        let rate = block("a", None, now + 20_000, false, false);
        let cause = classify_one(&candidate("a", vec![]), std::slice::from_ref(&rate));
        assert_eq!(cause, Cause::Wait { until: now + 20_000, quota: false, known: true });
        assert_eq!(cause.code(), "rate");
        // 다른 계정·다른 모델 범위·이미 끝난 차단은 영향이 없다.
        let other = [block("b", None, now + 60_000, false, false), block("a", Some("fable".into()), now + 60_000, true, false), block("a", None, now - 1, true, true)];
        assert_eq!(classify_one(&candidate("a", vec![]), &other), Cause::Ready);
        // 관측 소진과 차단이 겹치면 더 늦게 풀리는 쪽이 결정한다.
        let long_block = block("a", scope.clone(), now + 2 * DAY, true, false);
        assert_eq!(classify_one(&spent, std::slice::from_ref(&long_block)), Cause::Wait { until: now + 2 * DAY, quota: true, known: true });
        // 한도가 아닌 이유.
        assert_eq!(classify_one(&Candidate { healthy: false, ..candidate("a", vec![]) }, &[]), Cause::Down);
        assert_eq!(classify_one(&Candidate { enabled: false, ..spent.clone() }, &[]), Cause::Disabled);
        assert_eq!(Cause::Down.code(), "down");
        assert_eq!(Cause::Disabled.code(), "disabled");
    }

    #[test]
    fn summary_claims_quota_exhaustion_only_when_every_usable_account_is_waiting() {
        let now = 1_000_000_000_000;
        let wait = |until: i64, quota: bool, known: bool| Cause::Wait { until, quota, known };
        let causes = |items: &[Cause]| items.iter().enumerate().map(|(index, cause)| (format!("k{index}"), *cause)).collect::<Vec<_>>();
        // 가장 빠른 시각과 그 성격. 같은 시각이면 공급자가 알려 준 쪽을 앞세운다.
        let two = causes(&[wait(now + 3 * DAY, true, true), wait(now + 1_618_000, true, false)]);
        assert_eq!(summarize(&two), Some(Recovery { at: now + 1_618_000, known: false, all_quota: true }));
        let tie = causes(&[wait(now + 1000, true, false), wait(now + 1000, true, true)]);
        assert_eq!(summarize(&tie).map(|recovery| recovery.known), Some(true));
        // 속도 제한이 섞이면 사용량 한도라고 단정하지 않는다.
        let mixed_rate = causes(&[wait(now + 60_000, false, false), wait(now + DAY, true, true)]);
        assert_eq!(summarize(&mixed_rate), Some(Recovery { at: now + 60_000, known: false, all_quota: false }));
        // 장애·미시도 후보가 있으면 시각을 말하지 않는다.
        assert_eq!(summarize(&causes(&[wait(now + DAY, true, true), Cause::Down])), None);
        assert_eq!(summarize(&causes(&[wait(now + DAY, true, true), Cause::Ready])), None);
        // 배정에서 뺀 계정은 판단에서 빠진다. 전부 뺐으면 말할 시각이 없다.
        assert_eq!(summarize(&causes(&[Cause::Disabled, wait(now + DAY, true, true)])).map(|recovery| recovery.at), Some(now + DAY));
        assert_eq!(summarize(&causes(&[Cause::Disabled])), None);
        assert_eq!(summarize(&[]), None);
        // 장애 하나가 섞인 실제 풀: 한도 소진 + gateway 중단.
        let pool = [
            candidate("a", vec![bucket("7d", None, 100.0, DAY, now)]),
            Candidate { healthy: false, ..candidate("b", vec![]) },
        ];
        assert_eq!(quota_reset(&pool, "anthropic", "claude-opus-5-5", &[], now), None);
    }

    #[test]
    fn block_until_marks_only_the_default_cooldown_as_an_estimate() {
        let now = 1_000_000_000_000;
        let model = "claude-opus-5-5";
        let none: Vec<QuotaBucket> = Vec::new();
        // 리셋도 대기 힌트도 없으면 Ojak의 기본 30분/60초이고 추정이다.
        assert_eq!(block_until(&none, model, true, None, now), (now + QUOTA_BLOCK_MS, true));
        assert_eq!(block_until(&none, model, false, None, now), (now + RATE_BLOCK_MS, true));
        // 기본값보다 짧은 힌트는 기본값을 못 줄인다. 그래도 공급자가 정한 시각이 아니다.
        assert_eq!(block_until(&none, model, true, Some(now + 5 * 60_000), now), (now + QUOTA_BLOCK_MS, true));
        assert_eq!(block_until(&none, model, false, Some(now + 20_000), now), (now + RATE_BLOCK_MS, true));
        // 기본값보다 긴 힌트는 공급자가 알려 준 시각이다.
        assert_eq!(block_until(&none, model, true, Some(now + DAY), now), (now + DAY, false));
        // 관측한 리셋 시각이 있으면 그것이 기준이고, 더 늦은 힌트가 이긴다.
        let spent = [bucket("7d", None, 100.0, 3 * DAY, now)];
        assert_eq!(block_until(&spent, model, true, None, now), (now + 3 * DAY, false));
        assert_eq!(block_until(&spent, model, true, Some(now + 5 * DAY), now), (now + 5 * DAY, false));
        assert_eq!(block_until(&spent, model, true, Some(now + DAY), now), (now + 3 * DAY, false));
        // 속도 제한은 소진된 한도의 리셋까지 늘리지 않는다(크레딧 fallback 중 모델 수용량 초과).
        assert_eq!(block_until(&spent, model, false, None, now), (now + RATE_BLOCK_MS, true));
        assert_eq!(block_until(&spent, model, false, Some(now + 2 * RATE_BLOCK_MS), now), (now + 2 * RATE_BLOCK_MS, false));
    }

    fn clock_for(now: i64, reset: Clock, today: Clock) -> impl Fn(i64) -> Option<Clock> {
        move |ms| Some(if ms == now { today } else { reset })
    }

    #[test]
    fn quota_message_is_honest_actionable_and_never_names_aam() {
        let now = 1_000_000_000_000;
        let today = Clock { month: 10, day: 7, hour: 3, minute: 53 };
        let same_day = Clock { month: 10, day: 7, hour: 14, minute: 5 };
        let later = Clock { month: 10, day: 9, hour: 9, minute: 0 };
        let recovery = |at: i64, known: bool, all_quota: bool| Recovery { at, known, all_quota };
        let all = ["ojak-codex", "ojak-antigravity"];
        // 공급자가 알려 준 리셋: 시각과 다음 행동.
        let message = quota_message("anthropic", "claude-opus-5-5", &recovery(now + 3_600_000, true, true), now, &all, clock_for(now, same_day, today));
        assert!(message.starts_with("Ojak:"), "{message}");
        assert!(message.contains("Claude 계정이 모두 claude-opus-5-5 한도를 다 썼어요"), "{message}");
        assert!(message.contains("14:05부터 다시 쓸 수 있어요"), "{message}");
        assert!(message.contains("/model") && message.contains("ojak-codex, ojak-antigravity"), "{message}");
        assert!(!message.contains("AAM") && !message.contains("브릿지"), "{message}");
        // omp가 사용량 한도로 분류하는 문구(`usage.?limit`)를 남긴다.
        assert!(message.contains("usage limit"), "{message}");
        assert!(!message.contains("약 "), "{message}");
        // 날짜가 다르면 월·일을 붙인다.
        let message = quota_message("anthropic", "claude-opus-5-5", &recovery(now + 2 * DAY, true, true), now, &[], clock_for(now, later, today));
        assert!(message.contains("10월 9일 09:00부터"), "{message}");
        // 로컬 시각을 못 구하면 남은 시간으로 말한다.
        let message = quota_message("openai-codex", "gpt-6-astra", &recovery(now + 2 * 3_600_000, true, true), now, &[], |_| None);
        assert!(message.contains("Codex 계정이") && message.contains("약 2시간 뒤부터 다시 쓸 수 있어요"), "{message}");
        // Ojak의 추정: 공급자 리셋이라고 말하지 않고 다시 확인한다고 밝힌다(2026-10-07 사고의 1618초).
        let message = quota_message("anthropic", "claude-opus-5-5", &recovery(now + 1_618_000, false, true), now, &all, clock_for(now, same_day, today));
        assert!(message.contains("약 27분 뒤 다시 확인해 볼게요"), "{message}");
        assert!(message.contains("리셋 시각을 몰라서"), "{message}");
        assert!(!message.contains("부터 다시 쓸 수 있어요") && !message.contains("AAM"), "{message}");
        assert!(message.contains("/model"), "{message}");
        assert!(message.contains("usage limit"), "{message}");
        // 속도 제한이 섞이면 한도를 다 썼다고 말하지 않고 사용량 한도 문구도 붙이지 않는다.
        let message = quota_message("anthropic", "claude-opus-5-5", &recovery(now + 20_000, true, false), now, &all, clock_for(now, same_day, today));
        assert!(message.contains("약 20초 뒤 다시 확인해 볼게요"), "{message}");
        assert!(!message.contains("한도를 다 썼") && !message.contains("usage limit"), "{message}");
        // 대안 공급자가 없으면 이름을 대지 않는다.
        let message = quota_message("anthropic", "claude-opus-5-5", &recovery(now + 60_000, false, true), now, &[], clock_for(now, same_day, today));
        assert!(message.contains("/model로 다른 모델을 골라 보세요") && !message.contains("ojak-"), "{message}");
    }

    #[test]
    fn reject_and_block_log_lines_are_single_lines_without_email() {
        let now = 1_700_000_000_000;
        let model = "claude-opus-5-5";
        let email_key = "anthropic|email:person@example.com|org:org-1";
        let other_key = "anthropic|email:second@example.com|org:org-2";
        let pool = [
            candidate(email_key, vec![bucket("7d", None, 100.0, DAY, now)]),
            candidate(other_key, vec![]),
        ];
        let blocks = [block(other_key, None, now + 1_618_000, true, true)];
        let causes = classify_all(&pool, "anthropic", model, &blocks, now);
        let reset = summarize(&causes);
        let line = format_reject_line(now, "anthropic", model, "abcd\n1234", &causes, reset.as_ref());
        let first = account_key(identity_from_key(email_key));
        let second = account_key(identity_from_key(other_key));
        assert!(line.starts_with(&format!("{now} anthropic/{model} session=abcd1234 outcome=rejected ")), "{line}");
        assert!(line.contains(&format!("reset={}:estimate", now + 1_618_000)), "{line}");
        assert!(line.contains(&format!("{first}:quota:{}", now + DAY)) && line.contains(&format!("{second}:cooldown:{}", now + 1_618_000)), "{line}");
        for secret in ["@", "email:", "org:", "person", "example.com", "\n"] {
            assert!(!line.contains(secret), "{secret}: {line}");
        }
        // 한도가 아닌 이유가 섞이면 시각 칸은 비고 원인만 남는다.
        let down = [candidate(email_key, vec![bucket("7d", None, 100.0, DAY, now)]), Candidate { healthy: false, ..candidate(other_key, vec![]) }];
        let causes = classify_all(&down, "anthropic", model, &[], now);
        let line = format_reject_line(now, "anthropic", model, "-", &causes, summarize(&causes).as_ref());
        assert!(line.contains(" reset=- ") && line.contains(&format!("{second}:down")) && !line.contains('@'), "{line}");
        // 차단 한 줄.
        let line = format_block_line(now, "anthropic", "claude-fable-5-1", "abcd1234", &first, true, Some("fable"), now + 1_618_000, true, None, false, None);
        assert_eq!(
            line,
            format!("{now} anthropic/claude-fable-5-1 session=abcd1234 outcome=blocked account={first} kind=quota scope=fable until={}:estimate code=- capacity=no retry=-", now + 1_618_000)
        );
        // 코드와 수용량 문구가 한 응답에 함께 오면 둘 다 남는다. 본문 원문은 줄에 들어가지 않는다.
        let both = b"{\"code\":\"turn_rate_limit_exceeded\",\"message\":\"Codex is at capacity\"}";
        let line = format_block_line(now, "openai-codex", "gpt-6-astra", "-", &first, false, None, now + 60_000, false, limit_code(both), capacity_signal(both), Some(20_000));
        assert!(line.contains("kind=rate scope=- until=") && line.ends_with(":provider code=turn_rate_limit capacity=yes retry=20000"), "{line}");
        assert!(!line.contains("Codex is"), "{line}");
        let capacity_only = b"{\"message\":\"Model is at capacity\"}";
        assert_eq!((limit_code(capacity_only), capacity_signal(capacity_only)), (None, true));
        let code_only = b"{\"code\":\"turn_rate_limit_exceeded\"}";
        assert_eq!((limit_code(code_only), capacity_signal(code_only)), (Some("turn_rate_limit"), false));
        assert_eq!((limit_code(b"{\"error\":\"slow down\"}"), capacity_signal(b"{\"error\":\"slow down\"}")), (None, false));
        // 사용량 파서는 이 줄들을 요청으로 세지 않는다.
        assert!(parse_usage_line(&line).is_none());
        let rejected = format_reject_line(now, "anthropic", model, "-", &classify_all(&pool, "anthropic", model, &blocks, now), reset.as_ref());
        assert!(parse_usage_line(&rejected).is_none());
    }

    #[test]
    fn local_clock_returns_a_valid_wall_time() {
        let clock = local_clock(1_700_000_000_000).unwrap();
        assert!((1..=12).contains(&clock.month) && (1..=31).contains(&clock.day) && clock.hour < 24 && clock.minute < 60);
    }

    #[test]
    fn auxiliary_requests_route_by_model_id_in_the_same_session() {
        // 2026-09-26 omp 18.3.2 캡처: 대화 요청과 judge 요청의 실제 형태.
        let turn = json!({"modelId": "claude-opus-5-5", "options": {"model": {"id": "claude-opus-5-5", "provider": "anthropic"}, "sessionId": "s-1"}});
        let judge = json!({"modelId": "anthropic/claude-opus-5", "options": {"sessionId": "s-1", "maxTokens": 64}});
        let target = |provider: &str, model: &str, turn: bool| Target { provider: provider.into(), model: model.into(), session: Some("s-1".into()), turn };
        assert_eq!(request_target(&turn), Some(target("anthropic", "claude-opus-5-5", true)));
        // 보조 요청은 같은 세션의 고정을 따르지만 세션을 새로 만들거나 활성 세션으로 세지 않는다.
        assert_eq!(request_target(&judge), Some(target("anthropic", "claude-opus-5", false)));
        // 브릿지가 맡지 않는 공급자는 받지 않는다.
        assert_eq!(request_target(&json!({"modelId": "openrouter/some-model", "options": {}})), None);
    }

    #[test]
    fn ojak_login_providers_route_to_their_original_provider_models() {
        let body = json!({"modelId": "claude-fable-5-1", "options": {"model": {"id": "claude-fable-5-1", "provider": "ojak-claude", "baseUrl": "http://127.0.0.1:4020"}, "sessionId": "s-2"}});
        let target = request_target(&body).unwrap();
        assert_eq!((target.provider.as_str(), target.model.as_str(), target.turn), ("anthropic", "claude-fable-5-1", true));
        // gateway는 원래 공급자 모델로 찾는다. Ojak 이름이 그대로 가면 gateway가 모델을 찾지 못한다.
        let sent: Value = serde_json::from_slice(&for_gateway(body, &target.provider, &target.model)).unwrap();
        assert_eq!(sent["modelId"], "anthropic/claude-fable-5-1");
        assert_eq!(sent["options"]["model"]["provider"], "anthropic");
        assert_eq!(sent["options"]["sessionId"], "s-2");
        let codex = json!({"modelId": "gpt-6-astra", "options": {"model": {"id": "gpt-6-astra", "provider": "ojak-codex"}}});
        assert_eq!(request_target(&codex).unwrap().provider, "openai-codex");
        let mut astra = json!({"id":"openai-codex/gpt-6.3-astra","owned_by":"openai-codex"});
        add_codex_efforts(&mut astra);
        assert!(astra["supported_reasoning_levels"].as_array().unwrap().contains(&json!("high")));
        let sent: Value = serde_json::from_slice(&for_gateway(
            json!({"options":{"reasoning":"high"}}), "openai-codex", "gpt-6.3-astra",
        )).unwrap();
        assert_eq!(sent["options"]["reasoning"], "high");
        // 이름을 바꾸기 전에 시작한 omp 세션의 요청도 같은 공급자로 보낸다.
        let legacy = json!({"modelId": "claude-opus-5-5", "options": {"model": {"id": "claude-opus-5-5", "provider": "aam-claude"}}});
        assert_eq!(request_target(&legacy).unwrap().provider, "anthropic");
    }

    #[test]
    fn reserve_keeps_nearly_full_model_limits_for_last_resort_and_disabled_accounts_out() {
        let now = 1_000_000_000_000;
        // 실측 상황: Fable 91%. 여유량 10%면 Fable 새 세션은 다른 계정으로, Opus는 그대로 받는다.
        let tight = candidate("tight", vec![bucket("7d", None, 78.0, DAY, now), bucket("fable", Some("fable"), 91.0, DAY, now)]);
        let roomy = candidate("roomy", vec![bucket("7d", None, 40.0, 5 * DAY, now), bucket("fable", Some("fable"), 60.0, 5 * DAY, now)]);
        let pool = [tight.clone(), roomy.clone()];
        let none = HashMap::new();
        assert_eq!(choose(&pool, "anthropic", "claude-fable-5-1", None, true, &none, &[], &[], 10.0, now), Some(1));
        assert_eq!(choose(&pool, "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 10.0, now), Some(0));
        // 여유 있는 계정이 없으면 여유량 안쪽 계정이라도 쓴다.
        assert_eq!(choose(&[tight.clone()], "anthropic", "claude-fable-5-1", None, true, &none, &[], &[], 10.0, now), Some(0));
        // 진행 중인 대화는 캐시를 지키려고 여유량 안쪽이어도 같은 계정에 둔다.
        let mut stickies = HashMap::new();
        stickies.insert("s".into(), Sticky { key: "tight".into(), model: "claude-fable-5-1".into(), cwd: None, last_used: now, requests: 3 });
        assert_eq!(choose(&pool, "anthropic", "claude-fable-5-1", Some("s"), true, &stickies, &[], &[], 10.0, now), Some(0));
        // 고정 계정의 해당 모델 한도가 소진되면 그때 옮긴다.
        let spent = candidate("tight", vec![bucket("7d", None, 78.0, DAY, now), bucket("fable", Some("fable"), 100.0, DAY, now)]);
        assert_eq!(choose(&[spent, roomy.clone()], "anthropic", "claude-fable-5-1", Some("s"), true, &stickies, &[], &[], 10.0, now), Some(1));
        // 고정이 끝난 대화는 새 대화처럼 여유 있는 계정을 고른다.
        stickies.get_mut("s").unwrap().last_used = now - STICKY_MS - 1;
        assert_eq!(choose(&pool, "anthropic", "claude-fable-5-1", Some("s"), true, &stickies, &[], &[], 10.0, now), Some(1));
        stickies.get_mut("s").unwrap().last_used = now;
        // 여유 있는 계정이 없으면 고정을 유지한다.
        assert_eq!(choose(&[tight.clone()], "anthropic", "claude-fable-5-1", Some("s"), true, &stickies, &[], &[], 10.0, now), Some(0));
        // 배정에서 뺀 계정은 omp에서도 쓰지 않는다.
        let off = Candidate { enabled: false, ..roomy };
        assert_eq!(choose(&[off], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 10.0, now), None);
    }

    /// 쉰 지 5분(캐시 수명) 이상 된 대화만, 여유량 안쪽 구독 계정에서 여유 있는 다른 구독 계정으로 옮긴다.
    #[test]
    fn idle_conversation_moves_off_reserve_account_only_when_cache_is_cold_and_roomy_alternative_exists() {
        let now = 1_000_000_000_000;
        let model = "claude-opus-5-5";
        let tight = candidate("tight", vec![bucket("7d", None, 95.0, 3 * DAY, now)]);
        let roomy = candidate("roomy", vec![bucket("7d", None, 40.0, 5 * DAY, now)]);
        let pool = [tight.clone(), roomy.clone()];
        let sticky = |key: &str, idle: i64| {
            let mut stickies = HashMap::new();
            stickies.insert("s".to_owned(), Sticky { key: key.into(), model: model.into(), cwd: None, last_used: now - idle, requests: 5 });
            stickies
        };
        // 5분 이상 쉬었고 여유 있는 대안이 있으면 새 선택(roomy)으로 옮긴다.
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), true, &sticky("tight", STICKY_MOVE_IDLE_MS), &[], &[], 10.0, now), Some(1));
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), true, &sticky("tight", 30 * 60_000), &[], &[], 10.0, now), Some(1));
        // 5분 미만이면 캐시가 따뜻하므로 머문다.
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), true, &sticky("tight", STICKY_MOVE_IDLE_MS - 1), &[], &[], 10.0, now), Some(0));
        // 여유 있는 대안이 없으면(여유량 안쪽 계정뿐, 또는 대안이 소진·차단) 머문다.
        assert_eq!(choose(&[tight.clone()], "anthropic", model, Some("s"), true, &sticky("tight", 30 * 60_000), &[], &[], 10.0, now), Some(0));
        let tight_two = candidate("tight2", vec![bucket("7d", None, 92.0, 3 * DAY, now)]);
        assert_eq!(choose(&[tight.clone(), tight_two], "anthropic", model, Some("s"), true, &sticky("tight", 30 * 60_000), &[], &[], 10.0, now), Some(0));
        let blocks = [Block { key: "roomy".into(), scope: None, until: now + 60_000, observed_at: now, reason: "test".into(), quota: false, estimate: false }];
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), true, &sticky("tight", 30 * 60_000), &blocks, &[], 10.0, now), Some(0));
        // 안전 여유량이 0이면 여유량 안쪽이라는 개념이 없으므로 옮기지 않는다.
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), true, &sticky("tight", 30 * 60_000), &[], &[], 0.0, now), Some(0));
        // 여유 있는 계정에 붙은 대화는 오래 쉬어도 그대로다.
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), true, &sticky("roomy", 30 * 60_000), &[], &[], 10.0, now), Some(1));
        // 리셋 전 사용 후보(소비 균형)는 여유량 안쪽이어도 옮기지 않는다.
        let window = 48 * 3_600_000;
        let rush = Candidate { balanced: true, use_before_reset_ms: window, ..candidate("near", vec![bucket("7d", None, 96.0, DAY * 2 / 3, now)]) };
        let roomy_balanced = Candidate { balanced: true, use_before_reset_ms: window, ..roomy.clone() };
        assert_eq!(choose(&[rush, roomy_balanced], "anthropic", model, Some("s"), true, &sticky("near", 30 * 60_000), &[], &[], 10.0, now), Some(0));
        // 보조 요청(turn=false)은 옮기지 않고 고정 계정을 따른다. 같은 조건의 turn 요청은 옮긴다.
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), false, &sticky("tight", 30 * 60_000), &[], &[], 10.0, now), Some(0));
        assert_eq!(choose(&pool, "anthropic", model, Some("s"), true, &sticky("tight", 30 * 60_000), &[], &[], 10.0, now), Some(1));
    }

    /// 소비 균형: 새 대화를 여유가 가장 큰 계정 하나에 몰지 않고 여유에 비례해 나눈다. 다른 기기의 대화도 함께 센다.
    #[test]
    fn balanced_choice_shares_new_conversations_by_headroom_and_counts_other_devices() {
        let now = 1_000_000_000_000;
        let model = "claude-opus-5-5";
        // 리셋까지 3.5일(주기의 절반): 여유 1.6, 0.8, 0.8.
        let account = |key: &str, used: f64, elsewhere: usize| Candidate { balanced: true, elsewhere, ..candidate(key, vec![bucket("7d", None, used, 7 * DAY / 2, now)]) };
        let spread = |pool: &[Candidate], count: usize| {
            let mut stickies = HashMap::new();
            let mut got = vec![0; pool.len()];
            for id in 0..count {
                let session = format!("s{id}");
                let index = choose(pool, "anthropic", model, Some(&session), true, &stickies, &[], &[], 5.0, now).unwrap();
                got[index] += 1;
                stickies.insert(session, Sticky { key: pool[index].key.clone(), model: model.into(), cwd: None, last_used: now, requests: 1 });
            }
            got
        };
        assert_eq!(spread(&[account("a", 20.0, 0), account("b", 60.0, 0), account("c", 60.0, 0)], 20), [10, 5, 5]);
        // 다른 기기가 a를 이미 8개 쓰고 있으면 이 기기는 나머지를 먼저 채운다.
        assert_eq!(spread(&[account("a", 20.0, 8), account("b", 60.0, 0), account("c", 60.0, 0)], 8), [0, 4, 4]);
        // 리셋이 1시간 남아 여유가 수십 배여도 모두 몰아주지 않는다.
        let last_hour = Candidate { balanced: true, ..candidate("a", vec![bucket("7d", None, 40.0, 3_600_000, now)]) };
        assert_eq!(spread(&[last_hour, account("b", 50.0, 0)], 10), [8, 2]);
        // 진행 중인 대화는 다른 기기가 몰려도 옮기지 않는다.
        let stickies = HashMap::from([("s".to_owned(), Sticky { key: "a".into(), model: model.into(), cwd: None, last_used: now, requests: 1 })]);
        assert_eq!(choose(&[account("a", 60.0, 50), account("b", 20.0, 0)], "anthropic", model, Some("s"), true, &stickies, &[], &[], 5.0, now), Some(0));
    }

    /// 다른 기기의 대화 수 때문에 구독 대신 돈이 드는 경로(크레딧·API 키)를 고르지 않는다. 초기화권 계정의 우선 배정도 그대로다.
    #[test]
    fn other_devices_never_push_work_onto_paid_routes_or_off_coupon_accounts() {
        let now = 1_000_000_000_000;
        let model = "gpt-6-astra";
        let none = HashMap::new();
        for balanced in [false, true] {
            let plan = Candidate { balanced, elsewhere: 40, ..candidate("plan", vec![bucket("7d", None, 20.0, 5 * DAY, now)]) };
            let credits = Candidate { balanced, paid_fallback: Some(300_000), parallel: true, ..candidate("credit", vec![bucket("7d", None, 100.0, DAY, now)]) };
            let key = Candidate { balanced, parallel: true, ..api_key_candidate("openai|openai-apikey:aaaaaaaaaaaa", Some(300_000)) };
            assert_eq!(choose(&[key, credits, plan.clone()], "openai-codex", model, None, true, &none, &[], &[], 5.0, now), Some(2));
            let coupon = Candidate { balanced, elsewhere: 40, coupon_expires_at: Some(now + DAY), ..candidate("coupon", vec![bucket("7d", None, 60.0, 5 * DAY, now)]) };
            assert_eq!(choose(&[Candidate { elsewhere: 0, ..plan }, coupon], "openai-codex", model, None, true, &none, &[], &[], 5.0, now), Some(1));
        }
    }

    /// 허브와 주고받은 대화 수가 후보에 실리고, 오래되면 쓰지 않는다. 보낸 본문에는 계정 별칭과 숫자만 있다.
    #[test]
    fn load_from_other_devices_reaches_candidates_only_while_fresh_and_carries_no_identity() {
        let h = harness(Duration::from_secs(10));
        let probe = hub_gateway("http://x", "acc-9", 1);
        let (key, identity) = (probe.key(), probe.identity.clone());
        let reply = json!({"active": {account_key(&identity): 7}}).to_string();
        let (url, served) = fake_hub(vec![format!("HTTP/1.1 200 OK\r\nx-ojak-hub: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())]);
        write_hub_client(&h.bridge.paths.home, &url);
        let gateway = hub_gateway(&url, "acc-9", 1);
        let now = now_ms();
        {
            let mut state = h.bridge.state();
            for (id, idle) in [("a", 0), ("b", 60_000), ("old", ACTIVE_MS)] {
                state.sessions.insert(id.into(), Sticky { key: key.clone(), model: "m".into(), cwd: Some("/secret".into()), last_used: now - idle, requests: 1 });
            }
            state.gateways = vec![gateway];
        }
        h.bridge.exchange_load();
        let sent = served.join().unwrap().remove(0);
        assert!(sent.starts_with("POST /hub/v1/load "));
        let body: Value = serde_json::from_str(sent.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body, json!({"active": {account_key(&identity): 2}}));
        let elsewhere = |now: i64| {
            let paid = PaidPolicy::of(&Default::default(), Default::default());
            h.bridge.candidates("anthropic", "claude-opus-5-5", &[], &BTreeMap::new(), &paid, now).into_iter().find(|(candidate, _)| candidate.key == key).unwrap().0.elsewhere
        };
        assert_eq!(elsewhere(now_ms()), 7);
        assert_eq!(elsewhere(now_ms() + LOAD_FRESH_MS), 0);
        assert!(hub_load(Some(&h.bridge), &json!({"active": {"someone@example.test": 1}})).is_err());
    }

    #[test]
    fn auth_required_message_mentions_claude_api_only_for_anthropic() {
        let claude = auth_required_message("anthropic");
        assert!(claude.contains("Claude API 전환 설정"));
        let codex = auth_required_message("openai-codex");
        assert!(codex.contains("openai-codex") && codex.contains("로그인을 확인해 주세요") && !codex.contains("Claude"));
    }

    /// 소비 균형의 "리셋 전 사용": 주간 96% 사용·리셋 임박 계정은 안전 여유량 안쪽이어도 새 대화를 먼저 받는다.
    /// 스마트(`balanced:false`·창 0)는 그대로 여유 있는 계정을 고르고, 리셋이 멀거나 소진·차단·장애·5시간 과열 계정은 이 규칙으로 고르지 않으며 진행 중 대화는 옮기지 않는다.
    #[test]
    fn expiry_balanced_uses_reserve_leftover_near_reset_only_for_new_conversations() {
        let now = 1_000_000_000_000;
        let window = 48 * 3_600_000;
        let rush = |key: &str, buckets: Vec<QuotaBucket>| Candidate { balanced: true, use_before_reset_ms: window, ..candidate(key, buckets) };
        let near = rush("near", vec![bucket("7d", None, 96.0, DAY * 2 / 3, now)]);
        let roomy = rush("roomy", vec![bucket("7d", None, 40.0, 5 * DAY, now)]);
        let none = HashMap::new();
        let model = "claude-opus-5-5";
        for pool in [[near.clone(), roomy.clone()], [roomy.clone(), near.clone()]] {
            let near_index = pool.iter().position(|candidate| candidate.key == "near").unwrap();
            let roomy_index = 1 - near_index;
            // 소비 균형: 남은 4%를 먼저 쓴다. 안전 여유량이 0이면 규칙이 필요 없고 기존 소비 균형 점수(여유 있는 계정)가 이긴다.
            assert_eq!(choose(&pool, "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(near_index));
            assert_eq!(choose(&pool, "anthropic", model, None, true, &none, &[], &[], 0.0, now), Some(roomy_index));
            // 스마트·소비 순서: `balanced:false`·창 0이면 기존 안전 여유량 규칙 그대로 roomy.
            let plain = pool.clone().map(|candidate| Candidate { balanced: false, use_before_reset_ms: 0, ..candidate });
            assert_eq!(choose(&plain, "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(roomy_index));
            // 창이 0이면(= 이 규칙 꺼짐) `balanced`여도 안전 여유량을 지킨다.
            let off = pool.clone().map(|candidate| Candidate { use_before_reset_ms: 0, ..candidate });
            assert_eq!(choose(&off, "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(roomy_index));
        }
        // 리셋이 창(48시간) 밖이면 여유량을 지킨다. 창 안쪽 경계는 포함이다.
        let far = rush("near", vec![bucket("7d", None, 96.0, 6 * DAY, now)]);
        assert_eq!(choose(&[far, roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        let edge = rush("near", vec![bucket("7d", None, 96.0, window, now)]);
        assert_eq!(choose(&[edge, roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(0));
        let beyond = rush("near", vec![bucket("7d", None, 96.0, window + 1, now)]);
        assert_eq!(choose(&[beyond, roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        // 소진된 계정은 절대 고르지 않는다.
        let spent = rush("near", vec![bucket("7d", None, 100.0, DAY / 2, now)]);
        assert_eq!(choose(&[spent.clone(), roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        assert_eq!(choose(&[spent], "anthropic", model, None, true, &none, &[], &[], 10.0, now), None);
        // 요청 모델의 전용 한도가 소진이면 공용 한도가 곧 리셋돼도 그 모델은 받지 않는다.
        let model_spent = rush("near", vec![bucket("7d", None, 96.0, DAY / 2, now), bucket("fable", Some("fable"), 100.0, 2 * DAY, now)]);
        assert_eq!(choose(&[model_spent.clone(), roomy.clone()], "anthropic", "claude-fable-5-1", None, true, &none, &[], &[], 10.0, now), Some(1));
        // 5시간 한도가 뜨겁거나(85%+) 안전 여유량 안쪽이면 이 규칙으로 앞서지 못한다. 덜 쓴 5시간 한도는 상관없다.
        let hot = rush("near", vec![bucket("7d", None, 96.0, DAY / 2, now), bucket("5h", None, 90.0, DAY / 10, now)]);
        assert_eq!(choose(&[hot, roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        let warm = rush("near", vec![bucket("7d", None, 96.0, DAY / 2, now), bucket("5h", None, 60.0, DAY / 10, now)]);
        assert_eq!(choose(&[warm, roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(0));
        // 차단·장애·배정에서 뺀 계정, 이미 시도한 계정은 후보가 아니다.
        let blocks = [block("near", None, now + 60_000, false, false)];
        assert_eq!(choose(&[near.clone(), roomy.clone()], "anthropic", model, None, true, &none, &blocks, &[], 10.0, now), Some(1));
        let down = Candidate { healthy: false, ..near.clone() };
        assert_eq!(choose(&[down, roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        let excluded = Candidate { enabled: false, ..near.clone() };
        assert_eq!(choose(&[excluded, roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        assert_eq!(choose(&[near.clone(), roomy.clone()], "anthropic", model, None, true, &none, &[], &["near".into()], 10.0, now), Some(1));
        // 리셋이 더 이른 계정이 먼저다. 등록 순서와 무관하다.
        let sooner = rush("sooner", vec![bucket("7d", None, 97.0, DAY / 4, now)]);
        assert_eq!(choose(&[near.clone(), sooner.clone(), roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        assert_eq!(choose(&[sooner.clone(), near.clone(), roomy.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(0));
        // 진행 중인 대화는 그대로다: roomy에 붙은 대화는 near가 리셋 임박이어도 옮기지 않고, near에 붙은 대화도 그대로 near다.
        let mut stickies = HashMap::new();
        stickies.insert("s".into(), Sticky { key: "roomy".into(), model: model.into(), cwd: None, last_used: now, requests: 4 });
        assert_eq!(choose(&[near.clone(), roomy.clone()], "anthropic", model, Some("s"), true, &stickies, &[], &[], 10.0, now), Some(1));
        stickies.get_mut("s").unwrap().key = "near".into();
        assert_eq!(choose(&[near.clone(), roomy.clone()], "anthropic", model, Some("s"), true, &stickies, &[], &[], 10.0, now), Some(0));
        // 고정이 끝난 대화는 새 대화처럼 규칙을 적용받는다.
        stickies.get_mut("s").unwrap().key = "roomy".into();
        stickies.get_mut("s").unwrap().last_used = now - STICKY_MS - 1;
        assert_eq!(choose(&[near.clone(), roomy.clone()], "anthropic", model, Some("s"), true, &stickies, &[], &[], 10.0, now), Some(0));
        // 공급자 수동 배정 계정은 새 대화에서 여전히 먼저다.
        let pinned = Candidate { pinned: true, ..roomy.clone() };
        assert_eq!(choose(&[near.clone(), pinned], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
        // 구독 한도가 남은 계정이 있으면 유료 경로(추가 사용량·API 키)는 이 규칙으로 열리지 않는다.
        let paid = Candidate { paid_fallback: Some(900_000), ..near.clone() };
        let api = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH));
        assert_eq!(choose(&[paid, roomy.clone(), api.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(0));
        assert_eq!(choose(&[near.clone(), api.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(0));
        // 선제 API 후보가 일정보다 앞서 있어도 리셋 직전 구독 잔량이 먼저다. 규칙이 해당 없으면(창 밖) 기존대로 API가 받는다.
        let proactive = proactive_key(KEY_A, 1.2, 100.0);
        assert_eq!(choose(&[near.clone(), proactive.clone()], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(0));
        let far = rush("near", vec![bucket("7d", None, 96.0, 6 * DAY, now)]);
        assert_eq!(choose(&[far, proactive], "anthropic", model, None, true, &none, &[], &[], 10.0, now), Some(1));
    }

    #[test]
    fn limit_detection_distinguishes_quota_from_rate_limit_and_success() {
        assert_eq!(limit_signal(b"HTTP/1.1 429 Too Many Requests\r\n\r\n", b"{\"error\":\"slow down\"}"), Some(Limit { quota: false, retry_ms: None }));
        // 2026-09-27 실측: Fable 주간 소진이 200 스트림의 오류 이벤트 + rate_limit_error + 5일 대기로 왔다.
        let fable = b"event: error\ndata: {\"message\":\"429 {\\\"type\\\":\\\"error\\\",\\\"error\\\":{\\\"type\\\":\\\"rate_limit_error\\\",\\\"message\\\":\\\"This request would exceed your account's rate limit.\\\"}} retry-after-ms=461826000\"}\n\n";
        assert_eq!(limit_signal(b"HTTP/1.1 200 OK\r\n\r\n", fable), Some(Limit { quota: true, retry_ms: Some(461_826_000) }));
        // 짧은 대기의 속도 제한은 잠깐만 막는다.
        assert_eq!(limit_signal(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 20\r\n\r\n", b"{}"), Some(Limit { quota: false, retry_ms: Some(20_000) }));
        // 정상 본문에 "rate limit"이라는 단어가 있어도 오류가 아니면 한도가 아니다.
        assert_eq!(limit_signal(b"HTTP/1.1 200 OK\r\n\r\n", b"event: text\ndata: {\"delta\":\"about rate limit design\"}\n\n"), None);
        assert_eq!(
            limit_signal(b"HTTP/1.1 200 OK\r\n\r\n", b"event: error\ndata: {\"message\":\"The usage limit has been reached\"}\n\n"),
            Some(Limit { quota: true, retry_ms: None })
        );
        assert_eq!(limit_signal(b"HTTP/1.1 200 OK\r\n\r\n", b"event: start\ndata: {}\n\n"), None);
    }

    // omp 18.18의 canonical 준비 이벤트와 긴 대기를 알리는 한도 오류.
    const PI_EMPTY_START: &str = "data: {\"type\":\"start\",\"partial\":{\"role\":\"assistant\",\"content\":[],\"usage\":{\"input\":0,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":0}}}\n\n";
    const PI_QUOTA_ERROR: &str = "data: {\"type\":\"error\",\"reason\":\"error\",\"error\":{\"stopReason\":\"error\",\"errorStatus\":429,\"errorMessage\":\"429 rate_limit_error retry-after-ms=117108000\"}}\n\n";

    #[test]
    fn preflight_skips_only_empty_start_and_limits_only_before_output() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        assert!(!first_event_ready(head, PI_EMPTY_START.as_bytes()));
        let rejected = format!("{PI_EMPTY_START}{PI_QUOTA_ERROR}");
        assert_eq!(limit_signal(head, rejected.as_bytes()), Some(Limit { quota: true, retry_ms: Some(117_108_000) }));
        assert_eq!(limit_signal(head, rejected[..rejected.len() - 1].as_bytes()), None);
        let boundaries = [
            "data: {\"type\":\"text_delta\",\"delta\":\"visible\",\"partial\":{\"type\":\"error\",\"errorMessage\":\"rate_limit\"}}\n\n",
            "data: {\"type\":\"thinking_delta\",\"delta\":\"reasoning\"}\n\n",
            "data: {\"type\":\"toolcall_start\",\"toolCall\":{\"name\":\"write\"}}\n\n",
            "data: {\"type\":\"future_event\"}\n\n",
            "data: {\"type\":\"start\",\"partial\":{\"content\":[]}}\n\n",
            "data: {\"type\":\"start\",\"partial\":{\"content\":[{\"type\":\"text\",\"text\":\"visible\"}],\"usage\":{\"input\":0,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":0}}}\n\n",
            "data: {\"type\":\"start\",\"partial\":{\"content\":[],\"usage\":{\"input\":1,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":1}}}\n\n",
        ];
        for boundary in boundaries {
            let body = format!("{PI_EMPTY_START}{boundary}{PI_QUOTA_ERROR}");
            assert_eq!(first_event_frame(body.as_bytes()), Some(boundary.as_bytes()));
            assert_eq!(limit_signal(head, body.as_bytes()), None, "must not replay after {boundary}");
        }
    }

    #[test]
    fn peek_reads_past_leading_keepalive_even_when_split_across_chunks() {
        let error: &[u8] = b"event: error\ndata: {\"message\":\"429 rate_limit_error retry-after-ms=461826000\"}\n\n";
        // (이름, 서버가 한 번에 보낼 조각들). 조각 사이에 쉬어 읽기가 여러 번 나뉘게 한다.
        let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
            ("one keepalive chunk", vec![b"d\r\n: keepalive\n\n\r\n".to_vec(), chunk(error, None)]),
            ("keepalive split across two chunks", vec![b"5\r\n: kee\r\n".to_vec(), b"8\r\npalive\n\n\r\n".to_vec(), chunk(error, None)]),
            ("error JSON split across chunks", vec![chunk(b": keepalive\n\n", None), chunk(&error[..30], None), chunk(&error[30..], None)]),
            ("limit marker split inside rate_limit", vec![chunk(b": keepalive\n\n", None), chunk(&error[..40], None), chunk(&error[40..], None)]),
            ("chunk extensions", vec![chunk(b": keepalive\n\n", Some("x=1")), chunk(error, Some("name=\"v\""))]),
            ("size line split across reads", vec![b"d".to_vec(), b"\r\n: keepalive\n\n\r\n".to_vec(), chunk(error, None)]),
            ("empty pi start before rejection", vec![chunk(PI_EMPTY_START.as_bytes(), None), chunk(error, None)]),
        ];
        for (name, parts) in cases {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
                for part in parts {
                    socket.write_all(&part).unwrap();
                    socket.flush().unwrap();
                    std::thread::sleep(Duration::from_millis(30));
                }
                std::thread::sleep(Duration::from_millis(200));
            });
            let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (head, peek) = peek_response(&mut stream).unwrap();
            assert_eq!(limit_signal(&head, &peek_body(&head, &peek)), Some(Limit { quota: true, retry_ms: Some(461_826_000) }), "{name}");
            server.join().unwrap();
        }
        // chunked가 아닌 응답은 원본 그대로 본다: 주석만이면 아직이고, 주석 뒤 실제 프레임이나 일반 오류 본문이면 준비됐다.
        let plain = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";
        assert!(!first_event_ready(plain, b": keepalive\n\n"));
        assert!(first_event_ready(plain, b": keepalive\n\nevent: start\ndata: {}\n\n"));
        assert!(first_event_ready(b"HTTP/1.1 429 Too Many Requests\r\n\r\n", b"{\"error\":\"slow down\"}\n\n"));
        // 덜 도착한 chunk는 이벤트로 세지 않는다.
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(!first_event_ready(chunked, b"5\r\n: kee\r\n8\r\npalive\n\n\r\n"));
        assert!(!first_event_ready(chunked, b"20\r\nevent: error\ndata: {\"mes"));
        // 줄바꿈 하나로 끝난 줄만 받았으면 프레임이 아직 끝나지 않았다(빈 줄 `\n\n`이 와야 한다).
        assert!(first_event_frame(b"event: error\n").is_none());
        assert!(first_event_frame(b": keepalive\n\nevent: error\ndata: {}\n").is_none());
        assert!(first_event_frame(b"event: error\r\ndata: {}\r\n\r\n").is_some());
    }

    /// keepalive 뒤 한도 오류 스트림을 모든 바이트 위치에서 두 chunk로 나눠도, 풀어낸 본문의 첫 이벤트 판정과 한도 판정이 같아야 한다.
    /// 앞쪽 chunk만 받은 시점에는(오류 프레임이 덜 왔으면) 아직 준비되지 않았다고 봐야 peek가 더 읽는다.
    #[test]
    fn first_event_detection_holds_for_every_chunk_split_position() {
        let stream = format!(": keepalive\n\n{PI_EMPTY_START}{PI_QUOTA_ERROR}");
        let stream = stream.as_bytes();
        let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        for at in 1..stream.len() {
            let first = chunk(&stream[..at], None);
            let mut both = first.clone();
            both.extend_from_slice(&chunk(&stream[at..], None));
            // 첫 chunk만 받은 경우: 오류 프레임의 끝(마지막 바이트)이 아직 없으므로 준비되지 않았다.
            assert!(!first_event_ready(head, &first), "split at {at}: first chunk alone must not be a complete event");
            assert!(first_event_ready(head, &both), "split at {at}");
            assert_eq!(limit_signal(head, &peek_body(head, &both)), Some(Limit { quota: true, retry_ms: Some(117_108_000) }), "split at {at}");
        }
    }

    fn chunk(data: &[u8], extension: Option<&str>) -> Vec<u8> {
        let mut out = match extension {
            Some(extension) => format!("{:x};{extension}\r\n", data.len()).into_bytes(),
            None => format!("{:x}\r\n", data.len()).into_bytes(),
        };
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
        out
    }

    #[test]
    fn usage_line_round_trip_omits_email_and_bounds_model() {
        let identity = "email:person@example.com|org:org-1";
        let key = account_key(identity);
        assert_eq!(key.len(), 12);
        assert!(key.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(account_key("email:other@example.com|org:org-1"), key);
        let model = "claude-opus\n5 injected -> anthropic|email:evil@x.io|org:z";
        let line = format_usage_line(1_700_000_000_000, "anthropic", model, "abcd\n1234", true, 3, &key, true, false);
        assert!(!line.contains('@'));
        assert!(!line.contains("email:"));
        assert!(!line.contains("org:"));
        assert!(!line.contains('\n'));
        assert!(line.len() < 400);
        let (at, provider, parsed_model, account, session, turn) = parse_usage_line(&line).unwrap();
        assert_eq!(at, 1_700_000_000_000);
        assert_eq!(provider, "anthropic");
        assert!(!parsed_model.contains(' '));
        assert!(parsed_model.len() <= 128);
        assert_eq!(account, key.as_str());
        assert_eq!(session, "abcd1234");
        assert!(turn);
        assert!(line.ends_with(" reserve-fallback"));
        assert!(parse_usage_line("1 anthropic/m session=a turn=true tools=1 -> anthropic|email:a@x.io|org:o").is_none());
    }

    #[test]
    fn sticky_map_evicts_oldest_past_cap() {
        let now = 1_000_000;
        let mut sessions = HashMap::new();
        for index in 0..=MAX_STICKY_SESSIONS {
            sessions.insert(
                format!("s{index}"),
                Sticky { key: "a".into(), model: "m".into(), cwd: None, last_used: now + index as i64, requests: 1 },
            );
        }
        retain_sessions(&mut sessions, now + 10_000);
        assert_eq!(sessions.len(), MAX_STICKY_SESSIONS);
        assert!(!sessions.contains_key("s0"));
        assert!(sessions.contains_key(&format!("s{MAX_STICKY_SESSIONS}")));
        sessions.insert(
            "expired".into(),
            Sticky { key: "a".into(), model: "m".into(), cwd: None, last_used: now - 25 * 60 * 60_000, requests: 1 },
        );
        retain_sessions(&mut sessions, now + 10_000);
        assert!(!sessions.contains_key("expired"));
        assert!(sessions.len() <= MAX_STICKY_SESSIONS);
    }

    #[cfg(unix)]
    #[test]
    fn gateway_log_is_private_and_rotates() {
        let dir = std::env::temp_dir().join(format!("aam-gwlog-{}", aam_protocol::new_id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bridge-gateway-4101.log");
        {
            let mut file = open_bounded_log(&path).unwrap();
            use std::io::Write;
            writeln!(file, "ok").unwrap();
        }
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        fs::write(&path, vec![b'x'; (LOG_ROTATE_BYTES as usize) + 8]).unwrap();
        let _ = open_bounded_log(&path).unwrap();
        assert!(path.with_extension("log.1").exists());
        assert!(fs::metadata(&path).unwrap().len() < LOG_ROTATE_BYTES);
        let link = dir.join("link.log");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(open_bounded_log(&link).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_ojak_logins_keep_only_the_newest_per_provider() {
        let rows = vec![
            json!({"id": 20, "provider": "ojak-codex"}), json!({"id": 31, "provider": "ojak-codex"}),
            json!({"id": 25, "provider": "ojak-claude"}), json!({"id": 2, "provider": "openai-codex"}),
            json!({"id": 15, "provider": "aam-claude"}),
        ];
        // 원래 공급자 로그인과 이전 aam-* 로그인은 건드리지 않는다.
        assert_eq!(duplicate_ojak_logins(&rows), vec![20]);
    }

    #[test]
    fn missing_ojak_logins_follow_running_upstreams_and_skip_existing() {
        let owned = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect::<Vec<_>>();
        let logged_in = owned(&["anthropic", "openai-codex", "google-antigravity", "xai-oauth", "ojak-codex"]);
        let running = owned(&["anthropic", "openai-codex", "google-antigravity", "xai-oauth"]);
        assert_eq!(missing_ojak_logins(&logged_in, &running), vec!["ojak-claude", "ojak-antigravity", "ojak-grok"]);
        // 이미 로그인된 공급자와, gateway가 아직 없는 공급자는 올리지 않는다.
        assert!(missing_ojak_logins(&owned(&["ojak-claude"]), &owned(&["anthropic"])).is_empty());
        assert!(missing_ojak_logins(&owned(&["anthropic"]), &[]).is_empty());
        // 이전 ID 로그인은 gateway가 없어도 새 ID로 맞춘다. 사용자 항목은 지우지 않는다.
        assert_eq!(missing_ojak_logins(&owned(&["aam-zai"]), &[]), vec!["ojak-zai"]);
    }

    #[test]
    fn subject_scoped_grok_account_respects_exclusion_and_manual_pin() {
        let gateway = Gateway {
            provider: "xai-oauth".into(), identity: "account:subject-a".into(),
            email: "account:subject-a".into(), org: String::new(), native_account: None, api_credit: false, native_port: 0, hub: None,
            port: 0, child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        };
        let account = Account {
            id: "grok-a".into(), tool: "omp".into(), provider: "xai".into(),
            email: Some("person@example.test".into()),
            identity_key: Some("xai-oauth|subject:subject-a|workspace:".into()),
            enabled: false, ..Account::default()
        };
        let (_, enabled, pinned, _) = account_view(&gateway, std::slice::from_ref(&account), Some(&account), &PaidPolicy::default(), 0);
        assert!(!enabled);
        assert!(pinned);
        let mut other = account.clone();
        other.identity_key = Some("xai-oauth|subject:subject-b|workspace:".into());
        let (_, enabled, pinned, _) = account_view(&gateway, std::slice::from_ref(&other), Some(&other), &PaidPolicy::default(), 0);
        assert!(enabled);
        assert!(!pinned);
    }

    /// 같은 계정을 본 두 행: 공식 CLI(신선한 주간 한도만)와 예전 omp 관측(5시간 한도가 소진으로 남음).
    fn five_hour_rows(now: i64, official_age: i64) -> [Account; 2] {
        let official = bucket("7d", None, 30.0, 3 * DAY, now - official_age);
        let old_five = bucket("5h", None, 100.0, DAY / 10, now - 600_000);
        let row = |tool: &str, buckets: Vec<QuotaBucket>| Account {
            id: tool.into(), provider: "anthropic".into(), tool: tool.into(), email: Some("person@example.test".into()),
            enabled: true, buckets, ..Account::default()
        };
        [row("claude", vec![official]), row("omp", vec![old_five])]
    }
    fn anthropic_gateway() -> Gateway {
        Gateway {
            provider: "anthropic".into(), identity: "person@example.test".into(), email: "person@example.test".into(), org: String::new(),
            native_account: None, api_credit: false, native_port: 0, hub: None, port: 0, child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }
    }

    #[test]
    fn five_hour_window_dropped_by_a_newer_observation_no_longer_blocks_the_account() {
        let now = 1_000_000_000_000;
        let gateway = anthropic_gateway();
        let none = HashMap::new();
        // 인증된 Ultra처럼 새 관측에 5시간 창이 없으면, 예전 관측에 남은 소진된 5시간 한도는 계정을 막지 않는다.
        let rows = five_hour_rows(now, 30_000);
        let (buckets, _, _, _) = account_view(&gateway, &rows, None, &PaidPolicy::default(), now);
        assert!(buckets.iter().all(|bucket| !scheduler::short_window(bucket)), "{buckets:?}");
        assert_eq!(choose(&[candidate("a", buckets)], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 0.0, now), Some(0));
        // 새 관측이 없는(공식 관측이 낡은) 계정의 5시간 한도는 그대로 남아 막는다.
        let rows = five_hour_rows(now, 2 * 3_600_000);
        let (buckets, _, _, _) = account_view(&gateway, &rows, None, &PaidPolicy::default(), now);
        assert!(buckets.iter().any(|bucket| scheduler::short_window(bucket)));
        assert_eq!(choose(&[candidate("a", buckets)], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 0.0, now), None);
        // 새 관측도 5시간 한도를 보고하면(다른 ID) 5시간 창은 여전히 있는 것이다.
        let mut rows = five_hour_rows(now, 30_000);
        rows[0].buckets.push(bucket("5h-official", None, 10.0, DAY / 10, now));
        let (buckets, _, _, _) = account_view(&gateway, &rows, None, &PaidPolicy::default(), now);
        assert!(buckets.iter().any(|bucket| bucket.id == "5h"));
    }

    #[test]
    fn absent_five_hour_window_is_no_pressure_and_a_hot_one_still_goes_last() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let weekly_only = candidate("ultra", vec![bucket("7d", None, 30.0, 3 * DAY, now)]);
        let calm = candidate("max-calm", vec![bucket("5h", None, 20.0, DAY / 5, now), bucket("7d", None, 30.0, 3 * DAY, now)]);
        let hot = candidate("max-hot", vec![bucket("5h", None, 88.0, DAY / 5, now), bucket("7d", None, 30.0, 3 * DAY, now)]);
        assert_eq!(primary_used(&weekly_only.buckets, "claude-opus-5-5"), 0.0);
        // 5시간 한도가 없다고 후보에서 빠지거나 미확인이 되지 않는다.
        assert_eq!(choose(&[weekly_only.clone()], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 10.0, now), Some(0));
        // 단기 압박이 없는 것으로 본다: 85% 넘게 쓴 5시간 한도 계정보다 먼저, 덜 쓴 계정보다도 앞선다.
        assert_eq!(choose(&[hot.clone(), weekly_only.clone()], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 10.0, now), Some(1));
        assert_eq!(choose(&[calm, weekly_only.clone()], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 10.0, now), Some(1));
        // 소비 균형 모드도 같다.
        let balanced = |candidate: Candidate| Candidate { balanced: true, use_before_reset_ms: 48 * 3_600_000, ..candidate };
        assert_eq!(choose(&[balanced(hot), balanced(weekly_only.clone())], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 10.0, now), Some(1));
        assert_eq!(choose(&[balanced(weekly_only)], "anthropic", "claude-opus-5-5", None, true, &none, &[], &[], 10.0, now), Some(0));
    }

    // ───────────── 연결 예산·내부 broker listener (loopback, 임시 AAM_HOME, 실제 CLI 없음) ─────────────

    use std::net::SocketAddr;

    struct Harness {
        bridge: Arc<Bridge>,
        public: SocketAddr,
        native: SocketAddr,
        home: PathBuf,
        public_token: String,
        native_token: String,
    }
    impl Drop for Harness {
        fn drop(&mut self) {
            for gateway in &mut self.bridge.state().gateways {
                gateway.stop();
            }
            let _ = fs::remove_dir_all(&self.home);
        }
    }

    /// 운영 포트(4020/8765)와 사용자 홈의 토큰은 건드리지 않는다. listener는 모두 OS 할당 포트다.
    fn harness(request_timeout: Duration) -> Harness {
        harness_with(request_timeout, admission::Config::default())
    }

    fn harness_with(request_timeout: Duration, config: admission::Config) -> Harness {
        let home = std::env::temp_dir().join(format!("ojak-bridge-budget-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let paths = Paths { socket: home.join("service.sock"), database: home.join("state.db"), profiles: home.join("profiles"), home: home.clone() };
        let public_token = ensure_token(&paths).unwrap();
        let native_token = ensure_secret(&home.join("bridge-native.token")).unwrap();
        let service = Service::open(paths).unwrap();
        ensure_secret(&home.join("gateway.token")).unwrap();
        let bridge = Bridge::with_config(&service, request_timeout, config, Some(home.join("gateway.token")));
        bridge.enabled.store(true, Ordering::SeqCst);
        let public = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let native = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let (public_addr, native_addr) = (public.local_addr().unwrap(), native.local_addr().unwrap());
        bridge.serve(public, admission::Scope::Public);
        bridge.serve(native, admission::Scope::Native);
        Harness { bridge, public: public_addr, native: native_addr, home, public_token, native_token }
    }

    /// 이 계정 하나를 DB에 저장하고 native source로 등록한다. 요청 검증(최신 DB binding)을 통과하는 최소 계정이다.
    fn register_native(harness: &Harness, id: &str) {
        let account = Account {
            id: id.into(), tool: "claude".into(), provider: "anthropic".into(), enabled: true, auth_status: "authenticated".into(),
            email: Some("native@example.test".into()),
            identity_key: Some("anthropic|email:native@example.test|workspace:org-a".into()),
            profile_path: Some("/nonexistent/profile".into()), binary_path: Some("/nonexistent/claude".into()),
            ..Account::default()
        };
        {
            let store = harness.bridge.service.lock().unwrap();
            crate::store::save_account(&store.connection, &account).unwrap();
        }
        let (provider, identity) = native::identity(&account).unwrap();
        let source = Arc::new(native::Source::new(account, provider, identity, Arc::downgrade(&harness.bridge.service), Arc::clone(&harness.bridge.refresh_budget)));
        let mut sources = harness.bridge.native_sources.lock().unwrap();
        sources.insert(id.into(), source);
        harness.bridge.admission.set_native_profiles(sources.len());
    }

    fn exchange(address: SocketAddr, request: &str) -> String {
        let mut client = TcpStream::connect(address).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = client.write_all(request.as_bytes());
        let mut response = String::new();
        let _ = client.read_to_string(&mut response);
        response
    }
    fn get(address: SocketAddr, path: &str, token: Option<&str>) -> String {
        let auth = token.map_or(String::new(), |token| format!("Authorization: Bearer {token}\r\n"));
        exchange(address, &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Connection: close\r\n\r\n"))
    }
    fn post(address: SocketAddr, path: &str, token: &str, body: &str) -> String {
        exchange(address, &format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nX-Ojak-Admission: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()))
    }
    fn wait_idle(bridge: &Bridge) {
        for _ in 0..100 {
            let counts = bridge.admission.snapshot().counts;
            if counts.public == 0 && counts.native == 0 && counts.models == 0 && counts.polls == 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("permits were not returned: {:?}", bridge.admission.snapshot().counts);
    }

    #[test]
    fn native_broker_uses_its_own_ephemeral_listener_and_public_rejects_native_paths() {
        let h = harness(Duration::from_secs(5));
        register_native(&h, "acc");
        assert_ne!(h.native.port(), PORT);
        assert_ne!(h.native.port(), h.public.port());
        assert_eq!(h.bridge.native_port(), h.native.port());
        // 공개 listener에는 옛 /native 진입이 없다. 어떤 토큰이어도 같은 거절이다.
        for token in [None, Some(h.public_token.as_str()), Some(h.native_token.as_str())] {
            let response = get(h.public, "/native/acc/v1/snapshot", token);
            assert!(response.starts_with("HTTP/1.1 404 "), "{response}");
            assert!(!response.contains("credentials"));
        }
        // 내부 listener: 미인증·공개 토큰은 거부, 공개 모델 경로는 없다.
        assert!(get(h.native, "/native/acc/v1/snapshot", None).starts_with("HTTP/1.1 401 "));
        assert!(get(h.native, "/native/acc/v1/snapshot", Some(&h.public_token)).starts_with("HTTP/1.1 401 "));
        assert!(get(h.native, "/v1/models", Some(&h.public_token)).starts_with("HTTP/1.1 404 "));
        // 공개 모델 토큰은 반대로 공개 listener에서만 통하고 native 토큰은 거부된다.
        assert!(get(h.public, "/v1/providers", Some(&h.native_token)).starts_with("HTTP/1.1 401 "));
        assert!(get(h.public, "/v1/providers", Some(&h.public_token)).starts_with("HTTP/1.1 200 "));
        // 올바른 native 토큰 + 최신 DB binding이면 source가 처리한다. 모르는 profile은 404.
        assert!(post(h.native, "/native/acc/v1/credential/1/disable", &h.native_token, "").starts_with("HTTP/1.1 200 "));
        assert!(post(h.native, "/native/missing/v1/credential/1/disable", &h.native_token, "").starts_with("HTTP/1.1 404 "));
        // 계정이 제외되면 곧바로 거부한다.
        {
            let store = h.bridge.service.lock().unwrap();
            let mut account = accounts(&store.connection).unwrap().remove(0);
            account.enabled = false;
            crate::store::save_account(&store.connection, &account).unwrap();
        }
        let response = post(h.native, "/native/acc/v1/credential/1/disable", &h.native_token, "");
        assert!(response.starts_with("HTTP/1.1 409 "));
        assert!(response.contains("\"code\":\"ACCOUNT_DISABLED\""));
        wait_idle(&h.bridge);
    }

    #[test]
    fn gateway_source_url_uses_the_internal_port_not_the_public_one() {
        let home = std::env::temp_dir().join(format!("ojak-bridge-url-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let paths = Paths { socket: home.join("service.sock"), database: home.join("state.db"), profiles: home.join("profiles"), home: home.clone() };
        let mut gateway = Gateway {
            provider: "anthropic".into(), identity: "email:a@example.test|org:a".into(), email: String::new(), org: String::new(),
            native_account: Some("acc-1".into()), api_credit: false, native_port: 49_321, hub: None, port: 4101, child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        };
        let (url, token) = gateway_broker(&paths, &gateway).unwrap();
        assert_eq!(url, "http://127.0.0.1:49321/native/acc-1");
        assert!(!url.contains(&format!(":{PORT}/")));
        assert_eq!(token, read_secret(home.join("bridge-native.token")).unwrap());
        // 내부 포트를 아직 열지 못했으면 옛 공개 포트로 대신하지 않고 실패한다.
        gateway.native_port = 0;
        assert!(gateway_broker(&paths, &gateway).is_err());
        fs::remove_dir_all(home).unwrap();
    }

    /// 응답 목록을 차례로 내는 가짜 허브. 받은 요청(머리+본문)을 돌려준다. 실제 허브처럼 127.0.0.1의 평문 HTTP다.
    fn fake_hub(responses: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            responses.into_iter().map(|response| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut seen = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    if let Some(end) = head_end(&seen) {
                        let head = String::from_utf8_lossy(&seen[..end]).to_ascii_lowercase();
                        let length = head.lines().find_map(|line| line.strip_prefix("content-length:")).and_then(|value| value.trim().parse::<usize>().ok()).unwrap_or(0);
                        if seen.len() >= end + length {
                            break;
                        }
                    }
                    let read = stream.read(&mut chunk).unwrap();
                    seen.extend_from_slice(&chunk[..read]);
                }
                stream.write_all(response.as_bytes()).unwrap();
                String::from_utf8(seen).unwrap()
            }).collect()
        });
        (url, served)
    }
    /// 허브가 직접 만든 응답(`x-ojak-hub` 표시)과 Cloudflare가 대신 만든 응답(표시 없음).
    fn hub_reply(status: &str, marked: bool, extra: &str, body: &str) -> String {
        let marker = if marked { "x-ojak-hub: 1\r\n" } else { "" };
        format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{marker}{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }
    fn hub_client(url: &str) -> HubClient {
        HubClient { url: url.into(), device_id: "ab12cd34".into(), token: "device-key".into(), access_id: "0a1b.access".into(), access_secret: "cfast_Secret9".into(), joined_at: Some(1) }
    }
    fn write_hub_client(home: &Path, url: &str) {
        fs::write(home.join("hub-client.json"), json!({"version":1,"url":url,"deviceId":"ab12cd34","token":"device-key","accessClientId":"0a1b.access","accessClientSecret":"cfast_Secret9","joinedAt":1}).to_string()).unwrap();
    }
    fn hub_gateway(url: &str, account: &str, native_port: u16) -> Gateway {
        Gateway {
            provider: "anthropic".into(), identity: format!("email:{account}@example.test|org:o"), email: String::new(), org: String::new(),
            native_account: None, api_credit: false, native_port,
            hub: Some(HubBinding { url: url.into(), device_id: "ab12cd34".into(), account: account.into() }),
            port: 4101, child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }
    }

    /// 허브 계정 gateway는 허브가 아니라 이 서비스의 내부 listener를 broker로 받는다. 기기 키와 서비스 토큰은 gateway에 가지 않는다.
    #[test]
    fn hub_gateway_broker_is_the_local_relay_and_never_carries_hub_secrets() {
        let home = std::env::temp_dir().join(format!("ojak-hub-broker-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let paths = Paths { socket: home.join("service.sock"), database: home.join("state.db"), profiles: home.join("profiles"), home: home.clone() };
        write_hub_client(&home, "https://hub.example.com");
        let mut gateway = hub_gateway("https://hub.example.com", "acc-9", 49_321);
        let (url, token) = gateway_broker(&paths, &gateway).unwrap();
        assert_eq!(url, "http://127.0.0.1:49321/hub/acc-9");
        assert_eq!(token, read_secret(home.join("bridge-native.token")).unwrap());
        assert!(token != "device-key" && token != "cfast_Secret9");
        // 내부 포트가 아직 없으면 뜨지 않는다.
        gateway.native_port = 0;
        assert!(gateway_broker(&paths, &gateway).is_err());
        gateway.native_port = 49_321;
        // 다른 허브나 다른 기기로 바뀐 뒤에는 예전 연결로 띄우지 않는다. 연결을 끊은 뒤에도 마찬가지다.
        gateway.hub.as_mut().unwrap().device_id = "ffffffff".into();
        assert!(gateway_broker(&paths, &gateway).is_err());
        gateway.hub.as_mut().unwrap().device_id = "ab12cd34".into();
        fs::remove_file(home.join("hub-client.json")).unwrap();
        assert!(gateway_broker(&paths, &gateway).is_err());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn hub_account_list_tells_revoked_from_cloudflare_denial_from_outage_and_never_reads_a_malformed_list_as_empty() {
        let body = r#"{"accounts":[{"id":"acc-9","provider":"anthropic","identityKey":"email:a@example.test|org:a","accountKey":"000000000000"}]}"#;
        let (url, served) = fake_hub(vec![hub_reply("200 OK", true, "", body)]);
        let accounts = hub_accounts(&hub_client(&url)).ok().unwrap().0;
        assert!(accounts == vec![HubAccount { id: "acc-9".into(), provider: "anthropic".into(), identity: "email:a@example.test|org:a".into(), auth: "unknown".into(), credits: None, coupon_expires_at: None }]);
        let request = served.join().unwrap().remove(0).to_ascii_lowercase();
        assert!(request.starts_with("get /hub/v1/accounts http/1.1\r\n"), "{request}");
        for header in ["authorization: bearer device-key\r\n", "cf-access-client-id: 0a1b.access\r\n", "cf-access-client-secret: cfast_secret9\r\n"] {
            assert!(request.contains(header), "{header} 없음: {request}");
        }

        let outcome = |response: String| {
            let (url, served) = fake_hub(vec![response]);
            let result = hub_accounts(&hub_client(&url));
            served.join().unwrap();
            result
        };
        // 허브가 직접 낸 401만 폐기다.
        assert!(matches!(outcome(hub_reply("401 Unauthorized", true, "", "{}")), Err(HubFailure::Unauthorized)));
        // Cloudflare Access가 만든 거절과 로그인 리다이렉트, 그리고 허브가 Access 헤더가 없다고 거절한 것은 폐기가 아니다.
        for response in [
            hub_reply("401 Unauthorized", false, "", "{}"),
            hub_reply("403 Forbidden", false, "", "<html>"),
            hub_reply("302 Found", false, "Location: https://team.cloudflareaccess.com/login\r\n", ""),
            hub_reply("403 Forbidden", true, "", r#"{"error":{"code":"HUB_ACCESS_REQUIRED"}}"#),
        ] {
            assert!(matches!(outcome(response.clone()), Err(HubFailure::AccessDenied)), "{response}");
        }
        for response in [
            hub_reply("503 Service Unavailable", true, "", "{}"),
            hub_reply("530 Origin Error", false, "", "error code: 1033"),
            // 표시 없는 200은 허브가 아닌 다른 서버다.
            hub_reply("200 OK", false, "", body),
            hub_reply("200 OK", true, "", "{}"),
            hub_reply("200 OK", true, "", r#"{"accounts":[{"id":"../x","provider":"anthropic","identityKey":"i"}]}"#),
        ] {
            assert!(matches!(outcome(response.clone()), Err(HubFailure::Unreachable)), "{response}");
        }
        // 아무도 듣지 않는 주소도 일시 장애다.
        let free = TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap();
        assert!(matches!(hub_accounts(&hub_client(&format!("http://{free}"))), Err(HubFailure::Unreachable)));
    }

    #[test]
    fn hub_approvals_and_approve_forward_to_the_hub_and_map_its_answers() {
        let home = std::env::temp_dir().join(format!("ojak-hub-approve-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        let paths = Paths { socket: home.join("service.sock"), database: home.join("state.db"), profiles: home.join("profiles"), home: home.clone() };
        // 허브에 붙어 있지 않으면 어디에도 묻지 않는다.
        assert_eq!(hub_approvals_rpc(&paths).unwrap_err().code, "HUB_NOT_JOINED");
        assert_eq!(hub_approve_rpc(&paths, "123456").unwrap_err().code, "HUB_NOT_JOINED");

        let list = r#"{"claims":[{"name":"새 맥북","createdAt":10,"expiresAt":20}]}"#;
        let (url, served) = fake_hub(vec![hub_reply("200 OK", true, "", list), hub_reply("200 OK", true, "", r#"{"name":"새 맥북"}"#)]);
        write_hub_client(&home, &url);
        assert_eq!(hub_approvals_rpc(&paths).unwrap(), json!({"claims":[{"name":"새 맥북","createdAt":10,"expiresAt":20}]}));
        assert_eq!(hub_approve_rpc(&paths, "123456").unwrap(), json!({"name":"새 맥북"}));
        let requests: Vec<String> = served.join().unwrap().into_iter().map(|request| request.to_ascii_lowercase()).collect();
        assert!(requests[0].starts_with("get /hub/v1/approvals http/1.1\r\n"), "{}", requests[0]);
        assert!(requests[1].starts_with("post /hub/v1/approvals http/1.1\r\n") && requests[1].ends_with(r#"{"code":"123456"}"#), "{}", requests[1]);
        for request in &requests {
            for header in ["authorization: bearer device-key\r\n", "cf-access-client-id: 0a1b.access\r\n", "cf-access-client-secret: cfast_secret9\r\n"] {
                assert!(request.contains(header), "{header} 없음: {request}");
            }
        }

        let code_of = |response: String| {
            let (url, served) = fake_hub(vec![response]);
            write_hub_client(&home, &url);
            let result = hub_approve_rpc(&paths, "123456");
            served.join().unwrap();
            result.unwrap_err().code
        };
        assert_eq!(code_of(hub_reply("404 Not Found", true, "", r#"{"error":{"code":"HUB_CLAIM_NOT_FOUND","message":"x"}}"#)), "HUB_CLAIM_NOT_FOUND");
        assert_eq!(code_of(hub_reply("429 Too Many Requests", true, "", r#"{"error":{"code":"HUB_CLAIM_LOCKED","message":"x"}}"#)), "HUB_CLAIM_LOCKED");
        assert_eq!(code_of(hub_reply("401 Unauthorized", true, "", r#"{"error":{"code":"HUB_DEVICE_UNAUTHORIZED"}}"#)), "HUB_DEVICE_UNAUTHORIZED");
        // Cloudflare Access가 만든 거절은 폐기가 아니라 Access 거절이다.
        assert_eq!(code_of(hub_reply("403 Forbidden", false, "", "<html>")), "HUB_ACCESS_DENIED");
        assert_eq!(code_of(hub_reply("302 Found", false, "Location: https://team.cloudflareaccess.com/login\r\n", "")), "HUB_ACCESS_DENIED");
        assert_eq!(code_of(hub_reply("403 Forbidden", true, "", r#"{"error":{"code":"HUB_ACCESS_REQUIRED"}}"#)), "HUB_ACCESS_DENIED");
        // 표시 없는 200과 Cloudflare 5xx는 닿지 못한 것으로 본다. 형식이 틀린 200은 응답 오류다.
        assert_eq!(code_of(hub_reply("200 OK", false, "", r#"{"name":"x"}"#)), "HUB_UNREACHABLE");
        assert_eq!(code_of(hub_reply("530 Origin Error", false, "", "error code: 1033")), "HUB_UNREACHABLE");
        assert_eq!(code_of(hub_reply("200 OK", true, "", r#"{"name":1}"#)), "HUB_RESPONSE_INVALID");
        let free = TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap();
        write_hub_client(&home, &format!("http://{free}"));
        assert_eq!(hub_approve_rpc(&paths, "123456").unwrap_err().code, "HUB_UNREACHABLE");
        // 6자리 숫자가 아닌 코드는 허브에 보내지 않는다.
        assert_eq!(hub_approve_rpc(&paths, "12345").unwrap_err().code, "HUB_CLAIM_NOT_FOUND");
        assert_eq!(hub_approve_rpc(&paths, "12345a").unwrap_err().code, "HUB_CLAIM_NOT_FOUND");
        fs::remove_dir_all(home).unwrap();
    }

    /// gateway → 내부 listener(`/hub/<계정>`) → 허브. 내부 토큰으로만 들어오고, 허브로는 기기 키와 서비스 토큰이 붙어 한 번만 나간다.
    #[test]
    fn hub_relay_adds_the_device_and_access_credentials_and_hides_cloudflare_failures_from_the_gateway() {
        let h = harness(Duration::from_secs(5));
        let snapshot = r#"{"generation":3,"credentials":[]}"#;
        let (url, served) = fake_hub(vec![
            hub_reply("200 OK", true, "ETag: \"3\"\r\n", snapshot),
            hub_reply("401 Unauthorized", true, "", r#"{"error":{"code":"HUB_DEVICE_UNAUTHORIZED"}}"#),
            hub_reply("403 Forbidden", false, "", "<html>access denied</html>"),
        ]);
        write_hub_client(&h.home, &url);
        h.bridge.state().gateways.push(hub_gateway(&url, "acc-9", h.native.port()));
        // 실제 sync는 허브 gateway 수를 내부 long-poll 예약에 더한다.
        h.bridge.admission.set_native_profiles(1);

        // 내부 토큰이 없거나 공개 토큰이면 허브에 닿기 전에 거절한다. 모르는 계정도 마찬가지다.
        assert!(get(h.native, "/hub/acc-9/v1/snapshot", None).starts_with("HTTP/1.1 401 "));
        assert!(get(h.native, "/hub/acc-9/v1/snapshot", Some(&h.public_token)).starts_with("HTTP/1.1 401 "));
        assert!(get(h.native, "/hub/acc-other/v1/snapshot", Some(&h.native_token)).starts_with("HTTP/1.1 404 "));
        // 공개 listener에는 이 경로가 없다. 내부 토큰을 들고 와도 허브로 넘기지 않는다.
        assert!(get(h.public, "/hub/acc-9/v1/snapshot", Some(&h.native_token)).starts_with("HTTP/1.1 401 "));

        // long-poll: 쿼리를 뺀 짧은 요청 한 번으로 바뀌어 나가고 응답은 그대로 돌아온다.
        let response = exchange(h.native, &format!(
            "GET /hub/acc-9/v1/snapshot?wait=1 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nIf-None-Match: \"2\"\r\nOMP-Auth-Broker-Capabilities: codex-meter-block-scopes\r\nConnection: close\r\n\r\n", h.native_token));
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(response.contains("ETag: \"3\"\r\n") && response.ends_with(snapshot), "{response}");
        // 허브가 직접 낸 거절은 그대로 전한다(폐기).
        let body = r#"{"providerKey":"anthropic"}"#;
        let refused = post(h.native, "/hub/acc-9/v1/credential/1/refresh", &h.native_token, body);
        assert!(refused.starts_with("HTTP/1.1 401 "), "{refused}");
        // Cloudflare가 만든 403은 "로그인이 거절됐다"가 아니라 일시 장애로 전한다.
        let hidden = get(h.native, "/hub/acc-9/v1/snapshot", Some(&h.native_token));
        assert!(hidden.starts_with("HTTP/1.1 503 ") && !hidden.contains("access denied"), "{hidden}");

        let requests = served.join().unwrap();
        assert!(requests[0].starts_with("GET /hub/v1/native/acc-9/v1/snapshot HTTP/1.1\r\n"), "{}", requests[0]);
        assert!(requests[1].starts_with("POST /hub/v1/native/acc-9/v1/credential/1/refresh HTTP/1.1\r\n") && requests[1].ends_with(body), "{}", requests[1]);
        for request in &requests {
            let lower = request.to_ascii_lowercase();
            for header in ["authorization: bearer device-key\r\n", "cf-access-client-id: 0a1b.access\r\n", "cf-access-client-secret: cfast_secret9\r\n"] {
                assert!(lower.contains(header), "{header} 없음: {request}");
            }
            assert!(!request.contains(&h.native_token), "내부 listener 토큰이 허브로 나갔어요");
            assert!(!lower.contains("x-ojak-admission"), "gateway의 다른 헤더가 허브로 나갔어요");
        }
        let lower = requests[0].to_ascii_lowercase();
        assert!(lower.contains("if-none-match: \"2\"\r\n") && lower.contains("omp-auth-broker-capabilities: codex-meter-block-scopes\r\n"), "{}", requests[0]);

        // 허브 연결을 끊으면 떠 있는 gateway가 물어도 넘기지 않는다.
        fs::remove_file(h.home.join("hub-client.json")).unwrap();
        assert!(get(h.native, "/hub/acc-9/v1/snapshot", Some(&h.native_token)).starts_with("HTTP/1.1 404 "));
    }

    /// 허브 계정은 이 기기가 사용량을 볼 수 없어, 한도 차단을 리셋 예상 시각까지 두면 실제로 풀린 뒤에도 계속 막힌다(실제로 난 문제).
    /// 30분이 지나면 풀어서 다음 요청으로 다시 확인한다. 이 기기 계정의 차단과 속도 제한은 그대로다.
    #[test]
    fn a_hub_account_quota_block_is_rechecked_after_thirty_minutes_instead_of_waiting_for_the_reset() {
        let hub = Gateway { identity: "email:h@example.test|org:o".into(), ..hub_gateway("https://hub.example.com", "h1", 5000) };
        let local = Gateway { identity: "email:l@example.test|org:o".into(), hub: None, native_account: Some("n1".into()), port: 4102, ..hub_gateway("https://hub.example.com", "x", 5000) };
        let t0 = 1_000_000_000_000;
        let week = t0 + 5 * 24 * 60 * 60_000;
        let block = |gateway: &Gateway, quota: bool| Block { key: gateway.key(), scope: Some("fable".into()), until: week, observed_at: t0, reason: String::new(), quota, estimate: false };
        let mut blocks = vec![block(&hub, true), block(&local, true), block(&hub, false)];
        let hub_key = hub.key();
        let gateways = [hub, local];
        retain_quota_blocks(&mut blocks, &gateways, None, t0 + HUB_QUOTA_RECHECK_MS - 1);
        assert_eq!(blocks.len(), 3, "30분 전에는 그대로예요");
        retain_quota_blocks(&mut blocks, &gateways, None, t0 + HUB_QUOTA_RECHECK_MS);
        assert_eq!(blocks.iter().map(|block| (block.key == hub_key, block.quota)).collect::<Vec<_>>(), [(false, true), (true, false)]);
    }

    #[test]
    fn hub_gateways_survive_only_while_the_hub_binding_is_unchanged() {
        let make = |identity: &str, account: &str| Gateway { identity: identity.into(), ..hub_gateway("https://hub.example.com", account, 5000) };
        let hub = |account: &str, device: &str| Origin::Hub(HubBinding { url: "https://hub.example.com".into(), device_id: device.into(), account: account.into() });
        let mut gateways = vec![make("same", "h1"), make("rejoined", "h2"), make("local-now", "h3"), make("gone", "h4")];
        let mut desired: BTreeMap<(String, String), Origin> = BTreeMap::new();
        desired.insert(("anthropic".into(), "same".into()), hub("h1", "ab12cd34"));
        // 다시 등록해 기기 ID가 바뀌면 예전 연결로 뜬 gateway는 내린다.
        desired.insert(("anthropic".into(), "rejoined".into()), hub("h2", "ffffffff"));
        // 로컬로 전환해 같은 계정의 원천이 이 기기 로그인이 되면 허브 gateway는 내린다.
        desired.insert(("anthropic".into(), "local-now".into()), Origin::Native("n1".into()));
        retain_gateways(&mut gateways, &desired, 5000);
        assert_eq!(gateways.iter().map(|gateway| gateway.identity.as_str()).collect::<Vec<_>>(), ["same"]);
        // 허브 gateway도 내부 listener를 broker로 쓰므로, 내부 포트가 바뀌면 다시 띄운다.
        retain_gateways(&mut gateways, &desired, 5001);
        assert!(gateways.is_empty());
    }

    /// 허브 Codex 계정은 허브가 보낸 신선한 크레딧 관측과 그 계정에 적용할 옵트인이 함께 있을 때만 크레딧으로 넘어간다.
    #[test]
    fn hub_codex_account_falls_back_to_credits_only_on_a_fresh_hub_observation_and_opt_in() {
        let now = 10_000_000;
        let gateway = Gateway { provider: "openai-codex".into(), ..hub_gateway("https://hub.example.com", "acc-9", 5000) };
        let credits = |observed_at: i64, available: bool| aam_protocol::CreditsState { available, unlimited: false, balance: Some("10".into()), ordinary_usage_allowed: Some(false), observed_at };
        let hub = |credits: Option<aam_protocol::CreditsState>| vec![HubAccount { id: "acc-9".into(), provider: "openai-codex".into(), identity: gateway.identity.clone(), auth: "ok".into(), credits, coupon_expires_at: None }];
        let paid = PaidPolicy { api_fresh_ms: 900_000, stale_seconds: 900, ..PaidPolicy::default() };
        assert_eq!(hub_credit_fallback(&gateway, Some(&hub(Some(credits(now - 1000, true)))), true, &paid, now), Some(900_000));
        assert_eq!(hub_credit_fallback(&gateway, Some(&hub(Some(credits(now - 1000, true)))), false, &paid, now), None, "옵트인이 꺼짐");
        assert_eq!(hub_credit_fallback(&gateway, Some(&hub(Some(credits(now - 901_000, true)))), true, &paid, now), None, "오래된 관측");
        assert_eq!(hub_credit_fallback(&gateway, Some(&hub(Some(credits(now - 1000, false)))), true, &paid, now), None, "크레딧 없음");
        assert_eq!(hub_credit_fallback(&gateway, Some(&hub(None)), true, &paid, now), None, "예전 허브");
        let local = Gateway { provider: "openai-codex".into(), hub: None, ..hub_gateway("https://hub.example.com", "acc-9", 5000) };
        assert_eq!(hub_credit_fallback(&local, Some(&hub(Some(credits(now, true)))), true, &paid, now), None, "허브 계정이 아님");
        let body = json!({"accounts": [{"id": "acc-9", "provider": "openai-codex", "identityKey": "account:x", "credits": credits(now, true)}, {"id": "acc-8", "provider": "openai-codex", "identityKey": "account:y", "credits": "bad"}]});
        let parsed = hub::parse_hub_accounts(&body).unwrap();
        assert_eq!((parsed[0].credits.as_ref().map(|c| c.observed_at), parsed[1].credits.is_none()), (Some(now), true), "형식이 틀린 크레딧은 목록을 깨지 않고 무시");
    }

    /// 허브 Codex 계정의 크레딧·병행은 허브가 보낸 정책을 따른다. 이 기기 정책으로는 열거나 닫지 못하고, 예전 허브(정책 없음)일 때만 이 기기 정책을 쓴다.
    #[test]
    fn hub_codex_credits_follow_the_hub_policy_over_the_device_policy() {
        let h = harness(Duration::from_secs(5));
        let now = now_ms();
        let gateway = Gateway { provider: "openai-codex".into(), ..hub_gateway("https://hub.example.com", "acc-9", 5000) };
        let credits = aam_protocol::CreditsState { available: true, unlimited: false, balance: Some("10".into()), ordinary_usage_allowed: Some(false), observed_at: now - 1000 };
        h.bridge.state().hub_known = Some((hub_client("https://hub.example.com"), vec![HubAccount { id: "acc-9".into(), provider: "openai-codex".into(), identity: gateway.identity.clone(), auth: "ok".into(), credits: Some(credits), coupon_expires_at: None }]));
        h.bridge.state().gateways.push(gateway);
        let view = |policy: aam_protocol::Policy| -> Vec<(bool, bool)> {
            let paid = PaidPolicy::of(&policy, scheduler::ApiLedger::default());
            h.bridge.candidates("openai-codex", "gpt-6.3-astra", &[], &BTreeMap::new(), &paid, now).into_iter().map(|(candidate, _)| (candidate.paid_fallback.is_some(), candidate.parallel)).collect()
        };
        let off = aam_protocol::Policy::default();
        let device_on = aam_protocol::Policy { use_credits_after_limit: true, codex_credits_parallel: true, ..off.clone() };
        let device_on_again = device_on.clone();
        assert_eq!(view(off.clone()), [(false, false)], "예전 허브: 이 기기 정책(꺼짐)");
        assert_eq!(view(device_on.clone()), [(true, true)], "예전 허브: 이 기기 정책(켜짐)");
        h.bridge.state().hub_billing = hub::parse_hub_billing(&json!({"billing": {"useCreditsAfterLimit": true, "codexCreditsParallel": true, "useApiCreditAfterLimit": false, "useOpenaiApiAfterLimit": false, "codexApiParallel": false}}));
        assert_eq!(view(off.clone()), [(true, true)], "허브가 켜면 이 기기에서 꺼 둬도 열린다");
        h.bridge.state().hub_billing = hub::parse_hub_billing(&json!({"billing": {"useCreditsAfterLimit": false, "codexCreditsParallel": true, "useApiCreditAfterLimit": false, "useOpenaiApiAfterLimit": false, "codexApiParallel": false}}));
        assert_eq!(view(device_on), [(false, false)], "허브가 끄면 이 기기에서 켜도 닫힌다(병행만 켜져 있어도 옵트인이 없으면 닫힘)");
        assert_eq!(hub::parse_hub_billing(&json!({})), None, "키가 없으면 예전 허브: 이 기기 정책");
        // 현행 허브의 읽기·전달 실패(키는 있는데 값이 빠지거나 형식이 틀림)는 이 기기 정책으로 대체하지 않고 닫는다.
        for broken in [json!({"billing": {"useCreditsAfterLimit": true}}), json!({"billing": null}), json!({"billing": "on"})] {
            assert_eq!(hub::parse_hub_billing(&broken), Some(HubBilling::default()), "{broken}");
            h.bridge.state().hub_billing = hub::parse_hub_billing(&broken);
            assert_eq!(view(device_on_again.clone()), [(false, false)], "이 기기에서 켜 둬도 닫힘: {broken}");
        }
        // 허브가 자기 정책을 못 읽으면 모두 꺼진 값을 보낸다(키를 빼지 않는다).
        assert_eq!(hub::parse_hub_billing(&json!({"billing": hub_billing_json(None)})), Some(HubBilling::default()));
    }

    /// 기기에는 허브 계정의 계정 행(사용량 관측)이 없다. 그래도 꺼진 계정이나 소진된 계정으로 보지 않고 고른다.
    #[test]
    fn hub_gateway_without_a_local_account_row_is_selectable() {
        let gateway = Gateway { email: "hub@example.test".into(), org: "o".into(), ..hub_gateway("https://hub.example.com", "acc-9", 5000) };
        let (buckets, enabled, pinned, paid) = account_view(&gateway, &[], None, &PaidPolicy::default(), 1);
        assert!(buckets.is_empty() && enabled && !pinned && paid.is_none());
        let pool = [candidate(&gateway.key(), buckets)];
        assert_eq!(choose(&pool, "anthropic", "claude-sonnet-5-5", Some("s"), true, &HashMap::new(), &[], &[], 10.0, 1), Some(0));
        assert!(!missing_claude_gateway(&[], std::slice::from_ref(&gateway)));
    }

    /// 원본 `omp update`로 실행 파일이 바뀌면 떠 있는 gateway를 다시 띄운다(옛 omp가 새 모델 목록을 못 받아 실제로 난 문제).
    /// 처음 본 값과 gateway가 없을 때는 기록만 하고, 쓰는 중일 수 있는 방금 바뀐 파일로는 띄우지 않는다.
    #[test]
    fn a_replaced_omp_binary_restarts_running_gateways_once_the_file_settles() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let stamp = |len: u64, age: u64| OmpStamp { path: "/bin/omp".into(), len, modified: Some(now - Duration::from_secs(age)) };
        let old = stamp(1, 3600);
        assert_eq!(omp_restart_due(None, &old, true, now), (false, true), "처음 보면 기록만");
        assert_eq!(omp_restart_due(Some(&old), &old, true, now), (false, false));
        assert_eq!(omp_restart_due(Some(&old), &stamp(2, 60), true, now), (true, false), "바뀌었고 gateway가 떠 있으면 다시 띄운다");
        assert_eq!(omp_restart_due(Some(&old), &stamp(2, 1), true, now), (false, false), "방금 바뀐 파일은 기다린다");
        assert_eq!(omp_restart_due(Some(&old), &stamp(2, 60), false, now), (false, true), "떠 있는 gateway가 없으면 기록만");
    }

    /// 허브가 Claude를 내주는 기기에 한 번도 로그인하지 않은(로그인 필요) 프로필이 켜져 있어도 API 전환을 막지 않는다(실제로 난 문제).
    /// 허브가 없으면 예전대로 막고, 로그인이 확인된 프로필의 gateway가 빠진 것은 허브가 있어도 막는다(장애를 과금으로 숨기지 않음).
    #[test]
    fn a_never_logged_in_profile_does_not_block_api_fallback_while_the_hub_serves_claude() {
        let stale = Account { id: "stale".into(), tool: "claude".into(), provider: "anthropic".into(), enabled: true, auth_status: "auth-required".into(), ..Account::default() };
        let live = Account { id: "live".into(), auth_status: "authenticated".into(), ..stale.clone() };
        let hub = hub_gateway("https://hub.example.com", "acc-9", 5000);
        assert!(missing_claude_gateway(std::slice::from_ref(&stale), &[]), "허브가 없으면 예전 규칙 그대로");
        assert!(!missing_claude_gateway(std::slice::from_ref(&stale), std::slice::from_ref(&hub)));
        assert!(missing_claude_gateway(&[stale, live], std::slice::from_ref(&hub)), "로그인된 프로필의 연결 장애는 허브가 있어도 막아요");
    }

    const HUB_ACCOUNT: &str = r#"{"id":"acc-9","provider":"anthropic","identityKey":"email:acc-9@example.test|org:o","accountKey":"000000000000"}"#;

    /// 허브에서 계정을 받는 sync 한 번: (desired, 허브에 닿았는지, 실패 문구).
    fn sync_hub_once(h: &Harness) -> (BTreeMap<(String, String), Origin>, bool, Vec<String>) {
        let mut failures = Vec::new();
        let (desired, reached) = h.bridge.sync_hub(&mut failures);
        (desired, reached, failures)
    }

    /// 허브 조회 결과마다 `hub.status`의 state가 바뀌고, 닿지 못해도 마지막으로 받은 계정 목록은 남는다. 폐기되면 목록을 내린다.
    #[test]
    fn hub_status_reports_each_probe_outcome_and_keeps_the_last_accounts_unless_the_device_is_rejected() {
        let h = harness(Duration::from_secs(5));
        // 연결이 없으면 role만 none이다. 허브 기기 여부(host)는 hub.json이 정한다.
        let none = hub_status(Some(&h.bridge), &h.bridge.paths);
        assert_eq!((none["role"].as_str(), none["state"].as_str(), none["host"].as_bool(), none["url"].is_null()), (Some("none"), Some("inactive"), Some(false), true));
        fs::write(h.home.join("hub.json"), "{}").unwrap();
        assert_eq!(hub_status(None, &h.bridge.paths)["host"], true);
        fs::remove_file(h.home.join("hub.json")).unwrap();

        let body = format!(r#"{{"accounts":[{}]}}"#, HUB_ACCOUNT.replace("}", r#","auth":"failing"}"#));
        let (url, served) = fake_hub(vec![
            hub_reply("200 OK", true, "", &body),
            hub_reply("503 Service Unavailable", true, "", "{}"),
            hub_reply("403 Forbidden", false, "", "<html>"),
            hub_reply("200 OK", true, "", &body),
            hub_reply("401 Unauthorized", true, "", "{}"),
        ]);
        write_hub_client(&h.home, &url);
        // 브릿지가 없으면 조회하지 않으므로 role은 파일로 판정하고 state는 inactive다.
        let inactive = hub_status(None, &h.bridge.paths);
        assert_eq!((inactive["role"].as_str(), inactive["state"].as_str(), inactive["deviceId"].as_str(), inactive["joinedAt"].as_i64()), (Some("device"), Some("inactive"), Some("ab12cd34"), Some(1)));
        // 등록했지만 아직 조회 전.
        let pending = hub_status(Some(&h.bridge), &h.bridge.paths);
        assert_eq!((pending["state"].as_str(), pending["checkedAt"].is_null(), pending["accounts"].as_array().map(Vec::len)), (Some("pending"), true, Some(0)));

        let (_, reached, failures) = sync_hub_once(&h);
        assert!(reached && failures.is_empty());
        let status = hub_status(Some(&h.bridge), &h.bridge.paths);
        assert_eq!((status["state"].as_str(), status["failingSince"].is_null(), status["checkedAt"].is_i64()), (Some("ok"), true, true));
        assert_eq!(status["accounts"][0], json!({"accountKey": account_key("email:acc-9@example.test|org:o"), "provider": "anthropic", "email": "acc-9@example.test", "auth": "failing", "enabled": true, "local": false, "running": false}));

        // 닿지 못함: 받아 둔 목록 유지, 실패가 시작된 시각 기록.
        let (desired, reached, failures) = sync_hub_once(&h);
        assert!(!reached && failures.len() == 1 && desired.len() == 1);
        let outage = hub_status(Some(&h.bridge), &h.bridge.paths);
        assert_eq!(outage["state"], "unreachable");
        let since = outage["failingSince"].as_i64().expect("failingSince");
        assert_eq!(outage["accounts"].as_array().map(Vec::len), Some(1));
        // Access 거절도 목록 유지. 실패가 이어진 시각은 그대로다.
        std::thread::sleep(Duration::from_millis(5));
        let (desired, ..) = sync_hub_once(&h);
        assert_eq!(desired.len(), 1);
        let denied = hub_status(Some(&h.bridge), &h.bridge.paths);
        assert_eq!((denied["state"].as_str(), denied["failingSince"].as_i64()), (Some("access-denied"), Some(since)));
        assert_eq!(denied["accounts"].as_array().map(Vec::len), Some(1));
        // 성공하면 failingSince가 비워진다.
        sync_hub_once(&h);
        assert!(hub_status(Some(&h.bridge), &h.bridge.paths)["failingSince"].is_null());
        // 허브가 이 기기를 거절하면 허브 계정을 내린다.
        let (desired, reached, failures) = sync_hub_once(&h);
        assert!(!reached && desired.is_empty() && failures[0].starts_with("HUB_DEVICE_UNAUTHORIZED"));
        let rejected = hub_status(Some(&h.bridge), &h.bridge.paths);
        assert_eq!((rejected["state"].as_str(), rejected["accounts"].as_array().map(Vec::len)), (Some("unauthorized"), Some(0)));
        served.join().unwrap();

        // 같은 (공급자, identity)의 로그인이 이 기기에 있으면 local이다. 허브 gateway가 떠 있지 않으면 running도 아니다.
        h.bridge.state().hub_known = Some((hub_client(&url), vec![HubAccount { id: "acc-9".into(), provider: "anthropic".into(), identity: "email:acc-9@example.test|org:o".into(), auth: "ok".into(), credits: None, coupon_expires_at: None }, HubAccount { id: "acc-x".into(), provider: "google-antigravity-unlisted".into(), identity: "x".into(), auth: "ok".into(), credits: None, coupon_expires_at: None }]));
        h.bridge.state().gateways.push(Gateway { hub: None, native_account: Some("n1".into()), ..hub_gateway(&url, "acc-9", 5000) });
        let local = hub_status(Some(&h.bridge), &h.bridge.paths);
        assert_eq!(local["accounts"].as_array().map(Vec::len), Some(1), "ALIASES에 없는 공급자는 목록에서 뺀다");
        assert_eq!((local["accounts"][0]["local"].as_bool(), local["accounts"][0]["running"].as_bool()), (Some(true), Some(false)));
        // 연결 파일이 없어지면 조회 기록도 지운다.
        fs::remove_file(h.home.join("hub-client.json")).unwrap();
        sync_hub_once(&h);
        assert!(h.bridge.state().hub_probe.is_none() && h.bridge.state().hub_known.is_none());
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["role"], "none");
    }

    /// 허브 우선: 같은 계정이 이 기기에도 로그인돼 있으면 허브 것을 쓰고, 이 기기 로그인은 쉬게 둔다(인증 조회 source도 만들지 않는다).
    /// 허브가 2분 넘게 닿지 않으면 묻고, 허락하면 이 기기 로그인이 그 자리에 들어간다. 허브가 돌아오면 묻지 않고 허브로 돌아간다.
    #[test]
    fn a_hub_account_wins_over_the_same_local_login_until_the_user_switches_during_an_outage() {
        let h = harness(Duration::from_secs(5));
        // 이 기기의 공식 CLI 로그인과 허브가 같은 계정(email+workspace)이다.
        let identity = "email:native@example.test|org:org-a";
        let same = format!(r#"{{"accounts":[{{"id":"hub-1","provider":"anthropic","identityKey":"{identity}","accountKey":"x","auth":"ok"}}]}}"#);
        let down = || hub_reply("503 Service Unavailable", false, "", "{}");
        let (url, served) = fake_hub(vec![hub_reply("200 OK", true, "", &same), down(), down(), hub_reply("200 OK", true, "", &same)]);
        write_hub_client(&h.home, &url);
        // omp 연결이 켜진 기기(gateway를 띄운다). 테스트는 실제 omp를 띄우지 않고 원천 결정만 본다.
        fs::write(h.home.join("bridge.json"), r#"{"enabled":true}"#).unwrap();
        register_native(&h, "n1");
        h.bridge.native_sources.lock().unwrap().clear();
        let origin = |h: &Harness| h.bridge.state().gateways.iter().find(|gateway| gateway.identity == identity).map(Origin::of);

        // 1) 허브가 이긴다. 이 기기 로그인은 쉬므로 인증 조회 source를 만들지 않는다(공식 CLI 호출 0회).
        h.bridge.sync(now_ms());
        assert!(matches!(origin(&h), Some(Origin::Hub(binding)) if binding.account == "hub-1"));
        assert!(h.bridge.native_sources.lock().unwrap().is_empty(), "쉬는 로그인은 인증을 조회하지 않아요");
        assert_eq!(h.bridge.state().shadowed, 1);
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["failover"], "none");

        // 2) 허브 장애: 받아 둔 허브 gateway는 유지되고, 2분이 지나야 묻는다.
        h.bridge.sync(now_ms());
        assert!(matches!(origin(&h), Some(Origin::Hub(_))));
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["failover"], "none");
        let answer = |use_local: bool| hub_failover_answer(Some(&h.bridge), &h.bridge.paths, HubFailoverAnswer { use_local });
        assert_eq!(answer(true).unwrap_err().code, "HUB_FAILOVER_STALE", "2분 전에는 받지 않아요");
        if let Some(probe) = h.bridge.state().hub_probe.as_mut() {
            probe.failing_since = probe.failing_since.map(|since| since - failover::PROMPT_AFTER_MS);
        }
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["failover"], "ask");

        // 3) 허락하면 다음 동기화에서 이 기기 로그인이 그 자리를 차지한다. 허브 조회 없이 마지막 목록으로 판단한다.
        let status = answer(true).unwrap();
        assert_eq!(status["failover"], "local");
        assert_eq!(h.bridge.state().synced_at, 0);
        // 허락한 뒤 장애 중 동기화: 쉬던 이 기기 로그인을 다시 조회한다(source가 생긴다). 이 테스트의 프로필은 가짜라 조회가 실패하므로
        // 그 자리는 받아 둔 허브 연결이 계속 맡는다(로컬이 실제로 쓸 수 있을 때만 바뀐다).
        h.bridge.sync(now_ms());
        assert!(h.bridge.native_sources.lock().unwrap().contains_key("n1"), "로컬 전환을 허락하면 쉬던 로그인을 깨워요");
        assert_eq!(h.bridge.state().shadowed, 0);
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["failover"], "local");
        assert!(matches!(origin(&h), Some(Origin::Hub(_))), "쓸 수 없는 로컬 로그인 때문에 계정이 빠지지 않아요");

        // 4) 허브가 다시 닿으면 허브로 돌아가고 묻지 않는다.
        h.bridge.sync(now_ms());
        assert!(matches!(origin(&h), Some(Origin::Hub(_))));
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["failover"], "none");
        assert!(h.bridge.native_sources.lock().unwrap().is_empty());
        served.join().unwrap();
    }

    /// 실제로 난 버그의 회귀 테스트: 허브에 닿지 못하는데 메모리에 받아 둔 목록이 없을 때(서비스 재시작 직후의 장애, 허브 주소 변경)
    /// 이 기기 로그인이 묻지 않고 그 자리를 차지했다. 허브가 맡는다고 저장해 둔 계정은 계속 쉬고, 2분 뒤 묻는다.
    #[test]
    fn a_local_login_the_hub_covered_stays_resting_through_an_outage_with_no_remembered_list() {
        let h = harness(Duration::from_secs(5));
        let identity = "email:native@example.test|org:org-a";
        let same = format!(r#"{{"accounts":[{{"id":"hub-1","provider":"anthropic","identityKey":"{identity}","accountKey":"x","auth":"ok"}}]}}"#);
        let down = || hub_reply("503 Service Unavailable", false, "", "{}");
        let (url, served) = fake_hub(vec![hub_reply("200 OK", true, "", &same), down(), down()]);
        write_hub_client(&h.home, &url);
        fs::write(h.home.join("bridge.json"), r#"{"enabled":true}"#).unwrap();
        register_native(&h, "n1");
        h.bridge.native_sources.lock().unwrap().clear();
        let key = ("anthropic".to_owned(), identity.to_owned());

        // 허브가 한 번 답하면 맡는 계정으로 저장된다.
        h.bridge.sync(now_ms());
        assert!(h.bridge.hub_covered().contains(&key));

        // 서비스가 다시 시작한 것처럼 메모리의 허브 목록·gateway·캐시를 비운다. 허브는 닿지 않는다.
        {
            let mut state = h.bridge.state();
            state.hub_known = None;
            state.hub_probe = None;
            state.hub_covered = None;
            state.gateways.clear();
        }
        h.bridge.sync(now_ms());
        assert!(h.bridge.native_sources.lock().unwrap().is_empty(), "묻기 전에는 이 기기 로그인을 깨우지 않아요");
        assert!(h.bridge.state().gateways.iter().all(|gateway| gateway.identity != identity), "묻지 않고 이 기기 로그인으로 넘어가지 않아요");
        assert_eq!(h.bridge.state().shadowed, 1);
        assert!(h.bridge.hub_covered().contains(&key), "닿지 못한 조회는 저장한 목록을 지우지 않아요");
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["failover"], "none");
        if let Some(probe) = h.bridge.state().hub_probe.as_mut() {
            probe.failing_since = probe.failing_since.map(|since| since - failover::PROMPT_AFTER_MS);
        }
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["failover"], "ask");

        // 허락해야만 깨운다.
        hub_failover_answer(Some(&h.bridge), &h.bridge.paths, HubFailoverAnswer { use_local: true }).unwrap();
        h.bridge.sync(now_ms());
        assert!(h.bridge.native_sources.lock().unwrap().contains_key("n1"));
        served.join().unwrap();

        // 허브를 떠나면(연결 파일 없음) 저장한 목록을 지워 이 기기 로그인이 평소대로 돌아온다.
        fs::remove_file(h.home.join("hub-client.json")).unwrap();
        h.bridge.sync(now_ms());
        assert!(h.bridge.hub_covered().is_empty());
        assert_eq!(h.bridge.state().shadowed, 0);
    }

    /// 끈 계정은 desired에 들어가지 않아 gateway가 생기지 않고, 다시 켜면 생긴다. 끄는 순간 떠 있는 허브 gateway는 내린다.
    #[test]
    fn a_disabled_hub_account_gets_no_gateway_and_comes_back_when_enabled_again() {
        let h = harness(Duration::from_secs(5));
        let body = format!(r#"{{"accounts":[{HUB_ACCOUNT}]}}"#);
        let (url, served) = fake_hub(vec![hub_reply("200 OK", true, "", &body), hub_reply("200 OK", true, "", &body), hub_reply("200 OK", true, "", &body)]);
        write_hub_client(&h.home, &url);
        let key = account_key("email:acc-9@example.test|org:o");
        let set = |key: &str, enabled: bool| hub_set_account_enabled(Some(&h.bridge), &h.bridge.paths, HubSetAccountEnabled { account_key: key.into(), enabled });
        // 허브가 알려 준 적 없는 계정은 켜고 끌 수 없다.
        assert_eq!(set(&key, false).unwrap_err().code, "HUB_ACCOUNT_UNKNOWN");
        let (desired, ..) = sync_hub_once(&h);
        assert_eq!(desired.len(), 1);
        assert_eq!(set("ffffffffffff", false).unwrap_err().code, "HUB_ACCOUNT_UNKNOWN");

        // 떠 있던 허브 gateway는 끄는 즉시 내려가고, 다른 계정의 gateway는 그대로다.
        let identity = "email:acc-9@example.test|org:o";
        h.bridge.state().gateways.push(Gateway { identity: identity.into(), ..hub_gateway(&url, "acc-9", h.native.port()) });
        h.bridge.state().gateways.push(Gateway { identity: "email:other@example.test|org:o".into(), port: 4102, ..hub_gateway(&url, "acc-8", h.native.port()) });
        let status = set(&key, false).unwrap();
        assert_eq!(status["accounts"][0]["enabled"], false);
        assert_eq!(h.bridge.state().gateways.iter().map(|gateway| gateway.identity.as_str()).collect::<Vec<_>>(), ["email:other@example.test|org:o"]);
        assert_eq!(h.bridge.hub_disabled().into_iter().collect::<Vec<_>>(), [key.clone()]);
        // 같은 값을 다시 꺼도 목록에 한 번만 있다. 허브 목록에서는 그대로 보이고 desired에는 없다.
        set(&key, false).unwrap();
        assert_eq!(h.bridge.hub_disabled().len(), 1);
        let (desired, reached, _) = sync_hub_once(&h);
        assert!(reached && desired.is_empty(), "끈 계정은 gateway를 만들지 않아요");
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["accounts"][0]["enabled"], false);

        // 다시 켜면 바로 다음 sync가 돌고, desired에 돌아온다.
        h.bridge.state().synced_at = now_ms();
        let status = set(&key, true).unwrap();
        assert_eq!(status["accounts"][0]["enabled"], true);
        assert_eq!(h.bridge.state().synced_at, 0);
        let (desired, ..) = sync_hub_once(&h);
        let origin = desired.get(&("anthropic".to_owned(), identity.to_owned())).expect("다시 켠 계정");
        assert!(matches!(origin, Origin::Hub(binding) if binding.account == "acc-9"));
        assert!(h.bridge.hub_disabled().is_empty());
        served.join().unwrap();
    }

    /// `auth`가 없는 예전 허브 응답도 읽고, 모르는 값은 unknown이다. auth가 바뀌어도 gateway의 연결 정보는 같아 다시 띄우지 않는다.
    #[test]
    fn hub_account_auth_defaults_to_unknown_and_never_restarts_a_gateway() {
        let rows = |auth: &str| format!(r#"{{"accounts":[{{"id":"a1","provider":"anthropic","identityKey":"i1"{auth}}},{{"id":"a2","provider":"openai-codex","identityKey":"i2","auth":"ok"}},{{"id":"a3","provider":"anthropic","identityKey":"i3","auth":"expired"}},{{"id":"a4","provider":"anthropic","identityKey":"i4","auth":7}}]}}"#);
        let (url, served) = fake_hub(vec![hub_reply("200 OK", true, "", &rows("")), hub_reply("200 OK", true, "", &rows(r#","auth":"failing""#))]);
        let first = hub_accounts(&hub_client(&url)).ok().unwrap().0;
        let second = hub_accounts(&hub_client(&url)).ok().unwrap().0;
        served.join().unwrap();
        assert_eq!(first.iter().map(|account| account.auth.as_str()).collect::<Vec<_>>(), ["unknown", "ok", "unknown", "unknown"]);
        assert_eq!(second[0].auth, "failing");

        let binding = |account: &HubAccount| Origin::Hub(HubBinding { url: url.clone(), device_id: "ab12cd34".into(), account: account.id.clone() });
        let mut gateways = vec![Gateway { identity: "i1".into(), ..hub_gateway(&url, "a1", 5000) }];
        let desired: BTreeMap<(String, String), Origin> = [(("anthropic".to_owned(), "i1".to_owned()), binding(&second[0]))].into();
        retain_gateways(&mut gateways, &desired, 5000);
        assert_eq!(gateways.len(), 1, "auth만 바뀌면 gateway를 내리지 않아요");
        assert!(first[0] != second[0] && binding(&first[0]) == binding(&second[0]));
    }

    /// 허브에 내주는 목록(`hub.accounts`)에 화면용 이메일과 로그인 상태가 붙는다.
    #[test]
    fn hub_accounts_listing_carries_the_display_email_and_the_auth_state() {
        let h = harness(Duration::from_secs(5));
        register_native(&h, "n1");
        let listing = hub_accounts_or_empty(Some(&h.bridge));
        let row = &listing["accounts"][0];
        assert_eq!((row["id"].as_str(), row["email"].as_str(), row["auth"].as_str()), (Some("n1"), Some("native@example.test"), Some("unknown")));
        assert_eq!(row["accountKey"], account_key("email:native@example.test|org:org-a"));
        assert!(row.get("token").is_none());
    }

    /// omp 교체 뒤 gateway 재시작: 모델 요청이 진행 중이면 gateway를 건드리지 않고 거절한다. 없으면 멈추고,
    /// 다시 뜰 때까지 새 모델 요청은 공급자에게 보내지 않고 재시도 가능한 `BRIDGE_BUSY`로 돌려준다.
    #[test]
    fn gateway_restart_refuses_while_a_model_request_runs_and_fences_until_gateways_return() {
        let h = harness(Duration::from_secs(5));
        let gateway = synthetic_gateway(&h);
        let mut running = h.bridge.admission.admit(admission::Scope::Public).unwrap();
        running.promote().unwrap();
        assert_eq!(h.bridge.restart_gateways().unwrap_err().code, "BRIDGE_BUSY");
        assert!(h.bridge.state().gateways[0].running(), "a busy bridge must keep its gateway");
        assert!(!h.bridge.admission.models_fenced());
        drop(running);

        assert_eq!(h.bridge.restart_gateways().unwrap(), 1);
        assert!(!h.bridge.state().gateways[0].running());
        let refused = post(h.public, "/v1/pi/stream", &h.public_token, "{}");
        assert!(refused.starts_with("HTTP/1.1 503 ") && refused.contains("BRIDGE_BUSY") && refused.contains("\"submitted\":false"), "{refused}");
        assert_eq!(gateway.served.load(Ordering::SeqCst), 0);
        // gateway가 아직 돌아오지 않았으면 닫아 둔다. 마감이 지나면 gateway 상태와 상관없이 연다.
        h.bridge.release_fence(now_ms());
        assert!(h.bridge.admission.models_fenced());
        h.bridge.release_fence(now_ms() + GATEWAY_RESTART_FENCE_MS);
        assert!(!h.bridge.admission.models_fenced());
        wait_idle(&h.bridge);
    }

    /// 원본 omp 교체 따라가기: 모델 요청이 진행 중이면 gateway도 기록값도 그대로 두고(재시도를 잃지 않게),
    /// 요청이 끝난 다음 tick에 정확히 한 번 다시 띄우며, 같은 파일로는 다시 띄우지 않는다.
    #[test]
    fn a_replaced_omp_waits_for_running_requests_then_restarts_gateways_exactly_once() {
        let h = harness(Duration::from_secs(5));
        let _gateway = synthetic_gateway(&h);
        let now = SystemTime::now();
        let stamp = |len: u64| OmpStamp { path: "/bin/omp".into(), len, modified: Some(now - Duration::from_secs(60)) };
        let (old, new) = (stamp(1), stamp(2));
        assert!(!h.bridge.follow_omp_replacement(Some(old.clone()), now), "처음 보면 기록만");
        assert_eq!(h.bridge.state().omp_stamp, Some(old.clone()));

        let mut running = h.bridge.admission.admit(admission::Scope::Public).unwrap();
        running.promote().unwrap();
        assert!(!h.bridge.follow_omp_replacement(Some(new.clone()), now));
        assert!(h.bridge.state().gateways[0].running(), "요청 중에는 gateway를 그대로 둬요");
        assert_eq!(h.bridge.state().omp_stamp, Some(old), "거절됐으면 기록을 바꾸지 않아 다음 tick에 다시 시도해요");
        drop(running);

        assert!(h.bridge.follow_omp_replacement(Some(new.clone()), now), "요청이 끝나면 다시 띄워요");
        assert!(!h.bridge.state().gateways[0].running());
        assert_eq!(h.bridge.state().omp_stamp, Some(new.clone()));
        assert!(!h.bridge.follow_omp_replacement(Some(new), now), "같은 파일로는 다시 띄우지 않아요");
        h.bridge.release_fence(now_ms() + GATEWAY_RESTART_FENCE_MS);
        wait_idle(&h.bridge);
    }

    /// 닫은 직후 마감을 기록하기 전에 `tick`의 풀기가 끼어드는 순서를 그대로 만든다. 마감 기록이 없으면 풀지 않아야 한다.
    /// (기록 없는 0을 "만료"로 읽으면 여기서 풀리고, 새 요청이 시작된 뒤 gateway가 멈춘다.)
    #[test]
    fn a_release_between_fencing_and_recording_the_deadline_does_not_reopen_admission() {
        let h = harness(Duration::from_secs(5));
        h.bridge.admission.fence_models().unwrap();
        h.bridge.release_fence(now_ms());
        assert!(h.bridge.admission.models_fenced());
        let mut late = h.bridge.admission.admit(admission::Scope::Public).unwrap();
        assert_eq!(late.promote().unwrap_err().class, "maintenance");
        drop(late);
        h.bridge.admission.unfence_models();
    }

    /// 재시작과 풀기를 계속 붙여도, 재시작이 성공해 gateway를 멈춘 시점에는 닫혀 있고 모델 요청이 하나도 시작돼 있지 않다.
    #[test]
    fn a_restart_racing_the_tick_release_never_stops_a_gateway_under_a_started_request() {
        let h = harness(Duration::from_secs(5));
        let _gateway = synthetic_gateway(&h);
        let done = Arc::new(AtomicBool::new(false));
        let ticker = {
            let (bridge, done) = (Arc::clone(&h.bridge), Arc::clone(&done));
            std::thread::spawn(move || while !done.load(Ordering::SeqCst) { bridge.release_fence(now_ms()); })
        };
        let starter = {
            let (bridge, done) = (Arc::clone(&h.bridge), Arc::clone(&done));
            std::thread::spawn(move || while !done.load(Ordering::SeqCst) {
                let mut permit = bridge.admission.admit(admission::Scope::Public).unwrap();
                let _ = permit.promote();
            })
        };
        for round in 0..300 {
            if h.bridge.restart_gateways().is_ok() {
                // 멈춘 gateway는 돌아오지 않았으므로 마감 전에는 닫혀 있어야 하고, 그동안 시작된 요청이 없어야 한다.
                std::thread::yield_now();
                assert!(h.bridge.admission.models_fenced(), "round {round}");
                assert_eq!(h.bridge.admission.snapshot().counts.models, 0, "round {round}");
                h.bridge.release_fence(now_ms() + GATEWAY_RESTART_FENCE_MS);
            }
        }
        done.store(true, Ordering::SeqCst);
        ticker.join().unwrap();
        starter.join().unwrap();
        wait_idle(&h.bridge);
    }

    #[test]
    fn public_budget_saturation_does_not_block_native_short_requests() {
        let h = harness(Duration::from_secs(5));
        register_native(&h, "acc");
        let held: Vec<_> = (0..h.bridge.admission.limits().public).map(|_| h.bridge.admission.admit(admission::Scope::Public).unwrap()).collect();
        let busy = get(h.public, "/healthz", None);
        assert!(busy.starts_with("HTTP/1.1 503 "), "{busy}");
        assert!(busy.contains("BRIDGE_BUSY"), "{busy}");
        assert!(!busy.to_ascii_lowercase().contains("retry-after"));
        let short = post(h.native, "/native/acc/v1/credential/1/disable", &h.native_token, "");
        assert!(short.starts_with("HTTP/1.1 200 "), "{short}");
        drop(held);
        assert!(get(h.public, "/healthz", None).starts_with("HTTP/1.1 200 "));
        wait_idle(&h.bridge);
    }

    #[test]
    fn native_long_poll_saturation_keeps_short_control_and_models_keep_public_control() {
        // 대기 시간 0: 몫이 가득 차면 기다리지 않고 바로 구조화된 거절을 돌려주는 설정.
        let h = harness_with(Duration::from_secs(5), admission::Config { model_wait: Duration::ZERO, ..admission::Config::default() });
        register_native(&h, "acc");
        let limits = h.bridge.admission.limits();
        let mut polls = Vec::new();
        for _ in 0..limits.polls.max(1) {
            let mut permit = h.bridge.admission.admit(admission::Scope::Native).unwrap();
            if permit.promote().is_ok() { polls.push(permit); }
        }
        assert_eq!(polls.len(), limits.polls);
        // 이 profile 수(1)에서 polls=2이므로 long-poll이 전부 찼다. 새 long-poll은 구조화된 503, 짧은 제어는 통과.
        let poll = get(h.native, "/native/acc/v1/snapshot?wait=1000", Some(&h.native_token));
        assert!(poll.starts_with("HTTP/1.1 503 ") && poll.contains("AUTH_BROKER_BUSY"), "{poll}");
        assert!(post(h.native, "/native/acc/v1/credential/1/disable", &h.native_token, "").starts_with("HTTP/1.1 200 "));
        assert!(get(h.native, "/native/acc/v1/healthz", None).starts_with("HTTP/1.1 200 "));
        drop(polls);

        let mut models = Vec::new();
        while let Ok(mut permit) = h.bridge.admission.admit(admission::Scope::Public) {
            if permit.promote().is_err() { break; }
            models.push(permit);
        }
        assert_eq!(models.len(), h.bridge.admission.limits().models);
        let stream = post(h.public, "/v1/pi/stream", &h.public_token, "{}");
        assert!(stream.starts_with("HTTP/1.1 503 ") && stream.contains("BRIDGE_BUSY"), "{stream}");
        assert!(get(h.public, "/healthz", None).starts_with("HTTP/1.1 200 "));
        assert!(get(h.public, "/v1/providers", Some(&h.public_token)).starts_with("HTTP/1.1 200 "));
        drop(models);
        wait_idle(&h.bridge);
    }

    #[test]
    fn malformed_slow_and_early_return_requests_give_permits_back() {
        let h = harness(Duration::from_millis(400));
        register_native(&h, "acc");
        // 형식이 깨진 요청, 헤더 한도 초과, 토큰 없는 요청, 본문 없이 끊긴 요청.
        for address in [h.public, h.native] {
            assert!(exchange(address, "\r\n\r\n").starts_with("HTTP/1.1 "));
            let oversized = exchange(address, &format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD + 10)));
            assert!(oversized.is_empty() || oversized.starts_with("HTTP/1.1 400 "), "{oversized}");
            drop(TcpStream::connect(address).unwrap());
        }
        assert!(post(h.public, "/v1/pi/stream", "wrong", "{}").starts_with("HTTP/1.1 401 "));
        {
            let mut client = TcpStream::connect(h.public).unwrap();
            write!(client, "POST /v1/pi/stream HTTP/1.1\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Length: 100\r\n\r\nshort", h.public_token).unwrap();
        }
        // 헤더를 조금씩 흘려 보내 read마다 timeout을 새로 얻으려는 연결은 전체 deadline에서 끊긴다.
        for address in [h.public, h.native] {
            let started = std::time::Instant::now();
            let mut client = TcpStream::connect(address).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut response = String::new();
            let mut closed = false;
            for _ in 0..40 {
                if client.write_all(b"X").is_err() { closed = true; break; }
                std::thread::sleep(Duration::from_millis(50));
                if started.elapsed() > Duration::from_millis(1500) { break; }
            }
            let _ = client.read_to_string(&mut response);
            assert!(closed || response.starts_with("HTTP/1.1 400 ") || response.is_empty(), "{response}");
            assert!(started.elapsed() < Duration::from_millis(3000), "deadline was reset by each read: {:?}", started.elapsed());
        }
        wait_idle(&h.bridge);
        let snapshot = h.bridge.admission.snapshot();
        assert_eq!((snapshot.counts.public, snapshot.counts.native), (0, 0));
    }

    #[test]
    fn overload_is_logged_as_a_sanitized_outcome_and_never_becomes_a_quota_block() {
        let h = harness(Duration::from_secs(5));
        let held: Vec<_> = (0..h.bridge.admission.limits().public).map(|_| h.bridge.admission.admit(admission::Scope::Public).unwrap()).collect();
        for _ in 0..3 {
            assert!(get(h.public, "/healthz", None).contains("BRIDGE_BUSY"));
        }
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 1, "overload lines are throttled: {log}");
        let line = lines[0];
        assert!(line.contains("outcome=overload scope=public class=connection"), "{line}");
        assert!(!line.contains("outcome=blocked") && !line.contains("outcome=rejected") && !line.contains("->"));
        assert!(parse_usage_line(line).is_none());
        assert_eq!(line.split(' ').nth(1), Some("bridge/overload"));
        assert!(h.bridge.state().blocks.is_empty());
        let status = h.bridge.status();
        assert_eq!((status.connections.public.active, status.connections.public.limit), (held.len(), h.bridge.admission.limits().public));
        assert_eq!(status.connections.public.rejected, 3);
        assert_eq!((status.auth_refresh.active, status.auth_refresh.limit), (0, 4));
        assert!(status.blocks.is_empty());
        // 게이트웨이를 통해 돌아온 포화 응답도 한도 응답으로 오인하지 않는다.
        let busy = b"{\"error\":{\"type\":\"upstream_error\",\"message\":\"busy\",\"code\":\"AUTH_BROKER_BUSY\"}}";
        assert_eq!(limit_signal(b"HTTP/1.1 503 Service Unavailable\r\n\r\n", busy), None);
        assert_eq!(limit_signal(b"HTTP/1.1 503 Service Unavailable\r\n\r\n", b"{\"error\":{\"code\":\"BRIDGE_BUSY\",\"message\":\"rate limit\"}}"), None);
        drop(held);
    }

    #[test]
    fn transient_probe_failure_keeps_the_live_gateway_but_explicit_blocks_do_not() {
        for code in ["PROBE_TIMEOUT", "AUTH_REFRESH_TIMEOUT"] {
            assert!(keep_gateway_on_failure(code, false, true), "{code}");
            assert!(!keep_gateway_on_failure(code, false, false), "no live gateway to keep: {code}");
            assert!(!keep_gateway_on_failure(code, true, true), "binding changed: {code}");
        }
        for code in ["ACCOUNT_DISABLED", "AUTH_REQUIRED", "PROFILE_IDENTITY_MISMATCH", "AUTH_OVERRIDE_CONFLICT", "PROFILE_UNVERIFIED"] {
            assert!(!keep_gateway_on_failure(code, false, true), "{code}");
        }
        let make = |provider: &str, identity: &str, native: Option<&str>, port: u16| Gateway {
            provider: provider.into(), identity: identity.into(), email: String::new(), org: String::new(),
            native_account: native.map(str::to_owned), api_credit: false, native_port: port, hub: None, port: 4101, child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        };
        let mut gateways = vec![
            make("anthropic", "email:a|org:a", Some("a"), 5000),
            make("anthropic", "email:b|org:b", Some("b"), 5000),
            make("openai-codex", "email:c|org:c", Some("c"), 4999),
            make("anthropic", "email:d|org:d", None, 0),
        ];
        let mut desired: BTreeMap<(String, String), Origin> = BTreeMap::new();
        // a: 일시 오류로 유지, b: 명시 차단이라 desired에서 빠짐, c: 내부 포트가 바뀜, d: broker 계정.
        desired.insert(("anthropic".into(), "email:a|org:a".into()), Origin::Native("a".into()));
        desired.insert(("openai-codex".into(), "email:c|org:c".into()), Origin::Native("c".into()));
        desired.insert(("anthropic".into(), "email:d|org:d".into()), Origin::Broker);
        retain_gateways(&mut gateways, &desired, 5000);
        let kept: Vec<&str> = gateways.iter().map(|gateway| gateway.identity.as_str()).collect();
        assert_eq!(kept, ["email:a|org:a", "email:d|org:d"]);
    }

    #[test]
    fn status_reports_connection_budgets_and_refresh_limit() {
        let h = harness(Duration::from_secs(5));
        register_native(&h, "acc");
        h.bridge.admission.set_native_profiles(1);
        let mut model = h.bridge.admission.admit(admission::Scope::Public).unwrap();
        model.promote().unwrap();
        let status = serde_json::to_value(h.bridge.status()).unwrap();
        let limits = h.bridge.admission.limits();
        assert_eq!(status["connections"]["totalLimit"], 256);
        assert_eq!(status["connections"]["modelQueue"]["waitingLimit"], limits.waiting);
        assert_eq!(status["connections"]["modelQueue"]["bodyLimit"], admission::Config::default().body_budget);
        assert_eq!(status["authRefresh"]["waiting"], 0);
        assert_eq!(status["nativeAuth"].as_array().unwrap().len(), 1);
        assert_eq!(status["nativeAuth"][0]["state"], "unknown");
        assert_eq!(status["connections"]["public"]["active"], 1);
        assert_eq!(status["connections"]["public"]["limit"], limits.public);
        assert_eq!(status["connections"]["public"]["longActive"], 1);
        assert_eq!(status["connections"]["public"]["longLimit"], limits.models);
        assert_eq!(status["connections"]["native"]["limit"], limits.native);
        assert_eq!(status["connections"]["native"]["longLimit"], limits.polls);
        assert_eq!(status["connections"]["native"]["listening"], true);
        assert_eq!(status["authRefresh"]["limit"], 4);
        drop(model);
        assert_eq!(serde_json::to_value(Status::inactive()).unwrap()["authRefresh"]["limit"], 4);
        wait_idle(&h.bridge);
    }

    // ───────────── 모델 스트림 동시성: 실제 소켓 + 격리된 합성 upstream(실계정·운영 포트 없음) ─────────────

    /// 합성 gateway. `start`가 응답한 첫 SSE 이벤트 뒤 `release`가 올 때까지 스트림을 붙잡고, 그 뒤 닫는다.
    /// `held`는 지금 붙잡고 있는 스트림 수, `served`는 받은 요청 누계다(upstream 재시도·재전송이 있었는지 본다).
    struct Synthetic {
        release: Arc<AtomicBool>,
        held: Arc<std::sync::atomic::AtomicUsize>,
        served: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl Drop for Synthetic {
        fn drop(&mut self) {
            self.release.store(true, Ordering::SeqCst);
        }
    }
    fn synthetic_gateway(h: &Harness) -> Synthetic {
        synthetic_gateway_with_disconnect(h, false)
    }

    fn synthetic_gateway_with_disconnect(h: &Harness, disconnect: bool) -> Synthetic {
        use std::sync::atomic::AtomicUsize;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, held, served) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (worker_release, worker_held, worker_served) = (Arc::clone(&release), Arc::clone(&held), Arc::clone(&served));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let (release, held, served) = (Arc::clone(&worker_release), Arc::clone(&worker_held), Arc::clone(&worker_served));
                std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    let Ok((request, rest)) = read_head(&mut stream, deadline) else { return };
                    // Consume the upload before closing, otherwise an unread body can reset TCP
                    // and discard the final SSE event on an immediately released stream.
                    if read_body(&mut stream, request, rest, deadline).is_err() { return; }
                    served.fetch_add(1, Ordering::SeqCst);
                    if disconnect { return; }
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"start\"}\n\n");
                    held.fetch_add(1, Ordering::SeqCst);
                    while !release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let _ = stream.write_all(b"data: {\"type\":\"done\"}\n\n");
                    held.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        // 살아 있는 gateway 프로세스처럼 보이게 하는 자식. Harness가 끝나면 함께 정리된다.
        #[cfg(unix)]
        let child = (Command::new("sleep").arg("600").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap(), ());
        #[cfg(windows)]
        let child = {
            let mut command = Command::new("ping.exe");
            command.args(["-n", "601", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            aam_protocol::spawn_in_job(&mut command, true, true, false).unwrap()
        };
        h.bridge.state().gateways.push(Gateway {
            provider: "anthropic".into(), identity: format!("email:synthetic-{port}@example.test|org:o"), email: format!("synthetic-{port}@example.test"),
            org: "o".into(), native_account: None, api_credit: false, native_port: 0, hub: None, port, child: Some(GatewayProcess::Owned(child.0, child.1)), spawned_at: 0, unhealthy_until: 0, models: None,
        });
        Synthetic { release, held, served }
    }

    /// 한 응답만 내는 gateway 자리. `served`로 이 gateway에 요청이 왔는지 본다.
    fn scripted_gateway(h: &Harness, gateway: Gateway, response: impl AsRef<[u8]> + Send + 'static) -> Arc<std::sync::atomic::AtomicUsize> {
        use std::sync::atomic::AtomicUsize;
        let listener = TcpListener::bind(("127.0.0.1", gateway.port)).unwrap();
        let served = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&served);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let deadline = Instant::now() + Duration::from_secs(10);
                let Ok((request, rest)) = read_head(&mut stream, deadline) else { continue };
                if read_body(&mut stream, request, rest, deadline).is_err() { continue; }
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(response.as_ref());
            }
        });
        #[cfg(unix)]
        let child = (Command::new("sleep").arg("600").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap(), ());
        #[cfg(windows)]
        let child = {
            let mut command = Command::new("ping.exe");
            command.args(["-n", "601", "127.0.0.1"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            aam_protocol::spawn_in_job(&mut command, true, true, false).unwrap()
        };
        h.bridge.state().gateways.push(Gateway { child: Some(GatewayProcess::Owned(child.0, child.1)), ..gateway });
        served
    }

    /// 실제 public listener → 계정 gateway 경로. 준비 start 뒤 거절만 같은 Sonnet의 다음 계정으로 넘긴다.
    #[test]
    fn sonnet_quota_failover_preserves_model_and_never_replays_started_output() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for output in ["", "data: {\"type\":\"text_delta\",\"delta\":\"already-visible\"}\n\n"] {
            let h = harness(Duration::from_secs(10));
            let gateway = |name: &str| Gateway {
                provider: "anthropic".into(), identity: format!("email:{name}@example.test|org:o"),
                email: format!("{name}@example.test"), org: "o".into(), native_account: None,
                api_credit: false, native_port: 0, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
            };
            let first = gateway("first");
            let second = gateway("second");
            let (first_key, second_key) = (first.key(), second.key());
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let first_served = scripted_gateway(&h, first, format!("{head}{PI_EMPTY_START}{output}{PI_QUOTA_ERROR}"));
            let second_served = scripted_gateway(&h, second, format!("{head}data: {{\"type\":\"done\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"second-account\"}}]}}}}\n\n"));
            h.bridge.state().sessions.insert("sonnet-failover".into(), Sticky {
                key: first_key.clone(), model: "claude-sonnet-5-5".into(), cwd: None, last_used: now_ms(), requests: 0,
            });
            let body = json!({
                "modelId": "claude-sonnet-5-5",
                "context": {"messages": []},
                "options": {"model": {"id": "claude-sonnet-5-5", "provider": "anthropic"}, "sessionId": "sonnet-failover"}
            }).to_string();
            let request = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", h.public_token, body.len());
            let response = exchange(h.public, &request);
            wait_idle(&h.bridge);
            assert_eq!(first_served.load(Ordering::SeqCst), 1);
            let state = h.bridge.state();
            if output.is_empty() {
                assert_eq!(second_served.load(Ordering::SeqCst), 1, "{response}");
                assert!(response.contains("second-account") && !response.contains("rate_limit_error"), "{response}");
                assert_eq!(state.sessions["sonnet-failover"].key, second_key);
                assert_eq!(state.blocks.len(), 1);
                assert_eq!(state.blocks[0].key, first_key);
                assert!(state.blocks[0].quota);
            } else {
                assert_eq!(second_served.load(Ordering::SeqCst), 0, "visible output must never be replayed");
                assert!(response.contains("already-visible") && response.contains("rate_limit_error"), "{response}");
                assert_eq!(state.sessions["sonnet-failover"].key, first_key);
                assert!(state.blocks.is_empty());
            }
        }
    }

    /// 실제 public listener 경로에서 구독 전용 요청은 거절 사례마다 어떤 gateway에도 닿지 않는다(외부 호출 0).
    /// 같은 상태에서 헤더가 없으면 기존 정책대로 API 키가 받는다(대조군). 시험 판정(`X-Ojak-Dry-Run`)은 허용 사례도 보내지 않는다.
    #[test]
    fn subscription_only_requests_never_reach_a_gateway_when_refused() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let now = now_ms();
        let model = "claude-sonnet-5-5";
        let key = format!("sk-ant-api03-{}", "w".repeat(40));
        register_api(&h, "api-strict", &key);
        let mut subscription = Account {
            id: "sub-strict".into(), tool: "claude".into(), provider: "anthropic".into(), enabled: true, auth_status: "authenticated".into(),
            email: Some("strict@example.test".into()), identity_key: Some("anthropic|email:strict@example.test|workspace:o".into()),
            buckets: vec![bucket("7d", None, 100.0, DAY, now)], ..Account::default()
        };
        {
            let store = h.bridge.service.lock().unwrap();
            crate::store::save_account(&store.connection, &subscription).unwrap();
            let mut policy = crate::store::policy(&store.connection).unwrap();
            policy.use_api_credit_after_limit = true;
            policy.use_extra_usage_after_limit = true;
            crate::store::set_metadata(&store.connection, "policy", &policy).unwrap();
        }
        let ok = |text: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {{\"type\":\"done\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{text}\"}}],\"usage\":{{\"input\":1,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":2}}}}}}\n\n");
        let sub_served = scripted_gateway(&h, Gateway {
            provider: "anthropic".into(), identity: "email:strict@example.test|org:o".into(), email: "strict@example.test".into(), org: "o".into(),
            native_account: Some(subscription.id.clone()), api_credit: false, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, ok("subscription-answer"));
        let api_served = scripted_gateway(&h, Gateway {
            provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key),
            email: String::new(), org: String::new(), native_account: Some("api-strict".into()), api_credit: true,
            native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, ok("api-answer"));
        let served = || (sub_served.load(Ordering::SeqCst), api_served.load(Ordering::SeqCst));
        let body = json!({"modelId":model,"options":{"model":{"id":model,"provider":"anthropic"},"sessionId":"strict-session"}}).to_string();
        let ask = |extra: &str| {
            let request = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", h.public_token, body.len());
            let response = exchange(h.public, &request);
            wait_idle(&h.bridge);
            response
        };
        let save = |subscription: &Account| crate::store::save_account(&h.bridge.service.lock().unwrap().connection, subscription).unwrap();
        // 모르는 값: 본문을 보기 전에 400.
        let unsupported = ask("X-Ojak-Billing: credits\r\n");
        assert!(unsupported.starts_with("HTTP/1.1 400 ") && unsupported.contains("BRIDGE_BILLING_UNSUPPORTED"), "{unsupported}");
        // 구독 소진 + API 키 열림: 구독 전용은 409, 시험 판정도 같다.
        for extra in ["X-Ojak-Billing: subscription-only\r\n", "X-Ojak-Billing: subscription-only\r\nX-Ojak-Dry-Run: 1\r\n"] {
            let refused = ask(extra);
            assert!(refused.starts_with("HTTP/1.1 409 ") && refused.contains("BRIDGE_SUBSCRIPTION_ONLY_UNAVAILABLE"), "{refused}");
        }
        // 안전 여유 안쪽(97%)·한도 미확인(버킷 없음)도 거절한다.
        for buckets in [vec![bucket("7d", None, 97.0, DAY, now_ms())], Vec::new()] {
            subscription.buckets = buckets;
            save(&subscription);
            let refused = ask("X-Ojak-Billing: subscription-only\r\n");
            assert!(refused.contains("BRIDGE_SUBSCRIPTION_ONLY_UNAVAILABLE"), "{refused}");
        }
        assert_eq!(served(), (0, 0), "거절 사례는 어떤 gateway에도 닿지 않는다");
        // 허용 사례의 시험 판정: 경로만 알리고 보내지 않는다.
        subscription.buckets = vec![bucket("7d", None, 10.0, DAY, now_ms())];
        save(&subscription);
        let decided = ask("X-Ojak-Billing: subscription-only\r\nX-Ojak-Dry-Run: 1\r\n");
        assert!(decided.starts_with("HTTP/1.1 200 ") && decided.contains("\"route\":\"subscription\"") && decided.contains("\"submitted\":false"), "{decided}");
        assert_eq!(served(), (0, 0));
        assert!(!h.bridge.state().sessions.contains_key("strict-session"), "시험 판정은 세션 고정을 남기지 않는다");
        // 실제 허용: 구독 gateway만 한 번.
        assert!(ask("X-Ojak-Billing: subscription-only\r\n").contains("subscription-answer"));
        assert_eq!(served(), (1, 0));
        // 대조군: 같은 소진 상태에서 헤더가 없으면 기존 정책대로 API 키가 받는다.
        subscription.buckets = vec![bucket("7d", None, 100.0, DAY, now_ms())];
        save(&subscription);
        h.bridge.state().sessions.clear();
        assert!(ask("").contains("api-answer"));
        assert_eq!(served(), (1, 1));
    }

    fn free_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn claude_api_shared_recovery_returns_to_subscription_without_clearing_model_or_unknown_limits() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for basis in ["shared", "model", "unknown"] {
            let h = harness(Duration::from_secs(10));
            let now = now_ms();
            let model = "claude-sonnet-5-5";
            let key = format!("sk-ant-api03-{}", "v".repeat(40));
            register_api(&h, "api-recovery", &key);
            let mut subscription = Account {
                id: "sub-recovery".into(), tool: "claude".into(), provider: "anthropic".into(), enabled: true, auth_status: "authenticated".into(),
                email: Some("recovery@example.test".into()), identity_key: Some("anthropic|email:recovery@example.test|workspace:o".into()),
                buckets: vec![bucket("7d", None, if basis == "unknown" { 10.0 } else { 100.0 }, DAY, now)], ..Account::default()
            };
            if basis == "model" { subscription.buckets.push(bucket("sonnet", Some("sonnet"), 100.0, DAY, now)); }
            {
                let store = h.bridge.service.lock().unwrap();
                crate::store::save_account(&store.connection, &subscription).unwrap();
                let mut policy = crate::store::policy(&store.connection).unwrap();
                policy.use_api_credit_after_limit = true;
                crate::store::set_metadata(&store.connection, "policy", &policy).unwrap();
            }
            let gateway = Gateway {
                provider: "anthropic".into(), identity: "email:recovery@example.test|org:o".into(), email: "recovery@example.test".into(), org: "o".into(),
                native_account: Some(subscription.id.clone()), api_credit: false, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
            };
            let sub_key = gateway.key();
            let sub_served = scripted_gateway(&h, gateway, b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"done\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"subscription-recovered\"}]}}\n\n");
            let api_served = scripted_gateway(&h, Gateway {
                provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key),
                email: String::new(), org: String::new(), native_account: Some("api-recovery".into()), api_credit: true,
                native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
            }, b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"done\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"api-recovery-answer\"}],\"usage\":{\"input\":1,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":2}}}\n\n");
            let scope = quota_response_scope("anthropic", model, &subscription.buckets, now, FRESH);
            assert_eq!(scope.as_deref(), if basis == "shared" { None } else { Some("sonnet") });
            h.bridge.state().blocks.push(Block {
                key: sub_key.clone(), scope, until: now + DAY, observed_at: now - 1, reason: "사용량 한도 소진".into(), quota: true, estimate: false,
            });
            let body = json!({"modelId":model,"options":{"model":{"id":model,"provider":"anthropic"},"sessionId":"recovery-session"}}).to_string();
            let request = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", h.public_token, body.len());
            let ask = || { let response = exchange(h.public, &request); wait_idle(&h.bridge); response };
            let refresh_blocks = || {
                let refreshed = accounts(&h.bridge.service.lock().unwrap().connection).unwrap();
                let mut state = h.bridge.state();
                let State { blocks, gateways, .. } = &mut *state;
                retain_quota_blocks(blocks, gateways, Some(&refreshed), now_ms());
            };
            assert!(ask().contains("api-recovery-answer"), "{basis}");
            assert_eq!(api_served.load(Ordering::SeqCst), 1);
            assert_eq!(sub_served.load(Ordering::SeqCst), 0);
            subscription.buckets[0] = bucket("7d", None, 10.0, DAY, now_ms());
            crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &subscription).unwrap();
            refresh_blocks();
            if basis != "shared" {
                assert!(ask().contains("api-recovery-answer"), "common recovery must not clear {basis}");
                assert_eq!(sub_served.load(Ordering::SeqCst), 0);
                assert_eq!(api_served.load(Ordering::SeqCst), 2);
                subscription.buckets.retain(|bucket| bucket.model.is_none());
                subscription.buckets.push(bucket("sonnet", Some("sonnet"), 10.0, DAY, now_ms()));
                crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &subscription).unwrap();
                refresh_blocks();
            }
            assert!(h.bridge.state().blocks.is_empty(), "{basis}");
            assert!(ask().contains("subscription-recovered"), "{basis}");
            assert_eq!(sub_served.load(Ordering::SeqCst), 1);
            assert_eq!(api_served.load(Ordering::SeqCst), if basis == "shared" { 1 } else { 2 });
            assert_eq!(h.bridge.state().sessions["recovery-session"].key, sub_key);
        }
    }

    #[test]
    fn claude_api_only_honors_opt_in_period_and_authentication_without_subscription_login() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let now = now_ms();
        let key = format!("sk-ant-api03-{}", "r".repeat(40));
        register_api(&h, "api-only", &key);
        let mut subscription = Account { id: "disabled-sub".into(), tool: "claude".into(), provider: "anthropic".into(), enabled: false, auth_status: "authenticated".into(), ..Account::default() };
        crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &subscription).unwrap();
        {
            let mut state = h.bridge.state();
            state.authenticated_providers = Some(BTreeSet::new());
            state.native_errors.insert("anthropic".into(), "ACCOUNT_DISABLED".into());
        }
        let served = scripted_gateway(&h, Gateway {
            provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key),
            email: String::new(), org: String::new(), native_account: Some("api-only".into()), api_credit: true,
            native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"done\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"api-answer\"}],\"usage\":{\"input\":10,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":11}}}\n\n");
        let body = json!({"modelId":"claude-sonnet-5-5","options":{"model":{"id":"claude-sonnet-5-5","provider":"anthropic"}}}).to_string();
        let request = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", h.public_token, body.len());
        let ask = || { let response = exchange(h.public, &request); wait_idle(&h.bridge); response };
        assert!(ask().contains("API_OPT_IN_OFF"));
        assert_eq!(served.load(Ordering::SeqCst), 0);
        let mut policy = crate::store::policy(&h.bridge.service.lock().unwrap().connection).unwrap();
        policy.use_api_credit_after_limit = true;
        crate::store::set_metadata(&h.bridge.service.lock().unwrap().connection, "policy", &policy).unwrap();
        assert!(ask().contains("api-answer"));
        assert_eq!(served.load(Ordering::SeqCst), 1);
        policy.api_credit_grants = vec![aam_protocol::ApiCreditGrant {
            id: "period".into(), account_ids: vec!["api-only".into()], budget_usd: 200.0,
            starts_at: now - DAY, expires_at: now - 1, confirmed_at: now - DAY, source: "manual".into(),
            expiry_source: aam_protocol::ExpirySource::Exact, billing_estimate: None,
        }];
        crate::store::set_metadata(&h.bridge.service.lock().unwrap().connection, "policy", &policy).unwrap();
        assert!(ask().contains("API_PERIOD_EXPIRED"));
        assert_eq!(served.load(Ordering::SeqCst), 1);
        policy.api_credit_grants[0].starts_at = now + DAY;
        policy.api_credit_grants[0].expires_at = now + 2 * DAY;
        crate::store::set_metadata(&h.bridge.service.lock().unwrap().connection, "policy", &policy).unwrap();
        assert!(ask().contains("API_PERIOD_NOT_STARTED"));
        assert_eq!(served.load(Ordering::SeqCst), 1);
        policy.api_credit_grants[0].starts_at = now - DAY;
        crate::store::set_metadata(&h.bridge.service.lock().unwrap().connection, "policy", &policy).unwrap();
        assert!(ask().contains("api-answer"));
        assert_eq!(served.load(Ordering::SeqCst), 2);
        let mut account = crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-only").unwrap();
        crate::store::record_api_credit(&mut h.bridge.service.lock().unwrap().connection, "api-only", None, Some(200.0), now).unwrap();
        assert!(ask().contains("API_MONTHLY_CAP"));
        assert_eq!(served.load(Ordering::SeqCst), 2);
        account.auth_status = "auth-required".into();
        crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &account).unwrap();
        assert!(ask().contains("API_AUTH_REQUIRED"));
        assert_eq!(served.load(Ordering::SeqCst), 2);
        account.auth_status = "authenticated".into();
        policy.api_credit_monthly_limit_usd = 300.0;
        crate::store::set_metadata(&h.bridge.service.lock().unwrap().connection, "policy", &policy).unwrap();
        crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &account).unwrap();
        subscription.enabled = true;
        subscription.auth_status = "auth-required".into();
        crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &subscription).unwrap();
        h.bridge.state().native_errors.insert("anthropic".into(), "AUTH_REQUIRED".into());
        assert!(ask().contains("AUTH_REQUIRED"));
        assert_eq!(served.load(Ordering::SeqCst), 2, "missing active subscription is not an API-only configuration");
    }

    #[test]
    fn claude_api_stream_failover_requires_pre_output_quota_and_keeps_other_failures_unpaid() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
        for (response, should_pay) in [
            (format!("{head}{PI_EMPTY_START}{PI_QUOTA_ERROR}"), true),
            (format!("{head}{PI_EMPTY_START}data: {{\"type\":\"error\",\"error\":{{\"errorMessage\":\"usage_limit exceeded\"}}}}\n\n"), true),
            (format!("{head}{PI_EMPTY_START}data: {{\"type\":\"error\",\"error\":{{\"errorMessage\":\"429 rate_limit_error retry-after-ms=1000\"}}}}\n\n"), false),
            ("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), false),
            ("HTTP/1.1 529 Overloaded\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), false),
            (format!("{head}{PI_EMPTY_START}data: {{\"type\":\"text_delta\",\"delta\":\"visible\"}}\n\n{PI_QUOTA_ERROR}"), false),
            (String::new(), false),
        ] {
            let h = harness(Duration::from_secs(10));
            let now = now_ms();
            let key = format!("sk-ant-api03-{}", "s".repeat(40));
            register_api(&h, "api", &key);
            let mut served_subscriptions = Vec::new();
            for name in ["one", "two"] {
                let account = Account {
                    id: name.into(), tool: "claude".into(), provider: "anthropic".into(), enabled: true, auth_status: "authenticated".into(),
                    email: Some(format!("{name}@example.test")), identity_key: Some(format!("anthropic|email:{name}@example.test|workspace:o")),
                    buckets: vec![bucket("7d", None, 10.0, DAY, now)], ..Account::default()
                };
                crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &account).unwrap();
                served_subscriptions.push(scripted_gateway(&h, Gateway {
                    provider: "anthropic".into(), identity: format!("email:{name}@example.test|org:o"), email: format!("{name}@example.test"), org: "o".into(),
                    native_account: Some(name.into()), api_credit: false, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
                }, response.clone()));
            }
            let served_api = scripted_gateway(&h, Gateway {
                provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key),
                email: String::new(), org: String::new(), native_account: Some("api".into()), api_credit: true,
                native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
            }, format!("{head}data: {{\"type\":\"done\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"paid-sonnet\"}}],\"usage\":{{\"input\":1,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":2}}}}}}\n\n"));
            {
                let store = h.bridge.service.lock().unwrap();
                let mut policy = crate::store::policy(&store.connection).unwrap();
                policy.use_api_credit_after_limit = true;
                crate::store::set_metadata(&store.connection, "policy", &policy).unwrap();
            }
            let body = json!({"modelId":"claude-sonnet-5-5","options":{"model":{"id":"claude-sonnet-5-5","provider":"anthropic"}}}).to_string();
            let request = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", h.public_token, body.len());
            let result = exchange(h.public, &request);
            wait_idle(&h.bridge);
            assert_eq!(served_api.load(Ordering::SeqCst), usize::from(should_pay), "{response} => {result}");
            if should_pay {
                assert!(result.contains("paid-sonnet"), "{result}");
                assert!(served_subscriptions.iter().all(|served| served.load(Ordering::SeqCst) == 1));
                assert!(h.bridge.state().blocks.iter().all(|block| block.scope.as_deref() == Some("sonnet")));
            } else if response.contains("\"visible\"") {
                assert!(result.contains("visible") && result.contains("rate_limit_error"), "{result}");
            } else if response.is_empty() {
                assert!(result.contains("BRIDGE_EXECUTION_UNKNOWN"), "{result}");
            }
        }
    }

    /// 실제 브릿지 `stream()` 경로: 구독이 신선하게 소진되면 정책을 켰을 때만 API 키 gateway로 가고, 로그에 `api-credit`을 남기며,
    /// 응답의 종료 이벤트 usage(설치된 omp 18.12.0-ojak.2 auth-gateway의 실제 `done` 형식: `usage`에 `cost` 객체가 들어 있음)로
    /// 월 추정액을 올린다. 구독 계정에는 보내지 않는다.
    #[test]
    fn exhausted_subscription_routes_stream_to_api_key_only_when_enabled_and_meters_usage() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let now = now_ms();
        let subscription = Account {
            id: "sub-1".into(), tool: "claude".into(), provider: "anthropic".into(), enabled: true, auth_status: "authenticated".into(),
            email: Some("sub@example.test".into()), identity_key: Some("anthropic|email:sub@example.test|workspace:o".into()),
            buckets: vec![bucket("7d", None, 100.0, DAY, now)],
            ..Account::default()
        };
        let key = format!("sk-ant-api03-{}", "e".repeat(40));
        {
            let store = h.bridge.service.lock().unwrap();
            crate::store::save_account(&store.connection, &subscription).unwrap();
        }
        register_api(&h, "api-e", &key);
        const SUB: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"done\"}\n\n";
        const API: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"start\"}\n\ndata: {\"type\":\"done\",\"reason\":\"stop\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"api\":\"anthropic-messages\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5-5\",\"usage\":{\"input\":1000000,\"output\":100000,\"cacheRead\":2000000,\"cacheWrite\":0,\"totalTokens\":3100000,\"cost\":{\"input\":0.0,\"output\":0.0,\"cacheRead\":0.0,\"cacheWrite\":0.0,\"total\":0.0}},\"stopReason\":\"stop\",\"timestamp\":1}}\n\ndata: [DONE]\n\n";
        let sub_served = scripted_gateway(&h, Gateway {
            provider: "anthropic".into(), identity: "email:sub@example.test|org:o".into(), email: "sub@example.test".into(), org: "o".into(),
            native_account: None, api_credit: false, native_port: 0, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, SUB);
        let api_served = scripted_gateway(&h, Gateway {
            provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key), email: String::new(), org: String::new(),
            native_account: Some("api-e".into()), api_credit: true, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, API);
        let request = |session: &str| {
            let body = json!({"modelId": OPUS, "options": {"model": {"id": OPUS, "provider": "anthropic"}, "sessionId": session}}).to_string();
            format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", h.public_token, body.len())
        };
        // 정책 꺼짐: 키로 보내지 않는다(구독도 소진이라 아무 데도 보내지 않는다).
        let off = exchange(h.public, &request("s-off"));
        assert!(!off.starts_with("HTTP/1.1 200 "), "{off}");
        assert_eq!(api_served.load(Ordering::SeqCst), 0);
        // 정책 켬: 키 gateway로 보내고 응답을 그대로 넘긴다.
        {
            let store = h.bridge.service.lock().unwrap();
            let mut policy = crate::store::policy(&store.connection).unwrap();
            policy.use_api_credit_after_limit = true;
            crate::store::set_metadata(&store.connection, "policy", &policy).unwrap();
        }
        let on = exchange(h.public, &request("s-on"));
        assert!(on.starts_with("HTTP/1.1 200 ") && on.contains("\"type\":\"done\""), "{on}");
        assert_eq!((api_served.load(Ordering::SeqCst), sub_served.load(Ordering::SeqCst)), (1, 0));
        wait_idle(&h.bridge);
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        let line = log.lines().find(|line| line.contains("session=s-on")).unwrap_or_else(|| panic!("{log}"));
        assert!(line.ends_with(" api-credit"), "{line}");
        assert!(!log.contains(&key) && !log.contains("sk-ant"), "key leaked into bridge.log");
        // Opus 5.5: 1M input × $4 + 0.1M output × $20 + 2M cache read × $0.20 = $6.40
        let state = crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-e").unwrap().api_credit.unwrap();
        assert!((state.used_usd - 6.40).abs() < 1e-9, "{}", state.used_usd);
        assert_eq!(state.unmetered_requests, 0);
    }

    /// 내부 인증 연결이 한꺼번에 몰려 자리가 차도, 곧 비면 거절하지 않는다.
    #[test]
    fn a_burst_of_native_connections_waits_for_a_slot_instead_of_being_refused() {
        let h = harness(Duration::from_secs(10));
        let mut held = Vec::new();
        while let Ok(permit) = h.bridge.admission.admit(admission::Scope::Native) {
            held.push(permit);
        }
        let native = h.native;
        let reply = std::thread::spawn(move || exchange(native, "GET /native/none/v1/healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"));
        std::thread::sleep(Duration::from_millis(300));
        drop(held);
        assert!(reply.join().unwrap().starts_with("HTTP/1.1 200 "));
    }

    /// 서비스가 다시 시작해도 대화는 쓰던 계정을 이어 쓰고, 아직 안 끝난 차단만 남는다. 바뀐 것이 없으면 쓰지 않는다.
    #[test]
    fn conversations_and_live_blocks_survive_a_restart() {
        let h = harness(Duration::from_secs(5));
        let now = now_ms();
        let sticky = |key: &str, last_used: i64| Sticky { key: key.into(), model: "m".into(), cwd: None, last_used, requests: 3 };
        let blocked = |key: &str, until: i64, reason: &str| Block { key: key.into(), scope: None, until, observed_at: now, reason: reason.into(), quota: true, estimate: false };
        {
            let mut state = h.bridge.state();
            state.sessions.insert("s1".into(), sticky("acct-b", now));
            state.sessions.insert("gone".into(), sticky("acct-a", now));
            state.blocks = vec![blocked("acct-a", now + 60_000, "한도"), blocked("acct-c", now - 1, "끝남")];
        }
        h.bridge.save_runtime(false);
        h.bridge.state().sessions.remove("gone");
        h.bridge.save_runtime(false);
        let changes = || h.bridge.service.lock().unwrap().connection.total_changes();
        let before = changes();
        h.bridge.save_runtime(false);
        assert_eq!(changes(), before, "바뀐 것이 없으면 디스크에 쓰지 않는다");
        // 같은 저장소로 새 브릿지를 만든다.
        let next = Bridge::with_config(&h.bridge.service, Duration::from_secs(5), admission::Config::default(), None);
        let state = next.state();
        assert_eq!(state.sessions.keys().collect::<Vec<_>>(), ["s1"]);
        assert_eq!(state.sessions["s1"], sticky("acct-b", now));
        assert_eq!(state.blocks, [blocked("acct-a", now + 60_000, "한도")]);
    }

    fn stream_request(token: &str, session: usize) -> String {
        let body = json!({"modelId": "anthropic/claude-test", "options": {"model": {"id": "claude-test", "provider": "anthropic"}, "sessionId": format!("s-{session}")}}).to_string();
        format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    #[test]
    fn cwd_header_decodes_only_well_formed_utf8_escapes() {
        assert_eq!(percent_decoded("%2FUsers%2Fme%2F%ED%94%84%EB%A1%9C%EC%A0%9D%ED%8A%B8%20a").as_deref(), Some("/Users/me/프로젝트 a"));
        assert_eq!(percent_decoded("plain").as_deref(), Some("plain"));
        for broken in ["%", "%2", "%zz", "%ff"] {
            assert_eq!(percent_decoded(broken), None, "{broken}");
        }
    }

    #[test]
    fn client_json_preserves_scalars_and_literal_escapes_while_replacing_unpaired_surrogates() {
        for (input, expected) in [
            (r#""\ud835""#, "\u{fffd}"),
            (r#""\udc00""#, "\u{fffd}"),
            (r#""\uD835\uDC00""#, "\u{1d400}"),
            (r#""\\ud835""#, "\\ud835"),
            (r#""\\\ud835""#, "\\\u{fffd}"),
            (r#""\ud835\ud835\udc00""#, "\u{fffd}\u{1d400}"),
            (r#""\ud835\n끝""#, "\u{fffd}\n끝"),
        ] {
            assert_eq!(parse_client_json(&mut input.as_bytes().to_vec()).unwrap(), json!(expected));
        }
        let mut mixed = br#"{"literal":"\\ud835","pair":"\ud835\udc00","bad":"\ud835"}"#.to_vec();
        assert_eq!(parse_client_json(&mut mixed).unwrap(), json!({"literal":"\\ud835","pair":"\u{1d400}","bad":"\u{fffd}"}));
        for malformed in [r#"{"x":"\ud835",}"#, r#"{"x":"\ud835"#, r#"{"x":"\ud83z"}"#] {
            assert!(parse_client_json(&mut malformed.as_bytes().to_vec()).is_err());
        }
    }

    #[test]
    fn unpaired_surrogate_context_reaches_upstream_once() {
        let h = harness(Duration::from_secs(5));
        let gateway = synthetic_gateway(&h);
        gateway.release.store(true, Ordering::SeqCst);
        let payload = r#"{"modelId":"anthropic/claude-test","context":{"messages":[{"role":"toolResult","content":[{"type":"text","text":"ok"}],"details":{"displayContent":{"text":"\ud835"}}}]},"options":{}}"#;
        let request = format!(
            "POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            h.public_token, payload.len(), payload
        );
        let response = exchange(h.public, &request);
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        assert!(response.contains(r#""type":"done""#));
        assert_eq!(gateway.served.load(Ordering::SeqCst), 1);
        wait_idle(&h.bridge);
    }

    #[test]
    fn invalid_json_rejects_incomplete_body_without_forwarding_or_leaking_content() {
        assert_invalid_json_rejection(r#"{"private":"secret-marker""#, "Eof");
    }

    #[test]
    fn invalid_json_rejects_syntax_error_without_forwarding_or_leaking_content() {
        assert_invalid_json_rejection(r#"{"private":"secret-marker",}"#, "Syntax");
    }

    fn assert_invalid_json_rejection(payload: &str, category: &str) {
        let h = harness(Duration::from_secs(5));
        let gateway = synthetic_gateway(&h);
        let request = format!(
            "POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            h.public_token, payload.len(), payload
        );
        let response = exchange(h.public, &request);
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["error"]["code"], "BRIDGE_INVALID_JSON");
        assert_eq!(body["error"]["submitted"], false);
        assert_eq!(body["error"]["category"], category);
        assert_eq!(body["error"]["declaredLength"], payload.len());
        assert_eq!(body["error"]["receivedLength"], payload.len());
        assert_eq!(gateway.served.load(Ordering::SeqCst), 0);
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        assert!(!response.contains("secret-marker"));
        assert!(!log.contains("secret-marker"));
        assert!(log.contains(&format!("category={category}")));
        assert!(log.lines().all(|line| parse_usage_line(line).is_none()));
        wait_idle(&h.bridge);
    }

    #[test]
    fn lost_upstream_response_never_replays_on_another_account() {
        let h = harness(Duration::from_secs(5));
        let first = synthetic_gateway_with_disconnect(&h, true);
        let second = synthetic_gateway_with_disconnect(&h, true);
        let response = exchange(h.public, &stream_request(&h.public_token, 1));
        assert!(response.starts_with("HTTP/1.1 502 "), "{response}");
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["error"]["code"], "BRIDGE_EXECUTION_UNKNOWN");
        assert_eq!(body["error"]["submitted"], true);
        assert_eq!(first.served.load(Ordering::SeqCst) + second.served.load(Ordering::SeqCst), 1);
        wait_idle(&h.bridge);
    }

    #[test]
    fn clients_without_execution_fencing_are_refused_before_forwarding() {
        let h = harness(Duration::from_secs(5));
        let gateway = synthetic_gateway(&h);
        let request = stream_request(&h.public_token, 1).replace("X-Ojak-Admission: 1\r\n", "");
        let response = exchange(h.public, &request);
        assert!(response.starts_with("HTTP/1.1 409 "), "{response}");
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["error"]["code"], "BRIDGE_CLIENT_UPGRADE_REQUIRED");
        assert_eq!(gateway.served.load(Ordering::SeqCst), 0);
        wait_idle(&h.bridge);
    }

    fn eventually(what: &str, condition: impl Fn() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(20);
        while !condition() {
            assert!(std::time::Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 스트림 하나를 열어 첫 이벤트를 받은 뒤 붙잡는다. 끝까지 읽은 응답 전체를 돌려준다.
    fn hold_stream(address: SocketAddr, request: String, first: std::sync::mpsc::Sender<()>) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut client = TcpStream::connect(address).unwrap();
            client.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            client.write_all(request.as_bytes()).unwrap();
            let mut text = String::new();
            let mut chunk = [0u8; 1024];
            let mut signalled = false;
            loop {
                match client.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => text.push_str(&String::from_utf8_lossy(&chunk[..read])),
                }
                if !signalled && text.contains("\"start\"") {
                    signalled = true;
                    let _ = first.send(());
                }
            }
            text
        })
    }

    /// 인수 기준: 128개 스트림을 동시에 붙잡아도 healthz·모델 목록·native 짧은 제어·status가 계속 응답하고,
    /// upstream은 요청마다 정확히 한 번만 호출되며(재시도·재전송 없음), 끝나면 모든 몫이 돌아온다.
    #[test]
    fn a_hundred_twenty_eight_held_streams_keep_control_native_and_status_responsive() {
        let h = harness(Duration::from_secs(10));
        register_native(&h, "acc");
        let gateway = synthetic_gateway(&h);
        let (first, ready) = std::sync::mpsc::channel();
        let clients: Vec<_> = (0..128).map(|index| hold_stream(h.public, stream_request(&h.public_token, index), first.clone())).collect();
        for _ in 0..128 {
            ready.recv_timeout(Duration::from_secs(30)).expect("a stream did not reach its first event");
        }
        let snapshot = h.bridge.admission.snapshot();
        assert_eq!((snapshot.counts.models, snapshot.counts.waiting), (128, 0));
        assert_eq!(gateway.held.load(Ordering::SeqCst), 128);

        let started = std::time::Instant::now();
        assert!(get(h.public, "/healthz", None).starts_with("HTTP/1.1 200 "));
        assert!(get(h.public, "/v1/providers", Some(&h.public_token)).starts_with("HTTP/1.1 200 "));
        assert!(post(h.native, "/native/acc/v1/credential/1/disable", &h.native_token, "").starts_with("HTTP/1.1 200 "));
        assert!(get(h.native, "/native/acc/v1/healthz", None).starts_with("HTTP/1.1 200 "));
        let status = serde_json::to_value(h.bridge.status()).unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "control took {:?} with 128 held streams", started.elapsed());
        assert_eq!(status["connections"]["public"]["longActive"], 128);
        assert_eq!(status["connections"]["public"]["rejected"], 0);
        assert!(status["connections"]["modelQueue"]["bodyBytes"].as_u64().unwrap() < 1 << 20, "held streams keep only their small gateway body");

        gateway.release.store(true, Ordering::SeqCst);
        for client in clients {
            let response = client.join().unwrap();
            assert!(response.starts_with("HTTP/1.1 200 ") && response.contains("\"done\""), "{response}");
        }
        assert_eq!(gateway.served.load(Ordering::SeqCst), 128, "no stream was retried or replayed upstream");
        wait_idle(&h.bridge);
        assert_eq!(h.bridge.admission.snapshot().body_bytes, 0);
    }

    /// 몫이 가득 찬 동안 인증된 요청은 본문을 읽거나 잡지 않고 기다리다가, 자리가 나지 않으면 구조화된 거절을 받는다.
    /// 인증이 없는 요청은 기다리지 않고 곧바로 401이다. 기다리는 요청이 있어도 제어는 응답한다.
    #[test]
    fn a_queued_model_request_holds_no_body_and_unauthenticated_requests_never_wait() {
        let h = harness_with(Duration::from_secs(10), admission::Config { model_wait: Duration::from_millis(900), ..admission::Config::default() });
        let mut held = Vec::new();
        while let Ok(mut permit) = h.bridge.admission.admit(admission::Scope::Public) {
            if permit.promote().is_err() { break; }
            held.push(permit);
        }
        assert_eq!(held.len(), h.bridge.admission.limits().models);
        let waiting = {
            let (address, token) = (h.public, h.public_token.clone());
            std::thread::spawn(move || {
                // 64 MiB를 선언만 하고 본문은 보내지 않는다. 몫을 얻기 전에는 읽지 않으므로 서버는 본문을 기다리지 않는다.
                let head = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nX-Ojak-Admission: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", 64 << 20);
                exchange(address, &head)
            })
        };
        eventually("request queued", || h.bridge.admission.snapshot().counts.waiting == 1);
        let during = h.bridge.admission.snapshot();
        assert_eq!(during.body_bytes, 0, "a queued request must hold no body memory");
        let started = std::time::Instant::now();
        let unauthenticated = post(h.public, "/v1/pi/stream", "wrong-token", "{}");
        assert!(unauthenticated.starts_with("HTTP/1.1 401 "), "{unauthenticated}");
        assert!(started.elapsed() < Duration::from_millis(500), "unauthenticated requests must not wait for a slot");
        assert_eq!(h.bridge.admission.snapshot().counts.waiting, 1, "unauthenticated requests never enter the queue");
        assert!(get(h.public, "/healthz", None).starts_with("HTTP/1.1 200 "));
        let timed_out = waiting.join().unwrap();
        assert!(timed_out.starts_with("HTTP/1.1 503 ") && timed_out.contains("BRIDGE_QUEUE_TIMEOUT"), "{timed_out}");
        let snapshot = h.bridge.admission.snapshot();
        assert_eq!((snapshot.counts.waiting, snapshot.wait_timeouts, snapshot.body_bytes), (0, 1, 0));
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        assert!(log.contains("outcome=overload scope=public class=queue_timeout"), "{log}");
        assert!(h.bridge.state().blocks.is_empty(), "queue timeout is not a provider limit");
        // 자리가 돌아오면(과부하 회복) 같은 경로가 다시 받아들인다.
        drop(held);
        wait_idle_models(&h.bridge);
        assert_eq!(h.bridge.admission.snapshot().counts.models, 0);
    }

    fn wait_idle_models(bridge: &Bridge) {
        eventually("model slots returned", || bridge.admission.snapshot().counts.models == 0);
    }

    /// 합계 본문 예산: 선언 길이가 큰 요청 하나가 예산을 쥐면 다음 요청은 기다리다 `payload`로 거절되고, 예약은 연결이 끝나면 돌아온다.
    #[test]
    fn the_total_body_budget_refuses_extra_payload_and_returns_when_the_connection_ends() {
        let budget = admission::Config::default().body_budget.min(512 << 20);
        let config = admission::Config { model_wait: Duration::from_millis(400), body_budget: budget, ..admission::Config::default() };
        let h = harness_with(Duration::from_secs(3), config);
        let first = {
            let (address, token) = (h.public, h.public_token.clone());
            std::thread::spawn(move || {
                let head = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nX-Ojak-Admission: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", 64 << 20);
                // 본문을 보내지 않고 연결을 붙잡는다.
                let mut client = TcpStream::connect(address).unwrap();
                client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                client.write_all(head.as_bytes()).unwrap();
                let mut response = String::new();
                let _ = client.read_to_string(&mut response);
                response
            })
        };
        eventually("budget reserved", || h.bridge.admission.snapshot().body_bytes == 512 << 20);
        let refused = post(h.public, "/v1/pi/stream", &h.public_token, "{}");
        assert!(refused.starts_with("HTTP/1.1 503 ") && refused.contains("BRIDGE_BUSY"), "{refused}");
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        assert!(log.contains("class=payload"), "{log}");
        assert!(get(h.public, "/healthz", None).starts_with("HTTP/1.1 200 "));
        // 본문 수신 마감(3초)이 지나면 첫 연결은 400으로 끝나고 예약이 돌아온다.
        let response = first.join().unwrap();
        assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
        wait_idle(&h.bridge);
        assert_eq!(h.bridge.admission.snapshot().body_bytes, 0);
    }

    /// 시스템 commit 압박: 새 모델 요청만 인증 뒤·본문 예약 전에 `BRIDGE_RESOURCE_PRESSURE`(503, Retry-After 없음)로 거절한다.
    /// 이미 몫을 쥔 스트림과 짧은 제어·native 경로는 영향이 없고, 한도 차단(quota)으로 기록되지 않으며, 해제 기준을 충분히 넘으면 회복한다.
    #[test]
    fn memory_pressure_refuses_only_new_model_requests_before_the_body_and_recovers() {
        use crate::runtime_health::{monotonic_ms, Sample};
        const MIB: u64 = 1024 * 1024;
        let h = harness_with(Duration::from_secs(10), admission::Config::default());
        register_native(&h, "acc");
        let guard = Arc::clone(h.bridge.admission.guard());
        let observe = |available: u64| {
            guard.observe(Sample { commit_limit: 16 * 1024 * MIB, commit_available: available, process_private: Some(300 * MIB), process_working_set: Some(200 * MIB) }, monotonic_ms());
        };
        // 표본이 없으면 unknown이며 새 요청을 막지 않는다.
        assert_eq!(serde_json::to_value(h.bridge.status()).unwrap()["resources"]["state"], "unknown");
        let mut running = h.bridge.admission.admit(admission::Scope::Public).unwrap();
        assert_eq!(running.promote_wait(&|| false), Ok(false));

        observe(100 * MIB);
        assert!(get(h.public, "/v1/admission", None).starts_with("HTTP/1.1 401 "));
        let readiness = get(h.public, "/v1/admission", Some(&h.public_token));
        let readiness: Value = serde_json::from_str(readiness.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(readiness["ready"], false);
        assert_eq!(readiness["reason"], "resource_pressure");
        // 64 MiB를 선언만 하고 본문은 보내지 않는다. 압박이면 본문을 읽기 전에 거절하므로 바로 응답이 온다.
        let head = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", h.public_token, 64 << 20);
        let started = std::time::Instant::now();
        let refused = exchange(h.public, &head);
        assert!(refused.starts_with("HTTP/1.1 503 ") && refused.contains("BRIDGE_RESOURCE_PRESSURE"), "{refused}");
        let rejection: Value = serde_json::from_str(refused.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(rejection["error"]["type"], "admission_wait");
        assert_eq!(rejection["error"]["submitted"], false);
        assert!(!refused.to_ascii_lowercase().contains("retry-after") && !refused.contains("BRIDGE_BUSY") && !refused.contains("QUEUE_TIMEOUT"), "{refused}");
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        assert_eq!(h.bridge.admission.snapshot().body_bytes, 0);
        // 쥐고 있던 스트림, 짧은 제어, 모델 목록, native 제어는 그대로다.
        assert_eq!(h.bridge.admission.snapshot().counts.models, 1);
        assert!(get(h.public, "/healthz", None).starts_with("HTTP/1.1 200 "));
        assert!(!get(h.public, "/v1/models", Some(&h.public_token)).contains("BRIDGE_RESOURCE_PRESSURE"));
        assert!(get(h.native, "/native/acc/v1/healthz", None).starts_with("HTTP/1.1 200 "));
        // 사용자 한도 차단이나 사용량 집계가 아니라 관측 가능한 overload 줄과 상태로만 남는다.
        assert!(h.bridge.state().blocks.is_empty());
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        assert!(log.contains("outcome=overload scope=public class=resource active=100 limit=512"), "{log}");
        assert!(!log.contains("->"), "{log}");
        let status = serde_json::to_value(h.bridge.status()).unwrap();
        assert_eq!((status["resources"]["state"].as_str(), status["resources"]["sample"].as_str()), (Some("pressure"), Some("fresh")));
        assert_eq!((status["resources"]["commitAvailableBytes"].as_u64(), status["resources"]["modelRejections"].as_u64()), (Some(100 * MIB), Some(1)));
        assert_eq!((status["resources"]["processPrivateBytes"].as_u64(), status["connections"]["public"]["rejected"].as_u64()), (Some(300 * MIB), Some(1)));

        // 해제 기준 아래 반등은 압박을 유지하고, 기준 이상이 연속 세 번이어야 회복한다.
        observe(700 * MIB);
        assert!(exchange(h.public, &head).contains("BRIDGE_RESOURCE_PRESSURE"));
        for _ in 0..3 {
            observe(4 * 1024 * MIB);
        }
        let admitted = post(h.public, "/v1/pi/stream", &h.public_token, "{}");
        assert!(!admitted.contains("BRIDGE_RESOURCE_PRESSURE"), "{admitted}");
        assert_eq!(serde_json::to_value(h.bridge.status()).unwrap()["resources"]["state"], "normal");
        let readiness = get(h.public, "/v1/admission", Some(&h.public_token));
        let readiness: Value = serde_json::from_str(readiness.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(readiness["ready"], true);
        drop(running);
        wait_idle(&h.bridge);
    }

    /// 실제 TCP로 요청 머리 뒤에 본문을 `body_len`바이트 올리면서 응답을 읽는다. 서버가 응답한 뒤에도 보내는 쪽은 계속 올린다.
    /// 돌려주는 값: (올리기 결과, 받은 응답 또는 읽기 오류). 응답이 reset으로 사라지면 둘 중 하나가 Err다.
    fn upload(address: SocketAddr, head: &str, body_len: usize) -> (io::Result<()>, io::Result<String>) {
        let mut client = TcpStream::connect(address).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut writer = client.try_clone().unwrap();
        let head = head.to_owned();
        let sender = std::thread::spawn(move || -> io::Result<()> {
            writer.set_write_timeout(Some(Duration::from_secs(10)))?;
            writer.write_all(head.as_bytes())?;
            let chunk = vec![b'x'; 64 * 1024];
            let mut left = body_len;
            while left > 0 {
                let size = left.min(chunk.len());
                writer.write_all(&chunk[..size])?;
                left -= size;
            }
            Ok(())
        });
        let mut bytes = Vec::new();
        let read = client.read_to_end(&mut bytes).map(|_| String::from_utf8_lossy(&bytes).into_owned());
        (sender.join().unwrap(), read)
    }

    /// 본문을 읽기 전에 하는 모든 거절(압박·인증·상한·경로)은 보내는 쪽이 아직 올리는 중이어도 응답이 reset 없이 끝까지 도착한다.
    /// 이전에는 읽지 않은 본문이 남은 채 소켓을 닫아 RST가 나가고 `fetch`가 `ECONNRESET`을 봤다. 인증 검사는 그대로이고 본문은 어디에도 쌓지 않는다.
    #[test]
    fn early_rejections_survive_an_upload_that_is_still_in_flight() {
        use crate::runtime_health::{monotonic_ms, Sample};
        const MIB: u64 = 1024 * 1024;
        let h = harness_with(Duration::from_secs(10), admission::Config::default());
        h.bridge.admission.guard().observe(
            Sample { commit_limit: 16 * 1024 * MIB, commit_available: 100 * MIB, process_private: Some(300 * MIB), process_working_set: Some(200 * MIB) },
            monotonic_ms(),
        );
        let head = |path: &str, token: &str, declared: usize| format!("POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n");
        let cases: Vec<(&str, String, usize, &str)> = vec![
            // 압박: 인증 뒤·본문 예약 전. 1 MiB 본문을 실제로 올린다.
            ("pressure", head("/v1/pi/stream", &h.public_token, MIB as usize), MIB as usize, "HTTP/1.1 503 "),
            // 인증 실패는 본문을 읽지 않는다.
            ("unauthenticated", head("/v1/pi/stream", "wrong-token", 4 << 20), 4 << 20, "HTTP/1.1 401 "),
            // 선언이 상한(64 MiB)을 넘는 요청은 400. 선언만 크고 실제로는 8 MiB를 올린다.
            ("oversize", head("/v1/pi/stream", &h.public_token, MAX_BODY + 1), 8 << 20, "HTTP/1.1 400 "),
            ("unknown path", head("/native/acc/v1/snapshot", &h.public_token, 2 << 20), 2 << 20, "HTTP/1.1 404 "),
        ];
        for (name, request_head, body_len, status) in cases {
            let (sent, response) = upload(h.public, &request_head, body_len);
            let response = response.unwrap_or_else(|error| panic!("{name}: response lost: {error}"));
            assert!(response.starts_with(status), "{name}: {response}");
            assert!(response.contains("\"error\""), "{name}: {response}");
            sent.unwrap_or_else(|error| panic!("{name}: upload was reset: {error}"));
        }
        assert!(h.bridge.state().blocks.is_empty(), "a refusal is not a provider limit");
        assert_eq!(h.bridge.admission.snapshot().body_bytes, 0, "refused requests hold no body memory");
        wait_idle(&h.bridge);
    }

    /// 응답 뒤 버리기는 유한하다. 끝없이 조금씩 보내는 상대는 시간 한도에서, 아무것도 안 보내고 연결만 쥔 상대는 무소식 한도에서
    /// 잘리고, 둘 다 연결 몫(permit)이 돌아온다. 새 연결도 그동안 받는다.
    #[test]
    fn draining_after_an_early_rejection_is_finite_for_slow_and_silent_peers() {
        let h = harness_with(Duration::from_secs(10), admission::Config::default());
        let head = format!("POST /v1/pi/stream HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer wrong-token\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", 64 << 20);

        // 조용히 연결만 쥔다: 응답은 바로 오고, 무소식 한도(250ms) 뒤 연결이 정리된다.
        let mut silent = TcpStream::connect(h.public).unwrap();
        silent.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        silent.write_all(head.as_bytes()).unwrap();
        let mut response = String::new();
        silent.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 401 "), "{response}");
        let started = std::time::Instant::now();
        wait_idle(&h.bridge);
        assert!(started.elapsed() < Duration::from_secs(2), "a silent peer must not hold the slot: {:?}", started.elapsed());

        // 끝없이 한 바이트씩 흘린다. 서버는 전체 한도(3초)에서 끊고 permit을 돌려준다. 그 뒤의 쓰기는 오류로 끝난다.
        let mut trickle = TcpStream::connect(h.public).unwrap();
        trickle.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        trickle.write_all(head.as_bytes()).unwrap();
        let mut writer = trickle.try_clone().unwrap();
        let started = std::time::Instant::now();
        let sender = std::thread::spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(15);
            while std::time::Instant::now() < until {
                if writer.write_all(b"x").is_err() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        });
        let mut response = String::new();
        trickle.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 401 "), "{response}");
        // 흘리는 연결이 남아 있어도 새 연결은 바로 처리된다.
        assert!(get(h.public, "/healthz", None).starts_with("HTTP/1.1 200 "));
        wait_idle(&h.bridge);
        assert!(started.elapsed() < CLOSE_DRAIN_DEADLINE + Duration::from_secs(3), "{:?}", started.elapsed());
        assert!(sender.join().unwrap(), "the server must close the connection once the drain window ends");
    }

    // ───────────── API 크레딧 fallback ─────────────

    const OPUS: &str = "claude-opus-5-5";
    const FRESH: i64 = 900_000;

    fn api_key_candidate(key: &str, paid: Option<i64>) -> Candidate {
        Candidate { api_credit: true, paid_fallback: paid, ..candidate(key, Vec::new()) }
    }
    fn spent(key: &str, now: i64) -> Candidate {
        candidate(key, vec![bucket("7d", None, 100.0, DAY, now)])
    }

    #[test]
    fn api_key_with_empty_buckets_is_never_a_regular_candidate() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let api = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH));
        // 구독이 남아 있으면 키는 절대 고르지 않는다. 키를 앞에 두어도 같다.
        let roomy = candidate("sub", vec![bucket("7d", None, 40.0, 5 * DAY, now)]);
        for pool in [vec![api.clone(), roomy.clone()], vec![roomy.clone(), api.clone()]] {
            let sub = pool.iter().position(|candidate| !candidate.api_credit).unwrap();
            assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(sub));
            assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &[], &[], 20.0, now), Some(sub));
        }
        // 안전 여유량 안쪽(90% 사용)뿐인 구독도 키보다 먼저다.
        let reserve_only = candidate("sub", vec![bucket("7d", None, 90.0, 5 * DAY, now)]);
        let pool = [api.clone(), reserve_only];
        assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &[], &[], 20.0, now), Some(1));
        // 버킷이 비어 있는(관측 없는) 구독도 일반 후보다.
        let unknown = candidate("sub", Vec::new());
        assert_eq!(choose(&[api.clone(), unknown], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
        // Claude API 옵트인이 있으면 구독이 없어도 API 전용으로 쓸 수 있다.
        assert_eq!(choose(&[api], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
    }


    const CODEX_MODEL: &str = "gpt-6-astra";

    #[test]
    fn openai_key_is_used_only_after_codex_subscriptions_are_exhausted_and_never_for_claude() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let openai = api_key_candidate("openai|openai-apikey:aaaaaaaaaaaa", Some(FRESH));
        let claude = api_key_candidate("anthropic|apikey:bbbbbbbbbbbb", Some(FRESH));
        // 구독이 남아 있으면 OpenAI 키는 고르지 않는다.
        let roomy = candidate("openai-codex|sub", vec![bucket("7d", None, 40.0, 5 * DAY, now)]);
        assert_eq!(choose(&[openai.clone(), roomy.clone()], "openai-codex", CODEX_MODEL, None, true, &none, &[], &[], 0.0, now), Some(1));
        // 모든 Codex 구독이 신선한 관측으로 소진되면 OpenAI 키가 받는다.
        let spent_sub = candidate("openai-codex|sub", vec![bucket("7d", None, 100.0, 5 * DAY, now)]);
        assert_eq!(choose(&[spent_sub.clone(), openai.clone()], "openai-codex", CODEX_MODEL, None, true, &none, &[], &[], 0.0, now), Some(1));
        // Claude 키는 Codex 요청에 쓰지 않는다.
        assert_eq!(choose(&[spent_sub.clone(), claude.clone()], "openai-codex", CODEX_MODEL, None, true, &none, &[], &[], 0.0, now), None);
        // OpenAI 키는 Claude 요청에 쓰지 않는다.
        let spent_claude = candidate("anthropic|sub", vec![bucket("7d", None, 100.0, 5 * DAY, now)]);
        assert_eq!(choose(&[spent_claude, openai.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), None);
        // 단가를 모르는 모델은 쓰지 않는다. 일부 구독만 소진이면 기다린다.
        assert_eq!(choose(&[spent_sub.clone(), openai.clone()], "openai-codex", "gpt-9-unknown", None, true, &none, &[], &[], 0.0, now), None);
        assert_eq!(choose(&[spent_sub, roomy, openai], "openai-codex", CODEX_MODEL, None, true, &none, &[], &[], 0.0, now), Some(1));
    }

    #[test]
    fn rewrite_provider_swaps_provider_and_keeps_model_id() {
        let body = json!({"modelId":"openai-codex/gpt-6-astra","options":{"model":{"provider":"openai-codex","id":"gpt-6-astra"},"sessionId":"s"},"context":{"messages":[]}});
        let upstream = for_gateway(body, "openai-codex", "gpt-6-astra");
        let rewritten: Value = serde_json::from_slice(&rewrite_provider(&upstream, "openai", "gpt-6-astra")).unwrap();
        assert_eq!(rewritten["modelId"], "openai/gpt-6-astra");
        assert_eq!(rewritten["options"]["model"]["provider"], "openai");
        assert_eq!(rewritten["options"]["model"]["id"], "gpt-6-astra");
        assert_eq!(rewritten["options"]["sessionId"], "s");
        assert_eq!(key_provider("openai|openai-apikey:abc"), "openai");
    }
    /// 여러 키 중 새 대화는 이번 달에 덜 쓴 키가 받는다(서비스 스케줄러와 같은 기준). 진행 중 대화는 고정 키를 유지한다.
    #[test]
    fn among_api_keys_new_conversations_go_to_the_least_used_key() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let heavy = Candidate { api_used: 120.0, ..api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH)) };
        let light = Candidate { api_used: 5.0, ..api_key_candidate("anthropic|apikey:bbbbbbbbbbbb", Some(FRESH)) };
        let pool = [spent("sub", now), heavy.clone(), light.clone()];
        assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(2));
        let swapped = [spent("sub", now), light, heavy];
        assert_eq!(choose(&swapped, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
        let mut stuck = HashMap::new();
        stuck.insert("s".to_owned(), Sticky { key: "anthropic|apikey:aaaaaaaaaaaa".into(), model: OPUS.into(), cwd: None, last_used: now, requests: 3 });
        assert_eq!(choose(&swapped, "anthropic", OPUS, Some("s"), true, &stuck, &[], &[], 0.0, now), Some(2));
    }

    fn balanced(candidate: Candidate) -> Candidate {
        Candidate { balanced: true, ..candidate }
    }
    fn proactive_key(key: &str, pace: f64, remaining_usd: f64) -> Candidate {
        pooled_key(key, "pool-a", pace, remaining_usd)
    }
    fn pooled_key(key: &str, pool: &str, pace: f64, remaining_usd: f64) -> Candidate {
        Candidate { proactive: Some(Proactive { pool: pool.into(), pace, remaining_usd }), ..balanced(api_key_candidate(key, Some(FRESH))) }
    }
    const KEY_A: &str = "anthropic|apikey:aaaaaaaaaaaa";
    const KEY_B: &str = "anthropic|apikey:bbbbbbbbbbbb";

    /// 소비 균형: 구독이 일정보다 많이 남아 있는 새 대화는 구독이, 구독이 일정보다 빨리 닳은 새 대화만 API 허용 기간이 받는다.
    /// 그 밖의 모드(`balanced:false`)나 선제 사용이 닫힌 키(`proactive:None`)는 구독 우선 규칙을 그대로 지킨다.
    #[test]
    fn expiry_balanced_gives_new_conversations_to_the_api_grant_only_when_it_is_ahead_of_every_subscription() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let slow = balanced(candidate("sub", vec![bucket("7d", None, 90.0, 6 * DAY, now)]));
        let busy = balanced(candidate("sub", vec![bucket("7d", None, 10.0, DAY, now)]));
        let api = proactive_key(KEY_A, 1.2, 100.0);
        // 구독이 일정보다 적게 남았고 API가 일정보다 덜 썼으면 API가 새 대화를 받는다.
        assert_eq!(choose(&[slow.clone(), api.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
        // 구독이 더 많이 남아 있으면(리셋이 임박한 90% 잔여) 구독이 먼저다.
        assert_eq!(choose(&[busy.clone(), api.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
        // 같은 입력이라도 소비 균형이 아니거나(모드), 키의 선제 사용이 닫혀 있으면(허용 기간 아님·미확인·월 상한 등) 구독만 쓴다.
        let off_mode = Candidate { balanced: false, ..slow.clone() };
        let api_off_mode = Candidate { balanced: false, ..api.clone() };
        assert_eq!(choose(&[off_mode, api_off_mode], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
        let closed = Candidate { proactive: None, ..api.clone() };
        assert_eq!(choose(&[slow.clone(), closed], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
        // API가 일정보다 느리게 쓰이는 경우(pace < 1)는 쓰지 않는다.
        let behind = proactive_key(KEY_A, 0.9, 100.0);
        assert_eq!(choose(&[slow.clone(), behind], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
        // 단가를 모르는 모델은 미확인 사용이 되므로 선제 사용을 하지 않는다.
        assert_eq!(choose(&[slow.clone(), api.clone()], "anthropic", "mystery-model-9", None, true, &none, &[], &[], 0.0, now), Some(0));
        // 구독 후보에 한도 관측이 없으면 비교할 수 없어 API로 넘기지 않는다.
        let unknown = balanced(candidate("sub", Vec::new()));
        assert_eq!(choose(&[unknown, api.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
    }

    /// OpenAI 풀의 키도 일정보다 덜 썼으면 새 Codex 대화를 구독보다 먼저 받는다. 선제 사용에서도 공급자는 섞이지 않는다.
    #[test]
    fn a_proactive_openai_pool_key_takes_new_codex_conversations_and_never_claude_ones() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let codex = balanced(candidate("openai-codex|sub", vec![bucket("7d", None, 90.0, 6 * DAY, now)]));
        let openai = pooled_key("openai|openai-apikey:aaaaaaaaaaaa", "pool-o", 1.2, 60.0);
        assert_eq!(choose(&[codex.clone(), openai.clone()], "openai-codex", CODEX_MODEL, None, true, &none, &[], &[], 0.0, now), Some(1));
        assert_eq!(choose(&[codex, proactive_key(KEY_A, 1.2, 100.0)], "openai-codex", CODEX_MODEL, None, true, &none, &[], &[], 0.0, now), Some(0));
        let claude = balanced(candidate("sub", vec![bucket("7d", None, 90.0, 6 * DAY, now)]));
        assert_eq!(choose(&[claude, openai], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
    }

    /// 선제 사용의 동시 입장은 남은 예산이 (진행 중인 API 대화 수 + 1) × 최소 예산 이상일 때만 새 대화를 받는다.
    /// 진행 중 대화와 공급자 수동 배정은 이 판정과 무관하게 먼저 지켜진다.
    #[test]
    fn expiry_balanced_admission_reserves_budget_and_keeps_sticky_conversations_and_pins() {
        let now = 1_000_000_000_000;
        let slow = balanced(candidate("sub", vec![bucket("7d", None, 90.0, 6 * DAY, now)]));
        let almost_out = proactive_key(KEY_A, 1.2, 4.0);
        let none = HashMap::new();
        assert_eq!(choose(&[slow.clone(), almost_out], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
        // 이미 API 대화 하나가 진행 중이면 남은 $9로는 새 대화를 열지 않는다(최소 $5 × 2).
        let api = proactive_key(KEY_A, 1.2, 9.0);
        let mut running = HashMap::new();
        running.insert("api-1".to_owned(), Sticky { key: KEY_A.into(), model: OPUS.into(), cwd: None, last_used: now, requests: 1 });
        assert_eq!(choose(&[slow.clone(), api.clone()], "anthropic", OPUS, Some("new"), true, &running, &[], &[], 0.0, now), Some(0));
        // 남은 $10이면 열린다.
        let enough = proactive_key(KEY_A, 1.2, 10.0);
        assert_eq!(choose(&[slow.clone(), enough.clone()], "anthropic", OPUS, Some("new"), true, &running, &[], &[], 0.0, now), Some(1));
        // 진행 중인 API 대화는 예산이 빠듯해도(선제 사용이 열려 있는 한) 같은 키를 유지한다.
        assert_eq!(choose(&[slow.clone(), api.clone()], "anthropic", OPUS, Some("api-1"), true, &running, &[], &[], 0.0, now), Some(1));
        // 선제 사용이 닫히면(만료·소진·미확인) 진행 중이던 대화도 구독으로 옮긴다.
        let closed = Candidate { proactive: None, ..api.clone() };
        assert_eq!(choose(&[slow.clone(), closed], "anthropic", OPUS, Some("api-1"), true, &running, &[], &[], 0.0, now), Some(0));
        // 진행 중인 구독 대화는 API가 더 앞서도 옮기지 않는다.
        let mut on_sub = HashMap::new();
        on_sub.insert("s".to_owned(), Sticky { key: "sub".into(), model: OPUS.into(), cwd: None, last_used: now, requests: 4 });
        assert_eq!(choose(&[slow.clone(), enough.clone()], "anthropic", OPUS, Some("s"), true, &on_sub, &[], &[], 0.0, now), Some(0));
        // 공급자 수동 배정 계정은 새 대화에서 API보다 먼저다.
        let pinned = Candidate { pinned: true, ..slow.clone() };
        assert_eq!(choose(&[pinned, enough.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
        // 구독이 한도를 다 쓴 뒤의 기존 fallback은 소비 균형 모드에서도 같은 후보 규칙(`paid_fallback`)으로 열린다.
        let spent_sub = balanced(spent("sub", now));
        assert_eq!(choose(&[spent_sub, api_key_candidate(KEY_B, Some(FRESH))], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
    }

    /// 풀이 여럿이면 만료 대비 가장 덜 쓴(pace가 큰) 풀의 키가 새 대화를 먼저 받고, 진행 중 대화 예약은 풀마다 따로 센다:
    /// 다른 풀의 진행 중 대화가 이 풀의 남은 예산을 깎지 않는다.
    #[test]
    fn expiry_balanced_prefers_the_most_behind_pool_and_reserves_budget_per_pool() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let slow = balanced(candidate("sub", vec![bucket("7d", None, 90.0, 6 * DAY, now)]));
        // 이번 달 사용액은 A가 더 적지만, B 풀이 만료 대비 더 많이 남았으므로(pace 3.0 > 1.5) B가 먼저다.
        let a = Candidate { api_used: 1.0, ..pooled_key(KEY_A, "pool-a", 1.5, 100.0) };
        let b = Candidate { api_used: 50.0, ..pooled_key(KEY_B, "pool-b", 3.0, 100.0) };
        assert_eq!(choose(&[slow.clone(), a.clone(), b.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(2));
        assert_eq!(choose(&[slow.clone(), b.clone(), a.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
        // A 풀에 진행 중 대화가 두 개 있어도 B 풀($9 남음)은 자기 풀의 진행 대화(0개)만 예약하므로 새 대화를 받는다.
        let tight_b = pooled_key(KEY_B, "pool-b", 3.0, 9.0);
        let mut running_a = HashMap::new();
        for id in ["a-1", "a-2"] {
            running_a.insert(id.to_owned(), Sticky { key: KEY_A.into(), model: OPUS.into(), cwd: None, last_used: now, requests: 1 });
        }
        assert_eq!(choose(&[slow.clone(), a.clone(), tight_b.clone()], "anthropic", OPUS, Some("new"), true, &running_a, &[], &[], 0.0, now), Some(2));
        // 같은 풀의 진행 중 대화는 예약에 들어간다: B 풀 대화 하나가 진행 중이면 $9로는 새 대화를 열지 않고 A로 간다.
        let mut running_b = HashMap::new();
        running_b.insert("b-1".to_owned(), Sticky { key: KEY_B.into(), model: OPUS.into(), cwd: None, last_used: now, requests: 1 });
        assert_eq!(choose(&[slow.clone(), a.clone(), tight_b], "anthropic", OPUS, Some("new"), true, &running_b, &[], &[], 0.0, now), Some(1));
    }

    #[test]
    fn claude_api_quota_evidence_is_model_scoped_and_never_uses_rate_or_unknown_state() {
        let now = 1_000_000_000_000;
        let model = "claude-sonnet-5-5";
        let api = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH));
        let sub = candidate("sub", vec![bucket("7d", None, 10.0, DAY, now)]);
        let pool = [sub.clone(), api.clone()];
        let limit = Block { key: "sub".into(), scope: Some("sonnet".into()), until: now + DAY, observed_at: now - 2 * FRESH, reason: "limit".into(), quota: true, estimate: false };
        let choose_for = |model: &str, blocks: &[Block]| choose(&pool, "anthropic", model, None, true, &HashMap::new(), blocks, &[], 0.0, now);
        assert_eq!(choose_for(model, &[limit.clone()]), Some(1));
        assert_eq!(choose_for(OPUS, &[limit.clone()]), Some(0));
        assert_eq!(choose_for(model, &[Block { quota: false, ..limit.clone() }]), None);
        assert_eq!(choose_for(model, &[Block { until: now, ..limit.clone() }]), Some(0));
        assert_eq!(choose_for(model, &[Block { observed_at: now + 60_000, ..limit.clone() }]), None);
        assert_eq!(choose(&[Candidate { healthy: false, ..sub }, api.clone()], "anthropic", model, None, true, &HashMap::new(), &[limit.clone()], &[], 0.0, now), None);
        assert_eq!(choose(&[Candidate { paid_fallback: None, ..api.clone() }], "anthropic", model, None, true, &HashMap::new(), &[], &[], 0.0, now), None);
        assert_eq!(choose(&[api], "anthropic", "unknown-model", None, true, &HashMap::new(), &[], &[], 0.0, now), None);
    }
    #[test]
    fn api_key_requires_confirmed_exhaustion_for_active_subscriptions() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let api = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH));
        let pool = [spent("a", now), spent("b", now), api.clone()];
        assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(2));
        // 이미 시도한 키는 다시 고르지 않는다.
        assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &[], &["anthropic|apikey:aaaaaaaaaaaa".into()], 0.0, now), None);
        // 정책이 꺼져 있거나(paid_fallback 없음) 상한에 닿았으면(`candidates`가 enabled=false로 내림) 키가 없는 것과 같다.
        let off = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", None);
        assert_eq!(choose(&[spent("a", now), off], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), None);
        let limited = Candidate { enabled: false, ..api.clone() };
        assert_eq!(choose(&[spent("a", now), limited], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), None);
        // 단가를 모르는 모델은 키로 보내지 않는다.
        assert_eq!(choose(&pool, "anthropic", "claude-future-9", None, true, &none, &[], &[], 0.0, now), None);
        // 관측이 낡았거나(소진 관측이 신선도 밖) 리셋이 지났으면 아니다.
        let mut old = bucket("7d", None, 100.0, DAY, now - 2 * FRESH);
        old.observed_at = now - 2 * FRESH;
        assert_eq!(choose(&[candidate("a", vec![old]), api.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), None);
        // 요청 모델 전용 소진도 독립된 API 키로 전환할 수 있다. 구독 extra usage의 기준과는 다르다.
        let model_only = candidate("a", vec![bucket("7d", None, 20.0, 5 * DAY, now), bucket("fable", Some("fable"), 100.0, DAY, now)]);
        assert_eq!(choose(&[model_only.clone(), api.clone()], "anthropic", "claude-fable-5-1", None, true, &none, &[], &[], 0.0, now), Some(1));
        // 같은 계정이어도 모델 전용 한도가 걸리지 않는 모델이면 구독이 받는다.
        assert_eq!(choose(&[model_only, api.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(0));
        // 일부만 소진: 남은 구독이 받는다.
        assert_eq!(choose(&[spent("a", now), candidate("b", vec![bucket("7d", None, 50.0, 3 * DAY, now)]), api.clone()], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
        // 소진됐지만 일시 차단된 구독이 섞인 경우 / gateway가 죽은 구독이 있는 경우는 키가 아니라 기다린다.
        let blocks = [Block { key: "b".into(), scope: None, until: now + 60_000, observed_at: now, reason: "test".into(), quota: false, estimate: false }];
        let waiting = [spent("a", now), candidate("b", vec![bucket("7d", None, 50.0, 3 * DAY, now)]), api.clone()];
        assert_eq!(choose(&waiting, "anthropic", OPUS, None, true, &none, &blocks, &[], 0.0, now), None);
        let blocked_spent = [spent("a", now), spent("b", now), api.clone()];
        // 소진된 구독에 429 차단이 걸려 있어도 신선한 소진 관측이 있으면 소진으로 본다(차단은 소진을 뒤집지 않는다).
        assert_eq!(choose(&blocked_spent, "anthropic", OPUS, None, true, &none, &blocks, &[], 0.0, now), Some(2));
        let down = [spent("a", now), Candidate { healthy: false, ..spent("b", now) }, api.clone()];
        assert_eq!(choose(&down, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), None);
        // 배정에서 뺀 구독은 소진 판정에 넣지 않는다. 활성 구독이 모두 소진이면 키로 넘어간다.
        let excluded = [Candidate { enabled: false, ..candidate("off", vec![bucket("7d", None, 10.0, DAY, now)]) }, spent("a", now), api.clone()];
        assert_eq!(choose(&excluded, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(2));
        // 모든 구독을 직접 끈 경우에도 별도 API 옵트인은 유지된다.
        let all_off = [Candidate { enabled: false, ..spent("off", now) }, api.clone()];
        assert_eq!(choose(&all_off, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
        // 키가 막혔거나 gateway가 죽었으면 쓰지 않는다.
        let key_blocks = [Block { key: api.key.clone(), scope: None, until: now + 60_000, observed_at: now, reason: "test".into(), quota: true, estimate: false }];
        assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &key_blocks, &[], 0.0, now), None);
        let key_down = [spent("a", now), Candidate { healthy: false, ..api.clone() }];
        assert_eq!(choose(&key_down, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), None);
    }

    #[test]
    fn extra_usage_and_credits_are_tried_before_the_api_key() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let api = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH));
        let extra = Candidate { paid_fallback: Some(FRESH), ..spent("extra", now) };
        assert_eq!(choose(&[api.clone(), extra, spent("b", now)], "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(1));
        // 추가 사용량 계정이 막혔거나 한 번 시도했다면 그다음에야 키다.
        let extra = Candidate { paid_fallback: Some(FRESH), ..spent("extra", now) };
        assert_eq!(choose(&[api, extra, spent("b", now)], "anthropic", OPUS, None, true, &none, &[], &["extra".into()], 0.0, now), Some(0));
    }

    #[test]
    fn session_stuck_to_the_api_key_returns_to_the_subscription_when_it_recovers() {
        let now = 1_000_000_000_000;
        let api = api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH));
        let mut stickies = HashMap::new();
        stickies.insert("s".to_owned(), Sticky { key: api.key.clone(), model: OPUS.into(), cwd: None, last_used: now, requests: 4 });
        // 구독이 전부 소진인 동안은 키에 고정을 유지한다.
        let exhausted_pool = [spent("a", now), api.clone()];
        assert_eq!(choose(&exhausted_pool, "anthropic", OPUS, Some("s"), true, &stickies, &[], &[], 0.0, now), Some(1));
        // 구독 한도가 회복(새 관측)되면 고정과 무관하게 구독이 이긴다.
        let recovered = [candidate("a", vec![bucket("7d", None, 20.0, 5 * DAY, now)]), api.clone()];
        assert_eq!(choose(&recovered, "anthropic", OPUS, Some("s"), true, &stickies, &[], &[], 0.0, now), Some(0));
        // 안전 여유량 안쪽으로만 회복돼도 키보다 구독이다.
        let in_reserve_pool = [candidate("a", vec![bucket("7d", None, 90.0, 5 * DAY, now)]), api];
        assert_eq!(choose(&in_reserve_pool, "anthropic", OPUS, Some("s"), true, &stickies, &[], &[], 20.0, now), Some(0));
    }

    #[test]
    fn several_api_keys_are_chosen_in_a_stable_order_and_skip_blocked_ones() {
        let now = 1_000_000_000_000;
        let none = HashMap::new();
        let pool = [
            spent("a", now),
            api_key_candidate("anthropic|apikey:bbbbbbbbbbbb", Some(FRESH)),
            api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH)),
        ];
        assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &[], &[], 0.0, now), Some(2));
        let blocks = [Block { key: "anthropic|apikey:aaaaaaaaaaaa".into(), scope: None, until: now + 60_000, observed_at: now, reason: "test".into(), quota: false, estimate: false }];
        assert_eq!(choose(&pool, "anthropic", OPUS, None, true, &none, &blocks, &[], 0.0, now), Some(1));
    }

    #[test]
    fn classify_all_ignores_api_keys_so_waiting_hints_stay_subscription_only() {
        let now = 1_000_000_000_000;
        let pool = [spent("a", now), api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", None)];
        let causes = classify_all(&pool, "anthropic", OPUS, &[], now);
        assert_eq!(causes.len(), 1);
        assert!(summarize(&causes).is_some());
    }

    fn api_account(id: &str, used: Option<f64>, now: i64) -> Account {
        Account {
            id: id.into(), tool: "api".into(), provider: "anthropic".into(), enabled: true, auth_status: "authenticated".into(),
            identity_key: Some("apikey:0123456789ab".into()), verification: "api-key".into(), can_launch: true,
            api_credit: used.map(|used| aam_protocol::ApiCreditState { period_start: aam_adapters::api_credit::period_start(now), used_usd: used, unmetered_requests: 0, updated_at: now }),
            ..Account::default()
        }
    }

    #[test]
    fn api_key_usable_requires_enabled_authenticated_and_room_under_its_own_monthly_cap() {
        let now = 1_793_361_600_000; // 2026-10-30T12:00:00Z
        let anthropic = aam_adapters::api_credit::ApiProvider::Anthropic;
        let key = api_account("k", None, now);
        assert!(api_key::usable(anthropic, &key, 0.0, 200.0));
        assert!(api_key::usable(anthropic, &key, 199.99, 200.0));
        assert!(!api_key::usable(anthropic, &key, 200.0, 200.0));
        assert!(!api_key::usable(anthropic, &key, 0.0, 0.0));
        // Claude 상한은 키마다 따로다: 각각 $150인 키 둘은 합계가 $300이어도 둘 다 쓸 수 있고, 한 키가 $200에 닿아도 다른 키는 열려 있다.
        let pair = [api_account("a", Some(150.0), now), api_account("b", Some(150.0), now)];
        assert!(pair.iter().all(|account| api_key::usable(anthropic, account, scheduler::api_credit_used(account, now), 200.0)));
        let capped = [api_account("a", Some(200.0), now), api_account("b", Some(150.0), now)];
        let open: Vec<bool> = capped.iter().map(|account| api_key::usable(anthropic, account, scheduler::api_credit_used(account, now), 200.0)).collect();
        assert_eq!(open, [false, true]);
        // 합계(표시·OpenAI용)는 구독 계정의 값을 넣지 않고, 지난달 누적은 0으로 본다.
        let total = |accounts: &[Account]| scheduler::api_total_used(accounts, anthropic, 0.0, now);
        let last_month = Account { api_credit: Some(aam_protocol::ApiCreditState { period_start: aam_adapters::api_credit::period_start(now) - 86_400_000, used_usd: 500.0, unmetered_requests: 3, updated_at: now }), ..api_account("old", None, now) };
        let mixed = [last_month, api_account("c", Some(10.0), now), Account { tool: "claude".into(), ..api_account("sub", Some(999.0), now) }];
        assert!((total(&mixed) - 10.0).abs() < 1e-9);
        assert!(!api_key::usable(anthropic, &Account { enabled: false, ..api_account("k", None, now) }, 0.0, 200.0));
        assert!(!api_key::usable(anthropic, &Account { auth_status: "auth-required".into(), ..api_account("k", None, now) }, 0.0, 200.0));
        assert!(!api_key::usable(anthropic, &Account { tool: "claude".into(), ..api_account("k", None, now) }, 0.0, 200.0));
        assert_eq!(api_key::next_period_start(now), 1_793_491_200_000);
    }

    /// `candidates()`: 같은 풀의 두 키가 각각 상한($200) 아래면 합계가 $300이어도 둘 다 후보이고, 한 키가 상한에 닿아도 다른 키는 열려 있다.
    /// 지운 키의 원장 사용액($500)은 다른 키를 막지 않는다. 선제 사용 사실(`proactive`)도 상한에 닿은 키에는 없고 다른 키에는 남는다.
    #[test]
    fn bridge_candidates_apply_the_monthly_cap_to_each_claude_key_independently() {
        let h = harness(Duration::from_secs(10));
        let now = now_ms();
        for id in ["key-a", "key-b"] {
            h.bridge.state().gateways.push(Gateway {
                provider: "anthropic".into(), identity: format!("apikey:{id}"), email: String::new(), org: String::new(),
                native_account: Some(id.into()), api_credit: true, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
            });
        }
        let policy = aam_protocol::Policy {
            use_api_credit_after_limit: true,
            api_credit_monthly_limit_usd: 200.0,
            allocation_mode: aam_protocol::AllocationMode::ExpiryBalanced,
            balance_api_credit: true,
            api_credit_grants: vec![aam_protocol::ApiCreditGrant {
                id: "pool".into(), account_ids: vec!["key-a".into(), "key-b".into()], budget_usd: 1000.0,
                starts_at: now - DAY, expires_at: now + 10 * DAY, confirmed_at: now - DAY, source: "manual".into(),
                expiry_source: aam_protocol::ExpirySource::Exact, billing_estimate: None,
            }],
            ..aam_protocol::Policy::default()
        };
        let paid = PaidPolicy::of(&policy, scheduler::ApiLedger { removed_usd: 500.0, ..Default::default() });
        let view = |accounts: &[Account]| -> Vec<(bool, bool)> {
            h.bridge.candidates("anthropic", "claude-opus-5-5", accounts, &BTreeMap::new(), &paid, now).into_iter().map(|(candidate, _)| (candidate.enabled, candidate.proactive.is_some())).collect()
        };
        let both_below = [api_account("key-a", Some(150.0), now), api_account("key-b", Some(150.0), now)];
        assert_eq!(view(&both_below), [(true, true), (true, true)]);
        let a_capped = [api_account("key-a", Some(200.0), now), api_account("key-b", Some(150.0), now)];
        assert_eq!(view(&a_capped), [(false, false), (true, true)]);
    }

    /// `candidates()`: 풀에 든 OpenAI 키는 OpenAI 옵트인과 진행 중인 풀이 있을 때만 후보·선제 사용 후보가 된다. Claude 옵트인만으로는 열리지 않는다.
    #[test]
    fn bridge_candidates_open_a_pooled_openai_key_only_with_the_openai_opt_in_and_an_active_pool() {
        let h = harness(Duration::from_secs(10));
        let now = now_ms();
        h.bridge.state().gateways.push(Gateway {
            provider: "openai".into(), identity: "openai-apikey:key-o".into(), email: String::new(), org: String::new(),
            native_account: Some("key-o".into()), api_credit: true, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        });
        let key = Account { provider: "openai".into(), ..api_account("key-o", Some(0.0), now) };
        let view = |openai: bool, expires_at: i64| -> Vec<(bool, bool)> {
            let policy = aam_protocol::Policy {
                use_api_credit_after_limit: true,
                use_openai_api_after_limit: openai,
                allocation_mode: aam_protocol::AllocationMode::ExpiryBalanced,
                balance_api_credit: true,
                api_credit_grants: vec![aam_protocol::ApiCreditGrant {
                    id: "pool-o".into(), account_ids: vec!["key-o".into()], budget_usd: 63.0,
                    starts_at: now - 2 * DAY, expires_at, confirmed_at: now - 2 * DAY, source: "manual".into(),
                    expiry_source: aam_protocol::ExpirySource::Exact, billing_estimate: None,
                }],
                ..aam_protocol::Policy::default()
            };
            let paid = PaidPolicy::of(&policy, scheduler::ApiLedger::default());
            h.bridge.candidates("openai-codex", "gpt-6-astra", std::slice::from_ref(&key), &BTreeMap::new(), &paid, now).into_iter().map(|(candidate, _)| (candidate.enabled, candidate.proactive.is_some())).collect()
        };
        assert_eq!(view(true, now + 4 * DAY), [(true, true)]);
        assert_eq!(view(false, now + 4 * DAY), [(false, false)]);
        assert_eq!(view(true, now - DAY), [(false, false)]);
    }

    /// 풀에 든 OpenAI 키는 확인한 잔액을 따른다: 이번 달 미계량·월 상한이 막지 않고, 풀 잔액(풀에서 생긴 미계량은 건당 예약)과 만료일만 막는다.
    /// 풀 밖 키는 예전처럼 월 상한과 미계량이 막는다.
    #[test]
    fn a_pooled_openai_key_follows_its_confirmed_balance_instead_of_the_monthly_rules() {
        use aam_adapters::api_credit::ApiProvider;
        let now = now_ms();
        let mut key = Account { provider: "openai".into(), ..api_account("key-o", Some(60.0), now) };
        key.api_credit.as_mut().unwrap().unmetered_requests = 1;
        let accounts = [key];
        let usable = |pooled: bool, used_usd: f64, unmetered: u64, expires_at: i64| {
            let grant = aam_protocol::ApiCreditGrant {
                id: "pool-o".into(), account_ids: vec!["key-o".into()], budget_usd: 164.21,
                starts_at: now - DAY, expires_at, confirmed_at: now - DAY, source: "manual".into(),
                expiry_source: aam_protocol::ExpirySource::Exact, billing_estimate: None,
            };
            let policy = aam_protocol::Policy {
                use_openai_api_after_limit: true, openai_api_monthly_limit_usd: 50.0,
                api_credit_grants: if pooled { vec![grant] } else { vec![] },
                ..aam_protocol::Policy::default()
            };
            let ledger = scheduler::ApiLedger { grants: [("pool-o".to_owned(), scheduler::GrantUsage { used_usd, unmetered })].into(), ..Default::default() };
            let total = scheduler::api_total_used(&accounts, ApiProvider::OpenAi, 0.0, now);
            let month = scheduler::api_unmetered(&accounts, ApiProvider::OpenAi, 0, now);
            assert!(month && total > 50.0);
            api_gate(&PaidPolicy::of(&policy, ledger), &accounts, Some("key-o"), ApiProvider::OpenAi, false, total, month, now).usable
        };
        let later = now + 20 * DAY;
        assert!(usable(true, 0.0, 0, later));
        assert!(usable(true, 150.0, 0, later), "월 상한을 넘겨도 잔액이 남으면 쓴다");
        assert!(usable(true, 100.0, 3, later), "풀에서 미계량이 생겨도 예약한 만큼 뺀 잔액이 남으면 쓴다");
        assert!(!usable(true, 150.0, 3, later), "예약하면 남는 잔액이 없다");
        assert!(!usable(true, 164.21, 0, later), "잔액 소진");
        assert!(!usable(true, 0.0, 0, now - 1), "만료");
        assert!(!usable(false, 0.0, 0, later), "풀 밖 키는 월 규칙 그대로");
    }

    /// 같은 공급자라도 플랜마다 내주는 모델이 다르다. gateway 목록에 없는 모델은 그 계정에 배정하지 않고, 목록을 아직 모르면 거르지 않는다.
    #[test]
    fn bridge_candidates_skip_accounts_whose_plan_does_not_serve_the_model() {
        let h = harness(Duration::from_secs(10));
        let now = now_ms();
        let free = gateway_models(&json!({"data": [{"id": "openai-codex/gpt-6-luna"}, {"id": "openai/gpt-4o"}]}), "openai-codex");
        assert_eq!(free, BTreeSet::from(["gpt-6-luna".to_owned()]));
        for (identity, models) in [("email:pro@example.test|org:p", None), ("email:free@example.test|org:f", Some(free))] {
            h.bridge.state().gateways.push(Gateway {
                provider: "openai-codex".into(), identity: identity.into(), email: String::new(), org: String::new(),
                native_account: None, api_credit: false, native_port: 0, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models,
            });
        }
        let enabled = |model: &str| -> Vec<bool> {
            h.bridge.candidates("openai-codex", model, &[], &BTreeMap::new(), &PaidPolicy::default(), now).into_iter().map(|(candidate, _)| candidate.enabled).collect()
        };
        assert_eq!(enabled("gpt-6.2-astra"), [true, false]);
        assert_eq!(enabled("gpt-6-luna"), [true, true]);
    }

    /// 잔액 소진 차단은 다음 달까지 걸리지만, 사용자가 그 키의 크레딧 금액·기간을 새로 확인해 저장하면 풀린다.
    /// 같은 키의 다른 차단(속도 제한)과 다른 키의 잔액 소진 차단은 그대로다. 크레딧과 무관한 정책 변경은 아무것도 풀지 않는다.
    #[test]
    fn a_newly_confirmed_credit_period_lifts_only_that_keys_credit_exhausted_block() {
        let h = harness(Duration::from_secs(10));
        let now = now_ms();
        let _ = h.bridge.service.bridge.set(Arc::clone(&h.bridge));
        for id in ["key-o", "key-p"] {
            let account = Account { provider: "openai".into(), identity_key: Some(format!("openai-apikey:{id}")), ..api_account(id, Some(0.0), now) };
            crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &account).unwrap();
            h.bridge.state().gateways.push(Gateway {
                provider: "openai".into(), identity: format!("openai-apikey:{id}"), email: String::new(), org: String::new(),
                native_account: Some(id.into()), api_credit: true, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
            });
        }
        let until = api_key::next_period_start(now);
        let spent = |key: &str| Block { key: key.into(), scope: None, until, observed_at: now, reason: CREDIT_EXHAUSTED_REASON.into(), quota: true, estimate: false };
        let (key_o, key_p) = ("openai|openai-apikey:key-o", "openai|openai-apikey:key-p");
        h.bridge.state().blocks.extend([spent(key_o), spent(key_p), block(key_o, None, now + 60_000, false, true)]);
        let update = |patch: Value| {
            let mut patch = patch;
            patch["expectedRevision"] = json!(policy(&h.bridge.service.lock().unwrap().connection).unwrap().revision);
            h.bridge.service.dispatch("policy.update", patch).unwrap();
        };
        let left = || -> Vec<(String, bool)> { h.bridge.state().blocks.iter().map(|block| (block.key.clone(), block.quota)).collect() };
        update(json!({"useOpenaiApiAfterLimit": true}));
        assert_eq!(left().len(), 3);
        update(json!({"apiCreditGrant": {"accountIds": ["key-o"], "budgetUsd": 200.0, "startsAt": now, "expiresAt": now + 30 * DAY, "confirmed": true}}));
        assert_eq!(left(), [(key_p.to_owned(), true), (key_o.to_owned(), false)]);
        assert!(!blocked(&h.bridge.state().blocks, key_o, None, "", now + 120_000) && blocked(&h.bridge.state().blocks, key_p, None, "", now + 120_000));
    }

    #[test]
    fn api_key_response_classification() {
        let credit = br#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#;
        assert!(api_key::credit_exhausted(aam_adapters::api_credit::ApiProvider::Anthropic, b"HTTP/1.1 400 Bad Request\r\n\r\n", credit));
        assert!(!api_key::rejected(aam_adapters::api_credit::ApiProvider::Anthropic, b"HTTP/1.1 400 Bad Request\r\n\r\n", credit));
        let denied = br#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#;
        assert!(api_key::rejected(aam_adapters::api_credit::ApiProvider::Anthropic, b"HTTP/1.1 401 Unauthorized\r\n\r\n", denied));
        // 정상 스트림 본문에 같은 단어가 있어도 오류 응답이 아니면 해당하지 않는다.
        assert!(!api_key::credit_exhausted(aam_adapters::api_credit::ApiProvider::Anthropic, b"HTTP/1.1 200 OK\r\n\r\n", b"data: {\"type\":\"text_delta\",\"text\":\"credit balance\"}\n\n"));
        assert!(!api_key::rejected(aam_adapters::api_credit::ApiProvider::Anthropic, b"HTTP/1.1 200 OK\r\n\r\n", b"data: {\"type\":\"text_delta\",\"text\":\"authentication_error\"}\n\n"));
        assert!(api_key::succeeded(b"HTTP/1.1 200 OK\r\n\r\n") && !api_key::succeeded(b"HTTP/1.1 429 Too Many Requests\r\n\r\n"));
    }

    fn sse_stream() -> Vec<u8> {
        // omp는 `type`을 맨 앞에 둔 JSON을 낸다(JS 객체 삽입 순서). 본문 문자열 안의 `"usage":{`는 따옴표가 이스케이프돼 있다.
        let done = r#"{"type":"done","reason":"stop","message":{"role":"assistant","content":[{"type":"text","text":"he said \"usage\":{\"input\":1} \\ ok"}],"api":"anthropic-messages","provider":"anthropic","model":"claude-opus-5-5","usage":{"input":1200,"output":340,"cacheRead":5000,"cacheWrite":700,"totalTokens":7240,"cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},"stopReason":"stop","timestamp":1}}"#;
        let early = r#"{"type":"text_delta","partial":{"usage":{"input":9,"output":9,"cacheRead":9,"cacheWrite":9}}}"#;
        format!("data: {{\"type\":\"start\"}}\n\ndata: {early}\n\ndata: {done}\n\ndata: [DONE]\n\n").into_bytes()
    }
    fn expected_usage() -> aam_adapters::api_credit::Usage {
        aam_adapters::api_credit::Usage { input: 1200, output: 340, cache_read: 5000, cache_write: 700 }
    }
    fn chunked(body: &[u8], size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for part in body.chunks(size) {
            out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            out.extend_from_slice(part);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    }

    #[test]
    fn usage_scanner_reads_done_usage_across_arbitrary_read_boundaries() {
        let body = sse_stream();
        for chunk in [1usize, 2, 3, 7, 13, 64, 4096] {
            // 평문 본문: 읽기 경계가 어디든 같은 값을 읽는다.
            let mut plain = api_key::UsageScanner::new(false);
            for part in body.chunks(chunk) { plain.feed(part); }
            assert_eq!(plain.finish(), Some(expected_usage()), "plain read={chunk}");
            // HTTP chunked 틀: 청크 크기와 읽기 경계가 서로 어긋나도 같다.
            let framed = chunked(&body, 11);
            let mut scanner = api_key::UsageScanner::new(true);
            for part in framed.chunks(chunk) { scanner.feed(part); }
            assert_eq!(scanner.finish(), Some(expected_usage()), "chunked read={chunk}");
        }
        assert!(api_key::UsageScanner::is_chunked(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"));
        assert!(!api_key::UsageScanner::is_chunked(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n"));
    }

    #[test]
    fn usage_scanner_ignores_non_terminal_events_and_reads_error_usage() {
        // 종료 이벤트가 없으면(끊긴 스트림) 중간 이벤트의 usage는 쓰지 않는다.
        let mut scanner = api_key::UsageScanner::new(false);
        scanner.feed(b"data: {\"type\":\"start\"}\n\ndata: {\"type\":\"text_delta\",\"usage\":{\"input\":9,\"output\":9}}\n\n");
        assert_eq!(scanner.finish(), None);
        // error 이벤트의 usage도 읽는다. cache 필드가 없으면 0이다.
        let mut scanner = api_key::UsageScanner::new(false);
        scanner.feed(br#"data: {"type":"error","reason":"error","error":{"stopReason":"error","usage":{"input":10,"output":2},"errorMessage":"x"}}"#);
        assert_eq!(scanner.finish(), Some(aam_adapters::api_credit::Usage { input: 10, output: 2, cache_read: 0, cache_write: 0 }));
        // 종료 이벤트 줄이 매우 길어도 뒤쪽 usage를 읽고 메모리는 상한을 넘기지 않는다.
        let filler = "x".repeat(2_000_000);
        let line = format!("data: {{\"type\":\"done\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{filler}\"}}],\"usage\":{{\"input\":3,\"output\":4,\"cacheRead\":5,\"cacheWrite\":6}}}}}}\n\n");
        let mut scanner = api_key::UsageScanner::new(false);
        for part in line.as_bytes().chunks(8192) { scanner.feed(part); }
        assert_eq!(scanner.finish(), Some(aam_adapters::api_credit::Usage { input: 3, output: 4, cache_read: 5, cache_write: 6 }));
        // 깨진 usage는 읽지 않는다(미확인 요청으로 센다).
        let mut scanner = api_key::UsageScanner::new(false);
        scanner.feed(b"data: {\"type\":\"done\",\"message\":{\"usage\":{\"input\":\"many\"}}}\n\n");
        assert_eq!(scanner.finish(), None);
    }

    #[test]
    fn usage_line_marks_api_credit_requests_and_still_parses() {
        let key = account_key("apikey:0123456789ab");
        let line = format_usage_line(1_700_000_000_000, "anthropic", OPUS, "abcd1234", true, 3, &key, false, true);
        assert!(line.ends_with(&format!("-> {key} api-credit")), "{line}");
        let (_, _, _, account, _, turn) = parse_usage_line(&line).unwrap();
        assert_eq!(account, key.as_str());
        assert!(turn);
        let both = format_usage_line(1, "anthropic", OPUS, "-", true, 0, &key, true, true);
        assert!(both.ends_with(" reserve-fallback api-credit"));
        assert!(parse_usage_line(&both).is_some());
        assert!(!format_usage_line(1, "anthropic", OPUS, "-", true, 0, &key, false, false).contains("api-credit"));
    }

    fn register_api(harness: &Harness, id: &str, key: &str) {
        let mut account = api_account(id, None, now_ms());
        account.identity_key = Some(aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, key));
        {
            let store = harness.bridge.service.lock().unwrap();
            crate::store::save_account(&store.connection, &account).unwrap();
        }
        let source = api_key::ApiKeySource::new(id.into(), aam_adapters::api_credit::ApiProvider::Anthropic, account.identity_key.clone().unwrap(), Arc::downgrade(&harness.bridge.service)).with_key(key);
        harness.bridge.api_sources.lock().unwrap().insert(id.into(), Arc::new(source));
    }

    /// 프로세스 환경을 바꾸는 테스트와 그 환경을 읽는 API 키 테스트가 동시에 돌면 서로의 결과를 바꾼다.
    /// 기본 `cargo test`(병렬)에서도 안전하도록 둘 다 이 잠금을 잡는다.
    static AUTH_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 서비스 환경에 인증·엔드포인트 재정의가 있으면 키를 내주지 않고, API 키 gateway도 띄우지 않는다.
    #[test]
    fn api_key_path_refuses_auth_override_env_without_serving_or_spawning() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(5));
        let key = format!("sk-ant-api03-{}", "c".repeat(40));
        register_api(&h, "api-c", &key);
        for (name, value) in [("ANTHROPIC_BASE_URL", "http://127.0.0.1:9/steal"), ("CLAUDE_CODE_USE_BEDROCK", "enabled-marker"), ("ANTHROPIC_AUTH_TOKEN", "other-token")] {
            std::env::set_var(name, value);
            let response = get(h.native, "/native/api-c/v1/snapshot", Some(&h.native_token));
            let refresh = post(h.native, "/native/api-c/v1/credential/1/refresh", &h.native_token, "");
            let gateway = Gateway {
                provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key), email: String::new(), org: String::new(),
                native_account: Some("api-c".into()), api_credit: true, native_port: 1, hub: None, port: 4998, child: None, spawned_at: 0, unhealthy_until: 0, models: None,
            };
            let spawned = spawn_gateway(&h.bridge.paths, &gateway, &BTreeSet::new());
            std::env::remove_var(name);
            assert!(response.starts_with("HTTP/1.1 409 "), "{name}: {response}");
            assert!(response.contains("AUTH_OVERRIDE_CONFLICT"), "{name}: {response}");
            assert!(refresh.starts_with("HTTP/1.1 409 "), "{name}: {refresh}");
            for body in [&response, &refresh] {
                assert!(!body.contains(&key) && !body.contains("api_key") && !body.contains(value), "{name} leaked");
            }
            let error = spawned.err().expect("API key gateway must not spawn with an auth override");
            assert!(error.starts_with("AUTH_OVERRIDE_CONFLICT") && error.contains(name) && !error.contains(value), "{error}");
        }
        // 재정의를 지우면 같은 소스가 다시 키를 내준다(상태를 고치거나 지우지 않았다).
        assert!(get(h.native, "/native/api-c/v1/snapshot", Some(&h.native_token)).starts_with("HTTP/1.1 200 "));
        assert_eq!(crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-c").unwrap().auth_status, "authenticated");
        wait_idle(&h.bridge);
    }

    #[test]
    fn api_key_source_serves_an_api_key_snapshot_and_marks_rejected_keys() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(5));
        let key = format!("sk-ant-api03-{}", "t".repeat(40));
        register_api(&h, "api-1", &key);
        // 공개 listener에는 노출되지 않고, 공개 토큰은 내부 listener에서 거부된다.
        assert!(get(h.public, "/native/api-1/v1/snapshot", Some(&h.native_token)).starts_with("HTTP/1.1 404 "));
        assert!(get(h.native, "/native/api-1/v1/snapshot", Some(&h.public_token)).starts_with("HTTP/1.1 401 "));
        let response = get(h.native, "/native/api-1/v1/snapshot", Some(&h.native_token));
        assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
        let body: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["generation"], 1);
        assert_eq!(body["refresher"]["enabled"], false);
        let rows = body["credentials"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], 1);
        assert_eq!(rows[0]["provider"], "anthropic");
        assert!(rows[0]["identityKey"].is_null());
        assert_eq!(rows[0]["credential"], json!({"type":"api_key","key":key}));
        assert!(rows[0]["rotatesInMs"].is_null());
        assert_eq!(rows[0]["blocks"], json!([]));
        // 같은 세대로 되물으면(long-poll 아님) 즉시 같은 세대를 돌려준다.
        let again = get(h.native, "/native/api-1/v1/snapshot", Some(&h.native_token));
        assert!(again.contains("\"generation\":1"));
        // 제어 요청은 no-op 200이다.
        for (route, method) in [("/native/api-1/v1/credential/1/block", "POST"), ("/native/api-1/v1/credential/1/block", "DELETE"), ("/native/api-1/v1/credential/1/blocks", "DELETE")] {
            let request = format!("{method} {route} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}", h.native_token);
            assert!(exchange(h.native, &request).starts_with("HTTP/1.1 200 "), "{method} {route}");
        }
        let refreshed = post(h.native, "/native/api-1/v1/credential/1/refresh", &h.native_token, "");
        assert!(refreshed.starts_with("HTTP/1.1 200 ") && refreshed.contains("\"type\":\"api_key\""));
        // 키 거절이 아닌 disable 사유는 계정을 건드리지 않는다.
        assert!(post(h.native, "/native/api-1/v1/credential/1/disable", &h.native_token, "{\"cause\":\"replaced by newer credential\"}").starts_with("HTTP/1.1 200 "));
        assert_eq!(crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-1").unwrap().auth_status, "authenticated");
        // 401(키 거절) 사유면 계정을 auth-required로 표시하고 이후 키를 내주지 않는다.
        assert!(post(h.native, "/native/api-1/v1/credential/1/disable", &h.native_token, "{\"cause\":\"authentication_error: invalid x-api-key\"}").starts_with("HTTP/1.1 200 "));
        assert_eq!(crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-1").unwrap().auth_status, "auth-required");
        let denied = get(h.native, "/native/api-1/v1/snapshot", Some(&h.native_token));
        assert!(denied.starts_with("HTTP/1.1 401 "), "{denied}");
        assert!(!denied.contains(&key));
        wait_idle(&h.bridge);
    }

    #[test]
    fn api_usage_is_recorded_against_the_key_account_without_a_key_in_the_log() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(5));
        let key = format!("sk-ant-api03-{}", "u".repeat(40));
        register_api(&h, "api-2", &key);
        let identity = aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key);
        h.bridge.state().gateways.push(Gateway {
            provider: "anthropic".into(), identity: identity.clone(), email: String::new(), org: String::new(),
            native_account: Some("api-2".into()), api_credit: true, native_port: 1, hub: None, port: 4999, child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        });
        let gateway_key = format!("anthropic|{identity}");
        assert_eq!(h.bridge.api_account_id(&gateway_key).as_deref(), Some("api-2"));
        h.bridge.record_api_usage(&gateway_key, None, OPUS, Some(aam_adapters::api_credit::Usage { input: 1_000_000, output: 0, cache_read: 0, cache_write: 0 }));
        h.bridge.record_api_usage(&gateway_key, None, "claude-future-9", Some(aam_adapters::api_credit::Usage { input: 1, output: 1, cache_read: 0, cache_write: 0 }));
        h.bridge.record_api_usage(&gateway_key, None, OPUS, None);
        let state = crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-2").unwrap().api_credit.unwrap();
        assert!((state.used_usd - 4.0).abs() < 1e-9, "{}", state.used_usd);
        assert_eq!(state.unmetered_requests, 2);
        h.bridge.state().gateways.clear();
    }

    // ───────────── 허브 API 키 중계(0.37.0) ─────────────

    fn set_policy(h: &Harness, change: impl FnOnce(&mut aam_protocol::Policy)) {
        let store = h.bridge.service.lock().unwrap();
        let mut policy = crate::store::policy(&store.connection).unwrap();
        change(&mut policy);
        crate::store::set_metadata(&store.connection, "policy", &policy).unwrap();
    }

    const API_DONE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"start\"}\n\ndata: {\"type\":\"done\",\"reason\":\"stop\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}],\"api\":\"anthropic-messages\",\"provider\":\"anthropic\",\"model\":\"claude-opus-5-5\",\"usage\":{\"input\":1000000,\"output\":100000,\"cacheRead\":2000000,\"cacheWrite\":0,\"totalTokens\":3100000,\"cost\":{\"input\":0.0,\"output\":0.0,\"cacheRead\":0.0,\"cacheWrite\":0.0,\"total\":0.0}},\"stopReason\":\"stop\",\"timestamp\":1}}\n\ndata: [DONE]\n\n";

    /// 허브 쪽: 키 계정 하나와 그 키의 gateway(응답 하나를 내는 가짜)를 둔다. 키 값은 `key`다.
    fn hub_api_gateway(h: &Harness, id: &str, key: &str, response: &'static [u8]) -> Arc<std::sync::atomic::AtomicUsize> {
        register_api(h, id, key);
        scripted_gateway(h, Gateway {
            provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, key), email: String::new(), org: String::new(),
            native_account: Some(id.into()), api_credit: true, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, response)
    }

    fn relay_body() -> String {
        json!({"modelId": format!("anthropic/{OPUS}"), "options": {"model": {"id": OPUS, "provider": "anthropic"}, "sessionId": "dev-session"}}).to_string()
    }

    /// 허브 서비스 `hub.accounts`: API 계정은 새 배열 `apiAccounts`에만 있고(예전 기기가 구독 계정으로 읽지 않는다), 정책이 꺼졌거나·상한을 넘었거나·gateway가 없으면 빠진다.
    /// 켜져 있어도 키·지문·이메일은 없다.
    #[test]
    fn hub_accounts_list_api_keys_only_while_policy_cap_and_gateway_allow_and_never_carry_key_material() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(5));
        let key = format!("sk-ant-api03-{}", "r".repeat(40));
        let api_ids = |h: &Harness| -> Vec<String> {
            hub_accounts_or_empty(Some(&h.bridge))["apiAccounts"].as_array().unwrap().iter().map(|row| row["id"].as_str().unwrap().to_owned()).collect()
        };
        // gateway가 없으면 없다. 정책이 켜져 있어도 마찬가지다.
        register_api(&h, "api-r", &key);
        set_policy(&h, |policy| policy.use_api_credit_after_limit = true);
        assert!(api_ids(&h).is_empty());
        hub_api_gateway_only(&h, "api-r", &key);
        // 정책이 꺼져 있으면 없다.
        set_policy(&h, |policy| policy.use_api_credit_after_limit = false);
        assert!(api_ids(&h).is_empty());
        // 켜면 들어간다. 행에는 ID·공급자·비식별 별칭뿐이다.
        set_policy(&h, |policy| policy.use_api_credit_after_limit = true);
        let listing = hub_accounts_or_empty(Some(&h.bridge));
        let identity = aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key);
        assert_eq!(listing["apiAccounts"], json!([{"id": "api-r", "provider": "anthropic", "accountKey": account_key(&identity)}]));
        let text = listing.to_string();
        assert!(!text.contains(&key) && !text.contains(&identity) && !text.contains("identityKey") && !text.contains("email") && !text.contains("sk-ant"), "{text}");
        // 구독 계정 배열에는 API 계정이 없다.
        assert_eq!(listing["accounts"], json!([]));
        // 월 상한을 넘으면 빠진다.
        {
            let mut store = h.bridge.service.lock().unwrap();
            crate::store::record_api_credit(&mut store.connection, "api-r", None, Some(250.0), now_ms()).unwrap();
        }
        assert!(api_ids(&h).is_empty(), "월 상한을 넘은 키는 내주지 않아요");
        // 허브 연결이 꺼지면(내부 listener 없음) 빈 목록이다.
        h.bridge.enabled.store(false, Ordering::SeqCst);
        assert_eq!(hub_accounts_or_empty(Some(&h.bridge)), json!({"nativePort": 0, "accounts": [], "apiAccounts": []}));
        h.bridge.state().gateways.clear();
    }

    /// `scripted_gateway`는 응답을 바로 정하므로, 목록 시험에서 늦게 gateway만 붙이는 용도(응답은 쓰이지 않는다).
    fn hub_api_gateway_only(h: &Harness, id: &str, key: &str) {
        let _ = hub_api_gateway_with(h, id, key, API_DONE);
    }
    fn hub_api_gateway_with(h: &Harness, id: &str, key: &str, response: &'static [u8]) -> Arc<std::sync::atomic::AtomicUsize> {
        scripted_gateway(h, Gateway {
            provider: "anthropic".into(), identity: aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, key), email: String::new(), org: String::new(),
            native_account: Some(id.into()), api_credit: true, native_port: 1, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, response)
    }

    /// `/relay`: 내부 토큰이 없으면 401, 목록 밖(정책 꺼짐·모르는 ID)은 gateway에 닿기 전에 409(`HUB_API_UNAVAILABLE`, `submitted:false`),
    /// 성공하면 응답을 그대로 흘리고 사용액을 허브의 계정에 기록하며 로그에 키가 없다.
    #[test]
    fn relay_route_needs_the_internal_token_refuses_unlisted_keys_and_records_usage_on_success() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let key = format!("sk-ant-api03-{}", "s".repeat(40));
        let served = hub_api_gateway(&h, "api-r", &key, API_DONE);
        let body = relay_body();
        // 토큰 없음·공개 토큰·공개 listener는 모두 거절. gateway에 닿지 않는다.
        assert!(exchange(h.native, &format!("POST /relay/api-r/v1/pi/stream HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())).starts_with("HTTP/1.1 401 "));
        assert!(post(h.native, "/relay/api-r/v1/pi/stream", &h.public_token, &body).starts_with("HTTP/1.1 401 "));
        assert!(post(h.public, "/relay/api-r/v1/pi/stream", &h.native_token, &body).starts_with("HTTP/1.1 404 ") || post(h.public, "/relay/api-r/v1/pi/stream", &h.native_token, &body).starts_with("HTTP/1.1 401 "));
        // 정책이 꺼져 있으면 목록 밖이다.
        let refused = post(h.native, "/relay/api-r/v1/pi/stream", &h.native_token, &body);
        assert!(refused.starts_with("HTTP/1.1 409 ") && refused.contains("HUB_API_UNAVAILABLE") && refused.contains("\"submitted\":false"), "{refused}");
        assert!(!refused.contains(&key));
        set_policy(&h, |policy| policy.use_api_credit_after_limit = true);
        // 목록에 없는 ID(구독 계정 ID처럼 보이는 것 포함)도 409.
        for id in ["api-none", "n1"] {
            let other = post(h.native, &format!("/relay/{id}/v1/pi/stream"), &h.native_token, &body);
            assert!(other.starts_with("HTTP/1.1 409 ") && other.contains("\"submitted\":false"), "{id}: {other}");
        }
        assert_eq!(served.load(Ordering::SeqCst), 0, "거절한 요청이 gateway에 닿았어요");
        // 성공: 응답을 그대로 흘린다.
        let ok = post(h.native, "/relay/api-r/v1/pi/stream", &h.native_token, &body);
        assert!(ok.starts_with("HTTP/1.1 200 ") && ok.contains("\"type\":\"done\"") && !ok.contains(&key), "{ok}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
        wait_idle(&h.bridge);
        // Opus 5.5: 1M input × $4 + 0.1M output × $20 + 2M cache read × $0.20 = $6.40
        let state = crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-r").unwrap().api_credit.unwrap();
        assert!((state.used_usd - 6.40).abs() < 1e-9, "{}", state.used_usd);
        assert_eq!(state.unmetered_requests, 0);
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        let line = log.lines().find(|line| line.contains("session=-")).unwrap_or_else(|| panic!("{log}"));
        assert!(line.ends_with(" api-credit") && parse_usage_line(line).is_some(), "{line}");
        assert!(!log.contains(&key) && !log.contains("sk-ant"));
        // 그 키에 차단이 걸려 있으면 다시 409.
        let identity = aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, &key);
        h.bridge.state().blocks.push(block(&format!("anthropic|{identity}"), None, now_ms() + 60_000, false, false));
        let blocked = post(h.native, "/relay/api-r/v1/pi/stream", &h.native_token, &body);
        assert!(blocked.starts_with("HTTP/1.1 409 ") && blocked.contains("\"submitted\":false"), "{blocked}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
        wait_idle(&h.bridge);
    }

    /// 허브는 기기를 믿지 않는다: 모델이 없거나 요금표에 없는 모델은 gateway에 한 번도 보내지 않고 `submitted:false`로 거절한다.
    #[test]
    fn relay_route_refuses_unpriced_or_missing_models_before_the_gateway() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let key = format!("sk-ant-api03-{}", "u".repeat(40));
        let served = hub_api_gateway(&h, "api-u", &key, API_DONE);
        set_policy(&h, |policy| policy.use_api_credit_after_limit = true);
        let unknown = json!({"modelId": "anthropic/claude-unreleased-9", "options": {"model": {"id": "claude-unreleased-9", "provider": "anthropic"}}}).to_string();
        // gateway는 `modelId`를 실행한다. 등록 모델을 `options`에만 적어 검사를 통과시키려는 요청, 다른 공급자의 모델도 보내지 않는다.
        let disguised = json!({"modelId": "anthropic/claude-unreleased-9", "options": {"model": {"id": OPUS, "provider": "anthropic"}}}).to_string();
        let mismatched = json!({"modelId": format!("anthropic/{OPUS}"), "options": {"model": {"id": "claude-haiku-5-5", "provider": "anthropic"}}}).to_string();
        let foreign = json!({"modelId": format!("openai/{OPUS}")}).to_string();
        for body in [unknown, disguised, mismatched, foreign, json!({"options": {}}).to_string(), "not json".to_owned()] {
            let refused = post(h.native, "/relay/api-u/v1/pi/stream", &h.native_token, &body);
            assert!(refused.starts_with("HTTP/1.1 409 ") && refused.contains("HUB_API_UNPRICED") && refused.contains("\"submitted\":false"), "{refused}");
        }
        assert_eq!(served.load(Ordering::SeqCst), 0, "요금을 모르는 모델이 gateway에 닿았어요");
        wait_idle(&h.bridge);
    }

    /// 허브의 키가 거절되면(401) 허브 서비스가 그 키에 차단을 걸고 응답을 그대로 돌려준다. 이후 같은 키는 목록에서 빠지지 않아도 `/relay`가 409로 막는다.
    #[test]
    fn relay_route_blocks_a_rejected_key_and_passes_the_rejection_through() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let key = format!("sk-ant-api03-{}", "x".repeat(40));
        const DENIED: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 77\r\n\r\n{\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"invalid x-api-key\"}}";
        let served = hub_api_gateway(&h, "api-x", &key, DENIED);
        set_policy(&h, |policy| policy.use_api_credit_after_limit = true);
        let body = relay_body();
        let denied = post(h.native, "/relay/api-x/v1/pi/stream", &h.native_token, &body);
        assert!(denied.starts_with("HTTP/1.1 401 ") && denied.contains("invalid x-api-key"), "{denied}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
        // 계정이 auth-required가 됐고 짧은 차단이 걸렸다. 같은 키로 다시 보내지 않는다.
        assert_eq!(crate::store::account(&h.bridge.service.lock().unwrap().connection, "api-x").unwrap().auth_status, "auth-required");
        let again = post(h.native, "/relay/api-x/v1/pi/stream", &h.native_token, &body);
        assert!(again.starts_with("HTTP/1.1 409 ") && again.contains("\"submitted\":false"), "{again}");
        assert_eq!(served.load(Ordering::SeqCst), 1);
        wait_idle(&h.bridge);
    }

    // ───────────── 기기 쪽 ─────────────

    fn hub_api_row(id: &str, provider: &str, account_key: &str) -> HubApiAccount {
        HubApiAccount { id: id.into(), provider: provider.into(), account_key: account_key.into() }
    }

    /// 허브 응답의 `apiAccounts`: 없거나(예전 허브) 깨지면 빈 목록이고 구독 목록 해석에는 영향이 없다. 목록은 `sync_hub`가 두고, 허브가 기기를 거절하면 비운다.
    #[test]
    fn device_reads_api_accounts_from_the_hub_without_touching_the_subscription_list() {
        let h = harness(Duration::from_secs(5));
        let with_api = format!(r#"{{"accounts":[{HUB_ACCOUNT}],"apiAccounts":[{{"id":"api-1","provider":"anthropic","accountKey":"0123456789ab"}},{{"id":"api-2","provider":"openai","accountKey":"abcdefabcdef"}}]}}"#);
        let old_hub = format!(r#"{{"accounts":[{HUB_ACCOUNT}]}}"#);
        let broken = format!(r#"{{"accounts":[{HUB_ACCOUNT}],"apiAccounts":[{{"id":"api-1","provider":"gemini","accountKey":"0123456789ab"}}]}}"#);
        let not_array = format!(r#"{{"accounts":[{HUB_ACCOUNT}],"apiAccounts":"x"}}"#);
        let (url, served) = fake_hub(vec![
            hub_reply("200 OK", true, "", &with_api),
            hub_reply("503 Service Unavailable", true, "", "{}"),
            hub_reply("200 OK", true, "", &old_hub),
            hub_reply("200 OK", true, "", &broken),
            hub_reply("200 OK", true, "", &not_array),
            hub_reply("200 OK", true, "", &with_api),
            hub_reply("401 Unauthorized", true, "", "{}"),
        ]);
        write_hub_client(&h.home, &url);
        let state_rows = |h: &Harness| h.bridge.state().hub_api.as_ref().map(|(_, rows)| rows.clone());
        let (origins, reached, _) = sync_hub_once(&h);
        assert!(reached && origins.len() == 1, "구독 계정은 그대로 한 개");
        assert_eq!(state_rows(&h), Some(vec![hub_api_row("api-1", "anthropic", "0123456789ab"), hub_api_row("api-2", "openai", "abcdefabcdef")]));
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["apiAccounts"], 2);
        // 허브에 닿지 못하면 마지막 값을 유지한다.
        let (_, reached, _) = sync_hub_once(&h);
        assert!(!reached);
        assert_eq!(state_rows(&h).map(|rows| rows.len()), Some(2));
        // 예전 허브(0.36.x)·깨진 목록·배열이 아닌 값: API 계정 0개, 구독 목록은 그대로.
        for _ in 0..3 {
            let (origins, reached, _) = sync_hub_once(&h);
            assert!(reached && origins.len() == 1);
            assert_eq!(state_rows(&h), Some(vec![]));
        }
        // 다시 받았다가, 허브가 이 기기를 거절하면 비운다.
        sync_hub_once(&h);
        assert_eq!(state_rows(&h).map(|rows| rows.len()), Some(2));
        let (_, reached, _) = sync_hub_once(&h);
        assert!(!reached);
        assert_eq!(state_rows(&h), None);
        assert_eq!(hub_status(Some(&h.bridge), &h.bridge.paths)["apiAccounts"], 0);
        served.join().unwrap();
    }

    /// 허브 API 키 후보: 이 기기의 정책이 그 공급자의 API 사용을 끄면 `enabled=false`, 켜면 true. gateway·포트·금액은 없다. 허브에 닿지 못하면 건강하지 않다.
    #[test]
    fn hub_api_candidates_follow_the_device_policy_and_reachability() {
        let h = harness(Duration::from_secs(5));
        let now = now_ms();
        let client = hub_client("https://hub.example.com");
        h.bridge.state().hub_api = Some((client.clone(), vec![hub_api_row("api-1", "anthropic", "0123456789ab"), hub_api_row("api-2", "openai", "abcdefabcdef")]));
        h.bridge.state().hub_probe = Some(HubProbe { url: client.url.clone(), device_id: client.device_id.clone(), state: "ok", checked_at: now, failing_since: None });
        let view = |provider: &str, policy: aam_protocol::Policy| -> Vec<(String, bool, bool, u16, bool)> {
            let paid = PaidPolicy::of(&policy, scheduler::ApiLedger::default());
            h.bridge.candidates(provider, "claude-opus-5-5", &[], &BTreeMap::new(), &paid, now).into_iter().map(|(candidate, port)| (candidate.key, candidate.enabled, candidate.healthy, port, candidate.api_credit)).collect()
        };
        let off = aam_protocol::Policy::default();
        assert_eq!(view("anthropic", off.clone()), [("anthropic|hub-api:0123456789ab".to_owned(), false, true, 0, true)]);
        let claude_on = aam_protocol::Policy { use_api_credit_after_limit: true, ..off.clone() };
        assert_eq!(view("anthropic", claude_on.clone()), [("anthropic|hub-api:0123456789ab".to_owned(), true, true, 0, true)]);
        // 요청 공급자 매핑은 기존 API 분기와 같다: Claude 요청에는 Claude 키만, Codex 요청에는 OpenAI 키만. 각자의 옵트인을 따른다.
        assert_eq!(view("openai-codex", claude_on), [("openai|hub-api:abcdefabcdef".to_owned(), false, true, 0, true)]);
        let openai_on = aam_protocol::Policy { use_openai_api_after_limit: true, ..off.clone() };
        assert_eq!(view("openai-codex", openai_on.clone()), [("openai|hub-api:abcdefabcdef".to_owned(), true, true, 0, true)]);
        // 허브가 정책을 보내면 허브 키는 이 기기 정책 대신 허브 정책을 따른다.
        h.bridge.state().hub_billing = Some(HubBilling { openai_api: true, ..HubBilling::default() });
        assert_eq!(view("openai-codex", off.clone()), [("openai|hub-api:abcdefabcdef".to_owned(), true, true, 0, true)], "허브가 켜면 열림");
        h.bridge.state().hub_billing = Some(HubBilling::default());
        assert_eq!(view("openai-codex", openai_on), [("openai|hub-api:abcdefabcdef".to_owned(), false, true, 0, true)], "허브가 끄면 닫힘");
        h.bridge.state().hub_billing = None;
        // 허브에 닿지 못하는 동안은 건강하지 않다. 받아 둔 목록은 그대로다.
        h.bridge.state().hub_probe = Some(HubProbe { url: client.url.clone(), device_id: client.device_id.clone(), state: "unreachable", checked_at: now, failing_since: Some(now) });
        assert!(!view("anthropic", aam_protocol::Policy { use_api_credit_after_limit: true, ..Default::default() })[0].2);
        // 다른 허브에서 받아 둔 목록·조회 기록은 쓰지 않는다.
        h.bridge.state().hub_probe = Some(HubProbe { url: "https://other.example.com".into(), device_id: client.device_id.clone(), state: "ok", checked_at: now, failing_since: None });
        assert!(view("anthropic", aam_protocol::Policy { use_api_credit_after_limit: true, ..Default::default() }).is_empty());
    }

    /// 이 기기 자신의 API 키가 허브 키보다 먼저다. 기기 키가 막히거나 이미 시도했을 때만 허브 키로 넘어간다.
    #[test]
    fn a_local_api_key_is_chosen_before_a_hub_api_key() {
        let now = 1_000_000_000_000;
        let hub = api_key_candidate("anthropic|hub-api:0123456789ab", Some(FRESH));
        let local = Candidate { api_used: 150.0, ..api_key_candidate("anthropic|apikey:aaaaaaaaaaaa", Some(FRESH)) };
        // 허브 키를 앞에 두고, 기기 키가 더 많이 썼어도 기기 키가 먼저다.
        let pool = [spent("sub", now), hub, local];
        let pick = |blocks: &[Block], tried: &[String]| choose(&pool, "anthropic", OPUS, None, true, &HashMap::new(), blocks, tried, 0.0, now).map(|index| pool[index].key.clone());
        assert_eq!(pick(&[], &[]).as_deref(), Some("anthropic|apikey:aaaaaaaaaaaa"));
        // 기기 키가 막히면 허브 키.
        let blocked_local = [block("anthropic|apikey:aaaaaaaaaaaa", None, now + 60_000, false, false)];
        assert_eq!(pick(&blocked_local, &[]).as_deref(), Some("anthropic|hub-api:0123456789ab"));
        // 기기 키를 이미 시도했으면(거절 뒤 재선택) 허브 키.
        assert_eq!(pick(&[], &["anthropic|apikey:aaaaaaaaaaaa".to_owned()]).as_deref(), Some("anthropic|hub-api:0123456789ab"));
        // 허브 키만 있으면 허브 키. 둘 다 시도했으면 없다.
        assert_eq!(pick(&[], &["anthropic|apikey:aaaaaaaaaaaa".to_owned(), "anthropic|hub-api:0123456789ab".to_owned()]), None);
        assert!(is_hub_api_key("anthropic|hub-api:0123456789ab") && !is_hub_api_key("anthropic|apikey:aaaaaaaaaaaa"));
    }

    /// 실제 `stream()` 경로로 허브 API 키 후보를 시험하는 도구. 구독은 소진, 이 기기의 API 정책은 켬, 허브에서 받은 API 키 계정이 `rows`.
    fn hub_stream_setup(h: &Harness, url: &str, rows: &[(&str, &str)]) {
        let now = now_ms();
        let subscription = Account {
            id: "sub-1".into(), tool: "claude".into(), provider: "anthropic".into(), enabled: true, auth_status: "authenticated".into(),
            email: Some("sub@example.test".into()), identity_key: Some("anthropic|email:sub@example.test|workspace:o".into()),
            buckets: vec![bucket("7d", None, 100.0, DAY, now)],
            ..Account::default()
        };
        crate::store::save_account(&h.bridge.service.lock().unwrap().connection, &subscription).unwrap();
        scripted_gateway(h, Gateway {
            provider: "anthropic".into(), identity: "email:sub@example.test|org:o".into(), email: "sub@example.test".into(), org: "o".into(),
            native_account: None, api_credit: false, native_port: 0, hub: None, port: free_port(), child: None, spawned_at: 0, unhealthy_until: 0, models: None,
        }, b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\ndata: {\"type\":\"done\"}\n\n");
        set_policy(h, |policy| policy.use_api_credit_after_limit = true);
        write_hub_client(&h.home, url);
        let client = hub_client(url);
        let mut state = h.bridge.state();
        state.hub_api = Some((client.clone(), rows.iter().map(|(id, account_key)| hub_api_row(id, "anthropic", account_key)).collect()));
        state.hub_probe = Some(HubProbe { url: client.url, device_id: client.device_id, state: "ok", checked_at: now, failing_since: None });
    }

    fn stream_through_hub(h: &Harness) -> String {
        let body = json!({"modelId": OPUS, "options": {"model": {"id": OPUS, "provider": "anthropic"}, "sessionId": "hub-api-session"}}).to_string();
        exchange(h.public, &format!("POST /v1/pi/stream HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nX-Ojak-Admission: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", h.public_token, body.len()))
    }

    fn sse_reply(marked: bool, body: &str) -> String {
        let marker = if marked { "x-ojak-hub: 1\r\n" } else { "" };
        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n{marker}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    const HUB_DONE: &str = "data: {\"type\":\"start\"}\n\ndata: {\"type\":\"done\",\"reason\":\"stop\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"from-hub\"}],\"usage\":{\"input\":10,\"output\":5}}}\n\ndata: [DONE]\n\n";

    /// 구독이 소진되면 허브의 API 키로 간다: 본문은 허브의 `/hub/v1/api/<id>/<경로>`로 한 번 나가고(기기 키·서비스 토큰 헤더), 스트림은 loopback 어댑터를 거쳐
    /// 그대로 돌아온다. 이 기기에는 계정 행이 없어 금액을 기록하지 않지만 bridge.log에는 `api-credit` 줄이 남고, 키 값은 어디에도 없다.
    #[test]
    fn exhausted_subscription_streams_through_the_hub_api_key_without_recording_cost_locally() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let (url, served) = fake_hub(vec![sse_reply(true, HUB_DONE)]);
        hub_stream_setup(&h, &url, &[("api-h1", "0123456789ab")]);
        let response = stream_through_hub(&h);
        assert!(response.starts_with("HTTP/1.1 200 ") && response.contains("from-hub") && response.contains("[DONE]"), "{response}");
        wait_idle(&h.bridge);
        let requests = served.join().unwrap();
        assert_eq!(requests.len(), 1);
        let lower = requests[0].to_ascii_lowercase();
        assert!(requests[0].starts_with("POST /hub/v1/api/api-h1/v1/pi/stream HTTP/1.1\r\n"), "{}", requests[0]);
        for header in ["authorization: bearer device-key\r\n", "cf-access-client-id: 0a1b.access\r\n", "cf-access-client-secret: cfast_secret9\r\n", "content-type: application/json\r\n"] {
            assert!(lower.contains(header), "{header}: {lower}");
        }
        assert!(!lower.contains(&h.public_token) && !lower.contains(&h.native_token), "기기 내부 토큰이 허브로 나갔어요");
        // gateway 본문(공급자 접두사가 붙은 modelId)이 그대로 간다.
        assert!(requests[0].contains(&format!("\"modelId\":\"anthropic/{OPUS}\"")), "{}", requests[0]);
        let log = fs::read_to_string(h.home.join("logs/bridge.log")).unwrap();
        let alias = account_key("hub-api:0123456789ab");
        let line = log.lines().find(|line| line.contains("session=-session")).unwrap_or_else(|| panic!("{log}"));
        assert!(line.ends_with(&format!("-> {alias} api-credit")), "{line}");
        assert!(h.bridge.state().hub_api_unhealthy.is_empty());
    }

    /// 재시도 규칙 (a): 요청 바이트를 보내기 전 실패(허브 연결 실패)면 다음 후보로 넘어간다. 후보가 모두 없어지면 "실행 결과 불명"이 아니라 보내지 않았다는 응답이다.
    #[test]
    fn a_hub_connection_failure_before_sending_moves_on_to_the_next_candidate() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let closed = free_port();
        hub_stream_setup(&h, &format!("http://127.0.0.1:{closed}"), &[("api-h1", "0123456789ab"), ("api-h2", "abcdefabcdef")]);
        let response = stream_through_hub(&h);
        assert!(response.starts_with("HTTP/1.1 409 ") && response.contains("BRIDGE_API_UNAVAILABLE") && !response.contains("BRIDGE_EXECUTION_UNKNOWN"), "{response}");
        // 두 후보를 모두 시도했다(첫 후보가 실패해 둘째로 넘어갔다).
        assert_eq!(h.bridge.state().hub_api_unhealthy.len(), 2);
        wait_idle(&h.bridge);
    }

    /// 재시도 규칙 (b): 허브가 표시 헤더와 `submitted:false`로 "공급자에 보내지 않았다"고 보장한 거절이면 다음 후보로 넘어간다.
    #[test]
    fn a_hub_refusal_marked_not_submitted_moves_on_to_the_next_candidate() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let refusal = hub_reply("409 Conflict", true, "", r#"{"code":"HUB_API_UNAVAILABLE","error":{"code":"HUB_API_UNAVAILABLE","message":"x","submitted":false}}"#);
        let (url, served) = fake_hub(vec![refusal, sse_reply(true, HUB_DONE)]);
        hub_stream_setup(&h, &url, &[("api-h1", "0123456789ab"), ("api-h2", "abcdefabcdef")]);
        let response = stream_through_hub(&h);
        assert!(response.starts_with("HTTP/1.1 200 ") && response.contains("from-hub"), "{response}");
        wait_idle(&h.bridge);
        let requests = served.join().unwrap();
        assert_eq!(requests.len(), 2);
        let paths: Vec<&str> = requests.iter().map(|request| request.lines().next().unwrap()).collect();
        assert_ne!(paths[0], paths[1], "둘째 요청은 다른 허브 계정으로 간다");
        assert_eq!(h.bridge.state().hub_api_unhealthy.len(), 1, "거절된 후보만 잠깐 뺀다");
    }

    /// 재시도 규칙 (c): 요청을 보낸 뒤 표시 없는 503(Cloudflare 오류)을 받으면 "실행 결과 불명"으로 끝내고 다른 후보를 부르지 않는다.
    #[test]
    fn an_unmarked_503_after_sending_ends_as_execution_unknown_without_trying_another_candidate() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let (url, served) = fake_hub(vec![hub_reply("503 Service Unavailable", false, "", "<html>cloudflare</html>")]);
        hub_stream_setup(&h, &url, &[("api-h1", "0123456789ab"), ("api-h2", "abcdefabcdef")]);
        let response = stream_through_hub(&h);
        assert!(response.starts_with("HTTP/1.1 502 ") && response.contains("BRIDGE_EXECUTION_UNKNOWN") && response.contains("\"submitted\":true"), "{response}");
        assert!(!response.contains("cloudflare"));
        wait_idle(&h.bridge);
        assert_eq!(served.join().unwrap().len(), 1, "다른 후보로 다시 보내면 안 돼요");
    }

    /// 재시도 규칙 (d): 응답 머리를 받기 전에 허브가 연결을 끊어도(요청은 나갔다) 실행 결과 불명이고 다른 후보를 부르지 않는다.
    /// 허브가 만든 오류라도 `submitted:false` 보장이 없으면(서비스에 쓴 뒤의 오류, `HUB_*` 코드) 재시도하지 않는다.
    /// 표시 있는 오류 본문이 공급자의 것(HUB_ 코드 없음)이면 그대로 돌려주되 역시 다른 후보로 다시 보내지 않는다.
    #[test]
    fn a_hub_hangup_before_the_response_head_or_a_marked_error_without_the_guarantee_is_never_replayed() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (reply, unknown) in [
            (String::new(), true),
            (hub_reply("502 Bad Gateway", true, "", r#"{"error":{"code":"HUB_UPSTREAM_UNKNOWN","submitted":true}}"#), true),
            (hub_reply("503 Service Unavailable", true, "", r#"{"error":{"code":"HUB_SERVICE_UNAVAILABLE","message":"x"}}"#), true),
            (hub_reply("529 Overloaded", true, "", r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#), false),
        ] {
            let h = harness(Duration::from_secs(10));
            let (url, served) = fake_hub(vec![reply.clone()]);
            hub_stream_setup(&h, &url, &[("api-h1", "0123456789ab"), ("api-h2", "abcdefabcdef")]);
            let response = stream_through_hub(&h);
            if unknown {
                assert!(response.starts_with("HTTP/1.1 502 ") && response.contains("BRIDGE_EXECUTION_UNKNOWN"), "{reply:?}: {response}");
            } else {
                assert!(response.contains("overloaded_error"), "{reply:?}: {response}");
            }
            wait_idle(&h.bridge);
            assert_eq!(served.join().unwrap().len(), 1, "다른 후보로 다시 보내면 안 돼요: {reply:?}");
        }
    }

    /// 허브 API 응답에도 기존 규칙(키 거절·잔액 소진 → 차단)을 적용한다. 기기에는 계정이 없어 `auth-required` 표시는 건너뛰고, 잔액 소진 차단은 30분만 건다.
    #[test]
    fn a_rejected_or_exhausted_hub_key_is_blocked_on_the_device_for_a_short_time() {
        let _env = AUTH_ENV.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let h = harness(Duration::from_secs(10));
        let credit = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#;
        let reply = format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nx-ojak-hub: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{credit}", credit.len());
        let (url, served) = fake_hub(vec![reply]);
        hub_stream_setup(&h, &url, &[("api-h1", "0123456789ab")]);
        let before = now_ms();
        let response = stream_through_hub(&h);
        // 다른 후보가 없으면 구독도 소진이라 "쓸 수 있는 경로 없음"이다(기존 기기 키와 같은 흐름).
        assert!(response.starts_with("HTTP/1.1 409 ") && response.contains("BRIDGE_API_UNAVAILABLE"), "{response}");
        wait_idle(&h.bridge);
        served.join().unwrap();
        let blocks = h.bridge.state().blocks.clone();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].key, "anthropic|hub-api:0123456789ab");
        assert!(blocks[0].quota && blocks[0].until >= before + QUOTA_BLOCK_MS && blocks[0].until < before + QUOTA_BLOCK_MS + 60_000, "{}", blocks[0].until);
    }


}

/// `omp-broker-service.json`(launcher가 검증한 omp 경로 기록)에서 omp 실행 경로를 읽는다.
/// 링크·남의 파일·큰 파일·형식이 다른 기록·존재하지 않는 `.exe`는 무시한다.
#[cfg(windows)]
fn broker_marker_runtime(path: &Path) -> Option<PathBuf> {
    #[derive(Deserialize)]
    struct Marker { owner: String, runtime: PathBuf }
    let mut file = aam_protocol::secure::open_read_no_follow(path).ok()?;
    if !aam_protocol::secure::file_owned_by_me(&file).ok()? || file.metadata().ok()?.len() > 4096 {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let marker: Marker = serde_json::from_slice(&bytes).ok()?;
    let runtime = marker.runtime;
    (marker.owner == "ai-account-manager.omp-broker"
        && runtime.is_absolute()
        && runtime.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && runtime.is_file())
    .then_some(runtime)
}
