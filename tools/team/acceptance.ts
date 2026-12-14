import type { Trace } from "./teamHarness.js";
/** Return named acceptance failures without exposing raw transcripts. */
export function accept(t: Trace): string[] {
  const failures: string[] = [];
  if (t.secretLeaks.length) failures.push("secret leaks");
  if (t.crossTenant) failures.push("tenant isolation");
  if (t.scenario === "overload") {
    if (
      t.calls[0] !== 64 ||
      t.calls[1] !== 0 ||
      // The native scheduler reserves four interactive slots from 60.
      t.sessionsPerHost[0]! < 56 ||
      t.sessionsPerHost[0]! > 64 ||
      t.attempted !== 64 ||
      t.sessionsPerHost[1] !== 0
    )
      failures.push("single-token overload");
    if (t.degraded < 1 || t.degraded > 64)
      failures.push("missing degraded status");
    return failures;
  }
  for (const key of ["stale", "lost", "throttled"] as const)
    if (t[key]) failures.push(key);
  if (t.scenario === "isolation")
    for (const key of ["churn", "wrongWorkspace", "expiry", "revoked"])
      if (!t.isolation?.[key]) failures.push(key);
  if (t.scenario === "load") {
    if (t.replaced) failures.push("session replaced");
    if (t.calls.length !== 2 || t.calls.some((n) => n !== 200))
      failures.push("call count");
    if (
      t.sessionsPerHost.length !== 2 ||
      t.sessionsPerHost.some((n) => n !== 32)
    )
      failures.push("session count");
  } else {
    for (const key of [
      "bothClaimed",
      "conflict",
      "commitVisible",
      "releaseVisible",
      "announcementVisible",
    ] as const)
      if (!t[key]) failures.push(key);
  }
  return failures;
}
