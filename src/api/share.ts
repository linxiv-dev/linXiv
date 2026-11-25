import { ApiError, apiFetch, isTauri } from "./client";
import type {
  SummaryRow as SharedSummary,
  MemberRow as ShareMember,
  ShareSettings,
  SyncDirection as ShareDirection,
  SharedProjectsListing,
  ReceivedListing,
  MembersListing,
  AdminTransferred,
  TicketMinted,
  ImportedReceipt,
  UnlinkedReceipt,
  LeftReceipt,
  UnpublishedReceipt,
  PublishedReceipt,
  RoleChanged,
  RekeyedReceipt,
  RemovedReceipt,
  RevokedReceipt,
  SharedPdfSaved,
  MemberCode,
  InviteMinted,
  PresenceListing,
  PresenceUpdate,
  SyncReceipt,
  SyncReason,
  JoinReply,
  MemberRole,
  ShareInviteBody,
  ReceivedDetail,
  ReceivedPaper,
} from "../types/api";

export type {
  SharedSummary,
  ShareMember,
  ShareSettings,
  ShareDirection,
  SyncReceipt,
  SyncReason,
  MembersListing,
  MemberRole,
  PresenceListing,
};

/** Narrower than lib/errText: only ApiError messages surface in the sharing UI,
 * so no other exception leaks its raw message. */
export function shareErrText(e: unknown): string {
  return e instanceof ApiError ? e.message : "Unexpected sharing error";
}

export const sharingAvailable = isTauri;

/** Summaries of every project published (shared out) from this library. */
export async function listShared(): Promise<SharedSummary[]> {
  const res = await apiFetch<SharedProjectsListing>("/api/share/projects");
  return res.shared_projects;
}

/** Publish the project (if needed) and mint a one-time, pasteable ticket
 *  carrying this node's address + an unguessable capability. */
export async function createShareTicket(projectId: number): Promise<string> {
  const res = await apiFetch<TicketMinted>(
    `/api/share/project/${projectId}/ticket`,
    { method: "POST" }
  );
  return res.ticket;
}

/** Shown once a join looks stuck. QUIC has no connection-refused, so an offline
 *  host can only time out (15s, `DIAL_TIMEOUT` in the p2p crate). Stays
 *  conditional: a host that *refuses* this device saves nothing. */
export const JOIN_SLOW_HINT =
  "Connecting to the host… If they are offline this takes about 15 seconds, and the invite is saved to finish syncing later.";

/** Dial a ticket's sender, fetch the shared project, store it as a read-only
 *  mirror. Returns its summary (counts only), or `pending` when an e2ee
 *  invite's host could not be reached: {@link listReceived} keeps `pending` set
 *  until its first sync lands. */
export async function joinShare(ticket: string): Promise<JoinReply> {
  return apiFetch("/api/share/join", {
    method: "POST",
    body: JSON.stringify({ ticket }),
  });
}

/** Summaries of every shared project received via {@link joinShare}. */
export async function listReceived(): Promise<SharedSummary[]> {
  const res = await apiFetch<ReceivedListing>("/api/share/received");
  return res.received;
}

/** Merge a received mirror into the canonical library (additive + update).
 *  Creates the linked local project on first import. */
export async function importReceived(shareId: string): Promise<ImportedReceipt> {
  return apiFetch(`/api/share/received/${shareId}/import`, { method: "POST" });
}

/** Detach the linked local project from a received share. Membership, mirror and
 *  project all stay; interval sync keeps refreshing the mirror but stops
 *  importing until {@link importReceived} makes a new link. */
export async function unlinkShare(shareId: string): Promise<UnlinkedReceipt> {
  return apiFetch(`/api/share/received/${shareId}/unlink`, { method: "POST" });
}

/** One-shot sync of a single share, honoring its paused/direction settings. */
export async function syncShare(shareId: string): Promise<SyncReceipt> {
  return apiFetch(`/api/share/${shareId}/sync`, { method: "POST" });
}

/** Drop a received mirror (+ ticket + settings) and forget the p2p registration
 *  behind it, so a rejoin adopts from scratch. The linked local project stays.
 *  `forgotten: false` means the node was offline and the registration survived,
 *  so a rejoin would reuse the old doc. */
export async function leaveShare(shareId: string): Promise<LeftReceipt> {
  return apiFetch(`/api/share/received/${shareId}/leave`, { method: "POST" });
}

/** Stop serving a published project (deletes the shared doc; SHARE_ID stays
 *  on the project so a republish reuses the same identity). */
export async function unpublishShare(
  shareId: string
): Promise<UnpublishedReceipt> {
  return apiFetch(`/api/share/${shareId}/unpublish`, { method: "POST" });
}

/** Rebind the p2p node against the saved relay settings (Settings → Sharing)
 *  without restarting the app. Save via `updateSettings` first, then call this. */
export async function reconnectRelay(): Promise<void> {
  await apiFetch("/api/share/relay/reconnect", { method: "POST" });
}

/** This device's pasteable membership code — sent to a host to be invited
 *  to an encrypted share. */
export async function memberCode(): Promise<string> {
  const res = await apiFetch<MemberCode>("/api/share/member_code");
  return res.code;
}

/** Publish the project as an end-to-end encrypted share. No ticket — access
 *  is granted per-device via {@link inviteMember}. */
export async function publishSecure(
  projectId: number
): Promise<PublishedReceipt> {
  return apiFetch(`/api/share/project/${projectId}/publish_secure`, {
    method: "POST",
  });
}

/** Grant a device access to an e2ee share and mint its pasteable invite
 *  string. Admin-tier op, from the hosting device or a co-admin's. */
export async function inviteMember(
  shareId: string,
  invite: ShareInviteBody
): Promise<string> {
  const res = await apiFetch<InviteMinted>(`/api/share/${shareId}/invite`, {
    method: "POST",
    body: JSON.stringify(invite),
  });
  return res.invite;
}

/** Members of an e2ee share this device administers, plus this device's own
 *  member id and admin-tier standing (drives which controls the UI offers). */
export async function listMembers(shareId: string): Promise<MembersListing> {
  return apiFetch<MembersListing>(`/api/share/${shareId}/members`);
}

/** Change a member's role (viewer ↔ editor, or promote to co-admin — the
 *  co-admin grant is THE ADMIN's alone; "admin" only moves via
 *  {@link transferAdmin}). */
export async function setMemberRole(
  shareId: string,
  memberId: string,
  role: Exclude<MemberRole, "admin">
): Promise<RoleChanged> {
  return apiFetch(`/api/share/${shareId}/member/${memberId}/role`, {
    method: "POST",
    body: JSON.stringify({ role }),
  });
}

/** Hand THE ADMIN role to a co-admin. The old admin becomes a co-admin —
 *  powers travel with the role; hosting stays where it is. */
export async function transferAdmin(
  shareId: string,
  memberId: string
): Promise<AdminTransferred> {
  return apiFetch(`/api/share/${shareId}/transfer_admin`, {
    method: "POST",
    body: JSON.stringify({ member_id: memberId }),
  });
}

/** Re-encrypt a hosted share's whole history (and its PDF blobs) under the
 *  current key, then republish. Repairs members who joined after the content was
 *  encrypted and can decrypt none of it — their sync reports `no_key > 0` with
 *  `applied` stuck at 0. */
export async function rekeyShare(shareId: string): Promise<RekeyedReceipt> {
  return apiFetch(`/api/share/${shareId}/rekey`, { method: "POST" });
}

/** Revoke a member and drop their row, so re-inviting the same device starts
 *  clean. Use over {@link revokeMember} when the invite is redone, not withdrawn. */
export async function removeMember(
  shareId: string,
  memberId: string
): Promise<RemovedReceipt> {
  return apiFetch(`/api/share/${shareId}/member/${memberId}/remove`, {
    method: "POST",
  });
}

/** Revoke a member: stops receiving future updates; content already synced
 *  stays on their device. */
export async function revokeMember(
  shareId: string,
  memberId: string
): Promise<RevokedReceipt> {
  return apiFetch(`/api/share/${shareId}/revoke`, {
    method: "POST",
    body: JSON.stringify({ member_id: memberId }),
  });
}

/** Papers of one received mirror. */
export async function listReceivedPapers(
  shareId: string
): Promise<ReceivedPaper[]> {
  const res = await apiFetch<ReceivedDetail>(`/api/share/received/${shareId}`);
  return res.papers;
}

/** Fetch + decrypt one shared PDF blob and save it to the managed PDF dir. */
export async function downloadSharedPdf(
  shareId: string,
  sourceId: string
): Promise<SharedPdfSaved> {
  return apiFetch(`/api/share/${shareId}/pdf`, {
    method: "POST",
    body: JSON.stringify({ source_id: sourceId }),
  });
}

/** Every member's last heartbeat on an e2ee share; open to all roles. */
export async function getPresence(shareId: string): Promise<PresenceListing> {
  return apiFetch(`/api/share/${shareId}/presence`);
}

let readingChain: Promise<unknown> = Promise.resolve();

/** Opt-in "reading ..." indicator: the paper's source_id, or null to clear.
 * Lands only in shares that contain the paper. */
export function setReading(reading: string | null): Promise<void> {
  const body: PresenceUpdate = { reading };
  // Serialized: callers fire and forget, so a clear+set racing on paper
  // navigation could otherwise land out of order and blank the new paper.
  const next = readingChain.then(() =>
    apiFetch<void>("/api/share/presence", {
      method: "POST",
      body: JSON.stringify(body),
    })
  );
  readingChain = next.catch(() => {});
  return next;
}


export async function getShareSettings(
  shareId: string
): Promise<ShareSettings> {
  return apiFetch(`/api/share/${shareId}/settings`);
}

export async function updateShareSettings(
  shareId: string,
  patch: Partial<ShareSettings>
): Promise<ShareSettings> {
  return apiFetch(`/api/share/${shareId}/settings`, {
    method: "PUT",
    body: JSON.stringify(patch),
  });
}
