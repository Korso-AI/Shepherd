import { z } from "zod";
import { execFileSync } from "node:child_process";
import { fixtureEnvironment } from "./peer.js";
import { expect, it } from "vitest";
import { launch } from "./measure.js";
import { PACKAGE_VERSION } from "../../packages/mcp-server/src/version.js";
import { closePeers } from "./collectors.js";
import { fixtureHub, type Command } from "./benchmarkFixture.js";
import { generateKeyPairSync, randomInt, randomUUID } from "node:crypto";
import {
  access,
  copyFile,
  mkdir,
  readFile,
  mkdtemp,
  writeFile,
  rm,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { basename, dirname, resolve, join, delimiter } from "node:path";
import {
  checkEvidence,
  releaseTarget,
  signArtifact,
  verifyArtifact,
} from "./artifacts.js";

it("rejects a substituted binary, version, target or signing identity", async () => {
  const dir = await mkdtemp(join(tmpdir(), "release-"));
  try {
    const keys = generateKeyPairSync("ed25519");
    const path = join(dir, "shepherd-0.1.0-linux-x64");
    await writeFile(path, "original");
    const signed = await signArtifact(
      path,
      "0.1.0",
      "linux-x64",
      keys.privateKey,
    );
    const trust = {
      publicKey: keys.publicKey,
      version: "0.1.0",
      target: "linux-x64" as const,
    };
    expect(await verifyArtifact(path, { ...trust, signed })).toBe(true);
    expect(
      await verifyArtifact(path, { ...trust, signed, version: "0.2.0" }),
    ).toBe(false);
    expect(
      await verifyArtifact(path, { ...trust, signed, target: "linux-arm64" }),
    ).toBe(false);
    expect(
      await verifyArtifact(path, {
        ...trust,
        signed,
        publicKey: generateKeyPairSync("ed25519").publicKey,
      }),
    ).toBe(false);
    const renamed = join(dir, "shepherd-0.2.0-linux-x64");
    await writeFile(renamed, "original");
    expect(
      await verifyArtifact(renamed, {
        ...trust,
        version: "0.2.0",
        signed: { ...signed, version: "0.2.0" },
      }),
    ).toBe(false);
    await writeFile(path, "substitution");
    expect(await verifyArtifact(path, { ...trust, signed })).toBe(false);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

it("holds a default switch on incomplete evidence, a Windows miss or insufficient reduction", () => {
  function report(kind: string, memory: number) {
    return {
      kind,
      os: "win32",
      arch: "x64",
      metric: "Windows WorkingSetPrivate",
      quick: false,
      intervalMs: 1000,
      windowMs: 300000,
      warmupMs: 123000,
      executableSha256: "fixture",
      cases: [1, 8, 32, 64].map((agents) => ({
        agents,
        medianMiB: memory,
        peakMiB: memory,
        samples: Array.from({ length: 300 }, () => [
          memory * 1048576,
          ...Array(agents * 2).fill(0),
        ]),
        transientCounts: Array(300).fill(0),
        startupMs: 25,
        cpuMs: 1,
        latencyMs: Array(agents).fill(1),
        gitReports: Math.min(agents, 4),
        gitBurstMs: 12,
        hookBurstMs: 4,
        churnMs: [1, 2, 3],
        offsetsMs: Array.from({ length: 300 }, (_, i) => 1000 * (i + 1)),
      })),
    };
  }
  const baseline = report("legacy", 200);
  const native = report("native", 90);
  expect(() =>
    checkEvidence(baseline, native, "win32-x64", "fixture"),
  ).not.toThrow();
  for (const candidate of [
    report("native", 100),
    { ...native, quick: true },
    { ...native, cases: native.cases.slice(1) },
  ])
    expect(() =>
      checkEvidence(baseline, candidate, "win32-x64", "fixture"),
    ).toThrow();
  expect(() =>
    checkEvidence(report("legacy", 150), native, "win32-x64", "fixture"),
  ).toThrow();
  expect(() => checkEvidence(baseline, native, "win32-x64", "other")).toThrow();

  for (const arch of ["x64", "arm64"]) {
    const mac = (kind: string, privateMiB: number) => {
      const r = report(kind, kind === "legacy" ? 200 : 90);
      return {
        ...r,
        os: "darwin",
        arch,
        metric: "macOS ri_phys_footprint",
        cases: r.cases.map((c) => ({
          ...c,
          privateSamples: c.samples
            .slice(0, 5)
            .map((row) => [privateMiB * 1048576, ...row.slice(1)]),
        })),
      };
    };
    const check = (candidate: unknown) =>
      checkEvidence(mac("legacy", 200), candidate, "darwin-" + arch, "fixture");
    expect(() => check(mac("native", 90))).not.toThrow();
    expect(() => check(mac("native", 110))).toThrow();
    const missing = mac("native", 90);
    missing.cases[0]!.privateSamples.pop();
    expect(() => check(missing)).toThrow();
  }
});

async function initialize(home: string, command: Command, nativePath?: string) {
  const token = randomUUID();
  const hub = await fixtureHub(token);
  const env = fixtureEnvironment(home);
  const pathKey = Object.keys(env).find((k) => k.toLowerCase() === "path")!;
  env[pathKey] = resolve("node_modules/.bin") + delimiter + env[pathKey];
  const peer = launch(
    command,
    home,
    {
      ...env,
      HUB_URL: hub.origin,
      TEAM_TOKEN: token,
      WORKSPACE: "memory",
      HUMAN: "smoke",
      SHEPHERD_GENERATION: String(randomInt(1, 65536)),
      SHEPHERD_NO_AUTO_HOOKS: "1",
    },
    "smoke",
  );
  try {
    await peer.initialize(nativePath ? undefined : PACKAGE_VERSION);
  } finally {
    hub.close();
    await closePeers([peer], new Map(), nativePath);
  }
}

it("installs directly, upgrades managed paths and restores exact previous settings", async () => {
  const binary =
    process.env.SHEPHERD_NATIVE_BIN ??
    resolve(
      "native/target/release",
      process.platform === "win32" ? "shepherd.exe" : "shepherd",
    );
  const home = await mkdtemp(join(tmpdir(), "release smoke é-"));
  try {
    const invoke = (...args: string[]) =>
      execFileSync(binary, ["install", ...args], {
        cwd: home,
        env: fixtureEnvironment(home),
        windowsHide: true,
        encoding: "utf8",
      });
    const file = join(home, ".cursor", "mcp.json");
    const first = invoke("cursor");
    const read = () => readFile(file, "utf8");
    const settings = z.object({
      mcpServers: z.object({
        shepherd: z.object({ command: z.string(), args: z.array(z.string()) }),
      }),
    });
    const current = settings.parse(JSON.parse(await read())).mcpServers
      .shepherd;
    expect(current.args).toEqual(["mcp"]);
    expect(
      (await readFile(current.command)).equals(await readFile(binary)),
    ).toBe(true);
    expect(invoke("cursor")).toContain("No changes");
    const previous = join(
      home,
      ".shepherd",
      "bin",
      "0.0.0-0123456789abcdef",
      basename(current.command),
    );
    await mkdir(dirname(previous), { recursive: true });
    await copyFile(binary, previous);
    const old = JSON.stringify({
      mcpServers: { shepherd: { command: previous, args: ["mcp"] } },
    });
    await writeFile(file, old);
    const upgraded = invoke("cursor");
    expect(
      settings.parse(JSON.parse(await read())).mcpServers.shepherd,
    ).toEqual(current);
    const restore = (output: string) =>
      invoke(
        "--restore",
        z.string().parse(/--restore (\S+)/.exec(output)?.[1]),
      );
    restore(upgraded);
    expect(await read()).toEqual(old);
    const restored = settings.parse(JSON.parse(await read())).mcpServers
      .shepherd;
    await initialize(
      home,
      { file: restored.command, args: restored.args },
      restored.command,
    );
    await writeFile(
      file,
      JSON.stringify({ mcpServers: { shepherd: { command: "shepherd-mcp" } } }),
    );
    const migration = invoke("cursor");
    expect(
      settings.parse(JSON.parse(await read())).mcpServers.shepherd,
    ).toEqual(current);
    restore(migration);
    expect(await read()).toContain("shepherd-mcp");
    expect(first).toContain("--restore");
  } finally {
    await rm(home, { recursive: true, force: true, maxRetries: 5 });
  }
}, 110000);

it("keeps both npm MCP aliases and the inbox hook", async () => {
  const pkg = JSON.parse(
    await readFile("packages/mcp-server/package.json", "utf8"),
  );
  expect(pkg.bin).toEqual({
    shepherd: "dist/index.js",
    "shepherd-mcp": "dist/index.js",
    "shepherd-inbox-hook": "dist/inboxHook.js",
  });
  const home = await mkdtemp(join(tmpdir(), "alias-"));
  const failures: unknown[] = [];
  try {
    for (const alias of ["shepherd", "shepherd-mcp"]) {
      const windows = process.platform === "win32";
      const file = resolve(
        "node_modules/.bin",
        alias + (windows ? ".cmd" : ""),
      );
      await access(file);
      await initialize(
        home,
        windows
          ? { file: "cmd.exe", args: ["/d", "/c", alias + ".cmd"] }
          : { file, args: [] },
      );
    }
  } catch (error) {
    failures.push(error);
  }
  try {
    await rm(home, { recursive: true, force: true, maxRetries: 5 });
  } catch (error) {
    failures.push(error);
  }
  if (failures.length)
    throw new AggregateError(failures, "npm alias check failed");
}, 90000);

it("recognizes all five release targets and directs unsupported systems to npm", () => {
  for (const target of [
    "linux-arm64",
    "linux-x64",
    "darwin-x64",
    "darwin-arm64",
    "win32-x64",
  ]) {
    expect(releaseTarget(target)).toEqual(target);
  }
  expect(() => releaseTarget("win32-arm64")).toThrow("npm shepherd-mcp");
});
