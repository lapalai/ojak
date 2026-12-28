//! 버전 교대에서 이 서비스가 맡는 쪽(`aam_protocol::handoff`).
//!
//! 물러나는 서비스는 이미 받은 요청만 끝낸다. 계정 배정·공식 CLI 로그인 갱신·초기화권 사용처럼 한 번에 하나만 해야 하는 일은
//! 멈춘 것을 확인한 뒤에야 넘긴다. 확인하지 못하면 교대를 거절하고 하던 대로 일한다.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// 배경 작업의 스위치. 멈춘 뒤에는 새 작업이 시작되지 않고, 하던 작업이 끝났는지 셀 수 있다.
#[derive(Default)]
pub(crate) struct Quiesce {
    stopped: AtomicBool,
    busy: AtomicUsize,
    /// 로그인 갱신 권한을 넘겼다. 기다리던 내부 인증 연결도 닫는다.
    retired: AtomicBool,
}
pub(crate) struct Work<'a>(&'a Quiesce);
impl Drop for Work<'_> {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Quiesce {
    pub(crate) fn begin(&self) -> Option<Work<'_>> {
        self.busy.fetch_add(1, Ordering::SeqCst);
        let work = Work(self);
        (!self.stopped()).then_some(work)
    }
    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
    pub(crate) fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
    #[cfg(unix)]
    fn set(&self, stopped: bool) {
        self.stopped.store(stopped, Ordering::SeqCst);
    }
    #[cfg(unix)]
    fn idle(&self) -> bool {
        self.busy.load(Ordering::SeqCst) == 0
    }
}

/// 이 PID가 교대 중 겹쳐 있는 서비스일 수 있는지. Windows는 수명 잠금이 하나뿐이라 다른 서비스가 살아 있을 수 없다.
pub(crate) fn overlapping(pid: u32) -> bool {
    // SAFETY: 신호 0은 존재만 확인한다.
    #[cfg(unix)]
    return i32::try_from(pid).is_ok_and(|pid| pid > 0 && unsafe { libc::kill(pid, 0) } == 0);
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

impl crate::Service {
    /// `service.handoff`: 지금 설치된 실행 파일로 무중단 교대를 시작한다. 결과는 `serviceStartedAt`·`serviceVersion`으로 확인한다.
    pub(crate) fn request_handoff(&self) -> Result<serde_json::Value, aam_protocol::ApiError> {
        #[cfg(unix)]
        if let Some(link) = self.link.get() {
            link.request_handoff()?;
            return Ok(serde_json::json!({ "accepted": true }));
        }
        Err(aam_protocol::ApiError::new("HANDOFF_UNSUPPORTED", "이 서비스는 무중단으로 바꿀 수 없어요."))
    }
}

#[cfg(unix)]
pub(crate) struct Member {
    pub service: std::sync::Arc<crate::Service>,
    /// 처리 중인 RPC 수.
    pub rpc: std::sync::Arc<AtomicUsize>,
}

#[cfg(unix)]
fn within(limit: std::time::Duration, done: impl Fn() -> bool) -> bool {
    let until = std::time::Instant::now() + limit;
    while !done() {
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    true
}

#[cfg(unix)]
impl aam_protocol::handoff::Generation for Member {
    fn drain(&self) -> bool {
        use std::time::Duration;
        let service = &self.service;
        // 배경 작업(계정 조회·초기화권 사용)은 최대 수십 초 걸린다. 끝날 때까지 요청은 평소처럼 받는다.
        service.quiesce.set(true);
        let quiet = within(Duration::from_secs(25), || service.quiesce.idle());
        if quiet {
            // 여기부터 새 연결은 커널 대기열에 선다. 짧게 끝낸다.
            service.gate.close();
            let bridge = service.bridge.get();
            let settled = || self.rpc.load(Ordering::SeqCst) == 0 && bridge.is_none_or(|bridge| bridge.refreshes_idle());
            // 권한을 내려놓은 뒤 한 번 더 본다. 그 직전에 long-poll이 갱신을 시작했을 수 있다.
            let released = within(Duration::from_secs(4), settled) && {
                service.quiesce.retired.store(true, Ordering::SeqCst);
                within(Duration::from_secs(2), settled)
            };
            if released {
                if let Some(bridge) = bridge {
                    bridge.save_runtime(true);
                }
                return true;
            }
        }
        service.quiesce.retired.store(false, Ordering::SeqCst);
        service.gate.open();
        service.quiesce.set(false);
        false
    }
    fn resume(&self) {
        let service = &self.service;
        service.settle_dead_requests();
        // 새 서비스가 잠깐 맡은 동안 바뀐 대화·중계 프로세스를 이어받는다.
        if let Some(bridge) = service.bridge.get() {
            bridge.reload_runtime();
        }
        service.quiesce.retired.store(false, Ordering::SeqCst);
        service.gate.open();
        service.quiesce.set(false);
    }
    fn idle(&self) -> bool {
        self.rpc.load(Ordering::SeqCst) == 0 && self.service.bridge.get().is_none_or(|bridge| bridge.connections_idle())
    }
}
