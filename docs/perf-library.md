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

The root lasts until the last of its work ends. That includes the wait for the
first frame drawn with the result (`frame.wait`, under the span that showed
it). That wait ends with one of these:

- `frame.presented`, with `since_us` and the work done since the interaction
  began (a new grid's binds while it was put in included): the factory's
  `setup`/`bind`/`unbind` counts, `bind_us`, the cards built, the artwork asked
  for and decoded, and how long that frame's `update_us`, `layout_us` and
  `paint_us` took;
- `frame.superseded`, when a newer result replaced it;
- `frame.missed`, after a second.

The work behind that frame (cards bound, and artwork fetched, decoded and
painted) goes on after it. It is reported in `frame.settle`, a root of its own
linked to the wait, with the same `interaction_id`:

- `settled_us`: the last frame with grid or artwork work in it, from the
  interaction's start;
- `timed_out`: true when work was still pending 3 s after the start;
- the counts: `setup`, `bind`, `unbind`, `bind_us`, `cards`, `placeholders`;
- the artwork:
  - `art_requested`;
  - `art_texture_hit`: painted at once from the decoded artwork kept in memory,
    with no decode;
  - `art_cached`: bytes served from the device cache;
  - `art_decoded` and `art_decode_us`: decoded on a worker thread, two to four
    at once;
  - `art_slow_decodes`: decodes longer than a 60 Hz frame;
  - `art_painted` and `art_paint_us`: painted on the main thread;
  - `art_dropped`: its tile was gone, nothing decoded;
  - `art_failed`;
  - `art_fetch_us`: the bytes, from the cache or the server, off the main
    thread.

The counts are of everything on the main thread meanwhile, not only this
grid's.

Its children:

| Span | Records |
|---|---|
| `library.choose` | Saves the choice. `branch` is `rescope` or `load`. |
| `library.rescope` | A scope change: the metadata wait, then `library.present`. |
| `library.values` | The scope's sorts and filters. `sources` count. |
| `library.load`, `library.sorted_first` | The first page. `plan`, `returned`, `total`; `outcome` is `stale` when a newer change overtook it. |
| `library.present`, `library.view`, `library.show`, `library.sync` (`chips` made, `reentries`: handlers run while it set the controls) | GTK work. |
| `pages.resize` (`alloc_us`, `splice_us`), `pages.fill` (`convert_us`, `splice_us`) | The grid's model: placeholders made per total, then a page's items put in. |
| `library.widgets` | The header, menus and Filters pane built for a page: `sections`, `checks`. |
| `library.grid` | A new grid and its factory, over `items`, with `columns`: the most columns it has, fitted to its width. GTK keeps 30 rows of them built. |
| `library.put` | Swapping the scroller's child: `teardown_us` (the old one), then `attach_us` (the new one), with what attaching did: `attach_binds`, `attach_bind_us`, `attach_cards`, `attach_art`. A new grid builds and binds its cards as it is mapped. |
| `sdk.call` | The Linux adapter's call, named by `op` (`items`, `artwork` and so on), only inside another span. |
| `sdk.*` | The SDK's own: `sdk.items`, `sdk.filter_values`, `sdk.catalog_read` (`cache`), `sdk.rpc`, `sdk.connection`, `sdk.exchange`. |
| server spans | Once the client and the server both run the stitching build: the server's spans join the same trace. |

Events:

- `task.done`, with `queue_us` (spawn to first poll) and `work_us`.
- `task.delivered`, with `deliver_us` (result ready to the main thread using it).
- `sdk.started`, with `queue_us` on the SDK's runtime.

These roots are traced apart, linked by `follows_from`, so they do not stretch
an interaction:

- `library.page`: a page fetched. `by` says what asked for it: `bind` (with the
  grid `position` that showed its placeholder), `refresh` or `changed`;
- `frame.settle`: see above;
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

## Frames drawn

`ui.frames`, every 10 s, is what the window drew: `frames` and `work_us`
(layout to the end of painting, summed), with what the user's work did in the
same 10 s: `interactions` begun, cards bound (`binds`), and posters asked for
(`art_requested`). Frames when the last three are 0 are the window redrawing
on its own (an animation, a tick callback), which a CPU profile cannot tell
apart from the user scrolling.

## Settings

Settings › Connection › Library, kept in `settings.ini` under `[library]`.
Both apply from the next start:

- `page-size`: how many items a library asks for at once. The default is 100,
  from 25 to 500. The server reads every item of a page before it answers, so
  a smaller page comes sooner.
- `texture-cache-mib`: how much decoded artwork is kept in memory. The default
  is 192 MiB, from 32 to 1024.

To compare budgets, run the same steps (for example, cycle the scopes three
times) once with each value, 128, 192 and 256, and read `frame.settle`:

- `art_texture_hit` against `art_requested`: the share drawn from the cache.
- `art_cache_bytes`: what the cache holds as the change settles.
- `rss_bytes`: the process's resident memory then.

GPU memory is not recorded: GTK does not tell. Read it from the GPU's own tool
(`nvtop`, `radeontop` or `intel_gpu_top`) during the run.

## Experiments

`SPOOLFRAME_LINUX_EXPERIMENT`, a comma list, turns one suspected cost off for a
run to compare with one without. Each `library.interaction` names the list in
`experiment` (`none` without).

| Experiment | What it isolates |
|---|---|
| `no_art` | Library grid cards draw no artwork. |
| `no_bind_paging` | Binding a placeholder fetches no page. |
| `max_columns=N` | GTK keeps `max_columns` × 30 cards built; the default is 16. |
| `cap_model=N` | A library grid lists at most N items. |

## Profiling

`SPOOLFRAME_LINUX_PYROSCOPE=<base URL>` samples every thread's stack 100 times a
second, and sends the profiles to that Pyroscope server every 10 s as
`spoolframe-linux`, tagged by thread name. The main thread is
`spoolframe-linux`. Build for it with symbols and frame pointers:

```sh
RUSTFLAGS="-C force-frame-pointers=yes" cargo build --profile profiling -p spoolframe-linux-app
SPOOLFRAME_LINUX_PYROSCOPE=https://pyroscope.example ./target/profiling/spoolframe-linux
```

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
