# Fleet jobd snapshot schema, version 1

Tasklens reads one JSON object from `job snapshot --json`. jobd supplies the
queue and cached worker status. Only jobd decides when a job can start.
[ADR-022](../ARCHITECTURE.md#adr-022-fleet-view) defines how Tasklens polls
the command and uses the result. Reject versions other than 1.

All timestamps are integer seconds since the Unix epoch. Counts are integers.
Resource amounts are JSON numbers and can include fractions.

## Local worker map

On the office desktop, add these entries to `settings.toml`. Use the absolute
path from `command -v job`. For a remote worker, copy the stable `id` from its
`[[hosts]]` entry into `host_id` in place of the example value.

```toml
[[fleet.workload_sources]]
id = "office"
command = ["/home/oystein/.local/bin/job", "snapshot", "--json"]
refresh_seconds = 5
timeout_seconds = 2

[[fleet.worker_map]]
source_id = "office"
worker_id = "local"
host_id = "local"

[[fleet.worker_map]]
source_id = "office"
worker_id = "home"
host_id = "0123456789abcdef0123456789abcdef"
```

Each source and worker pair can appear once. Each host can have only one worker
across all sources. Workers without a match stay unmapped.

## Reply and exit status

On success the command exits 0 and returns these fields.

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | integer | Always 1. |
| `jobd_up` | boolean | True on success. |
| `observed_at` | timestamp | When jobd took the snapshot. |
| `queue` | string | Queue ID, currently `office`. |
| `scope` | string | Currently `global`. One queue covers all workers. |
| `workers` | array of objects | Worker status records. |
| `workers_total` | integer | Number of workers in scope. |
| `waiting` | array of objects | Up to 200 requests, including jobs that are starting. |
| `running` | array of objects | Up to 200 running attempts. |
| `cut` | object | Counts of rows omitted from each list. |
| `cut.waiting` | integer | Omitted requests, including any starting jobs. |
| `cut.running` | integer | Omitted running attempts. |
| `waiting_total` | integer | Requests whose `reason_code` differs from `fits`. |
| `starting_total` | integer | Requests with `reason_code` equal to `fits`. |
| `oldest_waiting_submitted` | timestamp or null | Earliest `submitted` among requests excluding `fits`. Null if none wait. |

jobd computes the totals and oldest submission before it caps each list.
Use those values even if the visible rows suggest different counts.
For example, the truncated fixture has 207 waiting and 23 starting.
The command returns 200 of those 230 requests and sets `cut.waiting` to 30.

The command waits up to 1.5 s for jobd. If jobd does not answer, the command
exits 3 and returns only `schema_version` (integer 1), `jobd_up` (boolean false)
and `error` (string). Mark the queue unavailable immediately on any failure.
Keep the age of the last good snapshot. Expire data after two refresh intervals
using both `observed_at` and the local receipt time.

## Shared job fields

| Field | Type | Meaning |
|---|---|---|
| `name` | string | Basename of `argv0` followed by ` · ` and the lane, or the session if there is no lane. Use the basename alone if both are absent. |
| `session` | string or null | Session ID. |
| `lane` | string or null | Lane ID. |
| `project` | string or null | Matching project ID. |
| `prio` | string | Job priority. |
| `mem_gib` | number | Requested RAM in GiB. |
| `cores` | number | Requested CPU cores. |

## Additional waiting fields

| Field | Type | Meaning |
|---|---|---|
| `id` | string | Request ID. |
| `submitted` | timestamp | When jobd received the request. |
| `gpu` | boolean | Whether jobd charges GPU memory for this request. |
| `vram_gib` | number or null | GPU memory charge in GiB, or null without a charge. |
| `reason_code` | string | Latest admission or routing decision, whichever jobd logged last. |
| `reason_at` | timestamp or null | When jobd logged that reason, or null before the first decision. |
| `reason_short` | string | Full reason with each path replaced by `<path>`. Empty if absent. |
| `reason_text` | string | Raw reason from jobd's live log. Discard at parse time. |

The closed set of `reason_code` values is `fits`, `memory`, `cores`, `slice-cap`,
`pressure`, `cpu-pressure`, `interactive`, `key`, `starve`, `project`, `desk`, `gpu`,
`vram`, `route-skip` and `unknown`. Show `fits` as starting. jobd maps `behind`,
`critical-first`, `aged` and `drain` to `starve`. Unrecognized reasons map to
`unknown`. After a jobd restart each request stays `unknown` until jobd logs
its next decision.

jobd logs a reason again only when its kind changes. Show the reason's age
from `reason_at`. The numbers in the message can be minutes old even in a
fresh snapshot.

## Additional running fields

| Field | Type | Meaning |
|---|---|---|
| `attempt` | string | ID of this run. |
| `request` | string | Request ID for this attempt. |
| `worker` | string | Worker ID, currently `local`, `home`, `mizar`, `vega` or `trd-lab-pc`. |
| `unit` | string or null | Local systemd unit `job-<attempt>.service`. Remote attempts have null because the unit lives on the worker. |
| `start` | timestamp or null | When the attempt started, if known. |

Map the source ID and worker ID together to one stable host ID. Never guess
the host from its display name or unit.

## Workers

| Field | Type | Meaning |
|---|---|---|
| `id` | string | Worker ID used by `running[].worker`. |
| `hostname` | string | Worker host name. |
| `state` | string | One of `up`, `busy`, `off`, `unreachable` or `unknown`. |
| `routing` | boolean | Whether jobd routes work to this worker. |
| `held` | boolean | An office hold file, disabled routing to mizar or a Laben booking on the lab PC blocks jobs. |
| `away_gated` | boolean | The worker guard currently blocks jobs because someone is using the desktop. |
| `frozen` | boolean | The guard has frozen jobs. |
| `reason` | string | Explanation of worker status, empty if none. |
| `status_at` | timestamp or null | Last worker status time, or null if unavailable. |
| `eligible_since` | timestamp or null | Start of the current uninterrupted period of eligibility, or null while ineligible. |

jobd tracks eligibility on each status refresh. The worker must be `up` or
`busy`, with routing enabled and `held`, `frozen` and `away_gated` all false.
A gap over 90 s between status updates or a jobd restart resets the clock.
Hiding or restarting Tasklens leaves it intact.

jobd keeps no status for the lab PC. Its `status_at` is always null. With no
running attempt its state is `off` with routing off and `unknown`
with routing on. Low activity requires a unique mapped worker with status at
most 60 s old. A null `status_at` or `unknown` state rules it out. The worker
must remain eligible for the full configured duration (default 15 minutes).

## Privacy and fixtures

Keep job arguments (`argv`), working directories (`cwd`) and environment out
of the snapshot, model and UI. Job, session and project names are allowed
internal IDs. Show only `reason_short` in the UI. Clip long lines and show
the full `reason_short` in the tooltip. Never show or retain `reason_text`.
Keep live snapshots in memory only. Never log either command stream or
include snapshots in diagnostics or crash bundles.

Both [fixtures](../../crates/tl-queue/tests/fixtures/) use made-up data.
In `jobd-snapshot-fixture.json` the lock reason contains a fake credential
inside a private path. Only `<path>` should reach the model in its place.
The supplied `jobd-snapshot-fixture-truncated.json` keeps the earlier
unreachable lab PC example. Both fixtures abbreviate some memory reasons.
The live command replaces paths without shortening the rest of the text.
