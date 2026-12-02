# ct2mon

`ct2mon` is a terminal user interface for Linux that monitors host hardware usage
and translation token throughput on a single screen.

Hardware data is read directly from `/proc` and `/sys`. Token statistics are
fetched over HTTP from a backend that exposes a `/stats` endpoint (see
[Backend API](#backend-api)).

## Features

- **Dashboard** — CPU, memory, swap and root filesystem gauges; input/output token
  rates (5-second average); in-flight requests; p50/p95 latency and error counts;
  sparklines for the last 60 seconds; and a configurable panel grid with
  `memory`, `network`, `disk`, `cpu`, `gpu` and `top` panels.
- **Requests** — recent requests reported by the backend: time, endpoint, route,
  input/output tokens, latency and HTTP status.
- **System** — per-GPU summary (busy, VRAM, temperature, power) and a process
  table with per-process CPU, memory, RSS, GPU usage, network rate and disk I/O.
  Sort by any column, reverse the order and filter by command or user.
- **Settings** — manage multiple backends (name, URL, API key), switch the active
  one and change the polling interval. Defaults are persisted to the config file.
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

- `ct2mon-<version>-linux-x86_64.tar.gz` — tarball containing the binary,
  launcher, desktop entry, icon, example config and `install.sh`;
- `ct2mon_<version>_amd64.deb` — Debian package (when `dpkg-deb` is available);
- `SHA256SUMS` — checksums for the generated archives.

Install from an extracted tarball:

```sh
# install for the current user under ~/.local
./install.sh

# install system-wide under /usr/local (requires root)
sudo ./install.sh --system

# install under a custom prefix
./install.sh --prefix /opt/ct2mon

# remove installed files (the user config is kept)
./install.sh --uninstall
```

The script installs the binary, a launcher script that opens a terminal
emulator, a desktop entry and an icon, then creates a default
`~/.config/ct2mon/config.json` if none exists. When installing system-wide, the
`.deb` package can also be used directly.

## Usage

```sh
ct2mon
```

| Key | Action |
| --- | --- |
| `1`–`4` / `Tab` / `Shift+Tab` | Switch page (Dashboard, Requests, System, Settings) |
| `s` | Pause/resume polling (Dashboard, Requests, Settings) |
| `e` | Export collected samples to `~/ct2mon-<ts>.csv` |
| `q` | Quit |

On the **System** page:

| Key | Action |
| --- | --- |
| `s` | Cycle the sort column |
| `r` | Reverse the sort order |
| `/` | Filter processes by command or user |
| `↑` / `↓`, `PgUp` / `PgDn` | Move the selection |

On the **Settings** page:

| Key | Action |
| --- | --- |
| `↑` / `↓` | Select a backend |
| `Enter` | Activate the selected backend and save |
| `a` / `d` | Add / delete a backend |
| `u` / `k` / `n` | Edit URL / API key / name |
| `p` | Edit the polling interval in milliseconds (200–10000) |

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
      "api_key": ""
    }
  ],
  "active": 0,
  "poll_ms": 1000,
  "dashboard": {
    "panels": ["memory", "network", "disk", "cpu", "gpu", "top"],
    "max_columns": 3
  }
}
```

| Field | Description |
| --- | --- |
| `backends` | List of backends. Each entry has `name`, `url` (must start with `http://`) and `api_key` (sent as a Bearer token). |
| `active` | Index of the active backend in `backends`. |
| `poll_ms` | Polling interval in milliseconds. Values below 200 are clamped to 200; the Settings page limits input to 200–10000. |
| `dashboard.panels` | Ordered list of dashboard panels. Supported ids: `memory`, `network`, `disk`, `cpu`, `gpu`, `top`. Unknown ids are ignored. |
| `dashboard.max_columns` | Maximum number of columns for the panel grid (clamped to 1–6). |

When no config file exists, the default `api_key` is taken from the
`TRANSLATE_API_KEY` environment variable if it is set. Only plain `http://`
URLs are supported; there is no TLS support.

## Backend API

`ct2mon` requests:

```
GET /stats?seconds=300
Authorization: Bearer <api_key>
```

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

## Building from source

```sh
cargo build --release
./target/release/ct2mon
```

`cargo check` runs the same type checking without producing a binary. The crate
has no build script and only uses crates.io dependencies.

## Notes

- `Cargo.lock` is committed so that release builds are reproducible.
- Per-process network rates depend on `ss` being installed and readable.
- GPU process usage is derived from `/proc/<pid>/fdinfo` DRM engine counters and
  is matched to GPUs through the PCI slot names in
  `/sys/class/drm/card*/device/uevent`.
- One hardware card entry is shown for each of `/sys/class/drm/card0` through
  `card2`.
- The service-level CPU/RSS figures on the dashboard are sampled from the first
  process whose command line contains `app.server` or `ct2-opusmt`.

## License

MIT. See [LICENSE](LICENSE).
