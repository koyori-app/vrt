import { Button, Drawer } from "@koyori-app/ui-react";
import { createFileRoute, Outlet, redirect, useParams } from "@tanstack/react-router";
import { MenuIcon, XIcon } from "lucide-react";
import { useState } from "react";

import { useTranslation } from "react-i18next";

import { CreateTenantDialog } from "@/components/create-tenant-dialog";
import { AppNavigation } from "@/components/app-navigation";
import { meQueryOptions, useTenants } from "@/lib/queries";

/**
 * Auth guard for every signed-in screen.
 *
 * `beforeLoad` runs on the server during SSR, where `src/lib/api.ts` forwards
 * the incoming request's `Cookie` header to the backend, so the session is
 * visible on the very first render — no auth flash. Any failure (401 from the
 * backend, or a transport error) sends the visitor to `/login` with the
 * original path so the OAuth round trip can come back to it.
 */
export const Route = createFileRoute("/_authed")({
  beforeLoad: async ({ context, location }) => {
    try {
      const me = await context.queryClient.ensureQueryData(meQueryOptions());
      return { me };
    } catch {
      throw redirect({ to: "/login", search: { redirect_to: location.href } });
    }
  },
  component: AuthedLayout,
});

function AuthedLayout() {
  const { t } = useTranslation();
  const { me } = Route.useRouteContext();
  const { tenantSlug, projectSlug } = useParams({ strict: false });
  const tenants = useTenants();
  const tenant = tenants.data?.find((item) => item.slug === tenantSlug);
  const [createTenantOpen, setCreateTenantOpen] = useState(false);
  const [drawerOpen, setDrawerOpen] = useState(false);

  return (
    <div className="min-h-dvh md:flex">
      <div className="sticky top-0 hidden h-dvh w-76 shrink-0 self-start border-r border-border md:block">
        <AppNavigation
          me={me}
          tenant={tenant}
          projectSlug={projectSlug}
          onCreateTenant={() => setCreateTenantOpen(true)}
        />
      </div>
      <div className="min-w-0 flex-1">
        <header className="sticky top-0 z-30 flex items-center gap-2 border-b border-border bg-background px-3 py-2 md:hidden">
          <Button
            variant="ghost"
            ariaLabel={t("nav.openNavigation")}
            ariaHasPopup="dialog"
            icon={<MenuIcon className="size-5" />}
            onClick={() => setDrawerOpen(true)}
          />
          <span className="truncate text-sm font-semibold">{tenant?.name ?? "VRT"}</span>
        </header>
        <main className="mx-auto max-w-7xl px-4 py-6">
          <Outlet />
        </main>
      </div>
      <div className="md:hidden [--koyori-drawer-width:320px]">
        <Drawer open={drawerOpen} label={t("nav.workspace")} onClose={() => setDrawerOpen(false)}>
          <div className="flex h-full flex-col">
            <div className="flex justify-end border-b border-border px-2 py-1">
              <Button
                variant="ghost"
                ariaLabel={t("common.close")}
                icon={<XIcon className="size-5" />}
                onClick={() => setDrawerOpen(false)}
              />
            </div>
            <div className="min-h-0 flex-1">
              <AppNavigation
                me={me}
                tenant={tenant}
                projectSlug={projectSlug}
                onNavigate={() => setDrawerOpen(false)}
                onCreateTenant={() => {
                  setDrawerOpen(false);
                  setCreateTenantOpen(true);
                }}
              />
            </div>
          </div>
        </Drawer>
      </div>
      <CreateTenantDialog open={createTenantOpen} onOpenChange={setCreateTenantOpen} />
    </div>
  );
}
