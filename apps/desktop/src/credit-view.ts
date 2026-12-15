import { allocationModeOf } from "./allocation-mode.ts";
import { apiAccounts } from "./api-credit.ts";
import { t } from "./i18n.ts";
import { creditEstimateText } from "./credit-estimate.ts";
import type { Account, ApiCreditGrantPolicy, ApiCreditGrantState, ApiCreditGrantStatus, ApiCreditProviderEstimate, ApiKeyProvider, CreditEstimate, Policy, ProactiveBlock } from "./types.ts";

/// 구독 한도 뒤 유료로 넘어갈 수 있는 경로. 정책 스위치 하나가 경로 하나다.
export type PaidRoute = "codexCredits" | "claudeExtra" | "claudeApi" | "openaiApi";
type PaidPolicy = Pick<Policy, "useCreditsAfterLimit" | "useExtraUsageAfterLimit" | "useApiCreditAfterLimit" | "useOpenaiApiAfterLimit">;

/// 지금 켜져 있는 유료 경로(화면 순서 고정). 비어 있으면 Ojak은 어떤 유료 전환도 하지 않는다.
export function paidRoutes(policy: PaidPolicy): PaidRoute[] {
  const routes: PaidRoute[] = [];
  if (policy.useCreditsAfterLimit) routes.push("codexCredits");
  if (policy.useExtraUsageAfterLimit) routes.push("claudeExtra");
  if (policy.useApiCreditAfterLimit) routes.push("claudeApi");
  if (policy.useOpenaiApiAfterLimit) routes.push("openaiApi");
  return routes;
}

type GrantSource = { policy: Pick<Policy, "apiCreditGrants">; apiCreditGrants?: ApiCreditGrantStatus[] };

/// 키 하나의 크레딧 상태. `unset`은 금액·기간을 넣지 않은 키다(쓰면 그 조직 잔액·요금에서 나간다).
/// 서비스가 계산한 상태가 없으면(이전 서비스) 시각으로 알 수 있는 시작 전·만료만 정하고 나머지는 `unknown`이다. 금액은 서비스가 계산한 추정(`estimate`)만 쓴다.
export interface KeyCreditView {
  state: "unset" | "unknown" | ApiCreditGrantState;
  grant: ApiCreditGrantPolicy | null;
  status: ApiCreditGrantStatus | null;
  /// 서비스가 계산한 이 입력의 추정 잔액. 상태가 없으면 null이라 "잔액 확인 필요"로 보인다.
  estimate: CreditEstimate | null;
  /// 같은 입력을 쓰는 키가 여럿이다. 추정 잔액은 키별이 아니라 그 입력 전체의 값이다.
  shared: boolean;
}

function grantView(grant: ApiCreditGrantPolicy, statuses: readonly ApiCreditGrantStatus[] | undefined, now: number): Omit<KeyCreditView, "grant" | "shared"> {
  const status = statuses?.find(item => item.id === grant.id) ?? null;
  if (status) return { state: status.state, status, estimate: status.estimate ?? null };
  const state = grant.expiresAt <= now ? "expired" : grant.startsAt > now ? "upcoming" : "unknown";
  return { state, status: null, estimate: null };
}

export function keyCreditView(source: GrantSource, accountId: string, now: number): KeyCreditView {
  const grant = (source.policy.apiCreditGrants ?? []).find(item => item.accountIds.includes(accountId)) ?? null;
  if (!grant) return { state: "unset", grant: null, status: null, estimate: null, shared: false };
  return { ...grantView(grant, source.apiCreditGrants, now), grant, shared: grant.accountIds.length > 1 };
}

/// 회사(공급자) 하나의 API 크레딧 요약. 잔액은 서비스가 계산한 공급자 추정(`snapshot.apiCreditEstimates`) 하나뿐이고 여기서 더하지 않는다.
/// 이 구조는 잔액이 아닌 사실(가장 빠른 만료·만료로 못 쓴 풀·금액이 없는 키)만 모은다.
export interface ProviderCredit {
  keys: number;
  /// 기간 안인 입력(진행 중이거나 상태를 모르는 것) 가운데 가장 먼저 끝나는 시각.
  nextExpiry: number | null;
  /// 만료된 입력마다 끝날 때 남아 있던 추정 잔액. 상태가 없으면 null(잔액 확인 필요). 그만큼은 쓰지 못했다.
  lost: (CreditEstimate | null)[];
  /// 배정에 포함된 키 중 금액·기간이 없는 키. 크레딧 기간을 모르므로 쓰면 그 조직 잔액·요금에서 나간다.
  unsetKeys: number;
}

export function providerCredit(source: GrantSource & { accounts: readonly Account[] }, provider: ApiKeyProvider, now: number): ProviderCredit {
  const keys = apiAccounts(source.accounts, provider);
  const ids = new Set(keys.map(key => key.id));
  const grants = (source.policy.apiCreditGrants ?? []).filter(grant => grant.accountIds.some(id => ids.has(id)));
  const credit: ProviderCredit = { keys: keys.length, nextExpiry: null, lost: [], unsetKeys: 0 };
  for (const grant of grants) {
    const view = grantView(grant, source.apiCreditGrants, now);
    if (view.state === "active" || view.state === "unknown") credit.nextExpiry = credit.nextExpiry === null ? grant.expiresAt : Math.min(credit.nextExpiry, grant.expiresAt);
    else if (view.state === "expired") credit.lost.push(view.estimate);
  }
  credit.unsetKeys = keys.filter(key => key.enabled && !grants.some(grant => grant.accountIds.includes(key.id))).length;
  return credit;
}

/// 회사 머리 아래 한 줄의 문장. 잔액은 서비스 추정(`estimate`) 그대로 `추정 $X · 확인 시각` 또는 `잔액 확인 필요`다. 앱과 트레이가 같은 값을 쓴다.
/// `main`의 뒤에 붙일 만료 시각은 화면이 그린다(`showExpiry`).
export function providerCreditText(credit: ProviderCredit, estimate: CreditEstimate | null | undefined): { main: string; showExpiry: boolean; warnings: string[] } {
  const warnings = credit.lost.map(lost => t("usage.credit.lost", { estimate: creditEstimateText(lost) }));
  if (credit.unsetKeys > 0) warnings.push(t("usage.credit.unset", { count: credit.unsetKeys }));
  return { main: t("usage.credit.line", { estimate: creditEstimateText(estimate) }), showExpiry: credit.nextExpiry !== null, warnings };
}

/// 공급자의 서비스 추정 잔액. 키가 등록된 공급자만 값이 있고, 없으면 null이다.
export function providerEstimate(source: { apiCreditEstimates?: readonly ApiCreditProviderEstimate[] }, provider: ApiKeyProvider): CreditEstimate | null {
  return source.apiCreditEstimates?.find(item => item.provider === provider)?.estimate ?? null;
}

/// ‘만료 전에 API 크레딧 쓰기’가 지금 이 공급자에서 실제로 동작하는지. 서비스가 계산한 입력별 판정을 믿고, 그 판정이 없는 이유(키·입력 없음)만 화면에서 정한다.
/// `PROVIDER_OFF`: 이 공급자의 한도 뒤 API 스위치가 꺼져 있다(서비스 코드 `OPT_IN_OFF`를 공급자별로 풀어 쓴 것).
/// `waiting`: 막힌 것이 아니라 크레딧이 일정보다 앞서 있어 아직 미리 쓸 필요가 없다.
export type BalanceBlock = ProactiveBlock | "PROVIDER_OFF" | "UNKNOWN";
export type BalanceStatus = { allowed: true } | { allowed: false; reason: BalanceBlock; waiting: boolean };

export function balanceStatus(source: GrantSource & { accounts: readonly Account[]; policy: Pick<Policy, "apiCreditGrants" | "allocationMode" | "balanceApiCredit" | "useApiCreditAfterLimit" | "useOpenaiApiAfterLimit"> }, provider: ApiKeyProvider): BalanceStatus | null {
  const keys = apiAccounts(source.accounts, provider);
  if (keys.length === 0) return null;
  const { policy } = source;
  const blocked = (reason: BalanceBlock): BalanceStatus => ({ allowed: false, reason, waiting: reason === "AHEAD_OF_PACE" });
  if (!policy.balanceApiCredit) return blocked("OPT_IN_OFF");
  if (allocationModeOf(policy.allocationMode) !== "expiry-balanced") return blocked("MODE");
  if (!(provider === "openai" ? policy.useOpenaiApiAfterLimit : policy.useApiCreditAfterLimit)) return blocked("PROVIDER_OFF");
  const ids = new Set(keys.map(key => key.id));
  const grants = (policy.apiCreditGrants ?? []).filter(grant => grant.accountIds.some(id => ids.has(id)));
  if (grants.length === 0) return blocked("GRANT_NONE");
  if (!source.apiCreditGrants) return blocked("UNKNOWN");
  const statuses = grants.map(grant => source.apiCreditGrants!.find(item => item.id === grant.id)).filter((status): status is ApiCreditGrantStatus => status !== undefined);
  if (statuses.some(status => status.proactive.allowed)) return { allowed: true };
  // 진행 중인 입력이 있으면 그 이유가 지금 의미 있는 이유다. 만료된 옛 입력의 이유로 덮지 않는다.
  const lead = statuses.find(status => status.state === "active") ?? statuses[0];
  const reason = lead?.proactive.blockedBy ?? "UNKNOWN";
  return blocked(reason === "OPT_IN_OFF" ? "PROVIDER_OFF" : reason);
}
