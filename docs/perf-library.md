# Measuring the library's scope and filter changes

How to reproduce and read the timings of the library's interactions
(Proposal 3): Home / Federated / All, sorting, filtering, and the background
work behind them. Measure first; change behaviour after, one change at a
time, with the same runs.

## What is recorded

Every user intent is one trace whose root span is `library.interaction`.
Its fields:

| Field | Meaning |
|---|---|
| `interaction_id` | Counts up per process. |
| `cause` | `scope`, `filter`, `sort`, `clear`, `open`, `refresh` or `prefetch`. |
| `origin` | `user`, or `programmatic` for a control the app set itself. A programmatic root is always `outcome = no_change`. |
| `scope`, `shown_scope` | The scope asked for, and the scope that was showing. |
| `sort`, `descending`, `filter_parts` | The choice's shape. `filter_parts` is a count, never values. |
| `outcome` | `changed` or `no_change`. |

The root lasts until the last of its work ends. That includes the first frame
drawn with the result (`frame.presented`, with `since_us` and the grid
factory's `setup`/`bind`/`unbind` counts) or `frame.missed` after a second.

Its children:

| Span | Records |
|---|---|
| `library.choose` | Saves the choice. `branch` is `rescope` or `load`. |
| `library.rescope` | A scope change: the metadata wait, then `library.present`. |
| `library.values` | The scope's sorts and filters. `sources` count. |
| `library.load`, `library.sorted_first` | The first page. `plan`, `returned`, `total`; `outcome` is `stale` when a newer change overtook it. |
| `library.present`, `library.view`, `library.show`, `library.put`, `library.sync`, `pages.resize`, `pages.fill` | GTK work. `pages.resize` counts the placeholders made per total. |
| `sdk.*` | The SDK's own: `sdk.items`, `sdk.filter_values`, `sdk.catalog_read` (`cache`), `sdk.rpc`, `sdk.connection`, `sdk.exchange`. |
| server spans | Once the client and the server both run the stitching build: the server's spans join the same trace. |

Events:

- `task.done`, with `queue_us` (spawn to first poll) and `work_us`.
- `task.delivered`, with `deliver_us` (result ready to the main thread using it).
- `sdk.started`, with `queue_us` on the SDK's runtime.

These roots are traced apart, linked by `follows_from`, so they do not stretch
an interaction:

- `library.page`: a page fetched for a scroll or a refresh;
- `profile.write`: a choice written to the profile;
- `sdk.revalidate`.

`mainloop.lateness` comes once a second. It counts beats more than a 60 Hz
frame late, 50 ms late and 100 ms late, with the worst.

Only shapes are recorded: enums, counts, ids and microseconds. Never titles,
genres, ratings, source ids or server names.

## Turning it on

Nothing is recorded or sent unless one of these is on:

- **Locally**, in the log:
  `SPOOLFRAME_LINUX_LOG=warn,spoolframe_perf=trace spoolframe-linux`.
- **To a collector**: Settings › This computer › Telemetry. Turn on
  **Send telemetry**, enter the collector's OTLP/HTTP address (a base URL such
  as `https://otlp.example`; `/v1/traces` and so on are added), then **Test**
  and **Apply**. For a reproduction, set **Traces sent** to 100%. Plain
  `http://` must be allowed on the page. Headers (an API key) are kept in the
  keyring.

The two are independent: the log level does not limit what is exported.

## Runs

Build in release, on the same machine, with the same library data and
artwork cache. Keep cold runs (first open after start) and warm runs apart.
Repeat each run 30 to 50 times.

| Run | What it shows |
|---|---|
| Open a library, open it again | The cache's effect (`library.first_page`, `cache`). |
| Open and close Filters, changing nothing | GTK layout alone (`library.filters_pane`). |
| Home → All → Home; Home → Federated → All | Scope changes end to end. |
| A scope seen before | Warm reads. |
| One genre / watched / year / source filter | One filter's request and model. |
| Several filters quickly; Clear all | Requests per settled choice, stale loads. |
| Home → All → Home before the first answer | Stale results (`outcome = stale`). |
| A filter while a scope change is pending | Choice consistency. |
| Leave the library mid-request | `root.load_aborted`. |
| A paired server slow or offline | Federation latency. |

In Tempo, search `{resource.service.name="spoolframe-linux" && name="library.interaction"}`
and read each trace's critical path. Do not add up overlapping spans. Record
p50, p95 and p99 per run, with the sample count.

## Tests

The trace tests need a display, as the library's other UI tests do. Without
one, use GTK's Broadway backend, one test per process:

```sh
gtk4-broadwayd :5 &
GDK_BACKEND=broadway BROADWAY_DISPLAY=:5 \
  cargo test -p spoolframe-linux-app -- --ignored --exact --test-threads=1 \
  library::tests::a_scope_change_traces_one_interaction_down_to_its_page
```

`telemetry_export::tests::a_real_collector_takes_the_app_s_spans` sends to the
collector that `SPOOLFRAME_TEST_OTLP` names.
