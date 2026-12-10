import { test } from "node:test";
import assert from "node:assert/strict";
import { accountGroups, accountTabCount, ompSummary, providerCountText, toolProblems, toolsNeedAttention } from "./connections.ts";
import { dictionaries } from "./i18n.ts";

const account = (over: Record<string, unknown> = {}) => ({ id: "a", tool: "claude", provider: "anthropic", label: "claude-work", ...over }) as never;
const remote = (over: Record<string, unknown> = {}) => ({ accountKey: "k", provider: "anthropic", email: "team@example.com", auth: "ok", enabled: true, local: false, running: true, ...over }) as never;

test("groups: Claude and Codex always exist; other hub providers get their own group, once", () => {
  const groups = accountGroups([account(), account({ id: "b", tool: "codex", provider: "openai" })], [remote(), remote({ accountKey: "x", provider: "xai-oauth" }), remote({ accountKey: "y", provider: "xai-oauth" })]);
  assert.deepEqual(groups.map(group => [group.id, group.local.length, group.hub.length]), [["claude", 1, 1], ["codex", 1, 0], ["xai-oauth", 0, 2]]);
  assert.deepEqual(accountGroups([], []).map(group => group.id), ["claude", "codex"]);
});

test("account tab count: subscription accounts plus hub accounts, never API keys", () => {
  assert.equal(accountTabCount([account(), account({ tool: "api" }), account({ tool: "codex" })], [remote(), remote()]), 4);
});

test("provider count text drops zero providers and groups the rest", () => {
  const other = (count: number) => `Other ${count}`;
  assert.equal(providerCountText([{ provider: "anthropic" }, { provider: "anthropic" }, { provider: "openai-codex" }], other), "Claude 2 · Codex 1");
  assert.equal(providerCountText([{ provider: "xai-oauth" }], other), "Other 1");
  assert.equal(providerCountText([], other), "");
});

const tool = (over: Record<string, unknown> = {}) => ({ installed: true, outdated: false, latestVersion: null, ...over }) as never;

test("tool problems: not connected, not installed, outdated and missing shims light the dot; unknown does not", () => {
  const ok = { omp: tool(), claude: tool(), codex: tool() };
  const shims = { claude: true, codex: true };
  assert.deepEqual(toolProblems({ tools: ok, ompConnected: true, shims }), { omp: false, claude: false, codex: false });
  assert.equal(toolProblems({ tools: ok, ompConnected: null, shims: { claude: null, codex: null } }).omp, false);
  assert.equal(toolProblems({ tools: ok, ompConnected: false, shims }).omp, true);
  assert.equal(toolProblems({ tools: { ...ok, codex: tool({ installed: false }) }, ompConnected: true, shims }).codex, true);
  assert.equal(toolProblems({ tools: { ...ok, claude: tool({ outdated: true, latestVersion: "9.9.9" }) }, ompConnected: true, shims }).claude, true);
  assert.equal(toolProblems({ tools: { ...ok, claude: tool({ outdated: true, latestVersion: null }) }, ompConnected: true, shims }).claude, false);
  assert.equal(toolProblems({ tools: ok, ompConnected: true, shims: { claude: false, codex: true } }).claude, true);
  assert.equal(toolProblems({ tools: { omp: undefined, claude: undefined, codex: undefined }, ompConnected: true, shims }).omp, false);
});

test("tools tab dot also counts an installed app that needs setup, but not a missing app", () => {
  const quiet = { omp: false, claude: false, codex: false };
  const host = (installed: boolean, status: string) => ({ installed, status }) as never;
  assert.equal(toolsNeedAttention(quiet, { hosts: [host(true, "configured"), host(false, "setup-required")] }), false);
  assert.equal(toolsNeedAttention(quiet, { hosts: [host(true, "setup-required")] }), true);
  assert.equal(toolsNeedAttention({ ...quiet, omp: true }, null), true);
});

test("omp summary: connected needs store, sign-ins and a running gateway; unknown until both statuses arrive", () => {
  const empty = ompSummary(null, null, []);
  assert.equal(empty.known, false);
  assert.equal(empty.connected, false);
  const broker = { connected: true, providers: ["anthropic", "ojak-claude"] } as never;
  const bridge = { connected: true, extensionInstalled: true, bridge: { gateways: [{ provider: "anthropic", running: true }] } } as never;
  const ready = ompSummary(broker, bridge, []);
  assert.deepEqual([ready.known, ready.connected, ready.running, ready.ojakLogins], [true, true, 1, 1]);
  assert.equal(ompSummary(broker, { ...bridge, bridge: { gateways: [{ provider: "anthropic", running: false }] } } as never, []).connected, false);
});

test("every HUB_ error code the native side can send has text in all three languages", () => {
  const codes = ["HUB_INVITE_INVALID", "HUB_ALREADY_JOINED", "HUB_PAIR_REJECTED", "HUB_PAIR_LOCKED", "HUB_PAIR_FAILED", "HUB_UNREACHABLE", "HUB_ACCESS_DENIED", "HUB_NAME_INVALID", "HUB_NOT_CONFIGURED", "HUB_BINARY_MISSING", "HUB_COMMAND_FAILED", "HUB_OUTPUT_INVALID", "HUB_DEVICE_ID_INVALID", "HUB_ACCOUNT_UNKNOWN"];
  for (const locale of ["en", "ko", "id"] as const) for (const code of codes) assert.ok(`error.code.${code}` in dictionaries[locale], `${locale}: ${code}`);
});

test("hub and connection keys keep the same placeholders in all three languages", () => {
  const placeholders = (value: unknown) => [...new Set(JSON.stringify(value).match(/\{\w+\}/g) ?? [])].sort().join(",");
  for (const key of Object.keys(dictionaries.en).filter(name => /^(hub\.|connect\.|hosts\.(installedApps|notInstalledList)|usage\.(hub|credit\.(expiredIdle|unsetShort)|dashboard\.readyOf))/.test(name))) {
    const reference = placeholders((dictionaries.en as Record<string, unknown>)[key]);
    for (const locale of ["ko", "id"] as const) assert.equal(placeholders((dictionaries[locale] as Record<string, unknown>)[key]), reference, `${locale}: ${key}`);
  }
});
