import { execFileSync } from "node:child_process";
import { createPublicKey } from "node:crypto";
import { chmod, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { parse } from "smol-toml";
import { releaseTarget, verifyArtifact } from "./nativeRelease.js";
import { NATIVE_VERSION, PACKAGE_VERSION } from "./version.js";

// Pin the signing identity independently of the release asset server.
const key = `-----BEGIN PUBLIC KEY-----
MCowBQYDK2VwAyEA67RJM8vnT3ryhqXZIg5o2oPIiLoHUw3U0dVk1nEqGf8=
-----END PUBLIC KEY-----`;
const version = NATIVE_VERSION;
const files = {
  codex: ".codex/config.toml",
  claude: ".claude.json",
  cursor: ".cursor/mcp.json",
  pi: ".pi/agent/mcp.json",
};

export async function configuredClients(home: string) {
  const clients: string[] = [];
  for (const [client, file] of Object.entries(files)) {
    try {
      const raw = await readFile(join(home, file), "utf8");
      const servers =
        client === "codex"
          ? parse(raw).mcp_servers
          : JSON.parse(raw)?.mcpServers;
      if (servers && Object.hasOwn(servers, "shepherd")) clients.push(client);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "ENOENT") {
        throw new Error(
          `Cannot read ${file}. Specify the clients to install explicitly or repair this file.`,
          { cause: error },
        );
      }
    }
  }
  return clients;
}

async function download(name: string, limit: number) {
  const url = `https://github.com/Korso-AI/Shepherd/releases/download/native-v${version}/${name}`;
  const response = await fetch(url, { signal: AbortSignal.timeout(90000) });
  if (!response.ok || !response.body)
    throw new Error(
      `Cannot download ${name} (HTTP ${response.status}). Keep the npm launcher.`,
    );
  const chunks: Uint8Array[] = [];
  let size = 0;
  for await (const chunk of response.body) {
    size += chunk.length;
    if (size > limit)
      throw new Error("Shepherd release asset exceeds size limit");
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

// The Linux executables are built on Ubuntu 24.04 and import GLIBC_2.39 symbols.
export function requireGlibc(value: unknown) {
  const match = typeof value === "string" && /^(\d+)\.(\d+)/.exec(value);
  if (
    match &&
    (Number(match[1]) > 2 || (Number(match[1]) === 2 && Number(match[2]) >= 39))
  )
    return;
  throw new Error(
    `Native Shepherd ${version} needs glibc 2.39 or newer on Linux. Keep the npm launcher.`,
  );
}

/** Only an explicit install command downloads a binary or edits client settings. */
export async function installNative(args: string[]) {
  const restore =
    args.length === 2 &&
    args[0] === "--restore" &&
    /^[a-f0-9]{32}$/.test(args[1]!);
  if (!restore && args.some((name) => !Object.hasOwn(files, name)))
    throw new Error(
      "Usage: shepherd install [codex claude cursor pi] or shepherd install --restore ID",
    );
  const clients = args.length ? args : await configuredClients(homedir());
  if (!clients.length)
    throw new Error(
      "No existing Shepherd clients found. Configure a hub and token first.",
    );
  const target = releaseTarget(process.platform + "-" + process.arch);
  if (process.platform === "linux") {
    const report = process.report.getReport() as {
      header?: { glibcVersionRuntime?: string };
    };
    requireGlibc(report.header?.glibcVersionRuntime);
  }
  const name = `shepherd-${version}-${target}${process.platform === "win32" ? ".exe" : ""}`;
  const manifest = JSON.parse(
    (await download(name + ".manifest.json", 4096)).toString("utf8"),
  );
  const dir = await mkdtemp(join(tmpdir(), "shepherd-install-"));
  const path = join(dir, name);
  try {
    await writeFile(path, await download(name, 64 * 1024 * 1024), {
      mode: 0o600,
      flag: "wx",
    });
    if (
      !(await verifyArtifact(path, {
        signed: manifest,
        version,
        target,
        publicKey: createPublicKey(key),
      }))
    )
      throw new Error("Shepherd release verification failed");
    await chmod(path, 0o700);
    const output = execFileSync(path, ["install", ...clients], {
      stdio: ["ignore", "pipe", "inherit"],
      encoding: "utf8",
      windowsHide: true,
    });
    process.stdout.write(
      output.replace(
        "Restore with shepherd install",
        `Restore with npx -y @korso/shepherd@${PACKAGE_VERSION} install`,
      ),
    );
  } finally {
    await rm(dir, { recursive: true, force: true, maxRetries: 3 });
  }
}
