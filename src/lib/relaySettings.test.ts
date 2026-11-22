// Run: node --experimental-transform-types --test src/lib/relaySettings.test.ts
import { test } from "node:test";
import assert from "node:assert/strict";
import { relayUpdates } from "./relaySettings.ts";

test("a blank token field keeps the stored (redacted) token", () => {
  assert.deepEqual(relayUpdates(" https://r ", "  ", false, true), {
    p2p_relay_url: "https://r",
    p2p_relay_only: true,
  });
});

test("a typed token replaces it; Clear sends an empty token", () => {
  assert.equal(relayUpdates("", " t1 ", false, false).p2p_relay_auth_token, "t1");
  assert.equal(relayUpdates("", "", true, false).p2p_relay_auth_token, "");
});
