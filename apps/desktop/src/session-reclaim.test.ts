import { test } from "node:test";
import assert from "node:assert/strict";
import { canReclaim } from "./session-reclaim.ts";

test("the release button shows only for SUSPECT and ORPHANED sessions", () => {
  assert.equal(canReclaim("SUSPECT"), true);
  assert.equal(canReclaim("ORPHANED"), true);
  for (const state of ["PREPARED", "STARTING", "ACTIVE", "EXITED", "ABORTED", "FAILED", null]) assert.equal(canReclaim(state), false);
});
