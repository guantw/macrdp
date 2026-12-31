import { useMessages } from "@/i18n";
import { useState } from "react";
import { ArrowUpRight, Check, ChevronRight, FolderSearch, Monitor, MousePointer2, RefreshCw } from "lucide-react";
import { Button } from "../components/ui/button";
import { api } from "../lib/ipc";
import type { PermissionStatus } from "../lib/types";

interface PermissionsProps {
  permissions?: PermissionStatus | null;
  onRefresh: () => Promise<void>;
}

function Permissions({ permissions, onRefresh }: PermissionsProps) {
  const t = useMessages();
  const permissionDefs = [
    { key: "screen_capture", name: t.screenRecording, icon: Monitor },
    { key: "accessibility", name: t.accessibility, icon: MousePointer2 },
  ] as const;

  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState("");

  return (
    <div className="flex flex-col gap-3 p-4">
      <div className="flex items-center justify-between">
        <h1 className="text-base font-semibold text-text">{t.permissions}</h1>
        <Button
          size="xs"
          variant="ghost"
          disabled={refreshing}
          onClick={() => {
            setError("");
            setRefreshing(true);
            onRefresh().finally(() => setRefreshing(false));
          }}
        >
          <RefreshCw className={refreshing ? "animate-spin" : ""} />
          {t.recheck}
        </Button>
      </div>

      {permissionDefs.map(({ key, name, icon: Icon }) => {
        const granted = permissions?.[key];
        let status = granted ? t.granted : t.notGranted;
        if (permissions === undefined) status = t.checking;
        if (permissions === null) status = t.checkFailed;
        return (
          <div key={key} className="flex items-center gap-2.5 rounded-[8px] bg-card p-3">
            <Icon size={20} className="text-text-muted" />
            <div className="flex-1">
              <div className="text-xs font-medium text-text">{name}</div>
              <div className="flex items-center gap-1 text-[11px] text-text-muted">
                {granted && <Check size={13} className="text-green" />}
                {status}
              </div>
            </div>
            <Button
              size="xs"
              variant={granted === false ? "default" : "outline"}
              aria-label={t.openPane(name)}
              onClick={() => {
                setError("");
                api.openSystemPreferences(key).catch(() => {
                  setError(t.paneError(name));
                });
              }}
            >
              {t.openPreferences}
              <ArrowUpRight />
            </Button>
          </div>
        );
      })}

      <details className="group rounded-[8px] bg-card text-xs text-text">
        <summary className="flex cursor-pointer list-none items-center gap-1.5 p-3 font-medium [&::-webkit-details-marker]:hidden">
          <ChevronRight size={14} className="text-text-muted group-open:rotate-90" />
          {t.permissionQuestion}
        </summary>
        <div className="space-y-2 px-3 pb-3 pl-8 leading-relaxed text-text-secondary">
          <p>{t.permissionHelp}</p>
          <ol className="list-decimal space-y-1 pl-4">
            <li>{t.removeOld}</li>
            <li>
              {t.dragApp}
              <div className="mt-2 mb-2">
                <Button
                  size="xs"
                  variant="outline"
                  onClick={() => {
                    setError("");
                    api.revealCurrentApp().catch(() => {
                      setError(t.finderError);
                    });
                  }}
                >
                  <FolderSearch />
                  {t.reveal}
                </Button>
              </div>
            </li>
            <li>{t.enableApp}</li>
          </ol>
        </div>
      </details>
      {error && <p role="alert" className="text-xs text-red">{error}</p>}
    </div>
  );
}

export default Permissions;
