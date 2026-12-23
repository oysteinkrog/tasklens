# All machines UI specification

All machines shows one row per host in the main window. These entries implement
[D-045](../DECISIONS.md#d-045-all-machines-fleet-view) and
[ADR-022](../ARCHITECTURE.md#adr-022-fleet-view) for E34. Use the tokens in
[foundation.md](foundation.md) and the host strip in [shell.md](shell.md#ui-shl-008-host-tabs-several-pcs-in-one-window).
Check each entry in light and dark themes on a private display.

### UI-FLT-001 All in the host strip

- **Where**: First in the host strip, before the local host.
- **Anatomy**: An “All” tab with the same selection outline as a host tab. It has no host number or meters.
- **States**: Show the strip with 2 or more hosts. Count offline hosts. With one host hide the whole strip.
- **Interaction**: Click All or press Ctrl+Shift+A in the Hosts context. Ctrl+1 through Ctrl+9 keep their hosts in tab order, even after sorting or filtering. Ctrl+0 keeps `ScaleReset`.
- **Data binding**: Read the registry list and window selection independently of table membership.
- **Build**: Bind the action in Hosts only. Keep the global page shortcuts outside Hosts.
- **Tests**: With 3 hosts, select All and each host by key. Repeat after hiding the first row. Check scale reset and the one-host case.
- **Phase**: E34 v1.

### UI-FLT-002 Window selection and focus

- **Where**: Main window, above each host's own page selection.
- **Anatomy**: On All the title is “tasklens - All machines”. Hide the main page tab strip and status bar. Keep host navigation visible.
- **States**: Restore All on restart if last shown and still available. Keep the last host and each host's page, filter, selection and scroll. If one host remains, select it. If all connections fail, keep all rows.
- **Interaction**: Entering All leaves compact view and focuses the page container. Disable host commands and host context menus, including keyboard dispatch. Opening a host focuses its page. Restore the selected row by ID on return (UI-FLT-010).
- **Data binding**: Use `All | Host(id)` for the window. Keep `tl_model::Tab` per host. Reserve `local` for the local host.
- **Build**: Give every missing `[[hosts]].id`, including disabled entries, a unique opaque 128-bit hex ID. Save atomically per ADR-011. Reject duplicates. Keep IDs across rename, reorder and reconnect. Give each new host a new ID. Check remote machine identity separately.
- **Tests**: Switch from two different host pages and back. Check focus, disabled actions and menus, restart, rename, addition and removal on All. Remove all but one host and check the remaining page.
- **Phase**: E34 v1.

### UI-FLT-003 Fleet page and update budgets

- **Where**: Main content area while All is selected.
- **Anatomy**: Page header with presets and filters, then the visible parts in UI-FLT-012. The table uses the container's focus handle.
- **States**: With at least 2 hosts, apply this demand matrix in `sync_hosts`. Keep tray and recording requests independent in every case. Remove strip demand with one host.

  | Main window | Selected host | Other hosts |
  |---|---|---|
  | Host visible | Page plus fleet | Fleet only |
  | All visible | Fleet only on every host | No main-page demand anywhere |
  | Hidden | Neither page nor fleet | Neither page nor fleet |

- **Interaction**: A committed filter change, fold, addition or removal updates the visible list once. Keep host entities alive through folds and filters. Report renames separately. Drop subscriptions on removal.
- **Data binding**: The page holds no host context. The registry in `tl-ui-base` creates one `FleetHostState` per `HostContext`. It follows that host's `SnapshotHub` and link across page changes. Share it with the tab. Send raw samples and freshness events to filters and Low activity even when the displayed values stay equal.
- **Build**: Only notify cached leaves whose displayed values change. Never notify the page or a container for an ordinary sample. Fleet alone or with tray demand fails the engine window test. A real page keeps its gates. At 1 Hz sample CPU, RAM, GPUs, memory PSI some and full, swap-in, CPU and GPU temperatures and throttle flags, disk activity and network use. Fleet starts no process sweep. Project each session separately. Fleet-only frames carry just fleet and framing metadata, even in full frames with history or another Processes session active. Exclude system totals, series and device catalogs.
- **Tests**:
  - Over 60 samples expect zero page renders, at most one render per changed visible row and tab per sample, and zero for unchanged hosts. Check the matrix including tray plus fleet, recording, a second Processes session and hiding the window.
  - Scroll with 15 hosts updating together, heat on, and change filters and presets. Measure UI thread CPU per frame per ADR-014. Require p50 ≤ 1 ms, p99 ≤ 2 ms and zero missed frames at 144 Hz (miss above 10.42 ms). Sample PSS from `/proc/self/smaps_rollup` every second for the fleet limit of 150 MB. Record fixture, hardware, revision and method.
  - At 1 Hz with all capabilities, run at least 125 s after bootstrap including 2 periodic full frames. Count compressed traffic both ways including acknowledgements. With 1 host shown and 14 hidden, allow 2 KiB/s per hidden host. On All allow 2,048 B/s per host and 30,720 B/s for 15. Exercise 8 GPUs with different winners, 8 changing units, health, history on and off and a second Processes session.
  - Report bootstrap and legacy traffic separately. The old hidden-host rates with history were 4,068.16 B/s alone and 4,405.15 B/s with Processes elsewhere. Compare engine CPU before and after with identical settings and fixture. Report CPU overhead without a v1 gate.
- **Phase**: E34 v1.

### UI-FLT-004 Table columns and meters

- **Where**: Under one shared header on All.
- **Anatomy**: Use table density and 28 px base rows. Use tabular figures and a meter with its number for each load. No sparklines. Give every row and meter an accessible name with its values.

  | Column | Content |
  |---|---|
  | Host | Name, group if set and GPU disclosure when available |
  | State | Tone, short reason, duration and any Low activity badge |
  | CPU | Total utilization in percent |
  | RAM | Load in percent, used and available GiB |
  | GPU | Busiest device label, utilization in percent and one +N marker |
  | VRAM | Fullest dedicated device label, load and amounts per UI-FLT-007 |
  | Workload | Active unit count and first unit name, or “unknown”. Reserve jobd names for the panel. |

- **States**: Honor each reading's validity independently. See UI-FLT-005 for missing data.
- **Interaction**: Header actions use UI-FLT-010. Hover a device cell for the labelled values.
- **Data binding**: Read `Snapshot.fleet` through the host state. RAM load is 100 × used / total from the same byte values as Overview. Use the reported available bytes separately. Require a valid positive denominator. Convert amounts to GiB only for display.
- **Build**: Up to 64 hosts use independent cached row entities in a scrollable plain column. Reuse `TlTreeTableHeader`, `ColumnLayout` and `TableSort`. Leave the virtualized tree body unchanged. Keep sort, group, membership, fold and GPU children in one visible-list model.
- **Tests**: Use 6 hosts including one offline, one legacy, one incompatible, one with 2 GPUs and one without a GPU. Compare RAM against Overview. Change one host and check that only its row renders in the table.
- **Phase**: E34 v1.

### UI-FLT-005 Row states and primary reason

- **Where**: Host state cell, with the same reason on the tab and attention strip.
- **Anatomy**: Show the state in words with the primary reason and elapsed time. Mark partial windows and uncovered sensors. For metrics, a dash means absent, “unknown” means missing data and 0 means measured zero.
- **States**:
  - Pulse on first contact. On failure show “offline 3 min” and the reason. Refresh elapsed time every 10 s from the first failure on the client monotonic clock. Keep it through retries. While reconnecting dim retained readings to 60% and disable host actions until the first complete frame. Install that frame and clear the failure.
  - On protocol mismatch show “engine X, needs Y” with the peer app version, peer protocol and required protocol. Request no data. Retry only every 30 s. Time incompatibility locally.
  - A connected peer without health shows “update engine” with local elapsed time. Keep supported fields. Without summary show only legacy CPU. Without units show unavailable workloads. Without health suppress Low activity.
  - A confirmed CPU-only host shows dashes for GPU and VRAM. A failed scan leaves inventory unknown.
- **Interaction**: Show the failure detail on hover. Freeze engine health duration on disconnect. Advance it only on engine samples. Discard readings if the machine, boot or engine instance changes.
- **Data binding**: Evaluate all rules whose windows have elapsed before Overview chooses its winner. Highest rank wins (1 first), then longest duration, listed source order, lowest device key and stable host ID.

  | Rank | Reason | Source order |
  |---|---|---|
  | 1 | Offline | Failed connection |
  | 2 | Incompatible | Protocol mismatch |
  | 3 | Memory | `MemStall`, `MemPressure`, `SwapIn` |
  | 4 | Hot | `CpuTemp`, `GpuTemp(idx)`, `CpuThrottle`, `GpuThrottle(idx)` |
  | 5 | Legacy | No fleet health |

  Any trouble wins. Otherwise Busy or CPU Saturated means working. Otherwise show calm with coverage. Keep Overview's own winner and 10 s hold.

- **Build**:
  - The engine uses one `tl-status` classifier across sessions without process attribution. Map sources to `tl-model` wire codes with throttle flags. Read each rule's value, device and start time as well as tone and state start. Keep sampling while another consumer supplies input. Pause uncovered rules when demand stops. On return shift start times past the gap, resume elapsed time if still true, otherwise clear it and apply normal release. Resume remaining holds. Reset affected windows on unexpected gaps over 3 s and all windows on engine restart. Mark them partial until complete.
  - Keep ADR-018's protocol and bootstrap tails. In `BootPrefix.flags`, bit 0 means refusal. Bits 1, 2 and 3 offer `fleet_summary_v1`, `fleet_health_v1` (includes maxima) and `fleet_units_v1`. Use the Hello/Welcome intersection. Mask unknown bits. Health and units each require summary but are independent. Publish per connection including local sockets. Use supported bits directly in process. Discard the old generation and renegotiate on reconnect.
  - Select the codec before the first message. Without summary keep both legacy layouts byte-identical. Substitute `{ any_surface_visible: true, cpu: Total }`, which counts as a window. Read package `CPU_TOTAL` from devices and series. With summary use v1 and only negotiated parts. Full frames carry the entire part. Against the acknowledged base distinguish unchanged, replacement and removal. Clear withdrawn data and send fresh data when demand returns.
- **Tests**: Stop and recover one of two local bridge engines. Check elapsed time without samples, version mismatch, partial capabilities and upgrade during retry. CPU at 96% alone is working. Hot or Pressure beats CPU saturation. A rule paused for an hour at 20 of 30 s still needs 10 s. A hold with 4 s left still has 4 s.
- **Phase**: E34 v1.

### UI-FLT-006 Low activity badge

- **Where**: In the state cell alongside the primary reason.
- **Anatomy**: Show “low activity 22 min” with the same elapsed time in the accessible label.
- **States**: Require a full 15 minutes with CPU maximum strictly below 20% and every installed GPU maximum strictly below 10%. Require complete inventory and valid readings. A confirmed CPU-only host passes the GPU test. On entry set `FleetHostState.low_since` to the later of first qualifying maxima and worker `eligible_since`. Do not wait another interval.
- **Interaction**: On every installed sample, including recovery full frames, clear the badge if any raw maximum exceeds its threshold plus 5 percentage points. Equality at 25% CPU or 15% GPU keeps it. Re-entry requires the strict test. Clear immediately on lost eligibility, missing coverage, stale data or ambiguous mapping, even without a sample.
- **Data binding**: Require exactly one mapped worker in a fresh snapshot (UI-FLT-018). Its `status_at` must be at most 60 s old and non-null `eligible_since` at least a full interval old. Require up or busy, routing on, no hold, freeze or away gate throughout and now. Translate ages to client monotonic time at receipt. Never subtract clocks across machines. Restarting jobd resets eligibility. Hiding or restarting Tasklens leaves eligibility intact but requires a full new visible interval on any page.
- **Build**:
  - In local `settings.toml`, `[fleet.low_activity]` defaults to `cpu_below_pct = 20`, `gpu_below_pct = 10`, `for_minutes = 15`, `exit_margin_pct = 5`. Validate 0 through 100%, nonnegative margin and both exits ≤ 100%. Send only the duration for this rule. Use shared `tl-model` bounds of 1 through 60 whole minutes. Reject invalid settings before sending and invalid demand at the engine before conversion, allocation or session changes.
  - One shared engine ring holds 3,601 one-second slots with monotonic time, CPU and up to 8 keyed GPU readings with validity. Overwrite on wrap. Keep only duration and coverage start per session. At 1 Hz take exact maxima over `(now - duration, now]` including the latest sample. No disk or history dependency. Return unknown until coverage is continuous. Restart on gaps over 3 s, engine restart, duration change or demand removal. Another session cannot shorten warm-up.
  - A delta missing its base invalidates coverage until a complete frame. Expire the badge after one full duration without fresh samples on a monotonic deadline. If engine samples are at least one window apart, discard the badge before testing fresh entry.
- **Tests**: Check 1, 15 and 60 minutes with history off. Reject 10 minutes of eligibility for a 15-minute window, 9 GPUs with 8 listed, stale or absent providers, unmapped, off, unreachable, held, frozen and away-gated workers. Check home while occupied and away. A missed 26% CPU spike followed by 12% still forces exit via the maximum. Check equality, timer expiry and the displayed age after restart.
- **Phase**: E34 v1.

### UI-FLT-007 VRAM amounts and device labels

- **Where**: VRAM column in parent and device rows.
- **Anatomy**: Show device label, percent and used / total GiB inline. Show the label and used, total and free GiB in the tooltip. Capacity also shows free GiB inline.
- **States**: Shared memory and missing or zero totals give no dedicated percentage. Show unknown for missing dedicated readings. Never count shared RAM as free VRAM.
- **Interaction**: Hover for the full breakdown. Include free space in the accessible name.
- **Access denied**: Show the card name and “no permission to read usage” in the GPU cell. Exclude its absent readings from both winners.
- **Data binding**: Use the highest valid dedicated used / total ratio. Free bytes equal total minus used on that device. Pick the busiest GPU independently by highest valid utilization. Break either tie by lowest stable key.
- **Build**: Use `tl_model::fleet::multigpu` for both winners and labels. Keep the engine index as display ordinal across reorder and dropouts.
- **Tests**: With GPU 0 busiest and GPU 1 fullest, check that all VRAM amounts refer to GPU 1. Check equal ratios, shared memory and a zero total.
- **Phase**: E34 v1.

### UI-FLT-008 Incomplete GPU inventory

- **Where**: Beside the GPU summary and at the end of the expanded list.
- **Anatomy**: Show “+N” once for installed count minus one when positive. Separately show “+2 not listed” when 2 devices are missing. Keep the omission visible when collapsed.
- **States**: Flag incomplete inventory even if the missing count is unknown. Suppress Low activity. A failed scan cannot confirm zero GPUs.
- **Interaction**: Expansion shows only reported devices. Explain the missing count in the accessible label.
- **Data binding**: Use installed count, completeness and listed length. The omitted count is installed minus listed.
- **Build**: Keep up to 8 devices in stable key order. Mark the summary incomplete when the engine counts more.
- **Tests**: With 10 installed show “+9”, 8 children and “+2 not listed”. With 2 fully listed show only “+1”. With 1 show neither count.
- **Phase**: E34 v1.

### UI-FLT-009 Per-GPU rows

- **Where**: Immediately under their host.
- **Anatomy**: One indented 28 px base row per listed device. Pair its label and load with its own VRAM values.
- **States**: Show expanded or collapsed disclosure state. Omit the control without listed devices. GPU preset starts expanded.
- **Interaction**: Click the disclosure or use Right to expand and Left to collapse. Keep selection on the parent. Disclosure never opens the host.
- **Data binding**: Read the paired records from `multigpu` keyed by host and stable device key.
- **Build**: Insert the children as a block in the visible list. Keep the parent entity and order children by stable key.
- **Tests**: Expand and collapse by mouse and keyboard. Check both pairs on a 2-GPU host, then reorder the input and drop one device. Check the cap in UI-FLT-008.
- **Phase**: E34 v1.

### UI-FLT-010 Sorting and keyboard navigation

- **Where**: Table header and focused fleet page.
- **Anatomy**: Show the sort direction on the active header and a selection highlight on the host.
- **States**: Anchor selection and scroll by host ID. If the selection disappears, choose the next visible host in the old order, then the preceding host. Clear selection if neither exists.
- **Interaction**: Click a header to sort, click again to reverse. Up and Down move between visible hosts. Left and Right control disclosure. Enter or double-click opens `Host(id)`.
- **Data binding**: Sort by the selected column's underlying value. State uses UI-FLT-005 rank and duration. Keep children with their parent.
- **Build**: Apply sort only on header click or preset change. Add new hosts at the end. Samples never reorder the table.
- **Tests**: Hold order, scroll and selection over 60 changing samples. Add a host, then remove the selected middle, last and only visible rows. Check Enter opens the right ID after a sort.
- **Phase**: E34 v1.

### UI-FLT-011 Heat-cell mode

- **Where**: Table display toggle in the page header.
- **Anatomy**: Tint CPU, RAM, GPU and VRAM cells instead of drawing meters. Keep the numbers and labels.
- **States**: Leave unavailable cells untinted. Keep zero readable. Preserve row selection.
- **Interaction**: Toggle between meters and heat cells. Save the choice per preset.
- **Data binding**: Use the same percentages and validity as the meters.
- **Build**: Use the existing `heat()` palette. Choose the primary or selected primary text token that gives 4.5:1 contrast on the composited background. If neither does, reduce the tint until one does.
- **Tests**: Check every heat step in both themes at maximum intensity, including selected rows. Check one redraw on toggle, persistence and the same sample render counts as meters.
- **Phase**: E34 v1.

### UI-FLT-012 Built-in presets

- **Where**: Preset menu in the All page header.
- **Anatomy**: Show the current preset and “Reset preset”. Start with Overview. The table below lists all visible parts in display order.

  | Preset | Parts | Initial rows and order |
  |---|---|---|
  | Overview | Attention strip, queue line, table, workloads panel | All hosts in host order |
  | Trouble | Attention strip, table | Trouble only, by UI-FLT-005 priority |
  | Capacity | Table, workloads panel | All hosts, Low activity first, calm rows unfolded |
  | GPU | Table | Host order with per-GPU rows expanded |

- **States**: Start with the UI-FLT-004 columns, meters and no grouping. Start unfolded with no ordinary filters. Trouble with no matches shows “No trouble”.
- **Interaction**: Select by menu without digit shortcuts. Apply the parts and sort once. Reset restores the chosen built-in's defaults.
- **Data binding**: Persist preset ID and per-preset overrides for parts, columns, sort, grouping, filters, folding and heat mode in `settings.toml`.
- **Build**: Change layout once per preset switch. Keep part visibility independent of metric samples.
- **Tests**: Round-trip and reset each preset. Check actual parts, row IDs and order on the same fixture. Trouble includes memory stall and legacy, excludes Busy and CPU saturation alone. Check one page render per switch.
- **Phase**: E34 v1.

### UI-FLT-013 Role groups

- **Where**: Settings > Hosts and the table's Host column.
- **Anatomy**: Show the role with the host name. When grouping is on, place each set of hosts under its group header.
- **States**: Order groups by first appearance. Place ungrouped hosts last.
- **Interaction**: Edit the optional group in Hosts, including for the local host. Toggle grouping per preset.
- **Data binding**: Read `group` on each `[[hosts]]` entry and the local host's group. Keep host IDs across edits.
- **Build**: Treat group edits as list changes. Samples cannot move a host between roles.
- **Tests**: Round-trip groups, repeat a group after another, leave one host ungrouped and rename a host's group. Check header order and membership.
- **Phase**: E34 v1.

### UI-FLT-014 Filters and membership

- **Where**: Filter controls in the All header.
- **Anatomy**: Combine enabled filters with AND. Exclude unknown values from matches.

  | Filter | Match |
  |---|---|
  | Low CPU | Current CPU below `cpu_below_pct` (20% by default) |
  | Low GPU | Current maximum GPU load below `gpu_below_pct` (10% by default) |
  | Low activity | Full badge rule in UI-FLT-006 |
  | Free RAM | Available RAM at least 8 GiB by default |
  | Free VRAM | At least 4 GiB free by default on any one dedicated GPU |
  | No running workload | Only `Known(0)` with a unit sample less than 10 s old |
  | Trouble only | Any trouble in UI-FLT-005 |

- **States**: Keep membership until the raw value stays across an ordinary boundary for 10 s in either direction. Cancel a pending change on reversal. Trouble changes bypass this delay. A newly troubled host unfolds immediately. Other filters can still hide it until a strip reveal.
- **Interaction**: Set the RAM and VRAM minima independently. Check each GPU separately, including devices other than the VRAM winner. Never sum free VRAM across devices.
- **Data binding**: Consume raw values and freshness events. Current-load filters need no jobd eligibility. A visible filter that needs jobd keeps its subscription even with the panel hidden.
- **Build**: Commit once at the monotonic deadline even without another sample. Keep the cached hosts. Update the list only for committed changes.
  - Expire unit coverage at 10 s (two 5 s collection intervals). At receipt, subtract the unit sample time from the fleet sample time on the same engine clock. Set a client monotonic deadline for the remaining time. Expire immediately if the sample is already 10 s old. Repeated frames with the same unit timestamp never extend the deadline.
  - At expiry mark coverage `Unknown` and emit a freshness event even if all frames stop. “No running workload” stops matching. Cancel pending entry and start the ordinary 10 s removal delay for a visible match. A fresh `Known(0)` during that delay cancels removal.
- **Tests**: Exercise every filter, equality at both minima and 2 GPUs with 2 GiB free each. Alternate 15 hosts around an edge for 60 samples. Expect zero membership changes or new host entities after setup. Cross within a rounding bucket and hold for 10 s without another sample. Expect one change.
  - Start with a matching row and a new `Known(0)` at 0 s. Stop unit updates. Check fresh at 9 s, unknown at 10 s and exactly one removal at 20 s. Repeat with 1 Hz frames carrying the same unit timestamp, then with no frames. In another run restore fresh `Known(0)` at 15 s and check the row stays.
- **Phase**: E34 v1.

### UI-FLT-015 Folded calm rows

- **Where**: Within each group, or the single list when grouping is off.
- **Anatomy**: Replace visible calm hosts with one count line per group, for example “5 calm machines”.
- **States**: Keep working and trouble rows separate. Capacity starts with folding off so low-activity hosts stay visible.
- **Interaction**: Click the line to expand that group's calm rows. A newly troubled host leaves the fold immediately.
- **Data binding**: Count calm hosts after filtering. Honor the temporary reveal in UI-FLT-017.
- **Build**: Update the list once per fold change and retain each host entity.
- **Tests**: Fold two groups, expand only one, then turn a folded host Hot. Check immediate visibility and counts. Switch to Capacity and check low-activity rows.
- **Phase**: E34 v1.

### UI-FLT-016 Compact view on All

- **Where**: Window compact-view command and F11 binding.
- **Anatomy**: Keep the full fleet layout on All.
- **States**: Disable compact view on All. Restore command availability on a host.
- **Interaction**: F11 on All leaves selection, demand and focus unchanged. Selecting All from compact view exits compact view.
- **Data binding**: Gate the action on window selection, independently of the last host's page.
- **Build**: Check before compact view can select Performance.
- **Tests**: Press F11 on All, open a host, press F11 there and return to All. Check page, focus and demand at each step.
- **Phase**: E34 v1.

### UI-FLT-017 Attention strip

- **Where**: Above the table in Overview and Trouble.
- **Anatomy**: Show up to 6 trouble hosts with name, primary reason and duration, then “+N more” for the remainder.
- **States**: Show one quiet “No trouble” line when empty. Include legacy and offline hosts. Exclude working and calm hosts.
- **Interaction**: Click to select, reveal and scroll to a host even through a filter or fold. Pin that row until selection moves. Leave saved filters untouched. Double-click opens the host.
- **Data binding**: Consider every host regardless of table membership. Use D-045 order from UI-FLT-005, longest duration first within rank. Follow link events for offline entries.
- **Build**: Update the strip independently. Its refresh never notifies the table. A user reveal changes the visible list separately.
- **Tests**: Check all ranks, ties and 8 trouble hosts giving “+2 more”. Include `MemStall` and legacy, exclude Busy and CPU saturation alone. Reveal a filtered Hot host, refresh and move selection. Check the filter still applies.
- **Phase**: E34 v1.

### UI-FLT-018 Queue line and freshness

- **Where**: Between the attention strip and table in Overview.
- **Anatomy**: Show “7 jobs waiting, oldest 14 min, updated 3 s ago”. Show starting jobs separately. Identify the queue scope as in UI-FLT-019.
- **States**: Omit the line without a provider. A fresh zero count means empty. Omit oldest wait when null. On failure or `jobd_up = false` show “Queue unavailable” immediately with the last good snapshot's age if known. Expire after 2 refresh intervals (10 s by default) if either `observed_at` or local receipt is too old, even during backoff.
- **Interaction**: Read only. Poll while any subscriber is visible. Cancel when the last one leaves. Resume on return.
- **Data binding**: Use only [jobd snapshot schema 1](fleet-jobd-schema.md) from `job snapshot --json`. Reject other versions. Use `waiting_total`, `starting_total` and `oldest_waiting_submitted` before truncation. Show snapshot age from `observed_at`. Exclude `fits` from oldest wait.
- **Build**:
  - Configure `[[fleet.workload_sources]]` in local `settings.toml` only. Require unique IDs and a nonempty command vector with an absolute executable. Keep commands out of Settings UI, imports, exports, remote settings and snapshots. Default `refresh_seconds` to 5 and `timeout_seconds` to 2 (maximum 2).
  - Share one in-flight poll per source in `tl-ui-base`. Run through `tl-queue` off the UI thread without a shell. Close stdin, work in the user's home and pass only `HOME`, `XDG_RUNTIME_DIR`, `PATH=/usr/bin:/bin` and `LANG=C.UTF-8`.
  - Use one monotonic deadline for spawn, both pipes and exit. Limit stdout to 1 MiB and stderr to 4 KiB. Kill and reap the process group on timeout, overflow or cancellation. After 3 consecutive failures poll every 30 s until success. Never log either stream. Keep snapshots in memory only, outside diagnostics and crash bundles.
- **Tests**: Check a visible poll, shared subscribers, filter alone, hidden window with no polls and resume. Check timeout, overflow, unsupported schema, unavailable after success, both expiry clocks, backoff and recovery.
- **Phase**: E34 v1.

### UI-FLT-019 Running and waiting workloads

- **Where**: Below the table in Overview and Capacity.
- **Anatomy**:
  - Running shows each host's active unit count, names and elapsed times. Use jobd names for matched attempts. Label duplicates and unmatched attempts. Show up to 8 units per host and the omitted count.
  - Waiting shows name, project, requested cores, RAM and GPU resources, wait time and the clipped, redacted `reason_short`. Show reason age from `reason_at` when known. Show `fits` as “starting”. Use the schema caps of 200 requests including starting and 200 running attempts. Show “N more” from `cut.waiting` and `cut.running`.
  - Label scope, for example “Build queue (global), 7 waiting. 6 of 12 workers shown here”. Use snapshot `scope`, visible mapped workers and `workers_total`. Filtering hosts changes only the visible count.
- **States**: Without jobd show running units alone. Distinguish unavailable and empty as in UI-FLT-018. Only fresh `Known(0)` means no running workload. Show unknown when unit coverage expires (UI-FLT-014). `Known(n)` counts matches before truncation. An inaccessible manager or failed listing gives `Unknown`. Provider data cannot turn unknown coverage into idle.
- **Interaction**: Replace paths in `reason_short` with `<path>` at parse time, before clipping. Clip the redacted value for the row and show that same value in full in the tooltip. Only jobd schedules work. Never compute fit, offer a fit badge, cancel or move jobs.
- **Data binding**: Use the totals and oldest wait from UI-FLT-018. Map `(source_id, worker_id)` to one stable host ID through `[[fleet.worker_map]]`. Reject duplicate keys and multiple claims on one host. Leave unmapped workers unmapped. Match attempts by source, mapped host and attempt ID, including remote attempts with null unit. Never guess from display names.
- **Build**:
  - Accept up to 4 exact slice and unit-glob pairs in `[[fleet.workload_units]]`. Limit each string to 64 UTF-8 bytes. Reject invalid names, globs and limits. Default to `builds.slice` with `job-*.service`. Match only within the paired slice. Refresh one shared user-manager collection every 5 s. Filter the union per session and count each unit once.
  - Order newest active start first, then unit name. Send sample time, coverage, total, slice, active-since and names cut at a UTF-8 boundary within 64 bytes. Include CPU time only if one `cpu.stat` read per listed unit suffices.
  - Allow only schema fields, including in tooltips. Allow job, session and project names as internal IDs. Discard `reason_text` at parse time. Exclude job argv, working directory and environment throughout.
- **Tests**: Use both [fixtures](../../crates/tl-queue/tests/fixtures/). The truncated snapshot shows 207 waiting and 23 starting with 200 listed and 30 more. Check 2 remote attempts on one worker, duplicates, unmatched attempts, unmapped workers, no provider and unavailable data. Verify the fake credential and private path never reach model, text or tooltips.
  - Put a private path at the start of a long `reason_short` so it crosses the clipping point. Check that the row and tooltip both start with `<path>` and neither shows any part of the path. Only the row should clip the remaining text.
- **Phase**: E34 v1.

### UI-FLT-020 Host tab state dot and micro bars

- **Where**: Each individual host tab in UI-SHL-008, including while All is selected.
- **Anatomy**: A 6 px dot, host name in `t_sm` and whole-pixel micro bars. Show 2 bars for CPU and RAM on CPU-only hosts, 3 with a shared-memory GPU and 4 with dedicated VRAM. Trouble adds a glyph. Colour alone never conveys state.
- **States**: Link status takes precedence until connected. Pulse connecting and reconnecting dots at 1 Hz unless motion is disabled. Keep the last failure through retries. Show failed and incompatible links distinctly. Once connected use the fleet tone and primary reason in UI-FLT-005. Distinguish unknown bars from measured zero.
- **Interaction**: Keep UI-SHL-008 switching. The tooltip lists values, device labels and the state reason, including connection failures. Include host, state, reason and values in the accessible name.
- **Data binding**: Share `FleetHostState` with All. Use UI-FLT-004 loads and UI-FLT-007 winners. Use the legacy CPU path only without summary.
- **Build**: Cache each tab independently. Round bar heights to whole pixels. Update the strip structure only for host list or selection changes. Use existing overflow rules for long names.
- **Tests**: Update `DrawnHostTab` expectations for bars. Fit 8 long host names plus All at 1280 px using overflow. Check all bar counts, missing values, glyphs and accessible names. One changed host redraws one tab. Unchanged rounded values redraw none. Only connecting tabs redraw for the pulse.
- **Phase**: E34 v1.
