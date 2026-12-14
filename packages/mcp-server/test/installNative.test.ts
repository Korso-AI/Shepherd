import { afterEach, expect, it, vi } from "vitest";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { installNative, configuredClients } from "../src/installNative.js";

afterEach(() => {
  vi.unstubAllGlobals();
});

it("only migrates clients that have Shepherd configured", async () => {
  const home = await mkdtemp(join(tmpdir(), "existing-"));
  try {
    expect(await configuredClients(home)).toEqual([]);
    await mkdir(join(home, ".codex"));
    await mkdir(join(home, ".cursor"));
    await writeFile(
      join(home, ".codex/config.toml"),
      '[mcp_servers.shepherd]\ncommand="npx"\n',
    );
    await writeFile(
      join(home, ".cursor/mcp.json"),
      JSON.stringify({ mcpServers: { other: { command: "node" } } }),
    );
    await writeFile(
      join(home, ".claude.json"),
      JSON.stringify({ mcpServers: { shepherd: { command: "npx" } } }),
    );
    expect(await configuredClients(home)).toEqual(["codex", "claude"]);
    await writeFile(join(home, ".claude.json"), "{");
    await expect(configuredClients(home)).rejects.toThrow(/claude/);
  } finally {
    await rm(home, { recursive: true, force: true });
  }
});

it("rejects unknown options and paths before downloading", async () => {
  const fetch = vi.fn();
  vi.stubGlobal("fetch", fetch);
  for (const args of [
    ["mcp"],
    ["--restore", "../other"],
    ["codex", "--help"],
  ]) {
    await expect(installNative(args)).rejects.toThrow(/Usage/);
  }
  expect(fetch).not.toHaveBeenCalled();
});

it("stops on a missing asset or a forged release", async () => {
  const fetch = vi
    .fn()
    .mockResolvedValueOnce(new Response("missing", { status: 404 }))
    .mockImplementation(() => Promise.resolve(new Response("{}")));
  vi.stubGlobal("fetch", fetch);
  await expect(installNative(["codex"])).rejects.toThrow(/404/);
  await expect(installNative(["codex"])).rejects.toThrow(/verification/);
});
