import { createHash, verify, type KeyObject } from "node:crypto";
import { readFile } from "node:fs/promises";
import { basename } from "node:path";
import { z } from "zod";

const platform = z.enum([
  "win32-x64",
  "darwin-x64",
  "darwin-arm64",
  "linux-x64",
  "linux-arm64",
]);
export const release = z.string().regex(/^\d+\.\d+\.\d+$/);
export const document = z
  .object({
    version: release,
    target: platform,
    sha256: z.string().regex(/^[a-f0-9]{64}$/),
    signature: z.string().regex(/^[a-zA-Z0-9+/]{86}==$/),
  })
  .strict();

/** Only signed comes from the download. All other fields are trusted caller inputs. */
export type SignedManifest = {
  signed: unknown;
  version: string;
  target: z.infer<typeof platform>;
  publicKey: KeyObject;
};

export function payload(version: string, target: string, sha256: string) {
  return Buffer.from(
    JSON.stringify(["shepherd-native-v1", version, target, sha256]),
  );
}

export async function digest(path: string) {
  return createHash("sha256")
    .update(await readFile(path))
    .digest("hex");
}

/** Authenticate a versioned download against the independently supplied release identity. */
export async function verifyArtifact(
  path: string,
  manifest: SignedManifest,
): Promise<boolean> {
  const { version, target, publicKey } = manifest;
  const parsed = document.safeParse(manifest.signed);
  if (
    !parsed.success ||
    publicKey.type !== "public" ||
    publicKey.asymmetricKeyType !== "ed25519"
  )
    return false;
  const { sha256, signature } = parsed.data;
  if (parsed.data.version !== version || parsed.data.target !== target)
    return false;
  if (
    basename(path) !==
    "shepherd-" +
      version +
      "-" +
      target +
      (target === "win32-x64" ? ".exe" : "")
  )
    return false;
  if (
    !verify(
      null,
      payload(version, target, sha256),
      publicKey,
      Buffer.from(signature, "base64"),
    )
  )
    return false;
  return (await digest(path)) === sha256;
}

/** Resolve a supported release target or provide the compatibility path. */
export function releaseTarget(name: string) {
  const target = platform.safeParse(name);
  if (!target.success)
    throw new Error(
      "Unsupported native target. Keep the npm shepherd-mcp and shepherd-inbox-hook commands.",
    );
  return target.data;
}
