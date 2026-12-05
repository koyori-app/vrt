import { Button as SharedButton } from "@koyori-app/ui-react";
import { createFileRoute, Link } from "@tanstack/react-router";
import { useQueryClient } from "@tanstack/react-query";
import { ArrowLeftIcon } from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

import {
  ComparisonList,
  filterComparisons,
  useComparisonFilter,
} from "@/components/comparison-list";
import { ComparisonViewer, useComparisonView } from "@/components/comparison-viewer";
import { CommitLink } from "@/components/commit-link";
import { BuildLogPanel } from "@/components/build-log-panel";
import { BuildFailureAlert } from "@/components/build-failure-alert";
import { BuildStatusBadge } from "@/components/status-badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";
import { $api, errorMessage, type Build, type Comparison } from "@/lib/api";
import { useResolvedProject, useResolvedTenant } from "@/lib/queries";
import { formatDate } from "@/lib/utils";

export const Route = createFileRoute("/_authed/t/$tenantSlug/p/$projectSlug/builds/$number")({
  component: BuildReviewPage,
});

/** Poll interval while the compare job is still running. */
const PROCESSING_POLL_MS = 3_000;

function BuildReviewPage() {
  const { t } = useTranslation();
  const { tenantSlug, projectSlug, number } = Route.useParams();
  const { tenant } = useResolvedTenant(tenantSlug);
  const { project } = useResolvedProject(tenant?.id, projectSlug);

  // The URL carries the project-scoped build number, which the backend resolves
  // directly — no list scan, no pagination ceiling.
  const buildQuery = $api.useQuery(
    "get",
    "/v1/projects/{project_id}/builds/{number}",
    { params: { path: { project_id: project?.id ?? "", number: Number(number) } } },
    {
      enabled: !!project?.id && Number.isFinite(Number(number)),
      refetchInterval: (query) => {
        const status = query.state.data?.status;
        return status === "processing" ||
          status === "pending" ||
          status === "queued" ||
          status === "rendering"
          ? PROCESSING_POLL_MS
          : false;
      },
    },
  );

  const build = buildQuery.data;

  if (!build) {
    return (
      <p className="py-16 text-center text-sm text-muted-foreground">
        {buildQuery.isLoading || !project ? t("common.loading") : t("build.missing", { number })}
      </p>
    );
  }

  return (
    <div className="space-y-4">
      <Link
        to="/t/$tenantSlug/p/$projectSlug"
        params={{ tenantSlug, projectSlug }}
        className="inline-flex items-center gap-1.5 text-sm text-muted-foreground hover:text-foreground"
      >
        <ArrowLeftIcon className="size-3.5" />
        {project?.name ?? projectSlug}
      </Link>

      <BuildReview buildId={build.id} initialBuild={build} githubRepo={project?.github_repo} />
    </div>
  );
}

function BuildReview({
  buildId,
  initialBuild,
  githubRepo,
}: {
  buildId: string;
  initialBuild: Build;
  githubRepo: string | null | undefined;
}) {
  const { t, i18n } = useTranslation();
  const queryClient = useQueryClient();
  const [filter, setFilter] = useComparisonFilter();
  const [selectedId, setSelectedId] = useState<string | undefined>(undefined);
  const [view, setView] = useComparisonView();
  const [expanded, setExpanded] = useState(false);

  const buildQuery = $api.useQuery(
    "get",
    "/v1/builds/{build_id}",
    { params: { path: { build_id: buildId } } },
    {
      // Keep the badge and error banner live from queueing through processing,
      // including the rendering phase used by storybook-mode builds.
      refetchInterval: (query) => {
        const status = query.state.data?.status;
        return status === "processing" ||
          status === "pending" ||
          status === "queued" ||
          status === "rendering"
          ? PROCESSING_POLL_MS
          : false;
      },
    },
  );
  const build = buildQuery.data ?? initialBuild;

  const comparisonsQuery = $api.useQuery(
    "get",
    "/v1/builds/{build_id}/comparisons",
    { params: { path: { build_id: buildId } } },
    {
      refetchInterval:
        build.status === "processing" ||
        build.status === "pending" ||
        build.status === "queued" ||
        build.status === "rendering"
          ? PROCESSING_POLL_MS
          : false,
    },
  );

  const comparisons = useMemo(
    () => comparisonsQuery.data?.comparisons ?? [],
    [comparisonsQuery.data],
  );
  const visible = useMemo(() => filterComparisons(comparisons, filter), [comparisons, filter]);

  // Keep a valid selection as the filter or the polled data changes.
  useEffect(() => {
    if (visible.length === 0) {
      setSelectedId(undefined);
      return;
    }
    if (!visible.some((comparison) => comparison.id === selectedId)) {
      setSelectedId(visible[0]?.id);
    }
  }, [visible, selectedId]);

  const selected = comparisons.find((comparison) => comparison.id === selectedId);

  const invalidateBuild = useCallback(async () => {
    await Promise.all([
      queryClient.invalidateQueries({ queryKey: ["get", "/v1/builds/{build_id}"] }),
      queryClient.invalidateQueries({ queryKey: ["get", "/v1/builds/{build_id}/comparisons"] }),
      queryClient.invalidateQueries({ queryKey: ["get", "/v1/projects/{project_id}/builds"] }),
    ]);
  }, [queryClient]);

  const reviewComparison = $api.useMutation("post", "/v1/comparisons/{comparison_id}/review", {
    onSuccess: invalidateBuild,
    onError: (error) => toast.error(errorMessage(error, t("build.reviewFailed"))),
  });

  const approveBuild = $api.useMutation("post", "/v1/builds/{build_id}/approve", {
    onSuccess: async () => {
      await invalidateBuild();
      toast.success(t("build.approved"));
    },
    onError: (error) => toast.error(errorMessage(error, t("build.approveFailed"))),
  });

  const rejectBuild = $api.useMutation("post", "/v1/builds/{build_id}/reject", {
    onSuccess: async () => {
      await invalidateBuild();
      toast.success(t("build.rejected"));
    },
    onError: (error) => toast.error(errorMessage(error, t("build.rejectFailed"))),
  });

  const retryBuild = $api.useMutation("post", "/v1/builds/{build_id}/retry", {
    onSuccess: async () => {
      await invalidateBuild();
      toast.success(t("build.retryStarted"));
    },
    onError: (error) => toast.error(errorMessage(error, t("build.retryFailed"))),
  });

  const recompareBuild = $api.useMutation("post", "/v1/builds/{build_id}/recompare", {
    onSuccess: async () => {
      await invalidateBuild();
      toast.success(t("build.recompareStarted"));
    },
    onError: (error) => toast.error(errorMessage(error, t("build.recompareFailed"))),
  });

  const review = useCallback(
    (comparison: Comparison | undefined, action: "approve" | "reject") => {
      if (!comparison) return;
      reviewComparison.mutate({
        params: { path: { comparison_id: comparison.id } },
        body: { action },
      });
    },
    [reviewComparison],
  );

  const move = useCallback(
    (delta: number) => {
      if (visible.length === 0) return;
      const index = visible.findIndex((comparison) => comparison.id === selectedId);
      const next = visible[Math.min(Math.max(index + delta, 0), visible.length - 1)];
      if (next) setSelectedId(next.id);
    },
    [visible, selectedId],
  );

  // j/k or ←/→ to walk the list, a/x to review — ignored while typing in a field.
  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.metaKey || event.ctrlKey || event.altKey) return;
      const target = event.target as HTMLElement | null;
      if (target && /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName)) return;
      if (target?.isContentEditable) return;
      // Radix overlays (Select/DropdownMenu/Dialog) portal their content and own
      // the keyboard while open — typeahead in a Select would otherwise be eaten
      // by j/k/a/x. Bail whenever any popper layer is mounted or focus sits in one.
      if (
        typeof document !== "undefined" &&
        document.querySelector("[data-radix-popper-content-wrapper]")
      ) {
        return;
      }
      // The expanded comparison viewer is a dialog too, but it is driven by the same keys.
      if (
        target?.closest(
          '[role="dialog"]:not([data-comparison-dialog]),[role="menu"],[role="listbox"],[aria-expanded="true"]',
        )
      ) {
        return;
      }

      // Arrow keys already belong to the swipe/onion sliders and the mode tabs.
      const arrowTaken =
        event.defaultPrevented || !!target?.closest('[role="slider"],[role="tablist"]');

      switch (event.key) {
        case "j":
          event.preventDefault();
          move(1);
          break;
        case "k":
          event.preventDefault();
          move(-1);
          break;
        case "ArrowRight":
          if (arrowTaken) break;
          event.preventDefault();
          move(1);
          break;
        case "ArrowLeft":
          if (arrowTaken) break;
          event.preventDefault();
          move(-1);
          break;
        case "a":
          event.preventDefault();
          review(
            comparisons.find((comparison) => comparison.id === selectedId),
            "approve",
          );
          break;
        case "x":
          event.preventDefault();
          review(
            comparisons.find((comparison) => comparison.id === selectedId),
            "reject",
          );
          break;
        default:
          break;
      }
    }

    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [comparisons, move, review, selectedId]);

  const unreviewed = comparisons.filter(
    (comparison) => comparison.review_status === "pending" && comparison.status !== "unchanged",
  );
  const pendingReviews = unreviewed.length;
  // Removals drop a story out of the baseline for good, so the backend keeps them
  // out of `force` and wants a separate opt-in.
  const pendingRemovals = unreviewed.filter((comparison) => comparison.status === "removed");
  // A failed comparison has no trustworthy diff. Do not let bulk approval turn
  // its screenshot into the baseline without spelling that consequence out.
  const pendingFailures = unreviewed.filter((comparison) => comparison.status === "failed");

  function onApproveBuild() {
    if (pendingReviews === 0) {
      approveBuild.mutate({ params: { path: { build_id: buildId } }, body: { force: false } });
      return;
    }

    const ok = confirm(t("build.confirmUnreviewed", { count: pendingReviews }));
    if (!ok) return;

    let acceptRemovals = false;
    if (pendingRemovals.length > 0) {
      const names = pendingRemovals.map((comparison) => comparison.name).join(", ");
      acceptRemovals = confirm(
        t("build.confirmRemovals", { count: pendingRemovals.length, names }),
      );
      if (!acceptRemovals) return;
    }

    let acceptFailures = false;
    if (pendingFailures.length > 0) {
      const names = pendingFailures.map((comparison) => comparison.name).join(", ");
      acceptFailures = confirm(
        t("build.confirmFailures", { count: pendingFailures.length, names }),
      );
      if (!acceptFailures) return;
    }

    // `force` is what lets the backend approve past unreviewed comparisons.
    approveBuild.mutate({
      params: { path: { build_id: buildId } },
      body: {
        force: true,
        accept_removals: acceptRemovals,
        accept_failures: acceptFailures,
      },
    });
  }

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center gap-3">
        <h1 className="text-2xl font-semibold tracking-tight">
          {t("build.title", { number: build.number })}
        </h1>
        <BuildStatusBadge status={build.status} />
        <span className="text-sm text-muted-foreground">
          {build.branch} ·{" "}
          <CommitLink githubRepo={githubRepo} commitSha={build.commit_sha} className="font-mono" />
          {build.pull_request_number
            ? ` · ${t("build.pullRequest", { number: build.pull_request_number })}`
            : ""}
        </span>
        <span className="text-xs text-muted-foreground">
          {formatDate(build.created_at, i18n.language)}
        </span>
        {build.claimed_by ? (
          <span className="text-xs break-all text-muted-foreground">
            {t("build.claimedBy", { runner: build.claimed_by })}
          </span>
        ) : null}
        <div className="flex-1" />
        {build.mode === "storybook" && build.storybook_uploaded ? (
          // The uploaded Storybook loads assets relative to this backend prefix.
          <SharedButton
            variant="secondary"
            href={`/api/v1/builds/${build.id}/storybook/`}
            target="_blank"
            label={t("build.openStorybook")}
          />
        ) : null}
        {build.status === "failed" ? (
          <SharedButton
            variant="secondary"
            disabled={retryBuild.isPending}
            onClick={() => retryBuild.mutate({ params: { path: { build_id: buildId } } })}
            label={t("build.retry")}
          />
        ) : null}
        {/* Comparisons are rebuilt against the current baseline, so the reviews
            recorded on this build are discarded — hence the confirmation. */}
        {build.status === "changes_detected" || build.status === "passed" ? (
          <SharedButton
            variant="secondary"
            disabled={recompareBuild.isPending}
            onClick={() => {
              if (!confirm(t("build.confirmRecompare"))) return;
              recompareBuild.mutate({ params: { path: { build_id: buildId } } });
            }}
            label={t("build.recompare")}
          />
        ) : null}
        <Button variant="success" disabled={approveBuild.isPending} onClick={onApproveBuild}>
          {t("build.approve")}
        </Button>
        <SharedButton
          variant="danger"
          disabled={rejectBuild.isPending}
          onClick={() => {
            if (!confirm(t("build.confirmReject"))) return;
            rejectBuild.mutate({ params: { path: { build_id: buildId } } });
          }}
          label={t("build.reject")}
        />
      </div>

      <p className="text-xs text-muted-foreground">
        {t("build.counts", {
          total: build.total_count,
          changed: build.changed_count,
          added: build.added_count,
          removed: build.removed_count,
          unchanged: build.unchanged_count,
        })}
        {pendingReviews > 0 ? ` · ${t("build.awaitingReview", { count: pendingReviews })}` : ""}
      </p>
      {build.error_message ? (
        <BuildFailureAlert
          origin={build.failure_origin}
          code={build.failure_code}
          message={build.error_message}
        />
      ) : null}

      <BuildLogPanel buildId={buildId} status={build.status} />

      {/* Cap the review area at the viewport so hundreds of comparisons scroll
          inside the list instead of stretching the page and pushing the
          selected screenshot out of view. Wide screens keep both panes in one
          viewport-high row; narrow screens cap the list and let the viewer
          follow it. */}
      <div className="grid min-h-[70vh] grid-cols-1 gap-0 overflow-hidden rounded-xl border border-border lg:h-[calc(100dvh-3rem)] lg:min-h-[32rem] lg:grid-cols-[280px_minmax(0,1fr)] lg:grid-rows-[minmax(0,1fr)]">
        <aside className="flex max-h-[45dvh] min-h-0 flex-col border-b border-border lg:max-h-none lg:border-b-0 lg:border-r">
          <ComparisonList
            comparisons={comparisons}
            selectedId={selectedId}
            onSelect={(comparison) => setSelectedId(comparison.id)}
            filter={filter}
            onFilterChange={setFilter}
          />
          <p className="shrink-0 border-t border-border px-3 py-2 text-[11px] text-muted-foreground">
            <kbd className="rounded border border-border px-1">j</kbd>/
            <kbd className="rounded border border-border px-1">k</kbd>/
            <kbd className="rounded border border-border px-1">←</kbd>/
            <kbd className="rounded border border-border px-1">→</kbd> {t("build.shortcutMove")} ·{" "}
            <kbd className="rounded border border-border px-1">a</kbd> {t("build.shortcutApprove")}{" "}
            · <kbd className="rounded border border-border px-1">x</kbd> {t("build.shortcutReject")}
          </p>
        </aside>

        <section className="flex min-h-0 flex-col">
          {selected ? (
            <ComparisonViewer
              comparison={selected}
              reviewPending={reviewComparison.isPending}
              onReview={(action) => review(selected, action)}
              view={view}
              onViewChange={setView}
              expanded={false}
              onExpandedChange={setExpanded}
              onMove={move}
            />
          ) : (
            <p className="grid flex-1 place-items-center p-8 text-sm text-muted-foreground">
              {comparisonsQuery.isLoading ? t("build.loadingComparisons") : t("build.noSelection")}
            </p>
          )}
        </section>
      </div>

      {/* Full-screen review of the selected comparison; ←/→ keep walking the list. */}
      <Dialog open={expanded && !!selected} onOpenChange={setExpanded}>
        <DialogContent
          data-comparison-dialog=""
          showCloseButton={false}
          aria-describedby={undefined}
          className="top-0 left-0 flex h-dvh w-screen max-w-none translate-x-0 translate-y-0 flex-col gap-0 rounded-none bg-background p-0 ring-0 sm:max-w-none"
        >
          {selected ? (
            <>
              <DialogTitle className="sr-only">{selected.name}</DialogTitle>
              <ComparisonViewer
                comparison={selected}
                reviewPending={reviewComparison.isPending}
                onReview={(action) => review(selected, action)}
                view={view}
                onViewChange={setView}
                expanded
                onExpandedChange={setExpanded}
                position={{
                  index: visible.findIndex((comparison) => comparison.id === selected.id),
                  total: visible.length,
                }}
                onMove={move}
              />
            </>
          ) : null}
        </DialogContent>
      </Dialog>
    </div>
  );
}
