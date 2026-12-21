import type { Paper, SourceInfo } from "../types/api";
import { bareId, sourceOfId } from "./sources.ts";

/** `<source label>:<bare id>`; the id alone while no source claims it. A DOI is
 *  a name of its own, whichever source resolved it. */
export function labelForSource(paper: Paper, sources: SourceInfo[]): string | null {
  const id = paper.source_id;
  if (id.startsWith("doi:")) return `DOI:${id.replace(/^doi:/, "")}`;
  if (id.startsWith("local:")) return "Local";
  const source = sourceOfId(sources, id);
  return source ? `${source.label}:${bareId(source, id)}` : id || null;
}

/** The one scheme gate for URLs handed to the OS opener: url fields are free
 *  text (imports, metadata edits, upstream APIs), so only http(s) qualifies. */
export function isHttpUrl(url: string): boolean {
  return /^https?:\/\//i.test(url);
}

/** The paper's external landing URL, matching the detail page's links: the
 *  DOI resolver first, else the source's own URL (http(s) only). */
export function landingUrl(paper: Paper): string | null {
  if (paper.doi) return `https://doi.org/${paper.doi}`;
  return paper.url && isHttpUrl(paper.url) ? paper.url : null;
}
