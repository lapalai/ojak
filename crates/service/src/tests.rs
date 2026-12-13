mod account_remove;
mod allocation;
mod api_credit;
mod credits;
mod expiry_balanced;
mod lease_reclaim;
mod routing;
mod takeover;
use super::*;
use std::{path::PathBuf, sync::Barrier};

struct Fixture {
    service: Arc<Service>,
    directory: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!("aam-service-test-{}", new_id()));
        std::fs::create_dir_all(&directory).unwrap();
        let paths = Paths {
            home: directory.clone(),
            database: directory.join("state.sqlite3"),
            socket: directory.join("control.sock"),
            profiles: directory.join("profiles"),
        };
        Self {
            service: Service::open(paths).unwrap(),
            directory,
        }
    }
    fn save(&self, account: &Account) {
        let store = self.service.lock().unwrap();
        save_account(&store.connection, account).unwrap();
        // 사용액은 계정 행이 아니라 원장이 정본이다. 테스트 계정의 `api_credit`은 원장에 심는다.
        if let Some(state) = account.api_credit.as_ref().filter(|_| account.tool == aam_adapters::api_credit::API_TOOL) {
            store::seed_api_credit(&store.connection, &account.id, &account.provider, state);
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
fn bucket(id: &str, model: Option<&str>, used: f64, reset: i64, now: i64) -> QuotaBucket {
    QuotaBucket {
        id: id.into(),
        label: id.into(),
        model: model.map(str::to_owned),
        used_percent: Some(used),
        resets_at: Some(reset),
        observed_at: now,
        source: "regression-fixture".into(),
        status: "known".into(),
    }
}
fn account_fixture(id: &str, now: i64) -> Account {
    Account {
        id: id.into(),
        provider: "anthropic".into(),
        tool: "claude".into(),
        label: id.into(),
        identity_key: Some(format!("identity-{id}")),
        profile_path: Some(format!("/isolated/{id}")),
        binary_path: Some("/usr/bin/true".into()),
        auth_status: "authenticated".into(),
        verification: "preflight-verified".into(),
        can_launch: true,
        enabled: true,
        max_concurrency: 1,
        plan: Some("Max".into()),
        buckets: vec![bucket("weekly", None, 30.0, now + 86_400_000, now)],
        last_checked_at: now,
        ..Default::default()
    }
}
/// 실제로 있는 절대 디렉터리. macOS는 기존처럼 `/tmp`, Windows는 사용자 임시 폴더다.
fn test_cwd() -> String {
    if cfg!(windows) {
        std::env::temp_dir().to_string_lossy().trim_end_matches('\\').to_owned()
    } else {
        "/tmp".into()
    }
}

fn intent() -> LaunchIntent {
    LaunchIntent {
        tool: "claude".into(),
        model: "claude-fable-5-1".into(),
        cwd: test_cwd(),
        ..Default::default()
    }
}

#[test]
fn duplicate_registration_preserves_existing_identity_and_profile() {
    let old = account_fixture("old", now_ms());
    let mut duplicate = account_fixture("duplicate", now_ms());
    duplicate.identity_key = old.identity_key.clone();
    assert_eq!(reject_duplicate_profile(&duplicate, std::slice::from_ref(&old)).unwrap_err().code, "ACCOUNT_ALREADY_CONNECTED");
    let mut disabled = old.clone();
    disabled.enabled = false;
    assert_eq!(reject_duplicate_profile(&duplicate, &[disabled]).unwrap_err().code, "ACCOUNT_ALREADY_CONNECTED");
    duplicate.profile_path = old.profile_path.clone();
    assert!(reject_duplicate_profile(&duplicate, std::slice::from_ref(&old)).is_ok());
    duplicate.profile_path = Some("/another".into());
    duplicate.identity_key = Some("different-workspace".into());
    assert!(reject_duplicate_profile(&duplicate, std::slice::from_ref(&old)).is_ok());
    duplicate.identity_key = old.identity_key.clone();
    duplicate.tool = "codex".into();
    assert!(reject_duplicate_profile(&duplicate, &[old]).is_ok());
}

#[test]
fn supersede_is_limited_to_same_tool_and_identity() {
    let now = now_ms();
    let old = account_fixture("old", now);
    let other = account_fixture("other", now);
    assert!(!supersedes(&other, &old), "다른 계정은 공존해야 합니다");
    let mut codex = account_fixture("codex", now);
    codex.tool = "codex".into();
    codex.identity_key = old.identity_key.clone();
    assert!(!supersedes(&codex, &old), "도구가 다르면 별개 binding입니다");
    let mut unverified = account_fixture("unverified", now);
    unverified.identity_key = None;
    assert!(!supersedes(&unverified, &old), "identity 없는 등록은 다른 프로필을 흡수하지 않습니다");
    // 같은 프로필에 다른 identity가 있던 경우는 이력 보존 대상입니다.
    let mut switched = account_fixture("switched", now);
    switched.profile_path = old.profile_path.clone();
    assert!(!supersedes(&switched, &old));
}
fn request(id: &str) -> Acquire {
    Acquire {
        request_id: id.into(),
        client_instance_id: format!("client-{id}"),
        intent: intent(),
        parent_capability: None,
    }
}
fn abort(grant: &LeaseGrant) -> LeaseAction {
    LeaseAction {
        session_id: grant.session.id.clone(),
        capability: grant.capability.clone(),
        exit_code: None,
        reason: None,
        session_persisted: None,
        background_processes: None,
        native_session_id: None,
    }
}
#[cfg(windows)]
#[test]
fn stopped_uninstall_persists_idempotent_admission_barrier_and_can_cancel() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("offline", now));
    let ended = fixture.service.acquire(request("ended"), now).unwrap();
    fixture.service.finish(abort(&ended), true, now).unwrap();
    let permit = prepare_stopped_uninstall(&fixture.service.paths).unwrap();
    assert_eq!(prepare_stopped_uninstall(&fixture.service.paths).unwrap(), permit);
    assert_eq!(fixture.service.acquire(request("blocked"), now).unwrap_err().code, "ADMISSION_DISABLED");
    assert_eq!(metadata::<Option<String>>(&fixture.service.lock().unwrap().connection, "uninstallPermit").unwrap(), Some(Some(permit.clone())));
    cancel_stopped_uninstall(&fixture.service.paths, Some(&permit)).unwrap();
    let allowed = fixture.service.acquire(request("after-cancel"), now).unwrap();
    fixture.service.finish(abort(&allowed), true, now).unwrap();
}

#[cfg(windows)]
#[test]
fn stopped_uninstall_preserves_every_held_state_even_when_expired() {
    for state in ["PREPARED", "STARTING", "ACTIVE", "SUSPECT", "ORPHANED"] {
        let fixture = Fixture::new();
        let now = now_ms();
        fixture.save(&account_fixture("held-offline", now));
        let grant = fixture.service.acquire(request("held"), now).unwrap();
        {
            let store = fixture.service.lock().unwrap();
            let mut record = lease(&store.connection, &grant.session.id).unwrap();
            record.session.state = state.into();
            save_lease(&store.connection, &record).unwrap();
            store.connection.execute("UPDATE leases SET expires_at=1 WHERE id=?1", [&grant.session.id]).unwrap();
        }
        assert_eq!(prepare_stopped_uninstall(&fixture.service.paths).unwrap_err().code, "SESSION_BUSY", "{state}");
        let store = fixture.service.lock().unwrap();
        assert_eq!(lease(&store.connection, &grant.session.id).unwrap().session.state, state);
        assert_eq!(metadata::<Option<String>>(&store.connection, "uninstallPermit").unwrap().flatten(), None);
    }
}

#[cfg(windows)]
fn orphan_from_boot(fixture: &Fixture, id: &str, boot: &str, background: bool) -> String {
    let now = now_ms();
    let grant = fixture.service.acquire(request(id), now).unwrap();
    let store = fixture.service.lock().unwrap();
    let mut record = lease(&store.connection, &grant.session.id).unwrap();
    record.session.state = "ORPHANED".into();
    let identity = aam_protocol::ProcessIdentity { pid: 4242, started_at: "1".into(), boot_id: boot.into() };
    record.session.process = Some(identity.clone());
    record.session.supervisor = Some(identity.clone());
    record.session.background_processes = background.then(|| vec![identity]);
    save_lease(&store.connection, &record).unwrap();
    grant.session.id
}

#[cfg(windows)]
#[test]
fn reboot_proven_orphan_closes_admission_atomically_and_is_released_offline() {
    let fixture = Fixture::new();
    fixture.save(&account_fixture("old-boot", now_ms()));
    let id = orphan_from_boot(&fixture, "old", "bootid:0", false);
    // 같은 트랜잭션에서 증명과 배정 차단: 승인 저장 뒤 들어온 배정은 거절된다(검사 직후 acquire 경합).
    let permit = close_admission_if_busy_only_from_previous_boot(&fixture.service.paths).unwrap().expect("proven");
    assert_eq!(fixture.service.acquire(request("racing"), now_ms()).unwrap_err().code, "ADMISSION_DISABLED");
    // 재호출은 같은 승인을 돌려준다(새 lease가 없음을 재확인하는 경로).
    assert_eq!(close_admission_if_busy_only_from_previous_boot(&fixture.service.paths).unwrap().as_deref(), Some(permit.as_str()));
    // 꺼진 상태 재검증이 같은 승인을 이어 쓰며 슬롯을 반환한다.
    assert_eq!(prepare_stopped_uninstall(&fixture.service.paths).unwrap(), permit);
    assert_eq!(lease(&fixture.service.lock().unwrap().connection, &id).unwrap().session.state, "EXITED");
}

#[cfg(windows)]
#[test]
fn unproven_or_mixed_busy_leases_never_close_admission() {
    // 현재 부팅·자손 기록 있음·확인 불가 부팅 값은 각각 증명이 아니다.
    let current = aam_protocol::process_identity(std::process::id()).unwrap().boot_id;
    for (boot, background) in [(current.as_str(), false), ("bootid:0", true), ("windows-boot-unverified", false)] {
        let fixture = Fixture::new();
        fixture.save(&account_fixture("held", now_ms()));
        let id = orphan_from_boot(&fixture, "held", boot, background);
        assert_eq!(close_admission_if_busy_only_from_previous_boot(&fixture.service.paths).unwrap(), None, "{boot} {background}");
        let store = fixture.service.lock().unwrap();
        assert_eq!(metadata::<Option<String>>(&store.connection, "uninstallPermit").unwrap().flatten(), None);
        assert_eq!(lease(&store.connection, &id).unwrap().session.state, "ORPHANED");
    }
    // 증명된 고아 하나와 실제 진행 중인 대화가 섞이면 닫지 않는다.
    let fixture = Fixture::new();
    let mut account = account_fixture("mixed", now_ms());
    account.max_concurrency = 2;
    fixture.save(&account);
    orphan_from_boot(&fixture, "old", "bootid:0", false);
    let live = fixture.service.acquire(request("live"), now_ms()).unwrap();
    assert_eq!(close_admission_if_busy_only_from_previous_boot(&fixture.service.paths).unwrap(), None);
    fixture.service.finish(abort(&live), true, now_ms()).unwrap();
}

#[cfg(windows)]
#[test]
fn stopped_uninstall_rejects_startup_lock_and_unknown_schema_without_permit() {
    let fixture = Fixture::new();
    let lifetime = server::service_lifetime_lock(&fixture.service.paths).unwrap();
    assert_eq!(prepare_stopped_uninstall(&fixture.service.paths).unwrap_err().code, "SERVICE_ALREADY_RUNNING");
    drop(lifetime);
    fixture.service.lock().unwrap().connection.pragma_update(None, "user_version", 99).unwrap();
    assert_eq!(prepare_stopped_uninstall(&fixture.service.paths).unwrap_err().code, "SCHEMA_VERSION_UNSUPPORTED");
    assert_eq!(metadata::<Option<String>>(&fixture.service.lock().unwrap().connection, "uninstallPermit").unwrap().flatten(), None);
}

#[cfg(windows)]
#[test]
fn stopped_recovery_requires_matching_permit_and_reopens_new_admission() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("recovery", now));
    let prepared = fixture.service.dispatch("service.prepareUninstall", serde_json::json!({})).unwrap();
    let permit = prepared["permit"].as_str().unwrap();
    assert_eq!(fixture.service.acquire(request("blocked-before"), now).unwrap_err().code, "ADMISSION_DISABLED");
    assert_eq!(cancel_stopped_uninstall(&fixture.service.paths, Some("different-permit")).unwrap_err().code, "UNINSTALL_PERMIT_MISMATCH");
    assert_eq!(fixture.service.acquire(request("still-blocked"), now).unwrap_err().code, "ADMISSION_DISABLED");
    cancel_stopped_uninstall(&fixture.service.paths, Some(permit)).unwrap();
    // DB 취소 뒤 receipt 저장 전에 중단되어도 같은 승인 재시도는 완료 상태를 유지한다.
    cancel_stopped_uninstall(&fixture.service.paths, Some(permit)).unwrap();
    let grant = fixture.service.acquire(request("after-cancel"), now).unwrap();
    assert_eq!(grant.session.state, "PREPARED");
    fixture.service.finish(abort(&grant), true, now).unwrap();
}

#[cfg(windows)]
#[test]
fn stopped_recovery_preserves_uncertain_reservations_and_the_admission_barrier() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("held", now));
    let grant = fixture.service.acquire(request("held-before-recovery"), now).unwrap();
    set_metadata(&fixture.service.lock().unwrap().connection, "uninstallPermit", &Some("held-permit")).unwrap();
    assert_eq!(cancel_stopped_uninstall(&fixture.service.paths, Some("held-permit")).unwrap_err().code, "SESSION_BUSY");
    let snapshot = fixture.service.stored_snapshot().unwrap();
    assert_eq!(snapshot.sessions.iter().find(|session| session.id == grant.session.id).unwrap().state, "PREPARED");
    assert_eq!(fixture.service.acquire(request("must-stay-blocked"), now).unwrap_err().code, "ADMISSION_DISABLED");
    fixture.service.dispatch("service.cancelUninstall", serde_json::json!({"permit":"held-permit"})).unwrap();
    fixture.service.finish(abort(&grant), true, now).unwrap();
}

/// 사용자가 끊김에 동의한 서비스 재시작은 점유 lease가 있어도 새 배정만 닫는다. 기본 호출은 그대로 거절하고, 어느 쪽도 lease 기록을 바꾸지 않는다.
#[test]
fn restart_prepare_closes_admission_without_touching_held_leases() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("held-for-restart", now));
    let grant = fixture.service.acquire(request("held-before-restart"), now).unwrap();
    let state = || lease(&fixture.service.lock().unwrap().connection, &grant.session.id).unwrap().session;
    let permit_stored = || metadata::<Option<String>>(&fixture.service.lock().unwrap().connection, "uninstallPermit").unwrap().flatten();
    let admission = |id: &str| fixture.service.acquire(request(id), now).err().map(|failure| failure.code);
    let before = state();
    assert_eq!(before.state, "PREPARED");
    assert_eq!(fixture.service.dispatch("service.prepareUninstall", serde_json::json!({})).unwrap_err().code, "SESSION_BUSY");
    assert_eq!(permit_stored(), None, "거절된 기본 호출은 배정을 닫지 않는다");
    assert_ne!(admission("not-closed"), Some("ADMISSION_DISABLED".to_owned()));
    let prepared = fixture.service.dispatch("service.prepareUninstall", serde_json::json!({"restart": true})).unwrap();
    assert_eq!(prepared["safe"], true);
    let permit = prepared["permit"].as_str().unwrap().to_owned();
    assert_eq!(permit_stored().as_deref(), Some(permit.as_str()));
    assert_eq!(admission("closed-for-restart"), Some("ADMISSION_DISABLED".to_owned()));
    let held = state();
    assert_eq!((held.state.as_str(), held.updated_at), (before.state.as_str(), before.updated_at), "lease를 풀거나 상태를 바꾸지 않는다");
    // 같은 호출을 되풀이해도 같은 승인이고, 재개하면 배정이 다시 열린다.
    assert_eq!(fixture.service.dispatch("service.prepareUninstall", serde_json::json!({"restart": true})).unwrap()["permit"], permit);
    fixture.service.dispatch("service.resumeAdmission", serde_json::json!({})).unwrap();
    assert_eq!(permit_stored(), None);
    assert_eq!(state().state, "PREPARED");
}


#[cfg(windows)]
#[test]
fn stopped_recovery_refuses_a_starting_service_that_has_not_bound_its_pipe() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("starting", now));
    let prepared = fixture.service.dispatch("service.prepareUninstall", serde_json::json!({})).unwrap();
    let permit = prepared["permit"].as_str().unwrap();
    let lifetime = server::service_lifetime_lock(&fixture.service.paths).unwrap();
    assert_eq!(cancel_stopped_uninstall(&fixture.service.paths, Some(permit)).unwrap_err().code, "SERVICE_ALREADY_RUNNING");
    assert_eq!(fixture.service.acquire(request("startup-must-stay-blocked"), now).unwrap_err().code, "ADMISSION_DISABLED");
    drop(lifetime);
    cancel_stopped_uninstall(&fixture.service.paths, Some(permit)).unwrap();
    let grant = fixture.service.acquire(request("after-startup-cancel"), now).unwrap();
    fixture.service.finish(abort(&grant), true, now).unwrap();
}

#[test]
fn concurrent_clients_cannot_reserve_the_same_last_slot() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let barrier = Arc::new(Barrier::new(3));
    let mut workers = Vec::new();
    for id in ["left", "right"] {
        let service = Arc::clone(&fixture.service);
        let barrier = Arc::clone(&barrier);
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            service.acquire(request(id), now)
        }));
    }
    barrier.wait();
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    let loser = results
        .iter()
        .find_map(|result| result.as_ref().err())
        .unwrap();
    assert_eq!(loser.code, "NO_ELIGIBLE_ACCOUNT");
    assert_eq!(
        fixture
            .service
            .snapshot()
            .unwrap()
            .sessions
            .iter()
            .filter(|session| scheduler::holds_capacity(&session.state))
            .count(),
        1
    );
}

#[test]
fn request_replay_is_persistent_and_returns_current_terminal_state() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let first = fixture.service.acquire(request("stable"), now).unwrap();
    let repeated = fixture.service.acquire(request("stable"), now + 1).unwrap();
    assert_eq!(first.session.id, repeated.session.id);
    assert_eq!(first.capability, repeated.capability);
    let mut changed = request("stable");
    changed.intent.model = "claude-sonnet-4".into();
    assert_eq!(
        fixture.service.acquire(changed, now + 1).unwrap_err().code,
        "IDEMPOTENCY_CONFLICT"
    );
    fixture
        .service
        .finish(abort(&first), true, now + 2)
        .unwrap();
    let reopened = Service::open(fixture.service.paths.clone()).unwrap();
    let persisted = reopened.acquire(request("stable"), now + 3).unwrap();
    assert_eq!(persisted.session.id, first.session.id);
    assert_eq!(persisted.session.state, "ABORTED");
    assert_eq!(persisted.capability, first.capability);
    assert!(reopened.acquire(request("new-attempt"), now + 4).is_ok());
}

#[test]
fn concurrent_replay_creates_one_reservation_and_one_capability() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let barrier = Arc::new(Barrier::new(3));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let service = Arc::clone(&fixture.service);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                service.acquire(request("same-request"), now).unwrap()
            })
        })
        .collect();
    barrier.wait();
    let grants: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(grants[0].session.id, grants[1].session.id);
    assert_eq!(grants[0].capability, grants[1].capability);
    assert_eq!(fixture.service.snapshot().unwrap().sessions.len(), 1);
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn starting_request(grant: &LeaseGrant, now: i64) -> Starting {
    Starting {
        session_id: grant.session.id.clone(),
        capability: grant.capability.clone(),
        generation: grant.session.generation.clone(),
        spawn_attempt_id: "one-spawn-attempt".into(),
        supervisor: process_identity(std::process::id()).unwrap(),
        evidence: IdentityEvidence {
            identity_key: grant.account.identity_key.clone().unwrap(),
            tier: "preflight-verified".into(),
            observed_at: now,
        },
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn starting_and_prepared_expiry_share_a_fence() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture.service.acquire(request("racing"), now).unwrap();
    let expiration = now + fixture.service.prepared_ms;
    let barrier = Arc::new(Barrier::new(3));
    let service = Arc::clone(&fixture.service);
    let start_barrier = Arc::clone(&barrier);
    let starting = starting_request(&grant, expiration - 1);
    let start_worker = std::thread::spawn(move || {
        start_barrier.wait();
        service.starting(starting, expiration - 1)
    });
    let service = Arc::clone(&fixture.service);
    let expiry_barrier = Arc::clone(&barrier);
    let expiry_worker = std::thread::spawn(move || {
        expiry_barrier.wait();
        let mut store = service.lock().unwrap();
        let tx = store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        expire(&tx, expiration).unwrap();
        tx.commit().unwrap();
    });
    barrier.wait();
    let started = start_worker.join().unwrap();
    expiry_worker.join().unwrap();
    let state = fixture
        .service
        .acquire(request("racing"), expiration + 1)
        .unwrap()
        .session
        .state;
    match started {
        Ok(session) => {
            assert_eq!(session.state, "STARTING");
            assert_eq!(state, "STARTING");
            assert!(fixture
                .service
                .acquire(request("cannot-steal"), expiration + 1)
                .is_err());
        }
        Err(error) => {
            assert_eq!(error.code, "LEASE_NOT_PREPARED");
            assert_eq!(state, "ABORTED");
            assert!(fixture
                .service
                .acquire(request("new-after-expiry"), expiration + 1)
                .is_ok());
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn expired_grant_never_receives_start_permission_and_unknown_spawn_keeps_slot() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let expired = fixture.service.acquire(request("expired"), now).unwrap();
    let after_timeout = now + fixture.service.prepared_ms;
    assert_eq!(
        fixture
            .service
            .starting(starting_request(&expired, after_timeout), after_timeout)
            .unwrap_err()
            .code,
        "LEASE_EXPIRED"
    );
    let next = fixture
        .service
        .acquire(request("replacement"), after_timeout)
        .unwrap();
    fixture
        .service
        .starting(starting_request(&next, after_timeout), after_timeout)
        .unwrap();
    let uncertain = fixture
        .service
        .finish(abort(&next), true, after_timeout + 1)
        .unwrap();
    assert_eq!(uncertain.state, "SUSPECT");
    fixture.service.reconcile(true).unwrap();
    assert!(fixture
        .service
        .acquire(request("steal-after-restart"), after_timeout + 2)
        .is_err());
    let mut known_failure = abort(&next);
    known_failure.reason = Some("spawn-failed".into());
    assert_eq!(
        fixture
            .service
            .finish(known_failure, true, after_timeout + 3)
            .unwrap()
            .state,
        "FAILED"
    );
    assert!(fixture
        .service
        .acquire(request("after-confirmed-failure"), after_timeout + 4)
        .is_ok());
}

#[test]
fn quota_scope_reset_and_short_window_pressure_do_not_invent_capacity() {
    let now = now_ms();
    let policy = Policy::default();
    let mut urgent = account_fixture("urgent", now);
    urgent.buckets = vec![
        bucket("weekly", None, 20.0, now + 7_200_000, now),
        bucket("opus-weekly", Some("opus"), 100.0, now + 86_400_000, now),
    ];
    let mut later = account_fixture("later", now);
    later.buckets = vec![bucket("weekly", None, 20.0, now + 86_400_000, now)];
    let selected = scheduler::decide(
        &[urgent.clone(), later.clone()],
        &[],
        &policy,
        &intent(),
        now,
    )
    .unwrap();
    assert_eq!(selected.selected_account_id.as_deref(), Some("urgent"));
    urgent.buckets.push(bucket(
        "fable-weekly",
        Some("fable"),
        100.0,
        now + 86_400_000,
        now,
    ));
    assert_eq!(
        scheduler::decide(
            &[urgent.clone(), later.clone()],
            &[],
            &policy,
            &intent(),
            now
        )
        .unwrap()
        .selected_account_id
        .as_deref(),
        Some("later")
    );
    urgent.buckets.pop();
    urgent.buckets[0].resets_at = Some(now);
    assert_eq!(
        scheduler::decide(
            &[urgent.clone(), later.clone()],
            &[],
            &policy,
            &intent(),
            now
        )
        .unwrap()
        .selected_account_id
        .as_deref(),
        Some("later")
    );
    urgent.buckets[0].resets_at = Some(now + 72_000_000);
    later.buckets[0].resets_at = Some(now + 75_600_000);
    urgent
        .buckets
        .push(bucket("5h", None, 94.0, now + 3_600_000, now));
    assert_eq!(
        scheduler::decide(&[urgent, later], &[], &policy, &intent(), now)
            .unwrap()
            .selected_account_id
            .as_deref(),
        Some("later")
    );
}

#[test]
fn exhausted_model_bucket_blocks_only_that_model_and_is_reported_for_default_runs() {
    let fixture = Fixture::new();
    let now = now_ms();
    let mut account = account_fixture("default-account", now);
    account.buckets.push(bucket(
        "fable-weekly",
        Some("fable"),
        100.0,
        now + 86_400_000,
        now,
    ));
    fixture.save(&account);
    // 공식 CLI가 모델을 결정하는 실행은 모델 전용 소진으로 막지 않고 안내만 남깁니다.
    let mut launch = request("native-default-runs");
    launch.intent.model = aam_protocol::NATIVE_DEFAULT_MODEL.into();
    let grant = fixture.service.acquire(launch, now).unwrap();
    assert_eq!(grant.account.id, account.id);
    let mut default_intent = intent();
    default_intent.model = aam_protocol::NATIVE_DEFAULT_MODEL.into();
    let decision =
        scheduler::decide(&[account.clone()], &[], &Policy::default(), &default_intent, now)
            .unwrap();
    assert_eq!(
        decision.selected_account_id.as_deref(),
        Some("default-account")
    );
    assert!(decision.candidates[0]
        .reasons
        .iter()
        .any(|reason| reason.starts_with("MODEL_LIMIT_GUARD:") && reason.contains("fable-weekly")));
    // 소진된 모델을 직접 요청하면 그 계정을 제외합니다.
    let mut exhausted = intent();
    exhausted.model = "claude-fable-5-1".into();
    let blocked =
        scheduler::decide(&[account.clone()], &[], &Policy::default(), &exhausted, now).unwrap();
    assert!(blocked.selected_account_id.is_none());
    assert!(blocked.candidates[0]
        .reasons
        .iter()
        .any(|reason| reason.starts_with("QUOTA_EXHAUSTED:")));
    let sessions = fixture.service.snapshot().unwrap().sessions;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].account_id, account.id);
}

#[test]
fn manual_unknown_is_explicit_and_resume_never_uses_new_default() {
    let fixture = Fixture::new();
    let now = now_ms();
    let mut one = account_fixture("one", now);
    let two = account_fixture("two", now);
    one.buckets.clear();
    fixture.save(&one);
    fixture.save(&two);
    let mut manual = request("manual");
    manual.intent.account_id = Some("one".into());
    let grant = fixture.service.acquire(manual, now).unwrap();
    fixture
        .service
        .finish(abort(&grant), true, now + 1)
        .unwrap();
    let mut policy = Policy::default();
    policy
        .provider_pins
        .insert("anthropic".into(), "two".into());
    let mut resume = intent();
    resume.resume_session_id = Some(grant.session.id.clone());
    let snapshot = fixture.service.snapshot().unwrap();
    assert_eq!(
        scheduler::decide(
            &snapshot.accounts,
            &snapshot.sessions,
            &policy,
            &resume,
            now + 1
        )
        .unwrap()
        .selected_account_id
        .as_deref(),
        Some("one")
    );
    resume.account_id = Some("two".into());
    assert_eq!(
        scheduler::decide(
            &snapshot.accounts,
            &snapshot.sessions,
            &policy,
            &resume,
            now + 1
        )
        .unwrap_err()
        .code,
        "SWITCH_UNSUPPORTED"
    );
    one.enabled = false;
    let mut pinned = intent();
    pinned.account_id = Some("one".into());
    assert!(
        scheduler::decide(&[one, two], &[], &Policy::default(), &pinned, now)
            .unwrap()
            .selected_account_id
            .is_none()
    );
}

#[test]
fn same_identity_profiles_share_slots_but_equal_percent_identities_do_not() {
    let fixture = Fixture::new();
    let now = now_ms();
    let one = account_fixture("one", now);
    let mut duplicate = account_fixture("same-identity-new-profile", now);
    duplicate.identity_key = one.identity_key.clone();
    let independent = account_fixture("different-identity", now);
    fixture.save(&one);
    fixture.save(&duplicate);
    fixture.save(&independent);
    let mut first = request("first-profile");
    first.intent.account_id = Some(one.id.clone());
    fixture.service.acquire(first, now).unwrap();
    let mut second = request("second-profile");
    second.intent.account_id = Some(duplicate.id);
    assert_eq!(
        fixture.service.acquire(second, now).unwrap_err().code,
        "CAPACITY_RESERVED"
    );
    let mut separate = request("independent");
    separate.intent.account_id = Some(independent.id);
    assert!(fixture.service.acquire(separate, now).is_ok());
}

#[test]
fn rows_of_removed_tools_are_dropped_with_policy_references_on_scan() {
    let fixture = Fixture::new();
    let now = now_ms();
    let mut legacy = account_fixture("grok-legacy", now);
    legacy.tool = "grok".into();
    legacy.provider = "xai".into();
    let kept = account_fixture("claude-kept", now);
    fixture.save(&legacy);
    fixture.save(&kept);
    let revision = fixture.service.snapshot().unwrap().policy.revision;
    fixture
        .service
        .dispatch(
            "policy.update",
            serde_json::json!({
                "expectedRevision": revision,
                "providerPins": {"xai": "grok-legacy", "anthropic": "claude-kept"},
                "accountPriority": ["grok-legacy", "claude-kept"],
                "projectAllowlist": {"grok-legacy": [fixture.directory.to_string_lossy()]}
            }),
        )
        .unwrap();
    let before = vec![legacy, kept.clone()];
    let scan = aam_adapters::ScanResult {
        accounts: vec![kept],
        tools: vec![],
        notices: vec![],
        merged_observation_ids: Default::default(),
    };
    fixture.service.apply_scan(before, scan).unwrap();
    let snapshot = fixture.service.snapshot().unwrap();
    assert!(snapshot.accounts.iter().all(|account| account.tool != "grok"));
    assert_eq!(snapshot.policy.revision, revision + 2);
    assert_eq!(snapshot.policy.account_priority, vec!["claude-kept".to_owned()]);
    assert!(!snapshot.policy.provider_pins.values().any(|id| id == "grok-legacy"));
    assert!(!snapshot.policy.project_allowlist.contains_key("grok-legacy"));
}

#[test]
fn refresh_progress_exposes_account_updates_without_completing_or_staling_other_accounts() {
    let fixture = Fixture::new();
    let now = now_ms();
    let native = account_fixture("native", now);
    let mut observed = account_fixture("observed", now);
    observed.tool = "omp".into();
    observed.can_launch = false;
    fixture.save(&native);
    fixture.save(&observed);
    fixture.service.refreshing.store(true, Ordering::Release);
    let mut incoming = native.clone();
    incoming.buckets[0].used_percent = Some(55.0);
    incoming.last_checked_at = now + 1;
    let published = fixture.service.publish_account(Some(&native), &incoming).unwrap().unwrap();
    let snapshot = fixture.service.snapshot().unwrap();
    assert!(snapshot.refreshing);
    assert_eq!(snapshot.last_refresh_at, None);
    assert_eq!(snapshot.accounts.iter().find(|account| account.id == "native").unwrap().buckets[0].used_percent, Some(55.0));
    assert_eq!(snapshot.accounts.iter().find(|account| account.id == "observed").unwrap().buckets[0].status, "known");
    fixture.service.update_account(AccountUpdate { id: native.id.clone(), enabled: Some(false), max_concurrency: None, label: None }).unwrap();
    incoming.buckets[0].used_percent = Some(65.0);
    fixture.service.apply_scan(vec![published, observed.clone()], aam_adapters::ScanResult {
        accounts: vec![incoming, observed], tools: vec![], notices: vec![], merged_observation_ids: vec![],
    }).unwrap();
    let snapshot = fixture.service.snapshot().unwrap();
    let native = snapshot.accounts.iter().find(|account| account.id == "native").unwrap();
    assert_eq!(native.buckets[0].used_percent, Some(65.0));
    assert!(!native.enabled);
    assert!(snapshot.last_refresh_at.is_some());
}

#[test]
fn refresh_progress_cannot_overwrite_a_concurrently_registered_identity() {
    let fixture = Fixture::new();
    let now = now_ms();
    let original = account_fixture("account", now);
    fixture.save(&original);
    let mut changed = original.clone();
    changed.identity_key = Some("new-registration".into());
    changed.last_checked_at = now + 2;
    changed.buckets[0].used_percent = Some(15.0);
    fixture.save(&changed);
    let mut late = original.clone();
    late.buckets[0].used_percent = Some(99.0);
    assert!(fixture.service.publish_account(Some(&original), &late).unwrap().is_none());
    fixture.service.apply_scan(vec![original], aam_adapters::ScanResult {
        accounts: vec![late], tools: vec![], notices: vec![], merged_observation_ids: vec![],
    }).unwrap();
    let snapshot = fixture.service.snapshot().unwrap();
    let account = snapshot.accounts.iter().find(|account| account.id == changed.id).unwrap();
    assert_eq!(account.identity_key, changed.identity_key);
    assert_eq!(account.buckets[0].used_percent, Some(15.0));
}

#[test]
fn snapshot_reads_all_held_sessions_and_only_recent_history_without_account_bodies() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture.service.acquire(request("template"), now).unwrap();
    let template = lease(&fixture.service.lock().unwrap().connection, &grant.session.id).unwrap();
    let states = ["PREPARED", "STARTING", "ACTIVE", "SUSPECT", "ORPHANED"];
    {
        let store = fixture.service.lock().unwrap();
        for index in 0..260i64 {
            let mut record = template.clone();
            record.session.id = format!("history-{index}");
            record.session.request_id = format!("history-request-{index}");
            // 용량 상태는 오래된 갱신 시각에도 모두 보여야 하고, 종료 이력은 최근 200개만 보인다.
            let held = (index as usize) < states.len();
            record.session.state = if held { states[index as usize].into() } else if index % 2 == 0 { "EXITED".into() } else { "SOMETHING_NEW".into() };
            record.session.updated_at = if held { 1 } else { now + index };
            insert_lease(&store.connection, &record, "client").unwrap();
        }
        // 조회에 쓰지 않는 열이 깨져 있어도 상태 조회는 읽지 않는다.
        store.connection.execute("UPDATE leases SET account_body='not-json'", []).unwrap();
    }
    let snapshot = fixture.service.snapshot().unwrap();
    let held = snapshot.sessions.iter().filter(|session| scheduler::holds_capacity(&session.state)).count();
    // 템플릿 세션(PREPARED)과 5개 용량 상태 행이 모두 남는다.
    assert_eq!(held, 6);
    assert_eq!(snapshot.sessions.len() - held, 200);
    assert!(snapshot.sessions.iter().any(|session| session.state == "SOMETHING_NEW"));
    let newest = snapshot.sessions.iter().filter(|session| !scheduler::holds_capacity(&session.state)).map(|session| session.updated_at).min().unwrap();
    assert_eq!(newest, now + 60);
    assert!(snapshot.sessions.windows(2).all(|pair| pair[0].updated_at >= pair[1].updated_at));
    // 전체 이력은 저장소에 그대로 남아 전체 조회 경로(손상된 열 포함)가 계속 그것을 읽는다.
    let total: i64 = fixture.service.lock().unwrap().connection.query_row("SELECT COUNT(*) FROM leases", [], |row| row.get(0)).unwrap();
    assert_eq!(total, 261);
    assert!(leases(&fixture.service.lock().unwrap().connection).is_err());
}

#[test]
fn reconciliation_expires_only_prepared_leases_and_ignores_unused_history() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture.service.acquire(request("pending-expiry"), now).unwrap();
    let template = lease(&fixture.service.lock().unwrap().connection, &grant.session.id).unwrap();
    {
        let store = fixture.service.lock().unwrap();
        store.connection.execute("UPDATE leases SET expires_at=?2 WHERE id=?1", rusqlite::params![grant.session.id, now - 1]).unwrap();
        let mut live = template.clone();
        live.session.id = "uncertain-live".into();
        live.session.request_id = "uncertain-live-request".into();
        live.session.state = "ACTIVE".into();
        insert_lease(&store.connection, &live, "client").unwrap();
        let mut old = template.clone();
        old.session.id = "old-history".into();
        old.session.request_id = "old-history-request".into();
        old.session.state = "EXITED".into();
        insert_lease(&store.connection, &old, "client").unwrap();
        store.connection.execute("UPDATE leases SET account_body='not-json' WHERE id='old-history'", []).unwrap();
    }
    fixture.service.reconcile(false).unwrap();
    let store = fixture.service.lock().unwrap();
    assert_eq!(lease(&store.connection, &grant.session.id).unwrap().session.state, "ABORTED");
    assert!(scheduler::holds_capacity(&lease(&store.connection, "uncertain-live").unwrap().session.state));
    assert_eq!(store.connection.query_row("SELECT COUNT(*) FROM leases WHERE id='old-history'", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
}

#[test]
fn final_merge_keeps_observation_rows_the_user_changed_or_reregistered_during_the_scan() {
    let fixture = Fixture::new();
    let now = now_ms();
    let mut excluded = account_fixture("excluded-observation", now);
    excluded.tool = "omp".into();
    excluded.can_launch = false;
    let mut registered = account_fixture("registered-observation", now);
    registered.tool = "omp".into();
    registered.can_launch = false;
    let mut untouched = account_fixture("untouched-observation", now);
    untouched.tool = "omp".into();
    untouched.can_launch = false;
    for account in [&excluded, &registered, &untouched] {
        fixture.save(account);
    }
    let before = vec![excluded.clone(), registered.clone(), untouched.clone()];
    // 조회 중 사용자가 제외하고, 다른 쪽은 재등록한다.
    fixture.service.update_account(AccountUpdate { id: excluded.id.clone(), enabled: Some(false), max_concurrency: None, label: None }).unwrap();
    let mut reregistered = registered.clone();
    reregistered.identity_key = Some("new-registration".into());
    reregistered.last_checked_at = now + 5;
    fixture.save(&reregistered);
    fixture.service.apply_scan(before, aam_adapters::ScanResult {
        accounts: vec![],
        tools: vec![],
        notices: vec![],
        merged_observation_ids: vec![excluded.id.clone(), registered.id.clone(), untouched.id.clone()],
    }).unwrap();
    let snapshot = fixture.service.snapshot().unwrap();
    let kept = snapshot.accounts.iter().find(|account| account.id == excluded.id).unwrap();
    assert!(!kept.enabled);
    let kept = snapshot.accounts.iter().find(|account| account.id == registered.id).unwrap();
    assert_eq!(kept.identity_key.as_deref(), Some("new-registration"));
    // 바뀌지 않은 병합 관측은 지금까지처럼 제거된다.
    assert!(snapshot.accounts.iter().all(|account| account.id != untouched.id));
}

#[test]
fn uninstall_and_admission_are_atomic_and_permit_is_required_to_cancel() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let barrier = Arc::new(Barrier::new(3));
    let service = Arc::clone(&fixture.service);
    let acquire_barrier = Arc::clone(&barrier);
    let acquire = std::thread::spawn(move || {
        acquire_barrier.wait();
        service.acquire(request("during-uninstall"), now)
    });
    let service = Arc::clone(&fixture.service);
    let uninstall_barrier = Arc::clone(&barrier);
    let uninstall = std::thread::spawn(move || {
        uninstall_barrier.wait();
        service.prepare_uninstall(serde_json::json!({}))
    });
    barrier.wait();
    let grant = acquire.join().unwrap();
    let permit = uninstall.join().unwrap();
    assert_ne!(grant.is_ok(), permit.is_ok());
    if let Ok(permit) = permit {
        assert_eq!(grant.unwrap_err().code, "ADMISSION_DISABLED");
        assert_eq!(
            fixture
                .service
                .cancel_uninstall(serde_json::json!({"permit":"not-the-permit"}))
                .unwrap_err()
                .code,
            "UNINSTALL_PERMIT_MISMATCH"
        );
        fixture
            .service
            .cancel_uninstall(serde_json::json!({"permit":permit["permit"]}))
            .unwrap();
        assert!(fixture
            .service
            .acquire(request("after-cancel"), now + 1)
            .is_ok());
    } else {
        assert_eq!(permit.unwrap_err().code, "SESSION_BUSY");
    }
}

/// 앱이 재시작 필요 여부를 판단할 수 있도록 서비스는 자기 실행 파일 버전을 snapshot에 담는다.
#[test]
fn snapshot_reports_the_service_version() {
    let fixture = Fixture::new();
    let snapshot = fixture.service.snapshot().unwrap();
    assert_eq!(snapshot.service_version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    let json = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(json["serviceVersion"], env!("CARGO_PKG_VERSION"));
}

/// 자손 기록이 없는 ORPHANED 세션은 같은 부팅에서는 유지하고, 기록된 identity가 모두 이전 부팅이면 반환한다.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn orphan_without_descendant_records_is_released_only_after_reboot() {
    use std::os::unix::process::CommandExt;

    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture.service.acquire(request("orphan"), now).unwrap();
    fixture
        .service
        .starting(starting_request(&grant, now), now)
        .unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("0.1")
        .process_group(0)
        .spawn()
        .unwrap();
    let process = process_identity(child.id()).unwrap();
    assert!(child.wait().unwrap().success());
    let _ = fixture.service.started(
        Started {
            session_id: grant.session.id.clone(),
            capability: grant.capability.clone(),
            spawn_attempt_id: "one-spawn-attempt".into(),
            process,
        },
        now_ms(),
    );
    let mut unknown = abort(&grant);
    unknown.reason = Some("native-exit-background-unverified".into());
    unknown.exit_code = Some(0);
    assert_eq!(fixture.service.finish(unknown, false, now_ms()).unwrap().state, "ORPHANED");
    let rewrite = |boot: Option<&str>| {
        let store = fixture.service.lock().unwrap();
        let mut body =
            serde_json::to_value(lease(&store.connection, &grant.session.id).unwrap().session)
                .unwrap();
        let object = body.as_object_mut().unwrap();
        object.remove("backgroundProcesses");
        if let Some(boot) = boot {
            for key in ["process", "supervisor"] {
                if let Some(identity) = object.get_mut(key).and_then(|v| v.as_object_mut()) {
                    identity.insert("bootId".into(), boot.into());
                }
            }
        }
        store
            .connection
            .execute(
                "UPDATE leases SET body=?1 WHERE id=?2",
                rusqlite::params![serde_json::to_string(&body).unwrap(), &grant.session.id],
            )
            .unwrap();
    };
    // 같은 부팅: 남은 자손이 없다는 근거가 없으므로 계속 점유한다.
    rewrite(None);
    let reopened = Service::open(fixture.service.paths.clone()).unwrap();
    reopened.reconcile(true).unwrap();
    assert_eq!(reopened.snapshot().unwrap().sessions[0].state, "ORPHANED");
    assert_eq!(
        reopened.acquire(request("same-boot"), now_ms()).unwrap_err().code,
        "NO_ELIGIBLE_ACCOUNT"
    );
    drop(reopened);
    // 이전 부팅: 재부팅을 넘어 살아남는 프로세스는 없으므로 반환한다.
    rewrite(Some("00000000-0000-0000-0000-000000000000"));
    let rebooted = Service::open(fixture.service.paths.clone()).unwrap();
    rebooted.reconcile(true).unwrap();
    assert_eq!(rebooted.snapshot().unwrap().sessions[0].state, "EXITED");
    assert!(rebooted.acquire(request("after-reboot"), now_ms()).is_ok());
}

/// Windows 관리 시작 경로: 실제 자식 프로세스로 starting→started(ACTIVE)→release(EXITED).
#[cfg(windows)]
#[test]
fn windows_child_is_verified_started_and_released() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture.service.acquire(request("win-child"), now).unwrap();
    fixture.service.starting(starting_request(&grant, now), now).unwrap();
    // 실행기처럼 이름 있는 Job에 넣어 시작한다.
    let mut command = std::process::Command::new("ping");
    command.args(["-n", "3", "127.0.0.1"]).stdout(std::process::Stdio::null());
    let (mut child, _launcher_job) = aam_protocol::spawn_in_job(&mut command, false, false, true).unwrap();
    let process = process_identity(child.id()).unwrap();
    let session = fixture
        .service
        .started(
            Started {
                session_id: grant.session.id.clone(),
                capability: grant.capability.clone(),
                spawn_attempt_id: "one-spawn-attempt".into(),
                process: process.clone(),
            },
            now_ms(),
        )
        .unwrap();
    assert_eq!(session.state, "ACTIVE");
    // 부모가 아닌 identity(다른 자식의 PID를 supervisor로 쓴 경우)는 자식으로 인정하지 않는다.
    assert!(!process::is_child(&process, &process));
    assert!(child.wait().unwrap().success());
    let mut release = abort(&grant);
    release.reason = Some("native-exit-foreground-confirmed".into());
    release.exit_code = Some(0);
    release.background_processes = Some(Vec::new());
    assert_eq!(fixture.service.finish(release, false, now_ms()).unwrap().state, "EXITED");
}

/// Windows 실행기 유실: release 보고 없이 실행기가 사라져도, 서비스가 쥔 Job의 활성 프로세스가 0이 된 뒤에만
/// 슬롯을 반환한다. 손자가 살아 있는 동안에는 반환하지 않는다.
#[cfg(windows)]
#[test]
fn windows_lost_launcher_releases_only_after_every_job_process_exits() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture.service.acquire(request("win-job"), now).unwrap();
    fixture.service.starting(starting_request(&grant, now), now).unwrap();
    // cmd가 ping(약 3초)을 백그라운드로 띄우고 1초쯤 뒤 끝난다. 실행기처럼 이름 있는 Job에 넣는다.
    let mut command = std::process::Command::new("cmd");
    command
        .args(["/d", "/c", "start /b ping -n 4 127.0.0.1 & ping -n 2 127.0.0.1"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let (mut child, launcher_job) = aam_protocol::spawn_in_job(&mut command, false, false, true).unwrap();
    let process = process_identity(child.id()).unwrap();
    let session = fixture
        .service
        .started(
            Started {
                session_id: grant.session.id.clone(),
                capability: grant.capability.clone(),
                spawn_attempt_id: "one-spawn-attempt".into(),
                process,
            },
            now_ms(),
        )
        .unwrap();
    assert_eq!(session.state, "ACTIVE");
    child.wait().unwrap();
    // 실행기가 보고 없이 사라진 상황: 실행기 쪽 Job 핸들만 닫는다.
    drop(launcher_job);
    drop(child);
    fixture.service.reconcile(false).unwrap();
    let held = fixture.service.snapshot().unwrap().sessions[0].state.clone();
    assert!(held != "EXITED", "손자가 살아 있는 동안 반환하면 안 된다: {held}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        fixture.service.reconcile(false).unwrap();
        if fixture.service.snapshot().unwrap().sessions[0].state == "EXITED" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "Job이 비었는데 반환하지 않았다");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_fast_child_report_preserves_identity_until_confirmed_release() {
    use std::os::unix::process::CommandExt;

    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture
        .service
        .acquire(request("short-child"), now)
        .unwrap();
    fixture
        .service
        .starting(starting_request(&grant, now), now)
        .unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("0.1")
        .process_group(0)
        .spawn()
        .unwrap();
    let process = process_identity(child.id()).unwrap();
    assert!(child.wait().unwrap().success());
    let reported = fixture.service.started(
        Started {
            session_id: grant.session.id.clone(),
            capability: grant.capability.clone(),
            spawn_attempt_id: "one-spawn-attempt".into(),
            process: process.clone(),
        },
        now_ms(),
    );
    assert_eq!(reported.unwrap_err().code, "PROCESS_IDENTITY_UNVERIFIED");
    let snapshot = fixture.service.snapshot().unwrap();
    assert_eq!(snapshot.sessions[0].state, "SUSPECT");
    assert_eq!(snapshot.sessions[0].process.as_ref(), Some(&process));
    let mut unknown = abort(&grant);
    unknown.reason = Some("native-exit-background-unverified".into());
    unknown.exit_code = Some(0);
    let unknown = fixture.service.finish(unknown, false, now_ms()).unwrap();
    assert_eq!(unknown.state, "ORPHANED");
    // 이전 버전 JSON처럼 근거 필드가 없는 세션도 계속 용량을 점유해야 합니다.
    {
        let store = fixture.service.lock().unwrap();
        let mut body =
            serde_json::to_value(lease(&store.connection, &grant.session.id).unwrap().session)
                .unwrap();
        body.as_object_mut().unwrap().remove("backgroundProcesses");
        store
            .connection
            .execute(
                "UPDATE leases SET body=?1 WHERE id=?2",
                rusqlite::params![serde_json::to_string(&body).unwrap(), &grant.session.id],
            )
            .unwrap();
    }
    let reopened = Service::open(fixture.service.paths.clone()).unwrap();
    reopened.reconcile(true).unwrap();
    assert_eq!(reopened.snapshot().unwrap().sessions[0].state, "ORPHANED");
    assert_eq!(
        reopened
            .acquire(request("without-background-evidence"), now_ms())
            .unwrap_err()
            .code,
        "NO_ELIGIBLE_ACCOUNT"
    );
    let mut release = abort(&grant);
    release.reason = Some("native-exit-foreground-confirmed".into());
    release.exit_code = Some(0);
    release.background_processes = Some(Vec::new());
    assert_eq!(
        fixture
            .service
            .finish(release, false, now_ms())
            .unwrap()
            .state,
        "EXITED"
    );
    assert!(fixture
        .service
        .acquire(request("next-child"), now_ms())
        .is_ok());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn background_exit_evidence_survives_restart_and_waits_for_the_entire_group() {
    use std::{
        io::{BufRead, BufReader, Write},
        os::unix::process::CommandExt,
        process::{Command, Stdio},
    };

    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let grant = fixture.service.acquire(request("background"), now).unwrap();
    fixture
        .service
        .starting(starting_request(&grant, now), now)
        .unwrap();
    let first_exit = fixture.directory.join("first-exit");
    let final_exit = fixture.directory.join("final-exit");
    // 파일 게이트로 순서를 고정하고, 실패한 테스트의 자손도 스스로 종료하게 제한합니다.
    let descendant_script = r#"
printf '%s\n' "$$"
n=0
while [ ! -e "$1" ] && [ "$n" -lt 500 ]; do n=$((n + 1)); /bin/sleep 0.02; done
/bin/sh -c '
printf "%s\n" "$$"
n=0
while [ ! -e "$1" ] && [ "$n" -lt 500 ]; do n=$((n + 1)); /bin/sleep 0.02; done
' successor "$2" &
"#;
    let mut native = Command::new("/bin/sh")
        .args([
            "-c",
            "\"$@\" & read done",
            "native",
            "/bin/sh",
            "-c",
            descendant_script,
            "descendant",
        ])
        .arg(&first_exit)
        .arg(&final_exit)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let native_identity = process_identity(native.id()).unwrap();
    let mut output = BufReader::new(native.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    let descendant = process_identity(line.trim().parse().unwrap()).unwrap();
    fixture
        .service
        .started(
            Started {
                session_id: grant.session.id.clone(),
                capability: grant.capability.clone(),
                spawn_attempt_id: "one-spawn-attempt".into(),
                process: native_identity,
            },
            now_ms(),
        )
        .unwrap();
    writeln!(native.stdin.take().unwrap(), "exit").unwrap();
    assert!(native.wait().unwrap().success());
    let mut release = abort(&grant);
    release.reason = Some("native-exit-background-unverified".into());
    release.background_processes = Some(vec![descendant.clone()]);
    release.exit_code = Some(17);
    assert_eq!(
        fixture
            .service
            .finish(release, false, now_ms())
            .unwrap()
            .state,
        "ORPHANED"
    );
    let reopened = Service::open(fixture.service.paths.clone()).unwrap();
    reopened.reconcile(true).unwrap();
    assert_eq!(process::inspect(&descendant), Liveness::Alive);
    assert_eq!(
        reopened
            .acquire(request("while-descendant-live"), now_ms())
            .unwrap_err()
            .code,
        "NO_ELIGIBLE_ACCOUNT"
    );

    std::fs::write(&first_exit, b"").unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    let successor = process_identity(line.trim().parse().unwrap()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while process::inspect(&descendant) != Liveness::Dead && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(process::inspect(&descendant), Liveness::Dead);
    // 기록에 없던 후속 자손이 원래 그룹에 남아 있으면 스냅샷만으로 반환하지 않습니다.
    let reopened = Service::open(fixture.service.paths.clone()).unwrap();
    reopened.reconcile(true).unwrap();
    assert_eq!(process::inspect(&successor), Liveness::Alive);
    assert_eq!(
        reopened
            .acquire(request("while-group-live"), now_ms())
            .unwrap_err()
            .code,
        "NO_ELIGIBLE_ACCOUNT"
    );

    std::fs::write(&final_exit, b"").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while process::inspect(&successor) != Liveness::Dead && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(process::inspect(&successor), Liveness::Dead);
    let reopened = Service::open(fixture.service.paths.clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        reopened.reconcile(true).unwrap();
        let session = &reopened.snapshot().unwrap().sessions[0];
        if session.state == "EXITED" {
            assert_eq!(session.exit_code, Some(17));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "종료된 그룹의 슬롯이 반환되지 않았습니다."
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(reopened
        .acquire(request("after-background-exit"), now_ms())
        .is_ok());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn fresh_exhaustion_after_acquire_prevents_spawn() {
    let fixture = Fixture::new();
    let now = now_ms();
    let mut account = account_fixture("one", now);
    fixture.save(&account);
    let grant = fixture
        .service
        .acquire(request("quota-changed"), now)
        .unwrap();
    account.buckets[0].used_percent = Some(100.0);
    account.buckets[0].status = "exhausted".into();
    fixture.save(&account);
    assert_eq!(
        fixture
            .service
            .starting(starting_request(&grant, now), now)
            .unwrap_err()
            .code,
        "ADMISSION_CHANGED"
    );
}

#[test]
fn managed_resume_retains_native_identity_and_fences_parallel_resumes() {
    let fixture = Fixture::new();
    let now = now_ms();
    let mut account = account_fixture("one", now);
    account.max_concurrency = 2;
    fixture.save(&account);
    let original = fixture.service.acquire(request("original"), now).unwrap();
    assert_eq!(
        original.session.native_session_id.as_deref(),
        Some(original.session.id.as_str())
    );
    let mut premature = request("premature-resume");
    premature.intent.resume_session_id = Some(original.session.id.clone());
    assert_eq!(
        fixture.service.acquire(premature, now).unwrap_err().code,
        "SESSION_BUSY"
    );
    fixture
        .service
        .finish(abort(&original), true, now + 1)
        .unwrap();
    let mut resumed = request("first-resume");
    resumed.intent.resume_session_id = Some(original.session.id.clone());
    let grant = fixture.service.acquire(resumed, now + 2).unwrap();
    assert_ne!(grant.session.id, original.session.id);
    assert_eq!(
        grant.session.native_session_id,
        original.session.native_session_id
    );
    let mut simultaneous = request("parallel-resume");
    simultaneous.intent.resume_session_id = Some(original.session.id.clone());
    assert_eq!(
        fixture
            .service
            .acquire(simultaneous, now + 3)
            .unwrap_err()
            .code,
        "SESSION_BUSY"
    );
}

fn project_policy(fixture: &Fixture, allowlist: Value) -> Policy {
    let revision = fixture.service.snapshot().unwrap().policy.revision;
    serde_json::from_value(
        fixture
            .service
            .dispatch(
                "policy.update",
                serde_json::json!({
                    "expectedRevision": revision, "projectAllowlist": allowlist
                }),
            )
            .unwrap(),
    )
    .unwrap()
}

#[test]
fn project_policy_canonicalizes_roots_and_preserves_cas_and_other_preferences() {
    let fixture = Fixture::new();
    fixture.save(&account_fixture("one", now_ms()));
    let root = fixture.directory.join("project");
    std::fs::create_dir(&root).unwrap();
    let before = fixture.service.snapshot().unwrap().policy;
    let updated = project_policy(&fixture, serde_json::json!({"one": [root, root.join(".")]}));
    assert_eq!(
        updated.project_allowlist["one"],
        vec![std::fs::canonicalize(&root).unwrap().to_str().unwrap()]
    );
    assert_eq!(updated.revision, before.revision + 1);
    assert_eq!(
        fixture
            .service
            .dispatch(
                "policy.update",
                serde_json::json!({
                    "expectedRevision": before.revision, "projectAllowlist": {}
                })
            )
            .unwrap_err()
            .code,
        "POLICY_CONFLICT"
    );
    let changed: Policy = serde_json::from_value(fixture.service.dispatch("policy.update", serde_json::json!({
        "expectedRevision": updated.revision, "automatic": false, "providerPins": {"anthropic": "one"}
    })).unwrap()).unwrap();
    assert_eq!(changed.project_allowlist, updated.project_allowlist);
    let unrestricted = project_policy(&fixture, serde_json::json!({}));
    assert!(!unrestricted.automatic);
    assert_eq!(unrestricted.provider_pins["anthropic"], "one");
    assert!(!unrestricted.project_allowlist.contains_key("one"));
}

#[test]
fn project_policy_rejects_unknown_accounts_and_invalid_directory_roots_atomically() {
    let fixture = Fixture::new();
    fixture.save(&account_fixture("one", now_ms()));
    let file = fixture.directory.join("not-a-directory");
    std::fs::write(&file, b"").unwrap();
    let original = fixture.service.snapshot().unwrap().policy;
    for allowlist in [
        serde_json::json!({"missing-account": []}),
        serde_json::json!({"one": ["relative"]}),
        serde_json::json!({"one": [file]}),
        serde_json::json!({"one": [fixture.directory.join("absent")]}),
        serde_json::json!({"one": [format!("{}\u{0}", test_cwd())]}),
        serde_json::json!({"one": "not-an-array"}),
        serde_json::json!({"one": vec![test_cwd(); 65]}),
    ] {
        assert!(fixture.service.dispatch("policy.update", serde_json::json!({
            "expectedRevision": original.revision, "automatic": false, "projectAllowlist": allowlist
        })).is_err());
        let after = fixture.service.snapshot().unwrap().policy;
        assert_eq!(after.revision, original.revision);
        assert!(after.automatic);
        assert!(after.project_allowlist.is_empty());
    }
}

#[cfg(unix)]
#[test]
fn project_boundaries_reject_prefix_dotdot_and_symlink_escapes_even_when_manual() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let root = fixture.directory.join("project");
    let child = root.join("child");
    let outside = fixture.directory.join("project-other");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
    project_policy(&fixture, serde_json::json!({"one": [root]}));
    for manual in [false, true] {
        for path in [&root, &child] {
            let mut launch = request(&new_id());
            launch.intent.cwd = path.to_str().unwrap().into();
            launch.intent.account_id = manual.then(|| "one".into());
            let grant = fixture.service.acquire(launch, now).unwrap();
            fixture.service.finish(abort(&grant), true, now).unwrap();
        }
        for path in [
            outside.clone(),
            root.join("../project-other"),
            root.join("escape"),
        ] {
            let mut launch = request(&new_id());
            launch.intent.cwd = path.to_str().unwrap().into();
            launch.intent.account_id = manual.then(|| "one".into());
            assert_eq!(
                fixture.service.acquire(launch, now).unwrap_err().code,
                if manual {
                    "PROJECT_NOT_ALLOWED"
                } else {
                    "NO_ELIGIBLE_ACCOUNT"
                }
            );
        }
    }
}

#[test]
fn deny_all_blocks_manual_resume_and_child_launches_without_touching_existing_sessions() {
    let fixture = Fixture::new();
    let now = now_ms();
    let mut account = account_fixture("one", now);
    account.max_concurrency = 3;
    fixture.save(&account);
    let parent = fixture.service.acquire(request("parent"), now).unwrap();
    let original = fixture.service.acquire(request("previous"), now).unwrap();
    fixture.service.finish(abort(&original), true, now).unwrap();
    project_policy(&fixture, serde_json::json!({"one": []}));
    let mut manual = request("manual");
    manual.intent.account_id = Some("one".into());
    assert_eq!(
        fixture.service.acquire(manual, now).unwrap_err().code,
        "PROJECT_NOT_ALLOWED"
    );
    let mut child = request("child");
    child.intent.account_id = Some("one".into());
    child.intent.parent_session_id = Some(parent.session.id.clone());
    child.parent_capability = Some(parent.capability.clone());
    assert_eq!(
        fixture.service.acquire(child, now).unwrap_err().code,
        "PARENT_SESSION_UNKNOWN"
    );
    let mut resume = request("resume");
    resume.intent.resume_session_id = Some(original.session.id.clone());
    assert!(fixture.service.acquire(resume, now).is_err());
    assert_eq!(
        fixture
            .service
            .acquire(request("parent"), now)
            .unwrap()
            .session
            .state,
        "PREPARED"
    );
    project_policy(&fixture, serde_json::json!({}));
    assert!(fixture
        .service
        .acquire(request("unrestricted"), now)
        .is_ok());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn starting_rechecks_canonical_project_after_directory_is_replaced_with_symlink() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    let root = fixture.directory.join("project");
    let child = root.join("child");
    let outside = fixture.directory.join("outside");
    std::fs::create_dir_all(&child).unwrap();
    std::fs::create_dir(&outside).unwrap();
    project_policy(&fixture, serde_json::json!({"one": [root]}));
    let mut launch = request("before-path-change");
    launch.intent.cwd = child.to_str().unwrap().into();
    launch.intent.account_id = Some("one".into());
    let grant = fixture.service.acquire(launch, now).unwrap();
    std::fs::remove_dir(&child).unwrap();
    std::os::unix::fs::symlink(&outside, &child).unwrap();
    assert_eq!(
        fixture
            .service
            .starting(starting_request(&grant, now), now)
            .unwrap_err()
            .code,
        "ADMISSION_CHANGED"
    );
    std::fs::remove_file(&child).unwrap();
    std::fs::create_dir(&child).unwrap();
    let started = fixture
        .service
        .starting(starting_request(&grant, now), now)
        .unwrap();
    assert_eq!(started.state, "STARTING");
    project_policy(&fixture, serde_json::json!({"one": []}));
    assert_eq!(
        fixture
            .service
            .starting(starting_request(&grant, now), now)
            .unwrap()
            .state,
        "STARTING"
    );
}

#[test]
fn diagnostics_export_allowlists_all_strings_and_exports_full_time_filtered_history() {
    let fixture = Fixture::new();
    let now = now_ms();
    let secret = "PRIVATE_SENTINEL_email_token_path_prompt_identity";
    let mut account = account_fixture(secret, now);
    account.omp_credential_pins.push(OmpCredentialPin {
        provider: secret.into(),
        hash: secret.into(),
    });
    fixture.save(&account);
    let grant = fixture.service.acquire(request("diagnostic"), now).unwrap();
    {
        let mut store = fixture.service.lock().unwrap();
        let tx = store.connection.transaction().unwrap();
        let mut record = lease(&tx, &grant.session.id).unwrap();
        record.session.state = "EXITED".into();
        record.session.model = secret.into();
        record.session.cwd = secret.into();
        record.session.native_session_id = Some(secret.into());
        record.session.reason = Some(secret.into());
        record.session.request_id = secret.into();
        record.session.generation = secret.into();
        record.session.spawn_attempt_id = Some(secret.into());
        record.session.process = Some(ProcessIdentity {
            pid: 123,
            started_at: secret.into(),
            boot_id: secret.into(),
        });
        save_lease(&tx, &record).unwrap();
        for index in 0..201 {
            record.session.id = format!("{secret}-{index}");
            record.session.request_id = format!("{secret}-request-{index}");
            record.session.started_at = now + 1;
            insert_lease(&tx, &record, secret).unwrap();
        }
        account.provider = secret.into();
        account.tool = secret.into();
        account.email = Some(secret.into());
        account.organization = Some(secret.into());
        account.plan = Some(secret.into());
        account.profile_path = Some(secret.into());
        account.binary_path = Some(secret.into());
        account.identity_key = Some(secret.into());
        account.auth_status = secret.into();
        account.verification = secret.into();
        account.reason = Some(secret.into());
        account.buckets[0].id = secret.into();
        account.buckets[0].label = secret.into();
        account.buckets[0].model = Some(secret.into());
        account.buckets[0].source = secret.into();
        account.buckets[0].status = secret.into();
        save_account(&tx, &account).unwrap();
        set_metadata(
            &tx,
            "tools",
            &vec![ToolStatus {
                id: secret.into(),
                name: secret.into(),
                provider: secret.into(),
                binary_path: Some(secret.into()),
                version: Some(secret.into()),
                installed: true,
                isolation: secret.into(),
                reason: Some(secret.into()),
                ..Default::default()
            }],
        )
        .unwrap();
        set_metadata(
            &tx,
            "notices",
            &vec![Notice {
                id: secret.into(),
                level: secret.into(),
                title: secret.into(),
                message: secret.into(),
            }],
        )
        .unwrap();
        let mut policy = policy(&tx).unwrap();
        policy
            .project_allowlist
            .insert(secret.into(), vec![secret.into()]);
        policy
            .provider_pins
            .insert(secret.into(), secret.into());
        set_metadata(&tx, "policy", &policy).unwrap();
        tx.commit().unwrap();
    }
    let exported = fixture
        .service
        .dispatch("diagnostics.export", serde_json::json!({}))
        .unwrap();
    let serialized = exported.to_string();
    for forbidden in [
        secret,
        grant.capability.as_str(),
        grant.session.id.as_str(),
        grant.session.generation.as_str(),
        grant.account.profile_path.as_deref().unwrap(),
    ] {
        assert!(!serialized.contains(forbidden));
    }
    assert_eq!(exported["sessions"].as_array().unwrap().len(), 202);
    assert_eq!(
        exported["accounts"][0]["id"],
        exported["sessions"][0]["accountId"]
    );
    assert_eq!(exported["accounts"][0]["provider"], "unknown");
    let selected = fixture
        .service
        .dispatch(
            "diagnostics.export",
            serde_json::json!({"from": now, "to": now}),
        )
        .unwrap();
    assert_eq!(selected["sessions"].as_array().unwrap().len(), 1);
    for params in [
        serde_json::json!({"redact": false}),
        serde_json::json!({"from": -1}),
        serde_json::json!({"from": now + 1, "to": now}),
        serde_json::json!({"to": "not-a-timestamp"}),
    ] {
        assert_eq!(
            fixture
                .service
                .dispatch("diagnostics.export", params)
                .unwrap_err()
                .code,
            "INVALID_PARAMS"
        );
    }
}

fn observed_fixture(pid: u32) -> ObservedSession {
    ObservedSession {
        id: format!("observed:omp:boot:100:000001:{pid}"),
        tool: "omp".into(),
        process: ProcessIdentity {
            pid,
            started_at: "100:000001".into(),
            boot_id: "boot".into(),
        },
        parent_process: None,
        host: "orca".into(),
        cwd: Some("/external/project".into()),
        model: None,
        account_id: None,
        verification: "observed".into(),
        reason: None,
        attributions: Vec::new(),
        native_session_id: None,
    }
}

#[test]
fn external_observations_do_not_reserve_capacity_or_become_resumable_leases() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("available", now));
    let mut observed = observed_fixture(900);
    observed.attributions.push(ObservedAttribution {
        session_id: "external-session".into(),
        role: "main".into(),
        provider: "anthropic".into(),
        model: None,
        account_id: Some("available".into()),
        verification: "session-pin".into(),
        recorded_at: now,
        stop_reason: None,
        source: "session-file".into(),
        route: None,
        reason: None,
    });
    let snapshot = fixture
        .service
        .snapshot_with_observations(aam_adapters::ObservedScan {
            sessions: vec![observed.clone()],
            notices: vec![],
        })
        .unwrap();
    assert_eq!(snapshot.observed_sessions[0].id, observed.id);
    assert!(snapshot.sessions.is_empty());
    assert!(leases(&fixture.service.lock().unwrap().connection)
        .unwrap()
        .is_empty());
    // 외부 관측이 있어도 마지막 관리 슬롯을 정상 예약할 수 있습니다.
    let managed = fixture.service.acquire(request("managed"), now).unwrap();
    assert_eq!(managed.account.id, "available");
    let next = fixture
        .service
        .snapshot_with_observations(aam_adapters::ObservedScan::default())
        .unwrap();
    assert!(next.observed_sessions.is_empty());
    assert_eq!(next.sessions[0].id, managed.session.id);
    let mut resume = request("cannot-resume-observation");
    resume.intent.resume_session_id = Some(observed.id);
    assert_eq!(
        fixture.service.acquire(resume, now).unwrap_err().code,
        "RESUME_UNKNOWN"
    );
}

#[test]
fn observations_deduplicate_managed_birth_identity_not_just_pid() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("available", now));
    let managed = fixture.service.acquire(request("managed"), now).unwrap();
    let observed = observed_fixture(901);
    {
        let store = fixture.service.lock().unwrap();
        let mut record = leases(&store.connection).unwrap().remove(0);
        record.session.process = Some(observed.process.clone());
        save_lease(&store.connection, &record).unwrap();
    }
    let same = fixture
        .service
        .snapshot_with_observations(aam_adapters::ObservedScan {
            sessions: vec![observed.clone()],
            notices: vec![],
        })
        .unwrap();
    assert!(same.observed_sessions.is_empty());
    assert_eq!(same.sessions[0].id, managed.session.id);
    let mut reused = observed;
    reused.process.started_at = "101:000001".into();
    reused.id = "observed:omp:boot:101:000001:901".into();
    let new_birth = fixture
        .service
        .snapshot_with_observations(aam_adapters::ObservedScan {
            sessions: vec![reused.clone()],
            notices: vec![],
        })
        .unwrap();
    assert_eq!(new_birth.observed_sessions[0].id, reused.id);
}

#[test]
fn old_snapshots_decode_without_observations_and_failures_remain_visible() {
    let fixture = Fixture::new();
    let snapshot = fixture
        .service
        .snapshot_with_observations(aam_adapters::ObservedScan {
            sessions: vec![],
            notices: vec![Notice {
                id: "observed-session-discovery".into(),
                level: "warning".into(),
                title: "조회 불완전".into(),
                message: "실행 세션 미확인".into(),
            }],
        })
        .unwrap();
    assert_eq!(snapshot.notices[0].id, "observed-session-discovery");
    let mut old = serde_json::to_value(snapshot).unwrap();
    old.as_object_mut().unwrap().remove("observedSessions");
    assert!(serde_json::from_value::<Snapshot>(old)
        .unwrap()
        .observed_sessions
        .is_empty());
}

/// 한도 소진 뒤 이어가기: 원래 계정을 뺀 계정으로 배정하고 같은 native 대화 ID를 쓰며 원래 세션을 기록한다.
/// 이어 간 뒤의 일반 재개는 마지막 계정으로 가고, 근거(`continued_from`) 없이 계정이 바뀐 대화는 재개하지 않는다.
#[test]
fn continuing_elsewhere_moves_the_conversation_to_another_account_and_resume_follows_it() {
    let fixture = Fixture::new();
    let now = now_ms();
    fixture.save(&account_fixture("one", now));
    fixture.save(&account_fixture("two", now));
    let mut first = request("first");
    first.intent.account_id = Some("one".into());
    let original = fixture.service.acquire(first, now).unwrap();
    fixture.service.finish(abort(&original), true, now + 1).unwrap();
    let mut next = request("continue");
    next.intent.resume_session_id = Some(original.session.id.clone());
    next.intent.continue_elsewhere = true;
    let moved = fixture.service.acquire(next, now + 2).unwrap();
    assert_eq!(moved.account.id, "two");
    assert_eq!(moved.session.native_session_id, original.session.native_session_id);
    assert_eq!(moved.session.continued_from.as_deref(), Some(original.session.id.as_str()));
    fixture.service.finish(abort(&moved), true, now + 3).unwrap();
    // 지금 대화를 가진 계정(two)을 다시 고르면 이어가기가 아니다. (one으로 되돌아가는 것은 허용된다.)
    let mut same = request("same");
    same.intent.resume_session_id = Some(original.session.id.clone());
    same.intent.continue_elsewhere = true;
    same.intent.account_id = Some("two".into());
    assert_eq!(fixture.service.acquire(same, now + 4).unwrap_err().code, "CONTINUE_SAME_ACCOUNT");
    // 이어 간 대화를 그냥 재개하면 마지막 계정(two)으로 간다.
    let mut resume = request("resume");
    resume.intent.resume_session_id = original.session.native_session_id.clone();
    assert_eq!(fixture.service.acquire(resume, now + 5).unwrap().account.id, "two");
    // 근거 없이 계정이 바뀐 기록이면 재개하지 않는다.
    let mut sessions = fixture.service.snapshot().unwrap().sessions;
    for session in &mut sessions {
        session.continued_from = None;
    }
    let mut unverified = intent();
    unverified.resume_session_id = original.session.native_session_id.clone();
    assert_eq!(
        routes::original(&sessions, &unverified).unwrap_err().code,
        "RESUME_UNVERIFIED"
    );
}

/// Codex는 종료 보고 때 대화 ID를 기록한다. 다른 관리 세션이 이미 쓰는 ID는 받지 않는다.
/// 기록된 대화는 다른 Codex 계정에서 이어 갈 수 있다.
#[test]
fn codex_conversation_id_is_recorded_on_release_and_can_continue_elsewhere() {
    let fixture = Fixture::new();
    let now = now_ms();
    let codex = |id: &str| {
        let mut account = account_fixture(id, now);
        account.tool = "codex".into();
        account.provider = "openai".into();
        account
    };
    fixture.save(&codex("one"));
    fixture.save(&codex("two"));
    let mut launch = request("codex-first");
    launch.intent.tool = "codex".into();
    launch.intent.account_id = Some("one".into());
    let grant = fixture.service.acquire(launch, now).unwrap();
    assert_eq!(grant.session.native_session_id, None);
    let native = "01a0ed42-9fba-73e1-8b22-92bebc543786";
    let mut release = abort(&grant);
    release.native_session_id = Some(native.into());
    let ended = fixture.service.finish(release, true, now + 1).unwrap();
    assert_eq!(ended.native_session_id.as_deref(), Some(native));
    // 같은 ID를 다른 세션이 보고하면 기록하지 않는다.
    let mut again = request("codex-again");
    again.intent.tool = "codex".into();
    again.intent.account_id = Some("two".into());
    let other = fixture.service.acquire(again, now + 2).unwrap();
    let mut duplicate = abort(&other);
    duplicate.native_session_id = Some(native.into());
    assert_eq!(fixture.service.finish(duplicate, true, now + 3).unwrap().native_session_id, None);
    let mut next = request("codex-continue");
    next.intent.tool = "codex".into();
    next.intent.resume_session_id = Some(grant.session.id.clone());
    next.intent.continue_elsewhere = true;
    let moved = fixture.service.acquire(next, now + 4).unwrap();
    assert_eq!(moved.account.id, "two");
    assert_eq!(moved.session.native_session_id.as_deref(), Some(native));
    assert_eq!(moved.session.continued_from.as_deref(), Some(grant.session.id.as_str()));
}

/// 스냅샷의 도구 상태는 스캔이 저장한 설치 버전에, 따로 저장된 최신 버전을 붙여 오래됐는지 알려 준다.
/// 최신 버전을 확인하지 못한 도구와 설치되지 않은 도구는 오래됐다고 하지 않는다.
#[test]
fn snapshot_marks_a_tool_outdated_only_against_a_known_newer_version() {
    let fixture = Fixture::new();
    let tool = |id: &str, version: Option<&str>, installed: bool| ToolStatus { id: id.into(), version: version.map(str::to_owned), installed, ..Default::default() };
    let omp_state = |omp: ToolStatus| {
        let store = fixture.service.lock().unwrap();
        set_metadata(&store.connection, "tools", &vec![
            tool("claude", Some("2.1.328 (Claude Code)"), true),
            tool("codex", Some("codex-cli 0.154.0"), true),
            omp,
        ]).unwrap();
        set_metadata(&store.connection, tool_versions::METADATA_KEY, &tool_versions::Latest {
            checked_at: now_ms(),
            versions: [
                ("codex".to_owned(), "0.170.0".to_owned()),
                ("omp".to_owned(), "18.22.2-ojak.1".to_owned()),
                (tool_versions::OMP_UPSTREAM.to_owned(), "19.4.0".to_owned()),
            ].into(),
        }).unwrap();
        drop(store);
        let tools = fixture.service.snapshot().unwrap().tools;
        let state = |id: &str| tools.iter().find(|tool| tool.id == id).map(|tool| (tool.latest_version.clone(), tool.outdated)).unwrap();
        assert_eq!(state("codex"), (Some("0.170.0".into()), true));
        assert_eq!(state("claude"), (None, false));
        state("omp")
    };
    // 설치되지 않았거나 버전을 모르면 기존(수정본) 채널을 보여 주되 오래됐다고 하지 않는다.
    assert_eq!(omp_state(tool("omp", None, false)), (Some("18.22.2-ojak.1".into()), false));
    // Ojak 수정본은 Ojak 호환판과 비교한다.
    assert_eq!(omp_state(tool("omp", Some("omp/18.15.0-ojak.1"), true)), (Some("18.22.2-ojak.1".into()), true));
    // 원본 omp는 원본 최신과 비교한다. 뒤처진 수정본 채널을 최신이라고 권하지 않는다.
    assert_eq!(omp_state(tool("omp", Some("omp/19.3.0"), true)), (Some("19.4.0".into()), true));
    assert_eq!(omp_state(tool("omp", Some("omp/19.4.0"), true)), (Some("19.4.0".into()), false));
}
