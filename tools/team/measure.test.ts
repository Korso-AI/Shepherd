import { expect, it } from "vitest";
import { collect, processFamily } from "./collectors.js";
import { summarize } from "./measure.js";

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
  const start = (second: number) =>
    process.platform === "win32"
      ? String(second)
      : new Date(second * 1000).toUTCString();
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
