import { execFile } from "node:child_process";
import { readFile, realpath } from "node:fs/promises";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { z } from "zod";

const run = promisify(execFile);
const options = {
  maxBuffer: 16 * 1024 * 1024,
  timeout: 30_000,
  windowsHide: true,
};

/** Identity fields shared by the process inventory and Windows performance snapshot. */
export const processRow = z.object({
  pid: z.number().int().positive(),
  parent: z.number().int().nonnegative(),
  start: z.string().regex(/^\d+$/),
  cpuTicks: z.number().int().nonnegative().optional(),
  command: z.string().nullable(),
  executable: z.string().nullable(),
});

/** A process identity and the metadata needed to select its benchmark family. */
export type ProcessRow = z.infer<typeof processRow>;

/** PID and OS creation time together identify an instance in one benchmark run. */
export type ProcessIdentity = Pick<ProcessRow, "pid" | "start">;

/** Return recorded processes whose exact identities still exist. */
export function matchingProcesses(
  expected: ProcessIdentity[],
  inventory: ProcessIdentity[],
): ProcessIdentity[] {
  const starts = new Map(inventory.map(({ pid, start }) => [pid, start]));
  return expected.filter(({ pid, start }) => starts.get(pid) === start);
}

/** Fail when a fixture process survives its bounded graceful shutdown. */
export async function assertFixtureProcessesExited(
  expected: ProcessIdentity[],
) {
  if (!expected.length) return;
  const survivors = matchingProcesses(expected, await processInventory());
  if (survivors.length) {
    throw new Error(
      `Benchmark processes survived graceful shutdown: ${survivors.map(({ pid }) => pid).join(", ")}`,
    );
  }
}

export const intelMac = process.platform === "darwin" && process.arch === "x64";
const metrics = {
  win32: "Windows WorkingSetPrivate",
  linux: "Linux smaps_rollup Private_Clean + Private_Dirty + Private_Hugetlb",
  darwin: intelMac
    ? "macOS ri_phys_footprint"
    : "macOS proc_regioninfo private resident pages",
} as const;

/** The platform's per-second memory metric. */
export function memoryMetric(): string {
  const metric = metrics[process.platform as keyof typeof metrics];
  if (!metric) throw new Error("Unsupported private memory platform");
  return metric;
}

const windowsInventory = `
  $ErrorActionPreference = 'Stop'
  $rows = @(Get-CimInstance Win32_Process | Where-Object { $_.ProcessId -gt 0 -and $_.CreationDate } | ForEach-Object {
    @{pid=[int]$_.ProcessId; parent=[int]$_.ParentProcessId; start=$_.CreationDate.ToUniversalTime().Ticks.ToString();
      command=$_.CommandLine; executable=$_.ExecutablePath}
  })
  ConvertTo-Json -InputObject $rows -Compress
`;

async function powershell(script: string): Promise<unknown> {
  const command = Buffer.from(
    "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8\n" + script,
    "utf16le",
  ).toString("base64");
  const { stdout } = await run(
    "powershell.exe",
    ["-NoProfile", "-NonInteractive", "-EncodedCommand", command],
    options,
  );
  return JSON.parse(stdout);
}

/** Snapshot the process table with creation times for PID reuse detection. */
export async function processInventory(): Promise<ProcessRow[]> {
  if (process.platform === "win32") {
    return z.array(processRow).parse(await powershell(windowsInventory));
  }
  const { stdout } = await run(
    "ps",
    ["-ww", "-axo", "pid=,ppid=,args="],
    options,
  );
  const rows = stdout.split("\n").flatMap((line) => {
    const row = /^\s*(\d+)\s+(\d+)\s+(.*)$/.exec(line);
    return row
      ? [{ pid: Number(row[1]), parent: Number(row[2]), command: row[3] }]
      : [];
  });
  const identities = await unixIdentities(rows.map(({ pid }) => pid));
  return rows.flatMap((row) => {
    const identity = identities.get(row.pid);
    return identity?.parent === row.parent
      ? [
          processRow.parse({
            ...row,
            start: identity.start,
            cpuTicks: identity.cpuTicks,
            executable: null,
          }),
        ]
      : [];
  });
}

function samePath(row: ProcessRow, path: string): boolean {
  if (process.platform === "win32")
    return row.executable?.toLowerCase() === path.toLowerCase();
  return row.command === path || row.command?.startsWith(path + " ") === true;
}

/** Find a detached daemon by the benchmark's unique temporary executable. */
export async function daemonPids(
  path: string,
  rows: ProcessRow[],
): Promise<number[]> {
  const matches = rows.filter(
    (row) =>
      samePath(row, path) && /(?:^|\s)daemon\s+\d+$/.test(row.command ?? ""),
  );
  if (process.platform !== "linux") return matches.map(({ pid }) => pid);
  const paths = await Promise.all(
    matches.map(({ pid }) => realpath(`/proc/${pid}/exe`).catch(() => null)),
  );
  return matches
    .filter((_, index) => paths[index] === path)
    .map(({ pid }) => pid);
}

type Identity = { parent: number; start: string; cpuTicks?: number };

async function linuxIdentity(pid: number): Promise<Identity | undefined> {
  try {
    const data = await readFile(`/proc/${pid}/stat`, "utf8");
    const fields = data.slice(data.lastIndexOf(")") + 2).split(" ");
    // stat starts here at field 3. Count user and system time (14/15)
    // for this process only, excluding waited-for children.
    return {
      parent: Number(fields[1]),
      start: fields[19]!,
      cpuTicks: Number(fields[11]) + Number(fields[12]),
    };
  } catch (error) {
    if (
      error instanceof Error &&
      "code" in error &&
      (error.code === "ENOENT" ||
        error.code === "ESRCH" ||
        error.code === "EACCES")
    )
      return undefined;
    throw error;
  }
}

async function linuxBytes(pid: number, start: string): Promise<number> {
  if ((await linuxIdentity(pid))?.start !== start) {
    throw new Error(`Incomplete private memory sample for PID ${pid}`);
  }
  const rollup = await readFile(`/proc/${pid}/smaps_rollup`, "utf8");
  const clean = /^Private_Clean:\s+(\d+) kB$/m.exec(rollup);
  const dirty = /^Private_Dirty:\s+(\d+) kB$/m.exec(rollup);
  const huge = /^Private_Hugetlb:\s+(\d+) kB$/m.exec(rollup);
  if (!clean || !dirty || start !== (await linuxIdentity(pid))?.start) {
    throw new Error(`Incomplete private memory sample for PID ${pid}`);
  }
  return (Number(clean[1]) + Number(dirty[1]) + Number(huge?.[1] ?? 0)) * 1024;
}

async function windowsBytes(pids: number[]): Promise<Map<number, number>> {
  const filter = pids.join(",");
  const rows = await powershell(`
    $ErrorActionPreference = 'Stop'
    $rows = @(Get-CimInstance Win32_PerfRawData_PerfProc_Process | Where-Object {
      @(${filter}) -contains $_.IDProcess -and $null -ne $_.WorkingSetPrivate
    } | ForEach-Object {
      @{pid=[int]$_.IDProcess; bytes=[long]$_.WorkingSetPrivate}
    })
    ConvertTo-Json -InputObject $rows -Compress
  `);
  return new Map(
    z
      .array(
        z.object({
          pid: z.number().int().positive(),
          bytes: z.number().int().nonnegative(),
        }),
      )
      .parse(rows)
      .map(({ pid, bytes }) => [pid, bytes]),
  );
}

const darwinSource = String.raw`
#include <errno.h>
#include <inttypes.h>
#include <libproc.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc_info.h>
#include <sys/resource.h>
#include <unistd.h>

static uint64_t start_time(struct proc_bsdinfo *info) {
  return info->pbi_start_tvsec * 1000000 + info->pbi_start_tvusec;
}

static int sample(int pid, uint64_t expected, int footprint) {
  struct proc_bsdinfo before, after;
  struct proc_regioninfo region;
  uint64_t address = 0, pages = 0;
  if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &before, sizeof(before)) != sizeof(before)
      || start_time(&before) != expected)
    return 1;
  uint64_t bytes = 0;
  if (footprint) {
    struct rusage_info_v2 usage;
    if (proc_pid_rusage(pid, RUSAGE_INFO_V2, (rusage_info_t *)&usage) != 0) return 1;
    bytes = usage.ri_phys_footprint;
  } else for (;;) {
    errno = 0;
    int size = proc_pidinfo(pid, PROC_PIDREGIONINFO, address, &region, sizeof(region));
    if (size <= 0 && address && (errno == EINVAL || errno == ENOENT)) break;
    if (size != sizeof(region) || region.pri_address + region.pri_size <= address)
      return 1;
    pages += region.pri_private_pages_resident;
    address = region.pri_address + region.pri_size;
  }
  if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &after, sizeof(after)) != sizeof(after)
      || start_time(&after) != expected)
    return 1;
  if (!footprint) bytes = pages * (uint64_t)getpagesize();
  printf("%d %" PRIu64 "\n", pid, bytes);
  return 0;
}

int main(int argc, char **argv) {
  if (argc >= 2 && strcmp(argv[1], "identity") == 0) {
    for (int i = 2; i < argc; i++) {
      struct proc_bsdinfo info;
      int pid = atoi(argv[i]);
      if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof(info)) == sizeof(info))
        printf("%d %u %" PRIu64 "\n", pid, info.pbi_ppid, start_time(&info));
    }
  } else {
    for (int i = 2; i + 1 < argc; i += 2)
      if (sample(atoi(argv[i]), strtoull(argv[i + 1], NULL, 10), strcmp(argv[1], "footprint") == 0)) return 1;
  }
  return 0;
}
`;

let darwinHelper: Promise<string> | undefined;

async function compileDarwinHelper(): Promise<string> {
  const { mkdtemp, writeFile } = await import("node:fs/promises");
  const { rmSync } = await import("node:fs");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const dir = await mkdtemp(join(tmpdir(), "shepherd-private-"));
  process.once("exit", () => rmSync(dir, { recursive: true, force: true }));
  const source = join(dir, "private.c");
  const binary = join(dir, "private");
  await writeFile(source, darwinSource);
  await run("clang", ["-O2", source, "-o", binary], options);
  return binary;
}

async function darwinRun(args: string[]): Promise<string[][]> {
  darwinHelper ??= compileDarwinHelper();
  const { stdout } = await run(
    await darwinHelper,
    args,
    args[0] === "pages" ? { ...options, timeout: 60000 } : options,
  );
  return stdout
    .split("\n")
    .filter(Boolean)
    .map((row) => row.split(" "));
}

async function unixIdentities(pids: number[]): Promise<Map<number, Identity>> {
  if (process.platform === "darwin") {
    const rows = await darwinRun(["identity", ...pids.map(String)]);
    return new Map(
      rows.map(([pid, parent, start]) => [
        Number(pid),
        { parent: Number(parent), start: start! },
      ]),
    );
  }
  const identities = await Promise.all(
    pids.map(async (pid) => [pid, await linuxIdentity(pid)] as const),
  );
  return new Map(
    identities.flatMap(([pid, identity]) =>
      identity ? [[pid, identity] as const] : [],
    ),
  );
}

async function darwinBytes(
  pids: number[],
  starts: Map<number, string>,
  footprint: boolean,
): Promise<Map<number, number>> {
  const rows = await darwinRun([
    footprint ? "footprint" : "pages",
    ...pids.flatMap((pid) => [String(pid), starts.get(pid)!]),
  ]);
  return new Map(rows.map(([pid, bytes]) => [Number(pid), Number(bytes)]));
}

/** Sample each requested PID once, rejecting a missing or replaced process. */
export async function collect(
  pids: number[],
  inventory?: ProcessRow[],
  footprint = false,
): Promise<number[]> {
  memoryMetric();
  const unique = [...new Set(pids)];
  if (
    !unique.length ||
    unique.some((pid) => !Number.isSafeInteger(pid) || pid < 1)
  ) {
    throw new Error("A private memory sample requires valid process IDs");
  }
  const before = new Map(
    (inventory ?? (await processInventory())).map((row) => [
      row.pid,
      row.start,
    ]),
  );
  const missing = unique.find((pid) => !before.has(pid));
  if (missing !== undefined) {
    throw new Error(`Incomplete private memory sample for PID ${missing}`);
  }
  const readings =
    process.platform === "win32"
      ? await windowsBytes(unique)
      : process.platform === "darwin"
        ? await darwinBytes(unique, before, footprint)
        : new Map(
            await Promise.all(
              unique.map(
                async (pid) =>
                  [pid, await linuxBytes(pid, before.get(pid)!)] as const,
              ),
            ),
          );
  const after = new Map(
    (await processInventory()).map((row) => [row.pid, row.start]),
  );
  return unique.map((pid) => {
    const bytes = readings.get(pid);
    if (
      after.get(pid) !== before.get(pid) ||
      bytes === undefined ||
      !Number.isSafeInteger(bytes) ||
      bytes < 0
    ) {
      throw new Error(`Incomplete private memory sample for PID ${pid}`);
    }
    return bytes;
  });
}

/** Select launchers and their descendants without following stale parent PIDs. */
export function processFamily(
  rows: ProcessRow[],
  roots: number[],
): ProcessRow[] {
  const selected = new Set(roots);
  const starts = new Map(rows.map((row) => [row.pid, BigInt(row.start)]));
  let previous = 0;
  while (previous !== selected.size) {
    previous = selected.size;
    for (const { pid, parent } of rows) {
      if (!selected.has(parent)) continue;
      const parentStart = starts.get(parent);
      const childStart = starts.get(pid);
      if (
        parentStart !== undefined &&
        childStart !== undefined &&
        parentStart <= childStart
      )
        selected.add(pid);
    }
  }
  return rows.filter((row) => selected.has(row.pid));
}

async function waitForDaemonExit(path: string) {
  // The binary resides in this run's private temporary directory.
  // Let it shut down under the same idle rule as a real installation.
  const deadline = performance.now() + 75_000;
  do {
    if (!(await daemonPids(path, await processInventory())).length) return;
    await delay(1000);
  } while (performance.now() < deadline);
  throw new Error("The benchmark daemon did not drain its idle connections");
}

/** Record the stable launch family of each initialized fixture peer. */
export async function captureFamilies(
  roots: number[],
  minimumSize: number,
): Promise<ProcessRow[][]> {
  const first = await processInventory();
  // Ignore join-time Git helpers that finish before the benchmark starts.
  await delay(500);
  const next = await processInventory();
  const launchers = roots.map((pid) => {
    const current = processFamily(next, [pid]);
    const stable = new Set(
      matchingProcesses(current, processFamily(first, [pid])).map(
        (row) => row.pid,
      ),
    );
    return current.filter((row) => stable.has(row.pid));
  });
  for (const [index, family] of launchers.entries()) {
    if (
      !family.some(({ pid }) => pid === roots[index]) ||
      family.length < minimumSize
    ) {
      throw new Error("Could not capture an initialized peer's launch family");
    }
  }
  return launchers;
}

/** Close fixture peers with bounded waits and clean up confirmed survivors. */
export async function closePeers(
  peers: { activePid: number | undefined; close(): Promise<void> }[],
  observed: Map<number, ProcessRow>,
  nativePath?: string,
) {
  try {
    const rows = await processInventory();
    const inventory = new Map(rows.map(({ pid, start }) => [pid, start]));
    const roots = peers.flatMap(({ activePid }) => {
      const known =
        activePid === undefined ? undefined : observed.get(activePid);
      return activePid !== undefined &&
        (!known || inventory.get(activePid) === known.start)
        ? [activePid]
        : [];
    });
    for (const row of processFamily(rows, roots)) {
      observed.set(row.pid, row);
    }
  } finally {
    try {
      await Promise.all(peers.map((peer) => peer.close()));
    } finally {
      // Windows can still report a detached daemon under the relay that
      // started it. Give the daemon its idle timeout before auditing the tree.
      if (nativePath) await waitForDaemonExit(nativePath);
    }
    await assertFixtureProcessesExited([...observed.values()]);
  }
}
