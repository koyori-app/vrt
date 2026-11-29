import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";

import { client, type BuildLogEntry, type BuildStatus } from "@/lib/api";
import { ChevronRightIcon } from "lucide-react";

import { cn } from "@/lib/utils";

/** Poll interval while the build is still running. */
const LOG_POLL_MS = 2_000;
/** How close to the bottom still counts as "following" the tail. */
const FOLLOW_THRESHOLD_PX = 40;

/**
 * A build can still produce logs while it is pending / queued / rendering / processing.
 * Once it reaches any other state the render + compare jobs are done, so polling
 * stops (one final fetch flushes the lines written alongside the transition).
 */
function isRunning(status: BuildStatus): boolean {
  return (
    status === "pending" || status === "queued" || status === "rendering" || status === "processing"
  );
}

function levelClass(level: string): string {
  if (level === "error") return "text-red-400";
  if (level === "warn") return "text-yellow-400";
  return "text-zinc-300";
}

/**
 * GitHub-Actions-style progress log for a build.
 *
 * Lines are fetched incrementally with an `?after=<cursor>` query so each poll
 * only transfers new rows, which the component appends to what it already has
 * (openapi-react-query would replace the page, so the raw client is used here to
 * accumulate instead). The view auto-scrolls to the tail unless the user scrolls
 * up; returning to the bottom re-enables following.
 *
 * The panel starts collapsed for a finished build so the review area below
 * stays near the top of the page; it opens on its own while a build runs.
 */
export function BuildLogPanel({ buildId, status }: { buildId: string; status: BuildStatus }) {
  const { t } = useTranslation();
  const [entries, setEntries] = useState<BuildLogEntry[]>([]);
  const [error, setError] = useState<string | undefined>(undefined);
  // Cursor lives in a ref so the poll callback never closes over a stale value
  // and the effect does not need to re-subscribe on every new line.
  const cursorRef = useRef(0);
  const followingRef = useRef(true);
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const running = isRunning(status);
  const [open, setOpen] = useState(running);

  // Follow a build that (re)starts, e.g. after retry or recompare. Finishing
  // does not collapse the panel under the reader.
  useEffect(() => {
    if (running) setOpen(true);
  }, [running]);

  const fetchNewLines = useCallback(async () => {
    const { data, error: fetchError } = await client.GET("/v1/builds/{build_id}/logs", {
      params: { path: { build_id: buildId }, query: { after: cursorRef.current } },
    });
    if (fetchError) {
      setError(t("buildLog.loadFailed"));
      return;
    }
    setError(undefined);
    cursorRef.current = data.last_id;
    if (data.entries.length > 0) {
      setEntries((prev) => [...prev, ...data.entries]);
    }
  }, [buildId, t]);

  // Reset when switching to a different build.
  useEffect(() => {
    cursorRef.current = 0;
    followingRef.current = true;
    setEntries([]);
    setError(undefined);
  }, [buildId]);

  useEffect(() => {
    let cancelled = false;
    let timer: ReturnType<typeof setInterval> | undefined;

    // Always fetch once (also flushes the final lines when we land here after
    // the build has already reached a terminal state).
    void fetchNewLines();

    if (isRunning(status)) {
      timer = setInterval(() => {
        if (!cancelled) void fetchNewLines();
      }, LOG_POLL_MS);
    }

    return () => {
      cancelled = true;
      if (timer) clearInterval(timer);
    };
  }, [status, fetchNewLines]);

  // Stick to the tail after new lines arrive or the panel opens, unless the
  // user scrolled up.
  useEffect(() => {
    if (!open || !followingRef.current) return;
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [entries, open]);

  const onScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
    followingRef.current = distance <= FOLLOW_THRESHOLD_PX;
  }, []);

  return (
    <details
      open={open}
      onToggle={(event) => setOpen(event.currentTarget.open)}
      className="group space-y-2"
    >
      <summary className="flex w-fit cursor-pointer list-none items-center gap-2 rounded-md text-sm [&::-webkit-details-marker]:hidden">
        <ChevronRightIcon className="size-4 text-muted-foreground transition-transform group-open:rotate-90" />
        <h2 className="font-semibold tracking-tight">{t("buildLog.title")}</h2>
        {running ? (
          <span className="text-xs text-muted-foreground">{t("buildLog.live")}</span>
        ) : entries.length > 0 ? (
          <span className="text-xs text-muted-foreground">{entries.length}</span>
        ) : null}
      </summary>
      <div
        ref={scrollRef}
        onScroll={onScroll}
        className="h-64 overflow-auto rounded-lg border border-border bg-zinc-950 p-3 font-mono text-xs leading-relaxed text-zinc-300"
      >
        {entries.length === 0 ? (
          <p className="text-zinc-500">
            {error ?? (running ? t("buildLog.waiting") : t("buildLog.empty"))}
          </p>
        ) : (
          entries.map((entry) => (
            <div key={entry.id} className={cn("whitespace-pre-wrap", levelClass(entry.level))}>
              <span className="select-none text-zinc-600">{entry.level.padEnd(5)} </span>
              {entry.message}
            </div>
          ))
        )}
        {error && entries.length > 0 ? <p className="mt-1 text-red-400">{error}</p> : null}
      </div>
    </details>
  );
}
