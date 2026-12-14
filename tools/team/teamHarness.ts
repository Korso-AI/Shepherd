import { randomUUID } from "node:crypto";
import { execFileSync, spawn } from "node:child_process";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import {
  CreateWorkspaceResponse,
  InviteResponse,
  JoinResponse,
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
  fixtureEnvironment,
  readFrame,
  toolResult,
  type PeerConfig,
} from "./peer.js";

/** The launch options used by the coordination baseline and its native successor. */
export type Client = PeerConfig["client"];
/** Team scenario selected by the reference or release check. */
export type Scenario = PeerConfig["scenario"];
/** Observations and normalized MCP traffic from a team scenario. */
export type Trace = {
  bothClaimed: boolean;
  conflict: boolean;
  releaseVisible: boolean;
  commitVisible: boolean;
  announcementVisible: boolean;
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
  const child = spawn(process.execPath, ["--import", "tsx", peerEntry], {
    stdio: ["pipe", "pipe", "ignore"],
  });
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
    const frame = schema.safeParse(await readFrame(lines, "Team peer"));
    if (!frame.success)
      throw new Error("Team peer failed or returned an unexpected frame");
    return frame.data;
  }
  const deadline = setTimeout(() => child.stdin.end(), 38_000);
  send(config);
  return {
    async ready() {
      await receive(readyFrame);
    },
    async call(name: "work" | "sync" | "announce" | "done", args = {}) {
      send({ name, arguments: args });
      const { result } = await receive(resultFrame);
      if (result.isError) throw new Error(`Team peer tool failed: ${name}`);
      return result.content.map(({ text }) => text).join("\n");
    },
    async finish() {
      send("finish");
      return receive(transcriptFrame);
    },
    async close() {
      clearTimeout(deadline);
      child.stdin.end();
      const kill = setTimeout(() => child.kill(), 3_000);
      await closed;
      clearTimeout(kill);
      if (child.exitCode !== 0)
        throw new Error("Team peer exited unsuccessfully");
    },
  };
}

function git(path: string, ...args: string[]) {
  execFileSync("git", ["-C", path, ...args], {
    stdio: "pipe",
    env: fixtureEnvironment(path),
  });
}

async function createClones(root: string, workspace: string) {
  const seed = join(root, "seed");
  await mkdir(join(seed, "src"), { recursive: true });
  git(seed, "init", "-b", "main");
  await writeFile(
    join(seed, ".shepherd"),
    JSON.stringify({ workspace }) + "\n",
  );
  await writeFile(join(seed, file), "Initial version\n");
  commit(seed, "Initial commit");
  const first = join(root, "clone a");
  const second = join(root, "clone b");
  for (const [clone, branch] of [
    [first, "agent-a"],
    [second, "agent-b"],
  ]) {
    git(root, "clone", "--no-local", seed, clone);
    git(
      clone,
      "remote",
      "set-url",
      "origin",
      "https://example.invalid/reference/team.git",
    );
    git(clone, "checkout", "-b", branch);
  }
  return [first, second] as const;
}

function commit(clone: string, subject: string) {
  git(clone, "add", "--force", ".");
  git(
    clone,
    "-c",
    "user.name=Reference Agent",
    "-c",
    "user.email=agent@example.invalid",
    "-c",
    "commit.gpgsign=false",
    "-c",
    "core.hooksPath=.",
    "commit",
    "-m",
    subject,
  );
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
  return { team, isolated, invite, first, second };
}

type Peer = ReturnType<typeof startPeer>;

async function observeOverlap(first: Peer, second: Peer, firstClone: string) {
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

  await writeFile(join(firstClone, file), "Committed by peer A\n");
  commit(firstClone, commitSubject);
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

/** Run two independent MCP processes against one disposable restricted hub. */
export async function runTeam(
  pair: [Client, Client],
  scenario: Scenario,
): Promise<Trace> {
  if (!process.env.TEST_DATABASE_URL)
    throw new Error("A disposable TEST_DATABASE_URL is required");
  if (scenario !== "overlap")
    throw new Error("Only the overlap baseline is implemented");
  const owner = createTestPool();
  const root = await mkdtemp(join(tmpdir(), "shepherd team "));
  const secret = randomUUID();
  const sessions = new Set<string>();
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
    hub.addHook("onSend", async (request, _reply, payload) => {
      if (request.routeOptions.url === "/join" && typeof payload === "string") {
        const parsed = JoinResponse.safeParse(JSON.parse(payload));
        if (parsed.success) sessions.add(parsed.data.sessionId);
      }
      return payload;
    });
    try {
      const fixture = await seedTeam(hub, secret);
      const [firstClone, secondClone] = await createClones(
        root,
        fixture.team.slug,
      );
      const firstHome = join(root, "home a");
      const secondHome = join(root, "home b");
      await Promise.all([mkdir(firstHome), mkdir(secondHome)]);
      const origin = await hub.listen({ host: "127.0.0.1", port: 0 });
      const first = startPeer({
        client: pair[0],
        scenario,
        home: firstHome,
        clone: firstClone,
        origin,
        credential: fixture.first.token,
        human: "Reference Alice",
      });
      const second = startPeer({
        client: pair[1],
        scenario,
        home: secondHome,
        clone: secondClone,
        origin,
        credential: fixture.second.token,
        human: "Reference Bob",
      });
      try {
        await Promise.all([first.ready(), second.ready()]);
        const observations = await observeOverlap(first, second, firstClone);
        const [firstTrace, secondTrace] = await Promise.all([
          first.finish(),
          second.finish(),
        ]);
        const replacements = new Map([
          [root, "<local-root>"],
          [origin, "<hub-origin>"],
          [secret, "<secret:bff>"],
          [fixture.invite.code, "<secret:invite>"],
          [fixture.first.token, "<secret:peer-a>"],
          [fixture.second.token, "<secret:peer-b>"],
        ]);
        for (const [index, session] of [...sessions].entries()) {
          replacements.set(session, `<secret:session-${index + 1}>`);
        }
        const leaks = new Set([
          ...firstTrace.secretLeaks,
          ...secondTrace.secretLeaks,
        ]);
        return {
          ...observations,
          transcripts: [
            sanitize(firstTrace.transcript, replacements, leaks),
            sanitize(secondTrace.transcript, replacements, leaks),
          ],
          secretLeaks: [...leaks],
        };
      } finally {
        await Promise.all([first.close(), second.close()]);
      }
    } finally {
      await hub.close();
      resetContext();
      await pool.end();
    }
  } finally {
    await owner.end();
    await rm(root, { recursive: true, force: true });
  }
}
