// Which sources exist is a fact of this build, so it is asked of the local server
// even when the library is remote.
import { apiFetch } from "./client";
import type { SourceInfo } from "../types/api";

export function listSources(): Promise<SourceInfo[]> {
  return apiFetch<SourceInfo[]>("/api/sources");
}
