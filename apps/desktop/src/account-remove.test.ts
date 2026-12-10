import { test } from "node:test";
import assert from "node:assert/strict";
import { ompLoginNotRemoved, removeWarnings } from "./account-remove.ts";
import { dictionaries } from "./i18n.ts";

const sub = (id: string, tool: string, enabled = true) => ({ id, tool, provider: tool === "codex" ? "openai" : "anthropic", enabled });
const key = (id: string, provider: string) => ({ id, tool: "api", provider, enabled: true });
const policy = (...accountIds: string[]) => ({ apiCreditBillings: accountIds.map(accountId => ({ accountId, cycle: "monthly" as const, nextBillingAt: 1, updatedAt: 1 })) });

test("last enabled Claude subscription warns with the anthropic key count only", () => {
  const accounts = [sub("c1", "claude"), sub("x1", "codex"), key("k1", "anthropic"), key("k2", "anthropic"), key("o1", "openai")];
  assert.deepEqual(removeWarnings(accounts[0], accounts, policy()), { apiKeysLeft: 2, billingDate: false });
});

test("last enabled Codex subscription counts openai keys", () => {
  const accounts = [sub("c1", "claude"), sub("x1", "codex"), key("k1", "anthropic"), key("o1", "openai")];
  assert.equal(removeWarnings(accounts[1], accounts, policy()).apiKeysLeft, 1);
});

test("no key warning while another enabled subscription of the same tool remains; a disabled one does not count", () => {
  const accounts = [sub("c1", "claude"), sub("c2", "claude"), key("k1", "anthropic")];
  assert.equal(removeWarnings(accounts[0], accounts, policy()).apiKeysLeft, 0);
  const disabled = [sub("c1", "claude"), sub("c2", "claude", false), key("k1", "anthropic")];
  assert.equal(removeWarnings(disabled[0], disabled, policy()).apiKeysLeft, 1);
});

test("no key warning without registered keys of the matching provider", () => {
  const accounts = [sub("c1", "claude"), key("o1", "openai")];
  assert.equal(removeWarnings(accounts[0], accounts, policy()).apiKeysLeft, 0);
});

test("billing date warning only when this account has an entry", () => {
  const accounts = [sub("c1", "claude"), sub("c2", "claude")];
  assert.equal(removeWarnings(accounts[0], accounts, policy("c1")).billingDate, true);
  assert.equal(removeWarnings(accounts[0], accounts, policy("c2")).billingDate, false);
  assert.equal(removeWarnings(accounts[0], accounts, {}).billingDate, false);
});

test("a requested omp login removal that turned off nothing is not a success", () => {
  assert.equal(ompLoginNotRemoved(true, { ompLoginsRemoved: 0 }), true);
  assert.equal(ompLoginNotRemoved(true, { ompLoginsRemoved: 1 }), false);
  assert.equal(ompLoginNotRemoved(false, { ompLoginsRemoved: 0 }), false);
});

test("new keys exist in every language", () => {
  for (const key of ["account.remove.apiKeysLeft", "account.remove.billingDate", "account.remove.ompLoginFailed", "sessions.reclaim", "sessions.reclaim.aria", "sessions.reclaim.hint", "sessions.reclaim.done"] as const) {
    for (const locale of ["en", "ko", "id"] as const) assert.ok(dictionaries[locale][key], `${locale}:${key}`);
  }
});
