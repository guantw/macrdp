import { useId } from "react";

interface AreaChartProps {
  data: (number | null)[];
  color: string;
  height?: number;
  maxValue?: number;
}

export function AreaChart({ data, color, height = 60, maxValue }: AreaChartProps) {
  const id = useId();
  const gradientId = `area-grad-${id}`;

  if (data.length === 0) return null;

  const max = maxValue ?? Math.max(...data.map(v => v ?? 0), 1);
  const len = data.length;

  const segments: { path: string; start: number; end: number }[] = [];
  data.forEach((v, i) => {
    if (v === null) return;
    const x = len === 1 ? 50 : (i / (len - 1)) * 100;
    const y = 100 - (v / max) * 100;
    if (i === 0 || data[i - 1] === null) {
      // A zero-length stroke also renders an isolated sample between idle intervals.
      segments.push({ path: `M${x},${y} l0,0`, start: x, end: x });
    } else {
      const segment = segments[segments.length - 1];
      segment.path += ` L${x},${y}`;
      segment.end = x;
    }
  });

  const linePath = segments.map(s => s.path).join(" ");
  const areaPath = segments.map(s => `${s.path} L${len === 1 ? 100 : s.end},100 L${len === 1 ? 0 : s.start},100 Z`).join(" ");

  return (
    <svg
      viewBox="0 0 100 100"
      preserveAspectRatio="none"
      width="100%"
      height={height}
      className="block"
    >
      <defs>
        <linearGradient id={gradientId} x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stopColor={color} stopOpacity={0.3} />
          <stop offset="100%" stopColor={color} stopOpacity={0} />
        </linearGradient>
      </defs>
      <path d={areaPath} fill={`url(#${gradientId})`} />
      <path d={linePath} stroke={color} strokeWidth="1.5" strokeLinecap="round" fill="none" vectorEffect="non-scaling-stroke" />
    </svg>
  );
}
