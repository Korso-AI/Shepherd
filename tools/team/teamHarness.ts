import { Monitor, exercise } from "./capacity.js";
import { randomInt, randomUUID } from "node:crypto";
import { spawn } from "node:child_process";
import { setTimeout as delay } from "node:timers/promises";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import {
  CreateWorkspaceResponse,
  InviteResponse,
  MintTokenResponse,
  RedeemInviteResponse,
} from "@shepherd/shared";
import { z } from "zod";
import { loadConfig } from "../../packages/hub/src/config.js";
import { initContext, resetContext } from "../../packages/hub/src/context.js";
import { buildServer } from "../../packages/hub/src/server.js";
import {
  createAppPool,
  createTestPool,
  runTestMigrations,
} from "../../packages/hub/test/setup.js";
import {
  readFrame,
  toolResult,
  type PeerTrace,
  type PeerConfig,
} from "./peer.js";

/** The launch options used by the coordination baseline and its native successor. */
export type Client = PeerConfig["client"];
/** Team scenario selected by the reference or release check. */
export type Scenario = PeerConfig["scenario"];
/** Observations and normalized MCP traffic from a team scenario. */
export type Trace = {
  scenario: Scenario;
  sessionsPerHost: number[];
  throttled: number;
  stale: number;
  lost: number;
  crossTenant: number;
  calls: number[];
  degraded: number;
  attempted: number;
  replaced: number;
  isolation?: Record<string, boolean>;
  bothClaimed?: boolean;
  conflict?: boolean;
  releaseVisible?: boolean;
  commitVisible?: boolean;
  announcementVisible?: boolean;
  secretLeaks: string[];
  transcripts: [unknown[], unknown[]];
};

const peerEntry = fileURLToPath(new URL("./peer.ts", import.meta.url));
const commitSubject = "Implement reference file change";
const firstIntent = "Implement the reference file";
const secondIntent = "Review the reference file";
const message = "Reference work is ready to review";
const file = "src/reference.txt";
const readyFrame = z.object({ ready: z.literal(true) });
const resultFrame = z.object({ result: toolResult });
const transcriptFrame = z.object({
  transcript: z.array(z.unknown()),
  secretLeaks: z.array(z.string()),
});

function startPeer(config: PeerConfig) {
  // Set SHEPHERD_TEST_PEER_B to a trusted SSH alias on a second isolated
  // host with the same built revision at ~/shepherd and Node 22 on PATH.
  // Only the disposable loopback hub traverses the reverse tunnel.
  const host =
    config.side === 1
      ? z
          .string()
          .regex(/^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/)
          .optional()
          .parse(process.env.SHEPHERD_TEST_PEER_B)
      : undefined;
  const port = new URL(config.origin).port;
  const child = spawn(
    host ? "ssh" : process.execPath,
    host
      ? [
          "-T",
          "-o",
          "BatchMode=yes",
          "-o",
          "StrictHostKeyChecking=yes",
          "-o",
          "ExitOnForwardFailure=yes",
          "-R",
          `127.0.0.1:${port}:127.0.0.1:${port}`,
          host,
          "cd shepherd && node --import tsx tools/team/peer.ts",
        ]
      : ["--import", "tsx", peerEntry],
    {
      stdio: ["pipe", "pipe", "ignore"],
    },
  );
  const closed = new Promise<void>((onClose) =>
    child.once("close", () => onClose()),
  );
  child.on("error", () => child.stdout.destroy());
  child.stdin.on("error", () => child.stdout.destroy());
  const lines = createInterface({ input: child.stdout })[
    Symbol.asyncIterator
  ]();
  function send(frame: unknown) {
    child.stdin.write(JSON.stringify(frame) + "\n");
  }
  async function receive<T>(schema: z.ZodType<T>): Promise<T> {
    const frame = schema.safeParse(await readFrame(lines, "Team peer", 45_000));
    if (!frame.success)
      throw new Error("Team peer failed or returned an unexpected frame");
    return frame.data;
  }
  const deadline = setTimeout(() => child.stdin.end(), 900_000);
  let completed = false;
  send(config);
  return {
    async prepared() {
      await receive(z.object({ prepared: z.literal(true) }));
    },
    async ready() {
      if (config.scenario === "load") send("start");
      await receive(readyFrame);
    },
    async commit() {
      send("commit");
      await receive(readyFrame);
    },
    async call(
      name: "work" | "sync" | "announce" | "done",
      args = {},
      index = 0,
    ) {
      send({ index, name, arguments: args });
      const { result } = await receive(resultFrame);
      if (result.isError) throw new Error(`Team peer tool failed: ${name}`);
      return result.content.map(({ text }) => text).join("\n");
    },
    async syncAll() {
      send("sync-all");
      const results = await receive(z.array(toolResult).length(config.count));
      return results.map((result) => {
        if (result.isError) throw new Error("Overload sync failed");
        return result.content.map(({ text }) => text).join("\n");
      });
    },
    async finish() {
      send("finish");
      const result = await receive(transcriptFrame);
      completed = true;
      return result;
    },
    async close() {
      clearTimeout(deadline);
      child.stdin.end();
      const kill = setTimeout(() => child.kill(), 10_000);
      await closed;
      clearTimeout(kill);
      if (completed && child.exitCode !== 0)
        throw new Error(
          `Team peer ${config.side} exited unsuccessfully (${child.exitCode ?? child.signalCode})`,
        );
    },
  };
}

async function seedTeam(hub: ReturnType<typeof buildServer>, secret: string) {
  async function post<T>(
    identity: string,
    url: string,
    schema: z.ZodType<T>,
    payload: Record<string, unknown> = {},
  ): Promise<T> {
    const response = await hub.inject({
      method: "POST",
      url,
      payload,
      headers: { "x-account-id": identity, "x-internal-token": secret },
    });
    if (response.statusCode !== 200) {
      throw new Error(
        `Team fixture could not be created (HTTP ${response.statusCode})`,
      );
    }
    const parsed = schema.safeParse(response.json());
    if (!parsed.success) throw new Error("Unexpected team fixture response");
    return parsed.data;
  }
  const alice = randomUUID();
  const bob = randomUUID();
  const team = await post(alice, "/workspaces", CreateWorkspaceResponse, {
    name: "Reference Team",
  });
  const isolated = await post(
    randomUUID(),
    "/workspaces",
    CreateWorkspaceResponse,
    { name: "Isolated Team" },
  );
  const invite = await post(
    alice,
    `/workspaces/${team.id}/invites`,
    InviteResponse,
    { maxUses: 1 },
  );
  await post(bob, `/invites/${invite.code}/redeem`, RedeemInviteResponse);
  const tokenRoute = `/workspaces/${team.id}/tokens`;
  const first = await post(alice, tokenRoute, MintTokenResponse);
  const second = await post(bob, tokenRoute, MintTokenResponse);
  return {
    team,
    accounts: [alice, bob],
    isolated,
    invite,
    first,
    second,
    async revoke() {
      const response = await hub.inject({
        method: "DELETE",
        url: `${tokenRoute}/${first.id}`,
        headers: { "x-account-id": alice, "x-internal-token": secret },
      });
      if (response.statusCode !== 200)
        throw new Error("Could not revoke test token");
    },
  };
}

/** Driver for one independently provisioned teammate. */
export type Peer = ReturnType<typeof startPeer>;

async function observeOverlap(first: Peer, second: Peer) {
  const pathGlobs = ["src/**"];
  const firstWork = await first.call("work", {
    intent: firstIntent,
    pathGlobs,
  });
  const secondWork = await second.call("work", {
    intent: secondIntent,
    pathGlobs,
  });
  const firstId = /Work claimed \(workItemId: (claim-[\da-f]{16})\)/i.exec(
    firstWork,
  )?.[1];
  const secondId = /Work claimed \(workItemId: (claim-[\da-f]{16})\)/i.exec(
    secondWork,
  )?.[1];
  if (!firstId || !secondId)
    throw new Error("Both teammates must hold real work claims");
  const conflict =
    secondWork.includes("CONFLICTS (files overlapping with your claim):") &&
    secondWork.includes(firstIntent);

  await first.commit();
  await first.call("sync");
  const announced = await first.call("announce", { body: message });
  if (!announced.includes("Announcement sent"))
    throw new Error("Announcement was not sent");
  const before = await second.call("sync");
  const released = await first.call("done", { workItemId: firstId });
  const after = await second.call("sync");
  const secondReleased = await second.call("done", { workItemId: secondId });
  if (!secondReleased.includes("Work item released"))
    throw new Error("Peer B could not release its claim");
  return {
    bothClaimed: firstId !== secondId,
    conflict,
    releaseVisible:
      before.includes(firstIntent) &&
      released.includes("Work item released") &&
      after.includes("ACTIVE CLAIMS: none") &&
      !after.includes(firstIntent),
    commitVisible:
      before.includes("committed (") &&
      before.includes(commitSubject) &&
      before.includes(file),
    announcementVisible: before.includes(message) && !after.includes(message),
  };
}

async function isolation(
  first: Peer,
  second: Peer,
  config: PeerConfig,
  wrong: string,
  revoke: () => Promise<void>,
) {
  const intent = "Short claim for expiry";
  const claim = await first.call("work", {
    intent,
    pathGlobs: ["src/**"],
    ttlSeconds: 30,
  });
  const visible = (await second.call("sync")).includes(intent);
  // New relays sharing Alice's daemon must neither inherit a valid workspace
  // nor release the long-lived sibling's work on EOF.
  const churn = [];
  for (const workspace of [wrong, config.workspace, config.workspace]) {
    const sibling = startPeer({ ...config, workspace });
    try {
      await sibling.ready();
      const text = await sibling.call("sync");
      const trace = await sibling.finish();
      churn.push(
        !trace.secretLeaks.length &&
          (workspace === wrong
            ? text.includes("different workspace") && !text.includes(intent)
            : text.includes(intent)),
      );
    } finally {
      await sibling.close();
    }
  }
  const survived = (await second.call("sync")).includes(intent);
  await delay(31000);
  const expired = await second.call("sync");
  await revoke();
  const denied = await first.call("sync");
  const retry = await first.call("sync");
  const healthy = await second.call("sync");
  return {
    wrongWorkspace: churn[0]!,
    churn: churn.slice(1).every(Boolean) && survived,
    expiry:
      claim.includes("Work claimed") &&
      visible &&
      expired.includes("ACTIVE CLAIMS: none") &&
      !expired.includes(intent),
    revoked:
      /session rejected|rejected the team token/.test(denied) &&
      retry.includes("rejected the team token") &&
      healthy.includes("ACTIVE CLAIMS: none"),
  };
}

function sanitize(
  transcript: unknown[],
  replacements: Map<string, string>,
  leaks: Set<string>,
): unknown[] {
  const raw = JSON.stringify(transcript);
  let clean = raw;
  for (const [value, label] of replacements) {
    if (value && raw.includes(value) && label.startsWith("<secret:"))
      leaks.add(label);
    // Paths can contain Windows separators escaped by JSON.stringify.
    clean = clean.replaceAll(JSON.stringify(value).slice(1, -1), label);
  }
  const ids =
    /\b[\da-f]{8}-[\da-f]{4}-[\da-f]{4}-[\da-f]{4}-[\da-f]{12}\b|\bclaim-[\da-f]{16}\b|\b[\da-f]{7,40}\b(?=\s*\))/gi;
  clean = clean.replace(ids, (value) => {
    if (!replacements.has(value))
      replacements.set(value, `<id:${replacements.size + 1}>`);
    return replacements.get(value) ?? value;
  });
  clean = clean.replace(
    /(Announcement sent \(id: )\d+/g,
    "$1<announcement-id>",
  );
  return z.array(z.unknown()).parse(JSON.parse(clean));
}

type Fixture = Awaited<ReturnType<typeof seedTeam>>;
function collectTranscripts(
  firstTrace: PeerTrace,
  secondTrace: PeerTrace,
  origin: string,
  fixture: Fixture,
  secret: string,
  monitor: Monitor,
): Pick<Trace, "transcripts" | "secretLeaks"> {
  const replacements = new Map([
    [origin, "<hub-origin>"],
    [secret, "<secret:bff>"],
    [fixture.invite.code, "<secret:invite>"],
    [fixture.first.token, "<secret:peer-a>"],
    [fixture.second.token, "<secret:peer-b>"],
  ]);
  for (const [index, session] of [...monitor.sessions].entries()) {
    replacements.set(session, `<secret:session-${index + 1}>`);
  }
  const leaks = new Set([
    ...firstTrace.secretLeaks,
    ...secondTrace.secretLeaks,
  ]);
  return {
    transcripts: [
      sanitize(firstTrace.transcript, replacements, leaks),
      sanitize(secondTrace.transcript, replacements, leaks),
    ],
    secretLeaks: [...leaks],
  };
}

/** Wait for every peer and preserve the scenario error if cleanup also fails. */
export async function closeTeamPeers(
  exits: Promise<void>[],
  primary: unknown[],
) {
  const results = await Promise.allSettled(exits);
  const failures = results.flatMap((result) =>
    result.status === "rejected" ? [result.reason as unknown] : [],
  );
  if (failures.length) {
    throw new AggregateError(
      [...primary, ...failures],
      "Team peer cleanup failed",
    );
  }
}

async function drive(
  pair: [Client, Client],
  scenario: Scenario,
  origin: string,
  fixture: Fixture,
  secret: string,
  monitor: Monitor,
  disconnectHub: () => void,
): Promise<Trace> {
  const generation = randomInt(2, 65535);
  const configs = pair.map((client, side) => ({
    client,
    scenario,
    side,
    generation: generation + side,
    workspace: fixture.team.slug,
    origin,
    credential: side ? fixture.second.token : fixture.first.token,
    human: side ? "Reference Bob" : "Reference Alice",
    count: scenario === "load" ? 32 : scenario === "overload" ? 64 : 1,
  }));
  const first = startPeer(configs[0]!);
  let second: Peer | undefined;
  const primary: unknown[] = [];
  try {
    second = scenario === "overload" ? undefined : startPeer(configs[1]!);
    if (scenario === "load")
      await Promise.all([first.prepared(), second?.prepared()]);
    await Promise.all([first.ready(), second?.ready()]);
    const observations =
      scenario === "load" || scenario === "overload"
        ? await exercise([first, second], monitor)
        : await observeOverlap(first, second!);
    const isolated =
      scenario === "isolation"
        ? await isolation(
            first,
            second!,
            configs[0]!,
            fixture.isolated.slug,
            fixture.revoke,
          )
        : undefined;
    const metrics = monitor.metrics();
    const [firstTrace, secondTrace] = await Promise.all([
      first.finish(),
      second?.finish() ?? { transcript: [], secretLeaks: [] },
    ]);
    return {
      scenario,
      ...metrics,
      ...observations,
      ...(isolated ? { isolation: isolated } : {}),
      ...collectTranscripts(
        firstTrace,
        secondTrace,
        origin,
        fixture,
        secret,
        monitor,
      ),
    };
  } catch (error) {
    primary.push(error);
    throw error;
  } finally {
    // A detached daemon may pool HTTP sockets beyond relay EOF. OpenSSH
    // waits for forwarded connections even after its command has exited.
    disconnectHub();
    await closeTeamPeers(
      [first.close(), ...(second ? [second.close()] : [])],
      primary,
    );
  }
}
/** Run two independent MCP processes against one disposable restricted hub. */
export async function runTeam(
  pair: [Client, Client],
  scenario: Scenario,
): Promise<Trace> {
  if (!process.env.TEST_DATABASE_URL)
    throw new Error("A disposable TEST_DATABASE_URL is required");

  const owner = createTestPool();

  const secret = randomUUID();

  try {
    await runTestMigrations(owner);
    const pool = createAppPool();
    const config = loadConfig({
      DATABASE_URL: process.env.TEST_DATABASE_URL,
      BFF_INTERNAL_TOKEN: secret,
    });
    initContext({ pool, config });
    const hub = buildServer();
    hub.log.level = "silent";
    let monitor: Monitor;
    hub.addHook("onSend", async (request, reply, payload) => {
      if (request.headers.authorization)
        monitor.observe(
          request.routeOptions.url,
          request.body,
          reply.statusCode,
          payload,
          request.tenant,
        );
      return payload;
    });
    try {
      const fixture = await seedTeam(hub, secret);

      monitor = new Monitor(
        config.STALE_AFTER_SECONDS,
        fixture,
        scenario === "load",
      );
      const origin = await hub.listen({ host: "127.0.0.1", port: 0 });
      return await drive(pair, scenario, origin, fixture, secret, monitor, () =>
        hub.server.closeAllConnections(),
      );
    } finally {
      await hub.close();
      resetContext();
      await pool.end();
    }
  } finally {
    await owner.end();
  }
}
