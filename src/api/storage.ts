import { save, open } from "@tauri-apps/plugin-dialog";
import { apiFetch } from "./client";
import type {
  BackupInfo,
  ImportReport,
  PreMigrationBackup,
  StorageBackup,
  StorageImport,
  StorageRestore,
} from "../types/api";

export type { BackupInfo, ImportReport, PreMigrationBackup };

/** List the copies init takes before a schema upgrade, newest first. */
export function listPreMigrationBackups(): Promise<PreMigrationBackup[]> {
  return apiFetch<PreMigrationBackup[]>("/api/storage/pre-migration-backups");
}

/** Pick a destination with the OS save dialog and snapshot the DB there.
 *  Returns null when the user cancels the dialog. */
export async function backupDatabase(): Promise<BackupInfo | null> {
  const now = new Date();
  // UTC, not local time: filenames should be consistent regardless of the user's timezone.
  const destPath = await save({
    title: "Back up library to…",
    defaultPath: `linxiv-backup-${now.getUTCFullYear()}-${String(now.getUTCMonth() + 1).padStart(2, '0')}-${String(now.getUTCDate()).padStart(2, '0')}.db`,
    filters: [{ name: "SQLite database", extensions: ["db"] }],
  });
  if (!destPath) return null;
  const body: StorageBackup = { dest_path: destPath };
  return apiFetch<BackupInfo>("/api/storage/backup", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

/** Pick a snapshot with the OS open dialog and merge it into the live DB
 *  (insert-only, nothing replaced). Returns null when the user cancels. */
export async function importDatabase(): Promise<ImportReport | null> {
  const srcPath = await open({
    title: "Import library from backup",
    filters: [{ name: "SQLite database", extensions: ["db"] }],
  });
  if (!srcPath) return null;
  const body: StorageImport = { src_path: srcPath };
  return apiFetch<ImportReport>("/api/storage/import", {
    method: "POST",
    body: JSON.stringify(body),
  });
}

/** Pick a snapshot with the OS open dialog and replace the live DB.
 *  Returns null when the user cancels the dialog. */
export async function restoreDatabase(): Promise<true | null> {
  const srcPath = await open({
    title: "Restore library from backup",
    filters: [{ name: "SQLite database", extensions: ["db"] }],
  });
  if (!srcPath) return null;
  const body: StorageRestore = { src_path: srcPath };
  await apiFetch("/api/storage/restore", {
    method: "POST",
    body: JSON.stringify(body),
  });
  return true;
}
