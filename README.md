# agystat

Ultra-fast local **Antigravity (`agy`)** token usage, official API USD cost estimate, and account quota dashboard with an interactive TUI (keyboard + mouse).

Built in Rust (`ratatui` + `rayon` + `memchr` SIMD prefiltering + incremental SQLite WAL cache). Scans ~50 MB of transcripts in ~30 ms cold and **< 1 ms** warm.

## Quick Start

```bash
npx agystat
```

Or install globally:

```bash
npm install -g agystat
agystat
```

## Features

- **Multi-Root Auto Discovery**: Automatically finds all local `agy` data directories across:
  - **t3code** (`~/.t3/userdata/providers/antigravity/*/antigravity-acp`, plus macOS Application Support paths)
  - **agy CLI & remote-control** (`~/.gemini/antigravity-cli`)
  - **Antigravity App / IDE** (`~/.gemini/antigravity`)
  - **Orca** (`~/.config/orca/antigravity-chat/antigravity-acp`)
  - Any other running `agy` ACP process using custom `--gemini-dir` / `--app-data-dir` (Linux `/proc` & macOS `ps`)
- **Complete Accounting**: Counts main sessions, subagents, and context compactions (`CHECKPOINT`) directly from local `transcript.jsonl` files without double-counting.
- **Official API USD Cost Estimation**: Estimates USD spend (`Uncached Input`, `Cache Read`, `Output`) plus prompt-cache dollar savings across Gemini 4 / 3 / 2.5, Claude 5.5 / 5 / 4.x, and GPT-5 models.
- **Non-blocking Account Quota**: Background polling of `agy usage --json` displays 5h & Weekly remaining limits for Gemini and Claude/GPT without delaying startup.
- **Dashboard-First TUI + Mouse**: Interactive Overview (trend bar chart + By Model + By Source + Top Projects), Models table, and Projects table — clickable tabs, range pills, source filters, metric toggles, and mouse-wheel scrolling.

## CLI Options

```bash
agystat                    # Launch interactive TUI (default 7d, 2s live incremental refresh)
agystat -r today           # Start on Today (today | 24h | 7d | 30d | all)
agystat -s t3code          # Filter by source app
agystat --summary -r all   # Instant non-interactive summary
agystat --json -r 7d       # Structured JSON report
agystat --roots            # List all discovered agy data roots
agystat --bench            # Run cold & warm scan benchmark
agystat --no-quota         # Disable background `agy usage --json` polling
agystat --no-cost          # Hide USD cost columns/card on startup (toggle with `c`)
```

## TUI Controls

| Input | Action |
|---|---|
| `1`–`5` / `[` `]` / Click range | Switch time range (`Today` / `24h` / `7d` / `30d` / `All`) |
| `Tab` / `←` `→` / `h` `l` / Click tab | Switch view (`Overview` / `Models` / `Projects`) |
| `s` / Click `Src` (right-click resets) | Cycle source filter (or click a Source row in Overview) |
| `c` / Click `Cost` | Toggle USD cost display (`On` / `Off`) |
| `o` / Click `Sort` | Cycle sort (`Cost` / `Total` / `Uncached` / `Cache` / `Output` / `Calls`) |
| `j` `k` / `↑` `↓` / Mouse wheel / Click | Navigate table rows |
| `r` / Click `● LIVE` | Force local incremental scan |
| `u` / Click Quota box | Refresh `agy usage` account quota |
| `?` / Click `?:Help` | Show help & discovered data roots |
| `q` / `Ctrl-C` | Quit |

## Custom Configuration

Optional `~/.config/agystat/config.json`:

```json
{
  "extra_roots": [
    { "label": "custom-ide", "path": "~/.my-ide/antigravity-acp" }
  ],
  "model_prices": {
    "gemini-4-neon": { "input": 3.0, "cache_read": 0.15, "output": 15.0 }
  }
}
```

## License

MIT
