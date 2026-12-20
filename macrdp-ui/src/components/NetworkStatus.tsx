import { useId, useState } from "react";
import { ChevronDown } from "lucide-react";
import type { Metrics } from "../lib/types";

const fair = { label: "网络一般", bars: 2, tone: "text-amber-700 dark:text-amber-400" };
const signals = {
  good: { label: "网络良好", bars: 4, tone: "text-emerald-700 dark:text-emerald-400" },
  variable: fair,
  limited: fair,
  poor: { label: "网络较差", bars: 1, tone: "text-red-700 dark:text-red-400" },
};

function mbps(bps: number) {
  return (bps / 1_000_000).toFixed(bps < 1_000_000 ? 2 : 1);
}

export function NetworkStatus({ metrics, stale, compact = false }: {
  metrics: Metrics | null;
  stale: boolean;
  compact?: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  const id = useId();
  const bw = metrics?.bandwidth;
  if (!bw || bw.quality === "connected") {
    return <div className="rounded-lg bg-muted/50 px-3 py-2 text-[13px] text-text-secondary">已连接</div>;
  }
  const { quality, reference, idle, demand_bps: demand } = bw;
  const { label, bars, tone } = signals[quality];
  const stopped = metrics.fps === 0 && metrics.pending_acks > 0;
  const available = reference?.bps ?? bw.available_bps;
  const bound = reference?.lower_bound ?? bw.lower_bound;
  const recorded = reference?.timestamp ?? (stale ? metrics.timestamp : null);
  const rateLabel = recorded === null ? "可用视频带宽"
    : `上次估算 · ${new Date(recorded * 1000).toLocaleTimeString("zh-CN", { hour12: false })}`;
  const rate = available === null ? "—" : `${bound ? "至少" : "约"} ${mbps(available)} Mbps`;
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
    const hint = stale ? "上次记录" : idle ? "上次活跃时" : {
      poor: stopped ? "画面停滞" : "连续跳帧",
      variable: "近期有波动",
      limited: "带宽偏紧",
      good: available === null ? "传输顺畅" : `${reference ? "上次" : "可用"}${rate}`,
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
          <div className="flex justify-between"><dt>{format} 预计需求</dt><dd>{mbps(demand)} Mbps</dd></div>
          <div className="flex justify-between"><dt>编码上限</dt><dd>{ceiling} Mbps</dd></div>
        </dl>
      </div>
    );
  }

  const reason = stale ? "状态未更新，显示上次记录"
    : idle ? "画面静止，保留上次活跃时的网络状态" : {
      good: !reference && available !== null && available >= demand
        ? "可用带宽满足当前画面需求" : "近期画面传输顺畅",
      variable: bw.state === "unstable" ? "近期传输有波动，画面偶有卡顿" : "刚才出现过短暂卡顿",
      limited: "可用带宽低于需求，拖动窗口时可能卡顿",
      poor: stopped ? `画面传输停滞，仍有 ${metrics.pending_acks} 帧待确认` : "画面确认积压，已连续跳帧",
    }[quality];
  return (
    <section className="@container rounded-lg bg-card px-4 py-3 tabular-nums" aria-label="网络状态">
      <div className="flex items-center justify-between text-[15px]">
        {heading}
        <span className="text-xs text-text-secondary">{metrics.udp_graphics ? "UDP" : "TCP"}　|　{format}</span>
      </div>
      <div className="mt-1 text-xs text-text-secondary">{reason}</div>
      <dl className="mt-3 grid grid-cols-2 gap-3 border-t border-border pt-2.5 @min-[510px]:grid-cols-4">
        {[
          [rateLabel, available === null ? null : `${bound ? "≥" : "≈"} ${mbps(available)}`],
          ["预计需求", mbps(demand)],
          ["当前视频码率", stale ? null : (metrics.bitrate_kbps / 1000).toFixed(2)],
          ["编码上限", ceiling],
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
