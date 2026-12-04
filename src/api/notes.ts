import { libraryFetch } from "../stores/backend.ts";
import type { DeletedNote, Note, NoteCreate, NoteUpdate } from "../types/api";

export type NoteUpdateBody = Omit<NoteUpdate, "note_id">;

/** Every note on the paper, across the library and all projects. */
export async function getNotes(sourceId: string): Promise<Note[]> {
  const params = new URLSearchParams({ source_id: sourceId });
  return libraryFetch<Note[]>(`/api/notes?${params.toString()}`);
}

export async function getNote(id: number): Promise<Note> {
  return libraryFetch<Note>(`/api/notes/${id}`);
}

export async function createNote(body: NoteCreate): Promise<Note> {
  return libraryFetch("/api/notes", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

export async function updateNote(
  id: number,
  body: NoteUpdateBody
): Promise<Note> {
  return libraryFetch(`/api/notes/${id}`, {
    method: "PATCH",
    body: JSON.stringify(body),
  });
}

export async function deleteNote(id: number): Promise<DeletedNote> {
  return libraryFetch(`/api/notes/${id}`, { method: "DELETE" });
}
