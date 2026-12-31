import { useMessages } from "@/i18n";
import { useCallback, useEffect, useRef, useState } from "react";
import { Routes, Route, useNavigate } from "react-router-dom";
import Sidebar from "./components/Sidebar";
import Dashboard from "./pages/Dashboard";
import Settings from "./pages/Settings";
import KeyboardSettings from "./pages/KeyboardSettings";
import Permissions from "./pages/Permissions";
import Logs from "./pages/Logs";
import Statistics from "./pages/Statistics";
import About from "./pages/About";
import Popover from "./pages/Popover";
import { api } from "./lib/ipc";
import type { PermissionStatus } from "./lib/types";
import { ThemeProvider } from "./contexts/ThemeContext";

function MainLayout() {
  const t = useMessages();
  const [initialized, setInitialized] = useState(false);
  const [permissions, setPermissions] = useState<PermissionStatus | null>();
  const checkId = useRef(0);
  const navigate = useNavigate();

  const refreshPermissions = useCallback(() => {
    const id = ++checkId.current;
    return api.getPermissions().catch(() => null).then((result) => {
      if (checkId.current === id) setPermissions(result);
    });
  }, []);

  useEffect(() => {
    if (!initialized) return;
    refreshPermissions();
    const timer = window.setInterval(refreshPermissions, 5000);
    window.addEventListener("focus", refreshPermissions);
    return () => {
      window.clearInterval(timer);
      window.removeEventListener("focus", refreshPermissions);
    };
  }, [initialized, refreshPermissions]);

  useEffect(() => {
    // 先检查服务是否在运行，只有运行中才检查权限
    // CLI 未运行时权限状态不可用，直接放行进入仪表盘
    api
      .getServerStatus()
      .then((status) => {
        if (!status.running) {
          // 服务未运行，跳过权限检查
          setInitialized(true);
          return;
        }
        // 服务运行中，检查权限
        return api.getPermissions().then((perms) => {
          if (!perms.screen_capture || !perms.accessibility) {
            navigate("/permissions", { state: { firstLaunch: true } });
          }
          setInitialized(true);
        });
      })
      .catch(() => setInitialized(true));
  }, [navigate]);

  if (!initialized) {
    return (
      <div className="flex h-screen w-screen items-center justify-center bg-bg">
        <span className="text-sm text-text-muted">{t.loading}</span>
      </div>
    );
  }

  return (
    <div className="flex h-screen w-screen overflow-hidden">
      <Sidebar permissions={permissions} />
      <div className="flex min-w-0 flex-1 flex-col overflow-hidden">
        <main className="flex-1 overflow-auto bg-bg p-6">
          <Routes>
            <Route path="/" element={<Dashboard />} />
            <Route path="/settings" element={<Settings />} />
            <Route path="/keyboard" element={<KeyboardSettings />} />
            <Route path="/permissions" element={
              <Permissions permissions={permissions} onRefresh={refreshPermissions} />
            } />
            <Route path="/logs" element={<Logs />} />
            <Route path="/statistics" element={<Statistics />} />
            <Route path="/about" element={<About />} />
          </Routes>
        </main>
      </div>
    </div>
  );
}

function App() {
  return (
    <ThemeProvider>
      <Routes>
        <Route path="/popover" element={<Popover />} />
        <Route path="/*" element={<MainLayout />} />
      </Routes>
    </ThemeProvider>
  );
}

export default App;
