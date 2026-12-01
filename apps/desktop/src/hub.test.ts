import { test } from "node:test";
import assert from "node:assert/strict";
import { formatApprovalCode, hubAccountView, hubBadge, hubBanner, hubHost, hubNeedsAttention, hubProviderTool, hubTabCount, inviteRemaining, isApprovalCodeComplete, maskInvite, normalizeApprovalCode, normalizeHubUrl, remoteHubAccounts } from "./hub.ts";
import { dictionaries } from "./i18n.ts";

const account = (over: Partial<{ accountKey: string; provider: string; email: string; auth: "ok" | "unknown" | "failing"; enabled: boolean; local: boolean; running: boolean }> = {}) =>
  ({ accountKey: "0a1b2c3d4e5f", provider: "anthropic", email: "team@example.com", auth: "ok" as const, enabled: true, local: false, running: true, ...over });
const status = (over: Record<string, unknown> = {}) =>
  ({ role: "device" as const, host: false, url: "https://hub.example.com", deviceId: "ab12cd34", joinedAt: 1, state: "ok" as const, checkedAt: 2, failingSince: null, accounts: [account()], ...over });

test("badge: only a hub that removed this device is red; kept connections are amber", () => {
  assert.deepEqual(hubBadge("ok").tone, "good");
  assert.equal(hubBadge("unreachable").tone, "warning");
  assert.equal(hubBadge("access-denied").tone, "warning");
  assert.equal(hubBadge("unauthorized").tone, "bad");
  assert.equal(hubBadge("pending").tone, "neutral");
  assert.equal(hubBadge("inactive").tone, "neutral");
});

test("every badge text key exists in all three dictionaries", () => {
  for (const state of ["ok", "unreachable", "access-denied", "unauthorized", "pending", "inactive"] as const) {
    for (const locale of ["en", "ko", "id"] as const) assert.ok(hubBadge(state).key in dictionaries[locale], `${locale}: ${hubBadge(state).key}`);
  }
  for (const key of ["accounts.hub.disconnected", "usage.hub.loginRequired", "allocation.excluded", "account.ready"] as const) {
    for (const locale of ["en", "ko", "id"] as const) assert.ok(key in dictionaries[locale], `${locale}: ${key}`);
  }
});

test("banner: ok and pending show none, the four problem states each show their own", () => {
  assert.equal(hubBanner("ok"), null);
  assert.equal(hubBanner("pending"), null);
  assert.equal(hubBanner("unreachable"), "unreachable");
  assert.equal(hubBanner("access-denied"), "access-denied");
  assert.equal(hubBanner("unauthorized"), "unauthorized");
  assert.equal(hubBanner("inactive"), "inactive");
});

test("remote accounts skip local logins and need a joined device", () => {
  const joined = status({ accounts: [account(), account({ accountKey: "x", local: true }), account({ accountKey: "y", provider: "openai-codex" })] });
  assert.equal(remoteHubAccounts(joined).length, 2);
  assert.equal(hubTabCount(joined), 2);
  assert.equal(hubTabCount(status({ role: "none", accounts: [] })), null);
  assert.equal(hubTabCount(null), null);
  assert.deepEqual(remoteHubAccounts(status({ role: "none", accounts: [account()] })), []);
});

test("account row: unauthorized beats failing, failing beats excluded, excluded beats ready", () => {
  assert.deepEqual(hubAccountView({ auth: "failing", enabled: true }, "unauthorized"), { key: "accounts.hub.disconnected", tone: "bad" });
  assert.deepEqual(hubAccountView({ auth: "failing", enabled: false }, "ok"), { key: "usage.hub.loginRequired", tone: "warning" });
  assert.deepEqual(hubAccountView({ auth: "ok", enabled: false }, "ok"), { key: "allocation.excluded", tone: "neutral" });
  assert.deepEqual(hubAccountView({ auth: "unknown", enabled: true }, "unreachable"), { key: "account.ready", tone: "good" });
});

test("attention dot: problems of a joined hub, failing shared accounts, but not a switched-off bridge", () => {
  assert.equal(hubNeedsAttention(status(), 0), false);
  assert.equal(hubNeedsAttention(status({ state: "unreachable" }), 0), true);
  assert.equal(hubNeedsAttention(status({ state: "access-denied" }), 0), true);
  assert.equal(hubNeedsAttention(status({ state: "unauthorized" }), 0), true);
  assert.equal(hubNeedsAttention(status({ state: "inactive" }), 0), false);
  assert.equal(hubNeedsAttention(status({ accounts: [account({ auth: "failing" })] }), 0), true);
  assert.equal(hubNeedsAttention(status({ accounts: [account({ auth: "failing", local: true })] }), 0), false);
  assert.equal(hubNeedsAttention(status({ role: "none", host: true, accounts: [] }), 1), true);
  assert.equal(hubNeedsAttention(status({ role: "none", host: true, accounts: [] }), 0), false);
  assert.equal(hubNeedsAttention(null, 0), false);
});

test("host name and provider tools", () => {
  assert.equal(hubHost("https://hub.example.com"), "hub.example.com");
  assert.equal(hubHost("https://hub.example.com:8443"), "hub.example.com:8443");
  assert.equal(hubHost(null), "");
  assert.equal(hubHost("not a url"), "");
  assert.equal(hubProviderTool("anthropic"), "claude");
  assert.equal(hubProviderTool("openai-codex"), "codex");
  assert.equal(hubProviderTool("zai"), null);
});

const CODE = "ZQXWV-7K2MJ";
const CLIENT_ID = "q9r8s7t6u5.access";
const SECRET = "Sup3rS3cretValueXYZ0123456789abcdef";
const invite = `ojak-hub-1,https://hub.example.com,${CODE},${CLIENT_ID},${SECRET}`;

test("masked invite shows the address only and never the code, client id or secret", () => {
  const masked = maskInvite(invite);
  assert.ok(masked.startsWith("ojak-hub-1,https://hub.example.com,"));
  for (const secret of [CODE, CODE.replace("-", ""), CLIENT_ID, SECRET, CODE.slice(0, 3), CLIENT_ID.slice(0, 4), SECRET.slice(0, 4)]) assert.ok(!masked.includes(secret), `leaked ${secret}`);
  // 가려진 길이는 원문과 무관해야 한다.
  assert.equal(maskInvite(invite), maskInvite(`ojak-hub-1,https://hub.example.com,AB-CD,i,${"s".repeat(200)}`));
});

test("masked invite never emits a character of a malformed input", () => {
  const malformed = [
    "", "not an invite", `ojak-hub-1,https://hub.example.com,${CODE},${CLIENT_ID}`,
    `ojak-hub-2,https://hub.example.com,${CODE},${CLIENT_ID},${SECRET}`,
    `ojak-hub-1,${CODE},https://hub.example.com,${CLIENT_ID},${SECRET}`,
    `ojak-hub-1,https://hub.example.com/path?token=${SECRET},${CODE},${CLIENT_ID},${SECRET}`,
    `ojak-hub-1,https://user:${SECRET}@hub.example.com,${CODE},${CLIENT_ID},${SECRET}`,
    `${invite},extra`,
    `  ${CODE}  `,
  ];
  for (const text of malformed) {
    const masked = maskInvite(text);
    for (const secret of [CODE, CLIENT_ID, SECRET, "path", "token", "user:", "extra", "not an invite"]) assert.ok(!masked.includes(secret), `leaked ${secret} from ${JSON.stringify(text)}`);
    assert.ok(!masked.includes("hub.example.com"), `printed an address from a malformed input: ${JSON.stringify(text)}`);
    assert.ok(masked.startsWith("ojak-hub-1,"));
  }
});

test("invite countdown rounds up and reports expiry", () => {
  assert.deepEqual(inviteRemaining(10 * 60_000, 0), { expired: false, minutes: 10, seconds: 0 });
  assert.deepEqual(inviteRemaining(9 * 60_000 + 41_000, 0), { expired: false, minutes: 9, seconds: 41 });
  assert.deepEqual(inviteRemaining(1_001, 0), { expired: false, minutes: 0, seconds: 2 });
  assert.deepEqual(inviteRemaining(1_000, 1_000), { expired: true, minutes: 0, seconds: 0 });
  assert.equal(inviteRemaining(500, 1_000).expired, true);
});

test("hub address: bare host gets https, paths and slashes are dropped, junk is null", () => {
  assert.equal(normalizeHubUrl("ojak-hub.lapal.ai"), "https://ojak-hub.lapal.ai");
  assert.equal(normalizeHubUrl("  Ojak-Hub.Lapal.AI/  "), "https://ojak-hub.lapal.ai");
  assert.equal(normalizeHubUrl("https://ojak-hub.lapal.ai/hub/v1/healthz"), "https://ojak-hub.lapal.ai");
  assert.equal(normalizeHubUrl("https://hub.example.com:8443/"), "https://hub.example.com:8443");
  assert.equal(normalizeHubUrl("http://127.0.0.1:4031"), "http://127.0.0.1:4031");
  assert.equal(normalizeHubUrl("http://localhost"), "http://localhost");
  for (const bad of ["", "   ", "http://hub.example.com", "ftp://hub.example.com", "hub example.com", "https://", "hub.example.com:0", "hub.example.com:99999", "-bad.example.com", "user@hub.example.com", "https://hub..example.com", "ojak-hub.lapal.ai:abc"]) {
    assert.equal(normalizeHubUrl(bad), null, bad);
  }
});

test("approval code input keeps digits only, at most six", () => {
  assert.equal(normalizeApprovalCode("123 456"), "123456");
  assert.equal(normalizeApprovalCode(" 123-456 "), "123456");
  assert.equal(normalizeApprovalCode("12a3b4"), "1234");
  assert.equal(normalizeApprovalCode("1234567890"), "123456");
  assert.equal(normalizeApprovalCode(""), "");
});

test("approval code display groups three digits and completeness needs all six", () => {
  assert.equal(formatApprovalCode("123456"), "123 456");
  assert.equal(formatApprovalCode("1234"), "123 4");
  assert.equal(formatApprovalCode("123"), "123");
  assert.equal(formatApprovalCode(""), "");
  assert.equal(isApprovalCodeComplete("123456"), true);
  assert.equal(isApprovalCodeComplete("12345"), false);
  assert.equal(isApprovalCodeComplete("12345a"), false);
});

test("approval and request texts exist in all three dictionaries", () => {
  const keys = ["hub.request.intro", "hub.request.urlLabel", "hub.request.urlPlaceholder", "hub.request.submit", "hub.request.waiting", "hub.request.codeLabel", "hub.request.remaining", "hub.request.instruction", "hub.request.retry", "hub.request.joined", "hub.join.fold",
    "hub.approve.title", "hub.approve.help", "hub.approve.label", "hub.approve.submit", "hub.approve.done", "hub.approve.waiting", "hub.approve.none", "hub.approve.requested", "hub.approve.remaining", "hub.approve.note",
    "error.code.HUB_CLAIM_NOT_FOUND", "error.code.HUB_CLAIM_LOCKED", "error.code.HUB_CLAIM_LIMITED", "error.code.HUB_CLAIM_EXPIRED", "error.code.HUB_NOT_JOINED", "error.code.HUB_URL_INVALID", "error.code.HUB_RESPONSE_INVALID"];
  for (const locale of ["en", "ko", "id"] as const) {
    for (const key of keys) assert.ok(key in dictionaries[locale], `${locale}: ${key}`);
  }
});
