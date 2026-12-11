//! 허브 우선과 로컬 대체(failover).
//!
//! 같은 (공급자, identity) 계정이 이 기기와 기기 허브 양쪽에 있으면 허브 것을 쓴다. 이 기기의 로그인은 쉬게 둔다:
//! gateway를 띄우지 않고, 공식 CLI 인증 조회(`native::Source::ready`)도 하지 않는다. 그래서 쉬는 로그인은 프로세스도
//! 공급자 호출도 만들지 않는다.
//!
//! 허브에 닿지 못하는 상태가 `PROMPT_AFTER_MS` 넘게 이어지면 사용자에게 "로컬로 전환할까요?"를 묻는다(앱 팝업).
//! 자동으로 넘어가지 않는다: 같은 구독을 두 곳에서 갱신하면 서로 로그인을 끊을 수 있어 사람이 정한다.
//! - 수락하면 쉬던 로컬 로그인을 깨워 허브 gateway 자리에 띄운다.
//! - 거절하면 이번 장애 동안 다시 묻지 않는다(허브가 돌아왔다 다시 끊기면 새 장애로 다시 묻는다).
//! - 허브가 다시 닿으면 로컬 전환을 끝내고 허브로 돌아간다. 진행 중인 대화는 다음 요청부터 허브 gateway로 간다.
//!
//! 상태는 메모리에만 있다. 서비스가 다시 시작하면 허브 우선으로 돌아가고, 장애가 이어지면 다시 묻는다.

/// 허브에 닿지 못한 채 이 시간이 지나면 묻는다.
pub(super) const PROMPT_AFTER_MS: i64 = 2 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(super) enum Mode {
    /// 허브 것을 쓴다(정상).
    #[default]
    Hub,
    /// 허브 장애로 사용자가 로컬 전환을 허락했다.
    Local,
}

/// 앱에 보이는 결정 상태(`hub.status`의 `failover`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Prompt {
    /// 물을 것이 없다.
    None,
    /// 허브가 `PROMPT_AFTER_MS` 넘게 닿지 않고, 로컬로 쓸 수 있는 계정이 있다. 앱이 팝업을 띄운다.
    Ask,
    /// 이번 장애에서 사용자가 "허브를 기다린다"를 골랐다.
    Declined,
    /// 로컬로 전환해 쓰는 중이다.
    Local,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Failover {
    mode: Mode,
    /// 이번 장애에서 사용자가 거절했다. 허브가 다시 닿으면 지운다.
    declined: bool,
}

impl Failover {
    pub(super) fn mode(&self) -> Mode {
        self.mode
    }

    /// 허브 조회 결과를 반영한다. 닿았으면 로컬 전환과 거절을 모두 끝낸다(허브로 돌아간다).
    /// 돌아가는 일이 생겼으면 참이다(호출자가 로그로 남긴다).
    pub(super) fn observe(&mut self, reached: bool) -> bool {
        if !reached {
            return false;
        }
        let returned = self.mode == Mode::Local;
        self.mode = Mode::Hub;
        self.declined = false;
        returned
    }

    /// 지금 앱에 보일 상태. `failing_since`는 허브 장애가 시작된 시각(닿고 있으면 `None`),
    /// `shadowed`는 허브 것에 가려 쉬고 있는 로컬 계정 수다.
    pub(super) fn prompt(&self, failing_since: Option<i64>, shadowed: usize, now: i64) -> Prompt {
        if self.mode == Mode::Local {
            return Prompt::Local;
        }
        match failing_since {
            Some(since) if shadowed > 0 && now.saturating_sub(since) >= PROMPT_AFTER_MS => {
                if self.declined { Prompt::Declined } else { Prompt::Ask }
            }
            _ => Prompt::None,
        }
    }

    /// 사용자의 답. 물을 상태가 아니면(그사이 허브가 돌아왔거나 이미 답함) 바꾸지 않고 거짓을 돌려준다.
    pub(super) fn answer(&mut self, use_local: bool, failing_since: Option<i64>, shadowed: usize, now: i64) -> bool {
        if use_local {
            // 거절한 뒤에도 사용자가 나중에 직접 로컬로 바꿀 수 있다.
            if !matches!(self.prompt(failing_since, shadowed, now), Prompt::Ask | Prompt::Declined) {
                return false;
            }
            self.mode = Mode::Local;
            self.declined = false;
            return true;
        }
        match self.prompt(failing_since, shadowed, now) {
            Prompt::Ask => {
                self.declined = true;
                true
            }
            // 로컬로 쓰다가 허브로 돌아가겠다고 하면 돌아간다. 허브가 아직 닿지 않으면 다시 거절 상태로 둔다.
            Prompt::Local => {
                self.mode = Mode::Hub;
                self.declined = true;
                true
            }
            _ => false,
        }
    }
}

impl Prompt {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Ask => "ask",
            Self::Declined => "declined",
            Self::Local => "local",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_000_000;

    #[test]
    fn asks_only_after_two_minutes_of_failure_and_only_when_a_local_login_is_waiting() {
        let failover = Failover::default();
        assert_eq!(failover.prompt(None, 3, T0), Prompt::None, "hub reachable");
        assert_eq!(failover.prompt(Some(T0), 3, T0 + PROMPT_AFTER_MS - 1), Prompt::None, "not yet two minutes");
        assert_eq!(failover.prompt(Some(T0), 3, T0 + PROMPT_AFTER_MS), Prompt::Ask);
        assert_eq!(failover.prompt(Some(T0), 0, T0 + PROMPT_AFTER_MS * 10), Prompt::None, "nothing to switch to");
    }

    #[test]
    fn accepting_switches_to_local_until_the_hub_comes_back() {
        let mut failover = Failover::default();
        let late = T0 + PROMPT_AFTER_MS;
        assert!(failover.answer(true, Some(T0), 2, late));
        assert_eq!(failover.mode(), Mode::Local);
        assert_eq!(failover.prompt(Some(T0), 2, late), Prompt::Local);
        // 장애가 이어지는 동안은 로컬 그대로다.
        assert!(!failover.observe(false));
        assert_eq!(failover.mode(), Mode::Local);
        // 허브가 돌아오면 묻지 않고 허브로 돌아간다.
        assert!(failover.observe(true));
        assert_eq!(failover.mode(), Mode::Hub);
        assert_eq!(failover.prompt(None, 2, late), Prompt::None);
    }

    #[test]
    fn declining_stays_quiet_for_this_outage_but_asks_again_after_the_next_one() {
        let mut failover = Failover::default();
        let late = T0 + PROMPT_AFTER_MS;
        assert!(failover.answer(false, Some(T0), 1, late));
        assert_eq!(failover.prompt(Some(T0), 1, late + 60 * PROMPT_AFTER_MS), Prompt::Declined);
        assert_eq!(failover.mode(), Mode::Hub);
        // 나중에 마음을 바꿔 로컬로 갈 수 있다.
        assert!(failover.clone().answer(true, Some(T0), 1, late + 1));
        // 허브가 한 번 닿으면 거절은 지워지고, 새 장애는 2분 뒤 다시 묻는다.
        failover.observe(true);
        let next = late + 10 * PROMPT_AFTER_MS;
        assert_eq!(failover.prompt(Some(next), 1, next + PROMPT_AFTER_MS), Prompt::Ask);
    }

    #[test]
    fn stale_answers_do_not_change_anything() {
        let mut failover = Failover::default();
        // 허브가 이미 돌아왔거나 아직 2분이 안 됐으면 답을 받지 않는다.
        assert!(!failover.answer(true, None, 2, T0));
        assert!(!failover.answer(true, Some(T0), 2, T0 + 1));
        assert!(!failover.answer(false, None, 2, T0));
        assert_eq!(failover.mode(), Mode::Hub);
        // 로컬로 쓰는 중에 "허브로 돌아가기"를 고르면 허브로 돌아가고, 같은 장애에서는 다시 묻지 않는다.
        let late = T0 + PROMPT_AFTER_MS;
        failover.answer(true, Some(T0), 2, late);
        assert!(failover.answer(false, Some(T0), 2, late + 1));
        assert_eq!(failover.mode(), Mode::Hub);
        assert_eq!(failover.prompt(Some(T0), 2, late + 2), Prompt::Declined);
    }
}
