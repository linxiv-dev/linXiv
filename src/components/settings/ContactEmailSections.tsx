import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { getSettings, updateEnv } from "../../api/settings";
import { useSources } from "../../hooks/useSources";
import { Button } from "../ui/button";
import { Input } from "../ui/input";
import { SettingGroup, SettingGroupLabel, SettingRow } from "./SettingRow";

/** One section per source that takes a contact address. */
export function ContactEmailSections() {
  const sources = useSources();
  return (
    <>
      {sources.map(({ name, label, mailto_key }) =>
        mailto_key ? <ContactEmailSection key={name} label={label} settingKey={mailto_key} /> : null,
      )}
    </>
  );
}

function ContactEmailSection({ label, settingKey }: { label: string; settingKey: string }) {
  const { data: settings } = useQuery({
    queryKey: ["settings"],
    queryFn: getSettings,
  });

  const [email, setEmail] = useState("");
  const [saveStatus, setSaveStatus] = useState<"idle" | "saved" | "error">("idle");
  const [populated, setPopulated] = useState(false);
  if (settings && !populated) {
    const stored = settings[settingKey];
    if (typeof stored === "string") setEmail(stored);
    setPopulated(true);
  }

  function handleSave() {
    setSaveStatus("idle");
    updateEnv(settingKey, email)
      .then(() => setSaveStatus("saved"))
      .catch((err) => {
        console.error(err);
        setSaveStatus("error");
      });
  }

  return (
    <div>
      <SettingGroupLabel>{label}</SettingGroupLabel>
      <SettingGroup>
        <SettingRow
          label="Contact email"
          description={`Sent with requests so ${label} can identify this app and give it polite API access.`}
        >
          <Input
            type="email"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            placeholder="you@example.com"
            aria-label={`${label} contact email`}
            style={{ maxWidth: 320 }}
          />
          <Button size="sm" onClick={handleSave}>
            Save
          </Button>
          {saveStatus === "saved" && <span className="text-xs text-success">Saved</span>}
          {saveStatus === "error" && <span className="text-xs text-danger">Failed to save</span>}
        </SettingRow>
      </SettingGroup>
    </div>
  );
}
