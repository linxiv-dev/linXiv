import { libraryFetch } from "../stores/backend.ts";
import { apiFetch } from "./client.ts";
import type {
  AddedPapers,
  PaperMembershipReceipt,
  Project,
  ProjectCreate,
  ProjectAddPapers,
  ProjectUpdate,
  RestoredProject,
} from "../types/api";

export type ProjectCreateBody = ProjectCreate;
export type ProjectUpdateBody = Omit<ProjectUpdate, "project_id">;

export async function listProjects(status = "active"): Promise<Project[]> {
  return libraryFetch<Project[]>(`/api/projects?status=${status}`);
}

export async function getProject(id: number): Promise<Project> {
  return libraryFetch<Project>(`/api/projects/${id}`);
}

export async function createProject(
  body: ProjectCreateBody
): Promise<Project> {
  return libraryFetch("/api/projects", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

/** Always-local variants for local-only flows (sharing publishes from the
 *  local library): skip libraryFetch's default-backend routing. */
export async function listProjectsLocal(status = "active"): Promise<Project[]> {
  return apiFetch<Project[]>(`/api/projects?status=${status}`);
}

export async function createProjectLocal(
  body: ProjectCreateBody
): Promise<Project> {
  return apiFetch("/api/projects", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export async function updateProject(
  id: number,
  body: ProjectUpdateBody
): Promise<Project> {
  return libraryFetch(`/api/projects/${id}`, {
    method: "PATCH",
    body: JSON.stringify(body),
  });
}

export async function deleteProject(id: number): Promise<{ deleted_project_id: number }> {
  return libraryFetch(`/api/projects/${id}`, { method: "DELETE" });
}

export async function archiveProject(id: number): Promise<{ archived_project_id: number }> {
  return libraryFetch(`/api/projects/${id}/archive`, { method: "POST" });
}

export async function restoreProject(id: number): Promise<RestoredProject> {
  return libraryFetch(`/api/projects/${id}/restore`, { method: "POST" });
}

/** Core's PaperMembershipReceipt — shared by add and remove. */
export type { PaperMembershipReceipt } from "../types/api";

// No server-side count cap; core chunks ids at 900 internally.
const BULK_ADD_CHUNK = 5_000;

/** Bulk-add papers to a project. Partial success: unknown source_ids come
 *  back in `failed` while the rest are still added. Input is deduplicated
 *  and chunked, so any list size is accepted; an empty list is a no-op. */
export async function addPapersToProject(
  projectId: number,
  sourceIds: string[]
): Promise<Pick<AddedPapers, "ok" | "failed">> {
  const ids = [...new Set(sourceIds)];
  const failed: string[] = [];
  for (let i = 0; i < ids.length; i += BULK_ADD_CHUNK) {
    const body: Omit<ProjectAddPapers, "project_id"> = {
      source_ids: ids.slice(i, i + BULK_ADD_CHUNK),
    };
    const res = await libraryFetch<AddedPapers>(
      `/api/projects/${projectId}/papers/bulk`,
      {
        method: "POST",
        body: JSON.stringify(body),
      }
    );
    failed.push(...res.failed);
  }
  return { ok: failed.length === 0, failed };
}

export async function removePaperFromProject(
  projectId: number,
  sourceId: string
): Promise<PaperMembershipReceipt> {
  return libraryFetch(
    `/api/projects/${projectId}/papers/${encodeURIComponent(sourceId)}`,
    { method: "DELETE" }
  );
}

export interface AddPapersVars {
  projectId: number;
  sourceIds: string[];
}

/** Resolves with the source_ids that could not be added rather than throwing,
 *  so callers can re-select exactly those and a retry can't re-add the rest. */
export async function addPapers({ projectId, sourceIds }: AddPapersVars): Promise<string[]> {
  const { failed } = await addPapersToProject(projectId, sourceIds);
  return failed;
}

export interface CreateProjectWithPapersVars {
  name: string;
  sourceIds: string[];
}

/** Same contract as addPapers: resolves with the failed ids. The project may
 *  exist even when the paper-add rejects, so that path resolves too. */
export async function createProjectWithPapers({
  name,
  sourceIds,
}: CreateProjectWithPapersVars): Promise<string[]> {
  const result = await createProject({ name });
  try {
    return await addPapers({ projectId: result.id, sourceIds });
  } catch {
    // The project was created; resolve so onSuccess still clears the name and
    // a retry can't create a duplicate.
    return sourceIds;
  }
}
