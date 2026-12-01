import { Button } from "@koyori-app/ui-react";
import { useQueryClient } from "@tanstack/react-query";
import { CopyIcon, PlusIcon } from "lucide-react";
import { useState, type FormEvent } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

import { ToneBadge } from "@/components/status-badge";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { $api, API_PREFIX, errorMessage, type Runner } from "@/lib/api";
import { runnerCommands } from "@/lib/runners";
import { formatDate } from "@/lib/utils";

/** サービス共有（`/settings/runners`）か、テナント専属（`/t/$tenantSlug/settings`）か。 */
export type RunnerScope = { kind: "service" } | { kind: "tenant"; tenantId: string };

type RunnersViewProps = {
  title: string;
  description: string;
  runners: Runner[] | undefined;
  loading: boolean;
  canManage: boolean;
  creating: boolean;
  onCreate: (name: string) => Promise<string>;
  onRevoke: (runner: Runner) => void;
  revokePending: boolean;
};

/** 外部 runner の一覧と追加・失効。サービス共有とテナント専属の両方で使う。 */
export function RunnersSection({ scope, canManage }: { scope: RunnerScope; canManage: boolean }) {
  return scope.kind === "service" ? (
    <ServiceRunners canManage={canManage} />
  ) : (
    <TenantRunners tenantId={scope.tenantId} canManage={canManage} />
  );
}

function ServiceRunners({ canManage }: { canManage: boolean }) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const runners = $api.useQuery("get", "/v1/runners", {});
  const invalidate = () => queryClient.invalidateQueries({ queryKey: ["get", "/v1/runners"] });
  const create = $api.useMutation("post", "/v1/runners", {
    onSuccess: invalidate,
    onError: (error) => toast.error(errorMessage(error, t("runners.createFailed"))),
  });
  const revoke = $api.useMutation("delete", "/v1/runners/{runner_id}", {
    onSuccess: async () => {
      await invalidate();
      toast.success(t("runners.revoked"));
    },
    onError: (error) => toast.error(errorMessage(error, t("runners.revokeFailed"))),
  });

  return (
    <RunnersView
      title={t("runners.serviceTitle")}
      description={t("runners.serviceDescription")}
      runners={runners.data?.runners}
      loading={runners.isLoading}
      canManage={canManage}
      creating={create.isPending}
      onCreate={async (name) => (await create.mutateAsync({ body: { name } })).token}
      onRevoke={(runner) => revoke.mutate({ params: { path: { runner_id: runner.id } } })}
      revokePending={revoke.isPending}
    />
  );
}

function TenantRunners({ tenantId, canManage }: { tenantId: string; canManage: boolean }) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const path = { tenant_id: tenantId };
  const runners = $api.useQuery("get", "/v1/tenants/{tenant_id}/runners", {
    params: { path },
  });
  const invalidate = () =>
    queryClient.invalidateQueries({ queryKey: ["get", "/v1/tenants/{tenant_id}/runners"] });
  const create = $api.useMutation("post", "/v1/tenants/{tenant_id}/runners", {
    onSuccess: invalidate,
    onError: (error) => toast.error(errorMessage(error, t("runners.createFailed"))),
  });
  const revoke = $api.useMutation("delete", "/v1/tenants/{tenant_id}/runners/{runner_id}", {
    onSuccess: async () => {
      await invalidate();
      toast.success(t("runners.revoked"));
    },
    onError: (error) => toast.error(errorMessage(error, t("runners.revokeFailed"))),
  });

  return (
    <RunnersView
      title={t("runners.tenantTitle")}
      description={t("runners.tenantDescription")}
      runners={runners.data?.runners}
      loading={runners.isLoading}
      canManage={canManage}
      creating={create.isPending}
      onCreate={async (name) =>
        (await create.mutateAsync({ params: { path }, body: { name } })).token
      }
      onRevoke={(runner) =>
        revoke.mutate({ params: { path: { tenant_id: tenantId, runner_id: runner.id } } })
      }
      revokePending={revoke.isPending}
    />
  );
}

function RunnersView({
  title,
  description,
  runners,
  loading,
  canManage,
  creating,
  onCreate,
  onRevoke,
  revokePending,
}: RunnersViewProps) {
  const { t } = useTranslation();
  const [createOpen, setCreateOpen] = useState(false);
  const active = runners?.filter((runner) => !runner.revoked) ?? [];
  const revoked = runners?.filter((runner) => runner.revoked) ?? [];

  return (
    <>
      <Card>
        <CardHeader className="flex flex-row items-start justify-between gap-4">
          <div className="space-y-1.5">
            <CardTitle>{title}</CardTitle>
            <CardDescription>{description}</CardDescription>
          </div>
          {canManage ? (
            <Button
              onClick={() => setCreateOpen(true)}
              label={t("runners.new")}
              icon={<PlusIcon className="size-3.5" />}
            />
          ) : null}
        </CardHeader>
        <CardContent>
          <RunnerTable
            runners={active}
            emptyMessage={loading ? t("common.loading") : t("runners.noActive")}
            onRevoke={
              canManage
                ? (runner) => {
                    if (confirm(t("runners.revokeConfirm", { name: runner.name }))) {
                      onRevoke(runner);
                    }
                  }
                : undefined
            }
            revokePending={revokePending}
          />
        </CardContent>
      </Card>

      {revoked.length > 0 ? (
        <Card className="border-dashed">
          <CardHeader>
            <CardTitle className="text-muted-foreground">{t("runners.revokedTitle")}</CardTitle>
            <CardDescription>{t("runners.revokedDescription")}</CardDescription>
          </CardHeader>
          <CardContent>
            <RunnerTable runners={revoked} emptyMessage={null} muted />
          </CardContent>
        </Card>
      ) : null}

      <CreateRunnerDialog
        open={createOpen}
        onOpenChange={setCreateOpen}
        creating={creating}
        onCreate={onCreate}
      />
    </>
  );
}

function RunnerTable({
  runners,
  emptyMessage,
  onRevoke,
  revokePending,
  muted,
}: {
  runners: Runner[];
  emptyMessage: string | null;
  onRevoke?: (runner: Runner) => void;
  revokePending?: boolean;
  muted?: boolean;
}) {
  const { t, i18n } = useTranslation();
  const columnCount = onRevoke ? 5 : 4;

  return (
    <Table>
      <TableHeader>
        <TableRow>
          <TableHead>{t("runners.columns.name")}</TableHead>
          <TableHead className="w-28">{t("runners.columns.token")}</TableHead>
          <TableHead className="w-28">{t("runners.columns.status")}</TableHead>
          <TableHead className="w-48">{t("runners.columns.lastSeen")}</TableHead>
          {onRevoke ? <TableHead className="w-24" /> : null}
        </TableRow>
      </TableHeader>
      <TableBody>
        {runners.map((runner) => (
          <TableRow key={runner.id} className={muted ? "text-muted-foreground" : undefined}>
            <TableCell className="break-all">{runner.name}</TableCell>
            <TableCell className="font-mono text-xs text-muted-foreground">
              ····{runner.token_last_four}
            </TableCell>
            <TableCell>
              <ToneBadge tone={runner.online ? "green" : "gray"} dot>
                {runner.online ? t("runners.online") : t("runners.offline")}
              </ToneBadge>
            </TableCell>
            <TableCell className="text-xs text-muted-foreground">
              {runner.last_seen_at
                ? formatDate(runner.last_seen_at, i18n.language)
                : t("runners.never")}
            </TableCell>
            {onRevoke ? (
              <TableCell className="text-right">
                <Button
                  variant="danger"
                  disabled={revokePending}
                  onClick={() => onRevoke(runner)}
                  label={t("runners.revoke")}
                />
              </TableCell>
            ) : null}
          </TableRow>
        ))}
        {runners.length === 0 && emptyMessage !== null ? (
          <TableRow>
            <TableCell colSpan={columnCount} className="text-sm text-muted-foreground">
              {emptyMessage}
            </TableCell>
          </TableRow>
        ) : null}
      </TableBody>
    </Table>
  );
}

/** 外部 runner の API ベース URL（ブラウザと同じ origin の `/api`）。 */
function runnerApiUrl(): string {
  const origin = typeof window === "undefined" ? "" : window.location.origin;
  return `${origin}${API_PREFIX}`;
}

export function CreateRunnerDialog({
  open,
  onOpenChange,
  creating,
  onCreate,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  creating: boolean;
  onCreate: (name: string) => Promise<string>;
}) {
  const { t } = useTranslation();
  const [name, setName] = useState("");
  const [issued, setIssued] = useState<string | null>(null);

  function close() {
    onOpenChange(false);
    setIssued(null);
    setName("");
  }

  async function onSubmit(event: FormEvent) {
    event.preventDefault();
    try {
      // 平文トークンはこの応答にしか無い。ここで 1 回だけ見せる。
      setIssued(await onCreate(name.trim()));
    } catch {
      // 失敗の通知は mutation の onError が出す。
    }
  }

  const commands = issued ? runnerCommands(runnerApiUrl(), issued) : null;

  return (
    <Dialog open={open} onOpenChange={(next) => (next ? onOpenChange(true) : close())}>
      <DialogContent className="sm:max-w-2xl">
        {commands ? (
          <>
            <DialogHeader>
              <DialogTitle>{t("runners.copyTitle")}</DialogTitle>
              <DialogDescription>{t("runners.copyDescription")}</DialogDescription>
            </DialogHeader>
            <div className="min-w-0 space-y-4 py-4">
              <CommandBlock label={t("runners.dockerCommand")} command={commands.docker} />
              <CommandBlock label={t("runners.binaryCommand")} command={commands.binary} />
            </div>
            <DialogFooter>
              <Button onClick={close} label={t("runners.done")} />
            </DialogFooter>
          </>
        ) : (
          <form onSubmit={onSubmit}>
            <DialogHeader>
              <DialogTitle>{t("runners.createTitle")}</DialogTitle>
              <DialogDescription>{t("runners.createDescription")}</DialogDescription>
            </DialogHeader>
            <div className="space-y-2 py-4">
              <Label htmlFor="runner-name">{t("runners.columns.name")}</Label>
              <Input
                id="runner-name"
                value={name}
                onChange={(event) => setName(event.target.value)}
                placeholder="build-host-1"
                maxLength={100}
                required
                autoFocus
              />
            </div>
            <DialogFooter>
              <Button variant="ghost" onClick={close} label={t("common.cancel")} />
              <Button
                type="submit"
                disabled={creating || !name.trim()}
                label={creating ? t("runners.creating") : t("runners.create")}
              />
            </DialogFooter>
          </form>
        )}
      </DialogContent>
    </Dialog>
  );
}

function CommandBlock({ label, command }: { label: string; command: string }) {
  const { t } = useTranslation();
  return (
    <div className="min-w-0 space-y-2">
      <div className="flex items-center justify-between gap-2">
        <p className="text-sm font-medium">{label}</p>
        <Button
          variant="secondary"
          onClick={async () => {
            await navigator.clipboard.writeText(command);
            toast.success(t("runners.copied"));
          }}
          label={t("runners.copy")}
          icon={<CopyIcon className="size-3.5" />}
        />
      </div>
      <pre className="overflow-x-auto rounded-md bg-muted px-3 py-2 font-mono text-xs whitespace-pre">
        {command}
      </pre>
    </div>
  );
}
