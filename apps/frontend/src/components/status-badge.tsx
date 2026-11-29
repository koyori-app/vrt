import { Badge, type BadgeTone } from "@koyori-app/ui-react";
import { useTranslation } from "react-i18next";

import type { BuildStatus, ComparisonStatus, ReviewStatus } from "@/lib/api";
import {
  buildStatusLabelKey,
  buildStatusTone,
  comparisonStatusLabelKey,
  comparisonStatusTone,
  reviewStatusLabelKey,
  reviewStatusTone,
  type Tone,
} from "@/lib/status";

const badgeTone: Record<Tone, BadgeTone> = {
  green: "success",
  amber: "warning",
  red: "danger",
  blue: "info",
  gray: "neutral",
};

export function ToneBadge({
  tone,
  dot = false,
  children,
}: {
  tone: Tone;
  dot?: boolean;
  children: string;
}) {
  return (
    <Badge label={children} tone={badgeTone[tone]} dotColor={dot ? "currentColor" : undefined} />
  );
}

export function BuildStatusBadge({ status }: { status: BuildStatus }) {
  const { t } = useTranslation();
  return (
    <ToneBadge tone={buildStatusTone[status]} dot>
      {t(buildStatusLabelKey[status])}
    </ToneBadge>
  );
}

export function ComparisonStatusBadge({ status }: { status: ComparisonStatus }) {
  const { t } = useTranslation();
  return (
    <ToneBadge tone={comparisonStatusTone[status]} dot>
      {t(comparisonStatusLabelKey[status])}
    </ToneBadge>
  );
}

export function ReviewStatusBadge({ status }: { status: ReviewStatus }) {
  const { t } = useTranslation();
  return <ToneBadge tone={reviewStatusTone[status]}>{t(reviewStatusLabelKey[status])}</ToneBadge>;
}
