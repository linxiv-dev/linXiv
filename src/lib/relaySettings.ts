// The relay fields `SharingSection` PATCHes. GET redacts the stored token to
// `p2p_relay_auth_token_SET`, so a blank field must not overwrite it.
export type RelayUpdates = {
  p2p_relay_url: string;
  p2p_relay_auth_token?: string;
  p2p_relay_only: boolean;
};

/** Sends the token only when the user typed one or asked to clear it. */
export function relayUpdates(
  url: string,
  token: string,
  clearToken: boolean,
  only: boolean,
): RelayUpdates {
  const t = token.trim();
  return {
    p2p_relay_url: url.trim(),
    ...(t || clearToken ? { p2p_relay_auth_token: t } : {}),
    p2p_relay_only: only,
  };
}
