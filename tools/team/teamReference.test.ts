import { expect, it } from "vitest";
import { runTeam } from "./teamHarness.js";

it("two clones", async () => {
  const t = await runTeam(["legacy", "legacy"], "overlap");
  expect([
    t.bothClaimed,
    t.conflict,
    t.releaseVisible,
    t.commitVisible,
  ]).toEqual([true, true, true, true]);
  expect(t.announcementVisible).toBe(true);
  expect(t.secretLeaks).toEqual([]);
});
