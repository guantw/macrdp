import { useState, useEffect } from "react";
import { listen } from "@tauri-apps/api/event";
import { AlertTriangle, X } from "lucide-react";
import { api } from "../lib/ipc";
import type { UiConfig } from "../lib/types";
import { Input } from "../components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "../components/ui/select";
import { Switch } from "../components/ui/switch";
import { Alert, AlertDescription } from "../components/ui/alert";
import { Button } from "../components/ui/button";
import { SettingRow } from "../components/SettingRow";
import { useTheme } from "../contexts/ThemeContext";
import { DisplaySelector } from "../components/DisplaySelector";
import { PrivacyScreenControl } from "../components/PrivacyScreenControl";

const categories = [
  { id: "rdp", label: "RDP 服务" },
  { id: "network", label: "网络" },
  { id: "security", label: "安全" },
  { id: "display", label: "显示" },
  { id: "general", label: "通用" },
] as const;

type CategoryId = (typeof categories)[number]["id"];

const selectItems = {
  transport: [
    { value: "auto", label: "自动选择" },
    { value: "tcp", label: "仅 TCP" },
    { value: "prefer_udp", label: "优先 UDP" },
  ],
  encoder: [
    { value: "auto", label: "自动选择" },
    { value: "software", label: "软件编码" },
    { value: "hardware", label: "硬件加速" },
  ],
  bitrate: [2, 4, 8, 16, 32].map((value) => ({ value: String(value), label: `${value} Mbps` })),
  frameRate: [30, 60, 120].map((value) => ({ value: String(value), label: `${value} 帧/秒` })),
  chroma: [
    { value: "avc420", label: "标准色彩（4:2:0）" },
    { value: "avc444", label: "完整色彩（4:4:4）" },
  ],
  disconnect: [
    { value: "none", label: "保持现状" },
    { value: "restore", label: "恢复连接前状态" },
    { value: "sleep_display", label: "仅关闭显示器" },
    { value: "lock", label: "仅锁定屏幕" },
    { value: "lock_and_sleep_display", label: "锁定并关闭显示器" },
  ],
  resolution: [
    { value: "auto", label: "自动跟随屏幕" },
    ...["7680x4320", "5120x2880", "3840x2160", "2560x1600", "2560x1440", "2048x1536",
      "1920x1440", "1920x1200", "1920x1080", "1680x1050", "1600x1200", "1600x1024",
      "1600x900", "1440x1080", "1366x768"].map((value) => ({ value, label: value.replace("x", " × ") })),
  ],
  logLevel: [
    { value: "trace", label: "详细" },
    { value: "debug", label: "调试" },
    { value: "info", label: "信息" },
    { value: "warn", label: "警告" },
    { value: "error", label: "错误" },
  ],
  theme: [
    { value: "system", label: "跟随系统" },
    { value: "light", label: "浅色" },
    { value: "dark", label: "深色" },
  ],
};

function Settings() {
  const [config, setConfig] = useState<UiConfig | null>(null);
  const [portDraft, setPortDraft] = useState<string | null>(null);
  const [launchAtLogin, setLaunchAtLogin] = useState<boolean | null>(null);
  const [savingLogin, setSavingLogin] = useState(false);
  const [error, setError] = useState("");
  const [restartRequired, setRestartRequired] = useState(false);
  const [activeCategory, setActiveCategory] = useState<CategoryId>("rdp");
  const { theme, setTheme } = useTheme();

  useEffect(() => {
    api.getConfig().then(setConfig).catch((err) => setError(`读取设置失败：${err}`));
  }, []);

  useEffect(() => {
    const unlisten = listen("server-restarted", () => setRestartRequired(false));
    return () => { unlisten.then((fn) => fn()).catch(console.error); };
  }, []);

  useEffect(() => {
    if (activeCategory === "general") {
      api.getAutostart().then(setLaunchAtLogin).catch((err) => setError(`读取登录启动项失败：${err}`));
    }
  }, [activeCategory]);

  const updateConfig = async (key: keyof UiConfig, value: unknown) => {
    setError("");
    try {
      const result = await api.setConfig(key, value);
      if (result.restart_required) {
        setRestartRequired(true);
      }
      setConfig((prev) => (prev ? { ...prev, [key]: value } : prev));
    } catch (err) {
      setError(`保存设置失败：${err}`);
    }
  };

  const handleAutostart = async (enabled: boolean) => {
    setSavingLogin(true);
    setError("");
    try {
      await api.setAutostart(enabled);
      setLaunchAtLogin(enabled);
    } catch (err) {
      setError(`更新登录启动项失败：${err}`);
    } finally {
      setSavingLogin(false);
    }
  };

  if (!config) {
    return (
      <div className="flex items-center justify-center py-20 text-sm text-text-muted">
        {error || "加载配置中..."}
      </div>
    );
  }

  return (
    <div className="flex h-full">
      {/* Left nav */}
      <nav className="w-[140px] shrink-0 border-r border-border py-3 px-2 space-y-0.5">
        {categories.map((cat) => (
          <button
            key={cat.id}
            onClick={() => setActiveCategory(cat.id)}
            className={`w-full text-left text-xs px-2.5 py-1.5 rounded-md transition-colors ${
              activeCategory === cat.id
                ? "bg-accent/12 text-accent font-medium"
                : "text-text-secondary hover:text-text hover:bg-card"
            }`}
          >
            {cat.label}
          </button>
        ))}
      </nav>

      {/* Right panel */}
      <div className="flex-1 overflow-y-auto p-4">
        {error && <p role="alert" className="mb-3 text-xs text-destructive">{error}</p>}
        {/* Restart required banner */}
        {restartRequired && (
          <Alert
            variant="default"
            className="mb-4 border-yellow-400/60 bg-yellow-50 dark:bg-yellow-950/30"
          >
            <AlertTriangle className="h-4 w-4 text-yellow-600 dark:text-yellow-400" />
            <AlertDescription className="flex items-center justify-between">
              <span className="text-yellow-800 dark:text-yellow-300 text-xs">
                部分配置需重启服务后生效
              </span>
              <Button
                variant="ghost"
                size="sm"
                className="h-6 w-6 p-0 text-yellow-700 hover:text-yellow-900 dark:text-yellow-400"
                onClick={() => setRestartRequired(false)}
              >
                <X className="h-3.5 w-3.5" />
              </Button>
            </AlertDescription>
          </Alert>
        )}

        {activeCategory === "rdp" && (
          <CategorySection title="RDP 服务">
            <SettingRow label="编码器">
              <Select
                items={selectItems.encoder}
                value={config.encoder}
                onValueChange={(v) => updateConfig("encoder", v)}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label="编码器">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.encoder.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label="比特率">
              <Select
                items={selectItems.bitrate}
                itemToStringLabel={(value) => `${value} Mbps`}
                value={String(config.bitrate_mbps)}
                onValueChange={(v) => updateConfig("bitrate_mbps", Number(v))}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label="比特率">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.bitrate.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label="帧率">
              <Select
                items={selectItems.frameRate}
                itemToStringLabel={(value) => `${value} 帧/秒`}
                value={String(config.frame_rate)}
                onValueChange={(v) => updateConfig("frame_rate", Number(v))}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label="帧率">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.frameRate.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label="色度模式">
              <Select
                items={selectItems.chroma}
                value={config.chroma_mode}
                onValueChange={(v) => updateConfig("chroma_mode", v)}
              >
                <SelectTrigger className="h-7 w-[180px] text-xs" aria-label="色度模式">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.chroma.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>
          </CategorySection>
        )}

        {activeCategory === "network" && (
          <CategorySection title="网络">
            <SettingRow label="端口">
              <Input
                type="number"
                min={0}
                max={65535}
                required
                value={portDraft ?? config.port}
                onChange={(e) => setPortDraft(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter") e.currentTarget.blur();
                }}
                onBlur={(e) => {
                  if (portDraft === null) return;
                  setPortDraft(null);
                  if (!e.currentTarget.validity.valid) {
                    setError("端口必须是 0 到 65535 之间的整数");
                    return;
                  }
                  const port = e.currentTarget.valueAsNumber;
                  if (port !== config.port) void updateConfig("port", port);
                }}
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>

            <SettingRow label="画面传输">
              <Select
                items={selectItems.transport}
                value={config.transport}
                onValueChange={(v) => updateConfig("transport", v)}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label="画面传输">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.transport.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label="绑定地址">
              <Input
                type="text"
                value={config.bind_address}
                placeholder="0.0.0.0"
                onChange={(e) =>
                  setConfig((prev) =>
                    prev ? { ...prev, bind_address: e.target.value } : prev
                  )
                }
                onBlur={(e) => updateConfig("bind_address", e.target.value)}
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>

            <SettingRow label="最大连接数">
              <Input
                type="number"
                value={config.max_connections}
                onChange={(e) =>
                  updateConfig("max_connections", parseInt(e.target.value, 10))
                }
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>

            <SettingRow label="空闲超时 (秒)">
              <Input
                type="number"
                value={config.idle_timeout_secs}
                onChange={(e) =>
                  updateConfig("idle_timeout_secs", parseInt(e.target.value, 10))
                }
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>
          </CategorySection>
        )}

        {activeCategory === "security" && (
          <CategorySection title="安全">
            <SettingRow label="用户名">
              <Input
                type="text"
                value={config.username}
                onChange={(e) =>
                  setConfig((prev) =>
                    prev ? { ...prev, username: e.target.value } : prev
                  )
                }
                onBlur={(e) => updateConfig("username", e.target.value)}
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>

            <SettingRow label="密码">
              <Input
                type="password"
                value={config.password}
                onChange={(e) =>
                  setConfig((prev) =>
                    prev ? { ...prev, password: e.target.value } : prev
                  )
                }
                onBlur={(e) => updateConfig("password", e.target.value)}
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>

            <SettingRow label="远控结束后">
              <Select
                items={selectItems.disconnect}
                value={config.disconnect_action}
                onValueChange={(v) => updateConfig("disconnect_action", v)}
              >
                <SelectTrigger className="h-7 w-[180px] text-xs" aria-label="远控结束后">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.disconnect.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>
          </CategorySection>
        )}

        {activeCategory === "display" && (
          <CategorySection title="显示">
            <div className="bg-card rounded-[6px] px-3 py-2"><DisplaySelector /></div>
            <div className="bg-card rounded-[6px] px-3 py-2"><PrivacyScreenControl /></div>
            <SettingRow label="分辨率">
              <Select
                items={selectItems.resolution}
                value={config.resolution || "auto"}
                onValueChange={(v) => updateConfig("resolution", v)}
              >
                <SelectTrigger className="h-7 w-[180px] text-xs" aria-label="分辨率">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.resolution.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label="显示光标">
              <Switch
                checked={config.show_cursor}
                onCheckedChange={(checked) => updateConfig("show_cursor", checked)}
              />
            </SettingRow>
          </CategorySection>
        )}

        {activeCategory === "general" && (
          <CategorySection title="通用">
            <SettingRow label="登录时自动打开 macrdp">
              <Switch
                aria-label="登录时自动打开 macrdp"
                checked={launchAtLogin ?? false}
                disabled={launchAtLogin === null || savingLogin}
                onCheckedChange={handleAutostart}
              />
            </SettingRow>

            <SettingRow label="打开 macrdp 时启动 RDP 服务">
              <Switch
                aria-label="打开 macrdp 时启动 RDP 服务"
                checked={config.start_server_on_launch}
                onCheckedChange={(enabled) => updateConfig("start_server_on_launch", enabled)}
              />
            </SettingRow>

            <SettingRow label="静默启动">
              <Switch
                aria-label="静默启动"
                checked={config.silent_start}
                onCheckedChange={(enabled) => updateConfig("silent_start", enabled)}
              />
            </SettingRow>

            <SettingRow label="日志级别">
              <Select
                items={selectItems.logLevel}
                value={config.log_level}
                onValueChange={(v) => updateConfig("log_level", v)}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label="日志级别">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.logLevel.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label="主题">
              <Select
                items={selectItems.theme}
                value={theme}
                onValueChange={(v) => {
                  if (v) setTheme(v as "system" | "light" | "dark");
                }}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label="主题">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.theme.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>
          </CategorySection>
        )}
      </div>
    </div>
  );
}

function CategorySection({
  title,
  children,
}: {
  title: string;
  children: React.ReactNode;
}) {
  return (
    <div>
      <h2 className="text-sm font-medium text-text mb-3">{title}</h2>
      <div className="space-y-1.5">{children}</div>
    </div>
  );
}

export default Settings;
