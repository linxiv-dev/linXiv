import assert from "node:assert/strict";
import { test } from "node:test";

import type { Paper, SourceInfo } from "../types/api";
import { labelForSource, landingUrl } from "./papers.ts";

const paper = (over: Partial<Paper>): Paper => ({ source_id: "", source: "", ...over }) as Paper;

const SOURCES = [
  { name: "arxiv", label: "arXiv", id_prefix: "arxiv:" },
  { name: "crossref", label: "CrossRef", id_prefix: "doi:" },
] as SourceInfo[];

test("labelForSource goes by the id's namespace", () => {
  const label = (over: Partial<Paper>) => labelForSource(paper(over), SOURCES);
  assert.equal(label({ source_id: "arxiv:2204.12985" }), "arXiv:2204.12985");
  // Legacy rows read PROVIDER back as "arxiv"; the id prefix is the truth.
  assert.equal(label({ source_id: "doi:10.1/x", source: "arxiv" }), "DOI:10.1/x");
  assert.equal(label({ source_id: "local:abc123" }), "Local");
  assert.equal(label({ source_id: "openalex:W1" }), "openalex:W1");
  assert.equal(label({ source_id: "" }), null);
});

test("landingUrl prefers the DOI resolver, falls back to the source url", () => {
  assert.equal(
    landingUrl(paper({ doi: "10.1/x", url: "https://a" })),
    "https://doi.org/10.1/x"
  );
  assert.equal(landingUrl(paper({ doi: null, url: "https://a" })), "https://a");
  assert.equal(landingUrl(paper({ doi: null, url: null })), null);
  // Free-text url field: never offer non-http(s) schemes to the OS opener.
  assert.equal(landingUrl(paper({ doi: null, url: "file:///etc/passwd" })), null);
});
