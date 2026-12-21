import { useState } from "react";
import { useNavigate } from "react-router";
import { useMutation, useQuery } from "@tanstack/react-query";
import { reconnectRelay, setReading, shareErrText, sharingAvailable } from "../../api/share";
import { getSettings, updateSettings } from "../../api/settings";
import { relayUpdates } from "../../lib/relaySettings";
import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { Toggle } from "../ui/toggle";
import { SettingGroup, SettingGroupLabel, SettingRow } from "./SettingRow";

// Ticket generation, join-by-ticket, and the received-shares list live on
// the SharePage (/shared). This section holds device/relay-level sharing
// settings instead.
export function SharingSection() {
  const navigate = useNavigate();
  const { data: settings, isLoading } = useQuery({ queryKey: ["settings"], queryFn: getSettings });

  const [relayUrl, setRelayUrl] = useState("");
  // The stored token is redacted on read, so the field only ever holds a new
  // one; blank keeps the stored token unless the user asked to clear it.
  const [relayToken, setRelayToken] = useState("");
  const [clearToken, setClearToken] = useState(false);
  const [relayOnly, setRelayOnly] = useState(false);
  const [populated, setPopulated] = useState(false);
  if (settings && !populated) {
    setRelayUrl(settings.p2p_relay_url ?? "");
    setRelayOnly(settings.p2p_relay_only === true);
    setPopulated(true);
  }
  const tokenStored = settings?.p2p_relay_auth_token_SET === true && !clearToken;

  // Persists the fields above, then rebinds the p2p node against them —
  // no app restart needed (route/share.rs::reconnect_relay).
  const reconnectMutation = useMutation({
    mutationFn: async () => {
      await updateSettings(relayUpdates(relayUrl, relayToken, clearToken, relayOnly));
      await reconnectRelay();
    },
    onSuccess: () => {
      setRelayToken("");
      setClearToken(false);
    },
  });

  if (!sharingAvailable) {
    return (
      <div>
        <SettingGroupLabel>Sharing</SettingGroupLabel>
        <SettingGroup>
          <SettingRow
            label="Project sharing"
            description="Peer-to-peer sharing runs over the desktop app's network node and isn't available in the browser preview."
          />
        </SettingGroup>
      </div>
    );
  }

  return (
    <div>
      <SettingGroupLabel>Sharing</SettingGroupLabel>
      <SettingGroup>
        <SettingRow
          label="Project sharing"
          description="Manage project sharing, invites, and members from the Sharing page."
        >
          <Button variant="primary" size="sm" onClick={() => navigate("/shared")}>
            Open Sharing
          </Button>
        </SettingRow>
        <SettingRow
          label="Show what I'm reading"
          description="Members of a shared project can see which of its papers you have open. Online status is always shared with members."
        >
          <Toggle
            checked={settings?.share_presence_reading === true}
            onChange={(v) => {
              void updateSettings({ share_presence_reading: v });
              if (!v) void setReading(null);
            }}
            disabled={isLoading}
            aria-label="Show what I'm reading"
          />
        </SettingRow>
        <SettingRow
          label="Relay server"
          description="Self-hosted iroh relay instead of the public n0 relays. Leave blank for the default."
        >
          <Input
            type="text"
            value={relayUrl}
            onChange={(e) => setRelayUrl(e.target.value)}
            placeholder="https://relay.example.com"
            aria-label="Custom relay URL"
            style={{ width: 240 }}
          />
        </SettingRow>
        <SettingRow
          label="Relay auth token"
          description={
            clearToken
              ? "The saved token will be removed when you apply relay changes."
              : "Bearer token for a relay configured with shared_token access. Optional."
          }
        >
          <Input
            type="password"
            value={relayToken}
            onChange={(e) => {
              setRelayToken(e.target.value);
              if (e.target.value) setClearToken(false);
            }}
            placeholder={tokenStored ? "Saved; type to replace" : "(optional)"}
            aria-label="Relay auth token"
            style={{ width: 240 }}
          />
          {tokenStored && !relayToken && (
            <Button size="sm" onClick={() => setClearToken(true)}>
              Clear
            </Button>
          )}
        </SettingRow>
        <SettingRow
          label="Only use this relay"
          description="Refuse to reconnect if this relay isn't configured or fails to bind, instead of falling back to the public n0 relay."
        >
          <Toggle
            checked={relayOnly}
            onChange={setRelayOnly}
            disabled={isLoading}
            aria-label="Only use this relay"
          />
        </SettingRow>
        <SettingRow
          label="Apply relay changes"
          description={
            reconnectMutation.isError
              ? shareErrText(reconnectMutation.error)
              : reconnectMutation.isSuccess
                ? "Reconnected."
                : "Saves the settings above and rebinds the p2p node; no app restart needed."
          }
        >
          <Button
            size="sm"
            onClick={() => reconnectMutation.mutate()}
            disabled={reconnectMutation.isPending}
          >
            {reconnectMutation.isPending ? "Reconnecting…" : "Save & Reconnect"}
          </Button>
        </SettingRow>
      </SettingGroup>
    </div>
  );
}
