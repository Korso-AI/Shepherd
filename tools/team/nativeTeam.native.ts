import { spawn } from "node:child_process";
import { watchRelay } from "./peer.js";
import { randomUUID } from "node:crypto";
import { Monitor, overloadStatus } from "./capacity.js";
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
    async () => {
      const trace = await runTeam(["native", "native"], scenario);
      expect(accept(trace)).toEqual([]);
      if (scenario === "overload") {
        expect(
          accept({ ...trace, sessionsPerHost: [1, 0], degraded: 63 }),
        ).toContain("single-token overload");
        expect(accept({ ...trace, attempted: 63 })).toContain(
          "single-token overload",
        );
      }
    },
    180000,
  );

it("rejects churn hidden by a same-size replacement", () => {
  const team = { accounts: ["a", "b"], team: { id: "workspace" } };
  const tenant = { accountId: "a", workspaceId: "workspace" };
  const m = new Monitor(120, team, true);
  const join = () => {
    const sessionId = randomUUID();
    m.observe(
      "/join",
      {},
      200,
      JSON.stringify({ sessionId, agentName: "team" }),
      tenant,
    );
    return sessionId;
  };
  const id = join();
  m.beginWindow();
  m.observe("/leave", { sessionId: id }, 200, "{}", tenant);
  join();
  expect(m.metrics().sessionsPerHost).toEqual([1, 0]);
  expect(m.metrics().replaced).toBeGreaterThan(0);
});
it("rejects generic degradation as evidence of overload", () => {
  expect(() =>
    overloadStatus(
      "Shepherd coordination degraded: presence update failed. Verify with sync.",
    ),
  ).toThrow();
  expect(
    overloadStatus(
      "Shepherd capacity exceeded - coordination degraded. Try again later.",
    ),
  ).toBe("denied");
});

it("rejects relay crashes and forced teardown", async () => {
  for (const [script, timeout] of [
    ["process.stdin.resume().on('end',()=>process.exit(1))", 5000],
    ["setInterval(()=>{},1000)", 200],
  ] as const) {
    const child = spawn(process.execPath, ["-e", script]);
    const close = watchRelay(child);
    await expect(close(timeout)).rejects.toThrow("MCP child");
  }
});
