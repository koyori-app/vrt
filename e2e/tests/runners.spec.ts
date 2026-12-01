/**
 * 外部 runner を画面から追加・確認・失効する流れ。
 *
 * runner の撮影そのものは backend の統合テストが見る。ここで確かめるのは、
 * 画面で発行した `rnr_` トークンがそのまま runner プロトコルで使え、登録すると
 * 画面がオンラインになり、失効すると即座に 401 になることと、サービス共有 runner の
 * 画面がサービス管理者（ADMIN_USERNAMES）にしか開かないことである。
 */
import { expect, test, type Page } from "@playwright/test";

import { API_URL, BASE_URL } from "../env";
import { testLogin, unique } from "../global-setup";

async function registerRunner(page: Page, token: string) {
  return page.request.post(`${API_URL}/v1/runner/register`, {
    headers: { Authorization: `Bearer ${token}` },
  });
}

/** 追加ダイアログで runner を作り、一度だけ表示されるトークンを返す。 */
async function addRunner(page: Page, name: string): Promise<string> {
  await page.getByRole("button", { name: "Add runner" }).click();
  const dialog = page.getByRole("dialog");
  await dialog.locator("#runner-name").fill(name);
  await dialog.getByRole("button", { name: "Add runner" }).click();
  await expect(dialog.getByRole("heading", { name: "Start the runner" })).toBeVisible();

  const command = await dialog.locator("pre").first().innerText();
  expect(command).toContain("--stop-timeout 3600");
  expect(command).toContain(`VRT_URL=${BASE_URL}/api`);
  const token = command.match(/rnr_[A-Za-z0-9_-]+/)?.[0];
  expect(token, command).toBeTruthy();
  await dialog.getByRole("button", { name: "Done" }).click();
  return token!;
}

/** 登録でオンラインになり、失効で切断される。 */
async function registerThenRevoke(page: Page, name: string, token: string) {
  const registered = await registerRunner(page, token);
  expect(registered.status(), await registered.text()).toBe(200);

  await page.reload();
  const row = page.getByRole("row", { name: new RegExp(name) }).first();
  await expect(row.getByText("Online")).toBeVisible();

  page.once("dialog", (dialog) => void dialog.accept());
  await row.getByRole("button", { name: "Revoke" }).click();
  await expect(page.getByText("Runner revoked")).toBeVisible();
  await expect(page.getByText("Revoked runners")).toBeVisible();

  const rejected = await registerRunner(page, token);
  expect(rejected.status()).toBe(401);
}

test("tenant admins add, watch and revoke a tenant runner", async ({ page }) => {
  await testLogin(page, unique("e2e-runner"));

  // サービス管理者でないユーザーは共有 runner の画面に入れない。
  await page.goto("/settings/runners");
  await expect(page).not.toHaveURL(/\/settings\/runners/);

  const tenantName = unique("Runner Co");
  const tenantSlug = tenantName.toLowerCase().replaceAll(" ", "-");
  const created = await page.request.post("/api/v1/tenants", {
    data: { name: tenantName, slug: tenantSlug },
  });
  expect(created.status(), await created.text()).toBe(201);

  await page.goto(`/t/${tenantSlug}/settings`);
  await expect(page.getByText("Runners", { exact: true })).toBeVisible();
  const token = await addRunner(page, "tenant-builder");
  await registerThenRevoke(page, "tenant-builder", token);
});

test("service admins manage shared runners from the account menu", async ({ page }) => {
  await testLogin(page, "e2e-service-admin");
  await page.goto("/");

  // アカウントメニューのボタンは表示名と `@username` で名付けられる。
  await page.getByRole("button", { name: /@e2e-service-admin/ }).click();
  await page
    .getByRole("dialog", { name: /Account menu for/ })
    .getByRole("link", { name: "Shared runners" })
    .click();
  await expect(page).toHaveURL(/\/settings\/runners$/);
  await expect(page.getByRole("main").getByText("Shared runners", { exact: true })).toBeVisible();

  const name = unique("shared-builder");
  const token = await addRunner(page, name);
  await registerThenRevoke(page, name, token);
});
