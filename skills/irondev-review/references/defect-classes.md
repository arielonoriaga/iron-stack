# Recurring defect classes

Distilled from external review findings (CodeRabbit + iron reviews) that were reproduced with a failing test before the fix. Read the section matching the change's risk. Each class: principle → one worked example → why. A match is a lead to verify on this source state, not a finding by itself.

## Idempotency and retries

- **Replay before re-validation.** An idempotent write returns the recorded result for a matching key after authn/authz and scope checks, before re-checking inputs that may have changed since.
  Example: a payment retried with the same key failed with "method inactive" because an admin disabled the method after the first call committed. Why: the caller cannot recover a result the server already recorded.
- **Shortcuts respect earlier side effects.** A fast path that skips a side effect first checks whether a previous attempt already started it, and mutually exclusive paths (claim an invoice vs close without one) take the same row lock and re-check each other's effect after acquiring it. Edge: in PostgreSQL a NOT EXISTS inside the guarded UPDATE keeps the old snapshot after a lock wait, so re-check in a new statement.
  Example: a zero-total checkout retry closed a session whose first attempt had already issued an invoice. Why: retries replay history, not just inputs.
- **At-most-once delivery for external sends.** Anything after the request may have left (client timeout, dropped connection, gateway 5xx other than "unavailable") is unknown, never auto-retried; only failures provably before sending retry.
  Example: a 502 from the WhatsApp gateway after delivery would have re-sent a reminder up to eight times. Why: duplicate messages and charges are worse than a manual follow-up.

- **Once means an atomic claim.** "Send once", "alert once" and "first reply" are decided by a conditional write only one caller can win (UPDATE … WHERE not-yet … RETURNING), never by reading history and then writing. A full-row save from a copy loaded earlier must not reset the claim column either.
  Example: an owner alert on a lead's first WhatsApp reply listed the events, saw no reply and inserted one; two back-to-back messages arrived as concurrent webhooks and both alerted. Why: consecutive inbound messages are concurrent requests.
- **Irreversible actions fail closed on bad input.** A flag that turns an action from preview into real (dryRun, confirm) has no default, and an unparseable body is a 400, never an empty object.
  Example: `c.req.json().catch(() => ({}))` plus `dryRun: z.boolean().default(false)` made a broken request send a real cold WhatsApp message. Why: the safe reading of a garbled request is "do nothing".

## Outbound recipients

- **Send to the identity you verified.** When a gateway resolves or normalizes an address (phone, email, account), compare its answer with what you asked and accept only mappings you can name; anything else blocks the send.
  Example: a landline written +54 351 000-1234 was looked up on WhatsApp, which answered with the mobile 549 351 000-1234, a different person; only a wa.me link written 54+10 digits may come back as 549+10. Why: a resolver that answers with a nearby identity turns a lookup into a wrong-recipient send.

## Payment providers and OAuth

- **Disconnect only on per-account revocation.** Token-refresh failures revoke one account only on the provider's per-grant code (OAuth `invalid_grant`); client, request, auth and server errors are global faults that keep the stored tokens. Edge: `invalid_grant` also means "token issued to another client", so a client-id change makes it global; confirm the client configuration before disconnecting.
  Example: treating any 400/401/403 from the token endpoint as "revoked" would have wiped every tenant's tokens after one mistyped client secret. Why: a global misconfiguration must never become per-tenant data loss.
- **Retryable until the resource is readable.** A correctly signed webhook whose resource cannot be fetched yet (404, timeout) answers a retryable status, not 200.
  Example: acknowledging a payment notification that arrived before the payment was readable left a paid charge pending forever.
- **Honour the quoted amount.** When the price changes over time (daily late fee), a payment matching a link we issued settles at the lower of the quote and the amount due at approval; anything else is flagged, not silently ignored.
- **Reversals and duplicates are first-class.** Refunded, charged-back or duplicate payments against a settled record raise a reviewable flag and an audit event.
- **Links are bound to the account that issued them.** Changing the connected account invalidates pending links; a stored link is reused only for the same account.
- **Never lose a rotated credential to our own failure.** After the provider rotates a token, persistence errors retry and never trigger a disconnect.

## Concurrency and locking

- **Lock, then read.** Values read before taking the row lock are stale; reload the inputs under the lock and act on those.
  Example: a billing sweep planned charges from a row read before locking and billed a subscriber suspended in between. Why: default isolation returns the current row only after the lock.
- **Lock the parent before aggregating children.** Close/reconcile operations lock the parent row first, then sum, and every writer that changes those children takes the same parent lock and re-checks the parent is still open after taking it; a parent lock nobody else takes protects nothing. Edge: under REPEATABLE READ the snapshot can predate the lock, so the close runs in READ COMMITTED or re-reads in a new statement after locking.
  Example: closing a cash shift summed movements, then locked; a payment committed meanwhile was missing from expected cash. Why: aggregation before the lock misses concurrent writes.
- **Scope in the write itself.** A write that depends on an authorization check carries the checked scope (tenant, location) in its own predicate under the lock.
  Example: pay/void/note handlers checked location access, then wrote by id; a concurrent location move bypassed the check. Edge: keep a single lock order across all writers to avoid new deadlocks.
- **Upsert constraints see the insert candidate.** INSERT … ON CONFLICT DO UPDATE validates constraints on the would-be-inserted row; partial patches use insert-defaults-if-missing, then UPDATE.
  Example: patching only a late-fee amount failed a pair constraint although the merged row was valid. Why: the conflict arm never runs for a rejected candidate.

## Authorization and data exposure

- **Projections inherit the route's scope.** A response enriched from a broader lookup (tenant-wide) applies the same scope check as the route before exposing fields — every derived field, booleans and null-vs-false included.
  Example: an entry response at location A included the plan and status of a subscriber owned by location B. Why: enrichment joins are an easy side door.
- **Persisted errors are codes, not transport detail.** Store and expose fixed error codes; log details server-side without PII.
  Example: a stored HTTP client error contained the internal service URL and was shown to tenants. Why: error strings carry hosts, bodies and phone numbers.

## Time and state

- **Decide with data valid at that moment.** Time-dependent rules either use data as of the event or bring derived data up to date before deciding — and a failed refresh fails the decision; it never falls back to the stale data.
  Example: coverage was granted because the overdue charge had not been generated yet; checking out closed the stay for zero. A later fix logged the refresh error and priced from stale charges anyway. Why: background jobs lag; money decisions must not.
- **Pin the subject across refresh and use.** When a decision refreshes data for an entity found by a movable key (plate → subscriber), the re-read must resolve to the same entity id, or the decision aborts.
  Example: billing was refreshed for Ana while the plate moved to Bruno, and the stay was priced with Bruno's stale coverage.
- **Persist what a settlement applied.** Replays return the recorded outcome (coverage, amounts, invoice totals); they never recompute from current owners or terms.
- **Attribute history by the owner at event time.** Records reassigned later (a plate moving between customers) need validity intervals with both ends (start and release), or event-time ownership.
  Example: a timeline showed the previous owner's visits under the new owner. Why: "current owner" rewrites history.
- **Block the harmful transition, not a supported legacy state.** When a fix would forbid a state older data still has, reject only the transition into the bad state.
  Example: requiring a plan on every edit would have broken legacy plan-less records; only removing an existing plan is rejected.
- **Limits count the unit the message names.** Character limits count characters, not bytes. Example: a 128-character key of non-ASCII letters was rejected.

## Frontend async state

- **Stale async results are dropped.** Before applying a response, confirm the user choice that started it is still current; a disabled button does not stop other inputs.
  Example: a slow "create customer" response replaced a customer the user picked after cancelling.
- **One derived value for validation and payload.** Visibility-dependent options (an invoice checkbox hidden after settings load) feed both checks and the request from the same derived value.
- **Selecting a record sets every dependent field.** Fill missing values with empty, never leave the previous record's values.
  Example: switching customers kept the previous customer's DNI and sent it with the new customer's id.
- **Re-apply controlled values after async options load.** A select whose options arrive later must re-apply its value; tests and browsers differ here.
- **Same input is not the same request.** Repeated loads of one resource (mount, retry, refresh after save) apply results in request-start order on both success and failure; an unchanged input does not make an older response current.
  Example: a slow initial abonado timeline overwrote the refresh triggered by saving a note.
- **Results keyed by identity merge, not replace.** Parallel lookups filling a map by id merge their results so a late batch cannot erase a newer one.
- **Whole-object saves carry a precondition.** Saving an entire record needs a revision/ETag or a changed-fields patch; client-side locks only protect one tab.
- **Lists have loading, error-with-retry and empty states.** Show "empty" only after a successful empty response.
- **Saves don't clobber newer edits.** Lock fields during the request, or clear/merge only if the draft still equals what was sent.
- **Global shortcuts skip every editable target** (input, textarea, select, contenteditable).
- **In-flight payments pin their dialog.** A dialog holding a pending payment cannot be dismissed; the idempotency key stays with the request that used it.

## Verification hygiene

- **Lock-based race fixes are proven by a test that holds the conflicting lock** in its own transaction, starts the code under test, asserts the code is actually blocked on that lock (bounded wait on the database's blocking-pid view, never a sleep), changes the relevant state, commits, and asserts the resumed code acted on the new state. Blocking alone passes even when inputs were read before the lock. Races without a database lock (stale async responses) are proven by controlling completion order instead.
- **Triage races by serial equivalence.** A check-then-read race is a defect only if no serial order of the same operations yields the same response, state and effects, and the contract does not require the check at the moment of the read (authorization does).
- **A wrapper around a check accepts only the tool's documented exit codes and never reuses an old report.** Example: a scanner wrapper parsed `stdout || '[]'` after a crash and read a report file left by the previous run, both reporting clean. Why: a failed check that reads as clean is worse than no check.
- **Concurrent builds isolate their artifacts.** Worktrees sharing one build directory can execute each other's test binaries; use a private target dir for evidence runs.
