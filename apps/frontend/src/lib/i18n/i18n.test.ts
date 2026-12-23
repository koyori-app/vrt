import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { I18nextProvider, Trans } from "react-i18next";
import { describe, expect, it } from "vitest";

import { createI18n } from "./index";

describe("createI18n", () => {
  it("renders the requested language", () => {
    expect(createI18n("ja").t("nav.signOut")).toBe("ログアウト");
    expect(createI18n("en").t("nav.signOut")).toBe("Sign out");
  });

  it("interpolates values", () => {
    expect(createI18n("ja").t("build.title", { number: 12 })).toBe("ビルド #12");
  });

  it("keeps instances independent so one request cannot change another's language", () => {
    const japanese = createI18n("ja");
    const english = createI18n("en");
    expect(japanese.t("common.cancel")).toBe("キャンセル");
    expect(english.t("common.cancel")).toBe("Cancel");
  });

  it("switches language on one instance without affecting another", async () => {
    const target = createI18n("en");
    const other = createI18n("en");
    await target.changeLanguage("ja");
    expect(target.t("nav.signOut")).toBe("ログアウト");
    expect(other.t("nav.signOut")).toBe("Sign out");
  });

  it("renders Trans with the code component in both languages", () => {
    const render = (language: "en" | "ja") =>
      renderToStaticMarkup(
        createElement(
          I18nextProvider,
          { i18n: createI18n(language) },
          createElement(Trans, {
            i18nKey: "ci.description",
            components: { code: createElement("code") },
          }),
        ),
      );
    for (const language of ["en", "ja"] as const) {
      const html = render(language);
      expect(html).toContain("<code>write:build</code>");
      expect(html).not.toContain("&lt;code&gt;");
      expect(html).not.toContain("ci.description");
    }
  });
});
