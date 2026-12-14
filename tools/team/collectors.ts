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

const processRow = z.object({
  pid: z.number().int().positive(),
  parent: z.number().int().nonnegative(),
  start: z.string().min(1),
  command: z.string().nullable(),
  executable: z.string().nullable(),
});

/** A process identity and the metadata needed to select its benchmark family. */
export type ProcessRow = z.infer<typeof processRow>;

const metrics = {
  win32: "Windows WorkingSetPrivate",
  linux: "Linux smaps_rollup Private_Clean + Private_Dirty + Private_Hugetlb",
  darwin: "macOS proc_regioninfo private resident pages",
} as const;

/** The platform's private resident memory metric. */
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
    ["-ww", "-axo", "pid=,ppid=,lstart=,args="],
    {
      ...options,
      env: { ...process.env, LC_ALL: "C" },
    },
  );
  return stdout.split("\n").flatMap((line) => {
    const row =
      /^\s*(\d+)\s+(\d+)\s+(\w+ +\w+ +\d+ +\d+:\d+:\d+ +\d+)\s+(.*)$/.exec(
        line,
      );
    return row
      ? [
          processRow.parse({
            pid: Number(row[1]),
            parent: Number(row[2]),
            start: row[3],
            command: row[4],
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

async function linuxBytes(pid: number): Promise<number> {
  const stat = async () => {
    const data = await readFile(`/proc/${pid}/stat`, "utf8");
    return data.slice(data.lastIndexOf(")") + 2).split(" ")[19];
  };
  const start = await stat();
  const rollup = await readFile(`/proc/${pid}/smaps_rollup`, "utf8");
  const clean = /^Private_Clean:\s+(\d+) kB$/m.exec(rollup);
  const dirty = /^Private_Dirty:\s+(\d+) kB$/m.exec(rollup);
  const huge = /^Private_Hugetlb:\s+(\d+) kB$/m.exec(rollup);
  if (!clean || !dirty || !start || start !== (await stat())) {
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
#include <sys/proc_info.h>
#include <unistd.h>

static int sample(int pid) {
  struct proc_bsdinfo before, after;
  struct proc_regioninfo region;
  uint64_t address = 0, pages = 0;
  if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &before, sizeof(before)) != sizeof(before))
    return 1;
  for (;;) {
    errno = 0;
    int size = proc_pidinfo(pid, PROC_PIDREGIONINFO, address, &region, sizeof(region));
    if (size <= 0 && address && (errno == EINVAL || errno == ENOENT)) break;
    if (size != sizeof(region) || region.pri_address + region.pri_size <= address)
      return 1;
    pages += region.pri_private_pages_resident;
    address = region.pri_address + region.pri_size;
  }
  if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &after, sizeof(after)) != sizeof(after)
      || before.pbi_start_tvsec != after.pbi_start_tvsec
      || before.pbi_start_tvusec != after.pbi_start_tvusec)
    return 1;
  printf("%d %" PRIu64 "\n", pid, pages * (uint64_t)getpagesize());
  return 0;
}

int main(int argc, char **argv) {
  for (int i = 1; i < argc; i++)
    if (sample(atoi(argv[i]))) return 1;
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

async function darwinBytes(pids: number[]): Promise<Map<number, number>> {
  darwinHelper ??= compileDarwinHelper();
  const { stdout } = await run(await darwinHelper, pids.map(String), options);
  return new Map(
    stdout
      .trim()
      .split("\n")
      .map((row) => {
        const [pid, bytes] = row.split(" ").map(Number);
        return [pid, bytes];
      }),
  );
}

/** Sample each requested PID once, rejecting a missing or replaced process. */
export async function collect(
  pids: number[],
  inventory?: ProcessRow[],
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
        ? await darwinBytes(unique)
        : new Map(
            await Promise.all(
              unique.map(async (pid) => [pid, await linuxBytes(pid)] as const),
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
  const starts = new Map(
    rows.map((row) => [
      row.pid,
      process.platform === "win32" ? BigInt(row.start) : Date.parse(row.start),
    ]),
  );
  let previous = 0;
  while (previous !== selected.size) {
    previous = selected.size;
    for (const { pid, parent } of rows) {
      if (!selected.has(parent)) continue;
      // Windows CIM timestamps are numeric .NET ticks; Unix ps prints a date.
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

/** Wait for the fixture daemon to exit under its normal idle policy. */
export async function waitForDaemonExit(path: string) {
  // The binary resides in this run's private temporary directory.
  // Let it shut down under the same idle rule as a real installation.
  const deadline = performance.now() + 75_000;
  do {
    if (!(await daemonPids(path, await processInventory())).length) return;
    await delay(1000);
  } while (performance.now() < deadline);
  throw new Error("The benchmark daemon did not drain its idle connections");
}
