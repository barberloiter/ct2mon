# ct2mon

`ct2mon` is a terminal user interface for Linux that monitors host hardware usage
and translation token throughput on a single screen.

Hardware data is read directly from `/proc` and `/sys`. Token throughput is read
over HTTP from any OpenAI-compatible inference server: llama.cpp's `GET /slots`
live per-token progress, Prometheus `/metrics` counters (llama.cpp, vLLM, SGLang,
TGI, TensorRT-LLM, Ollama, ...), the translation backend's `/stats` endpoint,
packet capture of plaintext SSE traffic, small timed probe requests, or the
built-in reverse proxy that counts the `usage` of real traffic (see
[Backend API](#backend-api)).

## Features

- **Dashboard** — modular view made of independently selectable graph and text
  modules. The default layout shows CPU, memory, swap and root filesystem
  gauges, input/output token rates (live per-token progress from llama.cpp's
  `GET /slots`, otherwise differenced from server counters and exponentially
  smoothed), prefill, decode and cache-hit rates, in-flight and queued requests,
  p50/p95 latency and error counts, sparklines for the last 60 seconds, and
  text panels for `memory`, `network`, `disk`, `cpu`, `gpu` and `top`.
  The GPU panel reports usage, VRAM, PPT power, edge/memory temperature,
  core/memory clocks and fan RPM; `gpu0-graph`, `gpu1-graph` and `gpu2-graph`
  show their usage as gauges.
  Modules are chosen in `config.json`, and `dashboard.rows` decides which of them
  sit on the first, second, third, ... screen row. They can also be selected
  directly on the command line.
- **Requests** — recent requests reported by the backend: time, endpoint, route,
  input/output tokens, latency and HTTP status. When a server exposes no request
  log, aggregate rows built from counter deltas (or from probe requests) are shown.
- **Proxy** — optional built-in reverse proxy. Point any OpenAI-compatible
  client at `http://127.0.0.1:8090/v1` and ct2mon counts the real `usage` of
  every request, including streaming (SSE) responses and concurrent requests.
  When the server omits `usage`, tokens are estimated and the UI marks them
  with `est.`.
- **System** — per-GPU summary (busy, VRAM, temperature, power) and a process
  table with per-process CPU, memory, RSS, GPU usage, network rate and disk I/O.
  Sort by any column, reverse the order, filter by command or user, and kill
  (`k`, SIGKILL) or stop (`t`, SIGTERM) the selected process after a
  confirmation prompt. The table is refreshed every 3 seconds by default
  (`proc_ms`).
- **Settings** — manage multiple backends (name, URL, API key, rate source, probe
  model), switch the active one and change the polling, process page and probe
  intervals. Defaults are persisted to the config file.
- **CSV export** — write the samples collected in this session to
  `~/ct2mon-<unix-timestamp>.csv`.

## Requirements

- Linux with `procfs` and `sysfs` mounted (GPU statistics use the `amdgpu` sysfs
  attributes when present).
- Rust 1.85 or newer to build from source.
- Optional runtime tools:
  - `ip` (iproute2) to list IPv4 addresses on the network panel;
  - `nmcli` (NetworkManager) to show connection names next to interfaces;
  - `ss` (iproute2) for per-process network rates.

The prebuilt install script expects a Linux x86_64 machine.

## Installation

Build the distributable artifacts with:

```sh
./packaging/build-packages.sh [OUT_DIR]
```

This builds the release binary and produces, by default in `dist/`:

- `ct2mon_<version>_amd64.deb` — Debian package (when `dpkg-deb` is available);
- `ct2mon-<version>-1.x86_64.rpm` — RPM (when `rpmbuild` is available);
- `ct2mon-<version>-x86_64.AppImage` — self-contained AppImage (when
  `appimagetool` is available; the type2 runtime is cached under
  `~/.cache/ct2mon-build-tools` so the build works offline);
- `SHA256SUMS` — checksums for the generated files.

Pushing a version tag (`0.12`, `v0.12`, ...) also runs
`.github/workflows/release.yml`, which builds these artifacts on GitHub and
attaches them to a release named after the tag.

Install the `.deb` package directly (`.deb`/`.rpm`/`.AppImage` can also be
downloaded from a GitHub release):

```sh
sudo dpkg -i ct2mon_<version>_amd64.deb     # Debian / Ubuntu
sudo rpm -Uvh ct2mon-<version>-1.x86_64.rpm # Fedora / RHEL / openSUSE
chmod +x ct2mon-<version>-x86_64.AppImage   # any distro
./ct2mon-<version>-x86_64.AppImage
```

Or install from a checkout with `install.sh`:

```sh
cd packaging && ./install.sh              # installs into ~/.local for this user
./install.sh --system                     # system-wide into /usr/local (sudo)
./install.sh --uninstall                  # remove again
```

### Ctrl+Shift+Esc

The packaged desktop entry (`ct2mon.desktop`) registers `Ctrl+Shift+Esc` as a
KDE global shortcut that runs `ct2mon-launch`. Only one monitor runs at a time:
`ct2mon` holds a lock in `$XDG_RUNTIME_DIR/ct2mon.lock`, so when the shortcut is
pressed while the monitor is already open, the launcher raises that window to the
front instead of opening a second terminal. Without a running instance the
shortcut starts one in the **system default terminal**: `$TERMINAL` when the
desktop sets it, otherwise the `x-terminal-emulator` alternative (kitty on
this machine), otherwise the first common terminal emulator found. The
terminal is launched with its own default configuration — no profile, color
scheme or other appearance overrides are applied.

Raising works through `kdotool` when installed, `wmctrl`/`xdotool` on an X11
session, and otherwise through KWin's scripting D-Bus interface, which needs no
extra packages on KDE Plasma.

`ct2mon` itself refuses to start a second instance and prints the pid holding the
lock. Pass `--allow-multiple` to run several monitors on purpose.

## Usage

```sh
ct2mon                       # full dashboard from the config
ct2mon cpu                   # CPU graph + CPU text
ct2mon cpu txt               # only the CPU text module
ct2mon cpu graph             # only the CPU graph module
ct2mon token                 # token rate cards + token history
ct2mon memory network        # every module of both families
ct2mon txt                   # every text module
ct2mon graph                 # every graph module
ct2mon --list-modules        # list all module ids
```

If the binary is installed or symlinked as `mon`, the same commands work as
`mon`, `mon cpu`, `mon cpu txt`, and so on.

CLI selectors are a temporary override for that run and are never written back
to the config. Unknown selectors exit with status 2 before the TUI starts.

| Key | Action |
| --- | --- |
| `1`–`4` / `Tab` / `Shift+Tab` | Switch page (Dashboard, Requests, System, Settings) |
| `s` | Pause/resume polling (Dashboard, Requests, Settings) |
| `e` | Export collected samples to `~/ct2mon-<ts>.csv` |
| `q` | Minimize the window (sampling continues; the `Ctrl+Shift+Esc` shortcut raises it again) |
| `Esc` | Close the monitor (an open prompt still cancels on `Esc`) |
| `Q` / `Ctrl+C` | Quit |

On the **System** page:

| Key | Action |
| --- | --- |
| `s` | Cycle the sort column |
| `r` | Reverse the sort order |
| `/` | Filter processes by command or user |
| `↑` / `↓`, `PgUp` / `PgDn` | Move the selection |
| `k` | Kill the selected process (SIGKILL, asks to confirm) |
| `t` | Stop the selected process (SIGTERM, asks to confirm) |

On the **Settings** page:

| Key | Action |
| --- | --- |
| `↑` / `↓` | Select a backend |
| `Enter` | Activate the selected backend and save |
| `a` / `d` | Add / delete a backend |
| `u` / `k` / `n` | Edit URL / API key / name |
| `p` | Edit the polling interval in milliseconds (200–10000) |
| `m` | Cycle the rate source mode: `auto` → `proxy` → `slots` → `metrics` → `capture` → `stats` → `probe` |
| `M` | Edit the model name used by the speed probe (blank = first model from `/v1/models`) |
| `o` | Edit the probe interval in milliseconds (2000–120000) |
| `x` | Start/stop the built-in reverse proxy |
| `X` | Edit the proxy listen address (default `127.0.0.1:8090`) |
| `c` | Open the config file in `$VISUAL`/`$EDITOR` (falls back to `xdg-open`); the config is re-read when the editor closes |

`ct2mon --help` and `ct2mon --version` are also available.

## Configuration

The config file is read from:

```
$XDG_CONFIG_HOME/ct2mon/config.json
```

or, when `XDG_CONFIG_HOME` is not set:

```
~/.config/ct2mon/config.json
```

If the file is missing or invalid, built-in defaults are used. Changes made in
the Settings page are written back to this file (mode `0600`).

Example:

```json
{
  "backends": [
    {
      "name": "local",
      "url": "http://127.0.0.1:8085",
      "api_key": "",
      "mode": "auto",
      "model": ""
    }
  ],
  "active": 0,
  "poll_ms": 1000,
  "probe_ms": 10000,
  "probe_tokens": 64,
  "dashboard": {
    "modules": [
      "memory-graph",
      "swap-graph",
      "disk-graph",
      "cpu-graph",
      "gpu0-graph",
      "gpu1-graph",
      "gpu2-graph",
      "token-txt",
      "token-graph",
      "memory-txt",
      "network-txt",
      "disk-txt",
      "cpu-txt",
      "gpu-txt",
      "top-txt"
    ],
    "max_columns": 3
  },
  "proxy": {
    "enabled": false,
    "listen": "127.0.0.1:8090",
    "include_usage": false
  }
}
```

| Field | Description |
| --- | --- |
| `backends` | List of backends. Each entry has `name`, `url` (`http://` or `https://`) and `api_key` (sent as a Bearer token). |
| `backends[].mode` | Rate source: `auto` (probe the backend and pick the most precise source), `slots` (llama.cpp `GET /slots`), `metrics` (Prometheus `GET /metrics`), `capture` (plaintext packet capture, needs root), `stats` (`GET /stats`), `probe` (measure with small generation requests) or `proxy` (only meaningful while the proxy runs). A mode whose endpoint is missing falls back to `auto` and the header says so. |
| `backends[].model` | Model name used by probe requests. Empty means the first id reported by `GET /v1/models`. |
| `active` | Index of the active backend in `backends`. |
| `poll_ms` | Polling interval in milliseconds. Values below 200 are clamped to 200; the Settings page limits input to 200–10000. |
| `proc_ms` | Refresh interval of the process table on the System page, clamped to 1000–15000 (default 3000). |
| `probe_ms` | Interval between probe requests, clamped to 2000–120000. Only used in `probe` mode. |
| `probe_tokens` | Tokens each probe request generates, clamped to 16–512. |
| `dashboard.modules` | Ordered list of dashboard modules. Graph ids: `memory-graph`, `swap-graph`, `disk-graph`, `cpu-graph`, `gpu0-graph`, `gpu1-graph`, `gpu2-graph`; token ids: `token-txt`, `token-graph`; text ids: `memory-txt`, `network-txt`, `disk-txt`, `cpu-txt`, `gpu-txt`, `top-txt`. Unknown ids are ignored. An explicit empty list hides every module. Ignored when `dashboard.rows` is present. |
| `dashboard.rows` | Custom layout: one array per screen row, and inside it the module ids that sit side by side in that row, left to right. See [Dashboard rows](#dashboard-rows). |
| `dashboard.panels` | Legacy text-panel list (`memory`, `network`, `disk`, `cpu`, `gpu`, `top`). Only read when `dashboard.modules` is absent; the graph and token sections are kept and the panels are migrated to the matching `*-txt` modules, then removed on the next save. |
| `dashboard.max_columns` | Maximum number of columns for the automatically derived text-module grid (clamped to 1–6). Only used when `dashboard.rows` is absent. |
| `proxy.enabled` | Start the built-in reverse proxy on launch. Can also be toggled at runtime with `x`. |
| `proxy.listen` | Proxy listen address (default `127.0.0.1:8090`). Clients use `http://<listen>/v1` as their `base_url`. |
| `proxy.include_usage` | Add `stream_options.include_usage=true` to streaming completion requests so the final SSE chunk carries exact `usage`. Default `false` because a few strict servers reject unknown fields. |
| `usage` | Free-form English usage notes kept inside the config file so it documents itself. Press `c` on the Settings page to open the file and read (or edit) this text; it is preserved on save. |

### Dashboard rows

`dashboard.rows` decides exactly which modules sit on the first row, the second
row, the third row and so on. Each inner array is one horizontal row; the
modules inside it share the row width in the order written:

```json
"dashboard": {
  "rows": [
    ["cpu-graph", "gpu0-graph", "memory-txt"],
    ["token-txt"],
    ["token-graph"],
    ["disk-txt", "network-txt", "top-txt"]
  ]
}
```

Rules:

- `rows` replaces `dashboard.modules` completely. When it is present the flat
  list (and the legacy `panels` list) is dropped on the next save.
- A module may only appear once across all rows; the first occurrence wins and
  later duplicates are ignored. Unknown ids are ignored too, and a row whose ids
  are all invalid disappears. An explicit `"rows": []` hides every module.
- Any module kind can share a row with any other: a graph next to a text panel,
  the token cards next to a gauge, and so on. A row is as tall as the tallest
  module in it (graph 5 rows, token cards 4, token history 6, text panels 8).
- Leftover screen height goes to the rows that contain text panels; if none can
  grow, the space is spread evenly. On a very short terminal every row shrinks
  proportionally but never vanishes.
- Token modules get double width inside a row, because four rate cards or two
  sparklines need more room than a gauge.
- Without `dashboard.rows` the layout is derived from the flat module list:
  graphs first, then `token-txt`, then `token-graph`, then the text grid in
  `dashboard.max_columns` columns.

Press `c` on the Settings page to open the config file; the usage text inside it
lists every module id and the same row rules.

When no config file exists, the default `api_key` is taken from the
`TRANSLATE_API_KEY` environment variable if it is set. `https://` backends are
supported by the default build; see [Building from source](#building-from-source)
to drop the TLS stack.

## Backend API

On first use (and whenever the backend URL, key, mode or model changes) `ct2mon`
probes the backend once to decide where token usage should come from:

```
GET /slots                -> used when it answers with a JSON array (llama.cpp)
GET /props                -> identifies llama.cpp, so useless probes are skipped
GET /metrics              -> used when it answers with Prometheus text
GET /stats?seconds=300    -> used when it answers with the ct2 JSON schema
GET /v1/models            -> used to find a model name for probe requests
```

Every request carries `Authorization: Bearer <api_key>` when an API key is set.
`auto` prefers `slots > metrics > stats > capture` and never issues generation
requests, so a paid API is not charged without being asked.

### 1. `GET /slots` (llama.cpp, live per token)

`/slots` is the preferred source for llama.cpp because it reports progress
inside the request that currently occupies a slot, updated every poll (250 ms)
without `--metrics`:

| Field | Meaning |
| --- | --- |
| `id`, `id_task`, `is_processing` | Which request the slot holds, and whether it runs. |
| `n_prompt_tokens` | Whole sequence length: prefix cache + prompt + tokens generated so far. |
| `n_prompt_tokens_processed` | Prompt tokens computed so far, excluding the cache. |
| `n_prompt_tokens_cache` | Prefix-cache hit for that request. |
| `next_token[].n_decoded` | Accepted generated tokens. |
| `next_token[].n_remain` | Remaining `max_tokens` budget, so `n_decoded + n_remain` is the request's `max_tokens`. |

`ct2mon` counts input from `n_prompt_tokens_processed` (the cache is tracked
separately, which matches `llamacpp:prompt_tokens_total`) and output from
`n_decoded`. Those two counters are not enough on their own: the tokens between
the last poll and completion, and the whole request when polling was too slow,
are settled when the slot turns idle. A finished request keeps its final
sequence length in `n_prompt_tokens` while the progress counters read zero, and
`n_prompt_tokens + 1` equals the `usage.total_tokens` that same request reports
(verified against llama.cpp with speculative decoding enabled). The recovered
total is bounded by the request's `max_tokens`, so a partially observed prompt
cannot inflate the count.

The accounting is covered by unit tests that replay captured `/slots` poll
sequences, and by the ignored live tests
`live_slots_totals_match_server_usage` and
`live_slots_rate_tracks_generation_in_real_time`:

```sh
CT2MON_UPSTREAM=http://127.0.0.1:8080 cargo test live_slots -- --ignored --nocapture --test-threads=1
```

### 2. `GET /stats` (ct2 translation backend)

The response must be a JSON object with the following fields:

| Field | Type | Description |
| --- | --- | --- |
| `started_at` | number | Backend start time (Unix seconds). |
| `uptime_sec` | number | Uptime in seconds. |
| `input_tokens` | integer | Total input tokens processed. |
| `output_tokens` | integer | Total output tokens generated. |
| `requests` | integer | Total requests. |
| `errors` | integer | Total failed requests. |
| `in_flight` | integer | Requests currently being processed. |
| `latency_p50_ms` | number | Median latency in milliseconds. |
| `latency_p95_ms` | number | 95th percentile latency in milliseconds. |
| `recent` | array | Recent requests, each with `ts`, `endpoint`, `route`, `input_tokens`, `output_tokens`, `duration_ms`, `status`. |
| `buckets` | array of arrays | Time buckets. Each bucket needs at least five elements: Unix timestamp, input tokens and output tokens in positions 0, 1 and 2. |

Token rates on the dashboard are computed from the `buckets` entries that fall
within the last 5 seconds, so the backend should emit reasonably recent buckets.
When a `/stats` endpoint reports totals but no buckets, `ct2mon` differences the
totals instead (shown as the `stats delta` source).

### 3. `GET /metrics` (llama.cpp, vLLM, SGLang, TGI, TensorRT-LLM, Ollama)

Servers that export Prometheus metrics are monitored by differencing successive
scrapes, which is the same computation Prometheus `rate()` performs:

```
tokens_per_second = (counter_now - counter_prev) / (time_now - time_prev)
```

Server restarts make counters drop; such samples are discarded instead of being
reported as negative rates. The following names are recognised (exact match
first, then suffix match, `:` and `_` treated as equivalent), so servers with
their own prefix still resolve:

| Purpose | Examples |
| --- | --- |
| input tokens | `llamacpp:prompt_tokens_total`, `vllm:prompt_tokens_total`, `sglang:prompt_tokens_total`, `generation_tokens_total` |
| output tokens | `llamacpp:tokens_predicted_total`, `vllm:generation_tokens_total`, `sglang:generation_tokens_total`, `trtllm:request_output_tokens` |
| cached input tokens | `llamacpp:prompt_tokens_cached_total`, `vllm:prefix_cache_hits_total`, `sglang:cached_tokens_total` |
| busy prefill time | `llamacpp:prompt_seconds_total`, `vllm:request_prefill_time_seconds_sum`, `sglang:prefill_time_seconds_sum` |
| busy decode time | `llamacpp:tokens_predicted_seconds_total`, `vllm:request_decode_time_seconds_sum`, `sglang:decode_time_seconds_sum` |
| requests | `llamacpp:n_requests_total`, `vllm:request_success_total`, `sglang:num_requests_total` |
| running / queued | `llamacpp:requests_processing`, `llamacpp:requests_deferred`, `vllm:num_requests_running`, `vllm:num_requests_waiting` |
| latency histograms | `vllm:e2e_request_latency_seconds`, `llamacpp:requests_processing_seconds`, `vllm:time_to_first_token_seconds`, `http_request_duration_seconds` |

Two rate definitions are reported, because they answer different questions:

- **wall-clock rate** — counter delta divided by elapsed time, exactly what a
  Prometheus `rate()` panel shows. It drops when the server is idle.
- **engine rate** — counter delta divided by the busy time the server reports
  (`tokens_predicted_seconds_total` and friends), i.e. the generation speed a
  single request experiences.

Since counters often advance in bursts (vLLM credits tokens when a request
finishes), the wall-clock rates are smoothed with an exponential moving average,
which is why the displayed value lags slightly behind a raw `rate()`. llama.cpp
is one of those servers: its counters only advance when a request completes, and
they exist at all when `llama-server` was started with `--metrics`. `/slots` is
therefore preferred for llama.cpp.

### 4. Packet capture (mode `capture`)

When a server exports nothing, `ct2mon` can rebuild counts from the plaintext
HTTP traffic to the backend port with an `AF_PACKET` raw socket: it parses
request bodies and SSE chunks on the loopback interface. This needs root or
`CAP_NET_RAW` and refuses `https://` backends up front, since encrypted payloads
cannot be parsed; the dashboard marks the result `est.`. The proxy is the better
choice in almost every case: it sees exact counts and needs no privileges.

### 5. Probe mode (`mode: "probe"`)

For servers that export no usage at all, `ct2mon` can measure speed itself: it
POSTs a fixed short prompt to `/v1/chat/completions` (falling back to
`/v1/completions`) with `max_tokens` set to `probe_tokens` every `probe_ms`
milliseconds, then divides the reported `usage` by the elapsed time. The probe
never runs in `auto`, `stats` or `metrics` mode.

### 6. Built-in proxy (key `x`, `proxy.enabled`)

This is the only source that works for every OpenAI-compatible API, including
remote services that expose neither `/stats` nor `/metrics`. Start the proxy
(Settings `x`, or `"proxy": {"enabled": true}`) and point the client at it:

```sh
export OPENAI_BASE_URL=http://127.0.0.1:8090/v1
```

llama.cpp's built-in web UI (the page normally opened on `:8080`) can also be
used through the proxy: open `http://127.0.0.1:8090/` instead. Its API calls are
relative to the page origin, so they all pass through the proxy automatically.

Every request is forwarded to the active backend; when an API key is configured
for that backend the proxy uses it as the upstream `Authorization` header. The
response is streamed back byte for byte, including SSE, while the proxy parses:

- the `usage` object of non-streaming JSON responses;
- the final `usage` chunk of a streaming response, when the server sends one;
- otherwise an estimate built from the request body and the generated text
  (the number of SSE chunks is used as a lower bound for output tokens).

Counters are published as SSE chunks arrive, so the dashboard changes while the
model is still generating; on completion the live estimate is reconciled with
the final usage (when available) instead of being added twice.

Estimates are marked `est.` on the dashboard cards and in the request list.
llama.cpp only adds usage to a stream when the client requests it with
`stream_options: {"include_usage": true}`. Set `proxy.include_usage` to `true`
(default `false`, for compatibility with strict servers) to have the proxy add
this option automatically and get an exact final count while the intermediate
rate remains live.

> Root cause on a typical llama.cpp box: llama.cpp returns 404 for `/stats`, its
> `/metrics` counters only advance when a request finishes, and its SSE stream
> carries no `usage` unless `include_usage` is requested. Polling `/stats` alone
> therefore shows nothing; `/metrics` works with a delay, and the proxy shows
> each request in real time.

## Rate source columns

The Settings table shows the source each backend is actually reading (`slots`,
`metrics`, `stats`, `stats delta`, `capture`, `probe`, `proxy` or `models only`)
next to the configured mode, and the header shows `mode · source · model`. The
dashboard appends `(live)` to a source that reports progress inside a running
request, and `est.` to counts that are estimates rather than measured.

## Building from source

```sh
cargo build --release
./target/release/ct2mon
```

`cargo check` runs the same type checking without producing a binary. The crate
has no build script and only uses crates.io dependencies.

HTTPS support lives in the default `tls` feature (`rustls` with the `ring`
backend and the bundled webpki root certificates). Build without it for a
smaller binary that only speaks plain HTTP:

```sh
cargo build --release --no-default-features
```

## Notes

- `Cargo.lock` is committed so that release builds are reproducible.
- Per-process network rates depend on `ss` being installed and readable.
- GPU process usage is derived from `/proc/<pid>/fdinfo` DRM engine counters and
  is matched to GPUs through the PCI slot names in
  `/sys/class/drm/card*/device/uevent`.
- One entry is shown for each `/sys/class/drm/cardN/device`, so cards are not
  limited to `card0`–`card2`.
- GPU power prefers the driver's smoothed `power1_average` and falls back to
  `power1_input` when only that exists (both are in microwatts per the hwmon
  spec, so the value is divided by 1,000,000). The GPU page appends `avg` when
  the smoothed value was used. Values match `rocm-smi --showpower` on AMD GPUs.
- The service-level CPU/RSS figures on the dashboard are sampled from the first
  process whose command line contains `app.server` or `ct2-opusmt`.

## License

MIT. See [LICENSE](LICENSE).
