import {
  createPrivateKey,
  createPublicKey,
  sign,
  type KeyObject,
} from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { basename, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { z } from "zod";
import { onSchedule, summarize } from "./measure.js";

import {
  release,
  document,
  type SignedManifest,
  payload,
  digest,
  verifyArtifact,
  releaseTarget,
} from "../../packages/mcp-server/src/nativeRelease.js";
export {
  verifyArtifact,
  releaseTarget,
} from "../../packages/mcp-server/src/nativeRelease.js";

/** Sign the digest and its release coordinates with the protected release key. */
export async function signArtifact(
  path: string,
  version: string,
  target: SignedManifest["target"],
  key: KeyObject,
) {
  if (key.asymmetricKeyType !== "ed25519" || key.type !== "private")
    throw new Error("Expected Ed25519 signing key");
  const sha256 = await digest(path);
  const signature = sign(null, payload(version, target, sha256), key).toString(
    "base64",
  );
  return document.parse({ version, target, sha256, signature });
}

const duration = z.number().finite().positive();
const report = z.object({
  kind: z.enum(["legacy", "native"]),
  os: z.string(),
  arch: z.string(),
  metric: z.string().min(1),
  quick: z.literal(false),
  intervalMs: z.literal(1000),
  windowMs: z.literal(300000),
  warmupMs: z.number().min(120000),
  executableSha256: z.string().optional(),
  cases: z
    .array(
      z.object({
        agents: z.number(),
        medianMiB: duration,
        peakMiB: duration,
        startupMs: duration,
        cpuMs: z.number().nonnegative(),
        latencyMs: z.array(duration),
        gitReports: z.number(),
        gitBurstMs: duration,
        hookBurstMs: duration,
        churnMs: z.array(duration).length(3),
        offsetsMs: z.array(duration).length(300),
        samples: z.array(z.array(z.number().int().nonnegative())).length(300),
        privateSamples: z
          .array(z.array(z.number().int().nonnegative()))
          .length(5)
          .optional(),
        transientCounts: z.array(z.number().int().nonnegative()).length(300),
      }),
    )
    .length(4),
});

/** Require matched five-minute runs and at least a halving of memory at 32. */
export function checkEvidence(
  legacy: unknown,
  native: unknown,
  target: string,
  hash: string,
) {
  const baseline = report.parse(legacy);
  const candidate = report.parse(native);
  if (
    baseline.kind !== "legacy" ||
    candidate.kind !== "native" ||
    candidate.executableSha256 !== hash ||
    baseline.metric !== candidate.metric
  )
    throw new Error("Mismatched benchmark evidence");
  for (const run of [baseline, candidate]) {
    if (run.os + "-" + run.arch !== target)
      throw new Error("Unexpected benchmark platform");
    for (const [index, item] of run.cases.entries()) {
      const totals = summarize(item.samples);
      const minimum = run.kind === "native" ? item.agents + 1 : item.agents * 2;
      if (
        target.startsWith("darwin-") &&
        (run.metric !== "macOS ri_phys_footprint" ||
          !item.privateSamples ||
          item.privateSamples.some(
            (row) => row.length !== item.samples[0]!.length,
          ))
      ) {
        throw new Error("Incomplete Mac private memory sweeps");
      }
      if (
        totals.medianMiB !== item.medianMiB ||
        totals.peakMiB !== item.peakMiB ||
        item.samples.some(
          (sample) =>
            sample.length < minimum ||
            sample.length !== item.samples[0]!.length,
        ) ||
        item.agents !== [1, 8, 32, 64][index] ||
        item.latencyMs.length !== item.agents ||
        item.gitReports !== Math.min(4, item.agents) ||
        item.peakMiB < item.medianMiB ||
        item.offsetsMs.some((ms, i) => !onSchedule(i + 1, ms))
      )
        throw new Error("Incomplete benchmark case");
    }
  }
  const median = candidate.cases[2]!.medianMiB;
  if (
    target.startsWith("darwin-") &&
    summarize(candidate.cases[2]!.privateSamples!).medianMiB >
      summarize(baseline.cases[2]!.privateSamples!).medianMiB / 2
  )
    throw new Error("Mac private resident target missed at 32");
  if (
    median > baseline.cases[2]!.medianMiB / 2 ||
    (candidate.os === "win32" && median >= 100)
  )
    throw new Error("Memory target missed at 32");
}

async function main() {
  const [mode, path, expected] = z
    .tuple([z.enum(["sign", "verify", "gate"]), z.string(), release])
    .parse(process.argv.slice(2));
  const target = releaseTarget(process.platform + "-" + process.arch);
  if (mode === "gate") {
    checkEvidence(
      JSON.parse(await readFile("legacy.json", "utf8")),
      JSON.parse(await readFile("native.json", "utf8")),
      target,
      await digest(path),
    );
    return;
  }
  const publicKey = createPublicKey(
    z.string().parse(process.env.SHEPHERD_RELEASE_PUBLIC_KEY),
  );
  const file = path + ".manifest.json";
  const signed: unknown =
    mode === "sign"
      ? await signArtifact(
          path,
          expected,
          target,
          createPrivateKey(
            z.string().parse(process.env.SHEPHERD_RELEASE_SIGNING_KEY),
          ),
        )
      : JSON.parse(await readFile(file, "utf8"));
  if (
    !(await verifyArtifact(path, {
      version: expected,
      target,
      publicKey,
      signed,
    }))
  )
    throw new Error("Invalid native release");
  if (mode === "sign")
    await writeFile(file, JSON.stringify(signed, null, 2) + "\n", {
      flag: "wx",
    });
  console.log("Verified " + basename(path));
}

if (
  process.argv[1] &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  void main().catch((error) => {
    console.error(
      error instanceof Error &&
        error.message.startsWith("Unsupported native target")
        ? error.message
        : "Release verification failed",
    );
    process.exitCode = 1;
  });
}
