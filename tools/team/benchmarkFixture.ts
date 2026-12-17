import { execFile } from "node:child_process";
import { randomInt, randomUUID } from "node:crypto";
import { chmod, copyFile, cp, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { isAbsolute, join } from "node:path";
import { promisify } from "node:util";
import { z } from "zod";
import { SyncRequest } from "../../packages/shared/src/contract.js";

const run = promisify(execFile);
const windows = process.platform === "win32";
/** The published baseline for all platforms. */
export const legacyVersion = "0.11.4";
const sessionBody = z.object({ sessionId: z.string().uuid() });

/** Simulate join, presence and sync without external traffic. */
export async function fixtureHub(credential: string) {
  const sessions = new Map<string, number>();
  let joins = 0;
  let reports = 0;
  const server = createServer(async (request, response) => {
    response.setHeader("Content-Type", "application/json");
    const reply = (status: number, body: object) => {
      response.writeHead(status);
      response.end(JSON.stringify(body));
    };
    if (request.headers.authorization !== "Bearer " + credential)
      return reply(401, {});
    try {
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const body: unknown = JSON.parse(Buffer.concat(chunks).toString());
      if (request.url === "/join") {
        if (
          !z
            .object({
              workspace: z.literal("memory"),
              human: z.string().min(1),
            })
            .safeParse(body).success
        ) {
          return reply(400, {});
        }
        const sessionId = randomUUID();
        sessions.set(sessionId, 0);
        return reply(200, { agentName: "fixture-" + ++joins, sessionId });
      }
      const { sessionId } = sessionBody.parse(body);
      const beats = sessions.get(sessionId);
      if (beats === undefined) return reply(404, {});
      if (request.url === "/sync") {
        const report = SyncRequest.parse(body).changeReport;
        if (
          report?.entries.some(
            (entry) =>
              entry.kind === "uncommitted" && entry.paths.includes("burst.txt"),
          )
        )
          reports++;
        return reply(200, {
          landscape: {
            conflicts: [],
            activeClaims: [],
            yourClaims: [],
            announcements: [],
            changeRecords: [],
          },
        });
      }
      if (request.url === "/heartbeat") {
        sessions.set(sessionId, beats + 1);
        return reply(200, { ok: true, announcements: [] });
      }
      if (request.url === "/leave") {
        sessions.delete(sessionId);
        return reply(200, { ok: true });
      }
      return reply(404, {});
    } catch {
      return reply(400, {});
    }
  });
  await new Promise<void>((ready, fail) => {
    server.once("error", fail);
    server.listen(0, "127.0.0.1", ready);
  });
  const address = server.address();
  if (!address || typeof address === "string")
    throw new Error("Fixture hub has no port");
  return {
    origin: "http://127.0.0.1:" + address.port,
    reports: () => reports,
    connected(count: number, beats: number) {
      return (
        sessions.size === count &&
        [...sessions.values()].every((value) => value >= beats)
      );
    },
    close() {
      server.close();
      server.closeAllConnections();
    },
    reset() {
      sessions.clear();
    },
  };
}

/** An executable with its fixed launch arguments. */
export type Command = { file: string; args: string[] };

/** Exercise the same pinned npm package for MCP and hook calls. */
export function npxCommand(command: string[]): Command {
  const args = [
    "--yes",
    "--package=@korso/shepherd@" + legacyVersion,
    "--",
    ...command,
  ];
  return windows
    ? { file: "cmd.exe", args: ["/d", "/c", "npx.cmd", ...args] }
    : { file: "npx", args };
}

/**
 * Isolate the test repository and launcher cache from the user's settings.
 * A legacy run gets one npm cache per slot of its largest simultaneous launch.
 */
export async function prepare(
  kind: "legacy" | "native",
  root: string,
  cwd: string,
  env: NodeJS.ProcessEnv,
  slots: number,
) {
  await run("git", ["init", "-qb", "main"], { cwd, env });
  await writeFile(
    join(cwd, ".shepherd"),
    JSON.stringify({ workspace: "memory" }),
  );
  await run("git", ["add", ".shepherd"], { cwd, env });
  await run(
    "git",
    [
      "-c",
      "user.name=Fixture",
      "-c",
      "user.email=fixture@example.invalid",
      "commit",
      "-qm",
      "memory fixture",
    ],
    { cwd, env },
  );
  await run("git", ["update-ref", "refs/remotes/origin/main", "HEAD"], {
    cwd,
    env,
  });
  if (kind === "native") {
    const binary = process.env.SHEPHERD_NATIVE_BIN;
    if (!binary || !isAbsolute(binary))
      throw new Error(
        "Set SHEPHERD_NATIVE_BIN to the absolute release executable path",
      );
    const nativePath = join(root, windows ? "shepherd.exe" : "shepherd");
    await copyFile(binary, nativePath);
    await chmod(nativePath, 0o700);
    env.SHEPHERD_GENERATION = String(randomInt(1, 65_536));
    return { command: { file: nativePath, args: ["mcp"] }, nativePath };
  }
  const warmed = join(root, "npm-cache");
  env.npm_config_cache = warmed;
  env.npm_config_userconfig = join(root, "user-npmrc");
  env.npm_config_globalconfig = join(root, "global-npmrc");
  env.npm_config_registry = "https://registry.npmjs.org";
  const warm = npxCommand(["node", "--version"]);
  await run(warm.file, warm.args, {
    cwd,
    env,
    timeout: 180_000,
    windowsHide: true,
  });
  env.npm_config_offline = "true";
  // Every npx lookup rewrites the package's cache index entry. On Windows a
  // rewrite while another npx reads it falls back to a non-atomic copy, so a
  // simultaneous launch can read nothing (ENOTCACHED offline) and write the
  // entry back empty for every later launch. Each simultaneous launch reads
  // its own copy of the warmed cache and resolves the package as a lone npx.
  const caches = await Promise.all(
    Array.from({ length: slots }, async (_, slot) => {
      const cache = join(root, "npm-cache-" + slot);
      await cp(warmed, cache, { recursive: true, preserveTimestamps: true });
      return cache;
    }),
  );
  env.npm_config_cache = caches[0];
  return {
    command: npxCommand(["shepherd-mcp"]),
    nativePath: undefined,
    caches,
  };
}
