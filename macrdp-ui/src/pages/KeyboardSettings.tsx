import { useMessages } from "@/i18n";
import { useEffect, useId, useMemo, useRef, useState } from "react";
import { ArrowRight, Keyboard, Loader2, Pencil, Plus, Search, Trash2 } from "lucide-react";
import { listen } from "@tauri-apps/api/event";
import { api } from "../lib/ipc";
import type { KeyChord, KeyMapping, KeyModifier, KeyOption, RecordedKey } from "../lib/types";
import { ChordRecorder, keyIdFromCode, modifiers } from "../lib/keyboard-recording";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";

type Side = "from" | "to";
const modifierLabels: Record<Side, Record<KeyModifier, string>> = {
  from: { control: "Ctrl", alt: "Alt", shift: "Shift", meta: "Meta" },
  to: { control: "Control", alt: "Option", shift: "Shift", meta: "Command" },
};
let recordingSequence = 0;

function keyLabel(key: KeyOption, side: Side) {
  return side === "from" ? key.windows.replace("Win", "Meta") : key.mac;
}

function chordLabel(chord: KeyChord, side: Side, keys: KeyOption[]) {
  const key = keys.find((key) => key.id === chord.key);
  return [...modifiers.filter((modifier) => chord.modifiers.includes(modifier))
    .map((modifier) => modifierLabels[side][modifier]), key ? keyLabel(key, side) : chord.key].join(" + ");
}

function ChordEditor({ side, chord, keys, disabled, onChange }: {
  side: Side;
  chord: KeyChord;
  keys: KeyOption[];
  disabled: boolean;
  onChange: (chord: KeyChord) => void;
}) {
  const t = useMessages();
  const sideLabels = { from: t.fromKey, to: t.toKey };

  const id = useId();
  const [recording, setRecording] = useState<number | null>(null);
  const [ready, setReady] = useState(false);
  const [preview, setPreview] = useState<KeyChord | null>(null);
  const [hint, setHint] = useState("");
  const [picker, setPicker] = useState<KeyChord | null>(null);
  const [search, setSearch] = useState("");
  const pickerButtonRef = useRef<HTMLButtonElement>(null);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;

  useEffect(() => {
    if (recording === null) return;
    let disposed = false;
    let enabled = false;
    const recorder = new ChordRecorder();
    const unlisteners: (() => void)[] = [];
    const stop = () => { enabled = false; setRecording(null); };
    const accept = (key: string | null, pressed: boolean, activeModifiers: KeyModifier[] = []) => {
      if (!enabled || disposed) return;
      if (key === "escape" || key === "tab") { stop(); return; }
      if (!key || !keys.some((option) => option.id === key)) {
        setHint(t.unknownKey);
        return;
      }
      if (pressed) {
        setPreview(recorder.keyDown(key, activeModifiers));
      } else {
        const result = recorder.keyUp(key);
        if (result) { onChangeRef.current(result); stop(); }
      }
    };
    const onKey = (event: KeyboardEvent) => {
      if (event.code === "Tab") { stop(); return; }
      event.preventDefault();
      event.stopImmediatePropagation();
      if (event.repeat) return;
      const activeModifiers = modifiers.filter((modifier) => ({
        control: event.ctrlKey, alt: event.altKey, shift: event.shiftKey, meta: event.metaKey,
      })[modifier]);
      accept(keyIdFromCode(event.code) ?? null, event.type === "keydown", activeModifiers);
    };
    window.addEventListener("keydown", onKey, true);
    window.addEventListener("keyup", onKey, true);
    window.addEventListener("blur", stop);
    window.addEventListener("pointerdown", stop, true);
    const onVisibility = () => { if (document.hidden) stop(); };
    document.addEventListener("visibilitychange", onVisibility);
    const register = async () => {
      if (side === "from") {
        const unlisten = await listen<RecordedKey>("recorded-key", ({ payload }) => {
          if (payload.session !== recording) return;
          if (payload.key === "tab" && payload.pressed) pickerButtonRef.current?.focus();
          accept(payload.key, payload.pressed);
        });
        if (disposed) { unlisten(); return; }
        unlisteners.push(unlisten);
        await api.setKeyboardRecording(recording);
        if (disposed) { await api.setKeyboardRecording(null); return; }
      }
      const unlisten = await listen("connection-event", stop);
      if (disposed) { unlisten(); return; }
      unlisteners.push(unlisten);
      enabled = true;
      setReady(true);
    };
    void register().catch((error: unknown) => {
      if (!disposed) { setHint(t.recordError(error)); stop(); }
    });
    return () => {
      disposed = true;
      unlisteners.forEach((unlisten) => unlisten());
      window.removeEventListener("keydown", onKey, true);
      window.removeEventListener("keyup", onKey, true);
      window.removeEventListener("blur", stop);
      window.removeEventListener("pointerdown", stop, true);
      document.removeEventListener("visibilitychange", onVisibility);
      if (side === "from") void api.setKeyboardRecording(null).catch((error: unknown) => setHint(t.stopRecordError(error)));
    };
  }, [recording, side, keys, t]);

  const filtered = keys.filter((key) => `${key.windows} ${keyLabel(key, "from")} ${key.mac} ${key.id} ${key.group}`.toLowerCase().includes(search.toLowerCase().trim()));
  const groups = [...new Set(filtered.map((key) => key.group))];
  return (
    <div className="min-w-0 space-y-2">
      <label htmlFor={id} className="block text-xs font-medium text-text-secondary">{sideLabels[side]}</label>
      <Button id={id} variant="outline" disabled={disabled} aria-label={t.recordKey(side === "from")}
        aria-pressed={recording !== null}
        className={`h-auto min-h-16 w-full whitespace-normal px-3 py-3 text-xs ${recording !== null ? "border-primary bg-primary/5" : "bg-background"}`}
        onClick={() => {
          setPicker(null); setPreview(null); setHint(""); setReady(false);
          setRecording(++recordingSequence);
        }}>
        <Keyboard size={16} />
        {recording !== null ? (preview ? chordLabel(preview, side, keys) : ready ? t.pressKey : t.preparing)
          : chord.key ? chordLabel(chord, side, keys) : t.record}
      </Button>
      <div className="flex items-center justify-between gap-2">
        <Button ref={pickerButtonRef} variant="link" size="xs" disabled={disabled} aria-expanded={picker !== null} aria-label={t.pickKey(side === "from")}
          onClick={() => { setRecording(null); setPicker(picker ? null : chord); setSearch(""); setHint(""); }}>
          <Search size={12} />{t.chooseKey}
        </Button>
        {recording !== null && <Button variant="ghost" size="xs" onClick={() => setRecording(null)}>{t.cancelRecording}</Button>}
      </div>
      {recording !== null && <p role="status" className="text-[11px] text-text-muted">{t.recordTip}</p>}
      {hint && <p role="alert" className="text-[11px] text-destructive">{hint}</p>}
      {picker && (
        <section aria-label={t.pickKey(side === "from")} className="space-y-3 rounded-lg border border-border bg-background p-3">
          <Input autoFocus aria-label={t.findKey(side === "from")} placeholder={t.searchKey} value={search} onChange={(event) => setSearch(event.target.value)} className="text-xs" />
          <div className="max-h-44 space-y-2 overflow-y-auto" aria-label={t.availableKeys}>
            {groups.map((group) => <div key={group}>
              <p className="mb-1 text-[10px] text-text-muted">{group}</p>
              <div className="flex flex-wrap gap-1">
                {filtered.filter((key) => key.group === group).map((key) => <Button key={key.id} size="xs" variant={picker.key === key.id ? "default" : "ghost"}
                  aria-pressed={picker.key === key.id} onClick={() => setPicker({ ...picker, key: key.id })}>{keyLabel(key, side)}</Button>)}
              </div>
            </div>)}
            {filtered.length === 0 && <p className="py-2 text-xs text-text-muted">{t.noKey}</p>}
          </div>
          <fieldset>
            <legend className="mb-1.5 text-[11px] text-text-muted">{t.modifiers}</legend>
            <div className="flex flex-wrap gap-1">
              {modifiers.map((modifier) => <Button key={modifier} size="xs" variant={picker.modifiers.includes(modifier) ? "default" : "outline"}
                aria-pressed={picker.modifiers.includes(modifier)} aria-label={`${sideLabels[side]} ${modifierLabels[side][modifier]}`}
                onClick={() => setPicker({ ...picker, modifiers: picker.modifiers.includes(modifier)
                  ? picker.modifiers.filter((value) => value !== modifier) : modifiers.filter((value) => value === modifier || picker.modifiers.includes(value)) })}>
                {modifierLabels[side][modifier]}
              </Button>)}
            </div>
          </fieldset>
          <p className="break-words text-xs text-text-secondary">{picker.key ? chordLabel(picker, side, keys) : t.selectKey}</p>
          <div className="flex justify-end gap-2">
            <Button variant="ghost" size="xs" onClick={() => setPicker(null)}>{t.cancelSelection}</Button>
            <Button size="xs" disabled={!picker.key} onClick={() => { onChange(picker); setPicker(null); }}>{t.useKey}</Button>
          </div>
        </section>
      )}
    </div>
  );
}

export default function KeyboardSettings() {
  const t = useMessages();
  const [options, setKeys] = useState<KeyOption[]>([]);
  const keys = useMemo(() => options.map((key) => ({
    ...key,
    group: t.keyName(key.group),
    windows: t.keyName(key.windows),
    mac: t.keyName(key.mac),
  })), [options, t]);
  const [mappings, setMappings] = useState<KeyMapping[]>([]);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [draft, setDraft] = useState<KeyMapping | null>(null);
  const [editIndex, setEditIndex] = useState<number | null>(null);

  const load = () => {
    setLoading(true);
    setError(null);
    Promise.all([api.getConfig(), api.getKeyboardKeys()])
      .then(([config, options]) => {
        setMappings(config.keyboard_mappings);
        setKeys(options);
      })
      .catch((error: unknown) => setError(t.mappingError(error)))
      .finally(() => setLoading(false));
  };

  useEffect(() => { load(); }, []);

  const persist = (next: KeyMapping[]) => {
    setSaving(true);
    setError(null);
    api.setConfig("keyboard_mappings", next)
      .then(() => {
        setMappings(next);
        setDraft(null);
        setEditIndex(null);
      })
      .catch((error: unknown) => setError(t.saveError(error)))
      .finally(() => setSaving(false));
  };

  const saveDraft = () => {
    if (!draft || !draft.from.key || !draft.to.key) return;
    const duplicate = mappings.some((rule, index) => index !== editIndex
      && rule.from.key === draft.from.key
      && [...rule.from.modifiers].sort().join(",") === [...draft.from.modifiers].sort().join(","));
    if (duplicate) {
      setError(t.duplicate);
      return;
    }
    const next = editIndex === null
      ? [...mappings, draft]
      : mappings.map((rule, index) => index === editIndex ? draft : rule);
    persist(next);
  };

  if (loading) {
    return <div className="flex items-center justify-center gap-2 py-20 text-sm text-text-muted"><Loader2 size={16} className="animate-spin" />{t.loadingMappings}</div>;
  }

  return (
    <div className="mx-auto max-w-3xl space-y-4 p-4">
      <div className="flex items-center justify-between gap-4">
        <h1 className="text-lg font-semibold text-text">{t.keyMappings}</h1>
        <Button size="sm" disabled={saving || draft !== null || keys.length === 0} onClick={() => {
          setEditIndex(null);
          setDraft({ from: { key: "", modifiers: [] }, to: { key: "", modifiers: [] } });
          setError(null);
        }}>
          <Plus size={14} />{t.addMapping}
        </Button>
      </div>

      {error && (
        <div role="alert" className="rounded-lg border border-destructive/30 bg-destructive/5 p-3 text-xs text-destructive">
          {error}
          {keys.length === 0 && <Button variant="outline" size="xs" className="ml-2" onClick={load}>{t.retry}</Button>}
        </div>
      )}

      {draft && (
        <section aria-label={t.editor} className="rounded-lg border border-border bg-card p-4">
          <h2 className="mb-4 text-sm font-medium text-text">{editIndex === null ? t.addMapping : t.editMapping}</h2>
          <div className="grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)] items-start gap-4">
            <ChordEditor side="from" chord={draft.from} keys={keys} disabled={saving} onChange={(from) => setDraft({ ...draft, from })} />
            <ArrowRight size={16} className="mt-9 text-text-muted" aria-hidden="true" />
            <ChordEditor side="to" chord={draft.to} keys={keys} disabled={saving} onChange={(to) => setDraft({ ...draft, to })} />
          </div>
          <div className="mt-4 flex justify-end gap-2 border-t border-border pt-3">
            <Button variant="outline" size="sm" disabled={saving} onClick={() => { setDraft(null); setEditIndex(null); setError(null); }}>{t.cancel}</Button>
            <Button size="sm" disabled={saving || !draft.from.key || !draft.to.key} onClick={saveDraft}>
              {saving && <Loader2 size={14} className="animate-spin" />}{saving ? t.saving : t.saveMapping}
            </Button>
          </div>
        </section>
      )}

      {mappings.length === 0 && !draft && keys.length > 0 && (
        <div className="flex flex-col items-center rounded-lg border border-dashed border-border bg-card/50 px-6 py-12 text-center">
          <Keyboard size={28} className="mb-3 text-text-muted" />
          <p className="text-sm text-text-secondary">{t.noMappings}</p>
        </div>
      )}

      {mappings.length > 0 && (
        <section aria-label={t.savedMappings} className="space-y-2">
          <h2 className="text-xs text-text-muted">{t.customMappings} · {mappings.length}</h2>
          {mappings.map((rule, index) => (
            <div key={index} className="grid grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)_auto] items-center gap-3 rounded-lg border border-border bg-card p-3">
              <div className="min-w-0">
                <div className="mb-1 text-[10px] text-text-muted">{t.fromKey}</div>
                <div className="break-words text-xs font-medium text-text">{chordLabel(rule.from, "from", keys)}</div>
              </div>
              <ArrowRight size={14} className="text-text-muted" aria-hidden="true" />
              <div className="min-w-0">
                <div className="mb-1 text-[10px] text-text-muted">{t.toKey}</div>
                <div className="break-words text-xs font-medium text-text">{chordLabel(rule.to, "to", keys)}</div>
              </div>
              <div className="flex gap-1">
                <Button variant="ghost" size="icon-xs" aria-label={t.editNumber(index + 1)} title={t.edit} disabled={saving || draft !== null} onClick={() => {
                  setEditIndex(index); setDraft(rule); setError(null);
                }}><Pencil size={13} /></Button>
                <Button variant="ghost" size="icon-xs" aria-label={t.deleteNumber(index + 1)} title={t.delete} disabled={saving || draft !== null} onClick={() => persist(mappings.filter((_, position) => position !== index))}>
                  <Trash2 size={13} />
                </Button>
              </div>
            </div>
          ))}
        </section>
      )}
    </div>
  );
}
