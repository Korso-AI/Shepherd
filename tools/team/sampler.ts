import { createInterface } from "node:readline";
import { spawn, execFile } from "node:child_process";
import { promisify } from "node:util";
import { z } from "zod";
import {
  collect,
  intelMac,
  processRow,
  processInventory,
  matchingProcesses,
  processFamily,
  type ProcessRow,
} from "./collectors.js";
const run = promisify(execFile);
// One snapshot supplies the process tree, CPU and memory. CIM CreationDate
// truncates FILETIME to microseconds. Keep the conversion in integer ticks.
function windowsStream() {
  const script = `
 $ErrorActionPreference='Stop'
 while ($null -ne [Console]::ReadLine()) {
   $rows = @(foreach ($p in (Get-CimInstance Win32_PerfRawData_PerfProc_Process)) {
     if ($p.IDProcess -gt 0) {
       $ticks = [long]$p.ElapsedTime
       @{pid=[int]$p.IDProcess;parent=[int]$p.CreatingProcessID;
       start=($ticks - ($ticks % 10) + 504911232000000000).ToString();
       bytes=$p.WorkingSetPrivate;cpuMs=$p.PercentProcessorTime / 10000}
     }
   })
   [Console]::WriteLine((ConvertTo-Json -InputObject $rows -Compress))
 }`;
  const child = spawn(
    "powershell.exe",
    [
      "-NoProfile",
      "-NonInteractive",
      "-EncodedCommand",
      Buffer.from(script, "utf16le").toString("base64"),
    ],
    { windowsHide: true },
  );
  child.stderr.resume();
  child.on("error", () => child.stdout.destroy());
  child.stdin.on("error", () => child.stdout.destroy());
  const lines = createInterface({ input: child.stdout })[
    Symbol.asyncIterator
  ]();
  const schema = z.array(
    processRow.omit({ command: true, executable: true }).extend({
      bytes: z.number().int().nonnegative(),
      cpuMs: z.number().nonnegative(),
    }),
  );
  return {
    async read() {
      child.stdin.write("sample\n");
      const timer = setTimeout(() => child.kill(), 30000);
      try {
        const line = await lines.next();
        if (line.done) throw new Error("Windows sampler exited");
        return schema
          .parse(JSON.parse(line.value))
          .map((row) => ({ ...row, command: null, executable: null }));
      } finally {
        clearTimeout(timer);
      }
    },
    close() {
      child.stdin.end();
    },
  };
}

// Linux ps truncates each process to whole seconds, hiding idle relay CPU.
let ticksPerSecond: number | undefined;
async function unixCpu(pids: number[], family: ProcessRow[]) {
  if (process.platform === "linux") {
    ticksPerSecond ??= z.coerce
      .number()
      .int()
      .positive()
      .parse((await run("getconf", ["CLK_TCK"])).stdout);
    const ticks = new Map(family.map((row) => [row.pid, row.cpuTicks]));
    return (
      (pids.reduce((total, pid) => {
        const value = ticks.get(pid);
        if (value === undefined) throw new Error("CPU sample missing");
        return total + value;
      }, 0) *
        1000) /
      ticksPerSecond
    );
  }
  const { stdout } = await run(
    "ps",
    ["-p", pids.join(","), "-o", "pid=,time="],
    { timeout: 30000 },
  );
  const values = new Map<number, number>();
  for (const line of stdout.trim().split("\n")) {
    const match =
      /^\s*(\d+)\s+(?:(\d+)-)?(?:(\d+):)?(\d+):(\d+(?:\.\d+)?)\s*$/.exec(line);
    if (!match) throw new Error("Invalid ps CPU time");
    values.set(
      Number(match[1]),
      1000 *
        (Number(match[2] ?? 0) * 86400 +
          Number(match[3] ?? 0) * 3600 +
          Number(match[4]) * 60 +
          Number(match[5])),
    );
  }
  return pids.reduce((total, pid) => {
    const ms = values.get(pid);
    if (ms === undefined) throw new Error("CPU sample missing");
    return total + ms;
  }, 0);
}

/** Track late descendants by process identity so recycled PIDs never look persistent. */
export function openSampler(
  kind: "native" | "legacy" = "legacy",
  persistence = 5,
) {
  let seen = new Map<string, number>();
  const pinned: ProcessRow[] = [];
  const stream = process.platform === "win32" ? windowsStream() : undefined;
  return {
    async read(initial: ProcessRow[]) {
      const expected = [...initial, ...pinned];
      const snapshot = await stream?.read();
      const rows = snapshot ?? (await processInventory());
      const roots = expected
        .filter((row) => !expected.some((parent) => parent.pid === row.parent))
        .map((row) => row.pid);
      const family = processFamily(rows, roots);
      if (
        !expected.length ||
        matchingProcesses(expected, family).length !== expected.length
      )
        throw new Error("Sample missing launcher, client or daemon identity");
      const known = new Set(expected.map((row) => row.pid));
      const current = new Map<string, number>();
      for (const row of family) {
        if (known.has(row.pid)) continue;
        const key = row.pid + ":" + row.start;
        const observations = (seen.get(key) ?? 0) + 1;
        if (observations < persistence) {
          current.set(key, observations);
          continue;
        }
        if (kind === "native")
          throw new Error("Persistent native wrapper detected");
        pinned.push(row);
        expected.push(row);
      }
      seen = current;
      const pids = expected.map((row) => row.pid);
      const readings = new Map(snapshot?.map((row) => [row.pid, row]));
      const bytes = snapshot
        ? pids.map((pid) => readings.get(pid)!.bytes)
        : await collect(pids, rows, intelMac);
      const cpuMs = snapshot
        ? pids.reduce((sum, pid) => sum + readings.get(pid)!.cpuMs, 0)
        : await unixCpu(pids, family);
      return {
        bytes,
        cpuMs,
        identities: expected,
        transients: family.length - expected.length,
      };
    },
    close() {
      stream?.close();
    },
  };
}
