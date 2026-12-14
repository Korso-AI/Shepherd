// After npm run build -w @korso/shepherd, run from the repository root.
import { spawn } from "node:child_process";
import process from "node:process";
import { randomUUID } from "node:crypto";
import { createServer } from "node:http";
import { createInterface } from "node:readline";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolve } from "node:path";
import { once } from "node:events";
const workItemId = "00000000-0000-4000-8000-000000000001";
const claim = {
  agentName: "other",
  human: "peer",
  intent: "check\nsource",
  workItemId,
  pathGlobs: ["src/**"],
  expiresAt: "later",
};
// A tool fetch marks the IDs delivered. Subsequent tools receive fresh IDs.
const announcements = (id) => [
  {
    id,
    fromAgentName: "peer",
    fromHuman: "person",
    targetAgentName: "agent-1",
    body: "hello\nthere",
    createdAt: "unknown",
  },
];
const landscape = {
  conflicts: [claim],
  activeClaims: [claim],
  yourClaims: [claim],
  announcements: announcements(2),
  changeRecords: [
    {
      agentName: "peer",
      human: "person",
      branch: "main",
      kind: "uncommitted",
      commitSha: null,
      message: null,
      paths: ["src/lib.rs"],
      authorIsLive: true,
      authorLastActiveAt: "unknown",
      updatedAt: "unknown",
    },
  ],
};
const responses = {
  work: { workItemId, landscape },
  sync: { landscape: { ...landscape, announcements: announcements(4) } },
  announce: { ok: true, announcementId: 3, announcements: announcements(5) },
  done: { ok: true, announcements: announcements(6) },
};
const hub = createServer((req, res) => {
  req.resume();
  res.setHeader("content-type", "application/json");
  res.end(
    JSON.stringify(
      req.url === "/join"
        ? { agentName: "agent-1", sessionId: randomUUID() }
        : (responses[req.url.slice(1)] ?? {}),
    ),
  );
});
hub.listen(0, "127.0.0.1");
await once(hub, "listening");
async function capture(state) {
  const cwd = mkdtempSync(resolve(tmpdir(), "shepherd-"));
  mkdirSync(resolve(cwd, ".git"));
  if (state === "linked")
    writeFileSync(resolve(cwd, ".shepherd"), '{"workspace":"fixture"}');
  const child = spawn(
    process.execPath,
    [resolve("packages/mcp-server/dist/index.js")],
    {
      cwd,
      env: {
        PATH: process.env.PATH,
        SystemRoot: process.env.SystemRoot,
        HOME: resolve(cwd, "home"),
        USERPROFILE: resolve(cwd, "home"),
        HUB_URL: "http://127.0.0.1:" + hub.address().port,
        TEAM_TOKEN: randomUUID(),
        WORKSPACE: "fixture",
        REPO: "fixture",
        BRANCH: "main",
        HUMAN: "tester",
        SHEPHERD_NO_AUTO_HOOKS: "1",
      },
    },
  );
  const lines = createInterface({ input: child.stdout })[
    Symbol.asyncIterator
  ]();
  let id = 0;
  const frames = [];
  async function send(method, params) {
    const request = { jsonrpc: "2.0", id: ++id, method, params };
    child.stdin.write(JSON.stringify(request) + "\n");
    for (;;) {
      const response = JSON.parse((await lines.next()).value);
      if (response.id === id) {
        frames.push({ request, response });
        return response.result;
      }
    }
  }
  const init = await send("initialize", {
    protocolVersion: "2025-06-18",
    clientInfo: { name: "claude-code", version: "1" },
    capabilities: {},
  });
  child.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n');
  const list = await send("tools/list", {});
  for (const [name, args] of [
    ["work", { intent: "check", pathGlobs: ["src/**"] }],
    ["sync", {}],
    ["announce", { target: "agent-2", body: "hello" }],
    ["done", { workItemId }],
    ["work", {}],
    ["work", { intent: 5, pathGlobs: [false], ttlSeconds: 0 }],
    ["work", { intent: "", pathGlobs: [] }],
    ["announce", { body: "ok", target: "x".repeat(257) }],
    ["done", { workItemId: "invalid" }],
    ["unknown", {}],
    ["decline", {}],
    ["unlink", {}],
    ["link", {}],
  ]) {
    await send("tools/call", { name, arguments: args });
  }
  child.stdin.end();
  await once(child, "exit");
  rmSync(cwd, { recursive: true });
  return { frames, init, list };
}
const linked = await capture("linked");
const dormant = await capture("dormant");
const write = (name, value) =>
  writeFileSync(
    "native/" + name + ".json",
    JSON.stringify(value, null, 2) + "\n",
  );
write("tests/legacy", {
  linked: linked.frames,
  dormant: dormant.frames,
  responses,
});
write("src/surface", {
  linked: linked.init.instructions,
  dormant: dormant.init.instructions,
  tools: linked.list.tools,
});
hub.close();
