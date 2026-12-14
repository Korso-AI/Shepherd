import { JoinRequest, JoinResponse, SyncRequest } from "@shepherd/shared";

import { setTimeout as delay } from "node:timers/promises";
import { overloadHuman } from "./peer.js";
import type { Peer } from "./teamHarness.js";

const sessionBody = SyncRequest.pick({ sessionId: true });

/** Attribute successes at the real hub, including gaps between heartbeats. */
export class Monitor {
  private readonly accounts: string[];
  private readonly workspace: string;
  readonly sessions = new Set<string>();
  private live = new Map<string, { side: number; last: number }>();
  private late = new Set<string>();
  private original?: Set<string>;
  private changes = 0;
  private admitted = new Set<string>();
  beginWindow() {
    this.original = new Set(this.live.keys());
  }
  joined(index: number) {
    return this.admitted.has(overloadHuman(index));
  }
  throttled = 0;
  crossTenant = 0;
  constructor(
    private readonly staleSeconds: number,
    team: { accounts: string[]; team: { id: string } },
    private readonly requireBeats: boolean,
  ) {
    this.accounts = team.accounts;
    this.workspace = team.team.id;
  }
  observe(
    route: string | undefined,
    body: unknown,
    status: number,
    payload: unknown,
    tenant?: { accountId?: string; workspaceId: string },
  ) {
    if (status === 429) this.throttled++;
    if (status !== 200) return;
    const side = this.accounts.indexOf(tenant?.accountId ?? "");
    if (side < 0 || tenant?.workspaceId !== this.workspace) {
      this.crossTenant++;
      return;
    }
    if (route === "/join" && typeof payload === "string") {
      const { sessionId } = JoinResponse.parse(JSON.parse(payload));
      if (this.original) this.changes++;
      const join = JoinRequest.safeParse(body);
      if (join.success) this.admitted.add(join.data.human);
      this.sessions.add(sessionId);
      this.live.set(sessionId, { side, last: performance.now() });
      return;
    }
    const parsed = sessionBody.safeParse(body);
    if (!parsed.success) return;
    const id = parsed.data.sessionId;
    const entry = this.live.get(id);
    if (!entry || entry.side !== side) {
      this.crossTenant++;
      return;
    }
    this.checkGap(id, entry.last);
    if (route === "/leave") {
      if (this.original?.has(id)) this.changes++;
      this.live.delete(id);
    }
    // Round-robin sync also touches presence. At capacity it must not mask
    // missing background heartbeats for an entire session.
    else if (!this.requireBeats || route === "/heartbeat")
      entry.last = performance.now();
  }
  private checkGap(id: string, last: number) {
    if (performance.now() - last > this.staleSeconds * 1000) this.late.add(id);
  }
  metrics() {
    for (const [id, entry] of this.live) this.checkGap(id, entry.last);
    return {
      sessionsPerHost: this.accounts.map(
        (_, side) =>
          [...this.live.values()].filter((row) => row.side === side).length,
      ),
      throttled: this.throttled,
      crossTenant: this.crossTenant,
      stale: this.late.size,
      lost: 0,
      calls: [0, 0],
      degraded: 0,
      replaced: this.changes,
      attempted: 0,
    };
  }
}

/** Only an explicit capacity rejection qualifies. A failed heartbeat is insufficient. */
export function overloadStatus(text: string) {
  if (
    text ===
    "Shepherd capacity exceeded - coordination degraded. Try again later."
  )
    return "denied";
  if (
    text.startsWith(
      "Shepherd coordination session not ready (capacity exceeded, coordination degraded)",
    )
  )
    return "join-denied";
  if (
    text.startsWith("You are ") &&
    text.includes("ACTIVE CLAIMS: none") &&
    !text.includes("degraded")
  )
    return "healthy";
  if (text.includes("presence update failed"))
    throw new Error("Overload produced an ambiguous presence failure");
  throw new Error("Unexpected overload status");
}

/** One call every three seconds per teammate after a full heartbeat interval. */
export async function exercise(
  [first, second]: [Peer, Peer | undefined],
  monitor: Monitor,
) {
  if (!second) {
    let degraded = 0;
    let attempted = 0;
    const responses = await first.syncAll();
    for (const [i, response] of responses.entries()) {
      const status = overloadStatus(response);
      // A denied join never reaches the hub when the local budget is empty.
      // Every other relay needs a successful hub join under its own label.
      if (status === "join-denied" || monitor.joined(i)) attempted++;
      if (status !== "healthy") degraded++;
    }
    return { degraded, attempted, calls: [responses.length, 0] };
  }
  await delay(60000);
  if (monitor.metrics().sessionsPerHost.some((count) => count !== 32))
    throw new Error("Not all sessions joined");
  monitor.beginWindow();
  const body = "Release capacity broadcast";
  if (!(await first.call("announce", { body })).includes("Announcement sent"))
    throw new Error("Broadcast failed");
  const deliveries = Array<number>(64).fill(0);
  const calls = [0, 0];
  const start = performance.now();
  for (let i = 0; i < 200; i++) {
    if (Math.floor((performance.now() - start) / 60000) !== Math.floor(i / 20))
      throw new Error("Missed 20 calls per minute");
    const index = i % 32;
    await Promise.all(
      [first, second].map(async (peer, side) => {
        const text = await peer.call("sync", {}, index);
        if (!text.includes("ACTIVE CLAIMS: none") || text.includes("degraded"))
          throw new Error("Sync unavailable or degraded");
        const slot = index + side * 32;
        deliveries[slot] = deliveries[slot]! + text.split(body).length - 1;
        calls[side] = calls[side]! + 1;
      }),
    );
    const due = start + (i + 1) * 3000;
    // Timers may wake just before the minute boundary.
    while (performance.now() < due)
      await delay(Math.ceil(due - performance.now()));
  }
  return {
    calls,
    lost: deliveries.filter((n, i) => n !== (i === 0 ? 0 : 1)).length,
  };
}
