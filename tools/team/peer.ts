import { tmpdir } from "node:os";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import {
  execFileSync,
  spawn,
  type ChildProcessWithoutNullStreams,
} from "node:child_process";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { resolve, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { z } from "zod";
import { PACKAGE_VERSION } from "../../packages/mcp-server/src/version.js";

const configSchema = z.object({
  client: z.enum(["legacy", "native"]),
  scenario: z.enum(["overlap", "isolation", "mixed", "load", "overload"]),
  workspace: z.string().min(1),
  side: z.number().int().min(0).max(1),
  generation: z.number().int().positive().max(65535),
  count: z.number().int().positive().max(64),
  origin: z
    .string()
    .url()
    .regex(/^http:\/\/127\.0\.0\.1:\d+$/),
  credential: z.string().min(1),
  human: z.string().min(1),
});

/** Private initial stdin frame sent to an independently provisioned peer. */
export type PeerConfig = z.infer<typeof configSchema>;

/** MCP request and response frames captured by a peer. */
export type PeerTrace = { transcript: unknown[]; secretLeaks: string[] };

const toolCommand = z.object({
  index: z.number().int().nonnegative(),
  name: z.enum(["work", "sync", "announce", "done"]),
  arguments: z.record(z.string(), z.unknown()),
});
const rpcResponse = z
  .object({
    jsonrpc: z.literal("2.0"),
    id: z.number().optional(),
    result: z.unknown().optional(),
    error: z.unknown().optional(),
  })
  .passthrough();
export const toolResult = z.object({
  isError: z.boolean().optional(),
  content: z
    .array(z.object({ type: z.literal("text"), text: z.string() }))
    .min(1),
});

const here = dirname(fileURLToPath(import.meta.url));
const legacy = resolve(here, "../../packages/mcp-server/dist/index.js");

/** Isolate fixture processes from ambient credentials and Git configuration. */
export function fixtureEnvironment(home: string): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (
      /^(path|pathext|systemroot|windir|tmp|temp|tmpdir|comspec|ld_library_path)$/i.test(
        key,
      )
    ) {
      env[key] = value;
    }
  }
  return {
    ...env,
    HOME: home,
    USERPROFILE: home,
    APPDATA: join(home, "AppData", "Roaming"),
    LOCALAPPDATA: join(home, "AppData", "Local"),
    XDG_CONFIG_HOME: join(home, ".config"),
    XDG_DATA_HOME: join(home, ".local", "share"),
    GIT_CONFIG_NOSYSTEM: "1",
    GIT_CONFIG_GLOBAL: join(home, "gitconfig"),
    GIT_TEMPLATE_DIR: join(home, "git-template"),
  };
}

type Local = PeerConfig & { home: string; clone: string };
function privateEnvironment(config: Local): NodeJS.ProcessEnv {
  return {
    ...fixtureEnvironment(config.home),
    SHEPHERD_GENERATION: String(config.generation),
    HUB_URL: config.origin,
    SHEPHERD_TOKEN: config.credential,
    SHEPHERD_INBOX_DIR: join(config.home, "inbox"),
    SHEPHERD_NO_AUTO_HOOKS: "1",
    BASE_BRANCH: "origin/main",
    HUMAN: config.human,
    PROGRAM: "team-reference",
  };
}

/** Read the next JSON-lines frame without including input data in errors. */
export async function readFrame(
  lines: AsyncIterator<string>,
  source: string,
  timeoutMs = 15000,
): Promise<unknown> {
  const timeout = new AbortController();
  const expired = delay(timeoutMs, undefined, { signal: timeout.signal }).then(
    () => {
      throw new Error(`${source} timed out waiting for its next frame`);
    },
  );
  const item = await Promise.race([lines.next(), expired]).finally(() =>
    timeout.abort(),
  );
  if (item.done) throw new Error(`${source} closed before its next frame`);
  try {
    return JSON.parse(item.value);
  } catch {
    throw new Error(`${source} sent an invalid JSON frame`);
  }
}

function mcpConnection(
  child: ChildProcessWithoutNullStreams,
  transcript: unknown[],
) {
  const lines = createInterface({ input: child.stdout })[
    Symbol.asyncIterator
  ]();
  let id = 0;
  function send(frame: unknown) {
    transcript.push(frame);
    child.stdin.write(JSON.stringify(frame) + "\n");
  }
  return {
    notify(method: string) {
      send({ jsonrpc: "2.0", method });
    },
    async request(method: string, params?: unknown) {
      const requestId = ++id;
      send({ jsonrpc: "2.0", id: requestId, method, params });
      for (;;) {
        const parsed = rpcResponse.safeParse(
          await readFrame(lines, "MCP client"),
        );
        if (!parsed.success)
          throw new Error("MCP client sent an invalid response");
        const frame = parsed.data;
        transcript.push(frame);
        if (frame.id !== requestId) continue;
        if (frame.error !== undefined || frame.result === undefined) {
          throw new Error(`MCP request failed: ${method}`);
        }
        return frame.result;
      }
    },
  };
}

const uuid = /\b[\da-f]{8}-[\da-f]{4}-[\da-f]{4}-[\da-f]{4}-[\da-f]{12}\b/gi;
const claimLine = /^Work claimed \(workItemId: ([\da-f-]{36})\)/i;

/** Replace capabilities before any MCP-derived data crosses the peer's stdout. */
export function frameRedactor(
  config: Pick<Local, "credential" | "origin" | "home" | "clone">,
) {
  const leaks = new Set<string>();
  const claims = new Map<string, string>();
  function scrub(frame: unknown): unknown {
    let json = JSON.stringify(frame);
    const credential = JSON.stringify(config.credential).slice(1, -1);
    if (json.includes(credential)) {
      leaks.add("peer credential");
      json = json.replaceAll(credential, "<secret:credential>");
    }
    json = json.replace(/\bshp_[\w-]{43,}(?![\w-])/g, () => {
      leaks.add("agent credential");
      return "<secret:credential>";
    });
    json = json.replace(uuid, (value) => {
      const claim = claims.get(value);
      if (claim) return claim;
      leaks.add("unexpected UUID");
      return "<secret:uuid>";
    });
    for (const [value, label] of [
      [config.home, "<peer-home>"],
      [config.clone, "<peer-clone>"],
      [config.origin, "<hub-origin>"],
    ]) {
      json = json.replaceAll(JSON.stringify(value).slice(1, -1), label);
    }
    return JSON.parse(json);
  }
  return {
    scrub,
    recordClaim(text: string) {
      const id = claimLine.exec(text.replace(/^You are [^\n]+\.\n\n/, ""))?.[1];
      if (id && z.string().uuid().safeParse(id).success) {
        claims.set(
          id,
          `claim-${createHash("sha256").update(id).digest("hex").slice(0, 16)}`,
        );
      }
    },
    claimId(alias: unknown) {
      for (const [id, label] of claims) if (label === alias) return id;
      throw new Error("Scenario driver supplied an unknown claim");
    },
    issues() {
      return [...leaks];
    },
  };
}

function writeFrame(frame: unknown): void {
  process.stdout.write(JSON.stringify(frame) + "\n");
}

function git(path: string, ...args: string[]) {
  execFileSync("git", ["-C", path, ...args], {
    stdio: "pipe",
    env: fixtureEnvironment(path),
  });
}

async function createClone(root: string, workspace: string, side: number) {
  const seed = join(root, "seed");
  await mkdir(join(seed, "src"), { recursive: true });
  git(seed, "init", "-b", "main");
  await writeFile(
    join(seed, ".shepherd"),
    JSON.stringify({ workspace }) + "\n",
  );
  await writeFile(join(seed, file), "Initial version\n");
  commit(seed, "Initial commit");
  const clone = join(root, "team clone");
  const branch = side ? "agent-b" : "agent-a";
  git(root, "clone", "--no-local", seed, clone);
  git(
    clone,
    "remote",
    "set-url",
    "origin",
    "https://example.invalid/reference/team.git",
  );
  git(clone, "checkout", "-b", branch);
  return clone;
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

/** Capture exit status from launch through EOF, including premature exits. */
export function watchRelay(child: ChildProcessWithoutNullStreams) {
  const closed = new Promise<void>((resolveClose) =>
    child.once("close", () => resolveClose()),
  );
  return async (timeoutMs = 5000) => {
    const premature =
      child.exitCode !== null ||
      child.signalCode !== null ||
      child.stdin.destroyed;
    child.stdin.end();
    let timedOut = false;
    const kill = setTimeout(() => {
      timedOut = true;
      child.kill("SIGKILL");
      // A leaked daemon pipe can otherwise keep the close event pending
      // even after the relay itself exits.
      child.stdout.destroy();
      child.stderr.destroy();
      child.stdin.destroy();
    }, timeoutMs);
    await closed;
    clearTimeout(kill);
    if (
      premature ||
      timedOut ||
      child.exitCode !== 0 ||
      child.signalCode !== null
    )
      throw new Error("MCP child exited unexpectedly or timed out");
  };
}

function launch(config: Local, transcript: unknown[]) {
  const native =
    process.env.SHEPHERD_NATIVE_BIN ??
    resolve(
      here,
      "../../native/target/release",
      process.platform === "win32" ? "shepherd.exe" : "shepherd",
    );
  const child = spawn(
    config.client === "native" ? native : process.execPath,
    config.client === "native" ? ["mcp"] : [legacy],
    {
      cwd: config.clone,
      env: privateEnvironment(config),
    },
  );
  child.on("error", () => child.stdout.destroy());
  child.stdin.on("error", () => child.stdout.destroy());
  // The MCP client's diagnostics may contain local paths or opaque values.
  child.stderr.resume();

  const mcp = mcpConnection(child, transcript);
  return { mcp, close: watchRelay(child) };
}

async function initialize(
  { mcp }: ReturnType<typeof launch>,
  client: PeerConfig["client"],
) {
  const initialized = await mcp.request("initialize", {
    protocolVersion: "2025-03-26",
    capabilities: {},
    clientInfo: { name: "team-reference", version: "1.0.0" },
  });
  const identity = z.object({
    serverInfo: z.object({
      version: client === "legacy" ? z.literal(PACKAGE_VERSION) : z.string().min(1),
    }),
  });
  if (!identity.safeParse(initialized).success)
    throw new Error("Unexpected MCP version");
  mcp.notify("notifications/initialized");
  await mcp.request("tools/list");
}
/** Synthetic join label for correlating overload denials with actual relays. */
export function overloadHuman(index: number) {
  return "Overload Alice " + index;
}
const file = "src/reference.txt";
async function drivePeer(
  config: PeerConfig,
  commands: AsyncIterator<string>,
): Promise<PeerTrace> {
  const home = await mkdtemp(join(tmpdir(), "shepherd-peer-"));
  const peers: ReturnType<typeof launch>[] = [];
  try {
    const clone = await createClone(home, config.workspace, config.side);
    // A slow remote checkout must not serialize the two cold starts.
    if (config.scenario === "load") {
      writeFrame({ prepared: true });
      if ((await readFrame(commands, "Launch barrier", 45000)) !== "start")
        throw new Error("Missing launch barrier");
    }
    const local = { ...config, home, clone };
    const transcript: unknown[] = [];
    const redact = frameRedactor(local);
    for (let i = 0; i < config.count; i++)
      peers.push(
        launch(
          config.scenario === "overload"
            ? { ...local, human: overloadHuman(i) }
            : local,
          transcript,
        ),
      );
    await Promise.all(peers.map((peer) => initialize(peer, config.client)));
    writeFrame({ ready: true });
    while (true) {
      const item = await commands.next();
      if (item.done) throw new Error("driver closed");
      const frame: unknown = JSON.parse(item.value);
      if (frame === "sync-all" && config.scenario === "overload") {
        // A single burst keeps the overload independent of sequential Git
        // latency and the hub's one-per-second refill while testing it.
        const results = await Promise.all(
          peers.map(async ({ mcp }) =>
            toolResult.parse(
              await mcp.request("tools/call", { name: "sync", arguments: {} }),
            ),
          ),
        );
        writeFrame(redact.scrub(results));
        continue;
      }
      if (frame === "commit") {
        await writeFile(join(clone, file), "Committed by peer A\n");
        commit(clone, "Implement reference file change");
        writeFrame({ ready: true });
        continue;
      }
      if (frame === "finish") {
        const clean = z.array(z.unknown()).parse(redact.scrub(transcript));
        return { transcript: clean, secretLeaks: redact.issues() };
      }
      const command = toolCommand.safeParse(frame);
      if (!command.success)
        throw new Error("Scenario driver sent an invalid tool command");
      const { index, ...params } = command.data;
      const { mcp } = peers[index]!;
      const args = params.arguments;
      if (command.data.name === "done")
        args.workItemId = redact.claimId(args.workItemId);
      const result = toolResult.safeParse(
        await mcp.request("tools/call", params),
      );
      if (!result.success)
        throw new Error("MCP client sent an invalid tool result");
      if (command.data.name === "work") {
        for (const { text } of result.data.content) redact.recordClaim(text);
      }
      writeFrame({ result: redact.scrub(result.data) });
    }
  } finally {
    await closeRelays(peers, home);
  }
}
async function closeRelays(peers: ReturnType<typeof launch>[], home: string) {
  const exits = await Promise.allSettled(peers.map((peer) => peer.close()));
  await rm(home, { recursive: true, force: true, maxRetries: 5 });
  if (exits.some((exit) => exit.status === "rejected"))
    throw new Error("MCP cleanup failed");
}
/** Run the same stdin/stdout scenario driver on a local or remote peer host. */
export async function runPeer(config: PeerConfig): Promise<PeerTrace> {
  return drivePeer(
    config,
    createInterface({ input: process.stdin })[Symbol.asyncIterator](),
  );
}

async function main(): Promise<void> {
  const input = createInterface({ input: process.stdin });
  try {
    const commands = input[Symbol.asyncIterator]();
    const config = configSchema.safeParse(
      await readFrame(commands, "Scenario driver"),
    );
    if (!config.success)
      throw new Error("Scenario driver sent an invalid peer config");
    writeFrame(await drivePeer(config.data, commands));
  } finally {
    input.close();
  }
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  void main().catch(() => {
    writeFrame({ failed: true });
    process.exitCode = 1;
  });
}
