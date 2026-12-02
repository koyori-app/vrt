import { Button as SharedButton, TabPanel, Tabs } from "@koyori-app/ui-react";
import { ChevronLeftIcon, ChevronRightIcon, Maximize2Icon, Minimize2Icon } from "lucide-react";
import { useId, useRef, useState, type Dispatch, type SetStateAction } from "react";
import { useTranslation } from "react-i18next";

import { ComparisonStatusBadge, ReviewStatusBadge } from "@/components/status-badge";
import { Button } from "@/components/ui/button";
import { Slider } from "@/components/ui/slider";
import { contentUrl, type Comparison } from "@/lib/api";
import { cn } from "@/lib/utils";

/**
 * How the selected comparison is shown. It lives in the route so switching to
 * the expanded view (a separate mount) keeps the mode, zoom and opacity.
 */
export type ComparisonView = {
  tab: string;
  opacity: number;
  /** Show screenshots at their natural size and scroll, instead of fitting the pane width. */
  actualSize: boolean;
};

export function useComparisonView() {
  return useState<ComparisonView>({ tab: "side-by-side", opacity: 50, actualSize: false });
}

/** Image sizing for the two zoom levels; Tailwind's preflight caps images at 100% otherwise. */
const imageSize = (actualSize: boolean) => (actualSize ? "max-w-none" : "w-full");

function Frame({
  label,
  src,
  actualSize,
  className,
}: {
  label: string;
  src: string | null;
  actualSize: boolean;
  className?: string;
}) {
  const { t } = useTranslation();

  return (
    <figure className={cn("min-w-0 space-y-2", className)}>
      <figcaption className="text-xs font-medium text-muted-foreground">{label}</figcaption>
      {src ? (
        <img
          src={src}
          alt={label}
          className={cn("vrt-checkerboard rounded-md border border-border", imageSize(actualSize))}
        />
      ) : (
        <div className="grid h-40 place-items-center rounded-md border border-dashed border-border text-xs text-muted-foreground">
          {t("comparison.notAvailable")}
        </div>
      )}
    </figure>
  );
}

function SwipeView({
  baselineSrc,
  currentSrc,
  actualSize,
}: {
  baselineSrc: string | null;
  currentSrc: string | null;
  actualSize: boolean;
}) {
  const { t } = useTranslation();
  const [position, setPosition] = useState(50);
  const [dragging, setDragging] = useState(false);
  const containerRef = useRef<HTMLDivElement>(null);

  if (!baselineSrc || !currentSrc) {
    return (
      <div className="grid h-40 place-items-center rounded-md border border-dashed border-border text-xs text-muted-foreground">
        {t("comparison.notAvailable")}
      </div>
    );
  }

  const clamp = (value: number) => Math.min(100, Math.max(0, value));

  const positionFromEvent = (clientX: number) => {
    const rect = containerRef.current?.getBoundingClientRect();
    if (!rect || rect.width === 0) return position;
    return clamp(((clientX - rect.left) / rect.width) * 100);
  };

  const handlePointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    e.currentTarget.setPointerCapture(e.pointerId);
    setDragging(true);
    setPosition(positionFromEvent(e.clientX));
  };

  const handlePointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!dragging) return;
    setPosition(positionFromEvent(e.clientX));
  };

  const stopDragging = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    setDragging(false);
  };

  const handleKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    const step = e.shiftKey ? 10 : 1;
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      setPosition((prev) => clamp(prev - step));
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      setPosition((prev) => clamp(prev + step));
    }
  };

  return (
    <div
      ref={containerRef}
      onPointerDown={handlePointerDown}
      onPointerMove={handlePointerMove}
      onPointerUp={stopDragging}
      onPointerCancel={stopDragging}
      className={cn(
        "vrt-checkerboard relative cursor-col-resize select-none overflow-hidden rounded-md border border-border",
        actualSize ? "w-max" : "w-full",
      )}
    >
      <img
        src={baselineSrc}
        alt={t("comparison.baseline")}
        draggable={false}
        className={cn("object-contain object-top", imageSize(actualSize))}
      />
      <img
        src={currentSrc}
        alt={t("comparison.current")}
        draggable={false}
        style={{ clipPath: `inset(0 ${100 - position}% 0 0)` }}
        className="absolute inset-0 h-full w-full object-contain object-top"
      />

      <span className="pointer-events-none absolute left-2 top-2 rounded bg-background/80 px-1.5 py-0.5 text-xs font-medium text-muted-foreground">
        {t("comparison.current")}
      </span>
      <span className="pointer-events-none absolute right-2 top-2 rounded bg-background/80 px-1.5 py-0.5 text-xs font-medium text-muted-foreground">
        {t("comparison.baseline")}
      </span>

      <div
        className="pointer-events-none absolute inset-y-0 w-0.5 -translate-x-1/2 bg-primary"
        style={{ left: `${position}%` }}
      >
        <div
          role="slider"
          aria-valuenow={Math.round(position)}
          aria-valuemin={0}
          aria-valuemax={100}
          aria-label={t("comparison.sliderLabel")}
          tabIndex={0}
          onKeyDown={handleKeyDown}
          className="pointer-events-auto absolute left-1/2 top-1/2 grid h-6 w-6 -translate-x-1/2 -translate-y-1/2 cursor-col-resize place-items-center rounded-full border border-border bg-background shadow"
        >
          <span className="text-xs leading-none text-muted-foreground">↔</span>
        </div>
      </div>
    </div>
  );
}

export function ComparisonViewer({
  comparison,
  onReview,
  reviewPending,
  view,
  onViewChange,
  expanded,
  onExpandedChange,
  position,
  onMove,
}: {
  comparison: Comparison;
  onReview: (action: "approve" | "reject") => void;
  reviewPending: boolean;
  view: ComparisonView;
  onViewChange: Dispatch<SetStateAction<ComparisonView>>;
  expanded: boolean;
  onExpandedChange: (expanded: boolean) => void;
  /** Zero-based index of this comparison in the filtered list, shown while expanded. */
  position?: { index: number; total: number };
  onMove: (delta: number) => void;
}) {
  const { t } = useTranslation();
  const tabId = useId();
  const { tab: selectedTab, opacity, actualSize } = view;

  const baselineSrc = comparison.baseline_entry_id
    ? contentUrl.baselineEntry(comparison.baseline_entry_id)
    : null;
  const currentSrc = comparison.screenshot_id
    ? contentUrl.screenshot(comparison.screenshot_id)
    : null;
  const diffSrc = comparison.has_diff_image ? contentUrl.comparisonDiff(comparison.id) : null;

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex shrink-0 flex-wrap items-center gap-3 border-b border-border p-4">
        {expanded && position ? (
          <div className="flex items-center gap-1">
            <Button
              size="icon-sm"
              variant="ghost"
              disabled={position.index <= 0}
              onClick={() => onMove(-1)}
              aria-label={t("comparison.previous")}
              title={`${t("comparison.previous")} (←)`}
            >
              <ChevronLeftIcon />
            </Button>
            <span className="min-w-12 text-center text-xs tabular-nums text-muted-foreground">
              {position.index + 1} / {position.total}
            </span>
            <Button
              size="icon-sm"
              variant="ghost"
              disabled={position.index >= position.total - 1}
              onClick={() => onMove(1)}
              aria-label={t("comparison.next")}
              title={`${t("comparison.next")} (→)`}
            >
              <ChevronRightIcon />
            </Button>
          </div>
        ) : null}
        <h2 className="min-w-0 flex-1 truncate text-sm font-medium">{comparison.name}</h2>
        <ComparisonStatusBadge status={comparison.status} />
        <ReviewStatusBadge status={comparison.review_status} />
        {comparison.diff_ratio != null ? (
          <span className="text-xs text-muted-foreground">
            {(comparison.diff_ratio * 100).toFixed(2)}% ({comparison.diff_pixel_count ?? 0} px)
          </span>
        ) : null}
        <div className="flex gap-2">
          <Button
            size="sm"
            variant="outline"
            aria-pressed={actualSize}
            onClick={() => onViewChange((prev) => ({ ...prev, actualSize: !prev.actualSize }))}
          >
            {actualSize ? t("comparison.fitWidth") : t("comparison.actualSize")}
          </Button>
          <Button
            size="icon-sm"
            variant="outline"
            onClick={() => onExpandedChange(!expanded)}
            aria-label={expanded ? t("comparison.collapse") : t("comparison.expand")}
            title={expanded ? t("comparison.collapse") : t("comparison.expand")}
          >
            {expanded ? <Minimize2Icon /> : <Maximize2Icon />}
          </Button>
          <Button
            size="sm"
            variant="success"
            disabled={reviewPending}
            onClick={() => onReview("approve")}
          >
            {t("comparison.approve")}
          </Button>
          <SharedButton
            variant="danger"
            disabled={reviewPending}
            onClick={() => onReview("reject")}
            label={t("comparison.reject")}
          />
        </div>
      </div>

      {comparison.error_message ? (
        <p className="shrink-0 border-b border-border bg-destructive/10 px-4 py-2 text-xs text-destructive">
          {comparison.error_message}
        </p>
      ) : null}

      <div className="min-h-0 flex-1 overflow-auto p-4">
        <Tabs
          id={tabId}
          label={t("comparison.tabsLabel")}
          items={[
            { value: "side-by-side", label: t("comparison.sideBySide") },
            { value: "swipe", label: t("comparison.swipe") },
            { value: "diff", label: t("comparison.diff") },
            { value: "onion", label: t("comparison.onion") },
          ]}
          value={selectedTab}
          onValueChange={(tab) => onViewChange((prev) => ({ ...prev, tab }))}
        >
          <TabPanel value="side-by-side">
            {selectedTab === "side-by-side" ? (
              <div className="pt-4">
                {/* At actual size both images share one scroll container, so they pan together. */}
                <div
                  className={cn(
                    "grid gap-4",
                    actualSize ? "w-max grid-cols-[max-content_max-content]" : "lg:grid-cols-2",
                  )}
                >
                  <Frame
                    label={t("comparison.baseline")}
                    src={baselineSrc}
                    actualSize={actualSize}
                  />
                  <Frame label={t("comparison.current")} src={currentSrc} actualSize={actualSize} />
                </div>
              </div>
            ) : null}
          </TabPanel>

          <TabPanel value="swipe">
            {selectedTab === "swipe" ? (
              <div className="pt-4">
                <SwipeView
                  baselineSrc={baselineSrc}
                  currentSrc={currentSrc}
                  actualSize={actualSize}
                />
              </div>
            ) : null}
          </TabPanel>

          <TabPanel value="diff">
            {selectedTab === "diff" ? (
              <div className="pt-4">
                <Frame label={t("comparison.diff")} src={diffSrc} actualSize={actualSize} />
              </div>
            ) : null}
          </TabPanel>

          <TabPanel value="onion">
            {selectedTab === "onion" ? (
              <div className="space-y-4 pt-4">
                <div className="flex items-center gap-3">
                  <span className="text-xs text-muted-foreground">{t("comparison.baseline")}</span>
                  <Slider
                    className="max-w-sm"
                    value={[opacity]}
                    min={0}
                    max={100}
                    step={1}
                    onValueChange={([value]) =>
                      onViewChange((prev) => ({ ...prev, opacity: value ?? 50 }))
                    }
                  />
                  <span className="text-xs text-muted-foreground">
                    {t("comparison.currentWithOpacity", { opacity })}
                  </span>
                </div>
                {/* Current is stacked over baseline; the slider drives its opacity. */}
                <div className={cn("relative", actualSize ? "w-max" : "w-full")}>
                  {baselineSrc ? (
                    <img
                      src={baselineSrc}
                      alt={t("comparison.baseline")}
                      className={cn(
                        "vrt-checkerboard rounded-md border border-border",
                        imageSize(actualSize),
                      )}
                    />
                  ) : (
                    <div className="grid h-40 place-items-center rounded-md border border-dashed border-border text-xs text-muted-foreground">
                      {t("comparison.noBaseline")}
                    </div>
                  )}
                  {currentSrc ? (
                    <img
                      src={currentSrc}
                      alt={t("comparison.current")}
                      style={{ opacity: opacity / 100 }}
                      className="absolute inset-0 h-full w-full rounded-md object-contain object-top"
                    />
                  ) : null}
                </div>
              </div>
            ) : null}
          </TabPanel>
        </Tabs>
      </div>
    </div>
  );
}
