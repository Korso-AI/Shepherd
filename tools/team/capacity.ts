import { JoinResponse, SyncRequest } from "@shepherd/shared";

import { setTimeout as delay } from "node:timers/promises";
import type { Peer } from "./teamHarness.js";

const sessionBody = SyncRequest.pick({ sessionId: true });

/** Attribute successes at the real hub, including gaps between heartbeats. */
export class Monitor {
  private readonly accounts: string[];
  private readonly workspace: string;
  readonly sessions = new Set<string>();
  private live = new Map<string, { side: number; last: number }>();
  private late = new Set<string>();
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
    if (route === "/leave") this.live.delete(id);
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
    };
  }
}

/** One call every three seconds per teammate after a full heartbeat interval. */
export async function exercise(
  [first, second]: [Peer, Peer | undefined],
  monitor: Monitor,
) {
  if (!second) {
    let degraded = 0;
    let healthy = 0;
    for (let i = 0; i < 64; i++) {
      const text = await first.call("sync", {}, i, true);
      if (text.includes("coordination degraded")) degraded++;
      else if (text.includes("ACTIVE CLAIMS: none")) healthy++;
      else throw new Error("Unexpected overload status");
    }
    return { degraded, calls: [healthy + degraded, 0] };
  }
  await delay(60000);
  if (monitor.metrics().sessionsPerHost.some((count) => count !== 32))
    throw new Error("Not all sessions joined");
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
