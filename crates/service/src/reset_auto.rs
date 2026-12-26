//! Codex 초기화권 자동 사용(`codexAutoReset`, 기본 꺼짐). 초기화권을 가진 로그인이 있는 기기(허브) 한 곳에서만 켠다.
//! 판단은 여기서 하고, 실제 사용은 수동 사용과 같은 `reset_redeem`(단일 사용 확인·물리 계정 관문·제출 전 기록)만 거친다.
use super::*;
use aam_protocol::QuotaBucket;
use std::collections::HashMap;

/// 판단 주기. 초기화권 목록은 `INVENTORY_MS`마다만 다시 읽고, 그 사이에는 저장된 한도 관측만 본다.
pub(crate) const TICK_MS: u64 = 60_000;
const INVENTORY_MS: i64 = 15 * 60_000;
/// 주간 한도가 이 시간 안에 저절로 리셋되면 초기화권을 아낀다(초기화권이 그 전에 만료되면 쓴다).
const NATURAL_RESET_MS: i64 = 12 * 3_600_000;
/// 만료가 이만큼 남았고 주간 한도를 이만큼 썼으면, 다 쓰지 않았어도 한 번 시도한다.
const LAST_CALL_MS: i64 = 15 * 60_000;
const LAST_CALL_USED: f64 = 50.0;
/// 공급자가 거절했거나 방금 사용한 뒤 다시 판단하기까지의 간격.
const RETRY_MS: i64 = 30 * 60_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
    Exhausted,
    /// 소진 전이라 공급자가 거절할 수 있다. 거절되면 이 초기화권은 소진됐을 때만 다시 쓴다.
    Expiring,
}

fn spendable(credit: &ResetCredit, now: i64) -> bool {
    credit.program == "codex_rate_limits" && credit.usable && credit.remaining_count > 0 && credit.expires_at.is_none_or(|at| at > now)
}

/// 쓸 수 있는 초기화권 중 가장 먼저 만료되는 것의 만료 시각. 만료 시각이 없는 초기화권은 서두를 이유가 없어 뺀다.
fn soonest_expiry(credits: &[ResetCredit], now: i64) -> Option<i64> {
    credits.iter().filter(|credit| spendable(credit, now)).filter_map(|credit| credit.expires_at).min()
}

/// 지금 쓸 초기화권과 그 이유. 신선한 공용 주간 한도 관측이 없으면 쓰지 않는다. 5시간 한도와 모델 전용 한도만으로는 쓰지 않는다.
pub(super) fn decide<'a>(credits: &'a [ResetCredit], last: Option<&ResetOperation>, buckets: &[QuotaBucket], fresh_ms: i64, now: i64) -> Option<(&'a ResetCredit, Why)> {
    let credit = credits.iter().filter(|credit| spendable(credit, now)).min_by_key(|credit| credit.expires_at.unwrap_or(i64::MAX))?;
    let (used, reset, observed_at) = buckets
        .iter()
        .filter(|bucket| bucket.model.is_none() && !crate::scheduler::short_window(bucket) && bucket.observed_at <= now && now - bucket.observed_at <= fresh_ms)
        .filter_map(|bucket| Some((bucket.used_percent?, bucket.resets_at.filter(|reset| *reset > now)?, bucket.observed_at)))
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    if let Some(last) = last {
        // 방금 쓴 결과가 한도 관측에 반영되기 전에는 낡은 100%를 보고 다음 초기화권까지 쓰지 않는다.
        if blocked(&last.state) || now - last.updated_at < RETRY_MS || (last.state == "succeeded" && observed_at <= last.updated_at) {
            return None;
        }
    }
    let expires_before = |at: i64| credit.expires_at.is_some_and(|expires| expires <= at);
    if used >= 100.0 {
        return (reset - now > NATURAL_RESET_MS || expires_before(reset)).then_some((credit, Why::Exhausted));
    }
    let refused = last.is_some_and(|last| last.credit_id == credit.id && last.state == "declined");
    (used >= LAST_CALL_USED && expires_before(now + LAST_CALL_MS) && !refused).then_some((credit, Why::Expiring))
}

struct Seen { read_at: i64, credits: Vec<ResetCredit>, last: Option<ResetOperation> }

/// 백그라운드 스레드 하나가 쥐는 상태. 계정별 마지막 초기화권 조회 결과.
#[derive(Default)]
pub(crate) struct Auto { seen: HashMap<String, Seen> }

impl Service {
    pub(crate) fn reset_auto_tick(self: &Arc<Self>, auto: &mut Auto) {
        let Some(bridge) = self.bridge.get() else { return };
        let Ok((policy, accounts)) = self.lock().and_then(|store| Ok((policy(&store.connection)?, accounts(&store.connection)?))) else { return };
        if !policy.codex_auto_reset {
            auto.seen.clear();
            bridge.set_coupons(HashMap::new());
            return;
        }
        let fresh_ms = policy.stale_after_seconds.saturating_mul(1000).min(i64::MAX as u64) as i64;
        // omp에 직접 로그인된 계정은 omp가 스스로 초기화권을 쓸 수 있어 제외한다.
        let accounts: Vec<Account> = accounts.into_iter().filter(|account| account.tool == "codex" && account.enabled && account.auth_status == "authenticated").collect();
        auto.seen.retain(|id, _| accounts.iter().any(|account| &account.id == id));
        for account in &accounts {
            if auto.seen.get(&account.id).is_none_or(|seen| now_ms() - seen.read_at >= INVENTORY_MS) {
                self.reset_look(auto, &account.id);
            }
            let wanted = |auto: &Auto| auto.seen.get(&account.id).and_then(|seen| decide(&seen.credits, seen.last.as_ref(), &account.buckets, fresh_ms, now_ms()).map(|(credit, why)| (credit.id.clone(), why)));
            if wanted(auto).is_none() { continue; }
            // 쓰기 직전에 다시 읽어 확인(quote)을 새로 받고 같은 판단이 나올 때만 쓴다.
            let Some(quote_id) = self.reset_look(auto, &account.id) else { continue };
            let Some((credit_id, why)) = wanted(auto) else { continue };
            let result = self.reset_redeem(RedeemRequest { account_id: account.id.clone(), quote_id, credit_id, request_id: new_id(), confirmed: true });
            let (state, code) = match &result { Ok(operation) => (operation.state.as_str(), operation.code.as_str()), Err(error) => ("error", error.code.as_str()) };
            bridge.log_coupon(account, if why == Why::Exhausted { "exhausted" } else { "expiring" }, state, code);
            // 다음 판단이 이 사용 기록을 보도록 목록을 다시 읽는다. 실패하면 아래 빈 목록이라 쓰지 않는다.
            self.reset_look(auto, &account.id);
        }
        let now = now_ms();
        bridge.set_coupons(auto.seen.iter().filter_map(|(id, seen)| Some((id.clone(), soonest_expiry(&seen.credits, now)?))).collect());
    }

    /// 초기화권 목록을 새로 읽어 담고 확인 ID를 돌려준다. 조회에 실패하면 빈 목록으로 두고 다음 주기에 다시 읽는다.
    fn reset_look(self: &Arc<Self>, auto: &mut Auto, id: &str) -> Option<String> {
        let read = self.reset_read(ReadRequest { account_id: id.into(), refresh: true }).ok().filter(|inventory| inventory.state == "known");
        let (quote, credits, last) = read.map_or((None, Vec::new(), None), |inventory| (inventory.quote_id, inventory.credits, inventory.operation));
        auto.seen.insert(id.into(), Seen { read_at: now_ms(), credits, last });
        quote
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const HOUR: i64 = 3_600_000;
    const NOW: i64 = 1_800_000_000_000;
    const FRESH: i64 = 900_000;
    fn credit(id: &str, expires_in: Option<i64>) -> ResetCredit {
        ResetCredit { id: id.into(), program: "codex_rate_limits".into(), remaining_count: 1, usable: true, expires_at: expires_in.map(|after| NOW + after), starts_at: None,
            clears: vec![], requires_limit: true, status: "available".into(), reset_type: "provider".into(), gives_back_weekly: false, blocking: vec![], unavailable_reason: None, cooldown_until: None }
    }
    fn window(label: &str, used: f64, resets_in: i64) -> QuotaBucket {
        QuotaBucket { id: label.into(), label: label.into(), model: None, used_percent: Some(used), resets_at: Some(NOW + resets_in), observed_at: NOW - 60_000, source: "t".into(), status: "known".into() }
    }
    fn operation(state: &str, credit: &str, ago: i64) -> ResetOperation {
        ResetOperation { request_id: "r".into(), account_id: "a".into(), credit_id: credit.into(), state: state.into(), code: state.into(), started_at: NOW - ago, updated_at: NOW - ago }
    }
    fn pick(credits: &[ResetCredit], last: Option<&ResetOperation>, buckets: &[QuotaBucket]) -> Option<(String, Why)> {
        decide(credits, last, buckets, FRESH, NOW).map(|(credit, why)| (credit.id.clone(), why))
    }

    #[test]
    fn an_exhausted_week_spends_the_soonest_expiring_coupon_unless_it_resets_soon_anyway() {
        let coupons = [credit("late", Some(200 * HOUR)), credit("never", None), credit("soon", Some(100 * HOUR))];
        assert_eq!(pick(&coupons, None, &[window("주간", 100.0, 72 * HOUR)]), Some(("soon".into(), Why::Exhausted)));
        assert_eq!(pick(&coupons, None, &[window("주간", 100.0, 6 * HOUR)]), None, "곧 저절로 리셋된다");
        assert_eq!(pick(&[credit("dying", Some(2 * HOUR))], None, &[window("주간", 100.0, 6 * HOUR)]), Some(("dying".into(), Why::Exhausted)), "아껴도 사라진다");
        assert_eq!(pick(&coupons, None, &[window("주간", 99.0, 72 * HOUR)]), None);
        assert_eq!(pick(&coupons, None, &[window("5시간", 100.0, 4 * HOUR), window("주간", 40.0, 72 * HOUR)]), None, "5시간 한도만 찼다");
        assert_eq!(pick(&[], None, &[window("주간", 100.0, 72 * HOUR)]), None);
    }

    #[test]
    fn a_coupon_about_to_expire_is_tried_once_only_when_much_of_the_week_is_used() {
        let dying = [credit("a", Some(10 * 60_000))];
        assert_eq!(pick(&dying, None, &[window("주간", 6.0, 72 * HOUR)]), None);
        assert_eq!(pick(&dying, None, &[window("주간", 60.0, 72 * HOUR)]), Some(("a".into(), Why::Expiring)));
        assert_eq!(pick(&[credit("a", Some(20 * 60_000))], None, &[window("주간", 60.0, 72 * HOUR)]), None);
        // 공급자가 소진 전 사용을 거절했으면 같은 초기화권은 소진됐을 때만 다시 쓴다.
        let refused = operation("declined", "a", HOUR);
        assert_eq!(pick(&dying, Some(&refused), &[window("주간", 60.0, 72 * HOUR)]), None);
        assert_eq!(pick(&dying, Some(&refused), &[window("주간", 100.0, 72 * HOUR)]), Some(("a".into(), Why::Exhausted)));
    }

    #[test]
    fn stale_limits_and_unsettled_or_recent_uses_never_spend_another_coupon() {
        let coupons = [credit("b", Some(100 * HOUR))];
        let spent = window("주간", 100.0, 72 * HOUR);
        assert_eq!(pick(&coupons, None, &[QuotaBucket { observed_at: NOW - FRESH - 1, ..spent.clone() }]), None, "낡은 관측");
        for state in ["preparing", "submitted", "unknown"] {
            assert_eq!(pick(&coupons, Some(&operation(state, "a", 10 * HOUR)), &[spent.clone()]), None, "{state}");
        }
        assert_eq!(pick(&coupons, Some(&operation("succeeded", "a", 5 * 60_000)), &[spent.clone()]), None, "방금 썼다");
        let old = QuotaBucket { observed_at: NOW - 40 * 60_000, ..spent.clone() };
        assert_eq!(decide(&coupons, Some(&operation("succeeded", "a", 35 * 60_000)), &[old], HOUR, NOW), None, "사용 전의 관측");
        assert_eq!(pick(&coupons, Some(&operation("succeeded", "a", 35 * 60_000)), &[spent]), Some(("b".into(), Why::Exhausted)));
    }
}
