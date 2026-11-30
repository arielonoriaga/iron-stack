# Dual-viewport replication: current state and target design

Status: proposed (2026-11-29). Read-only investigation of `main` at `4b41a7b`; the M-07 flake was reproduced, everything else is from reading the code and is marked UNVERIFIED where not exercised.

I recommend making the leakage measurable first, then moving to a fixed **effect-leader**. Landscape owns every side effect; portrait gets the leader's responses replayed. Requests are matched by a canonical identity plus an occurrence count, not by time windows. The leader is set per tab and the layer runs on CDP across all frames and workers. Seeding randomness and time (2b) and a single renderer (2d) are not workable roots. The M-07 flake is reproduced and the cause is confirmed.

## 0. What exists today (all paths under `app/src/`)

| Area | Mechanism | How it decides | Evidence |
|---|---|---|---|
| Input mirroring | The pane that was used captures a fingerprint. The other pane resolves the target in its own DOM, then gets trusted `Input.dispatch*` at those coordinates, falling back to `sendInputEvent` | **110 ms** echo window | `main/mirror-relay.ts:257-345`, `:901-1010`, `:600-897`; `shared/mirror-core.ts:224-264` |
| Nav / SPA sync | Landscape already owns `tab.url` and history. Same-page route changes get a 260 ms debounce, then a synthetic `<a>.click()` or `pushState`. A 400 ms check reloads portrait for auth, with an 8 s cooldown | Windows of 3500 / 260 / 1500 / 400 / 8000 ms | `main/tab-manager.ts:236`, `:1307-1612` (spa_sync `:1471`, spa_auth_reconcile `:1586`) |
| HTTP single-flight | CDP Fetch on XHR/Fetch, **main frame only**. Whichever pane sends first goes upstream; the other gets the buffered response with correlation IDs remapped | Content key with volatile-key **name list**; TTL 2.5 s; 8 s wait | `main/request-dedup.ts:24-25,140-149,785,840-998`; `shared/request-dedup-core.ts:5-29,417-516,577` |
| WS/SSE/SFS2X | Page shim installed via `Page.addScriptToEvaluateOnNewDocument`. The **first pane to open** the socket owns the upstream connection; SFS2X handshakes are replayed to the other | 1500 ms outbound window, 150 ms fail-open | `main/ws-sse-mux.ts:382,130-149,609-677`; `shared/ws-sse-mux-core.ts:11-15` |
| sessionStorage | `Storage.prototype` patched inside the same shim, relayed through the bus | Last write wins | `shared/ws-sse-mux-core.ts:666-692,1550`; `main/ws-sse-mux.ts:954` |
| Effects (downloads, popups) | `claimEffect` | Time window | `main/tab-manager.ts:713,865`; `crates/iron-browser-bus/src/lib.rs:390-437` |
| Gesture causality | `gestureSeq` inferred | 1000 ms window | `lib.rs:18,312` |
| Dedup gate | Runs only in shared, dual, mirrored tabs | — | `main/tab-manager.ts:1773-1781` |

**The common root problem:** every layer independently matches "the same thing happened twice" by content inside a time window, and whoever acts first wins. That is where both the leaks and the flakiness come from.

## M-07 flake (reproduced)

- **Without load:** 0 failures in 12 runs.
- **Under an `nproc` CPU burn:** 23 failures in 24 runs, at `test/request-dedup.test.ts:1404` (`Expected 16777216, Received 6–14 MB`).
- **Cause:** the test sets `ttlMs: 40` (`:1380`). `finalizeSlot` stamps `Date.now() + ttlMs` and arms a real `setTimeout` (`request-dedup.ts:682-688`). Each loop iteration ends with `setImmediate` yields (`flushMicrotasks`, `:128-135`), so expiry timers fire mid-loop once 9×2 MB of buffering takes longer than 40 ms.
- **Fix:** add `now`/`setTimer` to `RequestDedupOptions`, the same pattern `MirrorRelay` already uses (`mirror-relay.ts:235`). Then test the caps under a frozen clock and the drain by advancing the fake clock. Sleeping longer would only make the failure rarer.

## 1. Where duplication still leaks (ranked by real-world impact)

| # | Scenario | Why | Impact |
|---|---|---|---|
| 1 | **Mutations from iframes / OOPIF** (games inside a lobby iframe) | Dedup skips any `frameId !== mainFrameId` (`request-dedup.ts:785`). OOPIFs are separate targets: no Fetch, no shim, and the input preload doesn't reach them | Double bets / double API calls |
| 2 | **Classic form POST** (login, checkout) | Mirrored submit click → `resourceType: Document`, which isn't in `FETCH_PATTERNS` | Two POSTs; with single-session servers one pane gets logged out |
| 3 | **Unknown volatile field names** (`nonce`, `uuid`, `clientSeq`, `rnd`) or viewport-specific body fields (`deviceType`) | Name-list canonicalisation (`request-dedup-core.ts:5-29`) → keys differ → both go upstream | Duplicate mutations on money paths |
| 4 | **Timer-driven requests** (polling, heartbeats, autosave) | The panes load at different times. Drift beyond the 2.5 s TTL or 8 s wait means no match | Duplicate writes, rate limits |
| 5 | **Beacons / analytics / `keepalive`** | `Ping` is not intercepted; nothing at unload | Analytics counted twice |
| 6 | **Workers and service workers** | Dedicated-worker fetches and WS are invisible (no `Target.setAutoAttach`); the shim only runs in documents. Whether page-level Fetch sees requests a SW serves is UNVERIFIED | Duplicates, SFS2X sockets opened from workers |
| 7 | **Shared storage side channels** | Shared mode uses one partition, so `storage` events and `BroadcastChannel` cross panes. "Open in another tab" guards and leader-election libraries fire. IndexedDB outbox queues fill twice → the single SW sends twice | Odd modals, duplicate outbox sends |
| 8 | **Multipart / file upload** | Deliberately fail-open (`request-dedup-core.ts:48-51`, `request-dedup.ts:43-71`). No file-chooser handling exists (grep found none) | Duplicate uploads; second file dialog (UNVERIFIED) |
| 9 | **OAuth / opener popups** | The follower's popup is denied (`tab-manager.ts:865`), so `postMessage` to the opener only reaches the leader | Follower's in-memory token diverges (the reload in `spa_auth_reconcile` is a patch for this) |
| 10 | **Echo guard heuristics** | 110 ms windows drop real input in the other pane, and re-capture app reactions that land after the window | Scroll/focus ping-pong, lost input |
| 11 | **SPA sync side effects** | Synthetic anchor clicks trigger click handlers and analytics in the follower. The auth reload re-runs boot requests | Duplicate boot calls |
| 12 | **WebRTC** | Not handled. If signalling goes through the mux, the follower can receive the leader's SDP and ICE fails | App-specific |
| 13 | **Math.random / Date / A/B bucketing** | Different variant per pane → different requests and UI | Divergence, not duplication |
| 14 | **CSS/media-driven GETs** (srcset, lazy loading) | `allowGet` is never passed, so GETs are never deduped | Bandwidth only; safe |
| 15 | Clipboard, focus, scroll | Scroll is ratio-mapped; clipboard has no upstream effect | Low |

## 2. Root architecture options

| Option | Replaces | Fixes (from §1) | Cost | Risk / what breaks | Verdict |
|---|---|---|---|---|---|
| **a. Effect-leader + one transport layer on CDP** | First-wins symmetry in request-dedup, WS owner chosen by first open, windowed `claimEffect` | 1–6, 8, 9 (partly), 11 | M–L, mostly reuses existing code | The follower can hang waiting for a leader request that never comes (responsive code paths) → needs a deadline policy | **Adopt** |
| a′. Same, via a local MITM proxy (`session.setProxy` + `setCertificateVerifyProc`) | All per-protocol code including the WS shim | Everything at transport level, including WS in workers | L+ | Shared mode loses per-pane identity at the proxy (needs a header tag from `webRequest`, and SW requests have no `webContentsId`). TLS/ALPN fingerprint changes (anti-bot on casino sites); HTTP/3 must be disabled | Reject for now |
| a″. `protocol.handle('https')` | HTTP part | Some | M | No `webContents` identity, no WS. SW coverage UNVERIFIED | Reject |
| **b. Determinism injection** | Heuristic input matching | 13 only | M | The panes run **different programs by design** (`matchMedia`, ResizeObserver, responsive JS), so identical seeds still diverge as soon as call counts differ. Seeding `crypto.getRandomValues` breaks real crypto. `Emulation.setVirtualTimePolicy` is experimental, budget-based and made for headless rendering: it stalls timers and network and would break FPS/telemetry. V8 `--random-seed` via `js-flags` is process-wide only | **Reject as root**; maybe an opt-in "lab mode" for E2E reproducibility |
| **c. Semantic vs coordinate replay** | — | 10 | S | Today's hybrid (fingerprint resolved in the follower's DOM, then trusted CDP dispatch) is already right. The weak part is echo detection. Replace the 110 ms window with (1) a **consume-once replay ledger** in main and (2) a source test: keys are native only from the focused webContents (`isFocused()`), mouse only from the view under `screen.getCursorScreenPoint()`. Agent-driven input already declares its source (`tab-manager.ts:4788`). Whether `input-event` fires for CDP-injected events, and how the cursor behaves offscreen, is UNVERIFIED | **Keep the hybrid, fix echo detection** |
| **d. Single renderer** | Everything | — | — | Not possible. A Blink `LocalFrame` has exactly one frame view and one layout; CSS has no multi-viewport layout. Two iframes are still two documents and two heaps, so nothing is gained. Emulation (`setDeviceMetricsOverride`, DPR, touch, UA, `screen.orientation`) applies per page target, not per frame. Portals, the only "one page, two surfaces" primitive, were removed from Chromium (exact milestone UNVERIFIED) | **Reject** |
| **e. Storage partition level** | sessionStorage relay | 7 (partly) | S | Shared mode already shares cookies, localStorage, IndexedDB, Cache and SW. Chromium has no API for two WebContents to share a sessionStorage namespace (popups get a copy, not a shared one), so the explicit sync must stay. Leftover gap: suppress cross-pane `storage` events and namespace `BroadcastChannel` in the follower's shim | **Keep, add small shim fixes** |

### Design of (a)

- **Leader:** landscape, matching what nav already does (`tab-manager.ts:1313`). Set per tab, behind a flag.
- **Coverage:** one `DebuggerCoordinator` participant using `Target.setAutoAttach({autoAttach, waitForDebuggerOnStart, flatten})`. Electron's `debugger.sendCommand(method, params, sessionId)` supports flattened sessions, so Fetch and the shim reach OOPIFs and workers.
  - Add `Document`, `Ping` and `Other` resource types.
  - Set `Network.setBypassServiceWorker(true)` on the **follower** so all its requests are interceptable at page level. Trade-off: the follower loses SW offline behaviour.
  - WS/SSE keep the page shim, because CDP can only observe WS frames, not intercept them.
- **Identity:** `canonicalKey` (the existing `normalizeRequestForDedup`) plus a **per-key occurrence count per tab epoch**. The k-th follower request matches the leader's k-th, so no TTL is needed (time is used only for garbage collection).
  - Volatile fields: besides the name list, treat as volatile any leaf where leader and follower differ and both values are high-entropy strings (UUID, hex, base64 of 16+ characters) or numbers close to `Date.now()`.
  - Fallback: same method, path, JSON shape and `gestureSeq`.
- **Follower policy:**
  - GET passes through.
  - Mutation, WS outbound frame, beacon, download or popup waits for the leader's matching flight. If none arrives by the deadline, apply `fail-closed` (`Fetch.failRequest BlockedByClient` plus a `divergence` bus event) or `fail-open`, set per tab.
  - `claimEffect` becomes a role check instead of a time window.

## 3. Target architecture and migration

The target is (a) as above, with the echo-ledger fix from (c), the storage-event fixes from (e), and (b) only as an optional test-only lab mode. Every phase can ship on its own. Phases 2–5 sit behind `dedup.mode = symmetric | leader`.

| Phase | Ships | Acceptance (measurable) |
|---|---|---|
| **P0** | Injectable clock and timers in `RequestDedupMiddleware`; rewrite M-07 on a fake clock | M-07 passes 200/200 under an `nproc` CPU burn |
| **P1** | Observe-only **effect ledger**: every upstream mutation across HTTP, Document, Ping, WS and OOPIF/worker (via autoAttach + `Network.requestWillBeSent`) logged as `{tab, pane, canonicalKey, ordinal, gestureSeq}`; a fixture suite covering §1 rows 1–8 | Baseline report of duplicate upstream mutations per scenario (expected > 0 for rows 1–5) |
| **P2** | Fixed leader for XHR/Fetch with occurrence-count matching and a deadline policy | N fixtures (bet click, PIN submit, heartbeat with up to 5 s drift, double-click = 2 bets): upstream mutations exactly equal the leader's count; every follower-only mutation produces a `divergence` event |
| **P2 limits** | The follower is matched only for main-frame XHR/Fetch requests its own Fetch domain pauses. Any other follower mutation the leader-mode follower still pauses (not yet enabled after attach or wake, same-process iframe, origin mismatch, ineligible body such as multipart or binary, leader pane gone) emits `follower-uninstrumented` and is blocked under fail-closed. Requests the follower's session never pauses cannot be blocked and are not reported: OOPIF and worker/service-worker requests, Document form POSTs, Ping/beacon. These are P3 scope | The P1 ledger still counts them as duplicates |
| **P3** | Coverage: Document POST (fulfil the follower's navigation with the leader's response), Ping/keepalive, OOPIF/worker sessions, follower SW bypass, multipart matched by body digest | P1 duplicate count = 0 for rows 1, 2, 5, 6, 8 |
| **P3 status** | Leader mode now also matches classic form POSTs (resource type Document; a 3xx-with-Location leader answer is replayed so only the follow-up GET repeats), beacons (Ping), same-process subframes and out-of-process iframes (keyed by the request's Origin header under a `subframe:` scope, so a frame request never claims a main-frame flight), and service workers. Out-of-process iframes are intercepted on their child session: the debugger coordinator lets every participant prepare a paused child (`prepareChildSession`) before the effect ledger resumes it. For service workers the follower bypasses the worker (`Network.setBypassServiceWorker`) and its `ServiceWorker.prototype.postMessage` is a no-op, so worker traffic is leader-only; the leader's worker session records flights that follower page requests claim. Multipart bodies stay unmatched and are blocked on the follower under fail-closed (P1 row 8 = 1 upstream). Child frames are remembered independently of their Fetch state and re-intercepted whenever the viewport is enabled again (disable/enable, sleep/wake, debugger reattach). A follower child that cannot be intercepted within 1.5 s is reported as `follower-child-uninstrumented` and, under fail-closed, kept paused (the participant returns `keepPaused` and the ledger does not resume it until it is disabled). Leader mode is also active for isolated-session tabs: the leader owns effects regardless of cookie jars, so an isolated dual tab no longer sends one bet per pane | Real-app P1 suite in leader mode, 2 runs: rows 1b, 1c, 2, 5a, 6a, 6b, 8, 9 each reach the server once. P2 suite: 12/12 scenarios exact, including post-redirect-get. Symmetric mode unchanged |
| **P3 limits** | Worker scripts that message the service worker from the follower are silenced, so follower UI waiting on a worker reply diverges. A service worker shared by two leader-mode tabs is intercepted only on the first leader's session; the other tab's follower requests find no flight and are blocked under fail-closed. A leader child that cannot be intercepted is resumed; its mutations go upstream unrecorded and the follower's copy is then blocked under fail-closed (one upstream effect, a follower error). In isolated sessions the follower does not receive the leader's Set-Cookie headers, so follower-side auth state can drift, and with cookie auth the follower pane is shown the leader identity's response bodies and WebSocket/SSE frames (requests with differing Authorization headers never match and are blocked instead). A follower child kept paused is resumed when dedup is turned off for the tab. Shared and dedicated worker scripts outside the page's Fetch scope, Background Sync and Push are not covered. P1 row 1 (click inside a cross-site iframe) still sends nothing: CDP mouse input does not reach out-of-process iframes in offscreen mode, which is an input bug, not a replication one | |
| **P4** | Entropy-based volatile-field detection plus `gestureSeq` structural fallback | Fixtures with unseen key names (`x_nonce`, `clientSeqId`) give one upstream mutation |
| **P4 status** | Leader mode only. When a follower request has no exact-key leader flight, the matcher can fall back to a structurally identical request: same scope (tab, resource type, initiator origin, discriminating-header digest), method, origin and path, and the same query/body shape (JSON paths and leaf types, or form field names). A structural match is only tried once both sides have waited 1 s (`DEFAULT_STRUCTURAL_GRACE_MS`) without an exact twin, so an exact key always wins and a follower-only request cannot take a flight whose twin is on the way. Differing leaves: numbers only when both are timestamps within 10 minutes of now; strings only when the field name is not identity-like (round, bet, game, session, order, ticket, user, …, unless it is a known client-generated name such as nonce or requestId) and either both values are independent random tokens (16+ chars, letters and digits, ≥3 bits/char, differing in at least half their positions) or both requests belong to the same mirrored gesture (`gestureSeq`, 1 s window). Bodies over 64 KB get no structural identity. Code: `shared/structural-identity.ts` (pure) and `LeaderFollowerMatcher` `structurallyMatches` | Real app, fail-open, 2 runs: `x_nonce` UUID, `clientSeqId: Date.now()` and `deviceType` each reach the server once with the follower answered and no divergence; on the P3 build the same scenarios send 2 with 2 divergences. P1 rows 3a/3b in leader mode are answered instead of blocked |
| **P4b status** | Two remaining baseline rows fixed. Row 1 (click inside a cross-site iframe): in offscreen mode CDP mouse input sent to the page never reaches an out-of-process iframe, so a click whose point lands on a cross-origin `<iframe>` is now dispatched on that frame's child session in frame-local coordinates (`main/oopif-input-target.ts`; the coordinator maps child targets to sessions). Row 7 (IndexedDB outbox): in leader mode the follower page's `indexedDB` opens databases under a follower-only name prefix, so its writes never land in the leader's outbox; the same script that silences follower → service-worker messages installs it | Real-app leader suite, 2 runs: all 17 P1 rows at the expected server count; P2 suite 16/16 |
| **P4 limits** | The follower's IndexedDB starts empty in leader mode, so follower UI that reads persisted data can differ; the patch is undone in the live document when isolation is released, but the `__iron_follower__:*` databases stay in origin storage and the leader's `indexedDB.databases()` lists them. localStorage, Cache Storage and OPFS stay shared, and follower worker scripts still use the shared IndexedDB. Iframe clicks are routed one level deep (a cross-origin frame inside a same-origin frame still gets the page click); the frame lookup is bounded to 250 ms per click and falls back to the page click. Structurally matched follower requests wait at least 1 s for their response. Within one gesture a differing non-identity string field (for example a label) is accepted. Differing values that look neither random nor time-like outside a gesture still do not match and fall back to the deadline policy. Correlation remapping in the replayed body still covers only the known volatile key names |
| **P5a status** | In leader mode the WebSocket/SSE mux gives the upstream socket to landscape: a portrait socket that opens first waits up to the follower deadline for landscape's socket and then joins it as a follower. Outbound portrait frames go through the same leader/follower matcher as HTTP (one per channel, keyed by the canonical frame hash, matched one for one), replacing the 1500 ms first-wins window. Landscape frames always go upstream. A portrait frame with no matching landscape frame by the deadline is dropped under fail-closed or sent under fail-open, and either way is reported as a divergence. Downloads and popups are claimed by role: landscape always wins, and portrait's copy is denied under fail-closed (under fail-open it keeps the old time-window claim) | Real-app P2 suite in leader mode: 20/20 exact, including p5wsown (portrait opens first, landscape owns: L/P 1/0), p5wshb (heartbeat with portrait 3 s late: 5 frames, previously 10), p5wsfoc (0, previously 1) and p5wsfoo (1). P1 leader-mode suite unchanged at 17/17; symmetric mode unchanged |
| **P5a limits** | Under fail-closed a portrait socket that landscape never opens is closed with 1008 (`mux-leader-socket-missing`). Portrait frames are held until landscape's matching frame or the deadline, so portrait-only frames arrive up to the deadline late, and under fail-open they can reach the server after later frames. SFS2X handshake and login frames keep their existing once-per-socket handling by channel role. Sockets opened from workers or iframes are still outside the page shim. Each channel's matcher holds at most 256 unclaimed frames per side, so a portrait pane lagging behind a fast stream (more than 256 frames within the deadline) gets divergences, and under fail-open duplicates. The matcher's unclaimed-frame TTL is fixed when the channel's first frame arrives. Under fail-open, if portrait claims a download or popup first, both panes' copies proceed and no divergence is reported. The 110 ms echo guard is unchanged (P5b) |
| **P5** | WS owner = leader; follower outbound frames held or dropped by the same policy; `claimEffect` by role; echo ledger + focus/cursor source test replaces the 110 ms guard | 1000-step randomized two-pane input fuzz: 0 echoes, 0 lost inputs; upstream WS frames exactly equal the leader's frames |
| **P6** | Follower shim: drop cross-pane `storage` events, namespace `BroadcastChannel`; optional lab mode (seeded random, fixed Date) | "Open in another tab" fixture shows no modal. **Acceptance hash:** a viewport-agnostic state hash (URL + `[data-testid]` text + form values + sessionStorage) is identical in both panes after N scenarios. A raw DOM hash would differ legitimately in responsive layouts |

Once P2–P5 have held, the 260/400/8000 ms SPA heuristics and `spa_auth_reconcile` should become removable, because the follower receives the leader's auth responses and storage directly. Delete them only after P1 metrics confirm.

```markdown
# ADR-001: Fixed effect-leader per dual tab
## Context
Every dedup layer is symmetric, first-wins and time-windowed. Leaks depend on timing; tests flake under load.
## Decision
Landscape is the sole issuer of side effects. Follower mutations and effects are satisfied from the leader's flight, matched by canonical key plus occurrence count. Unmatched ones follow a per-tab fail-closed/fail-open deadline policy.
## Consequences
+ Exactly-once upstream effects, no timing races, one transport layer.
- Follower-only effects (responsive code paths) are blocked or delayed and must be surfaced as divergence events; follower loses SW offline behaviour.
## Alternatives Considered
Symmetric windows (status quo), MITM proxy, protocol.handle, determinism injection, single renderer.
## Status + Date
Proposed, 2026-11-29. Reversible behind `dedup.mode`.
```

**Not verified:** CDP calls are named from protocol knowledge, not exercised in this Electron 35 build. Specifically:
- whether page-level Fetch sees SW-served requests;
- whether `input-event` fires for CDP-injected input;
- whether file-chooser interception works in Electron;
- the Portals removal milestone;
- cursor behaviour in offscreen mode.

All §1 rankings come from reading the code; none was reproduced in the running app. The only thing run was M-07 itself.
