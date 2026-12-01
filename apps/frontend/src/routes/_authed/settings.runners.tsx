import { createFileRoute, redirect } from "@tanstack/react-router";

import { RunnersSection } from "@/components/runners-section";

export const Route = createFileRoute("/_authed/settings/runners")({
  // サービス共有 runner は ADMIN_USERNAMES のサービス管理者だけが扱える。
  // API も 403 を返すが、開けない画面へは入れない。
  beforeLoad: ({ context }) => {
    if (!context.me.is_service_admin) {
      throw redirect({ to: "/" });
    }
  },
  component: ServiceRunnersPage,
});

function ServiceRunnersPage() {
  return (
    <div className="space-y-6">
      <RunnersSection scope={{ kind: "service" }} canManage />
    </div>
  );
}
