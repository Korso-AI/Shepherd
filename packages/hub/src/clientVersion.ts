/**
 * The client versions this hub advertises on join, read from the monorepo's
 * own mcp-server package.json: `version` is the npm client's, `nativeVersion`
 * the native runtime release that this npm version's `shepherd install`
 * downloads. The two are versioned apart, so each client compares itself only
 * against its own. Because the hub deploys from the same commit that tags a
 * client release, the file sitting next to the hub IS the latest published
 * version — no registry lookup, no release-step bookkeeping.
 *
 * The relative hop works in both layouts:
 *   dev:  packages/hub/src/clientVersion.ts -> packages/mcp-server/package.json
 *   prod: /app/packages/hub/dist/clientVersion.js -> /app/packages/mcp-server/package.json
 * (the Dockerfile copies that package.json into the runtime image).
 *
 * Fails open: a missing or unreadable file, or a missing field, advertises
 * nothing for that runtime, and its clients stay quiet.
 */

import fs from "fs";
import path from "path";
import { fileURLToPath } from "url";

const CLIENT_PACKAGE_JSON = path.resolve(
  path.dirname(fileURLToPath(import.meta.url)),
  "..",
  "..",
  "mcp-server",
  "package.json",
);

/** The latest version of each client runtime; null when unknown. */
export interface ClientVersions {
  npm: string | null;
  native: string | null;
}

export function readLatestClientVersions(
  file: string = CLIENT_PACKAGE_JSON,
): ClientVersions {
  let parsed: unknown;
  try {
    parsed = JSON.parse(fs.readFileSync(file, "utf8"));
  } catch {
    // Missing or unreadable — advertise nothing.
  }
  const field = (name: string): string | null => {
    const value: unknown =
      typeof parsed === "object" && parsed !== null
        ? (parsed as Record<string, unknown>)[name]
        : undefined;
    return typeof value === "string" ? value : null;
  };
  return { npm: field("version"), native: field("nativeVersion") };
}

let cached: ClientVersions | undefined;

/** Memoized: the versions cannot change without a redeploy. */
export function advertisedClientVersions(): ClientVersions {
  cached ??= readLatestClientVersions();
  return cached;
}
