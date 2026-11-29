import { useRouter } from "@tanstack/react-router";
import type { MouseEvent } from "react";

/** Route shared UI anchors through TanStack Router on a plain click. */
export function useClientLinkClick(onNavigate?: () => void) {
  const router = useRouter();

  return (event: MouseEvent<HTMLElement>) => {
    if (
      event.defaultPrevented ||
      event.button !== 0 ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey ||
      !(event.target instanceof Element)
    ) {
      return;
    }

    const link = event.target.closest<HTMLAnchorElement>("a[href]");
    const href = link?.getAttribute("href");
    if (
      !link ||
      !event.currentTarget.contains(link) ||
      !href?.startsWith("/") ||
      href.startsWith("//") ||
      link.origin !== window.location.origin ||
      (link.target && link.target !== "_self") ||
      link.hasAttribute("download")
    ) {
      return;
    }

    event.preventDefault();
    onNavigate?.();
    void router.navigate({ href });
  };
}
