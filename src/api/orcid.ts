import { libraryFetch } from "../stores/backend.ts";
import type {
  OrcidBackfill,
  OrcidBackfillResponse,
  OrcidCandidate as UpdatedOrcidAuthor,
} from "../types/api";

/** One author whose ORCID was filled by a backfill pass (core's `OrcidCandidate`). */
export type { UpdatedOrcidAuthor };

/** Run one on-demand pass: fill ORCIDs onto authors that have none, via the
 * DOI of a paper they're linked to (asking each source that looks papers up by DOI). */
export async function backfillOrcids(limit?: number): Promise<OrcidBackfillResponse> {
  const body: OrcidBackfill = limit !== undefined ? { limit } : {};
  return libraryFetch<OrcidBackfillResponse>("/api/orcid/backfill", {
    method: "POST",
    body: JSON.stringify(body),
  });
}
