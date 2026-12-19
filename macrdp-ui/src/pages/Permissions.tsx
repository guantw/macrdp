import { useState } from "react";
import { ArrowUpRight, Check, ChevronRight, FolderSearch, Monitor, MousePointer2, RefreshCw } from "lucide-react";
import { Button } from "../components/ui/button";
import { api } from "../lib/ipc";
import type { PermissionStatus } from "../lib/types";

const permissionDefs = [
  { key: "screen_capture", name: "屏幕录制", icon: Monitor },
  { key: "accessibility", name: "辅助功能", icon: MousePointer2 },
] as const;

interface PermissionsProps {
  permissions?: PermissionStatus | null;
  onRefresh: () => Promise<void>;
}

function Permissions({ permissions, onRefresh }: PermissionsProps) {
  const [refreshing, setRefreshing] = useState(false);
  const [error, setError] = useState("");

  return (
    <div className="flex flex-col gap-3 p-4">
      <div className="flex items-center justify-between">
        <h1 className="text-base font-semibold text-text">权限</h1>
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
          重新检测
        </Button>
      </div>

      {permissionDefs.map(({ key, name, icon: Icon }) => {
        const granted = permissions?.[key];
        let status = granted ? "已授权" : "当前应用未获授权";
        if (permissions === undefined) status = "检测中…";
        if (permissions === null) status = "检测失败";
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
              aria-label={`打开${name}设置`}
              onClick={() => {
                setError("");
                api.openSystemPreferences(key).catch(() => {
                  setError(`无法打开${name}设置，请从系统设置的“隐私与安全性”中打开。`);
                });
              }}
            >
              打开系统设置
              <ArrowUpRight />
            </Button>
          </div>
        );
      })}

      <details className="group rounded-[8px] bg-card text-xs text-text">
        <summary className="flex cursor-pointer list-none items-center gap-1.5 p-3 font-medium [&::-webkit-details-marker]:hidden">
          <ChevronRight size={14} className="text-text-muted group-open:rotate-90" />
          系统开关已打开，仍无法录屏或控制？
        </summary>
        <div className="space-y-2 px-3 pb-3 pl-8 leading-relaxed text-text-secondary">
          <p>更新后，系统可能仍保留旧版 macrdp 的授权。重新授权可能中断远控，请在 Mac 本机操作。</p>
          <ol className="list-decimal space-y-1 pl-4">
            <li>打开有问题的那项系统设置。若列表中已有 macrdp，选中后点“−”移除。</li>
            <li>
              将访达中选中的 macrdp 拖入权限列表，也可以点“+”添加。
              <div className="mt-2 mb-2">
                <Button
                  size="xs"
                  variant="outline"
                  onClick={() => {
                    setError("");
                    api.revealCurrentApp().catch(() => {
                      setError("无法在访达中定位当前应用，请点“+”选择正在使用的 macrdp.app。");
                    });
                  }}
                >
                  <FolderSearch />
                  在访达中显示当前应用
                </Button>
              </div>
            </li>
            <li>打开 macrdp 的开关，返回这里重新检测。若系统提示退出并重新打开，请按提示操作。</li>
          </ol>
        </div>
      </details>
      {error && <p role="alert" className="text-xs text-red">{error}</p>}
    </div>
  );
}

export default Permissions;
