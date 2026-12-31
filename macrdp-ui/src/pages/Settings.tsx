import { useMessages } from "@/i18n";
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

function Settings() {
  const t = useMessages();
  const categories = [
    { id: "rdp", label: t.rdp },
    { id: "network", label: t.network },
    { id: "security", label: t.security },
    { id: "display", label: t.display },
    { id: "general", label: t.general },
  ] as const;

  type CategoryId = (typeof categories)[number]["id"];

  const selectItems = {
    transport: [
      { value: "auto", label: t.auto },
      { value: "tcp", label: t.tcpOnly },
      { value: "prefer_udp", label: t.preferUdp },
    ],
    encoder: [
      { value: "auto", label: t.auto },
      { value: "software", label: t.software },
      { value: "hardware", label: t.hardware },
    ],
    bitrate: [2, 4, 8, 16, 32].map((value) => ({ value: String(value), label: `${value} Mbps` })),
    frameRate: [30, 60, 120].map((value) => ({ value: String(value), label: t.fps(value) })),
    chroma: [
      { value: "avc420", label: t.standard },
      { value: "avc444", label: t.fullColor },
    ],
    disconnect: [
      { value: "none", label: t.keep },
      { value: "restore", label: t.restore },
      { value: "sleep_display", label: t.sleep },
      { value: "lock", label: t.lock },
      { value: "lock_and_sleep_display", label: t.lockAndSleep },
    ],
    resolution: [
      { value: "auto", label: t.autoDisplay },
      ...["7680x4320", "5120x2880", "3840x2160", "2560x1600", "2560x1440", "2048x1536",
        "1920x1440", "1920x1200", "1920x1080", "1680x1050", "1600x1200", "1600x1024",
        "1600x900", "1440x1080", "1366x768"].map((value) => ({ value, label: value.replace("x", " × ") })),
    ],
    logLevel: [
      { value: "trace", label: t.trace },
      { value: "debug", label: t.debug },
      { value: "info", label: t.info },
      { value: "warn", label: t.warn },
      { value: "error", label: t.error },
    ],
    language: [
      { value: "system", label: t.system },
      { value: "zh", label: "简体中文" },
      { value: "en", label: "English" },
    ],
    theme: [
      { value: "system", label: t.system },
      { value: "light", label: t.light },
      { value: "dark", label: t.dark },
    ],
  };

  const [config, setConfig] = useState<UiConfig | null>(null);
  const [portDraft, setPortDraft] = useState<string | null>(null);
  const [launchAtLogin, setLaunchAtLogin] = useState<boolean | null>(null);
  const [savingLogin, setSavingLogin] = useState(false);
  const [error, setError] = useState("");
  const [restartRequired, setRestartRequired] = useState(false);
  const [activeCategory, setActiveCategory] = useState<CategoryId>("rdp");
  const { theme, setTheme } = useTheme();

  useEffect(() => {
    api.getConfig().then(setConfig).catch((err) => setError(t.loadConfigError(err)));
  }, []);

  useEffect(() => {
    const unlisten = listen("server-restarted", () => setRestartRequired(false));
    return () => { unlisten.then((fn) => fn()).catch(console.error); };
  }, []);

  useEffect(() => {
    if (activeCategory === "general") {
      api.getAutostart().then(setLaunchAtLogin).catch((err) => setError(t.loadLoginError(err)));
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
      setError(t.saveConfigError(err));
    }
  };

  const handleAutostart = async (enabled: boolean) => {
    setSavingLogin(true);
    setError("");
    try {
      await api.setAutostart(enabled);
      setLaunchAtLogin(enabled);
    } catch (err) {
      setError(t.saveLoginError(err));
    } finally {
      setSavingLogin(false);
    }
  };

  if (!config) {
    return (
      <div className="flex items-center justify-center py-20 text-sm text-text-muted">
        {error || t.loadingConfig}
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
                {t.restartRequired}
              </span>
              <Button
                variant="ghost"
                size="sm"
                className="h-6 w-6 p-0 text-yellow-700 hover:text-yellow-900 dark:text-yellow-400"
                aria-label={t.dismiss}
                onClick={() => setRestartRequired(false)}
              >
                <X className="h-3.5 w-3.5" />
              </Button>
            </AlertDescription>
          </Alert>
        )}

        {activeCategory === "rdp" && (
          <CategorySection title={t.rdp}>
            <SettingRow label={t.encoder}>
              <Select
                items={selectItems.encoder}
                value={config.encoder}
                onValueChange={(v) => updateConfig("encoder", v)}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label={t.encoder}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.encoder.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label={t.bitrate}>
              <Select
                items={selectItems.bitrate}
                itemToStringLabel={(value) => `${value} Mbps`}
                value={String(config.bitrate_mbps)}
                onValueChange={(v) => updateConfig("bitrate_mbps", Number(v))}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label={t.bitrate}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.bitrate.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label={t.frameRate}>
              <Select
                items={selectItems.frameRate}
                itemToStringLabel={(value) => t.fps(value)}
                value={String(config.frame_rate)}
                onValueChange={(v) => updateConfig("frame_rate", Number(v))}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label={t.frameRate}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.frameRate.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label={t.chroma}>
              <Select
                items={selectItems.chroma}
                value={config.chroma_mode}
                onValueChange={(v) => updateConfig("chroma_mode", v)}
              >
                <SelectTrigger className="h-7 w-[180px] text-xs" aria-label={t.chroma}>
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
          <CategorySection title={t.network}>
            <SettingRow label={t.port}>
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
                    setError(t.invalidPort);
                    return;
                  }
                  const port = e.currentTarget.valueAsNumber;
                  if (port !== config.port) void updateConfig("port", port);
                }}
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>

            <SettingRow label={t.transport}>
              <Select
                items={selectItems.transport}
                value={config.transport}
                onValueChange={(v) => updateConfig("transport", v)}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label={t.transport}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.transport.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label={t.bindAddress}>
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

            <SettingRow label={t.maxConnections}>
              <Input
                type="number"
                value={config.max_connections}
                onChange={(e) =>
                  updateConfig("max_connections", parseInt(e.target.value, 10))
                }
                className="h-7 w-[120px] text-xs"
              />
            </SettingRow>

            <SettingRow label={t.idleTimeout}>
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
          <CategorySection title={t.security}>
            <SettingRow label={t.username}>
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

            <SettingRow label={t.password}>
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

            <SettingRow label={t.disconnect}>
              <Select
                items={selectItems.disconnect}
                value={config.disconnect_action}
                onValueChange={(v) => updateConfig("disconnect_action", v)}
              >
                <SelectTrigger className="h-7 w-[200px] text-xs" aria-label={t.disconnect}>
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
          <CategorySection title={t.display}>
            <div className="bg-card rounded-[6px] px-3 py-2"><DisplaySelector /></div>
            <div className="bg-card rounded-[6px] px-3 py-2"><PrivacyScreenControl /></div>
            <SettingRow label={t.resolution}>
              <Select
                items={selectItems.resolution}
                value={config.resolution || "auto"}
                onValueChange={(v) => updateConfig("resolution", v)}
              >
                <SelectTrigger className="h-7 w-[180px] text-xs" aria-label={t.resolution}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.resolution.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label={t.showCursor}>
              <Switch
                checked={config.show_cursor}
                onCheckedChange={(checked) => updateConfig("show_cursor", checked)}
              />
            </SettingRow>
          </CategorySection>
        )}

        {activeCategory === "general" && (
          <CategorySection title={t.general}>
            <SettingRow label={t.launchAtLogin}>
              <Switch
                aria-label={t.launchAtLogin}
                checked={launchAtLogin ?? false}
                disabled={launchAtLogin === null || savingLogin}
                onCheckedChange={handleAutostart}
              />
            </SettingRow>

            <SettingRow label={t.startOnLaunch}>
              <Switch
                aria-label={t.startOnLaunch}
                checked={config.start_server_on_launch}
                onCheckedChange={(enabled) => updateConfig("start_server_on_launch", enabled)}
              />
            </SettingRow>

            <SettingRow label={t.silent}>
              <Switch
                aria-label={t.silent}
                checked={config.silent_start}
                onCheckedChange={(enabled) => updateConfig("silent_start", enabled)}
              />
            </SettingRow>

            <SettingRow label={t.logLevel}>
              <Select
                items={selectItems.logLevel}
                value={config.log_level}
                onValueChange={(v) => updateConfig("log_level", v)}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label={t.logLevel}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.logLevel.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label={t.language}>
              <Select
                items={selectItems.language}
                value={config.language}
                onValueChange={(value) => { if (value) updateConfig("language", value); }}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label={t.language}>
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {selectItems.language.map((item) => (
                    <SelectItem key={item.value} value={item.value}>{item.label}</SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </SettingRow>

            <SettingRow label={t.theme}>
              <Select
                items={selectItems.theme}
                value={theme}
                onValueChange={(v) => {
                  if (v) setTheme(v as "system" | "light" | "dark");
                }}
              >
                <SelectTrigger className="h-7 w-[120px] text-xs" aria-label={t.theme}>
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
