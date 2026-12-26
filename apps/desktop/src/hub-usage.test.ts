import { test } from "node:test";
import assert from "node:assert/strict";
import { orderedHubDevices, orderedHubWarnings, parseHubUsageSummary } from "./hub-usage.ts";
import type { HubUsageDevice, HubUsageSummary } from "./hub-usage.ts";
import type { UsageTotals } from "./local-usage.ts";

const totals = (overrides: Partial<UsageTotals> = {}): UsageTotals => ({ inputTokens: 0, outputTokens: 0, cacheReadTokens: 0, cacheWriteTokens: 0, totalTokens: 0, costUsd: null, unpricedTokens: 0, ...overrides });
const device = (id: string, name: string, tokens: number, overrides: Partial<HubUsageDevice> = {}): HubUsageDevice => ({ id, name, lastSyncAt: null, records: 1, totals: totals({ totalTokens: tokens }), ...overrides });
const summary = (overrides: Partial<HubUsageSummary> = {}): HubUsageSummary => ({
  totals: totals({ totalTokens: 30, costUsd: 0.5 }), devices: [device("hub", "허브", 10), device("aaaa1111", "맥북", 25, { lastSyncAt: 5 })],
  overlapRecords: 1, coverageStart: 100, coverageEnd: 900, warnings: [], ...overrides,
});
const rejects = (raw: unknown) => assert.throws(() => parseHubUsageSummary(raw), (error: { code?: string }) => error.code === "HUB_OUTPUT_INVALID");

test("parse keeps the hub's grand total and the per-device totals separate", () => {
  const parsed = parseHubUsageSummary(JSON.parse(JSON.stringify(summary({ warnings: ["PARTIAL_DEDUPE", "PARTIAL_DEDUPE", "not a code"] }))));
  assert.equal(parsed.totals.totalTokens, 30);
  assert.equal(parsed.devices[1].totals.totalTokens, 25);
  assert.equal(parsed.devices[1].lastSyncAt, 5);
  assert.equal(parsed.overlapRecords, 1);
  assert.deepEqual(parsed.warnings, ["PARTIAL_DEDUPE"]);
});

test("parse rejects numbers it cannot trust instead of rounding them", () => {
  rejects(null);
  rejects({ ...summary(), totals: totals({ totalTokens: 2 ** 53 }) });
  rejects({ ...summary(), totals: totals({ costUsd: -1 }) });
  rejects({ ...summary(), overlapRecords: 1.5 });
  rejects({ ...summary(), devices: "x" });
  rejects({ ...summary(), devices: [device("hub", "허브", 1), device("hub", "복제", 1)] });
  rejects({ ...summary(), devices: [device("aaaa1111", "", 1)] });
  rejects({ ...summary(), devices: [device("aaaa1111", "맥북", 1, { records: -1 })] });
  rejects({ ...summary(), devices: [device("aaaa1111", "맥북", 1, { lastSyncAt: Number.NaN })] });
});

test("devices list the hub first, then the heaviest device", () => {
  const ordered = orderedHubDevices([device("bbbb2222", "작은 PC", 5), device("hub", "허브", 1), device("aaaa1111", "큰 PC", 50)]);
  assert.deepEqual(ordered.map(item => item.id), ["hub", "aaaa1111", "bbbb2222"]);
});

test("warnings split into worded codes in a fixed order and unknown ones", () => {
  assert.deepEqual(orderedHubWarnings(["PARTIAL_DEDUPE", "SOMETHING_NEW", "DEVICE_STALE"]), { known: ["DEVICE_STALE", "PARTIAL_DEDUPE"], unknown: ["SOMETHING_NEW"] });
});
