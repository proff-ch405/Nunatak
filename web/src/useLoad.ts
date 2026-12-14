import { useCallback, useEffect, useRef, useState } from "react";
import { errorText } from "./api";
import { type Topic, subscribe } from "./events";

export type Load<T> = {
  data: T | null;
  error: string | null;
  loading: boolean;
  reload: () => void;
};

/**
 * Runs `fetcher` on mount, whenever `key` changes, on `reload()`, and every
 * `everyMs` if given, and soon after the server reports a change to one of
 * `topics`. The last good answer stays visible while reloading.
 */
export function useLoad<T>(
  fetcher: (signal: AbortSignal) => Promise<T>,
  key = "",
  everyMs?: number,
  topics: Topic[] = [],
): Load<T> {
  const [data, setData] = useState<T | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [tick, setTick] = useState(0);
  const fetcherRef = useRef(fetcher);
  useEffect(() => {
    fetcherRef.current = fetcher;
  });

  useEffect(() => {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const run = async () => {
      try {
        const value = await fetcherRef.current(controller.signal);
        setData(value);
        setError(null);
      } catch (err) {
        if (controller.signal.aborted) return;
        setError(errorText(err));
      }
      setLoading(false);
      if (everyMs) timer = setTimeout(run, everyMs);
    };
    void run();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [key, tick, everyMs]);

  const reload = useCallback(() => setTick((t) => t + 1), []);
  const topicKey = topics.join(",");
  useEffect(() => {
    if (!topicKey) return;
    // Several changes close together cause one reload.
    let pending: ReturnType<typeof setTimeout> | undefined;
    const off = subscribe(topicKey.split(",") as Topic[], () => {
      clearTimeout(pending);
      pending = setTimeout(reload, 300);
    });
    return () => {
      clearTimeout(pending);
      off();
    };
  }, [topicKey, reload]);
  return { data, error, loading, reload };
}
