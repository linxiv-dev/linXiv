import { useState, useRef, useEffect } from "react";
import { useLocation, useNavigate } from "react-router";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Document, Page, pdfjs } from "react-pdf";
import type { PDFDocumentProxy } from "pdfjs-dist";
import { fetchSource } from "../api/search";
import { getPdfProxyUrl, uploadPdf } from "../api/papers";
import { Button } from "../components/ui/button";
import { Spinner } from "../components/ui/spinner";
import { LogoMark } from "../components/ui/logo-mark";
import { pdfDocumentOptions, estPageHeight, PAGE_INSET } from "../lib/pdfOptions";
import type { SearchResult, SourceInfo } from "../types/api";
import { useSources } from "../hooks/useSources";
import { bareId, sourceOfId } from "../lib/sources";
import { MathText } from "../lib/tex";
import { invalidatePaperMutationQueries } from "../lib/paperMutations";
import { errText } from "../lib/errText";
import { pdfCanvasDpr } from "../lib/zoom";
import { useUiStore } from "../stores/ui";

pdfjs.GlobalWorkerOptions.workerSrc = new URL(
  "pdfjs-dist/build/pdf.worker.min.mjs",
  import.meta.url,
).toString();

/** The subset of a search result this page actually consumes. Search/Home pass
 * a full SearchResult; StorageSection's saved-PDF rows only have these fields. */
export type PdfPreviewResult = Pick<
  SearchResult,
  "entry_id" | "title" | "version" | "paper_url"
>;

interface PdfPreviewState {
  result: PdfPreviewResult;
  isSaved: boolean;
}

function isValidPdfPreviewState(state: unknown): state is PdfPreviewState {
  if (!state || typeof state !== "object") return false;
  const s = state as Record<string, unknown>;
  if (!s.result || typeof s.result !== "object") return false;
  const r = s.result as Record<string, unknown>;
  return (
    typeof r.entry_id === "string" &&
    typeof r.title === "string" &&
    typeof r.paper_url === "string" &&
    typeof s.isSaved === "boolean"
  );
}

export default function PdfPreviewPage() {
  const zoom = useUiStore((s) => s.zoom);
  const navigate = useNavigate();
  const location = useLocation();
  const queryClient = useQueryClient();
  const sources = useSources();

  const state = isValidPdfPreviewState(location.state) ? location.state : null;
  const [saved, setSaved] = useState(state?.isSaved ?? false);
  const [numPages, setNumPages] = useState(0);
  const [useProxy, setUseProxy] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);
  const [containerWidth, setContainerWidth] = useState(0);
  const pdfDocRef = useRef<PDFDocumentProxy | null>(null);

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const obs = new ResizeObserver((entries) => {
      setContainerWidth(entries[0].contentRect.width);
    });
    obs.observe(el);
    return () => obs.disconnect();
  }, []);

  const saveMutation = useMutation({
    mutationFn: async ({ source, id }: { source: SourceInfo; id: string }) => {
      const result = await fetchSource(source.name, bareId(source, id));
      if (pdfDocRef.current) {
        try {
          const bytes = await pdfDocRef.current.getData();
          await uploadPdf(id, bytes);
        } catch (e) {
          console.error("PDF attach failed (non-fatal):", e);
        }
      }
      return result;
    },
    onSuccess: (data) => {
      if (data.saved) {
        setSaved(true);
        // The search page's saved indicator is a ["papers",...] query, so this
        // invalidation is all it needs to pick the save up.
        invalidatePaperMutationQueries(queryClient);
      }
    },
  });

  if (!state) {
    return (
      <div className="flex items-center justify-center gap-2 h-full text-muted text-sm">
        No PDF selected.
        <button
          type="button"
          className="text-accent hover:underline focus:outline-none focus-visible:ring-2 focus-visible:ring-accent rounded"
          onClick={() => navigate("/search")}
        >
          Go to Search
        </button>
      </div>
    );
  }

  const { result } = state;
  const source = sourceOfId(sources, result.entry_id);
  const pdfSrc = useProxy ? getPdfProxyUrl(result.paper_url) : result.paper_url;

  return (
    <div className="flex flex-col h-full">
      <div
        className="shrink-0 flex items-center gap-3 px-4 py-3 border-b border-border bg-bg"
      >
        <Button variant="ghost" size="sm" onClick={() => navigate(-1)}>
          ← Back
        </Button>

        <h1
          className="flex-1 text-sm font-medium text-text truncate"
          title={result.title}
        >
          <MathText forceInline>{result.title}</MathText>
        </h1>

        {source && (
          saved ? (
            <span
              className="text-xs px-2 py-0.5 rounded-full font-medium text-success"
              style={{
                background: "color-mix(in srgb, var(--color-success) 15%, transparent)",
              }}
            >
              In library
            </span>
          ) : (
            <Button
              variant="primary"
              size="sm"
              disabled={saveMutation.isPending}
              onClick={() => saveMutation.mutate({ source, id: result.entry_id })}
            >
              {saveMutation.isPending ? (
                <span className="flex items-center gap-1.5">
                  <Spinner size={12} /> Saving…
                </span>
              ) : (
                "Save to library"
              )}
            </Button>
          )
        )}

        {saveMutation.isError && (
          <span className="text-xs text-danger">
            {errText(saveMutation.error, "Save failed")}
          </span>
        )}
      </div>

      {result.paper_url ? (
        <div ref={containerRef} className="flex-1 overflow-y-auto bg-[#525659]">
          <Document
            file={pdfSrc}
            options={pdfDocumentOptions}
            suspense={false}
            onLoadSuccess={(pdf) => { setNumPages(pdf.numPages); pdfDocRef.current = pdf; }}
            loading={
              <div role="status" className="flex flex-col items-center justify-center gap-3 py-16 text-white/60 text-sm">
                <LogoMark size={48} className="animate-pulse" />
                Loading PDF…
              </div>
            }
            error={
              <div className="flex flex-col items-center justify-center gap-3 py-16 text-sm">
                {!useProxy ? (
                  <>
                    <span className="text-white/60">
                      Could not load PDF directly (CORS).
                    </span>
                    <Button
                      variant="primary"
                      size="sm"
                      onClick={() => { setNumPages(0); setUseProxy(true); }}
                    >
                      Load via proxy
                    </Button>
                  </>
                ) : (
                  <>
                    <span className="text-danger">Failed to load PDF.</span>
                    <a
                      href={result.paper_url}
                      target="_blank"
                      rel="noreferrer"
                      className="text-accent hover:underline"
                    >
                      Open in browser
                    </a>
                  </>
                )}
              </div>
            }
          >
            {Array.from({ length: numPages }, (_, i) => (
              // react-pdf mounts each canvas unsized (300x150) and sizes it in
              // an after-paint effect, removing `loading` in the same commit —
              // only a sized wrapper holds layout through that painted frame
              // (PdfReader's slot pattern).
              <div
                key={i + 1}
                className="mx-auto my-2 bg-white shadow-md"
                style={{
                  width: containerWidth ? containerWidth - PAGE_INSET : undefined,
                  minHeight: estPageHeight(containerWidth),
                }}
              >
                <Page
                  pageNumber={i + 1}
                  width={containerWidth ? containerWidth - PAGE_INSET : undefined}
                  devicePixelRatio={pdfCanvasDpr(zoom)}
                  renderTextLayer
                  renderAnnotationLayer
                />
              </div>
            ))}
          </Document>
        </div>
      ) : (
        <div className="flex-1 flex items-center justify-center text-muted text-sm">
          No PDF URL available for this paper.
        </div>
      )}
    </div>
  );
}
