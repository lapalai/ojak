pub mod arguments;
mod auto_continue;
mod handoff;
mod descendants;
pub mod hosts;
pub mod install;
pub mod service_version;
pub mod setup;
pub mod supervisor;

use aam_protocol::{
    call, new_id, now_ms, process_identity, read_frame, write_frame, Account, ApiError, LaunchIntent,
    LeaseGrant, Paths, ProcessIdentity, RouteMode, RouteResolution, RpcRequest, RpcResponse,
    Session, Snapshot, NATIVE_DEFAULT_MODEL, PROTOCOL_VERSION,
};
use serde_json::{json, Value};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::mpsc,
    thread,
    time::Duration,
};

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|_| {
        ApiError::new(
            "PROTOCOL_MISMATCH",
            "관리 서비스 응답을 읽지 못했어요.",
        )
    })
}

pub fn read_snapshot(paths: &Paths) -> Result<Snapshot, ApiError> {
    decode(call(paths, "status.read", json!({}))?)
}

/// 대화 ID의 끝 8자. 사용자에게 어느 대화인지 알릴 때 쓴다.
pub fn session_tail(id: &str) -> String {
    let count = id.chars().count();
    id.chars().skip(count.saturating_sub(8)).collect()
}

/// 종료 보고를 서비스에 저장하지 못했을 때의 안내. 서비스가 돌아와도 자리가 자동으로 풀린다고 약속하지 않는다.
fn release_failed_notice(session_id: &str) -> String {
    format!(
        "aam: 대화 {}의 종료를 서비스에 저장하지 못했어요. 이 대화의 자리가 계속 잡혀 있을 수 있어요. 대화의 프로세스가 모두 끝났는데도 자리가 남아 있으면 `aam session release {session_id}`로 풀어 주세요.",
        session_tail(session_id)
    )
}

/// 서비스에 닿지 못한 경우(전송 실패)만 연결이 끊겼다고 말한다. 서비스가 오류를 돌려준 경우는 그 이유를 보여 준다.
fn heartbeat_warning(error: &ApiError) -> String {
    if error.code == "DAEMON_UNAVAILABLE" {
        "aam: 서비스 연결이 끊겼어요. 돌아가고 있는 작업은 멈추지 않고, 계정 사용은 그대로 둬요.".into()
    } else {
        format!("aam: 서비스가 이 대화의 상태 보고를 처리하지 못했어요. 돌아가고 있는 작업은 멈추지 않아요. ({}) {}", error.code, error.message)
    }
}

// heartbeat와 종료 보고가 native 종료·신호 전달을 장시간 붙잡지 않도록 제한합니다.
fn lifecycle_call(paths: &Paths, method: &str, params: Value) -> Result<Value, ApiError> {
    bounded_call(paths, method, params, Duration::from_secs(3))
}

fn bounded_call(
    paths: &Paths,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value, ApiError> {
    let fail = |_| {
        ApiError::new(
            "DAEMON_UNAVAILABLE",
            "서비스에 상태를 알리지 못했어요. 돌아가고 있는 작업은 그대로 둬요.",
        )
    };
    let mut stream = aam_protocol::connect(&paths.socket).map_err(fail)?;
    if !aam_protocol::peer_is_self(&stream) {
        return Err(ApiError::new("DAEMON_UNTRUSTED", "서비스 연결의 소유자가 지금 사용자가 아니에요. 연결하지 않았어요."));
    }
    stream.set_read_timeout(Some(timeout)).map_err(fail)?;
    stream.set_write_timeout(Some(timeout)).map_err(fail)?;
    let request = RpcRequest::new(method, params);
    write_frame(&mut stream, &request).map_err(fail)?;
    let response: RpcResponse = read_frame(&mut stream).map_err(fail)?;
    if response.id != request.id || response.version != PROTOCOL_VERSION {
        return Err(ApiError::new(
            "PROTOCOL_MISMATCH",
            "상태 보고 응답이 요청과 달라요.",
        ));
    }
    if let Some(error) = response.error {
        return Err(error);
    }
    response
        .result
        .ok_or_else(|| ApiError::new("PROTOCOL_MISMATCH", "상태 보고 결과가 없어요."))
}

fn abort(paths: &Paths, grant: &LeaseGrant, reason: &str) {
    if lifecycle_call(
        paths,
        "lease.abort",
        json!({"sessionId":grant.session.id,"capability":grant.capability,"reason":reason}),
    )
    .is_err()
    {
        eprintln!(
            "aam: 쓰지 않은 예약을 정리했다고 알리지 못했어요. 서비스가 돌아오면 상태를 확인해 주세요."
        );
    }
}

fn intent_checked(mut intent: LaunchIntent) -> Result<LaunchIntent, ApiError> {
    if !["claude", "codex"].contains(&intent.tool.as_str()) {
        return Err(ApiError::new(
            "UNSUPPORTED_TOOL",
            "쓸 수 있는 도구는 claude, codex예요.",
        ));
    }
    if intent.model.trim().is_empty()
        || intent.model.starts_with('-')
        || intent.model.chars().any(char::is_control)
    {
        return Err(ApiError::new(
            "MODEL_REQUIRED",
            "모델 ID를 정확히 적어 주세요. 빈 값이나 옵션은 안 돼요.",
        ));
    }
    let cwd = std::fs::canonicalize(&intent.cwd)
        .map_err(|_| ApiError::new("INVALID_CWD", "작업 폴더가 없거나 열 수 없어요."))?;
    if !cwd.is_dir() {
        return Err(ApiError::new("INVALID_CWD", "작업 경로가 폴더가 아니에요."));
    }
    intent.cwd = cwd
        .to_str()
        .ok_or_else(|| ApiError::new("INVALID_CWD", "작업 폴더 경로를 읽지 못했어요."))?
        .to_owned();
    if let Some(parent) = std::env::var_os("AAM_PARENT_SESSION_ID") {
        let parent = parent
            .to_str()
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or_else(|| {
                ApiError::new(
                    "PARENT_CONTEXT_INVALID",
                    "물려받은 부모 대화를 확인하지 못했어요.",
                )
            })?;
        if intent
            .parent_session_id
            .as_deref()
            .is_some_and(|requested| requested != parent)
        {
            return Err(ApiError::new(
                "PARENT_CONTEXT_CONFLICT",
                "물려받은 부모 대화를 다른 대화로 바꿀 수 없어요.",
            ));
        }
        intent.parent_session_id = Some(parent.to_owned());
    }
    Ok(intent)
}

fn resolve_resume(
    paths: &Paths,
    intent: &mut LaunchIntent,
    selection: Option<arguments::Resume>,
) -> Result<(), ApiError> {
    if selection.is_some() && intent.resume_session_id.is_some() {
        return Err(ApiError::new(
            "SESSION_CONFLICT",
            "다시 열 대상을 두 번 지정할 수 없어요.",
        ));
    }
    let selection = selection.or_else(|| {
        intent
            .resume_session_id
            .clone()
            .map(arguments::Resume::Session)
    });
    let Some(selection) = selection else {
        return Ok(());
    };
    // 명시 ID/path는 서비스가 관리 매핑만 조회합니다. OMP 실제 header UUID도 여기서 해석됩니다.
    if let arguments::Resume::Session(id) = selection {
        intent.resume_session_id = Some(id);
        return Ok(());
    }
    let snapshot = read_snapshot(paths)?;
    let original = select_continue(&snapshot.sessions, intent)?;
    intent.resume_session_id = Some(original.id.clone());
    Ok(())
}

fn select_continue<'a>(
    sessions: &'a [Session],
    intent: &LaunchIntent,
) -> Result<&'a Session, ApiError> {
    let eligible = |session: &&Session| session.tool == intent.tool;
    let mut latest: Option<&Session> = None;
    let mut ambiguous = false;
    for session in sessions.iter().filter(eligible).filter(|session| {
        Path::new(&session.cwd).canonicalize().ok().as_deref() == Some(Path::new(&intent.cwd))
    }) {
        match latest.map(|old| {
            (session.started_at, session.updated_at).cmp(&(old.started_at, old.updated_at))
        }) {
            None | Some(std::cmp::Ordering::Greater) => {
                latest = Some(session);
                ambiguous = false;
            }
            Some(std::cmp::Ordering::Equal) => ambiguous = true,
            Some(std::cmp::Ordering::Less) => {}
        }
    }
    let original = latest.ok_or_else(|| {
        ApiError::new(
            "SESSION_NOT_FOUND",
            "다시 열 대화를 찾지 못했어요. 계정이나 바깥 대화 파일은 추측하지 않아요.",
        )
    })?;
    if ambiguous {
        return Err(ApiError::new(
            "CONTINUE_AMBIGUOUS",
            "최근 대화를 하나로 고르지 못했어요. 대화 ID를 적어 다시 열어 주세요.",
        ));
    }
    if !matches!(original.tool.as_str(), "claude" | "codex") || original.native_session_id.is_none() {
        return Err(ApiError::new(
            "RESUME_UNSUPPORTED",
            "확인된 공식 대화 연결이 없는 세션이에요.",
        ));
    }
    if intent
        .account_id
        .as_ref()
        .is_some_and(|id| id != &original.account_id)
    {
        return Err(ApiError::new(
            "CROSS_ACCOUNT_RESUME_BLOCKED",
            "원래 대화와 다른 계정으로는 다시 열 수 없어요.",
        ));
    }
    Ok(original)
}

/// Orca는 자기 Claude 계정을 고른 터미널에 `CLAUDE_CONFIG_DIR`을 넣고, 같은 값을 `ORCA_CLAUDE_INJECTED_CONFIG_DIR`에 표시한다.
/// 두 값이 정확히 같을 때만 Orca가 넣은 값으로 본다. 그때 바꿀 값을 돌려준다: 사용자의 원래 값(`ORCA_CLAUDE_USER_CONFIG_DIR`)이
/// 있으면 그 값(`Some(Some)`), 없으면 변수 제거(`Some(None)`). 사용자가 직접 지정한 값이면 `None`이고 기존 충돌 검사가 그대로 적용된다.
fn orca_injected_claude_profile(var: impl Fn(&str) -> Option<OsString>) -> Option<Option<OsString>> {
    let current = var("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty())?;
    if var("ORCA_CLAUDE_INJECTED_CONFIG_DIR").as_ref() != Some(&current) {
        return None;
    }
    Some(var("ORCA_CLAUDE_USER_CONFIG_DIR").filter(|value| !value.is_empty()))
}

pub fn run_cli(paths: &Paths, tool: &str, args: Vec<OsString>) -> Result<ExitStatus, ApiError> {
    if tool == "claude" {
        if let Some(restore) = orca_injected_claude_profile(|key| std::env::var_os(key)) {
            // 계정은 Ojak이 고른다. Orca가 넣은 프로필만 이 실행에서 치우고 Orca 설정은 바꾸지 않는다. 값은 출력하지 않는다.
            eprintln!("aam: Orca가 지정한 Claude 계정 대신 Ojak이 고른 계정으로 실행해요.");
            std::env::remove_var("ORCA_CLAUDE_INJECTED_CONFIG_DIR");
            match restore {
                Some(own) => std::env::set_var("CLAUDE_CONFIG_DIR", own),
                None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
            }
        }
    }
    // 비관리 경로가 확인되기 전에는 native 모델·새 세션 옵션을 관리 규칙으로 해석하지 않습니다.
    let intent = LaunchIntent {
        tool: tool.into(),
        model: NATIVE_DEFAULT_MODEL.into(),
        cwd: current_cwd()?,
        account_id: None,
        parent_session_id: None,
        resume_session_id: None,
        native_session_id: None,
        adopted: false,
        continue_elsewhere: false,
        non_interactive: arguments::non_interactive(tool, &args),
    };
    run_inner(paths, intent, args.clone(), Some(args))
}

/// Codex 실행 중 이 실행의 프로세스 트리(루트와 관측한 자손)가 쓰기 모드로 연 `.jsonl` 파일을 모은다.
/// 끝난 뒤 이 중에서만 대화 ID를 찾는다(파일을 연 프로세스가 곧 소유 근거). 관측할 수 없는 OS에서는 비어 있다.
struct WriterWatch {
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<std::collections::BTreeSet<PathBuf>>,
}
impl WriterWatch {
    /// `root`는 spawn 때 확인한 birth identity다. 매 샘플에서 birth가 그대로인 프로세스만 조회하고,
    /// 조회 뒤에도 같은 프로세스일 때만 결과를 받는다. 루트 birth가 달라지거나 사라지면 루트 종료로 보고
    /// 그 PID를 더는 부모·writer로 조회하지 않는다(재사용 PID의 무관한 트리를 채택하지 않음).
    fn start(root: ProcessIdentity) -> Self {
        let (send, receive) = mpsc::channel();
        let thread = thread::spawn(move || {
            let same = |identity: &ProcessIdentity| {
                aam_protocol::process_identity(identity.pid).as_ref().ok() == Some(identity)
            };
            let mut seen = std::collections::BTreeSet::new();
            #[cfg(windows)]
            let job = aam_protocol::ProcessJob::open(&aam_protocol::job_name(root.pid, &root.started_at)).ok();
            #[cfg(windows)]
            let mut tree = job.map_or_else(|| descendants::Descendants::new(root.pid), |job| descendants::Descendants::with_job(root.pid, job));
            #[cfg(not(windows))]
            let mut tree = descendants::Descendants::new(root.pid);
            let mut root_alive = true;
            loop {
                if root_alive && !same(&root) {
                    root_alive = false;
                    tree.root_lost();
                }
                tree.observe();
                let live = root_alive.then(|| root.clone()).into_iter().chain(tree.identities());
                for identity in live {
                    if !same(&identity) {
                        continue;
                    }
                    let files = aam_adapters::open_jsonl_writers(identity.pid);
                    if same(&identity) {
                        seen.extend(files);
                    }
                }
                match receive.recv_timeout(Duration::from_millis(200)) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => break,
                }
            }
            seen
        });
        Self { stop: send, thread }
    }
    fn finish(self) -> Vec<PathBuf> {
        let _ = self.stop.send(());
        self.thread.join().map(|seen| seen.into_iter().collect()).unwrap_or_default()
    }
}

struct Heartbeat {
    stop: mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}
impl Heartbeat {
    fn start(
        paths: Paths,
        grant: LeaseGrant,
        attempt: String,
        identity: Option<ProcessIdentity>,
    ) -> Self {
        let (send, receive) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut started = false;
            let mut warned = false;
            loop {
                let result = if !started {
                    if let Some(identity) = &identity {
                        lifecycle_call(&paths, "lease.started", json!({"sessionId":grant.session.id,"capability":grant.capability,"spawnAttemptId":attempt,"process":identity})).inspect(|_| { started = true; })
                    } else {
                        lifecycle_call(
                            &paths,
                            "lease.heartbeat",
                            json!({"sessionId":grant.session.id,"capability":grant.capability}),
                        )
                    }
                } else {
                    lifecycle_call(
                        &paths,
                        "lease.heartbeat",
                        json!({"sessionId":grant.session.id,"capability":grant.capability}),
                    )
                };
                if let (Err(error), false) = (&result, warned) {
                    eprintln!("{}", heartbeat_warning(error));
                    warned = true;
                }
                match receive.recv_timeout(Duration::from_secs(10)) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    _ => break,
                }
            }
        });
        Self { stop: send, thread }
    }
    fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

pub fn run(
    paths: &Paths,
    intent: LaunchIntent,
    native_args: Vec<OsString>,
) -> Result<ExitStatus, ApiError> {
    run_inner(paths, intent, native_args, None)
}

enum LaunchRoute {
    Managed(LaunchIntent, Vec<OsString>),
    Unmanaged(LaunchIntent, Vec<OsString>),
}

fn resolve_route(paths: &Paths, intent: &LaunchIntent) -> Result<RouteResolution, ApiError> {
    decode(call(paths, "route.resolve", json!({"intent":intent}))?)
}

fn unmanaged_launch(
    intent: LaunchIntent,
    route: &RouteResolution,
    original_args: Option<Vec<OsString>>,
) -> Result<LaunchRoute, ApiError> {
    if intent.parent_session_id.is_some()
        || intent.resume_session_id.is_some()
        || intent.account_id.is_some()
        || !matches!(route.source.as_str(), "directory" | "repository")
        || route.account_id.is_some()
        || route.model.is_some()
    {
        return Err(ApiError::new(
            "PROTOCOL_MISMATCH",
            "명시적인 비관리 경로 승인이 없거나 관리 세션 문맥과 충돌합니다.",
        ));
    }
    let args = original_args.ok_or_else(|| {
        ApiError::new(
            "UNMANAGED_SHIM_REQUIRED",
            "명시적 unmanaged 경로에서는 원본 인수를 보존하는 도구 명령을 사용하세요.",
        )
    })?;
    Ok(LaunchRoute::Unmanaged(intent, args))
}

fn prepare_launch(
    paths: &Paths,
    mut intent: LaunchIntent,
    native_args: Vec<OsString>,
    original_args: Option<Vec<OsString>>,
) -> Result<LaunchRoute, ApiError> {
    let (selection, native_args) = arguments::shim_resume(&intent.tool, &native_args)?;
    let continuing = matches!(selection, Some(arguments::Resume::Continue));
    let resolution =
        resolve_resume(paths, &mut intent, selection).and_then(|()| resolve_route(paths, &intent));
    let route = match resolution {
        Ok(route) => route,
        Err(error)
            if original_args.is_some()
                && intent.parent_session_id.is_none()
                && ((error.code == "RESUME_UNKNOWN"
                    && !continuing
                    && intent.resume_session_id.is_some())
                    || (continuing
                        && intent.resume_session_id.is_none()
                        && error.code == "SESSION_NOT_FOUND")) =>
        {
            // 미등록 명시 ID는 별도의 비관리 경로 승인이 필요합니다.
            // 기록 없는 continue는 기본 경로에서만 원본 CLI가 대상을 고릅니다.
            // BUSY·매핑·identity·RPC 오류는 이 분기로 들어오지 않습니다.
            if let Some(id) = &intent.resume_session_id {
                let exact = uuid::Uuid::parse_str(id).is_ok();
                if !exact {
                    return Err(ApiError::new(
                        "SESSION_REQUIRED",
                        "대화 이름·부분 ID 선택기는 관리 대화와 구별할 수 없습니다. 전체 UUID를 지정하세요.",
                    ));
                }
            }
            let mut base = intent.clone();
            base.resume_session_id = None;
            let route = resolve_route(paths, &base)?;
            if route.mode == RouteMode::Unmanaged {
                return unmanaged_launch(base, &route, original_args);
            }
            if continuing
                && intent.account_id.is_none()
                && route.mode == RouteMode::Automatic
                && route.source == "global"
                && route.account_id.is_none()
                && route.model.is_none()
            {
                let (_, args) = arguments::shim_model(&intent.tool, &native_args)?;
                let (_, args) = arguments::shim_session_id(&intent.tool, &args)?;
                arguments::validate_native_args(&intent.tool, &args)?;
                return Err(ApiError::new(
                    "CONTINUE_UNMANAGED",
                    "이 폴더에 Ojak이 기록한 대화가 없어 원본 CLI의 기본 프로필에서 이어 갑니다. 대화와 계정은 원본 CLI가 선택합니다.",
                ));
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if route.mode == RouteMode::Unmanaged {
        return unmanaged_launch(intent, &route, original_args);
    }
    let native_args = if original_args.is_some() {
        let (model, args) = arguments::shim_model(&intent.tool, &native_args)?;
        intent.model = model;
        args
    } else {
        native_args
    };
    let (native_id, native_args) = arguments::shim_session_id(&intent.tool, &native_args)?;
    if let Some(native_id) = native_id {
        if intent.native_session_id.replace(native_id).is_some() {
            return Err(ApiError::new(
                "SESSION_CONFLICT",
                "새 native 세션 ID를 중복 지정했습니다.",
            ));
        }
    }
    arguments::validate_native_args(&intent.tool, &native_args)?;
    intent.account_id = route.account_id;
    if intent.model == NATIVE_DEFAULT_MODEL {
        if let Some(model) = route.model {
            intent.model = model;
        }
    }
    Ok(LaunchRoute::Managed(intent, native_args))
}

/// 관리 배정을 적용할 수 없는 상태입니다. 사용자의 실행 자체를 막지 않고 원본 CLI로 통과시킵니다.
/// 사용자가 명시한 제한(프로젝트 허용 목록·경로 규칙·계정 지정 충돌)은 여기에 넣지 않습니다.
fn management_unavailable(code: &str) -> bool {
    matches!(
        code,
        "NO_ELIGIBLE_ACCOUNT"
            | "QUOTA_EXHAUSTED"
            | "QUOTA_STALE"
            | "QUOTA_UNKNOWN"
            | "RESET_UNCONFIRMED"
            | "CAPACITY_RESERVED"
            | "AUTH_REQUIRED"
            | "ADAPTER_UNVERIFIED"
            | "ACCOUNT_DISABLED"
            | "AUTOMATIC_PAUSED"
            | "CONTINUE_UNMANAGED"
            | "DAEMON_UNAVAILABLE"
            | "SERVICE_UNHEALTHY"
    )
}

/// 관리 배정 없이 원본 CLI를 그대로 실행하면 공급자가 구독 한도 뒤에 추가 과금 경로로 넘어갈 수 있는 상태.
/// 도구마다 단위가 달라(Codex 크레딧 / Claude 추가 사용량 USD) 서로 섞지 않는다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpendRisk {
    Credits,
    ExtraUsage,
}

/// 원본 CLI가 쓸 계정: 도구의 기본 프로필 계정. 확인하지 못하면 그 도구의 사용 가능한 계정 전부.
fn default_profile_accounts<'a>(snapshot: &'a Snapshot, tool: &str) -> Vec<&'a Account> {
    let same_tool = || snapshot.accounts.iter().filter(|account| account.tool == tool && account.enabled);
    let folder = match tool {
        "claude" => ".claude",
        "codex" => ".codex",
        _ => return Vec::new(),
    };
    let Some(home) = aam_protocol::user_home() else {
        return same_tool().collect();
    };
    let profile = home.join(folder);
    let canonical = profile.canonicalize().ok();
    let found: Vec<_> = same_tool()
        .filter(|account| {
            account.profile_path.as_deref().is_some_and(|path| {
                canonical.as_ref().is_some_and(|resolved| Path::new(path) == resolved.as_path()) || Path::new(path) == profile
            })
        })
        .collect();
    if found.is_empty() { same_tool().collect() } else { found }
}

/// 구독 한도가 지금도 남아 있다고 확실한 계정인지. 확실하지 않으면(소진·미확인) 추가 과금 경로를 의심한다.
fn subscription_clearly_left(account: &Account, now: i64, stale_after_seconds: u64) -> bool {
    let freshness = stale_after_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64;
    let live = |bucket: &&aam_protocol::QuotaBucket| {
        bucket.status == "known"
            && bucket.observed_at > 0
            && now.saturating_sub(bucket.observed_at) <= freshness
            && bucket.resets_at.is_some_and(|reset| reset > now)
            && bucket.used_percent.is_some_and(|used| used < 100.0)
    };
    account.buckets.iter().any(|bucket| bucket.model.is_none() && live(&bucket))
        && !account.buckets.iter().any(|bucket| {
            bucket.model.is_none() && (bucket.status == "exhausted" || bucket.used_percent.is_some_and(|used| used >= 100.0))
        })
}

/// Ojak의 추가 과금 옵트인이 꺼져 있는데, 원본 CLI가 쓸 계정에 공급자가 명시한 추가 과금 경로가 있고 구독 한도가
/// 확실히 남아 있지 않으면 위험으로 본다. 여기서는 관측이 오래됐어도 "있다"로 본다(확인을 한 번 더 묻는 쪽이 안전).
/// Ojak은 이미 실행 중인 원본 CLI의 공급자 쪽 과금 전환을 막을 수 없다. 이 판단은 안내와 확인용이다.
fn unmanaged_spend_risk(snapshot: &Snapshot, tool: &str, now: i64) -> Option<SpendRisk> {
    let policy = &snapshot.policy;
    let accounts = default_profile_accounts(snapshot, tool);
    let risky = |check: &dyn Fn(&Account) -> bool| {
        accounts
            .iter()
            .any(|account| check(*account) && !subscription_clearly_left(account, now, policy.stale_after_seconds))
    };
    match tool {
        "codex" if !policy.use_credits_after_limit => risky(&|account| {
            account
                .credits
                .as_ref()
                .is_some_and(|credits| credits.available && credits.ordinary_usage_allowed != Some(true))
        })
        .then_some(SpendRisk::Credits),
        "claude" if !policy.use_extra_usage_after_limit => risky(&|account| {
            account.extra_usage.as_ref().is_some_and(|extra| {
                extra.enabled && extra.limit_usd.is_none_or(|limit| extra.used_usd < limit)
            })
        })
        .then_some(SpendRisk::ExtraUsage),
        _ => None,
    }
}

fn spend_risk_message(tool: &str, risk: SpendRisk) -> String {
    match risk {
        SpendRisk::Credits => format!(
            "Ojak의 크레딧 설정이 꺼져 있어서 크레딧으로는 배정하지 않아요. 하지만 원본 {tool}은 구독 한도를 다 쓰면 OpenAI 크레딧을 쓸 수 있고, 과금될 수 있어요. Ojak은 쓴 금액을 볼 수 없고 원본 {tool}의 과금을 막을 수도 없어요."
        ),
        SpendRisk::ExtraUsage => format!(
            "Ojak의 추가 사용량 설정이 꺼져 있어서 추가 사용량으로는 배정하지 않아요. 하지만 원본 {tool}은 구독 한도를 다 쓰면 추가 사용량(API 요금)을 쓸 수 있고, 과금될 수 있어요. 월 상한은 계정 설정을 따라요. Ojak은 쓴 금액을 막을 수 없어요."
        ),
    }
}

fn spend_confirmed(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "ㅛ")
}

/// 원본 CLI를 그냥 넘기기 전에 추가 과금 가능성을 확인한다. 터미널이면 `[y/N]`(기본 N), 아니면 거절한다.
fn confirm_unmanaged_spend(tool: &str, risk: SpendRisk) -> Result<(), ApiError> {
    use std::io::{BufRead, IsTerminal, Write};
    let message = spend_risk_message(tool, risk);
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(ApiError::new(
            "SPEND_CONFIRMATION_REQUIRED",
            format!("{message} 터미널에서 직접 실행해 확인하거나, 한도가 리셋된 뒤 다시 실행해 주세요."),
        ));
    }
    eprint!("aam: {message}\naam: 그래도 원본 {tool}을(를) 실행할까요? [y/N] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).is_ok() && spend_confirmed(&answer) {
        Ok(())
    } else {
        Err(ApiError::new(
            "SPEND_CONFIRMATION_DECLINED",
            "실행하지 않았어요. 한도가 리셋된 뒤 다시 실행해 주세요.",
        ))
    }
}

fn native_continue_project_allowed(snapshot: &Snapshot, tool: &str, profile: &Path, cwd: &Path) -> bool {
    let canonical = profile.canonicalize().ok();
    snapshot.accounts.iter().filter(|account| {
        account.tool == tool && account.profile_path.as_deref().is_some_and(|path| {
            Path::new(path) == profile || canonical.as_deref() == Some(Path::new(path))
        })
    }).all(|account| aam_protocol::project_allowed(&snapshot.policy, &account.id, cwd))
}

/// 관리 실행을 준비하지 못한 이유를 알린 뒤 원본 CLI를 그대로 실행합니다. 계정은 공식 CLI가 결정합니다.
/// Ojak의 추가 과금 설정이 꺼져 있는데 원본 CLI가 추가 과금 경로가 있는 계정으로 실행될 수 있으면, 조용히 넘기지 않고
/// 먼저 확인을 받는다.
fn passthrough(
    paths: &Paths,
    tool: &str,
    cwd: &str,
    args: Vec<OsString>,
    error: &ApiError,
) -> ApiError {
    let snapshot = if error.code == "CONTINUE_UNMANAGED" {
        let Some(home) = aam_protocol::user_home() else {
            return ApiError::new("HOME_MISSING", "원본 CLI의 기본 프로필 위치를 확인하지 못했어요.");
        };
        let profile = home.join(if tool == "claude" { ".claude" } else { ".codex" });
        if let Err(error) = aam_adapters::check_native_auth_context(tool, &profile, Path::new(cwd)) {
            return error;
        }
        let snapshot = match read_snapshot(paths) {
            Ok(snapshot) => snapshot,
            Err(error) => return error,
        };
        if !native_continue_project_allowed(&snapshot, tool, &profile, Path::new(cwd)) {
            return ApiError::new("PROJECT_NOT_ALLOWED", "기본 프로필 계정에 허용되지 않은 프로젝트라 원본으로 이어 가지 않았어요.");
        }
        Some(snapshot)
    } else {
        read_snapshot(paths).ok()
    };
    if let Some(risk) = snapshot.as_ref().and_then(|snapshot| unmanaged_spend_risk(snapshot, tool, now_ms())) {
        if let Err(refused) = confirm_unmanaged_spend(tool, risk) {
            return refused;
        }
    }
    eprintln!(
        "aam: 관리 배정을 적용하지 못해 원본 {tool}을(를) 그대로 실행합니다. 이 실행은 관리 세션으로 기록되지 않습니다. ({}) {}",
        error.code, error.message
    );
    match install::registered_native(paths, tool) {
        Ok(binary) => exec_native(Command::new(binary).args(args).current_dir(cwd)),
        Err(error) => error,
    }
}

enum RunStep {
    Finished(ExitStatus),
    Continue(LaunchIntent),
}

fn run_inner(
    paths: &Paths,
    intent: LaunchIntent,
    native_args: Vec<OsString>,
    original_args: Option<Vec<OsString>>,
) -> Result<ExitStatus, ApiError> {
    use std::io::IsTerminal;
    let mut chain = handoff::Chain::start(&intent.tool, &native_args, handoff::Environment {
        terminal: std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && std::io::stderr().is_terminal(),
        nested: std::env::var_os("AAM_PARENT_SESSION_ID").is_some(),
    });
    let mut intent = intent;
    let mut args = native_args;
    let mut original = original_args;
    // 한도 소진으로 옮기는 흐름에서 옛 프로세스는 이미 멈춘 상태다. 그 뒤 단계가 실패하면 대화가 멈춰 있다고 알린다.
    let mut handed_off = false;
    loop {
        let step = run_once(paths, intent, args, original, &mut chain);
        let step = if handed_off { step.map_err(handoff::failed_midway) } else { step };
        match step? {
            RunStep::Finished(status) => return Ok(status),
            RunStep::Continue(next) => {
                handed_off = true;
                intent = next;
                args = chain.as_ref().map(handoff::Chain::carry).unwrap_or_default();
                original = None;
            }
        }
    }
}

fn run_once(
    paths: &Paths,
    intent: LaunchIntent,
    native_args: Vec<OsString>,
    original_args: Option<Vec<OsString>>,
    chain: &mut Option<handoff::Chain>,
) -> Result<RunStep, ApiError> {
    let session_persisted = !arguments::is_ephemeral(&native_args);
    if !cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return Err(ApiError::new(
            "UNSUPPORTED_PLATFORM",
            "검증된 native 관리 실행은 현재 macOS·Linux·Windows만 지원합니다.",
        ));
    }
    // 물려받은 부모 세션이 이 프로세스의 조상이 아니면(부모 관리 세션 안에서 띄운 터미널 앱·tmux 등이
    // 환경 변수를 퍼뜨린 경우) 부모를 버리고 새로 배정한다. native 실행 전 단계에서만 한 번 다시 시도한다.
    let unparented = std::env::var_os("AAM_PARENT_SESSION_ID")
        .is_some()
        .then(|| (intent.clone(), native_args.clone(), original_args.clone()));
    let retry_unparented = |reason: &ApiError| -> Option<Result<RunStep, ApiError>> {
        let (intent, native_args, original_args) = unparented.clone()?;
        if !matches!(reason.code.as_str(), "PARENT_SESSION_UNKNOWN" | "PARENT_PROCESS_UNVERIFIED") {
            return None;
        }
        eprintln!("aam: 이 터미널이 물려받은 부모 대화 정보가 지금 실행과 맞지 않아 무시하고 새로 골라요. ({})", reason.code);
        std::env::remove_var("AAM_PARENT_SESSION_ID");
        std::env::remove_var("AAM_PARENT_CAPABILITY");
        Some(run_inner(paths, intent, native_args, original_args).map(RunStep::Finished))
    };
    let mut intent = intent_checked(intent)?;
    intent.non_interactive = arguments::non_interactive(&intent.tool, &native_args);
    // 관리 실행이 불가능해도 사용자의 실행을 막지 않기 위해 원본 인수를 남겨 둡니다.
    let fallback = original_args
        .clone()
        .map(|args| (intent.tool.clone(), intent.cwd.clone(), args));
    let prepared = prepare_launch(paths, intent, native_args, original_args);
    let (intent, native_args) = match (prepared, &fallback) {
        (Ok(LaunchRoute::Managed(intent, args)), _) => (intent, args),
        (Ok(LaunchRoute::Unmanaged(intent, args)), _) => {
            let binary = install::registered_native(paths, &intent.tool)?;
            return Err(exec_native(
                Command::new(binary)
                    .args(args)
                    .current_dir(&intent.cwd),
            ));
        }
        (Err(error), Some((tool, cwd, args))) if management_unavailable(&error.code) =>
        {
            let error = fallback_notice(paths, tool, error, false);
            return Err(passthrough(paths, tool, cwd, args.clone(), &error));
        }
        (Err(error), _) => return Err(error),
    };
    let acquired = call(
        paths,
        "lease.acquire",
        json!({"requestId":new_id(),"clientInstanceId":new_id(),"intent":intent,"parentCapability":std::env::var("AAM_PARENT_CAPABILITY").ok()}),
    );
    let mut grant: LeaseGrant = match (acquired, &fallback) {
        (Ok(value) , _) => decode(value)?,
        (Err(error), Some((tool, cwd, args))) if management_unavailable(&error.code) => {
            let error = fallback_notice(paths, tool, error, intent.resume_session_id.is_some() && !intent.continue_elsewhere);
            return Err(passthrough(paths, tool, cwd, args.clone(), &error));
        }
        (Err(error), _) => return retry_unparented(&error).unwrap_or(Err(error)),
    };
    let api_grant = grant.api_credit_fallback;
    // API 키 grant는 그 키의 공급자 도구(Claude 키 → claude, OpenAI 키 → codex)에만 쓴다.
    let key_tool = aam_adapters::api_credit::ApiProvider::of(&grant.account.provider).map(|provider| provider.tool());
    let tool_matches = if api_grant {
        grant.account.tool == aam_adapters::api_credit::API_TOOL && key_tool == Some(intent.tool.as_str())
    } else {
        grant.account.tool == intent.tool
    };
    if grant.session.state == "PREPARED"
        && api_grant
        && tool_matches
        && !intent.account_id.as_ref().is_some_and(|id| id != &grant.account.id)
        && !intent.non_interactive
    {
        // API 키는 비대화형 실행에만 쓴다. 서비스가 잘못 배정했어도 키를 넣지 않고 예약을 풀어 준다.
        abort(paths, &grant, "api-credit-interactive-refused");
        return Err(ApiError::new(
            "INVALID_PARAMS",
            "API 키는 비대화형 실행(claude -p, codex exec·codex review)에만 쓸 수 있어요. 실행하지 않았어요.",
        ));
    }
    if grant.session.state == "PREPARED"
        && tool_matches
        && !intent.account_id.as_ref().is_some_and(|id| id != &grant.account.id)
    {
        announce_chosen_account(paths, &intent, &grant);
    }
    if grant.session.state != "PREPARED"
        || !tool_matches
        || intent
            .account_id
            .as_ref()
            .is_some_and(|id| id != &grant.account.id)
    {
        return Err(ApiError::new(
            "INVALID_LEASE",
            "반환된 예약은 이 실행 요청을 시작할 수 있는 상태가 아닙니다.",
        ));
    }
    // 기본 설정에 등록된 MCP 서버를 이 실행에만 덧붙이는 임시 파일. 실행이 끝날 때까지(자기 재실행 포함) 붙들고 있다.
    let mut _shared_mcp = None;
    let prepared = (|| {
        if api_grant {
            return prepare_api_credit(paths, &intent, &grant);
        }
        // 서비스 응답의 binary_path를 그대로 실행하지 않는다. 이 사용자가 `aam integration install`로
        // 기록한 원본 CLI(integration.json)와 같은 실행 파일일 때만 계획을 세우고 identity 확인을 한다.
        let registered = install::registered_for_launch(paths, &intent.tool, grant.account.binary_path.as_mut())?;
        let bound = grant.account.binary_path.as_deref().ok_or_else(|| {
            ApiError::new("BINARY_UNVERIFIED", "이 계정의 확인된 공식 CLI가 없어요.")
        })?;
        if install::native_program(Path::new(bound))? != registered {
            return Err(ApiError::new(
                "IDENTITY_MISMATCH",
                "서비스가 지정한 실행 파일이 이 사용자가 등록한 원본 CLI와 다릅니다. 실행하지 않았습니다.",
            ));
        }
        if intent.continue_elsewhere {
            // 서비스가 확인한 원래 세션(continued_from)의 계정에서 대화 기록만 새 계정 프로필로 옮긴다.
            let snapshot = read_snapshot(paths)?;
            let unknown = || ApiError::new("CONTINUE_UNKNOWN", "이어 갈 원래 대화를 확인하지 못했어요.");
            let original = grant.session.continued_from.as_ref()
                .and_then(|id| snapshot.sessions.iter().find(|session| &session.id == id))
                .ok_or_else(unknown)?;
            let source = snapshot.accounts.iter().find(|account| account.id == original.account_id).ok_or_else(unknown)?;
            let native = grant.session.native_session_id.as_deref().ok_or_else(unknown)?;
            aam_adapters::copy_conversation(source, &grant.account, native)?;
        }
        // 실패해도 실행은 막지 않는다(확장 없이 실행될 뿐 인증 경계는 그대로). 안전 검사는 합친 설정으로 다시 한다.
        if let Err(error) = aam_adapters::share_extensions(&grant.account) {
            eprintln!("aam: {} ({})", error.message, error.code);
        }
        let mut native_intent = intent.clone();
        native_intent.cwd = grant.session.cwd.clone();
        native_intent.resume_session_id = if intent.resume_session_id.is_some() {
            grant.session.native_session_id.clone()
        } else {
            None
        };
        let mut plan = aam_adapters::build_launch_plan(&grant.account, &native_intent)?;
        if intent.tool == "claude" && intent.resume_session_id.is_none() {
            let native_id = grant.session.native_session_id.as_ref().ok_or_else(|| {
                ApiError::new(
                    "SESSION_MAPPING_MISSING",
                    "native 세션 식별자가 준비되지 않았습니다.",
                )
            })?;
            plan.args.extend(["--session-id".into(), native_id.clone()]);
        }
        if arguments::wants_shared_mcp(&intent.tool, &native_args) {
            // 실패해도 실행은 막지 않는다. 서버 정의는 오류에 담지 않는다.
            match aam_adapters::prepare_shared_mcp(&paths.home.join("mcp"), &grant.account, &grant.session.cwd) {
                Ok(Some(file)) => {
                    plan.args.push(file.arg());
                    _shared_mcp = Some(file);
                }
                Ok(None) => {}
                Err(error) => eprintln!("aam: {} ({})", error.message, error.code),
            }
        }
        // 공식 self-exec 계약(같은 PID로 교체)은 Unix exec에서만 지킬 수 있다. Windows는 wrapper를 두지 않고,
        // Claude의 재실행은 같은 Job과 같은 프로필 환경을 물려받는다.
        if intent.tool == "claude" && cfg!(unix) {
            let wrapper = claude_wrapper_value()?;
            if std::env::var_os("CLAUDE_CODE_PROCESS_WRAPPER")
                .is_some_and(|value| value != wrapper.as_str())
            {
                return Err(ApiError::new(
                    "HOST_WRAPPER_CONFLICT",
                    "호스트가 지정한 Claude process wrapper를 자동으로 덮어쓰지 않습니다.",
                ));
            }
            plan.env
                .insert("CLAUDE_CODE_PROCESS_WRAPPER".into(), wrapper);
            plan.env.insert(
                "AAM_CLAUDE_ROOT_SESSION_ID".into(),
                grant.session.id.clone(),
            );
            plan.env.insert(
                "AAM_CLAUDE_ROOT_CAPABILITY".into(),
                grant.capability.clone(),
            );
            plan.env.insert(
                "AAM_CLAUDE_ROOT_ACCOUNT_ID".into(),
                grant.account.id.clone(),
            );
        }
        let program = install::native_program(Path::new(&plan.program))?;
        if program != registered || plan.account.id != grant.account.id {
            return Err(ApiError::new(
                "IDENTITY_MISMATCH",
                "실행 계획이 선택한 계정 또는 등록된 원본 CLI와 일치하지 않습니다.",
            ));
        }
        if intent.tool == "claude" {
            // 실행 중 공식 업데이트로 진입 링크가 바뀌어도 이 세션의 자기 재실행은 시작한 실행 파일로 확인합니다.
            plan.env.insert(
                "AAM_CLAUDE_ROOT_PROGRAM".into(),
                program.to_string_lossy().into_owned(),
            );
        }
        let supervisor = process_identity(std::process::id())?;
        // 최종 native identity를 확인하기 전에는 prompt를 IPC나 native 프로세스에 전달하지 않습니다.
        let evidence = aam_adapters::verify(&grant.account)?;
        if evidence.tier != "preflight-verified"
            || grant.account.identity_key.as_ref() != Some(&evidence.identity_key)
        {
            return Err(ApiError::new(
                "IDENTITY_MISMATCH",
                "실행 직전 확인한 계정이 선택한 계정과 일치하지 않습니다.",
            ));
        }
        Ok((plan, program, supervisor, evidence))
    })();
    let (plan, program, supervisor, evidence) = match prepared {
        Ok(value) => value,
        Err(error) => {
            abort(paths, &grant, "preflight-failed");
            return Err(error);
        }
    };
    let attempt = new_id();
    // 응답 유실 시 절대로 spawn을 재시도하거나 불확실 예약을 환급하지 않습니다.
    let starting = call(
        paths,
        "lease.starting",
        json!({"sessionId":grant.session.id,"capability":grant.capability,"generation":grant.session.generation,"spawnAttemptId":attempt,"supervisor":supervisor,"evidence":evidence}),
    );
    // 서비스가 부모 검증 실패를 명시적으로 돌려준 경우만 예약을 풀고 다시 배정한다(응답 유실은 해당 없음).
    if let Err(error) = &starting {
        if error.code == "PARENT_PROCESS_UNVERIFIED" && unparented.is_some() {
            abort(paths, &grant, "parent-context-stale");
            if let Some(result) = retry_unparented(error) {
                return result;
            }
        }
    }
    let starting: Session = decode(starting?)?;
    if starting.state != "STARTING"
        || starting.id != grant.session.id
        || starting.spawn_attempt_id.as_ref() != Some(&attempt)
    {
        return Err(ApiError::new(
            "INVALID_SPAWN_ACK",
            "서비스가 이 시작 시도를 승인하지 않았습니다. native 실행은 하지 않았습니다.",
        ));
    }
    // cmux가 기록하는 PID는 supervisor가 아니라 exec 후에도 유지되는 실제 native PID입니다.
    // API 크레딧 실행에는 구독 wrapper 문맥(AAM_CLAUDE_ROOT_*)이 없어 cmux 재실행 경로를 쓰지 않는다.
    let mut command = if intent.tool == "claude" && !api_grant && std::env::var_os("CMUX_CLAUDE_PID").is_some() {
        let launcher = std::env::current_exe().map_err(exec_error)?;
        let mut command = Command::new(launcher);
        command.arg("--claude-native-exec").arg(program);
        command
    } else {
        Command::new(program)
    };
    if intent.tool == "claude" && !plan.env.contains_key("CLAUDE_CONFIG_DIR") {
        command.env_remove("CLAUDE_CONFIG_DIR");
    }
    if let Some(chain) = chain.as_mut() {
        chain.record(&grant.account);
    }
    let mut limit_watch = chain.as_ref().map(|_| auto_continue::LimitWatch::new(
        &grant.account, &grant.session.cwd, grant.session.native_session_id.as_deref(),
    ));
    let mut exhausted = None;
    // Codex 비대화형 재개는 `codex exec resume <id> ...` 순서여야 한다. 계획의 `resume <id>`를 exec 뒤로 옮긴다.
    let (plan_args, native_args) = if intent.tool == "codex"
        && intent.resume_session_id.is_some()
        && native_args.first().is_some_and(|arg| arg == "exec")
    {
        (std::iter::once(OsString::from("exec")).chain(plan.args.iter().map(OsString::from)).collect::<Vec<_>>(), native_args[1..].to_vec())
    } else {
        (plan.args.iter().map(OsString::from).collect(), native_args)
    };
    command
        .args(plan_args)
        .args(native_args)
        .envs(plan.env)
        .env("AAM_PARENT_SESSION_ID", &grant.session.id)
        .env("AAM_PARENT_CAPABILITY", &grant.capability)
        .current_dir(&grant.session.cwd);
    let mut heartbeat = None;
    let mut watch = None;
    let watch_codex = intent.tool == "codex" && grant.session.native_session_id.is_none();
    let result = supervisor::supervise_watched(command, |identity| {
        if let (true, Some(identity)) = (watch_codex, identity) {
            watch = Some(WriterWatch::start(identity.clone()));
        }
        if identity.is_none() {
            eprintln!("aam: 시작 시각을 확인하지 못했어요. 작업은 그대로 두고, 계정 사용 상태는 불확실로 남겨요.");
        }
        heartbeat = Some(Heartbeat::start(
            paths.clone(),
            grant.clone(),
            attempt.clone(),
            identity.cloned(),
        ));
    }, |identity| {
        exhausted = limit_watch.as_mut().and_then(|watch| watch.poll(identity));
        exhausted.is_some()
    }, supervisor::StopTiming::default());
    if let Some(heartbeat) = heartbeat {
        heartbeat.stop();
    }
    match result {
        Ok(outcome) => {
            let status = outcome.status;
            // 관측 가능한 로컬 자식만 확인합니다. 숨은 원격 daemon 소멸은 보장하지 않습니다.
            let reason = if outcome
                .background_processes
                .as_ref()
                .is_some_and(Vec::is_empty)
            {
                "native-exit-foreground-confirmed"
            } else {
                "native-exit-background-unverified"
            };
            #[cfg(unix)]
            let code = status.code().or_else(|| {
                use std::os::unix::process::ExitStatusExt;
                status.signal().map(|s| 128 + s)
            });
            #[cfg(windows)]
            let code = status.code();
            // Codex는 시작 때 대화 ID를 정할 수 없어 끝난 뒤 이 계정 프로필에서 찾는다(정확히 하나일 때만).
            let written = watch.take().map(WriterWatch::finish).unwrap_or_default();
            let discovered = exhausted.as_ref().map(|event| event.native_id.clone()).or_else(|| {
                (grant.account.tool == "codex" && grant.session.native_session_id.is_none())
                    .then(|| aam_adapters::codex_session_from(&grant.account, &grant.session.cwd, &written))
                    .flatten()
            });
            let tree_confirmed = outcome.background_processes.as_ref().is_some_and(Vec::is_empty);
            if grant.api_credit_fallback {
                // 키로 나간 요청의 정확한 사용량은 읽지 않는다(stdout을 가로채지 않는다). 미확인 실행으로만 센다.
                // OpenAI 키는 미확인 실행이 하나라도 있으면 이번 달 더는 쓰지 않는다(서비스 판정). 실패해도 다른 키·계정으로 재시도하지 않는다.
                let model = if intent.model.is_empty() { NATIVE_DEFAULT_MODEL } else { intent.model.as_str() };
                if lifecycle_call(paths, "apiCredit.record", json!({"sessionId":grant.session.id,"capability":grant.capability,"accountId":grant.account.id,"model":model,"usage":null})).is_err() {
                    eprintln!("aam: API 키 사용을 기록하지 못했어요. 이 실행은 월 누적액에 반영되지 않았을 수 있어요.");
                }
            }
            let released = lifecycle_call(paths, "lease.release", json!({"sessionId":grant.session.id,"capability":grant.capability,"exitCode":code,"reason":reason,"sessionPersisted":session_persisted,"backgroundProcesses":outcome.background_processes,"nativeSessionId":discovered}))
                .and_then(decode::<Session>);
            if released.is_err() {
                eprintln!("{}", release_failed_notice(&grant.session.id));
            }
            if let Some(current) = chain.as_ref() {
                let facts = handoff::Facts {
                    exhausted: exhausted.as_ref().map(|event| event.native_id.as_str()),
                    stopped: outcome.stopped,
                    interrupted: outcome.interrupted,
                    tree_confirmed,
                    released_state: released.as_ref().ok().map(|session| session.state.as_str()),
                    recorded_native: released.as_ref().ok().and_then(|session| session.native_session_id.as_deref()),
                    known_native: grant.session.native_session_id.as_deref(),
                    hops: current.hops(),
                };
                match handoff::verdict(&facts) {
                    handoff::Verdict::Continue => {
                        let next = next_handoff(paths, &grant, current).map_err(handoff::failed_midway)?;
                        *chain = chain.take().map(handoff::Chain::advanced);
                        return Ok(RunStep::Continue(next));
                    }
                    handoff::Verdict::Stop(error) => return Err(error),
                    handoff::Verdict::Declined => {}
                }
            }
            Ok(RunStep::Finished(status))
        }
        Err(failure) => {
            if let Some(watch) = watch.take() {
                watch.finish();
            }
            if !failure.spawned {
                abort(paths, &grant, "spawn-failed");
            }
            Err(failure.error)
        }
    }
}

/// API 키 실행 계획(키는 인수로 받는다). Keychain·파일시스템·서비스를 건드리지 않아 단위 시험이 된다.
/// 사용자 환경·설정 검사는 호출자가 부모 환경에 대해 먼저 한다. Claude 키는 `claude -p`, OpenAI 키는 `codex exec`·`codex review`에만 쓴다.
fn api_credit_plan(
    account: &Account,
    intent: &LaunchIntent,
    cwd: &str,
    native_session_id: Option<&str>,
    registered: &Path,
    key: &str,
) -> Result<(aam_protocol::LaunchPlan, aam_protocol::IdentityEvidence), ApiError> {
    let provider = aam_adapters::api_credit::ApiProvider::of(&account.provider);
    if account.tool != aam_adapters::api_credit::API_TOOL || provider.is_none_or(|provider| provider.tool() != intent.tool) || !intent.non_interactive {
        return Err(ApiError::new(
            "INVALID_PARAMS",
            "API 키는 비대화형 실행(claude -p, codex exec·codex review)에만 쓸 수 있어요. 실행하지 않았어요.",
        ));
    }
    let mut native_intent = intent.clone();
    native_intent.cwd = cwd.to_owned();
    native_intent.resume_session_id = intent
        .resume_session_id
        .as_ref()
        .and_then(|_| native_session_id.map(str::to_owned));
    let (mut plan, evidence) = aam_adapters::build_api_credit_plan(account, &native_intent, registered, key)?;
    // `--session-id`는 Claude에만 있다. Codex는 시작 때 대화 ID를 정하지 않는다.
    if intent.tool == "claude" && intent.resume_session_id.is_none() {
        if let Some(native_id) = native_session_id {
            plan.args.extend(["--session-id".into(), native_id.to_owned()]);
        }
    }
    Ok((plan, evidence))
}

/// 키 계정 grant의 실행 준비. 구독 프로필·identity probe는 쓰지 않고 키 지문으로 확인한다.
/// 사용자 환경의 인증 재정의(`ANTHROPIC_API_KEY`·`OPENAI_API_KEY`·`CODEX_API_KEY` 등)와 기본 프로필 설정은 키를 읽기 전에 부모 환경에 대해 검사한다.
/// 충돌이 있으면 고치지 않고 `AUTH_OVERRIDE_CONFLICT`로 멈춘다. Codex 키는 `CODEX_API_KEY`로 이 자식 프로세스에만 넣고 `~/.codex/auth.json`은 읽지도 바꾸지도 않는다.
fn prepare_api_credit(
    paths: &Paths,
    intent: &LaunchIntent,
    grant: &LeaseGrant,
) -> Result<(aam_protocol::LaunchPlan, PathBuf, ProcessIdentity, aam_protocol::IdentityEvidence), ApiError> {
    let provider = aam_adapters::api_credit::ApiProvider::of(&grant.account.provider)
        .filter(|provider| provider.tool() == intent.tool)
        .ok_or_else(|| ApiError::new("ACCOUNT_MISMATCH", "이 API 키는 이 도구에 쓸 수 없어요. 실행하지 않았어요."))?;
    let registered = install::registered_native(paths, provider.tool())?;
    let home = aam_protocol::user_home()
        .ok_or_else(|| ApiError::new("HOME_MISSING", "원본 CLI의 기본 프로필 위치를 확인하지 못했어요."))?;
    let profile = match provider {
        aam_adapters::api_credit::ApiProvider::Anthropic => home.join(".claude"),
        // 사용자가 CODEX_HOME을 지정했으면 그 폴더가 이 실행의 프로필이다(check_inherited_profile이 같은 값으로 확인한다).
        aam_adapters::api_credit::ApiProvider::OpenAi => std::env::var_os("CODEX_HOME").filter(|value| !value.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".codex")),
    };
    // 부모 환경의 인증·엔드포인트 재정의가 있으면 키를 읽기 전에 멈춘다(자식 환경에서 지우고 진행하지 않는다).
    aam_adapters::check_api_credit_env(provider)?;
    aam_adapters::check_api_credit_context(provider, &profile, Path::new(&grant.session.cwd))?;
    let key = aam_adapters::api_credit::load_key(&grant.account.id)?.ok_or_else(|| {
        ApiError::new("API_KEY_MISSING", "등록한 API 키를 시스템 보안 저장소에서 찾지 못했어요. 키를 다시 등록해 주세요.")
    })?;
    let (plan, evidence) = api_credit_plan(
        &grant.account,
        intent,
        &grant.session.cwd,
        grant.session.native_session_id.as_deref(),
        &registered,
        &key,
    )?;
    let program = install::native_program(Path::new(&plan.program))?;
    if program != registered || plan.account.id != grant.account.id {
        return Err(ApiError::new(
            "IDENTITY_MISMATCH",
            "실행 계획이 선택한 계정 또는 등록된 원본 CLI와 일치하지 않습니다.",
        ));
    }
    let supervisor = process_identity(std::process::id())?;
    Ok((plan, program, supervisor, evidence))
}

fn next_handoff(paths: &Paths, grant: &LeaseGrant, chain: &handoff::Chain) -> Result<LaunchIntent, ApiError> {
    let mut next = LaunchIntent {
        tool: grant.account.tool.clone(),
        model: grant.session.model.clone(),
        cwd: grant.session.cwd.clone(),
        resume_session_id: Some(grant.session.id.clone()),
        continue_elsewhere: true,
        ..LaunchIntent::default()
    };
    let decision = decode(call(paths, "route.explain", json!({"intent":next}))?)?;
    let snapshot = read_snapshot(paths)?;
    let target = handoff::choose_target(&decision, &snapshot.accounts, chain).ok_or_else(handoff::no_account_error)?;
    next.account_id = Some(target);
    eprintln!("\naam: 사용량 한도를 확인했어요. 기존 실행 종료를 확인했고, 다른 계정에서 같은 대화를 다시 열어요.");
    Ok(next)
}

fn fresh_snapshot(paths: &Paths) -> Result<Snapshot, ApiError> {
    call(paths, "quota.refresh", json!({"force":true}))?;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = read_snapshot(paths)?;
        if !snapshot.refreshing || std::time::Instant::now() >= deadline {
            return Ok(snapshot);
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// 한도 소진 뒤 같은 대화를 다른 계정에서 이어 연다(`aam continue`). `session`이 없으면 현재 폴더의 마지막 관리 대화
/// (`tool`이 없으면 Claude·Codex 중 더 최근 것).
/// 최신 사용량으로 고르도록 조회를 한 번 요청하고 끝날 때까지 잠시(최대 30초) 기다린다.
pub fn continue_elsewhere(paths: &Paths, tool: Option<String>, session: Option<String>, account: Option<String>, native_args: Vec<OsString>) -> Result<ExitStatus, ApiError> {
    let mut intent = LaunchIntent {
        tool: tool.clone().unwrap_or_else(|| "claude".into()),
        model: NATIVE_DEFAULT_MODEL.into(),
        cwd: current_cwd()?,
        account_id: None,
        parent_session_id: None,
        resume_session_id: None,
        native_session_id: None,
        adopted: false,
        continue_elsewhere: false,
        non_interactive: false,
    };
    let snapshot = fresh_snapshot(paths)?;
    let original = match session {
        Some(id) => id,
        None => {
            let tools: Vec<String> = tool.map_or_else(|| vec!["claude".into(), "codex".into()], |tool| vec![tool]);
            let mut found: Vec<&Session> = Vec::new();
            let mut last_error = None;
            for tool in &tools {
                let probe = LaunchIntent { tool: tool.clone(), ..intent.clone() };
                match select_continue(&snapshot.sessions, &probe) {
                    Ok(session) => found.push(session),
                    Err(error) => last_error = Some(error),
                }
            }
            let latest = found.into_iter().max_by_key(|session| session.started_at).ok_or_else(|| {
                last_error.unwrap_or_else(|| ApiError::new("SESSION_NOT_FOUND", "이어 갈 대화를 찾지 못했어요."))
            })?;
            intent.tool = latest.tool.clone();
            latest.id.clone()
        }
    };
    run_inner(paths, LaunchIntent { account_id: account, resume_session_id: Some(original), continue_elsewhere: true, ..intent }, native_args, None)
}

/// 원본 CLI로 넘긴다. Unix는 같은 PID로 교체하고, Windows는 교체가 없으므로 같은 콘솔에서 실행해 끝날 때까지
/// 기다린 뒤 그 종료 코드로 끝낸다(관리 세션이 아닌 원본 실행이라 lease를 만들지 않는다).
fn exec_native(command: &mut Command) -> ApiError {
    #[cfg(unix)]
    {
        exec_error(command.exec())
    }
    #[cfg(windows)]
    {
        match command.status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(error) => exec_error(error),
        }
    }
}

fn exec_error(_: std::io::Error) -> ApiError {
    ApiError::new(
        "NATIVE_EXEC_FAILED",
        "검증된 native 실행 파일로 프로세스를 교체하지 못했습니다.",
    )
}

fn claude_wrapper_value() -> Result<String, ApiError> {
    let executable = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|_| {
            ApiError::new(
                "BINARY_UNVERIFIED",
                "현재 launcher의 절대 경로를 확인하지 못했습니다.",
            )
        })?;
    Ok(json!([executable, "--claude-process-wrapper"]).to_string())
}

/// 공식 self-exec 계약: argv/env를 재구성하지 않고 같은 PID에서 실행하며 추가 lease를 얻지 않습니다.
pub fn claude_process_wrapper(paths: &Paths, args: &[OsString]) -> Result<(), ApiError> {
    claude_exec(paths, args, false)
}

pub fn claude_native_exec(paths: &Paths, args: &[OsString]) -> Result<(), ApiError> {
    claude_exec(paths, args, true)
}

/// 자식 실행 파일은 계정의 현재 진입 경로 대상이거나 이 세션이 시작한 실행 파일이어야 합니다.
fn child_binary_allowed(binary: &Path, bound: Option<&Path>, root: Option<&Path>) -> bool {
    bound == Some(binary) || root == Some(binary)
}

fn claude_exec(paths: &Paths, args: &[OsString], root_spawn: bool) -> Result<(), ApiError> {
    let started = std::time::Instant::now();
    let required = |key| {
        std::env::var(key)
            .ok()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                ApiError::new(
                    "CHILD_CONTEXT_MISSING",
                    "원래 관리 Claude 실행의 승인 정보가 없습니다.",
                )
            })
    };
    let session_id = required("AAM_CLAUDE_ROOT_SESSION_ID")?;
    let capability = required("AAM_CLAUDE_ROOT_CAPABILITY")?;
    let account_id = required("AAM_CLAUDE_ROOT_ACCOUNT_ID")?;
    if required("CLAUDE_CODE_PROCESS_WRAPPER")? != claude_wrapper_value()? {
        return Err(ApiError::new(
            "CHILD_WRAPPER_MISMATCH",
            "상속된 Claude 실행 wrapper가 현재 launcher와 다릅니다.",
        ));
    }
    let requested = args.first().ok_or_else(|| {
        ApiError::new(
            "CHILD_BINARY_MISSING",
            "공식 Claude self-exec 명령이 없습니다.",
        )
    })?;
    let binary = install::native_program(Path::new(requested))?;
    #[derive(serde::Deserialize)]
    struct ChildGrant {
        session: Session,
        account: Account,
    }
    let grant: ChildGrant = decode(bounded_call(
        paths,
        "lease.validate-child",
        json!({"sessionId":session_id,"capability":capability,"accountId":account_id,"process":process_identity(std::process::id())?,"rootSpawn":root_spawn}),
        Duration::from_millis(1200),
    )?)?;
    // 서비스 응답이 아니라 이 사용자가 등록한 원본 CLI(integration.json)에 고정한다. 세션 도중 공식
    // 업데이트로 진입 링크가 새 버전을 가리켜도, 같은 설치 폴더 안의 시작 당시 실행 파일(자기 재실행)은 허용한다.
    let registered = install::registered_native(paths, "claude")?;
    let root = std::env::var_os("AAM_CLAUDE_ROOT_PROGRAM")
        .and_then(|path| install::native_program(Path::new(&path)).ok())
        .filter(|path| path.parent() == registered.parent());
    if grant.session.id != session_id
        || grant.session.account_id != account_id
        || grant.account.id != account_id
        || grant.account.tool != "claude"
        || !child_binary_allowed(&binary, Some(&registered), root.as_deref())
    {
        return Err(ApiError::new(
            "CHILD_IDENTITY_MISMATCH",
            "자식 실행이 원래 Claude 계정·바이너리와 다릅니다.",
        ));
    }
    let profile =
        grant.account.profile_path.as_deref().ok_or_else(|| {
            ApiError::new("PROFILE_UNBOUND", "원래 Claude 프로필이 연결돼 있지 않아요.")
        })?;
    let inherited = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| aam_protocol::user_home().map(|home| home.join(".claude")));
    if inherited
        .and_then(|path| path.canonicalize().ok())
        .as_deref()
        != Some(Path::new(profile))
    {
        return Err(ApiError::new(
            "CHILD_PROFILE_MISMATCH",
            "자식 실행의 Claude 프로필이 원래 계정과 다릅니다.",
        ));
    }
    if started.elapsed() >= Duration::from_millis(2500) {
        return Err(ApiError::new(
            "CHILD_VALIDATION_TIMEOUT",
            "공식 self-exec 시간 안에 원래 예약을 확인하지 못했습니다.",
        ));
    }
    // 공식 내부 인증 환경변수도 그대로 유지합니다. 갱신·로그인 자체를 이 wrapper가 통제한다고 주장하지 않습니다.
    #[cfg(windows)]
    {
        let _ = (binary, requested, root_spawn);
        return Err(ApiError::new(
            "PLATFORM_UNSUPPORTED",
            "Windows에서는 Claude self-exec wrapper를 지원하지 않습니다.",
        ));
    }
    #[cfg(unix)]
    {
        let mut command = Command::new(binary);
        command.arg0(requested).args(&args[1..]);
        if root_spawn {
            command.env("CMUX_CLAUDE_PID", std::process::id().to_string());
        }
        Err(exec_error(command.exec()))
    }
}

pub fn account_login(
    paths: &Paths,
    tool: &str,
    label: &str,
    settings_digest: Option<&str>,
) -> Result<ExitStatus, ApiError> {
    if !cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return Err(ApiError::new(
            "UNSUPPORTED_PLATFORM",
            "native 계정 등록은 현재 macOS·Linux·Windows만 지원합니다.",
        ));
    }
    // 계정 생성 전에 서비스 접근부터 확인하며 기존 로그인 파일을 복제하지 않습니다.
    read_snapshot(paths)?;
    let settings = settings_digest
        .map(|digest| aam_adapters::prepare_settings_import(tool, digest))
        .transpose()?;
    let plan = aam_adapters::enrollment_plan(paths, tool, label)?;
    if let Some(settings) = settings {
        aam_adapters::apply_settings_import(Path::new(&plan.profile_path), settings)?;
    } else {
        eprintln!("aam: 새 프로필의 기본 설정으로 시작해요. 기존 권한, MCP, skills, plugins, 로그인 파일은 복사하지 않아요.");
    }
    let program = install::native_program(Path::new(&plan.program))?;
    let mut command = Command::new(program);
    command.args(&plan.args).envs(&plan.env);
    let status = supervisor::supervise(command, |_| {})
        .map_err(|failure| failure.error)?
        .status;
    if status.success() {
        let account: Account = decode(call(
            paths,
            "account.register",
            json!({"tool":plan.tool,"label":plan.label,"profilePath":plan.profile_path}),
        )?)?;
        eprintln!(
            "aam: native 로그인 후 계정 등록을 완료했습니다. 상태: {} / {}",
            account.auth_status, account.verification
        );
        announce_integration(paths, &plan.tool);
    }
    Ok(status)
}

/// 이미 등록된 프로필에서 공식 로그인을 다시 연다. 새 프로필을 만들거나 자격 증명을 복사하지 않는다.
pub fn account_relogin(paths: &Paths, tool: &str, account_id: &str) -> Result<ExitStatus, ApiError> {
    if !cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return Err(ApiError::new(
            "UNSUPPORTED_PLATFORM",
            "native 계정 등록은 현재 macOS·Linux·Windows만 지원합니다.",
        ));
    }
    if account_id.is_empty()
        || account_id.len() > 128
        || !account_id.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        return Err(ApiError::new("INVALID_PARAMS", "다시 로그인할 계정을 확인하지 못했어요."));
    }
    let snapshot = read_snapshot(paths)?;
    let account = snapshot.accounts.iter().find(|account| account.id == account_id && account.tool == tool)
        .ok_or_else(|| ApiError::new("ACCOUNT_NOT_FOUND", "다시 로그인할 계정을 찾지 못했어요."))?;
    let profile = account.profile_path.clone().ok_or_else(|| {
        ApiError::new("PROFILE_UNBOUND", "이 계정에 연결된 프로필이 없어 다시 로그인할 수 없어요.")
    })?;
    let label = {
        let trimmed = account.label.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            "계정".to_owned()
        } else if trimmed.chars().count() > 120 {
            trimmed.chars().take(80).collect()
        } else {
            trimmed.to_owned()
        }
    };
    let plan = aam_adapters::relogin_plan(paths, tool, &label, Path::new(&profile))?;
    eprintln!("aam: 기존 프로필에서 공식 로그인을 다시 열어요. 설정과 로그인 정보는 복사하지 않아요.");
    let program = install::native_program(Path::new(&plan.program))?;
    let mut command = Command::new(program);
    command.args(&plan.args).envs(&plan.env);
    let status = supervisor::supervise(command, |_| {}).map_err(|failure| failure.error)?.status;
    if status.success() {
        let account: Account = decode(call(
            paths,
            "account.register",
            json!({"tool":plan.tool,"label":plan.label,"profilePath":plan.profile_path}),
        )?)?;
        eprintln!(
            "aam: native 로그인 후 계정 등록을 완료했습니다. 상태: {} / {}",
            account.auth_status, account.verification
        );
        announce_integration(paths, &plan.tool);
    }
    Ok(status)
}

/// 사용자가 이미 연결을 설치했다면(integration.json 있음) 새 계정으로 실행 가능해진 도구의 shim을 더한다.
/// 설치 스크립트는 계정이 없을 때 연결을 설치하므로, 이게 없으면 첫 로그인 뒤에도 `claude`가 원본으로 실행된다.
/// 연결을 설치한 적이 없으면 아무것도 바꾸지 않는다.
pub fn extend_integration(paths: &Paths, tool: &str) -> Result<bool, ApiError> {
    if !paths.home.join("integration.json").is_file() || install::shim_installed(paths, tool)? {
        return Ok(false);
    }
    // 서비스가 막 시작해 도구 탐지가 끝나지 않았으면 설치 판단이 틀린다. 조회가 끝날 때까지 잠깐 기다린다.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while read_snapshot(paths).is_ok_and(|snapshot| snapshot.refreshing) && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(300));
    }
    install::integration_install(paths)?;
    install::shim_installed(paths, tool)
}

fn announce_integration(paths: &Paths, tool: &str) {
    match extend_integration(paths, tool) {
        Ok(true) => eprintln!("aam: 새 터미널의 `{tool}` 명령이 이제 Ojak으로 연결돼요."),
        Ok(false) => {}
        Err(error) => eprintln!("aam: `{tool}` 연결을 추가하지 못했어요. 앱의 연결 화면에서 다시 설치해 주세요. ({})", error.code),
    }
}

pub fn current_cwd() -> Result<String, ApiError> {
    std::env::current_dir()
        .ok()
        .and_then(|p: PathBuf| p.into_os_string().into_string().ok())
        .ok_or_else(|| ApiError::new("INVALID_CWD", "현재 작업 폴더를 확인할 수 없습니다."))
}

/// 터미널에 계정 이름을 알릴 때, 기본 배정이 아니면 이유를 한 줄에 붙인다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchNotice {
    Default,
    Pinned,
    QuotaSwitch,
    PinFallback,
    /// 구독 한도가 남은 계정이 없어 Codex 크레딧으로 배정했다.
    Credits,
    /// 구독 한도가 남은 계정이 없어 Claude 추가 사용량(API 요금)으로 배정했다.
    ExtraUsage,
    /// 구독 한도가 남은 계정이 없어 등록한 Claude API 키(월 API 크레딧)로 실행한다.
    ApiCredit,
    /// 구독 한도가 남은 계정이 없어 등록한 OpenAI API 키로 `codex exec`·`codex review`를 실행한다. 실제 요금이 청구된다.
    OpenAiApi,
}

/// 앱이 보여주는 계정 이름. 가림이 켜져 있으면 이메일을 넣지 않는다.
fn display_account_label(label: &str, email: Option<&str>, masked: bool) -> String {
    let mut name = label.trim().to_owned();
    if !masked {
        if let Some(email) = email.map(str::trim).filter(|email| !email.is_empty()) {
            if !name.contains(email) {
                name = if name.is_empty() { email.to_owned() } else { format!("{name} · {email}") };
            }
        }
        return if name.is_empty() { "계정".into() } else { name };
    }
    if let Some(email) = email.map(str::trim).filter(|email| !email.is_empty()) {
        name = name.replace(email, "이메일 숨김");
    }
    let name = mask_email_tokens(&name);
    let name = name.trim().trim_matches(['·', ' ']).trim();
    if name.is_empty() { "계정".into() } else { name.to_owned() }
}

fn mask_email_tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        if let Some(end) = email_span(&chars, index) {
            out.push_str("이메일 숨김");
            index = end;
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

fn email_span(chars: &[char], start: usize) -> Option<usize> {
    let at = chars[start..].iter().position(|ch| *ch == '@')?;
    if at == 0 || chars[start..start + at].iter().any(|ch| !is_email_local(*ch)) {
        return None;
    }
    let domain = start + at + 1;
    if domain >= chars.len() {
        return None;
    }
    let mut end = domain;
    while end < chars.len() && is_email_domain(chars[end]) {
        end += 1;
    }
    let last_dot = (domain..end).rev().find(|index| chars[*index] == '.')?;
    if last_dot == domain || last_dot + 1 == end {
        return None;
    }
    if chars[last_dot + 1..end].iter().any(|ch| !ch.is_ascii_alphanumeric() && *ch != '_' && *ch != '-') {
        return None;
    }
    Some(end)
}

fn is_email_local(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '+' | '-')
}

fn is_email_domain(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')
}

fn launch_announcement(label: &str, email: Option<&str>, masked: bool, notice: LaunchNotice) -> String {
    let name = display_account_label(label, email, masked);
    let why = match notice {
        LaunchNotice::Default => "",
        LaunchNotice::Pinned => " 고정된 계정이에요.",
        LaunchNotice::QuotaSwitch => " 다른 계정 한도 소진으로 전환했어요.",
        LaunchNotice::PinFallback => " 직접 고른 계정을 쓸 수 없어 바꿨어요.",
        LaunchNotice::Credits => " 구독 한도를 다 써서 크레딧을 쓰고 있어요. 과금될 수 있어요.",
        LaunchNotice::ExtraUsage => " 구독 한도를 다 써서 추가 사용량(API 요금)을 쓰고 있어요. 과금될 수 있어요.",
        LaunchNotice::ApiCredit => " Claude 구독 한도를 모두 써서 등록한 API 키(월 API 크레딧)로 실행해요. Console의 auto-reload가 꺼져 있어야 추가 과금이 없어요.",
        LaunchNotice::OpenAiApi => " Codex 구독 한도를 모두 써서 등록한 OpenAI API 키로 실행해요. OpenAI API 사용은 포함 크레딧 없이 실제 요금이 청구돼요.",
    };
    format!("aam: {name} 계정으로 실행해요.{why}")
}

fn user_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::io::stderr().is_terminal()
}

fn privacy_masked(paths: &Paths) -> bool {
    let Ok(bytes) = std::fs::read(paths.home.join("ui-settings.json")) else {
        return true;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return true;
    };
    value.get("privacy").and_then(serde_json::Value::as_str) != Some("visible")
}

fn announce_chosen_account(paths: &Paths, intent: &LaunchIntent, grant: &LeaseGrant) {
    // 과금 경로가 바뀌는 안내는 stdout이 파이프여도 stderr가 터미널이면 보여 준다(stdout을 건드리지 않는다).
    let api_notice = grant.api_credit_fallback && {
        use std::io::IsTerminal;
        std::io::stderr().is_terminal()
    };
    if !user_terminal() && !api_notice {
        return;
    }
    let notice = if grant.api_credit_fallback && grant.account.provider == "openai" {
        LaunchNotice::OpenAiApi
    } else if grant.api_credit_fallback {
        LaunchNotice::ApiCredit
    } else if grant.credits_fallback {
        LaunchNotice::Credits
    } else if grant.extra_usage_fallback {
        LaunchNotice::ExtraUsage
    } else if intent.continue_elsewhere {
        LaunchNotice::QuotaSwitch
    } else if grant.pin_unavailable {
        LaunchNotice::PinFallback
    } else if intent.account_id.is_some() {
        LaunchNotice::Pinned
    } else if read_snapshot(paths).ok().is_some_and(|snapshot| switched_for_quota(&snapshot, &grant.account)) {
        LaunchNotice::QuotaSwitch
    } else {
        LaunchNotice::Default
    };
    eprintln!(
        "{}",
        launch_announcement(&grant.account.label, grant.account.email.as_deref(), privacy_masked(paths), notice)
    );
}

fn switched_for_quota(snapshot: &Snapshot, selected: &Account) -> bool {
    let same: Vec<_> = snapshot.accounts.iter().filter(|account| account.tool == selected.tool && account.enabled).collect();
    let rank = |id: &str| snapshot.policy.account_priority.iter().position(|item| item == id).unwrap_or(usize::MAX);
    let Some(first) = same.iter().min_by_key(|account| rank(&account.id)) else {
        return false;
    };
    first.id != selected.id && quota_exhausted(first)
}

fn quota_exhausted(account: &Account) -> bool {
    account.buckets.iter().any(|bucket| bucket.status == "exhausted" || bucket.used_percent.unwrap_or(0.0) >= 100.0)
        && !account.buckets.iter().any(|bucket| bucket.status == "known" && bucket.used_percent.unwrap_or(100.0) < 100.0)
}

fn all_quota_exhausted(snapshot: &Snapshot, tool: &str) -> bool {
    let accounts: Vec<_> = snapshot.accounts.iter().filter(|account| account.tool == tool && account.enabled).collect();
    !accounts.is_empty() && accounts.iter().all(|account| quota_exhausted(account))
}

fn earliest_reset_phrase(snapshot: &Snapshot, tool: &str) -> Option<String> {
    let now = now_ms();
    let reset = snapshot.accounts.iter().filter(|account| account.tool == tool).flat_map(|account| account.buckets.iter()).filter_map(|bucket| bucket.resets_at).filter(|reset| *reset > now).min()?;
    let minutes = (reset - now) / 60_000;
    Some(if minutes < 60 {
        format!("{minutes}분 뒤")
    } else if minutes < 60 * 48 {
        format!("{}시간 뒤", minutes / 60)
    } else {
        format!("{}일 뒤", minutes / (60 * 24))
    })
}

fn default_profile_label(snapshot: &Snapshot, tool: &str, masked: bool) -> String {
    let folder = match tool {
        "claude" => ".claude",
        "codex" => ".codex",
        _ => return "공식 CLI 기본 프로필".into(),
    };
    let Some(home) = aam_protocol::user_home() else {
        return "공식 CLI 기본 프로필".into();
    };
    let profile = home.join(folder);
    let canonical = profile.canonicalize().ok();
    let Some(account) = snapshot.accounts.iter().find(|account| {
        account.tool == tool && account.profile_path.as_deref().is_some_and(|path| {
            canonical.as_ref().is_some_and(|resolved| Path::new(path) == resolved.as_path()) || Path::new(path) == profile
        })
    }) else {
        return "공식 CLI 기본 프로필".into();
    };
    display_account_label(&account.label, account.email.as_deref(), masked)
}

fn exhausted_fallback_line(tool: &str, earliest_reset: Option<&str>, original_account: &str) -> String {
    let until = match earliest_reset {
        Some(reset) => format!("가장 빠른 리셋은 {reset}예요."),
        None => "리셋 시각은 아직 몰라요.".into(),
    };
    format!("Ojak 계정이 모두 한도를 다 썼어요. {until} 원래 {tool}은 {original_account} 계정을 써요. 자세한 내용은 aam explain --tool {tool}에서 확인해 주세요.")
}

/// 서비스가 계정을 못 고른 이유가 동시 대화 수 제한(`CAPACITY_RESERVED`)인지. 코드가 그 이유이거나, 제외 사유 목록에 들어 있다.
fn capacity_reserved(error: &ApiError) -> bool {
    error.code == "CAPACITY_RESERVED"
        || error.message.split_once("제외 사유:").is_some_and(|(_, rest)| {
            rest.split(')').next().unwrap_or("").split(',').any(|code| code.trim() == "CAPACITY_RESERVED")
        })
}

fn capacity_fallback_line(tool: &str, original_account: &str) -> String {
    format!("동시에 쓸 수 있는 대화 수가 가득 찬 Ojak 계정이 있어서 계정을 배정하지 못했어요. 끝난 대화가 자리를 잡고 있다면 aam status에서 그 대화 ID를 찾아 aam session release <대화 ID>로 풀 수 있어요. 원래 {tool}은 {original_account} 계정을 써요. 자세한 내용은 aam explain --tool {tool}에서 확인해 주세요.")
}

fn pinned_exhausted_fallback_line(tool: &str, original_account: &str) -> String {
    format!("이 대화를 처음 연 계정이 한도를 다 썼어요. 같은 대화는 그 계정에서만 다시 열 수 있어요. 한도가 풀릴 때까지 기다리거나, aam continue로 다른 계정에서 이어 갈 수 있어요. 원래 {tool}은 {original_account} 계정을 써요.")
}

fn fallback_rewrites(error: &ApiError) -> bool {
    error.message.contains("배정 설명")
        || capacity_reserved(error)
        || matches!(error.code.as_str(), "NO_ELIGIBLE_ACCOUNT" | "QUOTA_EXHAUSTED")
}

/// 원본 통과 안내 문장. 오류 코드와 통과 판단은 바꾸지 않고 사용자에게 보이는 이유만 고른다.
fn fallback_message(tool: &str, error: &ApiError, pinned_resume: bool, snapshot_exhausted: bool, earliest_reset: Option<&str>, original: &str) -> String {
    if capacity_reserved(error) {
        capacity_fallback_line(tool, original)
    } else if pinned_resume && error.code == "QUOTA_EXHAUSTED" {
        pinned_exhausted_fallback_line(tool, original)
    } else if error.code == "QUOTA_EXHAUSTED" || snapshot_exhausted {
        exhausted_fallback_line(tool, earliest_reset, original)
    } else {
        format!("쓸 수 있는 Ojak 계정이 없어요. 원래 {tool}은 {original} 계정을 써요. 자세한 내용은 aam explain --tool {tool}에서 확인해 주세요.")
    }
}

/// `pinned_resume`: 이어 여는 대화가 처음 쓴 계정에 묶여 있다(다른 계정으로 옮기는 `aam continue`가 아니다).
fn fallback_notice(paths: &Paths, tool: &str, mut error: ApiError, pinned_resume: bool) -> ApiError {
    if !fallback_rewrites(&error) {
        return error;
    }
    let snapshot = read_snapshot(paths).ok();
    let masked = privacy_masked(paths);
    let original = snapshot.as_ref().map(|snapshot| default_profile_label(snapshot, tool, masked)).unwrap_or_else(|| "공식 CLI 기본 프로필".into());
    let snapshot_exhausted = snapshot.as_ref().is_some_and(|snapshot| all_quota_exhausted(snapshot, tool));
    let reset = snapshot.as_ref().and_then(|snapshot| earliest_reset_phrase(snapshot, tool));
    error.message = fallback_message(tool, &error, pinned_resume, snapshot_exhausted, reset.as_deref(), &original);
    error
}

#[cfg(test)]
mod bridge_tests {
    use super::*;

    #[test]
    fn orca_injected_claude_profile_only_when_marked() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| pairs.iter().find(|(k, _)| *k == key).map(|(_, v)| OsString::from(*v))
        };
        // Orca가 넣은 값: 지운다.
        assert_eq!(orca_injected_claude_profile(env(&[("CLAUDE_CONFIG_DIR", "C:\\orca\\p\\home"), ("ORCA_CLAUDE_INJECTED_CONFIG_DIR", "C:\\orca\\p\\home")])), Some(None));
        // Orca가 사용자 값을 대체했으면 사용자 값으로 되돌린다.
        assert_eq!(
            orca_injected_claude_profile(env(&[("CLAUDE_CONFIG_DIR", "/o"), ("ORCA_CLAUDE_INJECTED_CONFIG_DIR", "/o"), ("ORCA_CLAUDE_USER_CONFIG_DIR", "/mine")])),
            Some(Some(OsString::from("/mine")))
        );
        // 사용자가 직접 바꾼 값·표시 없는 값·빈 값은 건드리지 않는다.
        assert_eq!(orca_injected_claude_profile(env(&[("CLAUDE_CONFIG_DIR", "/mine"), ("ORCA_CLAUDE_INJECTED_CONFIG_DIR", "/o")])), None);
        assert_eq!(orca_injected_claude_profile(env(&[("CLAUDE_CONFIG_DIR", "/mine")])), None);
        assert_eq!(orca_injected_claude_profile(env(&[("CLAUDE_CONFIG_DIR", ""), ("ORCA_CLAUDE_INJECTED_CONFIG_DIR", "")])), None);
    }

    fn spend_snapshot(tool: &str, credits: Option<Value>, extra: Option<Value>, policy: Value, bucket_used: f64, observed_at: i64) -> Snapshot {
        let resets = now_ms() + 3_600_000;
        let status = if bucket_used >= 100.0 { "exhausted" } else { "known" };
        serde_json::from_value(json!({
            "version":1, "generatedAt":observed_at, "serviceStartedAt":0,
            "accounts":[{
                "id":"a", "provider": if tool == "codex" { "openai" } else { "anthropic" }, "tool":tool, "label":"계정",
                "email":null, "organization":null, "plan":null, "profilePath":null, "binaryPath":null, "identityKey":"id",
                "authStatus":"authenticated", "verification":"preflight-verified", "canLaunch":true, "reason":null,
                "enabled":true, "maxConcurrency":1, "lastCheckedAt":observed_at,
                "buckets":[{"id":"w","label":"주간","model":null,"usedPercent":bucket_used,"resetsAt":resets,"observedAt":observed_at,"source":"t","status":status}],
                "credits":credits, "extraUsage":extra
            }],
            "tools":[], "sessions":[], "policy":policy, "notices":[], "refreshing":false, "lastRefreshAt":null
        }))
        .unwrap()
    }

    fn policy(use_credits: bool, use_extra: bool) -> Value {
        let mut value = serde_json::to_value(aam_protocol::Policy::default()).unwrap();
        value["useCreditsAfterLimit"] = json!(use_credits);
        value["useExtraUsageAfterLimit"] = json!(use_extra);
        value
    }

    #[test]
    fn unmanaged_passthrough_asks_first_when_credits_could_be_charged_and_the_option_is_off() {
        let now = now_ms();
        let credits = json!({"available":true,"unlimited":false,"balance":"12","observedAt":now});
        // 설정 꺼짐 + 구독 한도 소진 + 크레딧 있음 -> 확인 필요.
        let spent = spend_snapshot("codex", Some(credits.clone()), None, policy(false, false), 100.0, now);
        assert_eq!(unmanaged_spend_risk(&spent, "codex", now), Some(SpendRisk::Credits));
        // 구독 한도가 확실히 남아 있으면 기존 동작 그대로 통과.
        let roomy = spend_snapshot("codex", Some(credits.clone()), None, policy(false, false), 40.0, now);
        assert_eq!(unmanaged_spend_risk(&roomy, "codex", now), None);
        // 크레딧이 없거나 모르면 기존 동작.
        assert_eq!(unmanaged_spend_risk(&spend_snapshot("codex", None, None, policy(false, false), 100.0, now), "codex", now), None);
        let none_left = json!({"available":false,"unlimited":false,"balance":null,"observedAt":now});
        assert_eq!(unmanaged_spend_risk(&spend_snapshot("codex", Some(none_left), None, policy(false, false), 100.0, now), "codex", now), None);
        // Ojak 설정이 켜져 있으면 Ojak이 고르는 길이라 이 확인은 하지 않는다.
        assert_eq!(unmanaged_spend_risk(&spent_with(policy(true, false), now), "codex", now), None);
        // 한도 관측이 낡아 구독이 남았는지 확실하지 않으면 보수적으로 확인한다.
        let stale = spend_snapshot("codex", Some(credits), None, policy(false, false), 40.0, now - 3_600_000);
        assert_eq!(unmanaged_spend_risk(&stale, "codex", now), Some(SpendRisk::Credits));
    }

    fn spent_with(policy: Value, now: i64) -> Snapshot {
        let credits = json!({"available":true,"unlimited":false,"balance":"12","observedAt":now});
        spend_snapshot("codex", Some(credits), None, policy, 100.0, now)
    }

    #[test]
    fn unmanaged_passthrough_keeps_credits_and_extra_usage_separate() {
        let now = now_ms();
        let extra = json!({"enabled":true,"usedUsd":12.4,"limitUsd":50.0,"observedAt":now});
        let claude = spend_snapshot("claude", None, Some(extra.clone()), policy(false, false), 100.0, now);
        assert_eq!(unmanaged_spend_risk(&claude, "claude", now), Some(SpendRisk::ExtraUsage));
        // Codex 크레딧 설정은 Claude 추가 사용량을 켜지 않는다.
        let credits_on = spend_snapshot("claude", None, Some(extra.clone()), policy(true, false), 100.0, now);
        assert_eq!(unmanaged_spend_risk(&credits_on, "claude", now), Some(SpendRisk::ExtraUsage));
        let extra_on = spend_snapshot("claude", None, Some(extra), policy(false, true), 100.0, now);
        assert_eq!(unmanaged_spend_risk(&extra_on, "claude", now), None);
        // 월 상한에 닿았으면 더 쓸 수 없으니 확인하지 않는다.
        let capped = json!({"enabled":true,"usedUsd":50.0,"limitUsd":50.0,"observedAt":now});
        assert_eq!(unmanaged_spend_risk(&spend_snapshot("claude", None, Some(capped), policy(false, false), 100.0, now), "claude", now), None);
        // 크레딧 안내문은 달러로 말하지 않고, 추가 사용량 안내문은 API 요금과 상한을 말한다.
        assert!(!spend_risk_message("codex", SpendRisk::Credits).contains('$'));
        assert!(spend_risk_message("claude", SpendRisk::ExtraUsage).contains("API 요금"));
        assert!(spend_risk_message("codex", SpendRisk::Credits).contains("막을 수도 없어요"));
    }

    #[test]
    fn spend_confirmation_defaults_to_no_and_announcement_names_the_billing_path() {
        for yes in ["y", "Y\n", " yes ", "ㅛ"] {
            assert!(spend_confirmed(yes), "{yes:?}");
        }
        for no in ["", "\n", "n", "no", "아니", "yy", "ye"] {
            assert!(!spend_confirmed(no), "{no:?}");
        }
        let credits = launch_announcement("작업용", None, true, LaunchNotice::Credits);
        assert!(credits.contains("구독 한도를 다 써서 크레딧을 쓰고 있어요"), "{credits}");
        let extra = launch_announcement("작업용", None, true, LaunchNotice::ExtraUsage);
        assert!(extra.contains("추가 사용량"), "{extra}");
        assert!(!extra.contains("크레딧"), "{extra}");
    }

    #[test]
    fn announcement_uses_the_label_and_hides_email_when_masked() {
        let masked = launch_announcement(
            "작업용 · person@example.com",
            Some("person@example.com"),
            true,
            LaunchNotice::QuotaSwitch,
        );
        assert!(masked.contains("작업용"), "{masked}");
        assert!(masked.contains("다른 계정 한도 소진으로 전환"), "{masked}");
        assert!(!masked.contains("person@example.com"), "{masked}");
        assert!(!masked.contains('@'), "{masked}");
        assert!(!masked.contains('\n'), "{masked}");
        let pinned = launch_announcement("작업용", Some("person@example.com"), false, LaunchNotice::Pinned);
        assert!(pinned.contains("person@example.com"), "{pinned}");
        assert!(pinned.contains("고정"), "{pinned}");
        let plain = launch_announcement("작업용", None, true, LaunchNotice::Default);
        assert!(plain.contains("작업용"), "{plain}");
        assert!(!plain.contains("전환"), "{plain}");
        assert!(!plain.contains("고정"), "{plain}");
        let fallback = exhausted_fallback_line("claude", Some("3시간 뒤"), "공식 CLI 기본 프로필");
        assert!(fallback.contains("aam explain --tool claude"), "{fallback}");
        assert!(fallback.contains("3시간 뒤"), "{fallback}");
        assert!(!fallback.contains("배정 설명"), "{fallback}");
    }

    #[test]
    fn session_tail_is_the_last_eight_characters() {
        assert_eq!(session_tail("11111111-2222-4333-8444-555555555555"), "55555555");
        assert_eq!(session_tail("abc"), "abc");
        assert_eq!(session_tail(""), "");
    }

    #[test]
    fn capacity_full_is_named_instead_of_no_usable_account() {
        let by_code = ApiError::new("CAPACITY_RESERVED", "배정할 수 없어요.");
        let line = fallback_message("claude", &by_code, false, false, None, "공식 CLI 기본 프로필");
        assert!(line.contains("동시"), "{line}");
        assert!(line.contains("aam session release"), "{line}");
        assert!(!line.contains("쓸 수 있는 Ojak 계정이 없어요"), "{line}");
        let listed = ApiError::new("NO_ELIGIBLE_ACCOUNT", "배정할 수 있는 계정이 없어요 (제외 사유: CAPACITY_RESERVED, QUOTA_STALE). aam explain --tool claude로 제외 이유를 확인해 주세요.");
        assert!(capacity_reserved(&listed));
        assert!(fallback_message("claude", &listed, false, false, None, "x").contains("aam session release"));
        let other = ApiError::new("NO_ELIGIBLE_ACCOUNT", "배정할 수 있는 계정이 없어요 (제외 사유: QUOTA_STALE). 확인해 주세요.");
        assert!(!capacity_reserved(&other));
        assert!(fallback_message("claude", &other, false, false, None, "x").contains("쓸 수 있는 Ojak 계정이 없어요"));
    }

    #[test]
    fn pinned_resume_with_an_exhausted_account_suggests_continue() {
        let exhausted = ApiError::new("QUOTA_EXHAUSTED", "한도를 다 썼어요.");
        let pinned = fallback_message("claude", &exhausted, true, true, Some("3시간 뒤"), "공식 CLI 기본 프로필");
        assert!(pinned.contains("aam continue"), "{pinned}");
        assert!(!pinned.contains("계정이 모두 한도를 다 썼어요"), "{pinned}");
        let fresh = fallback_message("claude", &exhausted, false, true, Some("3시간 뒤"), "공식 CLI 기본 프로필");
        assert!(fresh.contains("모두 한도를 다 썼어요") && fresh.contains("3시간 뒤"), "{fresh}");
    }

    #[test]
    fn release_failure_says_the_slot_may_stay_held_and_how_to_free_it() {
        let id = "11111111-2222-4333-8444-555555555555";
        let notice = release_failed_notice(id);
        assert!(notice.contains("55555555"), "{notice}");
        assert!(notice.contains(&format!("aam session release {id}")), "{notice}");
        assert!(!notice.contains("돌아오면"), "{notice}");
    }

    #[test]
    fn heartbeat_warning_blames_the_connection_only_for_transport_failures() {
        let lost = heartbeat_warning(&ApiError::new("DAEMON_UNAVAILABLE", "서비스에 상태를 알리지 못했어요."));
        assert!(lost.contains("연결이 끊겼어요"), "{lost}");
        let refused = heartbeat_warning(&ApiError::new("LEASE_NOT_ACTIVE", "이 대화는 더 이상 실행 중이 아니에요."));
        assert!(!refused.contains("연결이 끊겼어요"), "{refused}");
        assert!(refused.contains("LEASE_NOT_ACTIVE"), "{refused}");
    }

    fn session(id: &str, cwd: &str, account: &str, started: i64, state: &str) -> Session {
        serde_json::from_value(json!({
            "id":id, "requestId":id, "accountId":account, "tool":"claude", "model":"sonnet",
            "cwd":cwd, "state":state, "verification":"preflight-verified",
            "startedAt":started, "updatedAt":started, "process":null, "supervisor":null,
            "spawnAttemptId":null, "generation":"generation", "exitCode":0, "reason":null,
            "nativeSessionId":id
        }))
        .unwrap()
    }

    #[test]
    fn child_self_exec_survives_update_during_session_but_rejects_other_binaries() {
        let (old, new, other) = (Path::new("/v/1.0.0"), Path::new("/v/1.0.1"), Path::new("/x/claude"));
        // 세션 도중 공식 업데이트로 계정 진입 경로가 새 버전을 가리키게 된 상황입니다.
        assert!(child_binary_allowed(old, Some(new), Some(old)));
        assert!(child_binary_allowed(new, Some(new), Some(old)));
        assert!(!child_binary_allowed(other, Some(new), Some(old)));
        assert!(!child_binary_allowed(old, Some(new), None));
        assert!(!child_binary_allowed(old, None, None));
    }

    #[test]
    fn continue_uses_canonical_cwd_and_never_changes_the_original_account() {
        let cwd = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let sessions = vec![
            session("old", &cwd, "a", 1, "EXITED"),
            session("latest", &format!("{cwd}/."), "b", 2, "EXITED"),
            session("running", &cwd, "b", 3, "ACTIVE"),
            session("elsewhere", "/not-a-real-aam-project", "a", 4, "EXITED"),
        ];
        let mut intent = LaunchIntent {
            tool: "claude".into(),
            cwd,
            ..LaunchIntent::default()
        };
        assert_eq!(select_continue(&sessions, &intent).unwrap().id, "running");
        intent.account_id = Some("a".into());
        assert_eq!(
            select_continue(&sessions, &intent).unwrap_err().code,
            "CROSS_ACCOUNT_RESUME_BLOCKED"
        );
        assert_eq!(
            select_continue(&[], &intent).unwrap_err().code,
            "SESSION_NOT_FOUND"
        );
        let tied = vec![
            session("a", &intent.cwd, "a", 5, "EXITED"),
            session("b", &intent.cwd, "b", 5, "EXITED"),
        ];
        assert_eq!(
            select_continue(&tied, &intent).unwrap_err().code,
            "CONTINUE_AMBIGUOUS"
        );
    }

    const TEST_KEY: &str = "sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
    const OTHER_KEY: &str = "sk-ant-api03-BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
    const OPENAI_KEY: &str = "sk-proj-CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";

    fn key_account(key: &str) -> Account {
        Account {
            id: "api-key-account".into(),
            tool: aam_adapters::api_credit::API_TOOL.into(),
            provider: "anthropic".into(),
            identity_key: Some(aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::Anthropic, key)),
            auth_status: "authenticated".into(),
            verification: "api-key".into(),
            can_launch: true,
            enabled: true,
            ..Account::default()
        }
    }

    fn openai_key_account(key: &str) -> Account {
        Account {
            provider: "openai".into(),
            identity_key: Some(aam_adapters::api_credit::identity_key(aam_adapters::api_credit::ApiProvider::OpenAi, key)),
            ..key_account(key)
        }
    }

    fn print_intent(non_interactive: bool) -> LaunchIntent {
        LaunchIntent { tool: "claude".into(), model: NATIVE_DEFAULT_MODEL.into(), non_interactive, ..LaunchIntent::default() }
    }

    fn exec_intent(non_interactive: bool) -> LaunchIntent {
        LaunchIntent { tool: "codex".into(), model: "gpt-6.1-sol".into(), non_interactive, ..LaunchIntent::default() }
    }

    #[test]
    fn api_credit_plan_puts_the_key_only_in_the_child_env() {
        let (plan, evidence) =
            api_credit_plan(&key_account(TEST_KEY), &print_intent(true), "/tmp", Some("0d6c2f3e-7c5b-4f53-9d51-5b8d1b1b9f10"), Path::new("/native/claude"), TEST_KEY).unwrap();
        assert_eq!(plan.env.get("ANTHROPIC_API_KEY").map(String::as_str), Some(TEST_KEY));
        assert!(!plan.env.contains_key("CLAUDE_CONFIG_DIR"));
        assert!(!plan.env.keys().any(|key| key.starts_with("CLAUDE_CODE_") || key.starts_with("AAM_")));
        assert_eq!(plan.program, "/native/claude");
        assert_eq!(plan.args, ["--session-id", "0d6c2f3e-7c5b-4f53-9d51-5b8d1b1b9f10"]);
        assert_eq!(evidence.tier, "preflight-verified");
        // 증거와 계획의 계정에는 키 값이 없다.
        let shown = format!("{evidence:?}{:?}", plan.account);
        assert!(!shown.contains(TEST_KEY), "{shown}");
    }

    #[test]
    fn api_credit_plan_refuses_interactive_runs_subscription_accounts_and_a_different_key() {
        let account = key_account(TEST_KEY);
        let program = Path::new("/native/claude");
        let interactive = api_credit_plan(&account, &print_intent(false), "/tmp", None, program, TEST_KEY).unwrap_err();
        assert_eq!(interactive.code, "INVALID_PARAMS");
        let mut subscription = key_account(TEST_KEY);
        subscription.tool = "claude".into();
        let refused = api_credit_plan(&subscription, &print_intent(true), "/tmp", None, program, TEST_KEY).unwrap_err();
        assert_eq!(refused.code, "INVALID_PARAMS");
        let drift = api_credit_plan(&account, &print_intent(true), "/tmp", None, program, OTHER_KEY).unwrap_err();
        assert_eq!(drift.code, "IDENTITY_MISMATCH");
        for error in [&interactive, &refused, &drift] {
            assert!(!error.message.contains(TEST_KEY) && !error.message.contains(OTHER_KEY));
        }
        // Claude 키는 Codex 실행에 쓰이지 않는다.
        let mut codex = print_intent(true);
        codex.tool = "codex".into();
        assert!(api_credit_plan(&account, &codex, "/tmp", None, program, TEST_KEY).is_err());
    }

    /// OpenAI 키: `codex exec`·`codex review`(비대화형)에만 `CODEX_API_KEY`로, 그 자식 환경에만 들어간다. 프로필·저장된 로그인은 건드리지 않고,
    /// 대화형·이어 하기·다른 공급자 도구·다른 키에는 쓰이지 않는다.
    #[test]
    fn openai_key_plan_injects_codex_api_key_only_for_one_shot_codex_runs() {
        let account = openai_key_account(OPENAI_KEY);
        let program = Path::new("/native/codex");
        let (plan, evidence) = api_credit_plan(&account, &exec_intent(true), "/tmp", None, program, OPENAI_KEY).unwrap();
        assert_eq!(plan.env.get("CODEX_API_KEY").map(String::as_str), Some(OPENAI_KEY));
        // 사용자 홈의 저장된 ChatGPT 로그인을 가리키거나 바꾸는 값은 넣지 않는다. Claude 키 변수도 넣지 않는다.
        for name in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "CODEX_HOME", "CODEX_ACCESS_TOKEN", "OPENAI_BASE_URL"] {
            assert!(!plan.env.contains_key(name), "{name}");
        }
        assert_eq!(plan.program, "/native/codex");
        assert_eq!(plan.args, ["--model", "gpt-6.1-sol"]);
        assert_eq!(evidence.tier, "preflight-verified");
        assert!(evidence.identity_key.starts_with("openai-apikey:"));
        let shown = format!("{evidence:?}{:?}", plan.account);
        assert!(!shown.contains(OPENAI_KEY), "{shown}");
        // 대화형 `codex`에는 키를 넣지 않는다.
        let interactive = api_credit_plan(&account, &exec_intent(false), "/tmp", None, program, OPENAI_KEY).unwrap_err();
        assert_eq!(interactive.code, "INVALID_PARAMS");
        // 이어 하기(`codex exec resume`)는 구독 계정의 대화 기록이 필요하므로 거절한다.
        let resume = LaunchIntent { resume_session_id: Some("0d6c2f3e-7c5b-4f53-9d51-5b8d1b1b9f10".into()), ..exec_intent(true) };
        let refused = api_credit_plan(&account, &resume, "/tmp", Some("0d6c2f3e-7c5b-4f53-9d51-5b8d1b1b9f10"), program, OPENAI_KEY).unwrap_err();
        assert_eq!(refused.code, "INVALID_PARAMS");
        // OpenAI 키는 Claude 실행에 쓰이지 않고, 다른 키 값이면 지문이 어긋나 멈춘다.
        assert!(api_credit_plan(&account, &print_intent(true), "/tmp", None, Path::new("/native/claude"), OPENAI_KEY).is_err());
        let drift = api_credit_plan(&account, &exec_intent(true), "/tmp", None, program, TEST_KEY).unwrap_err();
        assert!(matches!(drift.code.as_str(), "IDENTITY_MISMATCH" | "API_KEY_FORMAT"), "{}", drift.code);
        for error in [&interactive, &refused, &drift] {
            assert!(!error.message.contains(OPENAI_KEY) && !error.message.contains(TEST_KEY));
        }
        // Claude 키 계정은 Codex 실행에 쓰이지 않는다.
        assert!(api_credit_plan(&key_account(TEST_KEY), &exec_intent(true), "/tmp", None, program, TEST_KEY).is_err());
    }

    #[test]
    fn api_credit_announcement_names_the_billing_path() {
        let text = launch_announcement("크레딧", None, true, LaunchNotice::ApiCredit);
        assert!(text.contains("API 키") && text.contains("auto-reload"), "{text}");
        assert!(!text.contains("sk-ant"), "{text}");
        let openai = launch_announcement("OpenAI 키", None, true, LaunchNotice::OpenAiApi);
        assert!(openai.contains("OpenAI") && openai.contains("요금"), "{openai}");
        assert!(!openai.contains("auto-reload") && !openai.contains("sk-"), "{openai}");
    }

    fn intent(tool: &str) -> LaunchIntent {
        LaunchIntent {
            tool: tool.into(),
            model: NATIVE_DEFAULT_MODEL.into(),
            cwd: std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
                .into(),
            ..LaunchIntent::default()
        }
    }

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn route(mode: &str, source: &str, model: Option<&str>) -> Result<Value, ApiError> {
        Ok(json!({
            "mode":mode, "source":source, "model":model, "policyRevision":1,
            "accountId": if mode == "pinned" { Some("original-account") } else { None }
        }))
    }

    fn snapshot(sessions: Vec<Session>) -> Result<Value, ApiError> {
        Ok(json!({
            "version":PROTOCOL_VERSION, "generatedAt":0, "serviceStartedAt":0,
            "accounts":[], "tools":[], "sessions":sessions, "policy":{
                "revision":1, "automatic":true, "providerPins":{},
                "safetyReservePercent":0, "staleAfterSeconds":60
            }, "notices":[], "refreshing":false, "lastRefreshAt":null
        }))
    }

    // 실제 IPC 응답을 경계로 실행 결정을 검증합니다. native 추론이나 사용자 설정은 사용하지 않습니다.
    fn prepared(
        intent: LaunchIntent,
        native: Vec<OsString>,
        shim: bool,
        responses: Vec<Result<Value, ApiError>>,
    ) -> Result<LaunchRoute, ApiError> {
        // Unix socket 경로 길이 제한 때문에 macOS는 짧은 /tmp를 쓴다.
        #[cfg(unix)]
        let home = PathBuf::from("/tmp").join(format!("aam-launch-{}", new_id()));
        #[cfg(windows)]
        let home = std::env::temp_dir().join(format!("aam-launch-{}", new_id()));
        let paths = Paths {
            socket: home.join("rpc.sock"),
            database: home.join("unused.sqlite3"),
            profiles: home.join("profiles"),
            home,
        };
        paths.prepare().unwrap();
        let listener = aam_protocol::LocalListener::bind(&paths.socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let mut listener = Some(listener);
            let count = responses.len();
            for (index, response) in responses.into_iter().enumerate() {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                let mut stream = loop {
                    match listener.as_ref().unwrap().accept() {
                        Ok(stream) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                std::time::Instant::now() < deadline,
                                "예상한 IPC 요청이 없습니다."
                            );
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                if index + 1 == count {
                    listener.take();
                }
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let request: RpcRequest = read_frame(&mut stream).unwrap();
                let response = match response {
                    Ok(value) => RpcResponse::ok(request.id, value),
                    Err(error) => RpcResponse::err(request.id, error),
                };
                write_frame(&mut stream, &response).unwrap();
            }
        });
        let original = shim.then(|| native.clone());
        let result = prepare_launch(&paths, intent, native, original);
        let joined = server.join();
        std::fs::remove_dir_all(&paths.home).unwrap();
        joined.unwrap();
        result
    }

    fn error_code(result: Result<LaunchRoute, ApiError>) -> String {
        match result {
            Err(error) => error.code,
            Ok(_) => panic!("실행 계획 대신 오류가 필요합니다."),
        }
    }

    #[test]
    fn explicit_model_wins_over_project_and_original_defaults() {
        for source in ["directory", "resume"] {
            let mut launch = intent("claude");
            if source == "resume" {
                launch.resume_session_id = Some(new_id());
            }
            let LaunchRoute::Managed(explicit, _) = prepared(
                launch.clone(),
                args(&["--model=opus", "--print", "hello"]),
                true,
                vec![route("pinned", source, Some("sonnet"))],
            )
            .unwrap() else {
                panic!("관리 실행이어야 합니다.")
            };
            assert_eq!(explicit.model, "opus");
            let LaunchRoute::Managed(default, _) = prepared(
                launch.clone(),
                vec![],
                true,
                vec![route("pinned", source, Some("sonnet"))],
            )
            .unwrap() else {
                panic!("관리 실행이어야 합니다.")
            };
            assert_eq!(default.model, "sonnet");
            launch.model = "haiku".into();
            let LaunchRoute::Managed(direct, _) = prepared(
                launch,
                vec![],
                false,
                vec![route("pinned", source, Some("sonnet"))],
            )
            .unwrap() else {
                panic!("관리 실행이어야 합니다.")
            };
            assert_eq!(direct.model, "haiku");
        }
    }

    #[test]
    fn unknown_native_sources_need_separate_explicit_unmanaged_authorization() {
        let id = new_id();
        let original = args(&["--resume", &id, "--native-future-option=value"]);
        let LaunchRoute::Unmanaged(_, _) = prepared(
            intent("claude"),
            original,
            true,
            vec![
                Err(ApiError::new("RESUME_UNKNOWN", "미등록 대화")),
                route("unmanaged", "repository", None),
            ],
        )
        .unwrap() else {
            panic!("비관리 실행이어야 합니다.")
        };
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                args(&["--resume", &id]),
                true,
                vec![
                    Err(ApiError::new("RESUME_UNKNOWN", "미등록 대화")),
                    route("automatic", "global", None)
                ],
            )),
            "RESUME_UNKNOWN"
        );
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                args(&["--resume", &id]),
                true,
                vec![
                    Err(ApiError::new("RESUME_UNKNOWN", "미등록 대화")),
                    Err(ApiError::new("DAEMON_UNAVAILABLE", "연결 실패"))
                ],
            )),
            "DAEMON_UNAVAILABLE"
        );
    }

    #[test]
    fn only_management_unavailable_failures_may_run_the_original_cli() {
        for code in [
            "NO_ELIGIBLE_ACCOUNT",
            "QUOTA_EXHAUSTED",
            "CAPACITY_RESERVED",
            "AUTH_REQUIRED",
            "AUTOMATIC_PAUSED",
            "DAEMON_UNAVAILABLE",
        ] {
            assert!(management_unavailable(code), "{code}");
        }
        // 사용자가 직접 설정한 제한과 대화·계정 보호 규칙은 우회하지 않습니다.
        for code in [
            "PROJECT_NOT_ALLOWED",
            "ROUTE_CONFLICT",
            "ROUTE_CHANGED",
            "SWITCH_UNSUPPORTED",
            "CROSS_ACCOUNT_RESUME_BLOCKED",
            "RESUME_UNKNOWN",
            "RESUME_UNVERIFIED",
            "SESSION_BUSY",
            "IDENTITY_MISMATCH",
            "PARENT_IDENTITY_UNVERIFIED",
            "UNMANAGED_ROUTE",
        ] {
            assert!(!management_unavailable(code), "{code}");
        }
    }

    #[test]
    fn mapped_resume_and_parent_stay_managed() {
        let id = new_id();
        let LaunchRoute::Managed(resumed, _) = prepared(
            intent("claude"),
            args(&["--resume", &id]),
            true,
            vec![route("pinned", "resume", Some("sonnet"))],
        )
        .unwrap() else {
            panic!("원래 관리 계정이어야 합니다.")
        };
        assert_eq!(resumed.account_id.as_deref(), Some("original-account"));
        assert_eq!(resumed.resume_session_id.as_deref(), Some(id.as_str()));
        let mut child = intent("claude");
        child.parent_session_id = Some("parent".into());
        let LaunchRoute::Managed(inherited, _) = prepared(
            child.clone(),
            vec![],
            true,
            vec![route("pinned", "parent", None)],
        )
        .unwrap() else {
            panic!("부모 관리 계정이어야 합니다.")
        };
        assert_eq!(inherited.account_id.as_deref(), Some("original-account"));
        assert_eq!(
            error_code(prepared(
                child.clone(),
                args(&["--resume", &id]),
                true,
                vec![Err(ApiError::new("RESUME_UNKNOWN", "미등록 대화"))],
            )),
            "RESUME_UNKNOWN"
        );
        assert_eq!(
            error_code(prepared(
                child,
                vec![],
                true,
                vec![route("unmanaged", "directory", None)],
            )),
            "PROTOCOL_MISMATCH"
        );
    }

    #[test]
    fn known_resume_failures_and_unavailable_services_never_authorize_raw() {
        for code in [
            "SESSION_BUSY",
            "RESUME_UNVERIFIED",
            "SESSION_MAPPING_INVALID",
            "IDENTITY_MISMATCH",
            "PARENT_SESSION_UNKNOWN",
            "DAEMON_UNAVAILABLE",
            "PROTOCOL_MISMATCH",
        ] {
            assert_eq!(
                error_code(prepared(
                    intent("omp"),
                    args(&["--resume", &new_id()]),
                    true,
                    vec![Err(ApiError::new(code, "관리 오류"))],
                )),
                code
            );
        }
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                vec![],
                true,
                vec![Err(ApiError::new("DAEMON_UNAVAILABLE", "연결 실패"))],
            )),
            "DAEMON_UNAVAILABLE"
        );
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                vec![],
                true,
                vec![route("unmanaged", "global", None)],
            )),
            "PROTOCOL_MISMATCH"
        );
    }

    #[test]
    fn continue_without_mapping_allows_native_fallback_only_for_the_default_shim() {
        for flag in ["-c", "--continue"] {
            let result = prepared(
                intent("claude"),
                args(&["--dangerously-skip-permissions", flag, "--model", "sonnet"]),
                true,
                vec![snapshot(vec![]), route("automatic", "global", None)],
            );
            assert_eq!(error_code(result), "CONTINUE_UNMANAGED");
        }
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                args(&["-c"]),
                false,
                vec![snapshot(vec![])],
            )),
            "SESSION_NOT_FOUND"
        );
        for (mode, source, model) in [
            ("pinned", "directory", None),
            ("automatic", "repository", Some("sonnet")),
        ] {
            assert_eq!(
                error_code(prepared(
                    intent("claude"),
                    args(&["-c"]),
                    true,
                    vec![snapshot(vec![]), route(mode, source, model)],
                )),
                "SESSION_NOT_FOUND"
            );
        }
        let mut explicit = intent("claude");
        explicit.account_id = Some("original-account".into());
        assert_eq!(
            error_code(prepared(
                explicit,
                args(&["-c"]),
                true,
                vec![snapshot(vec![]), route("pinned", "explicit", None)],
            )),
            "SESSION_NOT_FOUND"
        );
    }

    #[test]
    fn native_continue_fallback_does_not_bypass_argument_or_route_errors() {
        for (native, code) in [
            (args(&["-c", "--mcp-config", "private.json"]), "AUTH_OVERRIDE_CONFLICT"),
            (args(&["-c", "--native-future-option"]), "NATIVE_OPTION_UNSUPPORTED"),
            (args(&["-c", "--session-id", "not-a-uuid"]), "SESSION_MAPPING_INVALID"),
        ] {
            assert_eq!(
                error_code(prepared(
                    intent("claude"),
                    native,
                    true,
                    vec![snapshot(vec![]), route("automatic", "global", None)],
                )),
                code
            );
        }
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                args(&["-c"]),
                true,
                vec![
                    snapshot(vec![]),
                    Err(ApiError::new("ROUTE_CONFLICT", "경로 충돌")),
                ],
            )),
            "ROUTE_CONFLICT"
        );
    }

    #[test]
    fn native_continue_respects_original_profile_allowlists_even_for_disabled_bindings() {
        let root = std::env::temp_dir().join(format!("aam-native-policy-{}", new_id()));
        let profile = root.join("profile");
        let allowed = root.join("allowed");
        let outside = root.join("outside");
        for path in [&profile, &allowed, &outside] {
            std::fs::create_dir_all(path).unwrap();
        }
        let profile = profile.canonicalize().unwrap();
        let allowed = allowed.canonicalize().unwrap();
        let outside = outside.canonicalize().unwrap();
        let mut snapshot = spend_snapshot("claude", None, None, policy(false, false), 30.0, now_ms());
        snapshot.accounts[0].profile_path = Some(profile.to_string_lossy().into_owned());
        snapshot.accounts[0].enabled = false;
        snapshot.policy.project_allowlist.insert("a".into(), vec![allowed.to_string_lossy().into_owned()]);
        assert!(!native_continue_project_allowed(&snapshot, "claude", &profile, &outside));
        assert!(native_continue_project_allowed(&snapshot, "claude", &profile, &allowed));
        snapshot.policy.project_allowlist.insert("a".into(), vec![]);
        assert!(!native_continue_project_allowed(&snapshot, "claude", &profile, &allowed));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn continue_without_mapping_can_be_unmanaged_but_known_targets_cannot() {
        let launch = intent("claude");
        let LaunchRoute::Unmanaged(_, _) = prepared(
            launch.clone(),
            args(&["--continue"]),
            true,
            vec![snapshot(vec![]), route("unmanaged", "directory", None)],
        )
        .unwrap() else {
            panic!("명시적 비관리 경로이어야 합니다.")
        };
        let original = session(&new_id(), &launch.cwd, "original-account", 1, "EXITED");
        let LaunchRoute::Managed(resumed, _) = prepared(
            launch.clone(),
            args(&["--continue"]),
            true,
            vec![
                snapshot(vec![original.clone()]),
                route("pinned", "resume", Some("sonnet")),
            ],
        )
        .unwrap() else {
            panic!("관리 재개이어야 합니다.")
        };
        assert_eq!(
            resumed.resume_session_id.as_deref(),
            Some(original.id.as_str())
        );
        assert_eq!(resumed.account_id.as_deref(), Some("original-account"));
        let mut active = original.clone();
        active.state = "ACTIVE".into();
        assert_eq!(
            error_code(prepared(
                launch.clone(),
                args(&["--continue"]),
                true,
                vec![
                    snapshot(vec![active]),
                    Err(ApiError::new("SESSION_BUSY", "실행 중"))
                ],
            )),
            "SESSION_BUSY"
        );
        let mut unmapped = original.clone();
        unmapped.native_session_id = None;
        assert_eq!(
            error_code(prepared(
                launch.clone(),
                args(&["--continue"]),
                true,
                vec![snapshot(vec![unmapped])],
            )),
            "RESUME_UNSUPPORTED"
        );
        assert_eq!(
            error_code(prepared(
                launch,
                args(&["--continue"]),
                true,
                vec![
                    snapshot(vec![original]),
                    Err(ApiError::new("RESUME_UNKNOWN", "매핑 변경"))
                ],
            )),
            "RESUME_UNKNOWN"
        );
    }

    #[test]
    fn ambiguous_pickers_and_duplicate_sources_are_never_raw() {
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                args(&["--resume"]),
                true,
                vec![],
            )),
            "SESSION_REQUIRED"
        );
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                args(&["--resume", &new_id(), "--continue"]),
                true,
                vec![],
            )),
            "AUTH_OVERRIDE_CONFLICT"
        );
        assert_eq!(
            error_code(prepared(
                intent("claude"),
                args(&["--resume", "conversation-name"]),
                true,
                vec![Err(ApiError::new("RESUME_UNKNOWN", "알 수 없는 이름"))],
            )),
            "SESSION_REQUIRED"
        );
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod writer_watch_tests {
    use super::*;

    /// writer 조회는 spawn 때 확인한 birth identity와 같은 프로세스에만 한다.
    /// 같은 PID라도 birth가 다르면(재사용 PID) 그 프로세스가 연 rollout을 모으지 않는다.
    #[test]
    fn writer_watch_reads_only_the_identified_root() {
        let dir = std::env::temp_dir().join(format!("aam-writer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("rollout-x.jsonl");
        // 실제 supervisor처럼 독립 process group(PGID = 루트 PID)으로 띄운다.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "exec 3>>\"$0\"; exec sleep 5"])
            .arg(&file)
            .process_group(0)
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(300));
        let identity = aam_protocol::process_identity(child.id()).unwrap();
        let mut other = identity.clone();
        other.started_at = "0".into();
        let stale = WriterWatch::start(other);
        let real = WriterWatch::start(identity);
        thread::sleep(Duration::from_millis(500));
        let stale = stale.finish();
        let real = real.finish();
        let _ = child.kill();
        let _ = child.wait();
        let canonical = file.canonicalize().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(stale.is_empty(), "{stale:?}");
        assert!(real.contains(&canonical), "{real:?}");
    }
}
