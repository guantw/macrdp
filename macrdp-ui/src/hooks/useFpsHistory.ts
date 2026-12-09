import { useRef, useState, useEffect } from "react";

// An unavailable metrics stream clears its history. A null sample leaves a gap.
export function useMetricHistory<T extends number | null>(currentValue: T | undefined, sampleTimestamp?: number): T[] {
  const bufferRef = useRef<T[]>([]);
  const [, setTick] = useState(0);

  useEffect(() => {
    if (currentValue === undefined) {
      if (bufferRef.current.length > 0) {
        bufferRef.current = [];
        setTick(t => t + 1);
      }
      return;
    }
    const buf = bufferRef.current;
    buf.push(currentValue);
    if (buf.length > 60) buf.shift();
    setTick(t => t + 1);
  }, [currentValue, sampleTimestamp]);

  return bufferRef.current;
}
