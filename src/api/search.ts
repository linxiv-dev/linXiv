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

export type ArxivSort = "relevance" | "newest" | "oldest" | "lastUpdated";
export type OpenAlexSort = "relevance" | "newest" | "oldest" | "citations";

/** `GET /api/{source}/search`: read-only; the saved lookup is a separate query. */
function searchSource(
  source: "arxiv" | "openalex",
  query: string,
  maxResults: number,
  sort: string,
): Promise<SearchResultOut[]> {
  const params = new URLSearchParams({ query, max_results: String(maxResults), sort });
  return libraryFetch<SearchResultOut[]>(`/api/${source}/search?${params}`);
}

/** `POST /api/{source}/fetch`: fetch one paper, saving it unless `save` is false. */
function fetchSource(
  source: "arxiv" | "openalex",
  sourceId: string,
  save: boolean,
): Promise<FetchedPaper> {
  const body: SourceFetch = { source_id: sourceId, save };
  return libraryFetch<FetchedPaper>(`/api/${source}/fetch`, {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export function searchArxiv(
  query: string,
  maxResults = 25,
  sort: ArxivSort = "relevance",
): Promise<SearchResultOut[]> {
  return searchSource("arxiv", query, maxResults, sort);
}

export function fetchArxiv(sourceId: string, save = true): Promise<FetchedPaper> {
  return fetchSource("arxiv", sourceId, save);
}

export function searchOpenAlex(
  query: string,
  maxResults = 25,
  sort: OpenAlexSort = "relevance",
): Promise<SearchResultOut[]> {
  return searchSource("openalex", query, maxResults, sort);
}

export function saveOpenAlex(sourceId: string): Promise<FetchedPaper> {
  return fetchSource("openalex", sourceId, true);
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
