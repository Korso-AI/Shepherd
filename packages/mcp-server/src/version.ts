import { createRequire } from "node:module";

/**
 * This package's manifest, read at runtime so its versions can never go stale
 * (the MCP handshake previously hardcoded "0.1.0"). Both src/ (tsx dev) and
 * the bundled dist/ sit one level below the package root, so the relative
 * require resolves identically from either. Fail-open to "0.0.0" — a version
 * string is never worth crashing the server over.
 */
const manifest = ((): { version?: string; nativeVersion?: string } => {
  try {
    return createRequire(import.meta.url)("../package.json") as {
      version?: string;
      nativeVersion?: string;
    };
  } catch {
    return {};
  }
})();

/** The npm package version this client runs. */
export const PACKAGE_VERSION: string = manifest.version ?? "0.0.0";

/**
 * The native runtime release `shepherd install` downloads. It sits in
 * package.json beside the npm version because the hub reads that file to
 * advertise the latest version of each runtime (hub/src/clientVersion.ts).
 */
export const NATIVE_VERSION: string = manifest.nativeVersion ?? "0.0.0";
