# Hosted Korso console integration

These notes apply only to the Korso-hosted console/BFF integration. Self-hosters
can ignore this document.

## BFF forwarding

The upstream forwarder must pass the request **method and body** through — every
forwarded Shepherd endpoint is POST (`/join`, `/work`, `/done`, …).

The hub's routes live at the **root** (`/work`, not `/api/work`), so the
console's per-upstream path prefix for Shepherd must be the empty string.

## Cloud Run IAM

The Cloud Run OIDC token's `aud` must equal the hub's own Cloud Run URL (the
BFF's `SHEPHERD_API_BASE`), since that is exactly what the IAM check validates.

Grant the BFF's invoker service account `roles/run.invoker` on the hub service.
The invoker SA is the frontend's `SHEPHERD_INVOKER_SA_EMAIL` (minted via WIF).

## Hub secrets

Set `BFF_INTERNAL_TOKEN` on the hub (the BFF sends it as `x-internal-token`).
Set `OPERATOR_IDENTITY_SECRET` on both the hub and BFF for `/admin/*` analytics.

See the root README's "Deploying the hub (GCP)" section for the full deploy
walkthrough.

## Dashboard cutover

The console source still uses the board and pins `@korso/shepherd-ui`. The
latest deployment failed and the live `/shepherd` check returned 404.
Keep shipping the self-host dashboard, UI package and publishing workflow.
Keep the npm MCP release and all previously published versions available.

Keep `/shepherd` as the stable entry for `shepherd billing`. Verify Config →
Billing on the legacy board. When migrating, serve the account home at
`/shepherd` or redirect it to `/shepherd/account` and verify Billing there.
This lets the same CLI work across upgrades and rollbacks.

Before removing either dashboard, identify every consumer and verify the
deployed console revision. With two test accounts, check sign-in, recovery,
old invite links, device revocation, team permissions, account deletion,
billing at `/shepherd/account` and existing checkout returns. Verify feedback
and staff access. On a disposable self-host install, test fresh setup and
upgrade, status, announcements and both generations of MCP clients. Transfer
dashboard coverage to replacement workflows before retiring shell tests.

Rehearse rollback before cutover. Record a working hub image digest and a
verified console deployment with its pinned UI. Redeploy that image with
the same configuration and restore that console revision, keeping the
database and migrations intact. Verify health, anonymous landscape rejection,
authenticated status, both clients, board assets and account access again.
A failed deployment or a 404 is unsuitable as a rollback target.
