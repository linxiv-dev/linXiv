import type { RecognizedInput, SourceInfo } from "../types/api";
import { sourceLabels } from "./sources.ts";

/** Recognize outcome: a DOI goes to the preview flow; other kinds are already saved. */
export type AddOutcome = { doi: string; pdfUrl?: string } | { savedTitle: string };

/** What can be pasted, for hints. */
export function acceptedReferences(sources: SourceInfo[]): string {
  const labels = sourceLabels(sources, (s) => s.id_kind);
  return `${labels && `a link or ID from ${labels}, `}a DOI or doi.org link, or a direct PDF link`;
}

export function unrecognizedReference(sources: SourceInfo[]): string {
  return `Not a recognized paper reference. Paste ${acceptedReferences(sources)}.`;
}

/** The api calls Add Paper dispatches to, injected so the mapping is testable. */
export interface AddPaperApi {
  sources: () => Promise<SourceInfo[]>;
  recognize: (raw: string) => Promise<RecognizedInput>;
  fetchSource: (
    source: string,
    id: string,
    save: boolean,
  ) => Promise<{ paper: { title: string } }>;
  importPdfUrl: (url: string) => Promise<{ title: string }>;
}

/** Recognize a pasted reference and save it, or hand a DOI back for preview. */
export async function addPaper(raw: string, api: AddPaperApi): Promise<AddOutcome> {
  const rec = await api.recognize(raw);
  switch (rec.kind) {
    case "doi":
      return { doi: rec.value };
    case "doi_with_pdf":
      return { doi: rec.value.doi, pdfUrl: rec.value.pdf_url };
    case "direct_pdf_url": {
      const r = await api.importPdfUrl(rec.value);
      return { savedTitle: r.title };
    }
    default: {
      const sources = await api.sources();
      const source = sources.find((s) => s.id_kind === rec.kind);
      if (!source || !("value" in rec)) throw new Error(unrecognizedReference(sources));
      const r = await api.fetchSource(source.name, rec.value, true);
      return { savedTitle: r.paper.title };
    }
  }
}
