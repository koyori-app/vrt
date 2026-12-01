import { describe, expect, it } from "vitest";

import { runnerCommands } from "./runners";

describe("runnerCommands", () => {
  it("starts the runner in HTTP mode with a stop timeout longer than a build", () => {
    const { docker, binary } = runnerCommands("https://vrt.example.com/api", "rnr_secret");
    for (const command of [docker, binary]) {
      expect(command).toContain("VRT_URL=https://vrt.example.com/api");
      expect(command).toContain("VRT_RUNNER_TOKEN=rnr_secret");
      // DB への直結は HTTP モードと併用できない（vrt-runner が起動を拒否する）。
      expect(command).not.toContain("DATABASE_URL");
    }
    expect(docker).toContain("--stop-timeout 3600");
    expect(docker).toContain("/app/vrt-runner");
  });
});
