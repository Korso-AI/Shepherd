import { spawn, execFile } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { availableParallelism, release, tmpdir } from "node:os";
import {
  readFile,
  mkdir,
  mkdtemp,
  realpath,
  rm,
  writeFile,
} from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { z } from "zod";
import { openSampler } from "./sampler.js";
import {
  fixtureHub,
  legacyVersion,
  npxCommand,
  prepare,
  type Command,
} from "./benchmarkFixture.js";
import {
  daemonPids,
  collect,
  macOS,
  memoryMetric,
  processInventory,
  closePeers,
  captureFamilies,
  type ProcessRow,
} from "./collectors.js";
import { fixtureEnvironment, readFrame, toolResult } from "./peer.js";

const run = promisify(execFile);
const sizes = [1, 8, 32, 64];
const heartbeatMs = 60_000;
// On Windows even a smoke run must outlast the 10s and 15s ancestry probes.
const quickWarmupMs = process.platform === "win32" ? 28000 : 3000;
const intervalMs = 1000;
const windowMs = 300_000;
const waveSize = 4;
const mib = 1024 ** 2;
const windows = process.platform === "win32";
// The published client starts a process ancestry probe at every launch. With
// no WMIC on windows-2025 each probe is a PowerShell CIM query bounded at 15s,
// and the next wave launches long before they finish. On the 4-vCPU hosted
// runner up to 20 overlap. Across 443 benchmark launches there, initialize
// took a median of 6.0s, a p90 of 10.1s and at most 15.5s, six of them past
// the 15s frame timeout. Allow three times that tail for the handshake only.
// Every other request keeps 15s, and a hung client still fails.
const initializeTimeoutMs = windows ? 45_000 : 15_000;

/** Compare a completed sample with its one-based scheduled tick. */
export function onSchedule(index: number, elapsedMs: number) {
  return Math.abs(elapsedMs - index * intervalMs) <= intervalMs;
}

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

/** Launch a disposable stdio MCP client and check initialization and discovery. */
export function launch(
  command: Command,
  cwd: string,
  env: NodeJS.ProcessEnv,
  label: string,
) {
  const child = spawn(command.file, command.args, {
    cwd,
    env,
    windowsHide: true,
  });
  const lines = createInterface({ input: child.stdout })[
    Symbol.asyncIterator
  ]();
  const closed = new Promise<void>((done) => child.once("close", () => done()));
  // Error codes such as EPIPE carry no client output.
  let pipeError: string | undefined;
  const failPipe = (source: string) => (error: NodeJS.ErrnoException) => {
    pipeError ??= `${source} ${error.code ?? "error"}`;
    child.stdout.destroy();
  };
  child.on("error", failPipe("spawn"));
  child.stdin.on("error", failPipe("stdin"));
  child.stderr.resume();
  const send = (message: object) =>
    child.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
  async function request(
    id: number,
    method: string,
    params?: object,
    timeoutMs?: number,
  ): Promise<unknown> {
    const sent = performance.now();
    send({ id, method, params });
    const schema = z.object({
      id: z.number().optional(),
      result: z.unknown().optional(),
      error: z.unknown().optional(),
    });
    for (;;) {
      let next: unknown;
      try {
        next = await readFrame(
          lines,
          `Benchmark MCP client ${label} ${method}`,
          timeoutMs,
        );
      } catch (error) {
        throw await requestFailure(error, sent);
      }
      const frame = schema.parse(next);
      if (frame.id !== id) continue;
      if (frame.error !== undefined || frame.result === undefined)
        throw new Error("MCP request failed: " + method);
      return frame.result;
    }
  }
  // Name the wait and the child's state, never its output or stderr.
  async function requestFailure(error: unknown, sent: number) {
    const waitedMs = Math.round(performance.now() - sent);
    const timeout = new AbortController();
    await Promise.race([
      closed,
      delay(1000, undefined, { signal: timeout.signal }).catch(() => {}),
    ]);
    timeout.abort();
    const state = [
      child.exitCode !== null
        ? "exit code " + child.exitCode
        : child.signalCode !== null
          ? "signal " + child.signalCode
          : "still running",
      ...(pipeError ? [pipeError] : []),
    ].join(", ");
    const reason = error instanceof Error ? error.message : "request failed";
    return new Error(`${reason} after ${waitedMs} ms (${state})`);
  }
  return {
    pid: child.pid,
    get activePid() {
      return child.exitCode === null && child.signalCode === null
        ? child.pid
        : undefined;
    },
    request,
    async initialize(expectedVersion: string | undefined) {
      const info = z
        .object({ serverInfo: z.object({ version: z.string() }) })
        .parse(
          await request(
            1,
            "initialize",
            {
              protocolVersion: "2025-03-26",
              capabilities: {},
              clientInfo: { name: "shepherd-memory", version: "1.0.0" },
            },
            initializeTimeoutMs,
          ),
        );
      if (
        expectedVersion !== undefined &&
        info.serverInfo.version !== expectedVersion
      )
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
          // The published Windows launcher can still be waiting for its
          // bounded WMIC and PowerShell ancestry probes (10s and 15s).
          delay(windows ? 30000 : 4000, undefined, {
            signal: timeout.signal,
          }).then(() => {
            throw new Error("MCP launcher did not exit after stdin closed");
          }),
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
  /** The legacy npm cache of each slot of a wave (see prepare). */
  caches?: string[];
  cwd: string;
  env: NodeJS.ProcessEnv;
  hub: Awaited<ReturnType<typeof fixtureHub>>;
  quick: boolean;
};

/** A launch's environment, reading the npm cache of its slot in a wave. */
function launchEnv(run: Run, slot: number, extra: NodeJS.ProcessEnv = {}) {
  return {
    ...run.env,
    ...extra,
    ...(run.caches ? { npm_config_cache: run.caches[slot] } : {}),
  };
}

async function collectRun(run: Run, peers: number[], families: ProcessRow[][]) {
  const count = peers.length;
  const samples: number[][] = [];
  const expected = [
    ...new Map(families.flat().map((row) => [row.pid, row])).values(),
  ];
  if (run.nativePath) {
    const rows = await processInventory();
    const detached = await daemonPids(run.nativePath, rows);
    if (detached.length !== 1) throw new Error("Expected one benchmark daemon");
    if (!expected.some((row) => row.pid === detached[0]))
      expected.push(rows.find((row) => row.pid === detached[0])!);
    // Windows may allocate a console host for each relay. Include its
    // footprint while refusing Node, npm and shell wrappers.
    const required = new Set([...peers, ...detached]);
    if (
      expected.some(
        (row) =>
          !required.has(row.pid) &&
          !(
            windows &&
            row.executable?.toLowerCase() ===
              join(
                process.env.SystemRoot!,
                "System32",
                "conhost.exe",
              ).toLowerCase()
          ),
      )
    )
      throw new Error("Persistent native wrappers detected");
  }
  // Keep helpers that span one sampling boundary transient on a full run.
  const sampler = openSampler(
    run.nativePath ? "native" : "legacy",
    run.quick ? 2 : 5,
  );
  const offsetsMs: number[] = [];
  const transientCounts: number[] = [];
  // Region walks can take many seconds on virtualized Macs. Keep their
  // own evidence alongside the one-second kernel footprint measurements.
  const sweeps: Promise<number[]>[] = [];
  try {
    let initial = await sampler.read(expected);
    let start = performance.now();
    let restarted = false;
    let missedWindows = 0;
    let cpuMs = 0;
    for (
      let index = 1;
      index <= (run.quick ? 2 : windowMs / intervalMs);
      index++
    ) {
      await delay(Math.max(0, start + index * intervalMs - performance.now()));
      if (!run.hub.connected(count, run.quick ? 0 : 2))
        throw new Error("Fixture hub lost an active MCP session");
      const sample = await sampler.read(expected);
      // Every baseline sample and CPU delta must cover the same processes.
      // Restart once with the promoted identities, fail on further instability.
      const elapsedMs = performance.now() - start;
      const changed = sample.bytes.length !== initial.bytes.length;
      const missed = !run.quick && !onSchedule(index, elapsedMs);
      if (changed || missed) {
        if (changed && restarted)
          throw new Error("Unstable benchmark process tree");
        if (changed) restarted = true;
        if (missed) {
          if (++missedWindows > 2)
            throw new Error("Repeated sampling deadline misses");
          console.warn(
            "Missed sample deadline. Restarting the full five-minute window.",
          );
        }
        await Promise.all(sweeps);
        sweeps.length = 0;
        initial = sample;
        start = performance.now();
        samples.length = offsetsMs.length = transientCounts.length = 0;
        index = 0;
        continue;
      }
      offsetsMs.push(elapsedMs);
      if (macOS && (index - 1) % 60 === 0) {
        const rows = sample.identities;
        const sweep = collect(
          rows.map((row) => row.pid),
          rows,
        );
        // Attach a handler immediately. The awaited original must still pass.
        void sweep.catch(() => {});
        sweeps.push(sweep);
      }
      samples.push(sample.bytes);
      transientCounts.push(sample.transients);
      cpuMs = sample.cpuMs - initial.cpuMs;
    }
    return {
      ...summarize(samples),
      ...(macOS ? { privateSamples: await Promise.all(sweeps) } : {}),
      cpuMs,
      offsetsMs,
      transientCounts,
      processCounts: samples.map((s) => s.length),
      samples,
    };
  } finally {
    sampler.close();
    await Promise.allSettled(sweeps);
  }
}

async function bursts(fixture: Run, peers: ReturnType<typeof launch>[]) {
  const group = peers.slice(0, waveSize);
  const latencyMs = await Promise.all(
    peers.map(async (peer) => {
      const start = performance.now();
      await peer.request(3, "tools/list");
      return performance.now() - start;
    }),
  );
  const path = join(fixture.cwd, "burst.txt");
  await writeFile(path, "fixture");
  const before = fixture.hub.reports();
  const start = performance.now();
  try {
    await Promise.all(
      group.map(async (peer) => {
        const result = toolResult.parse(
          await peer.request(4, "tools/call", { name: "sync", arguments: {} }),
        );
        if (result.isError) throw new Error("Git sync call failed");
      }),
    );
  } finally {
    await rm(path);
  }
  const gitBurstMs = performance.now() - start;
  const gitReports = fixture.hub.reports() - before;
  if (gitReports !== group.length)
    throw new Error("Missing Git change reports");
  const hook = fixture.nativePath
    ? { file: fixture.nativePath, args: ["inbox-hook", "codex"] }
    : npxCommand(["shepherd-inbox-hook", "codex"]);
  const hookStart = performance.now();
  await Promise.all(
    group.map((_, slot) => {
      const task = run(hook.file, hook.args, {
        cwd: fixture.cwd,
        env: launchEnv(fixture, slot),
        windowsHide: true,
        timeout: 30000,
      });
      task.child.stdin!.end(
        JSON.stringify({ cwd: fixture.cwd, hook_event_name: "PreToolUse" }),
      );
      return task;
    }),
  );
  return {
    latencyMs,
    burstSize: group.length,
    gitBurstMs,
    gitReports,
    hookBurstMs: performance.now() - hookStart,
  };
}

async function churn(run: Run) {
  const churnMs: number[] = [];
  for (let i = 0; i < 3; i++) {
    const start = performance.now();
    const peer = launch(
      run.command,
      run.cwd,
      launchEnv(run, 0, { HUMAN: "churn-" + i }),
      "churn " + i,
    );
    try {
      await peer.initialize(run.nativePath ? undefined : legacyVersion);
    } finally {
      await peer.close();
    }
    churnMs.push(performance.now() - start);
  }
  return churnMs;
}

async function measureSize(run: Run, count: number) {
  const peers: ReturnType<typeof launch>[] = [];
  const observed = new Map<number, ProcessRow>();
  try {
    let startupPauseMs = 0;
    const launchStart = performance.now();
    for (let start = 0; start < count; start += waveSize) {
      if (count === 64 && start === 32) {
        const pauseStart = performance.now();
        await delay(50_000);
        startupPauseMs = performance.now() - pauseStart;
      }
      const wave = Array.from(
        { length: Math.min(waveSize, count - start) },
        (_, offset) =>
          launch(
            run.command,
            run.cwd,
            launchEnv(run, offset, {
              HUMAN: "memory-peer-" + (start + offset),
            }),
            `peer ${start + offset} of ${count}`,
          ),
      );
      peers.push(...wave);
      await Promise.all(
        wave.map((peer) =>
          peer.initialize(run.nativePath ? undefined : legacyVersion),
        ),
      );
    }
    await until(
      () => run.hub.connected(count, 0),
      "Clients did not all connect to the fixture hub",
    );
    const startupMs = performance.now() - launchStart - startupPauseMs;
    const active = await bursts(run, peers);
    await delay(quickWarmupMs);
    const pids = peers.map(({ pid }) => {
      if (!pid) throw new Error("Benchmark launcher has no PID");
      return pid;
    });
    // Pin after warmup, between heartbeats, so startup helpers do not
    // become required members of the idle family.
    if (!run.quick) {
      await delay(2 * heartbeatMs);
      await until(
        () => run.hub.connected(count, 2),
        "Clients did not complete two heartbeat intervals",
        heartbeatMs,
      );
    }
    if (peers.some((peer) => peer.activePid === undefined))
      throw new Error("Launcher exited during warmup");
    const families = await captureFamilies(pids, run.nativePath ? 1 : 2);
    for (const row of families.flat()) observed.set(row.pid, row);
    const idle = await collectRun(run, pids, families);
    await Promise.all(peers.splice(0).map((peer) => peer.close()));
    // Let the same token replenish after a capacity run and its leave burst.
    if (count >= 32) await delay(12000);
    return {
      agents: count,
      startupMs,
      startupPauseMs,
      ...active,
      ...idle,
      churnMs: await churn(run),
    };
  } finally {
    await closePeers(peers, observed, run.nativePath);
  }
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
    const launcher = await prepare(kind, root, cwd, env, waveSize);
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
      windowMs: quick ? 2000 : windowMs,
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
