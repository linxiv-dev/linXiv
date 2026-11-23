import { libraryFetch } from "../stores/backend.ts";
import type {
  NewVersion,
  NewVersionsResponse,
  OkReceipt,
  VersionCheckResponse,
  VersionAck,
  VersionCheck,
} from "../types/api";

/** A newly discovered version, captured into the library by a poll pass. */
export type { NewVersion };

/** Run one on-demand poll pass over the stalest `limit` saved papers of sources with versions. */
export async function checkNewVersions(limit?: number): Promise<VersionCheckResponse> {
  const body: VersionCheck = limit !== undefined ? { limit } : {};
  return libraryFetch<VersionCheckResponse>("/api/versions/check", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

/** Papers with an un-acknowledged newly found version. */
export async function listNewVersions(): Promise<NewVersionsResponse> {
  return libraryFetch<NewVersionsResponse>("/api/versions/new");
}

/** Dismiss the new-version flag for one paper. */
export async function ackNewVersion(sourceId: string): Promise<OkReceipt> {
  const body: VersionAck = { source_id: sourceId };
  return libraryFetch<OkReceipt>("/api/versions/ack", {
    method: "POST",
    body: JSON.stringify(body),
  });
}
