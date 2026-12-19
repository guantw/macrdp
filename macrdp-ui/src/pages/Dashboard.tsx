import { useState, useEffect } from "react";
import { useServerStatus } from "../hooks/useServerStatus";
import { useMetrics } from "../hooks/useMetrics";
import { useConnections } from "../hooks/useConnections";
import { useMetricHistory } from "../hooks/useFpsHistory";
import { api } from "../lib/ipc";
import StatusBar from "../components/StatusBar";
import MetricCard from "../components/MetricCard";
import { ChartPanel } from "../components/ChartPanel";
import { AreaChart } from "../components/AreaChart";
import ConnItem from "../components/ConnItem";
import EmptyState from "../components/EmptyState";
import type { UiConfig } from "../lib/types";

function Dashboard() {
  const { status, startServer, stopServer, restartServer } = useServerStatus();
  const { metrics, stale } = useMetrics();
  const connections = useConnections();
  const [config, setConfig] = useState<UiConfig | null>(null);

  const metricsAvailable = status.state === "running" && metrics && !stale;
  const bitrateHistory = useMetricHistory(
    metricsAvailable ? metrics.bitrate_kbps / 1000 : undefined
  );
  const avgEncodeMs = metricsAvailable ? metrics.avg_encode_ms : undefined;
  const encodeHistory = useMetricHistory(avgEncodeMs, metrics?.timestamp);
  const port = status.port ?? config?.port ?? 3389;

  useEffect(() => {
    api.getConfig().then(setConfig).catch(console.error);
  }, []);

  const handleStart = async () => {
    try {
      await startServer();
    } catch (err: unknown) {
      console.error("Failed to start server:", err);
    }
  };

  const handleStop = async () => {
    try {
      await stopServer();
    } catch (err: unknown) {
      console.error("Failed to stop server:", err);
    }
  };

  const chartsEmpty = !metricsAvailable || bitrateHistory.length === 0;

  const avgBitrate = !chartsEmpty && bitrateHistory.length > 0
    ? (bitrateHistory.reduce((a, b) => a + b, 0) / bitrateHistory.length).toFixed(1)
    : null;

  return (
    <div className="flex flex-col gap-3 p-4 overflow-y-auto">
      <StatusBar
        state={status.state}
        port={port}
        uptimeSeconds={status.uptime_secs}
        onStart={handleStart}
        onRestart={restartServer}
        temporaryPassword={config?.password === ""}
        onStop={handleStop}
      />

      <div className="flex gap-3">
        <ChartPanel
          title="网络速度 (Mbps)"
          value={avgBitrate != null ? `${avgBitrate} Mbps` : undefined}
          valueColor="var(--color-green)"
          empty={chartsEmpty}
          emptyText="等待数据..."
        >
          <AreaChart data={bitrateHistory} color="var(--color-green)" />
        </ChartPanel>

        <ChartPanel
          title="编码延迟 (ms)"
          value={avgEncodeMs != null ? `${avgEncodeMs.toFixed(1)} ms` : undefined}
          valueColor="var(--color-orange)"
          empty={!metricsAvailable || !encodeHistory.some(ms => ms !== null)}
          emptyText="等待数据..."
        >
          <AreaChart data={encodeHistory} color="var(--color-orange)" />
        </ChartPanel>
      </div>

      <div className="flex gap-2">
        <MetricCard
          value={metricsAvailable ? metrics.fps : null}
          label="FPS"
          color="blue"
        />
        <MetricCard
          value={metricsAvailable ? metrics.bitrate_kbps : null}
          label="Mbps"
          color="green"
          formatter={(v) => (v / 1000).toFixed(1)}
        />
        <MetricCard
          value={avgEncodeMs ?? null}
          label="ms 编码"
          color="orange"
          formatter={(v) => v.toFixed(1)}
        />
        <MetricCard
          value={metricsAvailable ? connections.length : null}
          label="连接"
          color="purple"
        />
      </div>

      <div className="bg-card rounded-[8px] p-3">
        <div className="flex items-center gap-2 mb-2">
          <span className="text-[11px] text-text-muted font-medium">
            活跃连接
          </span>
          <span className="text-accent bg-accent/10 rounded-full px-2 text-[10px]">
            {connections.length}
          </span>
        </div>
        {connections.length > 0 ? (
          <div className="flex flex-col gap-1">
            {connections.map((c) => (
              <ConnItem
                key={`${c.client_ip}-${c.connected_at}`}
                connection={c}
              />
            ))}
          </div>
        ) : (
          <EmptyState message="暂无活跃连接" />
        )}
      </div>
    </div>
  );
}

export default Dashboard;
