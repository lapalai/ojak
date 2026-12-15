//! 트레이(메뉴바·메뉴)의 "지금 쓰는 모델" 요약.
//!
//! 경로(구독·API 크레딧·막힘)와 크레딧 잔액은 서비스가 스냅샷에 계산해 둔 `model_routes`·`api_credit_estimates`만 쓴다.
//! 서비스는 브릿지가 실제로 요청을 보낼 때와 같은 후보·같은 규칙(`choose`)으로 경로를 정하므로, 여기서 새로 추정하지 않는다.
//! 화면 문구와 시각 표기만 이 모듈이 맡고, 표시 언어는 호출하는 쪽이 넘긴다.
use super::Lang;
use aam_protocol::{CreditEstimate, ModelRoute, RouteLimit, Snapshot};

/// 시각을 (월, 일, 시, 분)으로 바꾸는 함수. 운영은 로컬 시간대, 테스트는 고정 값이다.
pub(crate) type Clock<'a> = &'a dyn Fn(i64) -> Option<(u32, u32, u32, u32)>;

/// 로컬 시간대의 (월, 일, 시, 분).
pub(crate) fn local_clock(ms: i64) -> Option<(u32, u32, u32, u32)> {
    let secs = ms.div_euclid(1000) as libc::time_t;
    // SAFETY: `tm`은 0으로 채운 순수 정수 구조체이고, 두 함수 모두 스레드 안전한 변환 함수(`localtime_r`/`localtime_s`)다.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    #[cfg(unix)]
    let ok = !unsafe { libc::localtime_r(&secs, &mut tm) }.is_null();
    #[cfg(windows)]
    let ok = unsafe { libc::localtime_s(&mut tm, &secs) } == 0;
    ok.then(|| ((tm.tm_mon + 1) as u32, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32))
}

fn stamp(ms: i64, clock: Clock) -> String {
    clock(ms).map_or_else(String::new, |(month, day, hour, minute)| format!("{month:02}/{day:02} {hour:02}:{minute:02}"))
}

/// API 크레딧 추정 잔액 한 덩이: `추정 $12.30 · 확인 12/15 09:05`. 금액이나 확인 시각을 모르면 금액을 말하지 않고 `잔액 확인 필요`다.
/// 사람이 Console에서 확인해 넣은 금액에서 Ojak이 센 사용액만 뺀 값이라 실시간 확정 잔액처럼 쓰지 않는다. 앱(`credit-estimate.ts`)과 같은 문구다.
pub(crate) fn credit_text(estimate: Option<&CreditEstimate>, lang: Lang, clock: Clock) -> String {
    let known = estimate.and_then(|estimate| Some((estimate.usd?, estimate.confirmed_at?))).filter(|(usd, _)| usd.is_finite());
    let Some((usd, at)) = known else {
        return match lang {
            Lang::Ko => "잔액 확인 필요",
            Lang::Id => "Saldo perlu dicek",
            Lang::En => "Balance needs checking",
        }
        .to_owned();
    };
    let time = stamp(at, clock);
    match lang {
        Lang::Ko => format!("추정 ${usd:.2} · 확인 {time}"),
        Lang::Id => format!("Perkiraan ${usd:.2} · dicek {time}"),
        Lang::En => format!("Est. ${usd:.2} · checked {time}"),
    }
}

/// 업스트림 공급자(`anthropic`·`openai-codex`)에 대응하는 API 키 공급자 ID.
fn api_provider(upstream: &str) -> Option<&'static str> {
    match upstream {
        "anthropic" => Some("anthropic"),
        "openai-codex" => Some("openai"),
        _ => None,
    }
}

fn estimate_of<'a>(snapshot: &'a Snapshot, upstream: &str) -> Option<&'a CreditEstimate> {
    let provider = api_provider(upstream)?;
    snapshot.api_credit_estimates.iter().find(|item| item.provider == provider).map(|item| &item.estimate)
}

/// 메뉴의 API 크레딧 한 줄. 키가 등록된 공급자만 나오고, 하나도 없으면 안내만 한다.
pub(crate) fn credit_line(snapshot: &Snapshot, lang: Lang, clock: Clock) -> String {
    let parts: Vec<String> = snapshot
        .api_credit_estimates
        .iter()
        .map(|item| {
            let name = if item.provider == "openai" { "OpenAI" } else { "Claude" };
            format!("{name} {}", credit_text(Some(&item.estimate), lang, clock))
        })
        .collect();
    let head = match lang {
        Lang::Ko => "API 크레딧",
        Lang::Id => "Kredit API",
        Lang::En => "API credit",
    };
    if parts.is_empty() {
        return match lang {
            Lang::Ko => format!("{head} · 등록된 키 없음"),
            Lang::Id => format!("{head} · belum ada kunci"),
            Lang::En => format!("{head} · no keys added"),
        };
    }
    format!("{head} · {}", parts.join(" · "))
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().collect::<String>() + chars.as_str())
}

/// 한도 이름. 모델 전용이면 `Fable 주간`, 모델 구분 없는 주간은 `전체 주간`, 5시간은 `5시간`이다.
pub(crate) fn limit_name(limit: &RouteLimit, lang: Lang) -> String {
    let window = match (limit.window.as_str(), lang) {
        ("weekly", Lang::Ko) => "주간".to_owned(),
        ("weekly", Lang::Id) => "mingguan".to_owned(),
        ("weekly", Lang::En) => "weekly".to_owned(),
        ("five-hour", Lang::Ko) => "5시간".to_owned(),
        ("five-hour", Lang::Id) => "5 jam".to_owned(),
        ("five-hour", Lang::En) => "5-hour".to_owned(),
        _ => limit.label.rsplit(" · ").next().unwrap_or(&limit.label).to_owned(),
    };
    match (&limit.model, limit.window.as_str(), lang) {
        (Some(model), _, _) => format!("{} {window}", capitalized(model)),
        (None, "weekly", Lang::Ko) => "전체 주간".into(),
        (None, "weekly", Lang::Id) => "Mingguan (semua)".into(),
        (None, "weekly", Lang::En) => "All weekly".into(),
        _ => window,
    }
}

/// 메뉴바 제목에 쓸 한도 하나: 이름과 남은 %.
struct Reading {
    text: String,
    remaining: f64,
    /// 쓸 수 있는 경로가 하나도 없는 모델. 숫자 기준과 관계없이 먼저 보인다.
    blocked: bool,
}

fn reading(route: &ModelRoute, lang: Lang) -> Option<Reading> {
    match route.path.as_str() {
        // 구독이 받는 동안에는 받을 수 있는 계정 중 가장 여유 있는 한도가 이 모델의 현재 여유다. 한 계정이 바닥나도 다른 계정이 받으면 경고하지 않는다.
        "subscription" => route.roomiest.as_ref().map(|limit| Reading { text: limit_name(limit, lang), remaining: limit.remaining_percent, blocked: false }),
        // 다른 경로(유료 크레딧·API 크레딧)로 계속 처리되면 구독 한도가 0이어도 막힌 것이 아니다.
        "none" if route.total > 0 => Some(match &route.blocked_by {
            Some(limit) => Reading { text: limit_name(limit, lang), remaining: limit.remaining_percent, blocked: true },
            None => Reading { text: route.model.clone(), remaining: 0.0, blocked: true },
        }),
        _ => None,
    }
}

fn worst(routes: &[ModelRoute], lang: Lang) -> Option<Reading> {
    routes
        .iter()
        .filter_map(|route| reading(route, lang))
        .min_by(|a, b| b.blocked.cmp(&a.blocked).then(a.remaining.total_cmp(&b.remaining)))
}

/// 툴팁: 임계값과 관계없이 가장 먼저 바닥날 한도(이름 포함). 다른 경로가 받는 모델은 넣지 않는다.
pub(crate) fn tooltip(routes: &[ModelRoute], lang: Lang) -> String {
    match worst(routes, lang) {
        None => "Ojak".to_owned(),
        Some(item) => match lang {
            Lang::Ko => format!("Ojak · 가장 적게 남은 한도: {} {:.0}%", item.text, item.remaining),
            Lang::Id => format!("Ojak · Sisa terendah: {} {:.0}%", item.text, item.remaining),
            Lang::En => format!("Ojak · Lowest remaining: {} {:.0}%", item.text, item.remaining),
        },
    }
}

/// 메뉴바 아이콘 옆 숫자: 막힌 모델이 있으면 그것을, 없으면 구독이 받는 모델 중 가장 적게 남은 한도를 `임계값` 이하일 때만 보인다.
/// 안전 여유량 이하이거나 막혔으면 앞에 `⚠︎`를 붙인다. 다른 경로가 있는 모델은 숫자도 경고도 띄우지 않는다.
pub(crate) fn menubar_title(routes: &[ModelRoute], reserve: f64, threshold: f64, lang: Lang) -> Option<String> {
    if threshold <= 0.0 {
        return None;
    }
    let worst = worst(routes, lang)?;
    if !worst.blocked && worst.remaining > threshold {
        return None;
    }
    let mark = if worst.blocked || worst.remaining <= reserve { "⚠︎" } else { "" };
    Some(format!("{mark}{} {:.0}%", worst.text, worst.remaining))
}

/// 메뉴 줄 정렬 우선순위: 막힘 → 구독(적게 남은 순) → 유료 경로.
fn urgency(route: &ModelRoute) -> (u8, f64) {
    match route.path.as_str() {
        "none" => (0, 0.0),
        "subscription" => (1, route.roomiest.as_ref().map_or(101.0, |limit| limit.remaining_percent)),
        _ => (2, 101.0),
    }
}

pub(crate) fn sorted(routes: &[ModelRoute]) -> Vec<&ModelRoute> {
    let mut list: Vec<&ModelRoute> = routes.iter().collect();
    list.sort_by(|a, b| {
        let (ra, va) = urgency(a);
        let (rb, vb) = urgency(b);
        ra.cmp(&rb).then(va.total_cmp(&vb)).then(b.last_used_at.cmp(&a.last_used_at))
    });
    list
}

fn reset_text(at: Option<i64>, lang: Lang, clock: Clock) -> String {
    let Some(at) = at else { return String::new() };
    let time = stamp(at, clock);
    match lang {
        Lang::Ko => format!(" · {time} 초기화"),
        Lang::Id => format!(" · reset {time}"),
        Lang::En => format!(" · resets {time}"),
    }
}

/// 메뉴 한 줄: 모델마다 경로(구독 몇 개·API 크레딧·막힘)와 다음 초기화 시각.
pub(crate) fn menu_line(route: &ModelRoute, snapshot: &Snapshot, reserve: f64, lang: Lang, clock: Clock) -> String {
    let model = &route.model;
    let reset = reset_text(route.next_reset_at, lang, clock);
    match route.path.as_str() {
        "subscription" => {
            let count = if route.usable == route.total { format!("{}", route.usable) } else { format!("{}/{}", route.usable, route.total) };
            let limits = match (&route.tightest, &route.roomiest) {
                (Some(tight), Some(room)) => {
                    let range = if (room.remaining_percent - tight.remaining_percent).abs() < 0.5 {
                        format!("{:.0}%", tight.remaining_percent)
                    } else {
                        format!("{:.0}~{:.0}%", tight.remaining_percent, room.remaining_percent)
                    };
                    let name = limit_name(tight, lang);
                    match lang {
                        Lang::Ko => format!("{name} {range} 남음"),
                        Lang::Id => format!("{name} sisa {range}"),
                        Lang::En => format!("{name} {range} left"),
                    }
                }
                _ => tr(lang, "Limits unconfirmed", "한도 확인 필요", "Batas perlu dicek").to_owned(),
            };
            let mark = if route.roomiest.as_ref().is_some_and(|limit| limit.remaining_percent <= reserve) { "▲" } else { "●" };
            match lang {
                Lang::Ko => format!("{mark} {model} · 구독 {count}개 · {limits}{reset}"),
                Lang::Id => format!("{mark} {model} · {count} langganan · {limits}{reset}"),
                Lang::En => format!("{mark} {model} · {count} subscription(s) · {limits}{reset}"),
            }
        }
        "api-credit" => {
            let credit = credit_text(estimate_of(snapshot, &route.provider), lang, clock);
            match lang {
                Lang::Ko => format!("● {model} · API 크레딧으로 진행 · {credit}{reset}"),
                Lang::Id => format!("● {model} · lanjut dengan kredit API · {credit}{reset}"),
                Lang::En => format!("● {model} · continues on API credit · {credit}{reset}"),
            }
        }
        "paid" => match lang {
            Lang::Ko => format!("● {model} · 크레딧·추가 사용량으로 진행{reset}"),
            Lang::Id => format!("● {model} · lanjut dengan kredit/penggunaan tambahan{reset}"),
            Lang::En => format!("● {model} · continues on credits/extra usage{reset}"),
        },
        _ => {
            let blocked = route.blocked_by.as_ref().map(|limit| format!(" · {} {:.0}%", limit_name(limit, lang), limit.remaining_percent)).unwrap_or_default();
            match lang {
                Lang::Ko => format!("▲ {model} · 쓸 수 있는 경로 없음{blocked}{reset}"),
                Lang::Id => format!("▲ {model} · tidak ada jalur yang bisa dipakai{blocked}{reset}"),
                Lang::En => format!("▲ {model} · no path available{blocked}{reset}"),
            }
        }
    }
}

fn tr(lang: Lang, en: &'static str, ko: &'static str, id: &'static str) -> &'static str {
    match lang {
        Lang::Ko => ko,
        Lang::Id => id,
        Lang::En => en,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aam_protocol::{ApiCreditProviderEstimate, Policy};

    const NOW: i64 = 1_800_000_000_000;

    /// 시간대와 무관하게 고정된 시각표(월 12, 일 15, 09:05 / 12-18 09:00).
    fn clock(ms: i64) -> Option<(u32, u32, u32, u32)> {
        match ms {
            1 => Some((12, 15, 9, 5)),
            2 => Some((12, 18, 9, 0)),
            _ => None,
        }
    }

    fn limit(model: Option<&str>, window: &str, remaining: f64, resets_at: Option<i64>) -> RouteLimit {
        RouteLimit { remaining_percent: remaining, model: model.map(str::to_owned), window: window.into(), label: format!("raw {window}"), resets_at }
    }

    fn route(model: &str, path: &str) -> ModelRoute {
        ModelRoute { provider: "anthropic".into(), model: model.into(), path: path.into(), usable: 0, total: 2, roomiest: None, tightest: None, blocked_by: None, next_reset_at: None, last_used_at: NOW }
    }

    fn snapshot(estimates: Vec<ApiCreditProviderEstimate>) -> Snapshot {
        Snapshot {
            version: aam_protocol::PROTOCOL_VERSION,
            generated_at: NOW,
            service_started_at: NOW,
            accounts: Vec::new(),
            tools: Vec::new(),
            sessions: Vec::new(),
            observed_sessions: Vec::new(),
            policy: Policy::default(),
            notices: Vec::new(),
            refreshing: false,
            last_refresh_at: None,
            takeovers: Vec::new(),
            quota_summaries: Vec::new(),
            api_credit_removed: None,
            openai_api_removed: None,
            api_credit_grants: Vec::new(),
            api_credit_billings: Vec::new(),
            api_credit_estimates: estimates,
            model_routes: Vec::new(),
            service_version: None,
        }
    }

    fn estimate(usd: Option<f64>, confirmed_at: Option<i64>) -> ApiCreditProviderEstimate {
        ApiCreditProviderEstimate { provider: "anthropic".into(), estimate: CreditEstimate { usd, confirmed_at } }
    }

    /// Fable 주간 한도가 소진됐어도 요청이 API 크레딧으로 계속 처리되면 메뉴바는 경고도 숫자도 띄우지 않는다(실제 사례: justice 계정 `⚠︎0%`).
    #[test]
    fn menubar_stays_quiet_while_another_path_keeps_serving_the_model() {
        let mut fable = route("claude-fable-5-1", "api-credit");
        fable.blocked_by = Some(limit(Some("fable"), "weekly", 0.0, Some(2)));
        assert_eq!(menubar_title(&[fable.clone()], 5.0, 30.0, Lang::Ko), None);
        fable.path = "paid".into();
        assert_eq!(menubar_title(&[fable], 5.0, 30.0, Lang::Ko), None);
    }

    /// 한 계정이 바닥나도 다른 구독 계정이 받으면 그 계정의 여유를 보이고, 여유가 충분하면 숫자를 띄우지 않는다.
    #[test]
    fn menubar_uses_the_roomiest_serving_subscription() {
        let mut fable = route("claude-fable-5-1", "subscription");
        fable.usable = 1;
        fable.tightest = Some(limit(Some("fable"), "weekly", 60.0, None));
        fable.roomiest = Some(limit(Some("fable"), "weekly", 60.0, None));
        assert_eq!(menubar_title(&[fable.clone()], 5.0, 30.0, Lang::Ko), None);
        fable.roomiest = Some(limit(Some("fable"), "weekly", 8.0, None));
        assert_eq!(menubar_title(&[fable.clone()], 5.0, 30.0, Lang::Ko).as_deref(), Some("Fable 주간 8%"));
        fable.roomiest = Some(limit(Some("fable"), "weekly", 4.0, None));
        assert_eq!(menubar_title(&[fable.clone()], 5.0, 30.0, Lang::Ko).as_deref(), Some("⚠︎Fable 주간 4%"));
        // 숫자 끔(0)이면 아무것도 띄우지 않는다.
        assert_eq!(menubar_title(&[fable], 5.0, 0.0, Lang::Ko), None);
    }

    /// 쓸 수 있는 경로가 하나도 없을 때만 막힘으로 보이며, 숫자 기준과 관계없이 다른 모델의 숫자보다 먼저 나온다.
    #[test]
    fn menubar_shows_blocked_only_when_no_path_remains() {
        let mut blocked = route("claude-fable-5-1", "none");
        blocked.blocked_by = Some(limit(Some("fable"), "weekly", 0.0, Some(2)));
        let mut opus = route("claude-opus-5-5", "subscription");
        opus.usable = 1;
        opus.roomiest = Some(limit(None, "weekly", 3.0, None));
        assert_eq!(menubar_title(&[opus.clone(), blocked.clone()], 5.0, 30.0, Lang::Ko).as_deref(), Some("⚠︎Fable 주간 0%"));
        assert_eq!(menubar_title(&[opus], 5.0, 30.0, Lang::Ko).as_deref(), Some("⚠︎전체 주간 3%"));
        // 구독 계정이 하나도 없는 공급자는 막힘으로 보지 않는다.
        blocked.total = 0;
        assert_eq!(menubar_title(&[blocked], 5.0, 30.0, Lang::Ko), None);
    }

    #[test]
    fn credit_is_always_an_estimate_with_its_confirmation_time_or_needs_checking() {
        let known = CreditEstimate { usd: Some(12.3), confirmed_at: Some(1) };
        assert_eq!(credit_text(Some(&known), Lang::Ko, &clock), "추정 $12.30 · 확인 12/15 09:05");
        assert_eq!(credit_text(Some(&known), Lang::En, &clock), "Est. $12.30 · checked 12/15 09:05");
        // 금액을 모르거나(미계량·풀 없음) 확인 시각이 없거나 정보 자체가 없으면 금액을 말하지 않는다.
        for unknown in [Some(CreditEstimate { usd: None, confirmed_at: None }), Some(CreditEstimate { usd: Some(5.0), confirmed_at: None }), None] {
            assert_eq!(credit_text(unknown.as_ref(), Lang::Ko, &clock), "잔액 확인 필요");
        }
        let lines = credit_line(&snapshot(vec![estimate(Some(12.3), Some(1)), ApiCreditProviderEstimate { provider: "openai".into(), estimate: CreditEstimate::default() }]), Lang::Ko, &clock);
        assert_eq!(lines, "API 크레딧 · Claude 추정 $12.30 · 확인 12/15 09:05 · OpenAI 잔액 확인 필요");
        assert_eq!(credit_line(&snapshot(Vec::new()), Lang::Ko, &clock), "API 크레딧 · 등록된 키 없음");
    }

    #[test]
    fn menu_lines_group_by_model_with_path_and_next_reset() {
        let state = snapshot(vec![estimate(Some(7.0), Some(1))]);
        let mut fable = route("claude-fable-5-1", "api-credit");
        fable.next_reset_at = Some(2);
        assert_eq!(menu_line(&fable, &state, 5.0, Lang::Ko, &clock), "● claude-fable-5-1 · API 크레딧으로 진행 · 추정 $7.00 · 확인 12/15 09:05 · 12/18 09:00 초기화");
        // 크레딧 입력이 없으면 금액 대신 확인 필요다.
        assert!(menu_line(&fable, &snapshot(Vec::new()), 5.0, Lang::Ko, &clock).contains("잔액 확인 필요"));
        let mut opus = route("claude-opus-5-5", "subscription");
        opus.usable = 2;
        opus.tightest = Some(limit(None, "weekly", 8.0, Some(2)));
        opus.roomiest = Some(limit(None, "weekly", 60.0, Some(2)));
        opus.next_reset_at = Some(2);
        assert_eq!(menu_line(&opus, &state, 5.0, Lang::Ko, &clock), "● claude-opus-5-5 · 구독 2개 · 전체 주간 8~60% 남음 · 12/18 09:00 초기화");
        let mut none = route("claude-fable-5-1", "none");
        none.blocked_by = Some(limit(Some("fable"), "weekly", 0.0, Some(2)));
        none.next_reset_at = Some(2);
        assert_eq!(menu_line(&none, &state, 5.0, Lang::Ko, &clock), "▲ claude-fable-5-1 · 쓸 수 있는 경로 없음 · Fable 주간 0% · 12/18 09:00 초기화");
        assert_eq!(sorted(&[fable.clone(), opus.clone(), none.clone()]).iter().map(|route| route.path.as_str()).collect::<Vec<_>>(), ["none", "subscription", "api-credit"]);
    }
}
