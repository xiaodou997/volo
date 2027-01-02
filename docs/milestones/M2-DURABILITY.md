# M2: transactional automation storage and bounded dispatch

This is the durable delivery foundation, not a claim of full M2 completion.
The scheduler still scans every 15 seconds with at most four concurrent
workflows, but no longer waits for an entire batch before the next scan.

## Baseline evidence

On main `9481b18`, the storage implementation wrote each JSON's nextRunAt
before returning in-memory claims. An isolated exact-source Rust harness
reproduced two paths: a dropped claim between commit and execution, and a
successful first write followed by a failing later record write. Both
advanced an occurrence without preserving runnable work. The old baseline
also returned retryAt as scheduledFor on retries, losing lineage. These
are controlled regression fixtures, not reported production incidents.

## New invariant

- The local SQLite store (existing bundled rusqlite) is the sole authority.
  A transaction inserts pending attempts and advances nextRunAt together.
  A failure anywhere in the batch rolls back both; a pending attempt
  survives process exit and can be returned again with the same identity.
- Only a process holding the OS advisory scheduler lock may recover or
  dispatch. It retains the lock until exit; concurrent app processes can
  still read/edit through SQLite. Rust 1.89+ is required for std file locks.
- Before executing any tool, pending changes to running with an atomic
  compare-and-set; edited/deleted pending work is cancelled. A definition
  generation changes on edit, so returning to an identical configuration
  cannot attach a stale retry. Running work isn't retroactively cancelled.
- A terminal outcome and its eligible pending retry are committed together.
  The future dueAt gates execution, not visibility. The journal is the
  sole owner of new retries; the overview and unchanged saves project
  retryState from pending rows for the current generation. The first scan
  promotes older, still-valid JSON intents and clears them atomically.
  Original scheduledFor remains constant across attempts. An imported
  older retry lacks its original occurrence time, so its existing retryAt
  is used as the lineage anchor, not an invented historical timestamp.
- Running attempts surviving scheduler ownership loss become indeterminate,
  not automatically retryable. This avoids replay of an unacknowledged
  external effect. It does not provide exactly-once notifications, AI
  charges, or tool side effects. A known failure is eligible for automatic
  retry only if the completed prefix is safe to repeat and the failing
  step has not reported an effect (below).
- The existing wake policy remains one catch-up occurrence, skipping
  intervening slots (12:15 due, 12:47 scan, label 12:15, next 13:00).
  At the next regular deadline, an unstarted retry expires, whether still
  an intent or already queued. The scan cancels a pending retry and stages
  its normal replacement atomically. A worker rechecks the deadline at
  admission, so waiting for capacity cannot start a stale retry between
  scans. A pending *normal* occurrence keeps its identity across sleep
  or a long wait for capacity. It counts as the one catch-up even if a
  worker starts it before the scanner runs again. Admission advances any
  already-due next deadline in the same transaction as the running state.
  For example, a 12:15 job queued before sleep and started at 12:47
  retains its 12:15 label and is next due at 13:00, not 12:30. A failed
  schedule write leaves that job pending, with no effects started.
  Deadlines crossed **during** execution are not skipped at completion.
  Work admitted before the deadline can finish; the next occurrence
  cannot overlap it. Interrupted running retries become indeterminate.

### Daily schedules follow the device's local time

A daily 09:30 is a clock reading, not a 24-hour interval. On `e19349a`,
saving it in Tokyo and reopening in Shanghai before either deadline led
to a first run at 08:30. Going the other way ran at 10:30. The wrong UTC
cutoff also allowed expired retries or rejected still-valid ones.

- Only the **next unstaged daily slot** follows a zone change. Its optional
  `dailySlot` in the existing record stores the earliest eligible calendar
  date and an exclusive UTC lower bound (epoch milliseconds) fixed at
  creation or advancement. The UTC `nextRunAt` on disk is a projection at
  last write. On read, resolve the slot in the device zone, not from the
  current instant. Refresh the overview to see it. This applies to scans,
  worker admission before a scan, retry creation, and unchanged saves.
  No new service, wake timer, index or SQLite schema version is required.
- Tokyo Jan 2 09:30 is 00:30 UTC. Switch to Shanghai at 00:10 UTC:
  the first run belongs at 01:30 UTC. Switch at 00:40 UTC **after** the
  Tokyo run was staged: keep its identity and aim for Jan 3 01:30 UTC,
  not another Jan 2 run. If sleep spans several deadlines the existing
  one-catch-up rule still applies. The date floor never moves back during
  travel, and a date-line change cannot reuse the same scheduled instant.
- Repeated local times choose the first instant strictly after the fixed
  bound. For a gap, try the next valid minute within three hours on that
  day. Skip a date with no such minute. Projection uses the time zone
  reported by the OS/runtime; it does not detect travel independently.
- Existing journal IDs, planned instants, retry backoff and workflow
  bindings do not move. A pending retry still expires at the next regular
  deadline, now evaluated in the correct zone. Intervals stay UTC-based.
- Legacy daily records with no slot retain their first UTC deadline. Its
  original zone and lower bound cannot be recovered reliably. The next
  advance or a newly enabled schedule sets both bounds. Older clients
  ignore the bounds and can drop them on write; stop them before upgrade.
  Do not switch writers between versions during travel.

Run `cargo test --locked --lib ai::automation::storage::tests::daily` in
`src-tauri`. Tests use fixed offsets and temporary SQLite stores, including
old UTC projections and admission before the next scan. On a spare
profile, verify that a time-zone change is visible on refresh and after
restart; compare the original scheduled instants in history. Do not use
workflows with real effects for this check.

#### Transition boundaries and scan cost

At the end of a clock rollback, a time-zone lookup can still offer the
expired offset for the first minute **after** the repeated range. On
`40ec84d`, a 02:00 plan on 2027-11-07 in Los Angeles ran at 01:00 PST
(09:00 UTC instead of 10:00 UTC). On Lord Howe Island, 2027-04-04,
it ran at 01:30 instead of 02:00. For ambiguous results, convert each
candidate back through the device zone and discard any that do not
match the requested wall minute. Genuine repeated times still use the
earliest valid candidate after the plan's own lower bound.

Spring gaps are different: a batch remembers at most one observed range
of missing minutes, not a UTC answer. Recheck the requested minute,
the far edge and the first valid minute. Each plan keeps its own
three-hour limit and date boundary. The range expires with the SELECT.
The scanner still validates every definition, including disabled and
future rows, before writing anything. Only actionable rows survive the
read, including missing deadlines and legacy retries. The overview still
returns every plan. No schema, interval, or queue-order change.

Run the `ai::automation::` tests including `end_of_fold`, `shared_gap`
and `scan_validates_discarded_rows`. For a process-level comparison,
use separate test processes and disposable stores, never a user's clock
or active workflows. Check 01:59, 02:00 and 02:01 on the above dates
against actual admissions, not only displayed deadlines. Also test
Los Angeles on 2027-03-14: both 02:01 and 02:30 should move to 03:00.
For scans, compare idle plans sharing the missing minute with a normal
day and with staggered minutes. These timings measure reading, resolving
and filtering definitions, not workflow execution or UI latency.

### Missing MCP stdio replies

An MCP server can perform an operation and never reply. The original
stdio timeout looked like a normal workflow failure, so a configured
retry could repeat the effect. In an isolated duplex counter fixture,
the same 12:15 occurrence ran twice at 12:15 and 12:16 and left two
orphaned senders. With this change the counter advances once, the
attempt is indeterminate, and no sender remains. A normal reply still
completes once. The fixture uses a 100 ms injected timeout, a mock
tool, SQLite and a simulated schedule, not a real third-party service.

Before any byte is written, timing out is still a known non-dispatch.
After writing starts, a timeout, write failure or lost connection means
**check the effect before taking further action**. Missing or contradictory
result/error envelopes also produce an unknown outcome. The scheduled
occurrence is not automatically retried. A late reply cannot complete
a different call. Cancelling a caller unregisters its ID, not the remote
operation; a broken partial line retires that writer rather than corrupting
the next request. A retired connection requires a fresh connection.

### Shared MCP startup and stdio recovery

Scheduled workflows, manual runs and the Agent share one registry. During
setup, concurrent callers for the same configured server name share one
handshake. Incomplete connections are not published. Rejected, timed out
or cancelled initialization releases the directly launched child; a later
setup can try again. App shutdown stops setup and clears the registry.

After EOF, a **new setup** can replace the stdio connection. A broken
writer also retires once other outstanding replies have drained. A busy
writer or a slow reply alone does not restart a server. Reconnecting
does not send the lost call again. This is not live configuration reload
or a guarantee about grandchildren started by a third-party command.

On `b280b5f`, four simultaneous startup requests launched four copies of
one mock stdio service. The registry kept one entry even after the peer
exited, so a later call could not recover. With shared startup the same
fixture launches one process; after a lost acknowledgement, only a new
run requests the next connection. These are isolated Linux experiments,
not observations of a user's installed servers.

Run `cargo test --locked --lib ai::automation::scheduler::mcp_smoke` in
`src-tauri`. The tests launch this same Rust test binary as a mock MCP
server. A loopback socket controls the child while RPC goes over stdio.
The first occurrence receives no acknowledgement, no retry is staged at
12:16 and the next regular occurrence completes at 12:30. Other tests
cover shutdown during startup and after dispatch, rejected handshakes
and cancellation. No external MCP service or desktop access is needed.

### Missing MCP HTTP replies

On `b010547`, a loopback MCP counter received the same scheduled call at
12:15 and 12:16 after it read the POST and closed without replying. A
different response ID or an HTTP 502 containing a success body could
instead mark the attempt completed. Neither outcome is a reliable receipt.

The HTTP client now waits for a matching JSON-RPC reply, not a server
request with the same ID. An SSE event must be complete, but the stream
need not close. Only initialization may resolve a same-origin 307/308;
configure the final endpoint directly for other redirects. Tool POSTs do
not follow redirects or use reqwest's retry policy. Only initialization
sets the session ID. Request construction and connection errors remain
ordinary failures. Timeouts, lost or malformed replies, mismatched IDs
and non-200 responses to tools/call are **indeterminate**. Check the
remote effect before acting again. Both transports preserve explicit
RPC/tool errors and allow empty content arrays, not missing content.

An isolated Linux test used the MCP registry, workflow executor and
SQLite storage with a mock server. For each of 14 responses, schedule a
15-minute task with one retry after a minute; scan at 12:15, 12:16 and
12:30. In 20 repeat runs the 10 ambiguous cases never caused a 12:16
retry or a false success. The explicit rejection still retried, the three
successful cases completed, and all cases ran at 12:30. These simulated
times are not production telemetry. Run the in-tree transport regressions
with `cargo test --locked --lib ai::mcp::` from `src-tauri`.

### Expired HTTP sessions

For [handshake-based MCP sessions](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports#session-management),
a tool POST carrying a session ID that receives HTTP 404 retires that
client. The call remains **indeterminate**. The next run's setup shares
a fresh initialization without the expired ID and reloads the tool list.
An older in-flight call can still finish, but its reply cannot retire or
replace the new client. A 404 without a session ID or a 502 does not
trigger renewal. This is not a migration to the [per-request protocol](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning).

In a loopback test on `7c5a86a`, a mock server returning 404 for its
expired session saw that same ID again at the next scheduled occurrence.
After this change the 12:15 call is still not retried at 12:16, but
the 12:30 occurrence uses a new ID and succeeds. The fixture counts
two tool requests across two occurrences, not a replay during recovery.

### Scheduled AI requests

The M1 timeout remains 60 seconds. For background runs it now stops the
workflow as **indeterminate** instead of treating elapsed time as proof
that the provider did no work. Before trying again, check provider usage
and any effects from earlier steps. No prompt, response body or endpoint
URL is included in the new transport errors.

- Use the final OpenAI-compatible base URL. The scheduler does not follow
  redirects or enable reqwest retries. Dropped or unreadable responses,
  missing messages, gateway errors, HTTP 408/499 and redirects do not
  trigger a new automatic attempt.
- Local configuration, request construction, connection failures and HTTP
  rejections such as 400/429 retain their previous retry eligibility.
  Receiving an unusable answer is different from a rejected HTTP request:
  the provider may already have processed it. Interactive clients and
  streaming chat are unchanged.

The background AI step asks for text, not tool calls. It checks the raw
first choice **before** the interactive parser can discard refusal or tool
metadata. For a 200 response:

| Receipt | This occurrence |
| --- | --- |
| Nonblank text, no conflicting fields, `finish_reason: "stop"` or omitted | Continue with the original text. |
| Blank answer, explicit refusal, tool/function call, truncation, filtering or reported interruption | Failed. Stop without automatically resending. |
| Missing message, embedded error, malformed metadata or unrecognized/explicitly null finish reason | Indeterminate. Check provider usage before retrying by hand. |

The next normal occurrence is independent. No provider-supplied reason,
answer or refusal is copied into these errors. For the relevant finish
signals see the [OpenAI](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)
and [DeepSeek](https://api-docs.deepseek.com/api/create-chat-completion/) response schemas.
Run `cargo test --locked --lib unusable_ai_answers` from `src-tauri` for
the loopback request, following tool step, audit and SQLite retry checks.

In a Linux loopback fixture, a mock provider read the POST and withheld
the reply. Previously a one-minute retry repeated both the AI request
and an earlier counter step. With the full 60-second deadline the same
occurrence sent one request and ran the counter once. In 12 shorter
runs (11 cases each, alternating with/without the counter), all six
uncertain cases skipped the simulated 12:16 retry and still ran at 12:30.
These are request counts, not evidence of provider billing.

### Scheduled output lifetime

Manual runs still return the full step timeline and the final result.
The scheduler consumes statuses, errors and retry evidence, not the tool
outputs. Both modes run the same steps with the same inputs and stop
checks. While scheduled work is running, the context keeps one value
per completed step for later bindings and AI prompts. The previous value
is looked up by step ID, not by sorting keys. Nothing consumes the final
step's output, so it never enters the scheduled context. The internal
receipt no longer holds output payloads while waiting for the audit write.
This does not change the history format or redact arbitrary error strings.

From `src-tauri`, run `cargo test --locked --lib scheduled_steps_see`.
The fixture compares manual and scheduled tool arguments, the AI prompt
and execution metadata. Stop, retry and ambiguous AI response tests also
exercise the scheduled path. JSON null remains distinct from no prior step.

In a Linux release-mode executor probe against `aefbfa4`, eight synthetic
steps each returned an object with a small ID and a 1 MiB string. The
runner checked the previous result and first step on subsequent calls.
Across 16 alternating pairs of fresh processes, the median process peak
RSS fell from 20,866 to 9,646 KiB. The median of per-process median run
times was 5.04 vs 0.90 ms (three warmups, 15 measured calls per process).
This isolates large payload handling, not a typical file read, actual
tool latency, UI performance, audit I/O or a device memory guarantee.
The manual serialization controls showed mixed timings. No manual
speedup is claimed.

### Invalid references fail before the first step

Only whole tool argument **values** are bindings. The checker and resolver
share the same grammar: `${input}` is always available, `${previous}` needs
a preceding step, and `${steps.id}` must name an earlier step (including
an AI step). Object keys, embedded tokens, AI prompts and values returned
by a binding aren't templates.

Manual runs and scheduled attempts check the actual definition before
MCP setup or any tool or AI call. A bad reference fails the occurrence
without retry or a fabricated step history. The next regular occurrence
can use a repaired definition. A changed, bound retry is still skipped
before this check. The editor keeps broken drafts available for repair;
users can pause existing schedules. Preflight, new grant requests and
enabling a schedule report the step number without echoing arguments.

Regression: in a synthetic three-step workflow, the second tool used an
empty, missing, self or forward reference in a nested argument. Across
manual and scheduled runs, all eight cases used to reach MCP preparation
and issue the first mock notification. None now reach either. Eight valid
controls still completed all three steps. This checks admission, not
whether an OS notification is displayed or a remote tool succeeds.

### Known failure after completed steps

A retry runs the workflow from step one, not from the failed step. The
scheduler checks the result against the exact definition it ran. A failed
first step or a failure preceded only by `fs_read`, `clipboard_read` or
`skill_load` may be eligible for the configured retry policy. Earlier
successful AI calls, notifications, writes, launches, plugin calls, MCP
calls and unrecognized tools block replay. A tool name ending in
`fs_read` does not make a plugin or remote tool a builtin.

The journal still records **failed**, not indeterminate or completed.
No retry is scheduled; the next regular occurrence is independent.
Workflow history includes the optional `retryBlockedByPriorStep` flag
for these scheduled failures. This explanation does not depend on the
current, possibly edited workflow. Manual runs and old history are
unchanged. No outputs are saved for resuming a run.

Example: a counter step succeeds, then a loopback AI provider returns
HTTP 429. With one retry after one minute on a 15-minute schedule, the
counter used to run at 12:15, 12:16 and 12:30. It now runs at 12:15 and
12:30 only. Without the counter, the rejection still triggers the 12:16
retry. This does not roll back a partial run or guarantee that a failing
tool had no effects of its own. Check prior effects before retrying by hand.

### Workflow edits across windows

Changing a workflow ID in the editor saves a **new** definition; it cannot
replace another task's workflow. To update a saved ID, explicitly load it.
A refresh updates the list, not the draft or its base revision. If another
window saves or deletes that ID, keep the draft, refresh and choose the
new version (confirm before discarding edits), or save under a free ID.
A failed or lost acknowledgement does not authorize a blind second write.

- The desktop list and save receipts include an opaque revision. Save
  without an expected revision is create-only; update and delete compare
  against the original read. No revision comes from the JSON editor.
- Volo writers lock one stable file in the workflows directory during
  lookup, comparison and same-directory replacement or deletion. They do
  not lock the replaceable JSON inode. Keep the lock file in place. This
  is a cooperative protocol, not protection against unrelated programs
  modifying files concurrently. Readers still work without taking the lock.
- Revisions cover the exact bytes, including a fresh `_voloWriteId` on
  each save. This distinguishes identical Volo replacements, even after
  deletion. Reading legacy files does not rewrite them. Restoring identical
  bytes externally cannot be distinguished. The extra field is ignored by
  execution and retry comparisons. Neither permissions nor schedule IDs
  change. Stop old clients before upgrading; they don't check revisions.
- In two windows load A, change A in one, then try to save and delete from
  the other, also after refreshing. Verify the newer definition survives.
  Try changing A's ID to an existing B and to an unused C. Only the latter
  should create a copy. No workflow needs to run during these checks.

### A retry must not silently switch workflows

A plan revision only covers the schedule, not edits to the workflow file.
A 12:15 failure could queue a 12:16 retry, then run a newly saved action
under the old occurrence **and** again at its normal 12:30 deadline.

For a retryable failure after loading a workflow, the pending row now
carries a SHA-256 digest of the parsed steps, workflow ID, plan generation
and original scheduled time. The loader streams the same in-memory
definition into the digest that the worker will use. No extra file read,
worker, or copy of the tool arguments or AI prompt is needed. The direct
`sha2` dependency was already present in the lockfile. Plans without retries
skip hashing. No new permissions are granted.

- Compare **before** MCP setup, model calls or tools, even on the last
  retry. A mismatch cancels just that attempt (查看记录 → 已跳过重试,
  `workflowChanged: true`). No workflow ran, so there is no workflow run
  record. A racing stop request does not change the reason. The next
  normal occurrence still uses the latest definition.
- The display name and file whitespace do not participate. Step order,
  IDs, arguments and prompts do. This compares serialized parsed steps,
  not semantic equivalence: even changing object key order can matter
  if the JSON implementation preserves it. Restoring identical steps is
  allowed. Edits after the worker loads its copy do not interrupt it.
- A transient load error retains any earlier binding for the next retry.
  A workflow never successfully loaded, or a retry imported from an old
  store, has no known steps to compare. It keeps the existing first-load
  behavior. **Cancel legacy pending retries before changing workflows**
  if their old contents cannot be verified. Later eligible failures bind
  the loaded steps. Changes to grants, model settings, tool implementations
  or files read at run time are not changes to the workflow definition.

Regression: run `cargo test --locked --lib retry_checks_the_loaded_steps`
from src-tauri. The mixed process-exit fixture also checks that a retry's
binding survives a restart but never leaks into a normal occurrence.

### Incomplete built-in file writes

Opening an output for overwrite can truncate the old file before the
first byte is written. If `fs_write` opens the file and then writing
fails, the final contents are **indeterminate**. Check the destination
before trying again. The workflow stops, the scheduler does not replay
the occurrence and the Agent does not automatically continue the batch.
An open error still follows the existing failure policy. The next normal
occurrence can still overwrite the file; disable the plan before that
deadline if you need to preserve a manual repair.

This is a retry guard, not atomic replacement, rollback or a guarantee
that successful writes survive a power loss. From `src-tauri`, run
`cargo test --locked --lib partial_file_write`. The fixture checks the
SQLite retry decision with a failed open, a writer accepting zero bytes,
a writer stopping mid-character and a successful write. Only the failed
open should admit the 12:16 retry. All cases admit the regular 12:30 run.

### Failures inside a headless plugin step

A plugin can submit a notification and then throw **in the same step**.
The Rust host tracks acknowledgements for the whole QuickJS invocation,
including initialization. A successful notification submission, clipboard
write or database mutation (including storage aliases) followed by a script,
promise or result-encoding failure is **failed**, with no automatic retry.
History explains this without attributing it to an earlier step or saving
the plugin exception. This is not a rollback or proof of notification delivery.

A read or an explicit rejection before any write leaves retry eligibility
unchanged. A lost acknowledgement overrides even a successful JS return:
the outcome is **indeterminate** and later host calls are blocked. The
next normal occurrence is independent. The guard does not deduplicate
deliberate repeated writes within a script or a manual rerun.

Run `cargo test --locked --lib ai::automation::scheduler::plugin_smoke`
from `src-tauri`. The fixture uses QuickJS, SQLite and a simulated host.
With a 15-minute interval and a one-minute retry it expects submissions
at 12:15 and 12:30, never 12:16.

## Dispatch and capacity

- The old scheduler awaited the slowest workflow in the batch *before*
  sleeping another 15 seconds. The scanner now uses an interval that skips
  missed timer ticks. The durable occurrence policy above remains separate.
- Even at full capacity, a scan can stage unrelated due work on disk. The
  scan still visits all definitions, but returns only a capped count; it
  does not allocate a task or load a second queue for every pending job.
- Up to four Tokio tasks each select **one** pending attempt and transition
  it to running under the same SQLite write lock. Oldest due time wins,
  then insertion order for ties. The lock is released before any workflow
  runs. A free worker can drain further pending work immediately without
  waiting for other workers. An expired retry at the front pauses admission
  until the next successful scan replaces it; no busy loop.
- Scheduler database calls use Tokio's existing blocking pool, not dedicated
  per-job threads. SQLite contention and slow storage can still delay a scan;
  this is not a real-time deadline or a memory/CPU performance guarantee.
- On SQLITE_BUSY or SQLITE_LOCKED, retry the affected worker transaction
  after 250 ms and 1 s, at most twice. Each attempt is subject to SQLite's
  busy timeout. Backoff keeps the worker slot but releases the database
  connection used for the write and the blocking thread.
  - Before execution, reselect from the current queue and recheck the
    clock. A cancellation, edit or expired retry can change the winner.
  - After execution, retry only the terminal write, keeping the original
    claim, outcome and finish timestamp. Never rerun the workflow.
  - A rejected state transition or a lost worker reply is not a lock
    error. Persistent contention still surfaces an error; pending work
    stays on disk, and lost running attempts use the recovery path below.

On `aefbfa4`, a Windows restart test reported SQLITE_BUSY when joining a
worker. The log did not identify the exact SQL statement. In an isolated
Linux reproduction, holding the first admission's write lock for 3.34 s
caused competing admissions to exceed their 3 s wait. The same restart
test failed twice before this change and passed five times afterwards,
with the original 49 journal rows and 31 post-restart calls checked.
This is one reproduced cause, not a diagnosis of the Windows host.

Run `cargo test --locked --lib busy_admission` from `src-tauri`. A real
reader blocks a late admission's commit. Both the claim and the cadence
advance must roll back. After cancellation the next attempt admits the
other plan with its original timestamp and a newly evaluated deadline.

### Built-in text previews

The Agent and both workflow modes share `fs_read`. Resolving the requested
path and reading the approved file run on Tokio's existing blocking pool.
The normal permission decision still separates those operations. The
background path requires an Always grant for the resolved resource.
An unrepresentable path or a changed canonical target at the second
check is rejected. The check is not an atomic filesystem snapshot.

The reader keeps a 64 KiB buffer and at most 4,096 bytes of text plus
the existing byte-count label. It still reads to EOF: a malformed UTF-8
suffix or a later I/O error cannot be reported as a valid preview.
The bound is on memory, not bytes read or time for a slow file. Active
reads are not interrupted by a stop request. Headless plugin reads are
separate and unchanged.

On Linux, an isolated release build compared the old path on `6075145`
with the new one, using a current-thread runtime, a fixed in-memory
background grant and real temporary files. For 32 MiB of mixed text
(`中A文🤔` repeated, padded to size), median process peak RSS fell from
34,048 to 1,504 KiB. A 5 ms timer ran before the read finished in 0/60
vs 60/60 calls (12 alternating process pairs, five calls each). Small
cached reads cost more: for 4 KiB of ASCII the median of per-process
medians rose from 3 to 93 µs (300 calls per process). These are not
desktop latency or production permission-store measurements.

Run `cargo test --locked --lib -- file_preview fs_read` in `src-tauri`
for cutoff, partial character, late error, worker and resource checks.

### Recovery without restarting

On an admitted worker's first terminal write failure after the above
retries, the old dispatcher logged the error and left the row running.
That blocked even the next **regular** occurrence until Volo restarted.

The new dispatcher arms a receipt only after admission commits. Normal
completion disarms it. Losing the worker or its acknowledgement leaves
just the attempt ID for the existing scanner. Before admitting more work,
the scanner changes those exact IDs from running to indeterminate, without
re-executing the workflow or creating a retry. It never infers worker death
from a timeout, and never downgrades a committed terminal state. A later
regular occurrence remains eligible. This does not prove whether an external
service completed or stopped work.

If repair fails, the IDs stay charged to their worker slots until a later
scan acknowledges the write. Other slots can still dispatch. If all four
are occupied, admission waits rather than building an unbounded repair
queue. A permanent database fault still requires intervention. Process
exit (including release panic-abort) uses the separate startup recovery
under the scheduler lock; no in-memory ID is required across restarts.

### Scan cost with a pending backlog

The first draft still queried each definition's busy state even when its
next deadline was in the future with no retry intent. Skipping that query
does not skip any queued work: the ready count and admission use the
attempts table independently.

Isolated Linux release build, temporary SQLite databases on tmpfs, bundled
rusqlite 0.32.1. Create matching enabled 15-minute definitions at 12:00.
Scan at 12:15, leave all work pending and repeat at the same logical time.
Alternate order between the prior full claim (164b724) and the capped
scan. Discard three warm-ups; report the median of five rounds of 31
samples each (milliseconds; nearest-rank p95 within each round).

| Pending | Full claim p50 / p95 | Capped scan p50 / p95 |
| ---: | ---: | ---: |
| 10 | 0.195 / 1.686 | 0.094 / 1.178 |
| 100 | 1.547 / 3.724 | 0.332 / 1.577 |
| 1,000 | 12.508 / 30.872 | 2.126 / 7.674 |

This isolates the cost of rechecking already-queued work. The old call
returns every pending definition; the new scan returns a count of up to
four and defers individual reads to workers. It does not measure fresh
enqueue, admission, workflow throughput, physical disk, or end-to-end
latency. The prior scheduler did not rescan while waiting for a batch.

## Upgrade and rollback

Close older Volo processes before upgrading. The store uses the existing
app-data `automations/` directory, `automations.sqlite3` and
`scheduler.lock`; legacy JSON bytes are moved into `legacy-v1/`.
On first import, only JSON files in the original directory can seed a
new database. An archive is not a queue: it can contain plans that were
later disabled or deleted, or deadlines that have already run.

With legacy plans, the first transaction validates the entire set and
persists the definitions and generations with a non-runnable staging
version (`-3`). Before moving any files, a second transaction checks that
the root and archive together still match that set, without duplicates
or attempts. It finishes the moves and activates v3. If interrupted,
another opener can finish from that staging database without regenerating
IDs. No original file is rewritten. Empty installs and v1/v2 upgrades
do not need this extra transaction. Normal v3 opens do not scan the archive.

**If startup reports an orphaned archive or a staging mismatch**, stop
Volo and preserve the entire directory. A missing or empty database beside
archived JSON cannot be distinguished from an older interrupted import
without a staging record. Neither is resumed automatically. Recover a
matched offline backup, including the database, and reconcile past effects
before enabling schedules. Do not move archived JSON back to the root or
edit the schema marker. This does not detect a complete but stale backup.

Back up the whole app-data directory with Volo stopped before upgrade.
Do not run old and new binaries simultaneously. Old Volo cannot read the
SQLite state; a downgrade is not a normal rollback. Restoring a pre-upgrade
backup restores older schedule state too and may replay already performed
side effects; reconcile and disable scheduled automations before using
that backup. No procedure should delete the SQLite database merely to make
an old client start. The migration has not run on a real user profile.

Schema v2 adds a single `stop_requested` flag, off for existing rows.
The v1 upgrade sets the version marker in the same transaction as the
change. No status, index or history is rebuilt. Older
v1 schedulers reject v2 on open; do not manually lower the schema version.
First rehearse with an offline copy and check both the journal and upcoming
tasks before enabling a new scheduler. A new `stopped` audit record may
not be readable in older versions.

Schema v3 adds nullable `retry_digest` and a default-off `workflow_changed`
flag in one migration transaction. v1/v2 schedulers reject v3. Existing
rows remain unbound; never backfill them from today's workflow. Verify
pending IDs, prior stop requests and the next regular deadlines on an
offline copy. The comparison digest is cleared at admission or cancellation,
not exposed by the editor or journal API. This is not secure erasure, a
secret store, or tamper protection. Protect backups like the database.

The journal keeps occurrence identity, definition, timing, stop requests
and status, not workflow inputs/outputs or actual screen/clipboard content.
An interrupted terminal write can leave a running row until the next
successful reconciliation. Workflow Run History is a separate best-effort audit.

## Inspect and cancel a queued occurrence

In the launcher, type `自动化` or `automation`, then choose **查看记录**.
The view reads a fresh snapshot on open, filter change, or **刷新记录**,
not on a timer. Each page contains up to ten attempts, most recently
enqueued first. A stable attempt ID links to older pages even if new
attempts arrive. A missing cursor is an error, not a silent page reset.

- The default scope is the selected automation ID, or all IDs if none is
  selected. **仅当前任务** toggles that filter. History survives deletion;
  reusing an ID includes earlier definitions. The workflow ID on each row
  comes from the snapshot at enqueue time, not today's editable form.
- Only IDs, planned and due times, attempt number, stop and workflow-change
  flags and status cross this IPC boundary. The timestamps are shown in local time, not claimed actual
  execution or notification delivery times. Legacy retries without a known
  original time show only the retry deadline. Before the first scan, an
  older definition's retry intent is visible only in the overview.
- **仅待核实** finds indeterminate outcomes even beyond the first page.
  Check actual external effects before taking manual action. There is no
  replay button. An admitted attempt without a terminal record is not a
  guarantee that a worker is still alive.
- **等待重试** includes backoff and waiting for capacity. Use **取消本次重试**
  before admission, including during backoff. Returning to the overview
  reloads runtime state without replacing unsaved form edits.
- **取消本次排队** and **取消本次重试** require confirmation. SQLite compares both IDs and
  changes only pending to cancelled. If admission won the race, cancellation
  reports no change. A stale cancellation never becomes a stop request.
  A missing acknowledgement requires a refresh.

### Inspect a single run without replaying it

In **自动化 → 查看记录**, expand **查看本地详情** on a finished attempt.
The journal remains authoritative. The detail is a separate local audit,
not proof of delivery, a successful external action or a reason to retry.
For example, the audit may say completed but the process may have exited
before the scheduler could store the result. The row stays **结果待核实**.

New scheduled runs use `attempt-<journal UUID>` as their run ID and
file stem. A detail request reads the journal by primary key in read-only
mode and checks the plan owner and terminal state. It reads at most one
audit, validates its identity, workflow, planned UTC, retry and known
outcome, and returns only timing, status and step progress. It never
scans the history directory or starts a workflow. No new index or schema.
Manual runs and legacy files remain in normal history, whose recent list
is still capped at 100.

In **工作流 → 最近运行**, the count is the number of rows shown, not
the total on disk. Opening the tab loads a fresh list. Use **刷新** to
pick up background runs; reselecting the active tab is a no-op. If a
manual run settles in this editor while history is open, the list also
refreshes. Leaving the tab drops the list and any queued refresh, not
the run or its audit. A scan already in flight can finish but cannot
populate a later visit. Opening the editor or running in **本次执行**
alone should not invoke `workflow_list_runs`.

Missing exact detail does **not** imply the attempt never ran. Pre-execution
failures and failed audit writes can leave no file. Older files lack this
binding. Even a single match by name, planned time and retry can be a
different generation of a recreated plan. Do not guess or backfill a link.
As with the rest of local history, this assumes trusted app storage, not
tamper protection. Keep the journal and audit directory together in backups.

Run `cargo test --locked --lib ai::automation::commands::audit_tests` from
`src-tauri` to exercise the history cap, indeterminate status, legacy
singleton, stopped workflow, missing store and mismatched audit controls.

### Stop a running automation between steps

Choose **停止后续步骤** and confirm. **已请求停止** means the request was
recorded, not that execution has stopped. Refresh the journal for the
outcome. This only targets the named running attempt, not manual runs,
other retries or the next regular occurrence.

- A short SQLite read admits each workflow step, including the first.
  It reuses the worker's admission connection on the blocking pool.
  The query finishes before the call. No new poll loop or worker is added.
  A stop committed after that read cannot interrupt the admitted step,
  undo effects or abort background setup. A stuck call may still wait.
- **已停止** means at least one step was skipped. The journal retains
  `cancelled` with `stopRequested: true`; workflow history records
  `stopped` and only steps that ran. Normal completion of a final step
  stays completed, even if a stop was requested while it ran.
- Failure stays failed. If the stop was accepted, the same terminal
  transaction suppresses retry. If failure committed first, the old stop
  request is rejected; cancel the pending retry separately.
- A lost reply, a failed gate read or a crash with no durable outcome
  stays indeterminate, never a successful stop. Check actual external
  effects. No journal or audit entries are purged by this change.

Regression fixtures pause a simulated tool with a channel, request a stop
through a second connection and verify calls, journal, saved audit,
retry suppression and the next normal occurrence. They cover stop before
step one, between two steps, during the final step, known failure, lost
reply, unreadable state and the no-stop control. These are not physical
device, live third-party service or in-place user-profile tests.

### Journal reads with long histories

The optional-owner predicate used to scan unrelated attempts. Simply
using equality can instead sort the entire selected history: the existing
owner index orders by owner, **status**, then rowid. For one owner, merge
the six ordered status streams up to the eleventh rowid (ten rows and
one lookahead). Fetch definitions only for those keys. The global review
filter still visits indeterminate keys, but now sorts keys rather than
fetching all their definitions. The unknown indicator covers the entire
scope, not just the current page. No new index, migration or scheduler
write is required.

Isolated Linux release comparison against `1f8fd33`, bundled SQLite
3.46.0, files on tmpfs. Insert 100,000 synthetic records in time order,
the first 15 for one owner and the rest for another. Every 401st record
is indeterminate; among the rest, multiples of 13 failed, then multiples
of 53 cancelled; all others completed. Copy the closed database. Alternate
versions, discarding three warmups per case. Times include open, first
page, scope indicator and JSON serialization. Medians across five rounds
of 31 samples each, nearest-rank p95 within each round, in milliseconds:

| Scope | Previous p50 / p95 | New p50 / p95 |
| --- | ---: | ---: |
| First owner | 17.278 / 28.461 | 0.394 / 1.102 |
| Missing owner | 18.358 / 30.949 | 0.354 / 1.577 |
| Recent owner | 0.108 / 0.310 | 0.199 / 0.306 |
| Recent owner, indeterminate | 1.960 / 6.901 | 0.254 / 0.982 |
| All indeterminate | 1.728 / 5.004 | 0.371 / 1.469 |
| All attempts | 0.111 / 0.408 | 0.131 / 0.731 |

This trades some fixed work on already-local pages for bounded owner
lookups. It is not a general speedup or a measurement of a device, UI,
or workflow. To check for a scan regression without timing thresholds,
run `cargo test --locked --lib owner_page_does_not_walk` in `src-tauri`.
The fixture checks exact order and SQLite instruction counts for a rare,
frequent and absent owner. The adjacent paging test exercises all scopes,
including deletion and reuse of an ID.

## Validation

Run storage regressions on Linux, macOS and Windows. They include real
disposable SQLite transactions with injected SQL failures, migration
corruption/interruption, independent opens, compare-and-set, generation/ABA,
retry lineage, and a child test process that exits without Rust cleanup
before/after the running transition. The retry boundary fixture fails at
12:15, queues a retry due at 12:16, reopens at 12:31 and expects just the
12:30 regular occurrence. Controls cover legacy promotion rollback, a busy
worker at 12:30, rollback on replacement failure and an already-running retry.

Backoff control: on `81e21c8` a 12:15 failure with five-minute backoff
had no cancellable journal row at 12:16. At 12:20 the scan could stage
the retry and the worker could start it immediately. With early enqueue,
the row exists at 12:15; cancel at 12:16 and only 12:30 runs. Without
cancellation the same ID starts at 12:20, not before, and the normal
12:30 run is unchanged. These are controlled clocks, not timing guarantees.
Dispatcher tests use a controlled clock and gate the workflow callbacks
with channels. One keeps a job running through the next scan while an
unrelated job starts. Another stages ten jobs, holds four slots, and then
releases just one to drain six remaining jobs in order. A competing SQLite
writer tests the bounded completion path without running an external tool.
An injected terminal write failure reproduces the stuck row. A second
failed repair leaves the ID intact while an unrelated job runs; after
recovery only the later scheduled occurrence may start. Dropping four
workers also exercises bounded backpressure and a lost acknowledgement
after a successful commit.
M1 and scheduler smoke workflows use the same scan, admission and finish
boundaries. No real external effects or production profile are involved.
Physical install, real sleep/wake, OS authorization, signed release,
large-queue profiling and end-to-end migration on an actual user profile
still require acceptance.

### Repeated process exits with mixed work

From `src-tauri` run:

```sh
cargo test --locked --lib ai::automation::dispatch::restart::mixed_restarts_preserve_identity_and_do_not_replay_effects -- --exact
```

Expect **one passing parent test**, not zero matches. It runs in the
existing Linux, macOS and Windows test suites. Only the child helper is
ignored; the parent launches that exact test with a fresh fixture ID and
requires exit code 81. No app profile, network or desktop is used.

Six 15-minute plans share one disposable database across five exits.
Each child exits while holding the OS lock. At the same deadline it has
recorded one mock effect without a receipt (a), admitted another job
without performing its effect (b), and committed a known failure with a
one-minute retry (c). Three normal attempts remain pending (d, e, f).

| Gap from exit to recovery | a and b | c | d, e and f |
| --- | --- | --- | --- |
| 0 or 5 min | Old attempts become indeterminate; no call | Same retry ID at +1 min or immediately if overdue | Start original pending IDs |
| 15, 45 or 720 min | Old attempts become indeterminate; run one **new** normal occurrence each | Cancel expired retry; run one new normal occurrence | Original pending IDs count as the catch-up |

The new normal occurrence keeps the first missed deadline, not the
restart time. After each handoff the parent drains the real dispatcher
at five simulated 15-second ticks, from recovery through one minute later.
Only d's retryable failure should produce a new retry. Neither e's
non-replayable failure nor f's unknown outcome may produce one.
The fixture checks all 49 journal rows and 31 post-restart mock calls
across the five rounds, including IDs, original deadlines, attempt numbers,
call times, terminal states, earlier history, next deadlines and unchanged
editor revisions. These are process exits after commit, not power loss,
actual sleep, elapsed uptime or proof of external delivery.

### Sustained pressure with a controlled clock

From `src-tauri`, expect one passing test:

```sh
cargo test --locked --lib ai::automation::dispatch::tests::pressure::sustained_pressure_keeps_one_lane_live_and_history_exact -- --exact
```

Three 15-minute plans hold three of the four workers from minute 15
through minute 1,441. At each of 24 hourly deadlines, the remaining
worker must drain six plans in order. The next scan is one minute later.
The fixture drives the dispatcher and SQLite store, not the OS timer.

| Hourly outcome | Expected behavior |
| --- | --- |
| Success, failure after an effect, unknown result | No replay; keep three distinct outcomes. |
| Stop requested during execution | Keep the stop flag and the worker's cancellation. |
| Failure with one-minute backoff | Complete one retry with the original scheduled time. |
| Failure with ten-minute backoff | Cancel during backoff in 12 rounds. In the other 12, skip to the next hour and expire the retry. |

After release, each long-running plan catches up **once**, labelled
minute 30, not 1,440. Expect 174 workflow calls and 198 journal rows,
including 24 unstarted retries. Read all pages through the same projection
as the automation panel. Check each ID, owner, schedule, due time,
attempt, outcome and stop flag, plus the next deadlines and unchanged
editor revisions. Channels stand in for workflows. This is a bounded
regression test, not a day of physical uptime or a throughput benchmark.

### M2 acceptance checklist

- **Automated:** Match the exact candidate commit to the Linux CI and
  both Automation Durability jobs. Confirm the restart parent and pressure
  test ran, not just that the commands exited successfully. Include the storage,
  dispatch, permission, transport and frontend suites; retain failures
  and any skipped checks with their reasons.
- **Migration rehearsal:** On an isolated copy with external effects
  disabled, compare plan IDs, schedules, pending retries and history
  before upgrade, after reopening twice and after offline restoration.
  Follow [upgrade and rollback](#upgrade-and-rollback); never put a
  restored scheduler online before reconciling prior effects.
- **Device checks still required:** On a signed test build, use harmless
  fixture workflows. Sleep through several deadlines and check one
  catch-up, original labels and the next regular run. Check stop vs
  cancel, revoked permissions, actual notification delivery and visible
  journal states. Record build hash, OS, timezone and observed times.
  Recheck sustained operation and queue growth on physical storage.
- **Release is separate:** A skipped signing-dependent smoke check is
  not a pass. Record Developer ID, notarization and Gatekeeper results
  for the exact macOS artifact before release. This checklist does not
  freeze M2 or replace the [M1 baseline](M1-FREEZE.md).
