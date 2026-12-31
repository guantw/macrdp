import { useMessages } from "@/i18n";
import { useState, useEffect } from "react";
import { useServerStatus } from "../hooks/useServerStatus";
import { useMetrics } from "../hooks/useMetrics";
import { useConnections } from "../hooks/useConnections";
import { useMetricHistory } from "../hooks/useFpsHistory";
import { api } from "../lib/ipc";
import StatusBar from "../components/StatusBar";
import MetricCard from "../components/MetricCard";
import { NetworkStatus } from "../components/NetworkStatus";
import { ChartPanel } from "../components/ChartPanel";
import { AreaChart } from "../components/AreaChart";
import ConnItem from "../components/ConnItem";
import EmptyState from "../components/EmptyState";
import type { UiConfig } from "../lib/types";

function Dashboard() {
  const t = useMessages();
  const { status, startServer, stopServer, restartServer } = useServerStatus();
  const { metrics, stale, frameAckMs } = useMetrics();
  const connections = useConnections();
  const [config, setConfig] = useState<UiConfig | null>(null);

  const connected = status.state === "running" && connections.length > 0;
  const metricsAvailable = connected && metrics && !stale;
  const bitrateHistory = useMetricHistory(
    metricsAvailable ? metrics.bitrate_kbps / 1000 : undefined, metrics?.timestamp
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
    ? (bitrateHistory.reduce((a, b) => a + b, 0) / bitrateHistory.length).toFixed(2)
    : null;

  return (
    <div className="flex flex-col gap-3 p-1.5">
      <StatusBar
        state={status.state}
        port={port}
        uptimeSeconds={status.uptime_secs}
        onStart={handleStart}
        onRestart={restartServer}
        temporaryPassword={config?.password === ""}
        onStop={handleStop}
      />

      {connected && <NetworkStatus metrics={metrics} stale={stale} />}

      <div className="flex gap-3">
        <ChartPanel
          title={t.bitrateChart}
          value={avgBitrate != null ? t.averageRate(avgBitrate) : undefined}
          valueColor="var(--color-green)"
          empty={chartsEmpty}
        >
          <AreaChart data={bitrateHistory} color="var(--color-green)" height={72} />
          <TimeAxis samples={bitrateHistory.length} />
        </ChartPanel>

        <ChartPanel
          title={t.encodeTime}
          value={avgEncodeMs != null ? `${avgEncodeMs.toFixed(1)} ms` : undefined}
          valueColor="var(--color-orange)"
          empty={!metricsAvailable || !encodeHistory.some(ms => ms !== null)}
        >
          <AreaChart data={encodeHistory} color="var(--color-orange)" height={72} />
          <TimeAxis samples={encodeHistory.length} />
        </ChartPanel>
      </div>

      <div className="flex gap-2">
        <MetricCard
          value={metricsAvailable ? metrics.fps : null}
          label={t.actualFps}
          formatter={(v) => `${v} FPS`}
          color="blue"
        />
        <MetricCard
          value={metricsAvailable ? metrics.net_ms : null}
          label={t.networkRtt}
          color="neutral"
          formatter={(v) => `${v.toFixed(1)} ms`}
        />
        <MetricCard
          value={connected ? frameAckMs : null}
          label={t.frameAck}
          color="neutral"
          formatter={(v) => `${v.toFixed(1)} ms`}
        />
        <MetricCard
          value={status.running ? connections.length : null}
          label={t.connections}
          color="neutral"
        />
      </div>

      <div className="bg-card rounded-[8px] p-3">
        <div className="flex items-center gap-2 mb-2">
          <span className="text-[11px] text-text-muted font-medium">
            {t.activeConnections}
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
          <EmptyState message={t.noActive} />
        )}
      </div>
    </div>
  );
}

function TimeAxis({ samples }: { samples: number }) {
  const t = useMessages();
  return (
    <div className="flex justify-between text-[11px] text-text-muted mt-1">
      <span>{samples > 1 && t.secondsAgo(samples)}</span><span>{t.now}</span>
    </div>
  );
}

export default Dashboard;
