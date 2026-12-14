import { createHash } from "node:crypto";
import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { resolve, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { z } from "zod";

const configSchema = z.object({
  client: z.enum(["legacy", "native"]),
  scenario: z.enum(["overlap", "isolation", "mixed", "load"]),
  home: z.string().min(1),
  clone: z.string().min(1),
  origin: z.string().url(),
  credential: z.string().min(1),
  human: z.string().min(1),
});

/** Private initial stdin frame sent to an independently provisioned peer. */
export type PeerConfig = z.infer<typeof configSchema>;

/** MCP request and response frames captured by a peer. */
export type PeerTrace = { transcript: unknown[]; secretLeaks: string[] };

const toolCommand = z.object({
  name: z.enum(["work", "sync", "announce", "done"]),
  arguments: z.record(z.unknown()),
});
const rpcResponse = z
  .object({
    jsonrpc: z.literal("2.0"),
    id: z.number().optional(),
    result: z.unknown(),
    error: z.unknown(),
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

function privateEnvironment(config: PeerConfig): NodeJS.ProcessEnv {
  return {
    ...fixtureEnvironment(config.home),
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
): Promise<unknown> {
  const timeout = new AbortController();
  const expired = delay(15_000, undefined, { signal: timeout.signal }).then(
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
  config: Pick<PeerConfig, "credential" | "origin" | "home" | "clone">,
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

async function drivePeer(
  config: PeerConfig,
  commands: AsyncIterator<string>,
): Promise<PeerTrace> {
  if (config.client !== "legacy")
    throw new Error("Native peer launch is not implemented");
  const child = spawn(process.execPath, [legacy], {
    cwd: config.clone,
    env: privateEnvironment(config),
  });
  const closed = new Promise<void>((resolveClose) =>
    child.once("close", () => resolveClose()),
  );
  child.on("error", () => child.stdout.destroy());
  child.stdin.on("error", () => child.stdout.destroy());
  // The MCP client's diagnostics may contain local paths or opaque values.
  child.stderr.resume();
  const transcript: unknown[] = [];
  const redact = frameRedactor(config);
  const mcp = mcpConnection(child, transcript);
  try {
    const initialized = await mcp.request("initialize", {
      protocolVersion: "2025-03-26",
      capabilities: {},
      clientInfo: { name: "team-reference", version: "1.0.0" },
    });
    const identity = z.object({
      serverInfo: z.object({ version: z.literal("0.11.4") }),
    });
    if (!identity.safeParse(initialized).success)
      throw new Error("Expected legacy MCP version 0.11.4");
    mcp.notify("notifications/initialized");
    await mcp.request("tools/list");
    writeFrame({ ready: true });

    while (true) {
      const frame = await readFrame(commands, "Scenario driver");
      if (frame === "finish") {
        const clean = z.array(z.unknown()).parse(redact.scrub(transcript));
        return { transcript: clean, secretLeaks: redact.issues() };
      }
      const command = toolCommand.safeParse(frame);
      if (!command.success)
        throw new Error("Scenario driver sent an invalid tool command");
      const args = command.data.arguments;
      if (command.data.name === "done")
        args.workItemId = redact.claimId(args.workItemId);
      const result = toolResult.safeParse(
        await mcp.request("tools/call", command.data),
      );
      if (!result.success)
        throw new Error("MCP client sent an invalid tool result");
      if (command.data.name === "work") {
        for (const { text } of result.data.content) redact.recordClaim(text);
      }
      writeFrame({ result: redact.scrub(result.data) });
    }
  } finally {
    child.stdin.end();
    const kill = setTimeout(() => child.kill(), 2_000);
    await closed;
    clearTimeout(kill);
  }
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
