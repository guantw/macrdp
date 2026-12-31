import { useMessages } from "@/i18n";
import { useState } from "react";
import { AlertDialog } from "@base-ui/react/alert-dialog";
import { RotateCw } from "lucide-react";
import { Button } from "./ui/button";
import type { ServerStatus } from "../lib/types";

interface RestartServerButtonProps {
  state: ServerStatus["state"];
  iconOnly?: boolean;
  temporaryPassword: boolean;
  onRestart: () => Promise<void>;
}

export function RestartServerButton({ state, iconOnly = false, temporaryPassword, onRestart }: RestartServerButtonProps) {
  const t = useMessages();
  const [open, setOpen] = useState(false);
  const [error, setError] = useState("");
  const restarting = state === "restarting";
  const label = restarting ? t.restartBusy : t.restart;

  const restart = async () => {
    setError("");
    try {
      await onRestart();
      setOpen(false);
    } catch (err) {
      setError(t.restartError(err));
    }
  };

  return (
    <AlertDialog.Root open={open} onOpenChange={(next) => {
      if (restarting) return;
      setOpen(next);
      setError("");
    }}>
      <AlertDialog.Trigger
        disabled={state !== "running"}
        title={iconOnly ? label : undefined}
        aria-label={iconOnly ? label : undefined}
        render={<Button variant={iconOnly ? "ghost" : "outline"} size={iconOnly ? "icon-xs" : "xs"} />}
      >
        <RotateCw className={restarting ? "animate-spin" : ""} />
        {!iconOnly && label}
      </AlertDialog.Trigger>
      <AlertDialog.Portal>
        <AlertDialog.Backdrop className="fixed inset-0 z-50 bg-black/25" />
        <AlertDialog.Popup className="fixed left-1/2 top-1/2 z-50 max-h-[calc(100%-2rem)] w-[calc(100%-2rem)] max-w-[340px] -translate-x-1/2 -translate-y-1/2 overflow-y-auto rounded-xl border border-border bg-card p-5 shadow-lg">
          <AlertDialog.Title className="text-sm font-semibold">{t.restartTitle}</AlertDialog.Title>
          <AlertDialog.Description className="mt-2 text-xs leading-relaxed text-muted-foreground">
            {t.restartNote}
          </AlertDialog.Description>
          {temporaryPassword && (
            <p className="mt-2 text-xs text-destructive">
              {t.restartPassword}
            </p>
          )}
          {error && <p role="alert" className="mt-2 text-xs wrap-anywhere text-destructive">{error}</p>}
          <div className="mt-4 flex justify-end gap-2">
            <AlertDialog.Close render={<Button variant="outline" size="sm" disabled={restarting} />}>
              {t.cancel}
            </AlertDialog.Close>
            <Button size="sm" disabled={state !== "running"} onClick={restart}>
              {restarting ? t.restartBusy : t.restartConfirm}
            </Button>
          </div>
        </AlertDialog.Popup>
      </AlertDialog.Portal>
    </AlertDialog.Root>
  );
}
