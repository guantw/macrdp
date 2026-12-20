import { useState, useEffect, useRef, useCallback } from "react";
import { listen } from "@tauri-apps/api/event";
import { api } from "../lib/ipc";
import type { Metrics } from "../lib/types";

const STALE_TIMEOUT = 5000; // 5s without update → stale
const POLL_INTERVAL = 3000; // 3s fallback polling

export function useMetrics() {
  const [metrics, setMetrics] = useState<Metrics | null>(null);
  const [stale, setStale] = useState(false);
  const timerRef = useRef<ReturnType<typeof setTimeout>>(undefined);
  const mountedRef = useRef(true);
  const latest = useRef(0);

  const resetStaleTimer = useCallback(() => {
    if (timerRef.current) clearTimeout(timerRef.current);
    timerRef.current = setTimeout(() => {
      if (mountedRef.current) setStale(true);
    }, STALE_TIMEOUT);
  }, []);

  const fetch = useCallback(() => {
    const before = latest.current;
    api
      .getMetrics()
      .then((m) => {
        // Polling returns the last event. A duplicate must not keep a stale
        // network verdict alive, or overwrite a newer one delivered in flight.
        if (mountedRef.current && m && latest.current === before && m.timestamp > before) {
          latest.current = m.timestamp;
          setMetrics(m);
          setStale(false);
          resetStaleTimer();
        }
      })
      .catch(() => {
        // Server not running or no metrics yet — ignore
      });
  }, [resetStaleTimer]);

  useEffect(() => {
    mountedRef.current = true;

    // Initial fetch
    fetch();

    // Event-driven updates (primary)
    const unlisten = listen<Metrics>("metrics", (event) => {
      if (mountedRef.current) {
        latest.current = event.payload.timestamp;
        setMetrics(event.payload.timestamp ? event.payload : null);
        setStale(false);
        resetStaleTimer();
      }
    });

    // Polling fallback (secondary)
    const poll = setInterval(fetch, POLL_INTERVAL);
    window.addEventListener("focus", fetch);

    return () => {
      mountedRef.current = false;
      unlisten.then((fn) => fn());
      clearInterval(poll);
      window.removeEventListener("focus", fetch);
      if (timerRef.current) clearTimeout(timerRef.current);
    };
  }, [fetch, resetStaleTimer]);

  // A frozen stream retains its last smoothed ACK time until traffic resumes.
  const noFeedback = metrics?.bandwidth?.idle ||
    (metrics?.bandwidth?.quality === "poor" && metrics.fps === 0);
  const frameAckMs = metrics && !stale && !noFeedback && metrics.latency_ms > 0
    ? metrics.latency_ms : null;
  return { metrics, stale, frameAckMs };
}
