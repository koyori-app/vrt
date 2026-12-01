/**
 * 外部 runner の起動コマンド。
 *
 * `--stop-timeout 3600` は、停止時に進行中のビルドを完走させるため
 * （1 ビルドの上限 `RENDER_BUILD_TIMEOUT_SECS` 既定 1800 秒より長くする）。
 */
export function runnerCommands(apiUrl: string, token: string) {
  return {
    docker: [
      "docker run -d --name vrt-runner --restart unless-stopped --stop-timeout 3600 \\",
      `  -e VRT_URL=${apiUrl} \\`,
      `  -e VRT_RUNNER_TOKEN=${token} \\`,
      "  -e CHROMIUM_PATH=/usr/bin/chromium \\",
      "  vrt-backend:prod /app/vrt-runner",
    ].join("\n"),
    binary: `VRT_URL=${apiUrl} VRT_RUNNER_TOKEN=${token} CHROMIUM_PATH=/usr/bin/chromium ./vrt-runner`,
  };
}
