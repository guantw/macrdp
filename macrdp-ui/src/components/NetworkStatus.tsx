import { useMessages } from "@/i18n";
import { useId, useState } from "react";
import { ChevronDown } from "lucide-react";
import type { Metrics } from "../lib/types";

function mbps(bps: number) {
  return (bps / 1_000_000).toFixed(bps < 1_000_000 ? 2 : 1);
}

export function NetworkStatus({ metrics, stale, compact = false }: {
  metrics: Metrics | null;
  stale: boolean;
  compact?: boolean;
}) {
  const t = useMessages();
  const fair = { label: t.fair, bars: 2, tone: "text-amber-700 dark:text-amber-400" };
  const signals = {
    good: { label: t.good, bars: 4, tone: "text-emerald-700 dark:text-emerald-400" },
    variable: fair,
    limited: fair,
    poor: { label: t.poor, bars: 1, tone: "text-red-700 dark:text-red-400" },
  };

  const [expanded, setExpanded] = useState(false);
  const id = useId();
  const bw = metrics?.bandwidth;
  if (!bw || bw.quality === "connected") {
    return <div className="rounded-lg bg-muted/50 px-3 py-2 text-[13px] text-text-secondary">{t.connected}</div>;
  }
  const { quality, reference, idle, demand_bps: demand } = bw;
  const { label, bars, tone } = signals[quality];
  const stopped = metrics.fps === 0 && metrics.pending_acks > 0;
  const available = reference?.bps ?? bw.available_bps;
  const bound = reference?.lower_bound ?? bw.lower_bound;
  const recorded = reference?.timestamp ?? (stale ? metrics.timestamp : null);
  const rateLabel = recorded === null ? t.capacity
    : `${t.lastEstimate} · ${new Date(recorded * 1000).toLocaleTimeString(t.locale, { hour12: false })}`;
  const rate = available === null ? "—" : `${bound ? t.atLeast : t.approx} ${mbps(available)} Mbps`;
  const resolution = bw.width === 3840 && bw.height === 2160 ? "4K" : `${bw.width}×${bw.height}`;
  const format = `${resolution} · ${bw.target_fps} FPS`;
  const ceiling = bw.ceiling_bps / 1_000_000;
  const heading = (
    <span className={`inline-flex items-center gap-2 whitespace-nowrap font-semibold ${tone}`} aria-live="polite">
      <span className="flex h-4 items-end gap-0.5" aria-hidden="true">
        {[4, 8, 12, 16].map((height, i) => (
          <span key={height} className="w-[3px] rounded-[1px] bg-current"
            style={{ height, opacity: i < bars ? 1 : 0.25 }} />
        ))}
      </span>
      {label}
    </span>
  );

  if (compact) {
    const hint = stale ? t.stale : idle ? t.whenActive : {
      poor: stopped ? t.stalled : t.skipping,
      variable: t.variable,
      limited: t.limited,
      good: available === null ? t.smooth : t.availableRate(rate, !!reference),
    }[quality];
    return (
      <div className={`rounded-lg bg-current/10 tabular-nums ${tone}`}>
        <button type="button" aria-expanded={expanded} aria-controls={id}
          onClick={() => setExpanded(!expanded)}
          className="flex w-full items-center justify-between rounded-lg px-2.5 py-2 text-[13px]">
          {heading}
          <span className="flex items-center gap-1 text-[11px] text-foreground">
            {hint}<ChevronDown className={`size-3.5 ${expanded ? "rotate-180" : ""}`} />
          </span>
        </button>
        <dl id={id} hidden={!expanded} className="space-y-1 px-2.5 pb-2 text-xs text-text-secondary [&_dd]:font-medium [&_dd]:text-foreground">
          <div className="flex justify-between"><dt>{rateLabel}</dt><dd>{rate}</dd></div>
          <div className="flex justify-between"><dt>{t.videoDemand(format)}</dt><dd>{mbps(demand)} Mbps</dd></div>
          <div className="flex justify-between"><dt>{t.ceiling}</dt><dd>{ceiling} Mbps</dd></div>
        </dl>
      </div>
    );
  }

  const reason = stale ? t.lastReading
    : idle ? t.idleReading : {
      good: !reference && available !== null && available >= demand
        ? t.sufficient : t.recentSmooth,
      variable: bw.state === "unstable" ? t.unstable : t.briefPause,
      limited: t.shortage,
      poor: stopped ? t.waitingFrames(metrics.pending_acks) : t.backlog,
    }[quality];
  return (
    <section className="@container rounded-lg bg-card px-4 py-3 tabular-nums" aria-label={t.networkStatus}>
      <div className="flex items-center justify-between text-[15px]">
        {heading}
        <span className="text-xs text-text-secondary">{metrics.udp_graphics ? "UDP" : "TCP"}　|　{format}</span>
      </div>
      <div className="mt-1 text-xs text-text-secondary">{reason}</div>
      <dl className="mt-3 grid grid-cols-2 gap-3 border-t border-border pt-2.5 @min-[510px]:grid-cols-4">
        {[
          [rateLabel, available === null ? null : `${bound ? "≥" : "≈"} ${mbps(available)}`],
          [t.demand, mbps(demand)],
          [t.currentBitrate, stale ? null : (metrics.bitrate_kbps / 1000).toFixed(2)],
          [t.ceiling, ceiling],
        ].map(([title, value]) => (
          <div key={title}>
            <dt className="text-xs text-text-secondary">{title}</dt>
            <dd className="whitespace-nowrap text-[11px] text-text-secondary">
              <strong className="text-xl font-semibold text-text">{value ?? "—"}</strong>
              {value !== null && " Mbps"}
            </dd>
          </div>
        ))}
      </dl>
    </section>
  );
}
