/**
 * Tests for packages/hub/src/clientVersion.ts — the hub advertises the client
 * versions bundled alongside it in the monorepo (baked into the image at build
 * time): the npm package's and the native runtime's. Reading them must fail
 * open: a hub that cannot find one simply advertises nothing for it.
 */

import { describe, it, expect, beforeEach, afterEach } from "vitest";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  readLatestClientVersions,
  advertisedClientVersions,
} from "../src/clientVersion.js";

describe("readLatestClientVersions", () => {
  let dir: string;

  beforeEach(() => {
    dir = mkdtempSync(join(tmpdir(), "shepherd-clientver-"));
  });

  afterEach(() => {
    rmSync(dir, { recursive: true, force: true });
  });

  it("reads the npm and native versions from a package.json", () => {
    const file = join(dir, "package.json");
    writeFileSync(
      file,
      JSON.stringify({ name: "x", version: "1.2.3", nativeVersion: "0.4.0" }),
    );
    expect(readLatestClientVersions(file)).toEqual({
      npm: "1.2.3",
      native: "0.4.0",
    });
  });

  it("returns nulls when the file is missing", () => {
    expect(readLatestClientVersions(join(dir, "nope.json"))).toEqual({
      npm: null,
      native: null,
    });
  });

  it("returns nulls on malformed JSON", () => {
    const file = join(dir, "package.json");
    writeFileSync(file, "{ nope");
    expect(readLatestClientVersions(file)).toEqual({ npm: null, native: null });
  });

  it("returns null for a field that is absent or not a string", () => {
    const file = join(dir, "package.json");
    writeFileSync(file, JSON.stringify({ name: "x", version: 7 }));
    expect(readLatestClientVersions(file)).toEqual({ npm: null, native: null });
    writeFileSync(file, JSON.stringify({ version: "1.2.3" }));
    expect(readLatestClientVersions(file)).toEqual({
      npm: "1.2.3",
      native: null,
    });
  });
});

describe("advertisedClientVersions", () => {
  it("resolves the monorepo mcp-server package.json from the hub source tree", () => {
    // Guards the ../../mcp-server relative hop — the same layout the Docker
    // image reproduces under /app/packages/.
    const versions = advertisedClientVersions();
    expect(versions.npm).toMatch(/^\d+\.\d+\.\d+/);
    expect(versions.native).toMatch(/^\d+\.\d+\.\d+/);
  });
});
