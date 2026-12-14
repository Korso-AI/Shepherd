import { randomUUID } from "node:crypto";
import { expect, it, vi } from "vitest";
import { frameRedactor } from "./peer.js";
import { closeTeamPeers, runTeam } from "./teamHarness.js";

it("two clones", async () => {
  // These values would send non-isolated Git commands away from the fixture.
  vi.stubEnv("GIT_DIR", "invalid:ambient-git-dir");
  vi.stubEnv("GIT_WORK_TREE", "invalid:ambient-work-tree");
  vi.stubEnv("GIT_CONFIG_GLOBAL", "invalid:ambient-git-config");
  vi.stubEnv("GIT_TEMPLATE_DIR", "invalid:ambient-git-template");
  try {
    const t = await runTeam(["legacy", "legacy"], "overlap");
    expect([
      t.bothClaimed,
      t.conflict,
      t.releaseVisible,
      t.commitVisible,
    ]).toEqual([true, true, true, true]);
    expect(t.announcementVisible).toBe(true);
    expect(t.secretLeaks).toEqual([]);
  } finally {
    vi.unstubAllEnvs();
  }
});

it("scrubs peer wire frames and reports capability leaks", () => {
  const credential = "shp_" + "a".repeat(43);
  const session = randomUUID();
  const claim = randomUUID();
  const redactor = frameRedactor({
    home: "/peer home",
    clone: "/peer clone",
    origin: "http://127.0.0.1:3000",
    credential,
  });
  redactor.recordClaim(
    `You are teammate.\n\nWork claimed (workItemId: ${claim})`,
  );
  const alias = redactor.scrub(claim);
  expect(redactor.claimId(alias)).toBe(claim);
  expect(
    redactor.scrub({
      result: `token ${credential}; session ${session}; claim ${claim}`,
    }),
  ).toEqual({
    result: `token <secret:credential>; session <secret:uuid>; claim ${alias}`,
  });
  expect(redactor.scrub({ transcripts: [session, credential, claim] })).toEqual(
    {
      transcripts: ["<secret:uuid>", "<secret:credential>", alias],
    },
  );
  expect(redactor.issues()).toEqual(["peer credential", "unexpected UUID"]);
});

it("keeps the scenario failure and both cleanup failures", async () => {
  const primary = new Error("scenario");
  const failures = [new Error("first"), new Error("second")];
  await expect(
    closeTeamPeers(
      failures.map((error) => Promise.reject(error)),
      [primary],
    ),
  ).rejects.toMatchObject({
    errors: [primary, ...failures],
  });
});
