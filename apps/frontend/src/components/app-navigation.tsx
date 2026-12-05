import {
  IconRail,
  IconRailItem,
  IconRailSeparator,
  Sidebar,
  SidebarLink,
  UserPanel,
} from "@koyori-app/ui-react";
import { useQueryClient } from "@tanstack/react-query";
import { useNavigate, useRouter, useRouterState } from "@tanstack/react-router";
import {
  FolderIcon,
  HouseIcon,
  KeyIcon,
  LanguagesIcon,
  LogOutIcon,
  PlusIcon,
  ServerIcon,
  SettingsIcon,
} from "lucide-react";
import { useId } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";

import { $api, errorMessage, type Me, type Tenant } from "@/lib/api";
import { useProjects, useTenants } from "@/lib/queries";
import { useClientLinkClick } from "@/lib/use-client-link-click";

type AppNavigationProps = {
  me: Me;
  tenant?: Tenant;
  projectSlug?: string;
  onCreateTenant: () => void;
  onNavigate?: () => void;
};

export function AppNavigation({
  me,
  tenant,
  projectSlug,
  onCreateTenant,
  onNavigate,
}: AppNavigationProps) {
  const { t } = useTranslation();
  const id = useId();
  const router = useRouter();
  const navigate = useNavigate();
  const onLinkClick = useClientLinkClick(onNavigate);
  const pathname = useRouterState({ select: (state) => state.location.pathname });
  const tenants = useTenants();
  const projects = useProjects(tenant?.id);
  const queryClient = useQueryClient();
  const logout = $api.useMutation("post", "/v1/auth/logout", {
    onSuccess: async () => {
      queryClient.clear();
      await navigate({ to: "/login", search: {} });
    },
    onError: (error) => toast.error(errorMessage(error, t("nav.signOutFailed"))),
  });
  const name = me.display_name || me.username;
  const isCurrent = (href: string) => pathname.replace(/\/$/, "") === href.replace(/\/$/, "");

  const overviewHref = tenant
    ? router.buildLocation({ to: "/t/$tenantSlug", params: { tenantSlug: tenant.slug } }).publicHref
    : undefined;
  const settingsHref = tenant
    ? router.buildLocation({ to: "/t/$tenantSlug/settings", params: { tenantSlug: tenant.slug } })
        .publicHref
    : undefined;

  return (
    <div
      className="flex h-full min-h-0 [--koyori-sidebar-border:0] [--koyori-sidebar-radius:0] [--koyori-sidebar-width:100%]"
      onClick={onLinkClick}
    >
      <div className="shrink-0 border-r border-border">
        <IconRail label={t("nav.tenants")}>
          {tenants.data?.map((item) => (
            <IconRailItem
              key={item.id}
              id={`${id}-${item.id}`}
              label={item.name}
              src={item.avatar_url ?? undefined}
              selected={item.id === tenant?.id}
              onClick={() => {
                onNavigate?.();
                void navigate({ to: "/t/$tenantSlug", params: { tenantSlug: item.slug } });
              }}
            />
          ))}
          {tenants.data?.length ? <IconRailSeparator /> : null}
          <IconRailItem
            id={`${id}-create`}
            variant="action"
            label={t("nav.newTenant")}
            icon={<PlusIcon className="size-5" />}
            onClick={onCreateTenant}
          />
        </IconRail>
      </div>
      <div className="min-w-0 flex-1">
        <Sidebar
          label={t("nav.workspace")}
          header={
            <div className="min-w-0 truncate px-2 font-semibold" title={tenant?.name}>
              {tenant?.name ?? "VRT"}
            </div>
          }
          footer={
            <UserPanel
              name={name}
              description={`@${me.username}`}
              cardLabel={t("nav.accountMenu", { name })}
              items={[
                {
                  value: "tokens",
                  label: t("nav.apiTokens"),
                  href: router.buildLocation({ to: "/settings/tokens" }).publicHref,
                  icon: <KeyIcon className="size-4" />,
                },
                // サービス共有 runner の管理はサービス管理者にだけ見せる。
                ...(me.is_service_admin
                  ? [
                      {
                        value: "runners",
                        label: t("nav.runners"),
                        href: router.buildLocation({ to: "/settings/runners" }).publicHref,
                        icon: <ServerIcon className="size-4" />,
                      },
                    ]
                  : []),
                {
                  value: "language",
                  label: t("nav.language"),
                  href: router.buildLocation({ to: "/settings/language" }).publicHref,
                  icon: <LanguagesIcon className="size-4" />,
                },
                {
                  value: "logout",
                  label: t("nav.signOut"),
                  disabled: logout.isPending,
                  destructive: true,
                  icon: <LogOutIcon className="size-4" />,
                },
              ]}
              onSelect={(value) => {
                if (value === "logout") logout.mutate({});
              }}
            />
          }
        >
          {overviewHref && settingsHref && tenant ? (
            <>
              <SidebarLink
                href={overviewHref}
                label={t("nav.tenantOverview")}
                current={isCurrent(overviewHref)}
                icon={<HouseIcon className="size-4" />}
              />
              <SidebarLink
                href={settingsHref}
                label={t("tenant.settings")}
                current={isCurrent(settingsHref)}
                icon={<SettingsIcon className="size-4" />}
              />
              <div className="mt-4 px-2 pb-1 text-xs font-medium text-muted-foreground">
                {t("nav.projects")}
              </div>
              {projects.data?.map((project) => (
                <SidebarLink
                  key={project.id}
                  href={
                    router.buildLocation({
                      to: "/t/$tenantSlug/p/$projectSlug",
                      params: { tenantSlug: tenant.slug, projectSlug: project.slug },
                    }).publicHref
                  }
                  label={project.name}
                  current={project.slug === projectSlug}
                  icon={<FolderIcon className="size-4" />}
                />
              ))}
              {projects.isError ? (
                <p className="px-2 text-xs text-muted-foreground">{t("nav.projectsUnavailable")}</p>
              ) : projects.isPending || !projects.data.length ? (
                <p className="px-2 text-xs text-muted-foreground">
                  {t(projects.isPending ? "tenant.loadingProjects" : "tenant.noProjects")}
                </p>
              ) : null}
            </>
          ) : (
            <p className="px-2 text-xs text-muted-foreground">
              {tenants.isError
                ? t("nav.tenantsUnavailable")
                : tenants.isPending
                  ? t("common.loading")
                  : t(tenants.data.length ? "nav.selectTenant" : "nav.noTenants")}
            </p>
          )}
        </Sidebar>
      </div>
    </div>
  );
}
