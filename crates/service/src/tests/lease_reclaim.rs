use super::*;
use serde_json::json;

fn reclaim(fixture: &Fixture, id: &str) -> Result<Value, ApiError> {
    fixture.service.dispatch("lease.reclaim", json!({ "sessionId": id }))
}
/// 슬롯을 쥔 lease를 만들고 상태와 기록된 프로세스를 직접 정한다.
fn held(
    fixture: &Fixture,
    name: &str,
    state: &str,
    process: Option<ProcessIdentity>,
    supervisor: Option<ProcessIdentity>,
    background: Option<Vec<ProcessIdentity>>,
) -> String {
    let now = now_ms();
    if accounts(&fixture.service.lock().unwrap().connection).unwrap().is_empty() {
        fixture.save(&account_fixture("one", now));
    }
    let grant = fixture.service.acquire(request(name), now).unwrap();
    let store = fixture.service.lock().unwrap();
    let mut record = lease(&store.connection, &grant.session.id).unwrap();
    record.session.state = state.into();
    record.session.process = process;
    record.session.supervisor = supervisor;
    record.session.background_processes = background;
    save_lease(&store.connection, &record).unwrap();
    grant.session.id
}
fn state_of(fixture: &Fixture, id: &str) -> Session {
    lease(&fixture.service.lock().unwrap().connection, id).unwrap().session
}
/// 이미 끝난 프로세스의 identity(같은 pid·birth로는 다시 살아 있을 수 없다).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn dead_identity() -> ProcessIdentity {
    let mut child = std::process::Command::new("/bin/sleep").arg("0.05").spawn().unwrap();
    let identity = process_identity(child.id()).unwrap();
    child.wait().unwrap();
    identity
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn reclaim_frees_a_suspect_or_orphaned_lease_only_when_every_recorded_process_is_dead() {
    for state in ["SUSPECT", "ORPHANED"] {
        let fixture = Fixture::new();
        let id = held(&fixture, state, state, Some(dead_identity()), Some(dead_identity()), Some(vec![dead_identity()]));
        let result = reclaim(&fixture, &id).unwrap();
        assert_eq!(result["state"], "EXITED", "{state}");
        assert_eq!(result["reason"], "사용자가 프로세스 종료를 확인한 뒤 직접 해제했어요.");
        let stored = state_of(&fixture, &id);
        assert_eq!(stored.state, "EXITED");
        // 슬롯이 돌아와 같은 계정에 새 대화를 배정할 수 있다.
        fixture.service.acquire(request("after-reclaim"), now_ms()).unwrap();
    }
    // 실행기만 기록된 경우(자식 identity 없음)도 기록된 것이 모두 종료면 해제한다.
    let fixture = Fixture::new();
    let id = held(&fixture, "supervisor-only", "ORPHANED", None, Some(dead_identity()), None);
    assert_eq!(reclaim(&fixture, &id).unwrap()["state"], "EXITED");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn reclaim_is_refused_when_any_recorded_process_is_alive_or_unknown() {
    let alive = process_identity(std::process::id()).unwrap();
    let cases: Vec<(Option<ProcessIdentity>, Option<ProcessIdentity>, Option<Vec<ProcessIdentity>>)> = vec![
        (Some(alive.clone()), Some(dead_identity()), None),
        (Some(dead_identity()), Some(alive.clone()), None),
        (Some(dead_identity()), Some(dead_identity()), Some(vec![dead_identity(), alive.clone()])),
    ];
    for (index, (process, supervisor, background)) in cases.into_iter().enumerate() {
        let fixture = Fixture::new();
        let id = held(&fixture, "alive", "SUSPECT", process, supervisor, background);
        let before = state_of(&fixture, &id);
        let error = reclaim(&fixture, &id).unwrap_err();
        assert_eq!(error.code, "LEASE_PROCESS_ALIVE", "case {index}");
        assert_eq!(error.message, "이 대화의 프로세스가 아직 실행 중이거나 종료를 확인하지 못했어요. 해당 터미널을 닫은 뒤 다시 시도해 주세요.");
        let after = state_of(&fixture, &id);
        assert_eq!((after.state.as_str(), after.updated_at), ("SUSPECT", before.updated_at), "case {index}");
    }
}

#[test]
fn reclaim_is_refused_for_active_leases_unknown_ids_and_leases_without_a_recorded_process() {
    let fixture = Fixture::new();
    let id = held(&fixture, "active", "ACTIVE", None, None, None);
    assert_eq!(reclaim(&fixture, &id).unwrap_err().code, "LEASE_NOT_RECLAIMABLE");
    assert_eq!(state_of(&fixture, &id).state, "ACTIVE");
    assert_eq!(reclaim(&fixture, "missing").unwrap_err().code, "SESSION_NOT_FOUND");
    assert_eq!(
        fixture.service.dispatch("lease.reclaim", json!({ "sessionId": id, "capability": "x" })).unwrap_err().code,
        "INVALID_PARAMS"
    );

    // 기록된 프로세스가 하나도 없으면 종료를 증명할 수 없다. 백그라운드 기록만 있어도 마찬가지다.
    let fixture = Fixture::new();
    let none = held(&fixture, "none", "SUSPECT", None, None, None);
    assert_eq!(reclaim(&fixture, &none).unwrap_err().code, "LEASE_PROCESS_ALIVE");
    assert_eq!(state_of(&fixture, &none).state, "SUSPECT");
    let background_only = ProcessIdentity { pid: 999_999, started_at: "1".into(), boot_id: "boot".into() };
    let fixture = Fixture::new();
    let only = held(&fixture, "background-only", "ORPHANED", None, None, Some(vec![background_only]));
    assert_eq!(reclaim(&fixture, &only).unwrap_err().code, "LEASE_PROCESS_ALIVE");
    assert_eq!(state_of(&fixture, &only).state, "ORPHANED");

    // 끝난 lease는 해제 대상이 아니다.
    let fixture = Fixture::new();
    let done = held(&fixture, "done", "EXITED", None, None, None);
    assert_eq!(reclaim(&fixture, &done).unwrap_err().code, "LEASE_NOT_RECLAIMABLE");
}

#[test]
fn busy_messages_point_to_release_only_when_every_blocking_lease_is_uncertain() {
    let fixture = Fixture::new();
    let id = held(&fixture, "suspect-busy", "SUSPECT", None, None, None);
    for error in [
        fixture.service.dispatch("account.remove", json!({ "id": "one" })).unwrap_err(),
        fixture.service.dispatch("service.prepareUninstall", json!({})).unwrap_err(),
    ] {
        assert_eq!(error.code, "SESSION_BUSY");
        assert!(error.message.contains(&format!("aam session release {id}")), "{}", error.message);
        assert!(error.message.contains("이미 사라졌을 수"), "{}", error.message);
    }
    // 진행 중인 대화가 하나라도 섞이면 종료만 기다리라고 안내한다.
    let fixture = Fixture::new();
    let mut account = account_fixture("one", now_ms());
    account.max_concurrency = 2;
    fixture.save(&account);
    held(&fixture, "suspect-mixed", "SUSPECT", None, None, None);
    held(&fixture, "active-mixed", "ACTIVE", None, None, None);
    for error in [
        fixture.service.dispatch("account.remove", json!({ "id": "one" })).unwrap_err(),
        fixture.service.dispatch("service.prepareUninstall", json!({})).unwrap_err(),
    ] {
        assert_eq!(error.code, "SESSION_BUSY");
        assert!(!error.message.contains("aam session release"), "{}", error.message);
    }
}
