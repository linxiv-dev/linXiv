// Run: node --experimental-transform-types --test src/api/notes.test.ts
import { test } from "node:test";
import assert from "node:assert/strict";
import { getNotes } from "./notes.ts";
import { getAnnotations } from "./annotations.ts";

const urls: string[] = [];
globalThis.fetch = (async (url: string) => {
  urls.push(url);
  return Response.json([]);
}) as typeof fetch;

// A paper filter alone spans the library and every project, so only source_id is sent.
test("note and annotation lists send only the encoded source_id", async () => {
  for (const [get, path] of [[getNotes, "notes"], [getAnnotations, "annotations"]] as const) {
    urls.length = 0;
    await get("arxiv:1 2");
    assert.deepEqual(urls, [`/api/${path}?source_id=arxiv%3A1+2`]);
  }
});
