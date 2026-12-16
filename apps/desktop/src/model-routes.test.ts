import { test } from "node:test";
import assert from "node:assert/strict";
import { divertedModel, limitCoversModel, routeNote } from "./model-routes.ts";
import { dictionaries, limitName, locale } from "./i18n.ts";
import { quotaRows, rowLimits } from "./overview.ts";
import type { ModelRoute, QuotaBucket } from "./types.ts";

const NOW = 1_000_000_000_000;
const HOUR = 3_600_000;
const canonical = (provider: string) => provider === "openai-codex" ? "openai" : provider;
const route = (over: Partial<ModelRoute>): ModelRoute => ({ provider: "anthropic", model: "claude-fable-5-1", path: "subscription", usable: 0, total: 1, roomiest: null, tightest: null, blockedBy: null, nextResetAt: null, lastUsedAt: NOW, ...over });
const bucket = (id: string, label: string, used: number, model: string | null = null): QuotaBucket =>
  ({ id, label, model, usedPercent: used, resetsAt: NOW + HOUR, observedAt: NOW - 1000, source: "test", status: used >= 100 ? "exhausted" : "known" });

test("a model limit covers exactly the models the service gives it to", () => {
  assert.equal(limitCoversModel("fable", "claude-fable-5-1"), true);
  assert.equal(limitCoversModel("fable", "anthropic/claude-fable-5-1"), true);
  assert.equal(limitCoversModel("opus", "claude-fable-5-1"), false);
  assert.equal(limitCoversModel("fable", "claude-fableish"), false);
});

test("an exhausted model limit only describes behavior the service computed for that model", () => {
  const a = (path: ModelRoute["path"], over: Partial<ModelRoute> = {}) => routeNote("fable", [route({ path, ...over })], canonical, "anthropic");
  assert.deepEqual(a("api-credit"), { kind: "apiCredit", model: "fable" });
  assert.deepEqual(a("paid"), { kind: "paid", model: "fable" });
  assert.deepEqual(a("none"), { kind: "none", model: "fable" });
  assert.deepEqual(a("subscription", { usable: 2 }), { kind: "others", model: "fable", count: 2 });
  // 받는 구독이 없는데 경로가 구독이라는 모순이면 아무 말도 하지 않는다.
  assert.equal(a("subscription", { usable: 0 }), null);
  // 그 모델을 최근 쓰지 않았거나(경로 없음), 다른 공급자·이전 서비스(undefined)면 말하지 않는다.
  assert.equal(routeNote("fable", [], canonical, "anthropic"), null);
  assert.equal(routeNote("fable", undefined, canonical, "anthropic"), null);
  assert.equal(routeNote("opus", [route({ path: "api-credit" })], canonical, "anthropic"), null);
  assert.equal(routeNote("fable", [route({ path: "api-credit" })], canonical, "openai"), null);
});

test("only API credit or paid paths count as diverted, so a blocked model still reads as blocked", () => {
  const diverted = (path: ModelRoute["path"]) => divertedModel("fable", [route({ path, usable: path === "subscription" ? 1 : 0 })], canonical, "anthropic");
  assert.deepEqual(["api-credit", "paid", "none", "subscription"].map(path => diverted(path as ModelRoute["path"])), [true, true, false, false]);
});

test("the account row lists the common limits and the model limits together and marks the spent ones as blocking", () => {
  const rows = quotaRows([bucket("5h", "Claude 5 Hour · 5시간", 20), bucket("7d", "Claude 7 Day · 주간", 29), bucket("f", "Fable 주간", 100, "fable"), bucket("o", "Claude 7 Day (Opus) · 주간", 92, "opus")], 900, NOW);
  // 공용 한도는 적게 남은 순(전체 주간 71% → 5시간 80%), 모델 한도는 소진된 것이 먼저다.
  const limits = rowLimits(rows);
  assert.deepEqual(limits.map(item => [limitName(item.quota.label, item.quota.bucket.model), item.blocking]), [[limitName("주간", null), false], [limitName("5시간", null), false], [limitName("Fable 주간", "fable"), true], [limitName("주간", "opus"), false]]);
  assert.ok(limits.every(item => !item.quota.label.includes("Claude")), "공급자 원문 라벨이 새지 않는다");
  // 값이 확인되지 않은 한도는 넣지 않는다.
  assert.deepEqual(rowLimits(quotaRows([{ ...bucket("w", "주간", 40), observedAt: NOW - 10 * HOUR }], 900, NOW)), []);
});

test("limits are named by window and model, never by the provider's raw 7 Day wording", () => {
  const weekly = dictionaries[locale]["limit.period.weekly"] as string;
  assert.equal(limitName("주간", null), dictionaries[locale]["limit.scope.allWeekly"]);
  assert.equal(limitName("Fable 주간", "fable"), `Fable ${weekly}`);
  assert.equal(limitName("주간", "opus"), `Opus ${weekly}`);
  assert.equal(limitName("5시간", null), dictionaries[locale]["limit.period.fiveHour"]);
});
