import { expect, it } from "vitest";
import { runTeam } from "./teamHarness.js";
import { accept } from "./acceptance.js";
it("two teammates under load", async () => {
  const t = await runTeam(["native", "native"], "load");
  expect(t.sessionsPerHost).toEqual([32, 32]);
  expect([t.throttled, t.stale, t.lost, t.crossTenant]).toEqual([0, 0, 0, 0]);
  expect(accept(t)).toEqual([]);
  expect(
    accept({
      ...t,
      calls: [199, 200],
      lost: 1,
      throttled: 1,
      stale: 1,
      crossTenant: 1,
    }),
  ).toEqual(
    expect.arrayContaining([
      "tenant isolation",
      "lost",
      "throttled",
      "stale",
      "call count",
    ]),
  );
}, 900000);
for (const pair of [
  ["legacy", "native"],
  ["native", "legacy"],
  ["native", "native"],
] as const)
  it(
    pair.join(" + "),
    async () => expect(accept(await runTeam([...pair], "mixed"))).toEqual([]),
    150000,
  );
for (const scenario of ["isolation", "overload"] as const)
  it(
    scenario,
    async () =>
      expect(accept(await runTeam(["native", "native"], scenario))).toEqual([]),
    180000,
  );
