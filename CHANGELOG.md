# Changelog

All notable changes to the published packages are documented here. The hub
(`@shepherd/hub`) and shared contract (`@shepherd/shared`) are private
monorepo packages and are not versioned independently on npm.

The format is based on [Keep a Changelog](https://keepachangelog.com/).

## [@korso/shepherd 0.12.1](https://www.npmjs.com/package/@korso/shepherd/v/0.12.1) — 2026-12-16

### Fixed

- The native runtime no longer tells an up-to-date machine to update every
  day. It compared its own version (0.1.0) with the npm package's (0.12.0).
  The hub now advertises the latest native version, the release that
  `npx -y @korso/shepherd@latest install` downloads, beside the npm one, plus
  an optional `MIN_NATIVE_VERSION` floor. A native client compares itself only
  with these, and names that install command when it is behind. Run
  `npx -y @korso/shepherd@0.12.1 install` to move to native 0.1.1, which has
  the fix; native 0.1.0 keeps the false notice until then.

## [@korso/shepherd 0.12.0](https://www.npmjs.com/package/@korso/shepherd/v/0.12.0) — 2026-12-14

### Added

- Run `npx -y @korso/shepherd@0.12.0 install` to switch existing Shepherd
  clients to the signed native runtime. Ordinary MCP launches stay on npm.

## [@korso/shepherd 0.11.5](https://www.npmjs.com/package/@korso/shepherd/v/0.11.5) — 2026-12-14

### Fixed

- Updated the MCP SDK, TOML parser and Zod to address dependency advisories.
  Existing npm launch commands and workspace settings continue to work.

## [@korso/shepherd 0.11.4](https://www.npmjs.com/package/@korso/shepherd/v/0.11.4) — 2026-09-25

### Fixed

- Coordination no longer silently stops on a long-lived branch. The change
  report attached to `work`, `sync` and every heartbeat grew with the number
  of unlanded commits (about 90 commits against `origin/main` produced an
  87 KB body) and the hub rejected the whole request with HTTP 413 before it
  reached a handler, so claims failed and announcements stopped arriving. The
  client now trims the report to a 48 KiB budget (oldest commits first,
  flagged `truncated`) and the hub's body limit rises from 64 KiB to 256 KiB
  so an untrimmed report from an older client is accepted too.

## [@korso/shepherd 0.11.3](https://www.npmjs.com/package/@korso/shepherd/v/0.11.3) — 2026-08-19

### Fixed

- Announcements now reach agents running under clients that wrap hook commands
  (Codex): session-mailbox pairing walks far enough up a hook's own ancestor
  chain to find the client, so teammate messages land on the next tool call
  instead of waiting for the agent to call Shepherd itself.
- Clients that drop the MCP `instructions` field (Codex, verified) now receive
  the standing coordination procedure as a first-beat inbox message, so they
  claim and release work without being asked.
- Codex hook setup repairs configs the previous migration left with a
  non-functional `UserPromptSubmit` handler, and no longer duplicates handlers
  another build already installed.

## [@korso/shepherd 0.11.2](https://www.npmjs.com/package/@korso/shepherd/v/0.11.2) — 2026-07-12

### Fixed

- Codex hook setup now installs `UserPromptSubmit`, `SessionStart`, and wildcard
  `PreToolUse` handlers, and safely migrates Shepherd-owned legacy configs.

## [@korso/shepherd 0.11.1](https://www.npmjs.com/package/@korso/shepherd/v/0.11.1) — 2026-07-10

### Fixed

- A transient hub fault at startup (an unreachable hub or a 5xx on `/join`) no
  longer leaves the session uncoordinated until a restart: the coordination
  gate now lazily re-joins on the next tool call, with concurrent calls
  sharing a single retry. Permanent rejections (bad token, disallowed
  workspace) still fail fast and are never retried.

## [@korso/shepherd 0.11.0](https://www.npmjs.com/package/@korso/shepherd/v/0.11.0) — 2026-07-09

### Added

- Update nudge. The hub now advertises the latest published client version on
  join (baked from the monorepo at deploy time, plus an optional
  `MIN_CLIENT_VERSION` floor), and an out-of-date client appends a one-line
  note to the first coordination tool result of the session asking the agent
  to let their human know — suggesting the update command that matches how
  Shepherd is installed on that machine. At most once per session, with a
  ~24-hour per-machine cooldown; a client below the minimum supported version
  is warned every session.

## [@korso/shepherd 0.10.0](https://www.npmjs.com/package/@korso/shepherd/v/0.10.0) — 2026-07-09

### Added

- Per-session announcement mailboxes. The heartbeat's out-of-band delivery
  now targets a mailbox owned by each MCP server process, and the client hook
  pairs itself to its session's mailbox by process ancestry — so two agents
  working in the same directory can no longer consume each other's messages,
  and an agent that moves into a worktree mid-session no longer strands its
  inbox under the launch directory. Hook (passive) delivery stays enabled in
  shared directories.

### Fixed

- Announcement age stamps on every delivery path, and a 48-hour delivery
  freshness bound, so a replayed backlog can't masquerade as current
  coordination state.
- Hub-side: an agent name is not recycled to a new joiner while announcements
  sent by (or targeted at) it are still within the delivery window, so pending
  messages can't be attributed to the wrong agent.
- A hot `link` of the already-active workspace reuses the live session instead
  of re-joining under a fresh (possibly recycled) identity.
- On Windows, the auto-installed Claude Code hook command is written with
  forward slashes (`node "C:/…"`) — hook commands run through a POSIX shell,
  which ate backslash paths and broke every hook invocation.

## [@korso/shepherd-ui 0.17.0](https://www.npmjs.com/package/@korso/shepherd-ui/v/0.17.0) — 2026-07-07

### Fixed

- Sync `SHEPHERD_UI_VERSION` with package version for feedback metadata.

## [@korso/shepherd 0.9.1](https://www.npmjs.com/package/@korso/shepherd/v/0.9.1) — 2026-07-07

### Fixed

- Pi's MCP adapter discards the `initialize` `instructions` field, so Pi
  agents had the coordination tools wired up but no guidance on when to use
  them. The Pi extension now injects the same standing procedure into the
  agent's system prompt on every turn, scoped to repos with a `.shepherd`
  marker.

## [@korso/shepherd 0.9.0](https://www.npmjs.com/package/@korso/shepherd/v/0.9.0) — 2026-07-07

### Added

- Initial public npm release of the Shepherd MCP server (`shepherd-mcp` bin).
- Advisory coordination tools: `work`, `done`, `announce`, `sync`.
- Repo lifecycle tools: `link`, `unlink`, `decline`.
- Auto hook installation for Claude Code, Codex, Cursor, and Pi (opt-out via
  `SHEPHERD_NO_AUTO_HOOKS`).
