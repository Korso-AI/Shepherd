import { spawn, execFile } from "node:child_process";
import { createHash, randomUUID, randomInt } from "node:crypto";
import { createServer } from "node:http";
import { availableParallelism, release, tmpdir } from "node:os";
import {
  readFile,
  chmod,
  copyFile,
  mkdir,
  mkdtemp,
  realpath,
  rm,
  writeFile,
} from "node:fs/promises";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { z } from "zod";
import {
  collect,
  daemonPids,
  matchingProcesses,
  memoryMetric,
  processInventory,
  processFamily,
  closePeers,
  captureFamilies,
  type ProcessRow,
} from "./collectors.js";
import { fixtureEnvironment, readFrame } from "./peer.js";

const run = promisify(execFile);
const sizes = [1, 8, 32, 64];
const legacyVersion = "0.11.4";
const heartbeatMs = 60_000;
const quickWarmupMs = 3000;
const intervalMs = 5_000;
const windowMs = 300_000;
const waveSize = 4;
const mib = 1024 ** 2;
const windows = process.platform === "win32";

/** Return the median and peak combined private resident MiB. */
export function summarize(samples: number[][]): {
  medianMiB: number;
  peakMiB: number;
} {
  if (
    !samples.length ||
    samples.some(
      (sample) =>
        !sample.length ||
        sample.some((bytes) => !Number.isSafeInteger(bytes) || bytes < 0),
    )
  ) {
    throw new Error("Cannot summarize incomplete private memory samples");
  }
  const totals = samples
    .map((sample) => sample.reduce((sum, bytes) => sum + bytes, 0))
    .sort((left, right) => left - right);
  const left = totals[Math.floor((totals.length - 1) / 2)]!;
  const right = totals[Math.floor(totals.length / 2)]!;
  return { medianMiB: (left + right) / 2 / mib, peakMiB: totals.at(-1)! / mib };
}

const sessionBody = z.object({ sessionId: z.string().uuid() });

async function fixtureHub(credential: string) {
  const sessions = new Map<string, number>();
  let joins = 0;
  const server = createServer(async (request, response) => {
    response.setHeader("Content-Type", "application/json");
    const reply = (status: number, body: object) => {
      response.writeHead(status);
      response.end(JSON.stringify(body));
    };
    if (request.headers.authorization !== "Bearer " + credential)
      return reply(401, {});
    try {
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const body: unknown = JSON.parse(Buffer.concat(chunks).toString());
      if (request.url === "/join") {
        if (
          !z
            .object({
              workspace: z.literal("memory"),
              human: z.string().min(1),
            })
            .safeParse(body).success
        ) {
          return reply(400, {});
        }
        const sessionId = randomUUID();
        sessions.set(sessionId, 0);
        return reply(200, { agentName: "fixture-" + ++joins, sessionId });
      }
      const { sessionId } = sessionBody.parse(body);
      const beats = sessions.get(sessionId);
      if (beats === undefined) return reply(404, {});
      if (request.url === "/heartbeat") {
        sessions.set(sessionId, beats + 1);
        return reply(200, { ok: true, announcements: [] });
      }
      if (request.url === "/leave") {
        sessions.delete(sessionId);
        return reply(200, { ok: true });
      }
      return reply(404, {});
    } catch {
      return reply(400, {});
    }
  });
  await new Promise<void>((ready, fail) => {
    server.once("error", fail);
    server.listen(0, "127.0.0.1", ready);
  });
  const address = server.address();
  if (!address || typeof address === "string")
    throw new Error("Fixture hub has no port");
  return {
    origin: "http://127.0.0.1:" + address.port,
    connected(count: number, beats: number) {
      return (
        sessions.size === count &&
        [...sessions.values()].every((value) => value >= beats)
      );
    },
    close() {
      server.close();
      server.closeAllConnections();
    },
    reset() {
      sessions.clear();
    },
  };
}

type Command = { file: string; args: string[] };

function npxCommand(command: string[]): Command {
  const args = [
    "--yes",
    "--package=@korso/shepherd@" + legacyVersion,
    "--",
    ...command,
  ];
  return windows
    ? { file: "cmd.exe", args: ["/d", "/c", "npx.cmd", ...args] }
    : { file: "npx", args };
}

function launch(command: Command, cwd: string, env: NodeJS.ProcessEnv) {
  const child = spawn(command.file, command.args, {
    cwd,
    env,
    windowsHide: true,
  });
  const lines = createInterface({ input: child.stdout })[
    Symbol.asyncIterator
  ]();
  const closed = new Promise<void>((done) => child.once("close", () => done()));
  child.on("error", () => child.stdout.destroy());
  child.stdin.on("error", () => child.stdout.destroy());
  child.stderr.resume();
  const send = (message: object) =>
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  async function request(
    id: number,
    method: string,
    params?: object,
  ): Promise<unknown> {
    send({ id, method, params });
    const schema = z.object({
      id: z.number().optional(),
      result: z.unknown(),
      error: z.unknown(),
    });
    for (;;) {
      const frame = schema.parse(
        await readFrame(lines, "Benchmark MCP client"),
      );
      if (frame.id !== id) continue;
      if (frame.error !== undefined || frame.result === undefined)
        throw new Error("MCP request failed: " + method);
      return frame.result;
    }
  }
  return {
    pid: child.pid,
    get activePid() {
      return child.exitCode === null && child.signalCode === null
        ? child.pid
        : undefined;
    },
    async initialize(legacy: boolean) {
      const info = z
        .object({ serverInfo: z.object({ version: z.string() }) })
        .parse(
          await request(1, "initialize", {
            protocolVersion: "2025-03-26",
            capabilities: {},
            clientInfo: { name: "shepherd-memory", version: "1.0.0" },
          }),
        );
      if (legacy && info.serverInfo.version !== legacyVersion)
        throw new Error("Unexpected legacy launcher version");
      send({ method: "notifications/initialized" });
      await request(2, "tools/list");
    },
    async close() {
      child.stdin.end();
      const timeout = new AbortController();
      try {
        await Promise.race([
          closed,
          delay(4000, undefined, { signal: timeout.signal }),
        ]);
      } finally {
        timeout.abort();
        child.stdin.destroy();
        child.stdout.destroy();
        child.stderr.destroy();
        child.unref();
      }
    },
  };
}

async function until(
  check: () => boolean,
  message: string,
  timeoutMs = 30_000,
) {
  const deadline = performance.now() + timeoutMs;
  while (!check()) {
    if (performance.now() >= deadline) throw new Error(message);
    await delay(100);
  }
}

type Run = {
  command: Command;
  nativePath?: string;
  cwd: string;
  env: NodeJS.ProcessEnv;
  hub: Awaited<ReturnType<typeof fixtureHub>>;
  quick: boolean;
};

async function collectRun(
  run: Run,
  peers: number[],
  families: ProcessRow[][],
  observed: Map<number, ProcessRow>,
) {
  const count = peers.length;
  const samples: number[][] = [];
  const processCounts: number[] = [];
  let rejectedSamples = 0;
  const start = performance.now();
  const sampleCount = run.quick ? 2 : windowMs / intervalMs;
  const expected = families.flat();
  let daemon: ProcessRow | undefined;
  for (let index = 0; index < sampleCount; index++) {
    await delay(
      Math.max(
        0,
        start + index * (run.quick ? 1000 : intervalMs) - performance.now(),
      ),
    );
    if (!run.hub.connected(count, run.quick ? 0 : 2))
      throw new Error("Fixture hub lost an active MCP session");
    const rows = await processInventory();
    const detached = run.nativePath
      ? await daemonPids(run.nativePath, rows)
      : [];
    if (run.nativePath && detached.length !== 1)
      throw new Error("Expected one benchmark daemon");
    if (detached.length && !daemon) {
      daemon = rows.find(({ pid }) => pid === detached[0])!;
      expected.push(daemon);
    }
    const relayTargets = processFamily(rows, peers);
    const targets = detached.length
      ? processFamily(rows, [...peers, ...detached])
      : relayTargets;
    if (matchingProcesses(expected, targets).length !== expected.length)
      throw new Error(
        "The sample tree is missing an expected launcher, client or daemon identity",
      );
    for (const row of relayTargets) observed.set(row.pid, row);
    try {
      samples.push(
        await collect(
          targets.map(({ pid }) => pid),
          rows,
        ),
      );
      processCounts.push(targets.length);
    } catch (error) {
      if (run.quick) throw error;
      rejectedSamples++;
    }
  }
  if (samples.length < sampleCount * 0.9)
    throw new Error("Too many incomplete private memory samples");
  return { ...summarize(samples), rejectedSamples, processCounts, samples };
}

async function measureSize(run: Run, count: number) {
  const peers: ReturnType<typeof launch>[] = [];
  const observed = new Map<number, ProcessRow>();
  try {
    for (let start = 0; start < count; start += waveSize) {
      const wave = Array.from(
        { length: Math.min(waveSize, count - start) },
        (_, offset) =>
          launch(run.command, run.cwd, {
            ...run.env,
            HUMAN: "memory-peer-" + (start + offset),
          }),
      );
      peers.push(...wave);
      await Promise.all(wave.map((peer) => peer.initialize(!run.nativePath)));
    }
    await until(
      () => run.hub.connected(count, 0),
      "Clients did not all connect to the fixture hub",
    );
    await delay(quickWarmupMs);
    const pids = peers.map(({ pid }) => {
      if (!pid) throw new Error("Benchmark launcher has no PID");
      return pid;
    });
    const families = await captureFamilies(pids, run.nativePath ? 1 : 2);
    for (const row of families.flat()) observed.set(row.pid, row);
    if (!run.quick) {
      await delay(2 * heartbeatMs);
      await until(
        () => run.hub.connected(count, 2),
        "Clients did not complete two heartbeat intervals",
        heartbeatMs,
      );
    }
    return {
      agents: count,
      ...(await collectRun(run, pids, families, observed)),
    };
  } finally {
    await closePeers(peers, observed, run.nativePath);
  }
}

async function prepare(
  kind: "legacy" | "native",
  root: string,
  cwd: string,
  env: NodeJS.ProcessEnv,
) {
  await run("git", ["init", "-qb", "main"], { cwd, env });
  await writeFile(
    join(cwd, ".shepherd"),
    JSON.stringify({ workspace: "memory" }),
  );
  await run("git", ["add", ".shepherd"], { cwd, env });
  await run(
    "git",
    [
      "-c",
      "user.name=Fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "commit",
      "-qm",
      "memory fixture",
    ],
    { cwd, env },
  );
  await run("git", ["update-ref", "refs/remotes/origin/main", "HEAD"], {
    cwd,
    env,
  });
  if (kind === "native") {
    const binary = process.env.SHEPHERD_NATIVE_BIN;
    if (!binary || !isAbsolute(binary))
      throw new Error(
        "Set SHEPHERD_NATIVE_BIN to the absolute release executable path",
      );
    const nativePath = join(root, windows ? "shepherd.exe" : "shepherd");
    await copyFile(binary, nativePath);
    await chmod(nativePath, 0o700);
    env.SHEPHERD_GENERATION = String(randomInt(1, 65_536));
    return { command: { file: nativePath, args: ["mcp"] }, nativePath };
  }
  env.npm_config_cache = join(root, "npm-cache");
  env.npm_config_userconfig = join(root, "user-npmrc");
  env.npm_config_globalconfig = join(root, "global-npmrc");
  env.npm_config_registry = "https://registry.npmjs.org";
  const warm = npxCommand(["node", "--version"]);
  await run(warm.file, warm.args, {
    cwd,
    env,
    timeout: 180_000,
    windowsHide: true,
  });
  env.npm_config_offline = "true";
  return { command: npxCommand(["shepherd-mcp"]), nativePath: undefined };
}

async function main() {
  const [kind, ...args] = process.argv.slice(2);
  const quick = args.includes("--quick");
  const count = args.find((arg) => arg.startsWith("--count="));
  const selected = count ? Number(count.slice("--count=".length)) : undefined;
  if (
    (kind !== "legacy" && kind !== "native") ||
    (selected !== undefined && !sizes.includes(selected)) ||
    args.some((arg) => arg !== "--quick" && arg !== count)
  ) {
    throw new Error(
      "Usage: tsx tools/team/measure.ts <legacy|native> [--quick] [--count=1|8|32|64]",
    );
  }
  const temp = await realpath(tmpdir());
  const report = await mkdtemp(join(temp, "shepherd-memory-report-"));
  const root = await mkdtemp(join(temp, "shepherd-memory-"));
  const home = join(root, "home");
  const cwd = join(root, "repo");
  await Promise.all([mkdir(home), mkdir(cwd)]);
  const credential = randomUUID();
  const hub = await fixtureHub(credential);
  try {
    const env = {
      ...fixtureEnvironment(home),
      HUB_URL: hub.origin,
      TEAM_TOKEN: credential,
      BASE_BRANCH: "origin/main",
      SHEPHERD_NO_AUTO_HOOKS: "1",
      SHEPHERD_INBOX_DIR: join(home, "inbox"),
      PROGRAM: "team-memory",
    };
    const launcher = await prepare(kind, root, cwd, env);
    const cases: Awaited<ReturnType<typeof measureSize>>[] = [];
    const evidence = {
      kind,
      // Tie memory evidence to the exact executable tested, even across rebuilds.
      executableSha256: launcher.nativePath
        ? createHash("sha256")
            .update(await readFile(launcher.nativePath))
            .digest("hex")
        : undefined,
      quick,
      os: process.platform,
      osRelease: release(),
      arch: process.arch,
      availableParallelism: availableParallelism(),
      metric: memoryMetric(),
      node: process.version,
      legacyPackage:
        kind === "legacy" ? "@korso/shepherd@" + legacyVersion : undefined,
      warmupMs: quick ? quickWarmupMs : quickWarmupMs + 2 * heartbeatMs,
      windowMs: quick ? 1000 : windowMs,
      intervalMs: quick ? 1000 : intervalMs,
      waveSize,
      cases,
    };
    const file = join(report, kind + ".json");
    console.log("Benchmark report " + file);
    for (const count of selected === undefined
      ? quick
        ? [1]
        : sizes
      : [selected]) {
      const measurement = await measureSize(
        { ...launcher, cwd, env, hub, quick },
        count,
      );
      cases.push(measurement);
      // Keep collecting the entire matrix on a miss, but fail the release gate.
      if (
        kind === "native" &&
        windows &&
        !quick &&
        count === 32 &&
        measurement.medianMiB >= 100
      ) {
        console.error(
          "Windows median private memory at 32 agents reached or exceeded 100 MiB",
        );
        process.exitCode = 1;
      }
      await writeFile(file, JSON.stringify(evidence, null, 2) + "\n");
      console.log(
        `${count} agent(s)  median ${measurement.medianMiB.toFixed(2)} MiB  peak ${measurement.peakMiB.toFixed(2)} MiB`,
      );
      // Published clients can close stdio without posting /leave.
      // The process tree has exited, so retire its fixture sessions.
      hub.reset();
    }
  } finally {
    hub.close();
    const cleanup = await realpath(root);
    if (dirname(cleanup) === temp)
      await rm(cleanup, {
        recursive: true,
        force: true,
        maxRetries: 5,
        retryDelay: 100,
      });
  }
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  void main().catch((error: unknown) => {
    // execFile errors contain command/environment details irrelevant to evidence.
    console.error(
      error instanceof Error && !("cmd" in error)
        ? error.message
        : "Benchmark subprocess failed",
    );
    process.exitCode = 1;
  });
}
