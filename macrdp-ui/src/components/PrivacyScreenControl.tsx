import { useMessages } from "@/i18n";
import { useEffect, useRef, useState } from "react";
import { api } from "../lib/ipc";
import type { PrivacyScreenState } from "../lib/types";
import { Switch } from "./ui/switch";

export function PrivacyScreenControl() {
  const t = useMessages();
  const [state, setState] = useState<PrivacyScreenState | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const generation = useRef(0);

  useEffect(() => {
    let active = true;
    const refresh = () => {
      const request = generation.current;
      api.getPrivacyScreenState().then((next) => {
        if (active && request === generation.current) {
          setState(next);
          setError(null);
        }
      }).catch((error) => {
        if (active && request === generation.current) setError(String(error));
      });
    };
    refresh();
    const timer = window.setInterval(refresh, 1500);
    return () => { active = false; window.clearInterval(timer); };
  }, []);

  const toggle = (enabled: boolean) => {
    generation.current += 1;
    setSaving(true);
    setError(null);
    api.setConfig("privacy_screen", enabled).then(() => {
      setState((previous) => previous ? { ...previous, enabled, error: null } : previous);
    }).catch((error) => setError(String(error))).finally(() => {
      generation.current += 1;
      setSaving(false);
    });
  };

  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between gap-2 text-xs">
        <span>{t.privacy}</span>
        <Switch aria-label={t.privacy} checked={state?.enabled ?? false}
          disabled={!state || saving} onCheckedChange={toggle} />
      </div>
      {(error || state?.error) && <p role="alert" className="text-xs text-destructive">{error || state?.error}</p>}
    </div>
  );
}
