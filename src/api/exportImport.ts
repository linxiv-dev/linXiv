import { save, open } from "@tauri-apps/plugin-dialog";
import { join as pathJoin } from "@tauri-apps/api/path";
import { BASE_URL, bytesToBase64, isTauri } from "./client.ts";
import { libraryFetch } from "../stores/backend.ts";
import type {
  BibtexImport,
  BibtexImportReceipt,
  ExportedFile,
  ImportPreview,
  ImportedProject,
  OnConflict,
  PaperImportResult,
  PdfImport,
  PdfImportUrl,
  ProjectExport,
  ProjectExportBibtex,
  ProjectImport,
  RecognizedInput,
} from "../types/api";

export type { ImportPreview };

async function fileToBase64(file: File): Promise<string> {
  return bytesToBase64(new Uint8Array(await file.arrayBuffer()));
}

function pickerCancelled(): Error {
  return Object.assign(new Error("Cancelled"), { name: "AbortError" });
}

async function fetchBlob(url: string, init?: RequestInit): Promise<{ blob: Blob; filename?: string }> {
  const res = await fetch(url, init);
  if (!res.ok) {
    const body = await res.json().catch(() => ({})) as { detail?: string };
    throw new Error(body.detail ?? `Request failed (${res.status})`);
  }
  const cd = res.headers.get("Content-Disposition") ?? "";
  const match = cd.match(/filename[^;=\n]*=(?:(['"])(.+?)\1|([^;\n]+))/);
  const filename = match ? (match[2] ?? match[3])?.trim() : undefined;
  return { blob: await res.blob(), filename };
}

function triggerDownload(blob: Blob, filename: string): void {
  const url = URL.createObjectURL(blob);
  const a = Object.assign(document.createElement("a"), { href: url, download: filename });
  document.body.appendChild(a);
  a.click();
  document.body.removeChild(a);
  setTimeout(() => URL.revokeObjectURL(url), 100);
}

function slugify(name?: string, id?: number, ext = ""): string {
  const stripped = name ? name.replace(/[:/\\*?"<>|]/g, "").replace(/\s+/g, "_").toLowerCase() : "";
  const base = stripped || `project-${id ?? "unknown"}`;
  return `${base}${ext}`;
}

export async function exportProject(
  projectId: number,
  includePdfs = false,
  projectName?: string
): Promise<void> {
  const slug = slugify(projectName, projectId, ".lxproj");
  if (isTauri) {
    const destPath = await save({
      defaultPath: slug,
      filters: [{ name: "linXiv Project", extensions: ["lxproj"] }],
    });
    if (!destPath) throw pickerCancelled();
    const body: Omit<ProjectExport, "project_id"> = { include_pdfs: includePdfs, dest_path: destPath };
    await libraryFetch<ExportedFile>(`/api/projects/${projectId}/export`, {
      method: "POST",
      body: JSON.stringify(body),
    });
    return;
  }
  // Browser dev only: no door serves this (every export writes to a dest_path).
  const body = { include_pdfs: includePdfs };
  const { blob, filename } = await fetchBlob(`${BASE_URL}/api/projects/${projectId}/export`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  triggerDownload(blob, filename ?? slug);
}

/** POST /api/projects/import: `preview` reads the archive summary only. */
async function importProject<T>(file: File, preview: boolean, onConflict?: OnConflict): Promise<T> {
  const body: ProjectImport = { file_b64: await fileToBase64(file), preview, on_conflict: onConflict };
  return libraryFetch<T>("/api/projects/import", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export async function previewImport(file: File): Promise<ImportPreview> {
  return importProject<ImportPreview>(file, true);
}

export async function commitImport(
  file: File,
  onConflict: OnConflict = "merge"
): Promise<ImportedProject> {
  return importProject<ImportedProject>(file, false, onConflict);
}

/** Writes a text export to `destPath` (POST; the default extension is added). */
async function exportText(projectId: number, fmt: string, destPath: string): Promise<ExportedFile> {
  const body: Omit<ProjectExportBibtex, "project_id"> = { dest_path: destPath };
  return libraryFetch<ExportedFile>(`/api/projects/${projectId}/export/${fmt}`, {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export async function exportBibtex(projectId: number, projectName?: string): Promise<void> {
  const slug = slugify(projectName, projectId, ".bib");
  if (isTauri) {
    const destPath = await save({
      defaultPath: slug,
      filters: [{ name: "BibTeX", extensions: ["bib"] }],
    });
    if (!destPath) throw pickerCancelled();
    await exportText(projectId, "bibtex", destPath);
    return;
  }
  const { blob } = await fetchBlob(`${BASE_URL}/api/projects/${projectId}/export/bibtex`);
  triggerDownload(blob, slug);
}

export async function exportZotero(projectId: number, projectName?: string): Promise<void> {
  const slug = slugify(projectName, projectId, ".json");
  if (isTauri) {
    const destPath = await save({
      defaultPath: slug,
      filters: [{ name: "CSL JSON", extensions: ["json"] }],
    });
    if (!destPath) throw pickerCancelled();
    await exportText(projectId, "zotero", destPath);
    return;
  }
  const { blob } = await fetchBlob(`${BASE_URL}/api/projects/${projectId}/export/zotero`);
  triggerDownload(blob, slug);
}

export async function exportObsidian(projectId: number, projectName?: string): Promise<void> {
  const slug = slugify(projectName, projectId, ".md");
  if (isTauri) {
    const picked = await open({ directory: true, title: "Select Obsidian vault folder" });
    const destDir = Array.isArray(picked) ? picked[0] : picked;
    if (!destDir) throw pickerCancelled();
    const destPath = await pathJoin(destDir, slug);
    await exportText(projectId, "obsidian", destPath);
    return;
  }
  const { blob } = await fetchBlob(`${BASE_URL}/api/projects/${projectId}/export/obsidian`);
  triggerDownload(blob, slug);
}

/** Classify a pasted string (arXiv link/id, DOI, direct PDF URL). Pure, no network on the backend. */
export async function recognizePaperInput(input: string): Promise<RecognizedInput> {
  return libraryFetch<RecognizedInput>(
    `/api/papers/import/recognize?input=${encodeURIComponent(input)}`
  );
}

/** Fetch a direct PDF URL server-side (SSRF/size guarded) and import it. */
export async function importPdfUrl(
  url: string,
  projectId?: number
): Promise<PaperImportResult> {
  const body: PdfImportUrl = projectId
    ? { url, project_id: projectId }
    : { url };
  return libraryFetch<PaperImportResult>("/api/papers/import/pdf-url", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export async function importBibtex(
  file: File,
  projectId?: number
): Promise<BibtexImportReceipt> {
  const file_b64 = await fileToBase64(file);
  const body: BibtexImport = projectId
    ? { file_b64, project_id: projectId }
    : { file_b64 };
  return libraryFetch<BibtexImportReceipt>("/api/papers/import/bibtex", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export async function importPdf(
  file: File,
  projectId?: number
): Promise<PaperImportResult> {
  const file_b64 = await fileToBase64(file);
  const body: PdfImport = projectId ? { file_b64, project_id: projectId } : { file_b64 };
  return libraryFetch<PaperImportResult>("/api/papers/import/pdf", {
    method: "POST",
    body: JSON.stringify(body),
  });
}
