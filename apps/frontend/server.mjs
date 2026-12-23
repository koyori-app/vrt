/**
 * Production entry (`pnpm start`).
 *
 * `vite build` emits a portable web-fetch handler at `dist/server/server.js`
 * plus static client assets in `dist/client`; this version of TanStack Start
 * ships no hosting preset that turns those into a listening Node process, so we
 * do it here with srvx (the same Node<->fetch adapter Start uses internally).
 *
 * Static files are tried first, everything else — including the `/api/*`
 * catch-all proxy in `src/routes/api.$.ts` — falls through to the SSR handler.
 */
import { realpathSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { serve } from "srvx";
import { staticMiddleware } from "srvx/static";

export function createFrontendServer({
  fetch,
  dir = "./dist/client",
  port = Number(process.env.PORT ?? 3000),
  hostname = process.env.HOST ?? "0.0.0.0",
  ...options
}) {
  return serve({
    port,
    hostname,
    middleware: [staticMiddleware({ dir })],
    fetch,
    ...options,
  });
}

function isMain() {
  if (!process.argv[1]) return false;
  try {
    return realpathSync(resolve(process.argv[1])) === realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return false;
  }
}

if (isMain()) {
  const { default: ssr } = await import("./dist/server/server.js");
  const server = createFrontendServer({ fetch: (request) => ssr.fetch(request) });
  await server.ready();
  console.log(`frontend listening on ${server.url}`);
}
