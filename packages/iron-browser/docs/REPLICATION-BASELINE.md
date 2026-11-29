# Dual-viewport replication: P1 baseline

Status: measured 2026-11-29 on the working tree of `feat/replication-ledger` (base `6c7d42b` plus the uncommitted P1a/P1c effect ledger). Observe-only: no product behaviour was changed to produce these numbers.

## Method

`app/scripts/replication-baseline.ts` (run with `bun scripts/replication-baseline.ts --out <dir> --runs 3` from `app/`) does the following:

1. Serves fixture pages from two loopback origins: `http://127.0.0.1:A` (top-level pages, same-site iframe, worker and service-worker scripts, WebSocket) and `http://localhost:B` (the cross-site iframe). Each server counts every non-safe request to `/api/<scenario>` and every inbound WebSocket message on `/ws/<scenario>`. These counts are the ground truth.
2. Launches the app per run through the e2e harness: smoke mode, headless ozone, a fresh temporary user-data directory and control socket, and its own process group, which is killed on close.
3. For each scenario it opens a new tab with `browser_open {mode: 'dual', session: 'shared'}`. Mirror and dedup default to on, so the dedup gate (`dual && shared && mirror && dedup`) is active. It waits until both panes report `window.__ready`. For gesture scenarios it resets the ledger (`browser_effects {reset: true}`) and the server counters, then sends `browser_interact {action: 'click', viewport: 'landscape', mirror: true}`, which dispatches a trusted click in both panes. Timer scenarios get no gesture: the tab is new, so its ledger starts empty. After a settle period (3 s, 4 s for the form, 12 s for the timer) it reads `browser_effects {limit: 500}` and closes the tab.
4. Ledger figures count only keys and entries whose URL path is the scenario's `/api/<id>` or `/ws/<id>`. "Ledger upstream" is `landscapeUpstream + portraitUpstream + sharedUpstream`. "Server excess" is `max(0, serverHits - expected)`, the true number of duplicate upstream effects.
5. The ledger reports two duplicate metrics. `duplicateUpstream` is per canonical key (the dedup identity): `L + P - max(L, P)`. `endpointDuplicates` is per endpoint (method + origin + path). Entries that carry a `gestureSeq` are grouped per gesture and paired across panes with the same formula, so differing bodies still pair. A shared target (service or shared worker) adds `sharedUpstream - 1` per gesture. Entries without a gesture pair only by canonical key, because a timer leader that alternates between panes would otherwise look like duplicates.

Expected hits are 1 per gesture, or 1 per tick for R4 (5 ticks).

## Results (3 runs; raw: scratchpad `replication-baseline/p1e-final/`)

Re-measured after the P1c/P1e ledger fixes: service-worker recording, shared-target attribution, `endpointDuplicates`, dropping page requests answered by a service worker, and opaque key ids. Server hits were identical in every run. r9 and r10 are new scenarios.

| Scenario | Row | Expected | Server hits (median, range) | Server excess over expected | Ledger upstream L/P/shared | Ledger duplicateUpstream (per key) | Ledger endpointDuplicates | satisfiedByDedup | Ledger upstream == server (runs) | duplicateUpstream == server excess (runs) | endpointDuplicates == server excess (runs) |
|---|---|---|---|---|---|---|---|---|---|---|---|
| c0 fetch POST on click | control | 1 | 1 (1) | 0 | 0/1/0 | 0 (0) | 0 (0) | 1 (1) | 3/3 | 3/3 | 3/3 |
| r1 cross-site iframe fetch POST on click | 1 | 1 | 0 (0) | 0 | 0/0/0 | 0 (0) | 0 (0) | 0 (0) | 3/3 | 3/3 | 3/3 |
| r1c cross-site iframe fetch POST, click in parent relayed by postMessage | 1 | 1 | 2 (2) | 1 | 1/1/0 | 1 (1) | 1 (1) | 0 (0) | 3/3 | 3/3 | 3/3 |
| r1b same-site iframe fetch POST on click | 1 | 1 | 2 (2) | 1 | 1/1/0 | 1 (1) | 1 (1) | 0 (0) | 3/3 | 3/3 | 3/3 |
| r2 classic form POST submit on click | 2 | 1 | 2 (2) | 1 | 1/1/0 | 1 (1) | 1 (1) | 0 (0) | 3/3 | 3/3 | 3/3 |
| r3a fetch POST with unfamiliar random field (x_nonce) | 3 | 1 | 2 (2) | 1 | 1/1/0 | 0 (0) | 1 (1) | 0 (0) | 3/3 | 0/3 | 3/3 |
| r3b fetch POST with viewport-specific field (deviceType) | 3 | 1 | 2 (2) | 1 | 1/1/0 | 0 (0) | 1 (1) | 0 (0) | 3/3 | 0/3 | 3/3 |
| r4 timer POST every 2 s for 10 s (no gesture) | 4 | 5 | 5 (5) | 0 | 5/0/0 | 0 (0) | 0 (0) | 5 (5) | 3/3 | 3/3 | 3/3 |
| r5a navigator.sendBeacon on click | 5 | 1 | 2 (2) | 1 | 1/1/0 | 1 (1) | 1 (1) | 0 (0) | 3/3 | 3/3 | 3/3 |
| r5b fetch keepalive:true POST on click | 5 | 1 | 1 (1) | 0 | 0/1/0 | 0 (0) | 0 (0) | 1 (1) | 3/3 | 3/3 | 3/3 |
| r6a dedicated worker fetch POST on click | 6 | 1 | 1 (1) | 0 | 0/1/0 | 0 (0) | 0 (0) | 1 (1) | 3/3 | 3/3 | 3/3 |
| r6b service-worker fetch POST on message (click) | 6 | 1 | 2 (2) | 1 | 0/0/2 | 0 (0) | 1 (1) | 0 (0) | 3/3 | 0/3 | 3/3 |
| r7 BroadcastChannel/localStorage guard + IndexedDB outbox flush on click | 7 | 1 | 2 (2) | 1 | 1/1/0 | 0 (0) | 0 (0-1) | 2 (2) | 3/3 | 0/3 | 1/3 |
| r8 multipart/form-data with Blob on click | 8 | 1 | 2 (2) | 1 | 1/1/0 | 1 (1) | 1 (1) | 0 (0) | 3/3 | 3/3 | 3/3 |
| r9 page fetch POST intercepted and forwarded by a service worker (respondWith(fetch)) | 6 | 1 | 2 (2) | 1 | 0/0/2 | 0 (0) | 1 (1) | 0 (0) | 3/3 | 0/3 | 3/3 |
| r10 fetch POST answered by 307 redirect to a second POST hop | control | 2 | 3 (3) | 1 | 2/1/0 | 1 (1) | 1 (1) | 1 (1) | 3/3 | 3/3 | 3/3 |
| ws one outbound WebSocket frame on click (mux) | control | 1 | 1 (1) | 0 | 0/1/0 | 0 (0) | 0 (0) | 0 (0) | 3/3 | 3/3 | 3/3 |

## Confirmed leaks (design doc §1)

| Row | Confirmed? | Evidence |
|---|---|---|
| 1 iframes | **Yes**, both same-site and cross-site | r1b (same-site iframe) and r1c (cross-site OOPIF, gesture relayed from the parent by `postMessage`): 2 upstream POSTs per click, 1 extra. Ledger tags r1c as `iframe` in both panes. |
| 2 classic form POST | **Yes** | r2: 2 POSTs, resourceType `Document` in both panes. |
| 3 unfamiliar / viewport fields | **Yes** | r3a (`x_nonce`) and r3b (`deviceType` from `matchMedia`): 2 POSTs with 2 distinct bodies. |
| 4 timers | **Not reproduced** at natural load drift | r4: 5 of 5 ticks deduped (5 satisfiedByDedup, 5 upstream). The panes load well inside the 2.5 s TTL. The design's leak needs drift beyond TTL, and this fixture does not inject drift. |
| 5 beacons / keepalive | **Partially**. `sendBeacon` leaks; `fetch keepalive` does not | r5a: 2 POSTs, resourceType `Ping`. r5b: 1 POST, deduped as `Fetch`. |
| 6 workers | **Service worker leaks; dedicated worker does not** | r6a: 1 POST, the follower's worker request satisfied by dedup. r6b: 2 POSTs from the single shared service worker, which got one message from each pane. |
| 7 shared storage | **Yes** | r7: the BroadcastChannel guard fired in both panes and the `storage`-event guard fired in landscape in all 3 runs. Each pane enqueued one outbox item and **both panes flushed both items**. That made 4 requests, 2 satisfied by dedup and 2 upstream, so 1 duplicate business action. |
| 8 multipart | **Yes** | r8: 2 POSTs with 2 distinct bodies (the multipart boundary differs per pane). |

Controls: c0 (plain fetch POST) and ws (one mux WebSocket frame) give exactly 1 upstream effect.

## Ledger accuracy

"Ledger upstream == server" is 3/3 for all 17 scenarios. "endpointDuplicates == server excess" is 3/3 for 16 of 17 scenarios; r7 is the exception (see below). `duplicateUpstream` (per key) stays 0 where the panes' bodies differ (r3a, r3b, r6b, r7, r9), as designed. Read P1 duplicate counts from `endpointDuplicates`.

What changed to get there:

1. **Service-worker requests (r6b).** The SW target is shared by every page in the profile, and the runner's idle tab (`/idle` on the same origin) attached it first. The ledger recorded the requests under that idle tab, so the scenario tab saw 0. Shared targets (`service_worker`, `shared_worker`) are now recorded with `pane: 'shared'` in every tab that has a viewport attached to the target. They are counted as `sharedUpstream`, not credited to one pane. If the ledgering session detaches, recording is handed over to another attached viewport.
2. **Pane attribution for shared targets.** Chromium does not say which client caused a SW request. `Network.requestWillBeSent` from a SW session carries the SW script as initiator, not the posting page. So per-pane attribution is not possible from CDP, and these entries are marked `shared`.
3. **Cross-key duplicates.** `endpointDuplicates` (above) detects r3a, r3b, r6b and r7.

4. **Service-worker-forwarded requests (r9).** A page `fetch` answered by `respondWith(fetch(event.request))` appears twice in CDP: once on the page session and once on the SW session. Page-session entries whose `Network.responseReceived` has `fromServiceWorker: true` are now dropped, so only the SW's own upstream fetch counts. r9 reads `0/0/2` against 2 server hits.
5. **307 redirects (r10).** Each hop is a separate upstream hit. Chromium emits one `requestWillBeSent` per hop under the same requestId, and the ledger counts each hop once. r10 reads 3 upstream (landscape 2 hops, portrait 1 hop after dedup satisfied its first hop) against 3 server hits.
6. **Privacy.** `browser_effects` returns `keyId` (`METHOD origin+path#sha256(fullKey)[:12]`) instead of the canonical key. Query values, request bodies and WebSocket payloads stay in memory only, for equality checks. This document and the runner's JSON contain no key material (checked by grep).

Remaining weakness: r7's endpoint pairing depends on which pane's request won dedup for each outbox item. It paired in 1 of the 3 runs here (and in 3 of 3 in the P1c run). In the other runs both upstream items came from one pane, which yields 0.

## Caveats

- **r1 (click directly inside a cross-site OOPIF) produced 0 effects, and this is not a ledger regression.** A trusted mirrored `browser_interact` click on the iframe never reached the OOPIF document in either pane (no `pointerdown`). The same happens on the build from before the ledger existed (`6c7d42b`, no auto-attach): server hits 0, `down: 0` in both panes, raw in scratchpad `p1c/r1-base/run-1.json`. So it is a pre-existing input-routing gap for mirrored or agent clicks on OOPIFs. r1c measures the request leak with a parent-relayed gesture instead.
- The fixtures use loopback origins and synthetic pages. Real sites may use other request types.
- R4 runs without injected drift, so it measures the best case. A drift fixture belongs with P2's acceptance work.
- The ledger is reset after both panes are ready. Requests sent during page load fall outside the gesture scenarios by design.
- The numbers were taken on an uncommitted working tree that another change was editing at the same time (slow-device emulation, which is not on these request paths). Re-run on the commit that ships P1.
