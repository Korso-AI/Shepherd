import { openSampler } from "./sampler.js";
import { expect, it } from "vitest";
import {
  collect,
  captureFamilies,
  matchingProcesses,
  processFamily,
  processInventory,
  assertFixtureProcessesExited,
} from "./collectors.js";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { summarize, onSchedule, launch } from "./measure.js";

it("shared daemon counted once", () =>
  expect(summarize([[1048576, 1048576], [3145728], [4194304]])).toEqual({
    medianMiB: 3,
    peakMiB: 4,
  }));

it("sums equal readings from separate processes and averages the two middle totals", () => {
  expect(summarize([[1048576, 1048576], [4194304]])).toEqual({
    medianMiB: 3,
    peakMiB: 4,
  });
});

it("rejects missing readings instead of treating them as zero", () => {
  expect(() => summarize([[1048576], []])).toThrow("incomplete");
});

it("collects one private resident reading for a duplicated PID", async () => {
  const bytes = await collect([process.pid, process.pid]);
  expect(bytes).toHaveLength(1);
  expect(bytes[0]).toBeGreaterThan(0);
});

it("rejects a PID missing from the initial process inventory", async () => {
  await expect(collect([process.pid], [])).rejects.toThrow("Incomplete");
});

it("includes a detached daemon once and skips stale children of a reused PID", () => {
  const start = (second: number) => String(second);
  const rows = [
    { pid: 1, parent: 0, start: start(3) },
    { pid: 2, parent: 1, start: start(4) },
    { pid: 3, parent: 0, start: start(4) },
    { pid: 4, parent: 1, start: start(2) },
  ].map((row) => ({ ...row, command: null, executable: null }));
  expect(processFamily(rows, [1, 3, 3]).map(({ pid }) => pid)).toEqual([
    1, 2, 3,
  ]);
});

it("spots a missing child and same-PID replacement despite extra processes", () => {
  const expected = [
    { pid: 11, start: "1000001" },
    { pid: 12, start: "1000002" },
    { pid: 21, start: "1000003" },
  ];
  const current = [
    expected[0]!,
    { pid: 12, start: "1000004" },
    { pid: 30, start: "1000005" },
    { pid: 31, start: "1000006" },
  ];
  expect(matchingProcesses(expected, current)).toEqual([expected[0]]);
});

it("rejects a replacement between inventory and sampling", async () => {
  const rows = await processInventory();
  const row = rows.find(({ pid }) => pid === process.pid)!;
  const stale = { ...row, start: String(BigInt(row.start) - 1n) };
  await expect(collect([process.pid], [stale])).rejects.toThrow();
});

it("reports an exact surviving fixture identity and ignores a replaced PID", async () => {
  const child = spawn(process.execPath, ["-e", "process.stdin.resume()"], {
    stdio: ["pipe", "ignore", "ignore"],
  });
  const closed = once(child, "close");
  try {
    const inventory = await processInventory();
    const owned = inventory.find(({ pid }) => pid === child.pid)!;
    const current = inventory.find(({ pid }) => pid === process.pid)!;
    await expect(
      assertFixtureProcessesExited([
        owned,
        { ...current, start: String(BigInt(current.start) - 1n) },
      ]),
    ).rejects.toThrow(
      "Benchmark processes survived graceful shutdown: " + owned.pid,
    );
    expect(child.exitCode).toBeNull();
  } finally {
    child.stdin!.end();
    await closed;
  }
}, 20_000);

it("excludes a reparented process even when its identity is still in inventory", () => {
  const rows = [
    { pid: 1, parent: 0, start: "1" },
    { pid: 2, parent: 0, start: "2" },
  ].map((row) => ({ ...row, command: null, executable: null }));
  expect(matchingProcesses(rows, processFamily(rows, [1]))).toEqual([rows[0]]);
});

it("samples stable identities repeatedly with CPU and memory", async () => {
  const row = (await processInventory()).find((r) => r.pid === process.pid)!;
  const sampler = openSampler();
  try {
    const first = await sampler.read([row]);
    const helper = spawn(process.execPath, ["-e", "process.stdin.resume()"], {
      stdio: ["pipe", "ignore", "ignore"],
      windowsHide: true,
    });
    const closed = once(helper, "close");
    try {
      const during = await sampler.read([row]);
      expect(during.transients).toBeGreaterThanOrEqual(1);
      expect(during.bytes).toHaveLength(1);
    } finally {
      helper.stdin!.end();
      await closed;
    }
    const second = await sampler.read([row]);
    expect(first.bytes[0]).toBeGreaterThan(0);
    expect(second.cpuMs).toBeGreaterThanOrEqual(first.cpuMs);
    await expect(sampler.read([{ ...row, start: "0" }])).rejects.toThrow(
      "missing",
    );
  } finally {
    sampler.close();
  }
});

it("rejects a persistent late native wrapper and promotes its exact identity for the baseline", async () => {
  const root = spawn(
    process.execPath,
    [
      "-e",
      `
 const {spawn}=require("node:child_process");
 process.stdin.once("data",()=>{
 const child=spawn(process.execPath,["-e","process.stdin.resume()"]);
 child.once("exit",()=>process.stdout.write("done"));
 process.stdout.write("ready");
 process.stdin.once("data",()=>child.stdin.end());
 });
 process.stdin.on("end",()=>process.exit());
 `,
    ],
    { windowsHide: true },
  );
  const closed = once(root, "close");
  const native = openSampler("native", 2);
  const baseline = openSampler("legacy", 2);
  try {
    const family = (await captureFamilies([root.pid!], 1))[0]!;
    const ready = once(root.stdout, "data");
    root.stdin.write("start");
    await ready;
    await native.read(family);
    await expect(native.read(family)).rejects.toThrow(
      "Persistent native wrapper",
    );
    const first = await baseline.read(family);
    expect(first.bytes).toHaveLength(family.length);
    const second = await baseline.read(family);
    expect(second.bytes.length).toBeGreaterThan(family.length);
    expect(second.bytes[family.length]).toBeGreaterThan(0);
    expect(second.cpuMs).toBeGreaterThanOrEqual(first.cpuMs);
    const exited = once(root.stdout, "data");
    root.stdin.write("stop");
    await exited;
    await expect(baseline.read(family)).rejects.toThrow("missing");
  } finally {
    root.stdin.end();
    await closed;
    native.close();
    baseline.close();
  }
});

it("requires a complete sample inside the release timing tolerance", () => {
  expect(onSchedule(1, 1000)).toBe(true);
  expect(onSchedule(300, 301000)).toBe(true);
  expect(onSchedule(15, 16456)).toBe(false);
  expect(onSchedule(15, 13999)).toBe(false);
});

it("names the request, peer, wait and exit state of a failed client without its output", async () => {
  const client = (script: string) =>
    launch(
      { file: process.execPath, args: ["-e", script] },
      process.cwd(),
      process.env,
      "peer 7 of 8",
    );
  const crashed = client(
    'process.stdout.write("private-frame\\n", () => process.exit(3))',
  );
  const failure = await crashed.request(1, "initialize").catch(String);
  expect(failure).toMatch(
    /^Error: Benchmark MCP client peer 7 of 8 initialize sent an invalid JSON frame after \d+ ms \(exit code 3\)$/,
  );
  await crashed.close();
  const exited = client("process.exit(4)");
  await expect(exited.request(1, "initialize")).rejects.toThrow(
    /initialize closed before its next frame after \d+ ms \(exit code 4\)$/,
  );
  await exited.close();
  const silent = client("process.stdin.resume()");
  await expect(silent.request(2, "tools/list", undefined, 300)).rejects.toThrow(
    /^Benchmark MCP client peer 7 of 8 tools\/list timed out waiting for its next frame after \d+ ms \(still running\)$/,
  );
  await silent.close();
});
