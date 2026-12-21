import { libraryFetch } from "../stores/backend.ts";
import type {
  Annotation,
  AnnotationCreate,
  AnnotationUpdate,
  DeletedAnnotation,
  UpdatedAnnotation,
} from "../types/api";

export type { AnnotationCreate };

/** Every annotation on the paper, across the library and all projects. */
export async function getAnnotations(sourceId: string): Promise<Annotation[]> {
  const params = new URLSearchParams({ source_id: sourceId });
  return libraryFetch<Annotation[]>(`/api/annotations?${params.toString()}`);
}

export async function createAnnotation(
  body: AnnotationCreate
): Promise<Annotation> {
  return libraryFetch("/api/annotations", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export async function updateAnnotation(
  id: number,
  comment: string,
  anchor?: string
): Promise<UpdatedAnnotation> {
  const body: Omit<AnnotationUpdate, "annotation_id"> = {
    comment,
    anchor: anchor ?? null,
  };
  return libraryFetch(`/api/annotations/${id}`, {
    method: "PATCH",
    body: JSON.stringify(body),
  });
}

export async function deleteAnnotation(id: number): Promise<DeletedAnnotation> {
  return libraryFetch(`/api/annotations/${id}`, { method: "DELETE" });
}
