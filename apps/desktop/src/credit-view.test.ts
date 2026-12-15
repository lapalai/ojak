import { test } from "node:test";
import assert from "node:assert/strict";
import { balanceStatus, keyCreditView, paidRoutes, providerCredit, providerCreditText, providerEstimate } from "./credit-view.ts";
import { creditEstimateText } from "./credit-estimate.ts";
import { dictionaries, locale } from "./i18n.ts";
import type { Account, ApiCreditGrantPolicy, ApiCreditGrantStatus, Policy, ProactiveBlock } from "./types.ts";

const NOW = Date.UTC(2026, 10, 17, 12);
const DAY = 86_400_000;
const key = (id: string, provider: string, enabled = true) => ({ id, tool: "api", provider, enabled } as Account);
const grant = (id: string, accountIds: string[], over: Partial<ApiCreditGrantPolicy> = {}): ApiCreditGrantPolicy =>
  ({ id, accountIds, budgetUsd: 200, startsAt: NOW - 10 * DAY, expiresAt: NOW + 10 * DAY, confirmedAt: NOW - 10 * DAY, source: "manual", ...over });
const status = (id: string, accountIds: string[], state: ApiCreditGrantStatus["state"], remainingUsd: number, blockedBy: ProactiveBlock | null = null, over: Partial<ApiCreditGrantStatus> = {}): ApiCreditGrantStatus =>
  ({ id, accountIds, source: "manual", state, budgetUsd: 200, usedUsd: 200 - remainingUsd, remainingUsd, startsAt: NOW - 10 * DAY, expiresAt: NOW + 10 * DAY, unmeteredRequests: 0, unmetered: false, perDayUsd: null, monthlyLimitReached: false, proactive: { allowed: blockedBy === null, blockedBy }, ...over });

test("only the OpenAI API switch on still counts as paid fallback allowed", () => {
  assert.deepEqual(paidRoutes({ useOpenaiApiAfterLimit: true }), ["openaiApi"]);
  assert.deepEqual(paidRoutes({}), []);
  assert.deepEqual(paidRoutes({ useCreditsAfterLimit: true, useExtraUsageAfterLimit: true, useApiCreditAfterLimit: true, useOpenaiApiAfterLimit: true }), ["codexCredits", "claudeExtra", "claudeApi", "openaiApi"]);
});

const text = (key: keyof typeof dictionaries.en, params: Record<string, string | number> = {}) => {
  const message = dictionaries[locale][key];
  const raw = typeof message === "string" ? message : Number(params.count) === 1 ? message.one : message.other;
  return raw.replace(/\{(\w+)\}/g, (_, name: string) => String(params[name]));
};

const CONFIRMED = Date.UTC(2026, 10, 7, 9, 5);
/// 서비스가 계산한 추정(`estimate`)을 단 풀 상태. 금액을 모르면 usd가 null이다.
const estimated = (usd: number | null, over: Partial<ApiCreditGrantStatus> = {}): Partial<ApiCreditGrantStatus> =>
  ({ estimate: { usd, confirmedAt: usd === null ? null : CONFIRMED }, ...over });
const stamp = (at: number) => { const date = new Date(at); const two = (value: number) => String(value).padStart(2, "0"); return `${two(date.getMonth() + 1)}/${two(date.getDate())} ${two(date.getHours())}:${two(date.getMinutes())}`; };

test("the provider line shows the service estimate as an estimate with its confirmation time, and lists expiry and unset keys separately", () => {
  const accounts = [key("a1", "anthropic"), key("a2", "anthropic"), key("a3", "anthropic"), key("a4", "anthropic", false), key("o1", "openai")];
  const policy = { apiCreditGrants: [
    grant("shared", ["a1", "a2"], { expiresAt: NOW + 3 * DAY }),
    grant("old", ["a3"], { expiresAt: NOW - DAY }),
    grant("oa", ["o1"], { expiresAt: NOW + DAY }),
  ] } as Policy;
  const statuses = [
    status("shared", ["a1", "a2"], "active", 150, null, estimated(150)),
    status("old", ["a3"], "expired", 179.45, null, estimated(179.45)),
    status("oa", ["o1"], "active", 60, null, estimated(60)),
  ];
  const claude = providerCredit({ accounts, policy, apiCreditGrants: statuses }, "anthropic", NOW);
  assert.equal(claude.nextExpiry, NOW + 3 * DAY);
  assert.deepEqual(claude.lost, [{ usd: 179.45, confirmedAt: CONFIRMED }]);
  // 꺼진 키(a4)는 쓰이지 않으므로 미등록 위험에 넣지 않는다.
  assert.equal(claude.unsetKeys, 0);
  assert.equal(claude.keys, 4);
  const shown = providerCreditText(claude, { usd: 150, confirmedAt: CONFIRMED });
  assert.equal(shown.main, text("usage.credit.line", { estimate: text("credit.estimate", { amount: "$150.00", time: stamp(CONFIRMED) }) }));
  assert.deepEqual(shown.warnings, [text("usage.credit.lost", { estimate: text("credit.estimate", { amount: "$179.45", time: stamp(CONFIRMED) }) })]);
  const openai = providerCredit({ accounts, policy, apiCreditGrants: statuses }, "openai", NOW);
  assert.deepEqual([openai.nextExpiry, openai.lost], [NOW + DAY, []]);
});

test("an unmetered, missing or not-yet-calculated estimate never shows an amount, only 'balance needs checking'", () => {
  const accounts = [key("a1", "anthropic"), key("a2", "anthropic"), key("a3", "anthropic")];
  const policy = { apiCreditGrants: [grant("g", ["a1"], { expiresAt: NOW + 2 * DAY }), grant("old", ["a3"], { expiresAt: NOW - DAY })] } as Policy;
  const needs = text("credit.needsCheck");
  // 서비스 상태가 아예 없는 이전 서비스.
  const noService = providerCredit({ accounts, policy }, "anthropic", NOW);
  assert.deepEqual([noService.nextExpiry, noService.lost, noService.unsetKeys], [NOW + 2 * DAY, [null], 1]);
  const shown = providerCreditText(noService, undefined);
  assert.equal(shown.main, text("usage.credit.line", { estimate: needs }));
  assert.equal(shown.showExpiry, true);
  assert.deepEqual(shown.warnings, [text("usage.credit.lost", { estimate: needs }), text("usage.credit.unset", { count: 1 })]);
  assert.doesNotMatch(shown.main, /\$/);
  // 사용량을 읽지 못한 요청이 있어 서비스가 금액을 비운 경우(unmetered)도 같다.
  const unmetered = status("g", ["a1"], "active", 90, null, { unmetered: true, unmeteredRequests: 2, ...estimated(null) });
  assert.equal(creditEstimateText(unmetered.estimate), needs);
  assert.equal(creditEstimateText(null), needs);
  assert.equal(creditEstimateText({ usd: 5, confirmedAt: null }), needs);
  assert.equal(creditEstimateText({ usd: null, confirmedAt: CONFIRMED }), needs);
  assert.equal(keyCreditView({ policy }, "a1", NOW).state, "unknown");
  assert.deepEqual([keyCreditView({ policy }, "a3", NOW).state, keyCreditView({ policy }, "a3", NOW).estimate], ["expired", null]);
  assert.equal(keyCreditView({ policy }, "a2", NOW).state, "unset");
  assert.equal(keyCreditView({ policy, apiCreditGrants: [unmetered] }, "a1", NOW).estimate?.usd, null);
});

test("the app reads the provider balance from the same service value the tray gets", () => {
  const snapshot = { apiCreditEstimates: [{ provider: "anthropic" as const, estimate: { usd: 7, confirmedAt: CONFIRMED } }] };
  assert.deepEqual(providerEstimate(snapshot, "anthropic"), { usd: 7, confirmedAt: CONFIRMED });
  assert.equal(providerEstimate(snapshot, "openai"), null);
  assert.equal(providerEstimate({}, "anthropic"), null);
  assert.equal(creditEstimateText(providerEstimate(snapshot, "anthropic")), text("credit.estimate", { amount: "$7.00", time: stamp(CONFIRMED) }));
});

test("spend-ahead status names the provider switch, the missing credit, and prefers the running pool's reason", () => {
  const accounts = [key("a1", "anthropic"), key("o1", "openai")];
  const on = { balanceApiCredit: true, allocationMode: "expiry-balanced", useApiCreditAfterLimit: true, useOpenaiApiAfterLimit: false } as Policy;
  const grants = [grant("old", ["a1"], { expiresAt: NOW - DAY }), grant("new", ["a1"]), grant("oa", ["o1"])];
  const statuses = [status("old", ["a1"], "expired", 10, "GRANT_EXPIRED"), status("new", ["a1"], "active", 100, "AHEAD_OF_PACE"), status("oa", ["o1"], "active", 50, "OPT_IN_OFF")];
  const source = { accounts, policy: { ...on, apiCreditGrants: grants }, apiCreditGrants: statuses };
  assert.deepEqual(balanceStatus(source, "anthropic"), { allowed: false, reason: "AHEAD_OF_PACE", waiting: true });
  assert.deepEqual(balanceStatus(source, "openai"), { allowed: false, reason: "PROVIDER_OFF", waiting: false });
  assert.deepEqual(balanceStatus({ ...source, policy: { ...source.policy, useOpenaiApiAfterLimit: true }, apiCreditGrants: [...statuses.slice(0, 2), status("oa", ["o1"], "active", 50)] }, "openai"), { allowed: true });
  assert.deepEqual(balanceStatus({ accounts, policy: { ...on, apiCreditGrants: [] } }, "anthropic"), { allowed: false, reason: "GRANT_NONE", waiting: false });
  assert.deepEqual(balanceStatus({ accounts, policy: { ...on, allocationMode: "smart", apiCreditGrants: grants }, apiCreditGrants: statuses }, "anthropic"), { allowed: false, reason: "MODE", waiting: false });
  assert.equal(balanceStatus({ accounts: [key("a1", "anthropic")], policy: on }, "openai"), null);
});
