import { libraryFetch } from "../stores/backend.ts";
import type {
  DoiSave,
  DoiSaveResponse,
  FetchedPaper,
  PaperMetadata,
  SearchResultOut,
  SourceFetch,
} from "../types/api";

export type { FetchedPaper };

/** Read-only; the saved lookup is a separate query. */
export function searchSource(
  source: string,
  query: string,
  maxResults: number,
  sort: string,
): Promise<SearchResultOut[]> {
  const params = new URLSearchParams({ query, max_results: String(maxResults), sort });
  return libraryFetch<SearchResultOut[]>(`/api/sources/${source}/search?${params}`);
}

/** Fetch one paper by its id at the source, saving it unless `save` is false. */
export function fetchSource(source: string, id: string, save = true): Promise<FetchedPaper> {
  const body: SourceFetch = { source_id: id, save };
  return libraryFetch<FetchedPaper>(`/api/sources/${source}/fetch`, {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export function resolveDoi(doi: string): Promise<PaperMetadata> {
  return libraryFetch<PaperMetadata>(`/api/doi/resolve?${new URLSearchParams({ doi })}`);
}

/** `pdfUrl`: publisher PDF to try after saving; a miss leaves the paper metadata-only. */
export function saveDoi(doi: string, pdfUrl?: string): Promise<DoiSaveResponse> {
  const body: DoiSave = { doi, pdf_url: pdfUrl };
  return libraryFetch<DoiSaveResponse>("/api/doi/save", {
    method: "POST",
    body: JSON.stringify(body),
  });
}
