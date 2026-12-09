mod discovery;
mod pricing;
mod quota;
mod scanner;
mod stats;
mod store;
mod tui;

use clap::Parser;
use discovery::discover_roots;
use pricing::fmt_usd;
use scanner::scan_roots;
use stats::{SortBy, TimeRange, aggregate, fmt_comma, fmt_tokens};
use store::{Store, default_cache_path};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Instant;
use tui::{TuiConfig, run_tui};

#[derive(Debug, Parser)]
#[command(
    name = "agystat",
    version,
    about = "Ultra-fast local Antigravity (agy) token usage & account quota dashboard"
)]
struct Cli {
    /// Time range: today | 24h | 7d | 30d | all
    #[arg(short = 'r', long, default_value = "7d")]
    range: String,

    /// Filter by source app (e.g. t3code, agy-cli, antigravity, orca)
    #[arg(short = 's', long)]
    source: Option<String>,

    /// Print a compact non-interactive CLI summary and exit
    #[arg(short = 'S', long)]
    summary: bool,

    /// Print aggregated dashboard JSON report and exit
    #[arg(long)]
    json: bool,

    /// Include `agy usage --json` account quota in `--json` / `--summary` output (adds ~6s network call)
    #[arg(long)]
    with_quota: bool,

    /// Disable background `agy usage --json` quota polling in TUI
    #[arg(long)]
    no_quota: bool,

    /// Hide estimated USD cost in TUI on startup (toggle anytime with `c`)
    #[arg(long)]
    no_cost: bool,

    /// List discovered Antigravity data roots and exit
    #[arg(long)]
    roots: bool,

    /// Run cold & warm performance benchmark on local transcripts and exit
    #[arg(long)]
    bench: bool,

    /// Background incremental scan interval in seconds for TUI
    #[arg(long, default_value_t = 2)]
    refresh: u64,

    /// Additional agy data roots (repeatable, format: `path` or `label=path`)
    #[arg(long = "extra-root")]
    extra_roots: Vec<String>,

    /// Custom SQLite cache path (defaults to ~/.cache/agystat/cache.sqlite)
    #[arg(long)]
    cache_path: Option<PathBuf>,

    /// Disable persistent SQLite cache (in-memory only)
    #[arg(long)]
    no_cache: bool,
}

fn main() {
    let cli = Cli::parse();

    let range = match TimeRange::from_cli(&cli.range) {
        Some(r) => r,
        None => {
            eprintln!(
                "Invalid --range '{}'. Expected one of: today, 24h, 7d, 30d, all",
                cli.range
            );
            std::process::exit(2);
        }
    };

    let roots = discover_roots(&cli.extra_roots);

    if cli.roots {
        println!("Discovered {} Antigravity data root(s):", roots.len());
        for r in &roots {
            println!("  [{:<11}] {}", r.label, r.path.display());
        }
        return;
    }

    if cli.bench {
        run_benchmark(&roots, cli.cache_path.as_deref());
        return;
    }

    let cache_path = if cli.no_cache {
        None
    } else {
        Some(cli.cache_path.unwrap_or_else(default_cache_path))
    };

    let mut store = match Store::open(cache_path.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to open cache store: {e}");
            std::process::exit(1);
        }
    };

    let file_states = store.load_file_states().unwrap_or_default();
    let batch = scan_roots(&roots, &file_states);
    if let Err(e) = store.apply_batch(&batch) {
        eprintln!("Warning: failed to persist incremental cache: {e}");
    }
    let dataset = store.load_dataset().unwrap_or_default();

    if cli.json {
        let report = aggregate(&dataset, range, cli.source.as_deref(), SortBy::Cost);
        if cli.with_quota {
            let quota_res = quota::fetch_quota_blocking();
            let combined = serde_json::json!({
                "report": report,
                "scan": {
                    "roots_discovered": batch.stats.roots_discovered,
                    "files_total": batch.stats.files_total,
                    "files_scanned": batch.stats.files_scanned,
                    "bytes_read": batch.stats.bytes_read,
                    "new_events": batch.stats.new_events,
                    "meta_dbs_read": batch.stats.meta_dbs_read,
                    "elapsed_ms": batch.stats.elapsed_ms,
                },
                "quota": quota_res.ok(),
            });
            println!("{}", serde_json::to_string_pretty(&combined).unwrap());
        } else {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        }
        return;
    }

    if cli.summary || !std::io::stdout().is_terminal() {
        let report = aggregate(&dataset, range, cli.source.as_deref(), SortBy::Cost);
        print_summary(&report, &batch.stats, cli.with_quota);
        return;
    }

    let cfg = TuiConfig {
        initial_range: range,
        initial_source: cli.source,
        extra_roots: cli.extra_roots,
        cache_path,
        refresh_secs: cli.refresh,
        fetch_quota: !cli.no_quota,
        show_cost: !cli.no_cost,
    };

    if let Err(e) = run_tui(dataset, roots, batch.stats, cfg) {
        eprintln!("TUI error: {e}");
        std::process::exit(1);
    }
}

fn print_summary(report: &stats::AggregatedReport, scan: &scanner::ScanStats, with_quota: bool) {
    let t = &report.totals;
    println!(
        "agystat · Range: {} · Source: {} · Scan: {:.2}ms ({}/{} files read)",
        report.range, report.source_filter, scan.elapsed_ms, scan.files_scanned, scan.files_total
    );
    println!(
        "Est. Cost: {} (in {} · cache {} · out {} · saved ~{} via cache)",
        fmt_usd(t.cost_usd),
        fmt_usd(t.cost_input_usd),
        fmt_usd(t.cost_cache_usd),
        fmt_usd(t.cost_output_usd),
        fmt_usd(t.cache_saved_usd),
    );
    println!(
        "Total: {} ({})  |  Uncached In: {}  |  Cache Read: {} ({:.1}% hit)  |  Output: {}",
        fmt_tokens(t.total_tokens()),
        fmt_comma(t.total_tokens()),
        fmt_tokens(t.input_tokens),
        fmt_tokens(t.cache_read_tokens),
        t.cache_hit_pct(),
        fmt_tokens(t.output_tokens),
    );
    println!(
        "Calls: {}  |  Compactions: {}",
        fmt_comma(t.calls),
        t.compactions,
    );

    if !report.by_source.is_empty() {
        println!("\nBy Source:");
        for s in &report.by_source {
            let pct = if t.cost_usd > 0.0 {
                s.totals.cost_usd / t.cost_usd * 100.0
            } else {
                0.0
            };
            println!(
                "  {:<12} calls:{:<5} in:{:<8} cache:{:<8} out:{:<7} total:{:<8} cost:{:<8} ({:>5.1}%)",
                s.source,
                s.totals.calls,
                fmt_tokens(s.totals.input_tokens),
                fmt_tokens(s.totals.cache_read_tokens),
                fmt_tokens(s.totals.output_tokens),
                fmt_tokens(s.totals.total_tokens()),
                fmt_usd(s.totals.cost_usd),
                pct
            );
        }
    }

    if !report.by_model.is_empty() {
        println!("\nBy Model:");
        for m in &report.by_model {
            let pct = if t.cost_usd > 0.0 {
                m.totals.cost_usd / t.cost_usd * 100.0
            } else {
                0.0
            };
            let rate_str = m
                .rate
                .map(|r| r.short_label())
                .unwrap_or_else(|| "unpriced".to_string());
            println!(
                "  {:<25} calls:{:<5} in:{:<8} cache:{:<8} out:{:<7} $/1M:{:<11} cost:{:<8} ({:>5.1}%)",
                m.model,
                m.totals.calls,
                fmt_tokens(m.totals.input_tokens),
                fmt_tokens(m.totals.cache_read_tokens),
                fmt_tokens(m.totals.output_tokens),
                rate_str,
                if m.rate.is_some() { fmt_usd(m.totals.cost_usd) } else { "-".to_string() },
                pct
            );
        }
    }

    if with_quota {
        println!("\nAccount Quota (agy usage):");
        match quota::fetch_quota_blocking() {
            Ok(snap) => {
                for g in &snap.groups {
                    println!("  {}:", g.name);
                    for b in &g.buckets {
                        let reset = stats::fmt_reset_countdown(&b.reset_time);
                        let reset_txt = if !reset.is_empty() {
                            format!(" ({reset})")
                        } else if b.remaining_fraction >= 0.9995 {
                            " (full)".to_string()
                        } else {
                            String::new()
                        };
                        println!(
                            "    {:<8} {:>5.1}% remaining{}",
                            b.window,
                            b.remaining_fraction * 100.0,
                            reset_txt
                        );
                    }
                }
            }
            Err(e) => println!("  unavailable: {e}"),
        }
    }
}

fn run_benchmark(roots: &[discovery::DataRoot], cache_path: Option<&std::path::Path>) {
    println!("Benchmarking agystat on {} discovered roots...", roots.len());

    let empty = std::collections::HashMap::new();
    let t0 = Instant::now();
    let cold_batch = scan_roots(roots, &empty);
    let cold_scan_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let path = cache_path
        .map(PathBuf::from)
        .unwrap_or_else(default_cache_path);
    let mut store = Store::open(Some(&path)).expect("open cache");
    let t1 = Instant::now();
    store.apply_batch(&cold_batch).expect("apply batch");
    let persist_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let states = store.load_file_states().expect("load states");
    let t2 = Instant::now();
    let warm_batch = scan_roots(roots, &states);
    let warm_scan_ms = t2.elapsed().as_secs_f64() * 1000.0;

    let t3 = Instant::now();
    let dataset = store.load_dataset().expect("load dataset");
    let load_ms = t3.elapsed().as_secs_f64() * 1000.0;

    let t4 = Instant::now();
    let report = aggregate(&dataset, TimeRange::All, None, SortBy::Cost);
    let agg_ms = t4.elapsed().as_secs_f64() * 1000.0;

    println!(
        "  Cold parallel scan:   {:>7.2} ms  ({} files, {:.2} MB, {} events, {} summary DBs)",
        cold_scan_ms,
        cold_batch.stats.files_scanned,
        cold_batch.stats.bytes_read as f64 / 1024.0 / 1024.0,
        cold_batch.stats.new_events,
        cold_batch.stats.meta_dbs_read,
    );
    println!("  SQLite batch upsert:  {:>7.2} ms", persist_ms);
    println!(
        "  Warm incremental:     {:>7.2} ms  ({}/{} files scanned)",
        warm_scan_ms, warm_batch.stats.files_scanned, warm_batch.stats.files_total
    );
    println!(
        "  SQLite -> memory:     {:>7.2} ms  ({} events, {} conv metas)",
        load_ms,
        dataset.events.len(),
        dataset.conversations.len()
    );
    println!(
        "  In-mem aggregate All: {:>7.2} ms  ({} models, {} projects, {} total, est {})",
        agg_ms,
        report.by_model.len(),
        report.by_project.len(),
        fmt_tokens(report.totals.total_tokens()),
        fmt_usd(report.totals.cost_usd),
    );
}
