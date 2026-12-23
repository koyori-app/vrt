import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { createFrontendServer } from "./server.mjs";

const dirs = [];
afterEach(() => {
  for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function makeDist() {
  const dir = mkdtempSync(join(tmpdir(), "vrt-frontend-server-"));
  dirs.push(dir);
  mkdirSync(join(dir, "assets"));
  writeFileSync(join(dir, "assets/app.js"), "console.log('ok');\n");
  writeFileSync(join(dir, ".env"), "SECRET=1\n");
  return dir;
}

async function withServer(fetch, run) {
  const server = createFrontendServer({
    fetch,
    dir: makeDist(),
    port: 0,
    hostname: "127.0.0.1",
    silent: true,
    gracefulShutdown: false,
  });
  try {
    await server.ready();
    await run(server.url);
  } finally {
    await server.close(true);
  }
}

const ssrFallback = (request) =>
  new Response(JSON.stringify({ path: new URL(request.url).pathname }), {
    status: 200,
    headers: { "content-type": "application/json" },
  });

describe("createFrontendServer", () => {
  it("serves static files", async () => {
    await withServer(ssrFallback, async (url) => {
      const res = await fetch(new URL("/assets/app.js", url));
      expect(res.status).toBe(200);
      expect(res.headers.get("content-type")).toContain("text/javascript");
      expect(await res.text()).toBe("console.log('ok');\n");
    });
  });

  it("answers HEAD for static files with an empty body", async () => {
    await withServer(ssrFallback, async (url) => {
      const res = await fetch(new URL("/assets/app.js", url), { method: "HEAD" });
      expect(res.status).toBe(200);
      expect(await res.text()).toBe("");
    });
  });

  it("falls through to the fetch handler for SSR and API paths", async () => {
    await withServer(ssrFallback, async (url) => {
      for (const path of ["/", "/api/v1/health"]) {
        const res = await fetch(new URL(path, url));
        expect(res.status).toBe(200);
        expect(await res.json()).toEqual({ path });
      }
    });
  });

  it("does not serve dotfiles or non-canonical paths", async () => {
    await withServer(ssrFallback, async (url) => {
      for (const path of ["/.env", "/assets//app.js"]) {
        const res = await fetch(new URL(path, url));
        expect(res.status).toBe(200);
        expect(await res.json()).toEqual({ path });
      }
    });
  });
});
