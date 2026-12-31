import { useMessages } from "@/i18n";
import { useEffect, useRef, useState } from "react";
import { api } from "../lib/ipc";
import type { DisplayState, DisplayTarget } from "../lib/types";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "./ui/select";

export function DisplaySelector() {
  const t = useMessages();
  const [state, setState] = useState<DisplayState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const generation = useRef(0);

  useEffect(() => {
    let active = true;
    const refresh = () => {
      const request = generation.current;
      api.getDisplayState().then((next) => {
        if (active && request === generation.current) setState(next);
      }).catch((error) => { if (active) setError(String(error)); });
    };
    refresh();
    const timer = window.setInterval(refresh, 1500);
    return () => { active = false; window.clearInterval(timer); };
  }, []);

  const value = state?.target.mode === "display" ? state.target.uuid : state?.target.mode ?? "primary";
  const select = (value: string | null) => {
    if (value === null) return;
    const target: DisplayTarget = value === "primary" || value === "all"
      ? { mode: value } : { mode: "display", uuid: value };
    generation.current += 1;
    setSaving(true);
    setError(null);
    api.setConfig("display_target", target).then(() => {
      setState((previous) => previous ? { ...previous, target, error: null } : previous);
    }).catch((error) => setError(String(error))).finally(() => setSaving(false));
  };

  const selectedUuid = state?.target.mode === "display" ? state.target.uuid : null;
  const disconnected = selectedUuid !== null && !state?.displays.some((d) => d.uuid === selectedUuid);
  const items: { value: string; label: string; title?: string }[] = [
    { value: "primary", label: t.primary },
    { value: "all", label: t.allDisplays },
    ...(state?.displays.map((display, index) => ({
      value: display.uuid,
      label: t.displayName(index + 1, display.primary),
      title: `${display.width} × ${display.height}`,
    })) ?? []),
    ...(disconnected ? [{ value: selectedUuid, label: t.disconnectedDisplay }] : []),
  ];
  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between gap-2 text-xs">
        <span className="shrink-0">{t.remoteDisplay}</span>
        <Select items={items} value={value} onValueChange={select} disabled={!state || saving}>
          <SelectTrigger className="h-7 w-[180px] text-xs" aria-label={t.displayLabel}><SelectValue /></SelectTrigger>
          <SelectContent>
            {items.map((item) => (
              <SelectItem key={item.value} value={item.value}
                disabled={disconnected && item.value === selectedUuid}
                title={item.title}>
                {item.label}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {(error || state?.error) && <p role="alert" className="text-xs text-destructive">{error || state?.error}</p>}
    </div>
  );
}
