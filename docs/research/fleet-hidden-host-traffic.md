# Hidden host traffic before ADR-022

On the seeded 1,500-process host, a hidden tab sent **26,032 B/s** against a
2,048 B/s budget. The old test measured 1,163 B/s over 60 s because it kept
only `system`. The two periodic full frames alone cost 14,160 B/s in the
125 s run.

## Hidden tab demand

`MainWindow::sync_hosts` in `crates/tl-ui/src/window/main.rs` sets
`any_surface_visible: true` and `cpu: CpuDemand::Total`. Other fields keep
their defaults. In `tl-engine/src/client_session.rs`, `window_visible` rules
out a tray-only surface. The host tab has no tray icons, so it passes.

The engine combines all sessions' demands with `background_demand` to choose
what to collect. It then applies each session's gates in
`ClientSession::snapshot`. A second window can put process records in the
hidden tab's snapshot even though that tab gets no process table.

## Seeded comparison at `56be95c4`

The earlier test used a seeded 1,500-process host with full rings,
desktop window churn and a process sweep every 10 s for device history.
It modeled the open window gates by clearing the table and services.
These numbers show how much a busy host can send under that model.

| Traffic | Bytes |
| --- | ---: |
| First full frame at 0 s | 865,533 |
| First Ack | 17 |
| Full frames at 60 and 120 s together | 1,769,971 |
| 123 delta frames | 1,481,844 |
| 125 Acks | 2,125 |

The 120 s frame held 2,333,393 B of series and 557,159 B of processes before
compression. All 123 deltas carried series. Ten carried processes and 39
carried device details. The other two process sweeps fell on full frames.
The fixture simulates process churn even for memory-only sweeps. Use the
engine measurements below for the collector behavior.

## Hidden host budget test

Run `heavy-build cargo test -p tl-remote --test budgets hidden_host -- --ignored --nocapture`.
The test starts a fresh engine for each history setting. It applies the
hidden demand through a session port and measures the snapshots the engine
publishes. It checks both rates against 2 KiB/s after both runs finish.
The test takes about 4 min 26 s. The measured 4,068 B/s with history on
exceeds the limit, so the test stays ignored by default.

## Engine measurements

On 2026-12-21 I ran four copies of the full engine at revision `158f8727`
on an i7-12700K. Each ran in its own process with its own state directory.
I used the test profile and disabled the helper. As in
`crates/tl-app/tests/live_engine.rs`, I copied `owner-desktop`, overlaid
`process-edge` and used the app and icon fixtures. Each second I added
100 busy and 100 idle ticks to the aggregate CPU line in the copied
`proc/stat`. Process files stayed fixed. The GPU and desktop services
could still report live data. These rates depend on the machine.

I set `history.device_metrics` in host settings and matched the local
background demand to it. Session 1 sent the exact `sync_hosts` demand.
In the shared runs, session 2 asked for the Processes table with the
columns in `crates/tl-server/tests/budgets.rs::processes_tab_demand`,
plus `gpu_process` for the GPU column. I counted only session 1.

After 8 s of warm-up I read `SessionPort::latest` at 0 s, then once a
second through 125 s. I used `DeltaEncoder::next_frame` and
`FrameWriter` in both directions and acknowledged each frame at once.
The rates include envelopes, compression and Acks. They exclude SSH,
transport headers and the first snapshot and Ack. No frame needed trimming.

| Sessions | History | First snapshot B | Full at 60 s B | Full at 120 s B | Server B over 125 s | Ack B | Total B/s |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Hidden | Off | 3,158 | 5,165 | 7,083 | 72,943 | 2,125 | 600.54 |
| Hidden | On | 11,074 | 25,469 | 30,092 | 506,395 | 2,125 | 4,068.16 |
| Shared | Off | 10,348 | 21,529 | 25,352 | 381,170 | 2,125 | 3,066.36 |
| Shared | On | 12,298 | 29,524 | 34,461 | 548,519 | 2,125 | 4,405.15 |

The first Ack added 17 B in each run. I also encoded the startup messages
separately. `Hello` took 41 B, `Welcome` 98 B and `SetDemand` 53 B.
These 192 B assume PID 1234, app ID `tasklens`, bridge mode, snapshots
enabled, host `fixture`, a 32-character machine ID and maximum-width
boot and instance IDs. Actual identity lengths vary.

The server can send a new publish as soon as the client acknowledges the
last one. I also polled every 5 ms and framed each new sequence with a
second encoder. This can miss publishes between polls. Each stream had
two full frames after bootstrap. The server's 2 s `SNAPSHOT_FLOOR` gives
a due snapshot priority over other traffic. It does not cap the send rate.

| Sessions | History | Frames after bootstrap | Server B | Ack B | Total B/s |
| --- | --- | ---: | ---: | ---: | ---: |
| Hidden | Off | 311 | 84,091 | 5,472 | 716.50 |
| Hidden | On | 445 | 855,937 | 7,884 | 6,910.57 |
| Shared | Off | 448 | 677,719 | 7,938 | 5,485.26 |
| Shared | On | 449 | 897,184 | 7,956 | 7,241.12 |

### Engine CPU

For the hidden session alone, engine threads used **0.34 CPU s with history
off** and **0.61 CPU s with history on** over 125 s. That is 0.27% and
0.49% of one core. I subtracted the probe thread's user and system time
(0.24 and 0.34 s) from the process totals (0.58 and 0.95 s), using
`/proc/self/stat`, `/proc/thread-self/stat` and `getconf CLK_TCK`. This
excludes framing on the probe thread and child processes. Each figure
comes from one run with the other three engines running alongside it.

### Collectors

Counts show how many of the 125 one-second intervals had a new
`health.sources[id].last_ok_ns`. A worker can report `Running` while it
waits for demand. A zero alone does not prove that the worker slept.

| Source | Hidden off | Hidden on | Shared off | Shared on |
| --- | ---: | ---: | ---: | ---: |
| CPU | 79 | 78 | 76 | 79 |
| Memory | 0 | 123 | 124 | 125 |
| Disk | 0 | 123 | 124 | 125 |
| Network | 0 | 123 | 122 | 124 |
| NVIDIA | 0 | 110 | 105 | 111 |
| Sensor values | 0 | 119 | 0 | 124 |
| Processes | 0 | 13 | 117 | 122 |

The other sources showed no timestamp changes. The worker gates in
`crates/tl-engine/src/workers` explain what the counters miss.

- CPU runs at 1 Hz. History also asks for per-core samples. CPU demand
  triggers the inventory scan. All four runs had valid inventory and CPU.
- History keeps memory, disk, network and GPU sampling active. Processes
  also requests these. This host returned one GPU from NVIDIA and no DRM
  updates. Sensors discover chips every 30 s without value demand.
- History alone requests a memory-only process sweep every 10 s.
  `reducer/apply.rs` publishes the records before it skips the table build.
  The Processes tab requests a full sweep every second. Its Network column
  requests socket attribution. The hidden session gets no connection rows.
- MetricHistory reported `Running` only with history enabled. Journal
  reported `Off` throughout. Neither session requested process details,
  startup entries, a recording or a history query. The remaining sources
  include desktop and system service listeners. Seven windows stayed
  present throughout the sampled deltas.

### Snapshot contents

| Final count | Hidden off | Hidden on | Shared off | Shared on |
| --- | ---: | ---: | ---: | ---: |
| Fast series, also the count of slow series | 25 | 283 | 152 | 283 |
| Process records | 0 | 55 | 55 | 55 |
| Device catalog entries | 70 | 112 | 114 | 114 |
| Disks in system totals | 0 | 11 | 11 | 11 |
| Networks in system totals | 0 | 8 | 8 | 8 |
| GPUs | 0 | 1 | 1 | 1 |
| Sensor readings | 0 | 29 | 0 | 29 |
| Disks in device details | 0 | 3 | 5 | 5 |
| Networks in device details | 0 | 8 | 8 | 8 |

Only the hidden-alone run with history off lacked memory totals. Device
details changed in all runs even though their header stayed `WarmingUp`.
No session requested a device history range. `device_history` held no
series or timeline. Its header was `Valid` with history on and `WarmingUp`
with it off. `history` had no span. Host settings stayed at revision 1.

The hidden session kept empty views for the table, connections, services,
startup, details and process series. Even an empty view costs bytes in a
full frame. A delta carries a part when its Arc changes, which can include
a header change with the same rows.

### Uncompressed bytes per part at 1 Hz

Each cell gives **bytes in the 120 s full frame / number of deltas carrying
the part out of 123 / total bytes in those deltas**. I encoded a frame
with just that part and subtracted the size of the same frame with no
parts. Compression works on the whole message, so the wire totals above
have no exact per-part split.

| Part | Hidden off | Hidden on | Shared off | Shared on |
| --- | ---: | ---: | ---: | ---: |
| `system` | 358 / 123 / 43917 | 2590 / 123 / 317941 | 2119 / 123 / 260680 | 2590 / 123 / 318617 |
| `series` | 80531 / 123 / 158492 | 734235 / 123 / 1655801 | 394993 / 123 / 968258 | 802179 / 123 / 1814743 |
| `processes` | 11 / 0 / 0 | 17696 / 13 / 7989 | 18720 / 123 / 3033 | 18720 / 123 / 3033 |
| `table` | 136 / 0 / 0 | 136 / 0 / 0 | 136 / 0 / 0 | 136 / 0 / 0 |
| `connections` | 13 / 0 / 0 | 13 / 0 / 0 | 13 / 0 / 0 | 13 / 0 / 0 |
| `services` | 16 / 0 / 0 | 16 / 0 / 0 | 16 / 0 / 0 | 16 / 0 / 0 |
| `startup` | 10 / 0 / 0 | 10 / 0 / 0 | 10 / 0 / 0 | 10 / 0 / 0 |
| `inventory` | 1469 / 0 / 0 | 1477 / 0 / 0 | 1477 / 0 / 0 | 1477 / 0 / 0 |
| `devices` | 3819 / 4 / 15276 | 5846 / 36 / 210456 | 5913 / 24 / 141912 | 5913 / 38 / 224694 |
| `health` | 102 / 78 / 7956 | 151 / 122 / 18403 | 143 / 123 / 17571 | 151 / 123 / 18557 |
| `windows` | 603 / 0 / 0 | 603 / 0 / 0 | 603 / 0 / 0 | 603 / 0 / 0 |
| `details` | 7 / 0 / 0 | 7 / 0 / 0 | 7 / 0 / 0 | 7 / 0 / 0 |
| `history` | 19 / 0 / 0 | 19 / 0 / 0 | 19 / 0 / 0 | 19 / 0 / 0 |
| `process_series` | 7 / 0 / 0 | 7 / 0 / 0 | 7 / 0 / 0 | 7 / 0 / 0 |
| `device_details` | 221 / 2 / 442 | 1807 / 23 / 41561 | 2017 / 23 / 46391 | 2017 / 22 / 44374 |
| `device_history` | 12 / 0 / 0 | 12 / 0 / 0 | 12 / 0 / 0 | 12 / 0 / 0 |
| `host_settings` | 12 / 0 / 0 | 12 / 0 / 0 | 12 / 0 / 0 | 12 / 0 / 0 |

## Protocol

`tl-model/src/remote_proto.rs` uses postcard for `ClientMsg::SetDemand` and
`ServerMsg::Snapshot`. The latter carries a `SnapshotFrame`. Both encode
struct fields by position. There are no field names or lengths to skip an
unknown field. A new field can shift the rest of the message.
`decode_payload` rejects leftover bytes with `TrailingBytes`.

The fixed bootstrap prefix holds the protocol number, app version and flags.
`Hello` adds the PID, app ID, bridge flag and snapshot request. `Welcome`
adds host identity. Neither lists capabilities. The later `health.caps`
bits describe engine features. They do not negotiate the wire format.
