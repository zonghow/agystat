use crate::pricing::{ModelRate, fmt_usd, fmt_usd_compact, lookup_rate};
use crate::store::Dataset;
use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Timelike};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TimeRange {
    Today,
    Last24h,
    Last7d,
    Last30d,
    All,
}

impl TimeRange {
    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Last24h => "24h",
            Self::Last7d => "7d",
            Self::Last30d => "30d",
            Self::All => "All",
        }
    }

    pub fn from_cli(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "today" | "1d" => Some(Self::Today),
            "24h" => Some(Self::Last24h),
            "7d" | "week" => Some(Self::Last7d),
            "30d" | "month" => Some(Self::Last30d),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Today => Self::Last24h,
            Self::Last24h => Self::Last7d,
            Self::Last7d => Self::Last30d,
            Self::Last30d => Self::All,
            Self::All => Self::Today,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Today => Self::All,
            Self::Last24h => Self::Today,
            Self::Last7d => Self::Last24h,
            Self::Last30d => Self::Last7d,
            Self::All => Self::Last30d,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Metric {
    Cost,
    Total,
    NonCached,
    Output,
}

impl Metric {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cost => "Est. Cost ($)",
            Self::Total => "Total Tokens",
            Self::NonCached => "Uncached + Out",
            Self::Output => "Output Only",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Cost => Self::Total,
            Self::Total => Self::NonCached,
            Self::NonCached => Self::Output,
            Self::Output => Self::Cost,
        }
    }

    /// Integer value for BarChart heights (micro-dollars for Cost, tokens for token metrics).
    pub fn bar_value(self, t: &TokenTotals) -> u64 {
        match self {
            Self::Cost => (t.cost_usd * 1_000_000.0).round().max(0.0) as u64,
            Self::Total => t.total_tokens(),
            Self::NonCached => t.non_cached_tokens(),
            Self::Output => t.output_tokens,
        }
    }

    pub fn share_value(self, t: &TokenTotals) -> f64 {
        match self {
            Self::Cost => t.cost_usd,
            Self::Total => t.total_tokens() as f64,
            Self::NonCached => t.non_cached_tokens() as f64,
            Self::Output => t.output_tokens as f64,
        }
    }

    pub fn fmt_peak(self, t: &TokenTotals) -> String {
        match self {
            Self::Cost => fmt_usd(t.cost_usd),
            Self::Total => fmt_tokens(t.total_tokens()),
            Self::NonCached => fmt_tokens(t.non_cached_tokens()),
            Self::Output => fmt_tokens(t.output_tokens),
        }
    }

    pub fn fmt_bar_label(self, t: &TokenTotals) -> String {
        match self {
            Self::Cost => {
                if t.cost_usd <= 0.0 {
                    String::new()
                } else {
                    fmt_usd_compact(t.cost_usd)
                }
            }
            _ => {
                let v = self.bar_value(t);
                if v == 0 {
                    String::new()
                } else {
                    fmt_compact_bar_tokens(v)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Cost,
    Total,
    Uncached,
    Cache,
    Output,
    Calls,
}

impl SortBy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cost => "Cost",
            Self::Total => "Total",
            Self::Uncached => "Uncached",
            Self::Cache => "Cache",
            Self::Output => "Output",
            Self::Calls => "Calls",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Cost => Self::Total,
            Self::Total => Self::Uncached,
            Self::Uncached => Self::Cache,
            Self::Cache => Self::Output,
            Self::Output => Self::Calls,
            Self::Calls => Self::Cost,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct TokenTotals {
    pub calls: u64,
    pub compactions: u64,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub cost_input_usd: f64,
    pub cost_cache_usd: f64,
    pub cost_output_usd: f64,
    pub cache_saved_usd: f64,
    pub unpriced_calls: u64,
}

impl TokenTotals {
    #[inline]
    pub fn add_event(
        &mut self,
        input: u64,
        cache: u64,
        output: u64,
        is_compaction: bool,
        cost: Option<(f64, f64, f64, f64)>,
    ) {
        self.calls += 1;
        if is_compaction {
            self.compactions += 1;
        }
        self.input_tokens += input;
        self.cache_read_tokens += cache;
        self.output_tokens += output;
        match cost {
            Some((in_u, cr_u, out_u, saved_u)) => {
                self.cost_input_usd += in_u;
                self.cost_cache_usd += cr_u;
                self.cost_output_usd += out_u;
                self.cost_usd += in_u + cr_u + out_u;
                self.cache_saved_usd += saved_u;
            }
            None => {
                self.unpriced_calls += 1;
            }
        }
    }

    #[inline]
    pub fn total_input(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens
    }

    #[inline]
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.output_tokens
    }

    #[inline]
    pub fn non_cached_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    #[inline]
    pub fn cache_hit_pct(&self) -> f64 {
        let denom = self.total_input();
        if denom == 0 {
            0.0
        } else {
            (self.cache_read_tokens as f64 / denom as f64) * 100.0
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelRow {
    pub model: String,
    pub rate: Option<ModelRate>,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceRow {
    pub source: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectRow {
    pub project: String,
    pub sources: Vec<String>,
    pub totals: TokenTotals,
    pub last_ts: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrendBucket {
    pub label: String,
    pub totals: TokenTotals,
}

#[derive(Debug, Clone, Serialize)]
pub struct AggregatedReport {
    pub generated_at: String,
    pub range: String,
    pub source_filter: String,
    pub totals: TokenTotals,
    pub available_sources: Vec<String>,
    pub by_model: Vec<ModelRow>,
    pub by_source: Vec<SourceRow>,
    pub by_project: Vec<ProjectRow>,
    pub trend: Vec<TrendBucket>,
}

pub fn aggregate(
    dataset: &Dataset,
    range: TimeRange,
    source_filter: Option<&str>,
    sort_by: SortBy,
) -> AggregatedReport {
    let now_local = Local::now();
    let now_ts = now_local.timestamp();
    let local_offset_secs = now_local.offset().local_minus_utc() as i64;
    let today_date = now_local.date_naive();

    let min_ts: i64 = match range {
        TimeRange::Today => local_midnight_epoch(today_date),
        TimeRange::Last24h => now_ts - 86_400,
        TimeRange::Last7d => local_midnight_epoch(today_date - Duration::days(6)),
        TimeRange::Last30d => local_midnight_epoch(today_date - Duration::days(29)),
        TimeRange::All => i64::MIN,
    };

    let mut source_set: BTreeSet<&str> = BTreeSet::new();
    for ev in dataset.events.values() {
        source_set.insert(ev.root_source.as_str());
    }
    let available_sources: Vec<String> = source_set.into_iter().map(str::to_string).collect();

    let mut totals = TokenTotals::default();
    let mut model_map: HashMap<&str, TokenTotals> = HashMap::new();
    let mut source_map: HashMap<&str, TokenTotals> = HashMap::new();
    let mut project_map: HashMap<&str, (TokenTotals, BTreeSet<&str>, i64)> = HashMap::new();

    let is_hourly = matches!(range, TimeRange::Today | TimeRange::Last24h);
    let bucket_secs: i64 = if is_hourly { 3600 } else { 86_400 };
    let mut trend_map: BTreeMap<i64, TokenTotals> = BTreeMap::new();

    let cur_bucket = (now_ts + local_offset_secs).div_euclid(bucket_secs);
    match range {
        TimeRange::Today => {
            let cur_hour = now_local.hour() as i64;
            for offset in 0..=cur_hour {
                trend_map.insert(cur_bucket - cur_hour + offset, TokenTotals::default());
            }
        }
        TimeRange::Last24h => {
            for offset in (0..24).rev() {
                trend_map.insert(cur_bucket - offset, TokenTotals::default());
            }
        }
        TimeRange::Last7d => {
            for offset in (0..7).rev() {
                trend_map.insert(cur_bucket - offset, TokenTotals::default());
            }
        }
        TimeRange::Last30d => {
            for offset in (0..30).rev() {
                trend_map.insert(cur_bucket - offset, TokenTotals::default());
            }
        }
        TimeRange::All => {}
    }

    let mut project_cache: HashMap<&str, &str> =
        HashMap::with_capacity(dataset.conversations.len());
    let mut rate_cache: HashMap<&str, Option<ModelRate>> = HashMap::with_capacity(16);

    for ev in dataset.events.values() {
        if ev.ts_epoch < min_ts {
            continue;
        }
        if let Some(sf) = source_filter
            && ev.root_source != sf
        {
            continue;
        }

        let cid = ev.conversation_id.as_str();
        let src = ev.root_source.as_str();
        let model = ev.model.as_str();
        let is_cp = ev.step_type == "CHECKPOINT";

        let rate = *rate_cache
            .entry(model)
            .or_insert_with(|| lookup_rate(model));
        let cost = rate.map(|r| r.calc_cost(ev.input_tokens, ev.cache_read_tokens, ev.output_tokens));

        totals.add_event(
            ev.input_tokens,
            ev.cache_read_tokens,
            ev.output_tokens,
            is_cp,
            cost,
        );

        model_map.entry(model).or_default().add_event(
            ev.input_tokens,
            ev.cache_read_tokens,
            ev.output_tokens,
            is_cp,
            cost,
        );

        source_map.entry(src).or_default().add_event(
            ev.input_tokens,
            ev.cache_read_tokens,
            ev.output_tokens,
            is_cp,
            cost,
        );

        let project = *project_cache
            .entry(cid)
            .or_insert_with(|| resolve_project_ref(cid, dataset));

        let proj_entry = project_map.entry(project).or_default();
        proj_entry.0.add_event(
            ev.input_tokens,
            ev.cache_read_tokens,
            ev.output_tokens,
            is_cp,
            cost,
        );
        proj_entry.1.insert(src);
        if ev.ts_epoch > proj_entry.2 {
            proj_entry.2 = ev.ts_epoch;
        }

        if ev.ts_epoch > 0 {
            let bkey = (ev.ts_epoch + local_offset_secs).div_euclid(bucket_secs);
            trend_map.entry(bkey).or_default().add_event(
                ev.input_tokens,
                ev.cache_read_tokens,
                ev.output_tokens,
                is_cp,
                cost,
            );
        }
    }

    let mut by_model: Vec<ModelRow> = model_map
        .into_iter()
        .map(|(model, totals)| ModelRow {
            rate: rate_cache.get(model).copied().flatten(),
            model: model.to_string(),
            totals,
        })
        .collect();
    sort_model_rows(&mut by_model, sort_by);

    let mut by_source: Vec<SourceRow> = source_map
        .into_iter()
        .map(|(source, totals)| SourceRow {
            source: source.to_string(),
            totals,
        })
        .collect();
    sort_source_rows(&mut by_source, sort_by);

    let mut by_project: Vec<ProjectRow> = project_map
        .into_iter()
        .map(|(project, (totals, srcs, last_ts))| ProjectRow {
            project: project.to_string(),
            sources: srcs.into_iter().map(str::to_string).collect(),
            totals,
            last_ts,
        })
        .collect();
    sort_project_rows(&mut by_project, sort_by);

    let trend: Vec<TrendBucket> = trend_map
        .into_iter()
        .map(|(bkey, totals)| {
            let utc_ts = bkey * bucket_secs - local_offset_secs;
            let label = Local
                .timestamp_opt(utc_ts, 0)
                .single()
                .map(|dt| {
                    if is_hourly {
                        format!("{:02}h", dt.hour())
                    } else {
                        dt.format("%m-%d").to_string()
                    }
                })
                .unwrap_or_else(|| bkey.to_string());
            TrendBucket { label, totals }
        })
        .collect();

    AggregatedReport {
        generated_at: now_local.to_rfc3339(),
        range: range.label().to_string(),
        source_filter: source_filter.unwrap_or("All").to_string(),
        totals,
        available_sources,
        by_model,
        by_source,
        by_project,
        trend,
    }
}

fn resolve_root_conversation_ref<'a>(cid: &'a str, dataset: &'a Dataset) -> &'a str {
    let mut cur = cid;
    let mut depth = 0;
    while depth < 8 {
        if let Some(m) = dataset.conversations.get(cur)
            && !m.parent_conversation_id.is_empty()
            && m.parent_conversation_id != cur
        {
            cur = m.parent_conversation_id.as_str();
            depth += 1;
            continue;
        }
        break;
    }
    cur
}

fn resolve_project_ref<'a>(cid: &'a str, dataset: &'a Dataset) -> &'a str {
    if let Some(m) = dataset.conversations.get(cid)
        && !m.project.is_empty()
        && m.project != "(unknown)"
    {
        return m.project.as_str();
    }
    let root = resolve_root_conversation_ref(cid, dataset);
    if root != cid
        && let Some(m) = dataset.conversations.get(root)
        && !m.project.is_empty()
        && m.project != "(unknown)"
    {
        return m.project.as_str();
    }
    "(unknown)"
}

fn cmp_totals_desc(a: &TokenTotals, b: &TokenTotals, sort_by: SortBy) -> std::cmp::Ordering {
    match sort_by {
        SortBy::Cost => b
            .cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| b.total_tokens().cmp(&a.total_tokens())),
        SortBy::Total => b.total_tokens().cmp(&a.total_tokens()),
        SortBy::Uncached => b.input_tokens.cmp(&a.input_tokens),
        SortBy::Cache => b.cache_read_tokens.cmp(&a.cache_read_tokens),
        SortBy::Output => b.output_tokens.cmp(&a.output_tokens),
        SortBy::Calls => b.calls.cmp(&a.calls),
    }
}

fn sort_model_rows(rows: &mut [ModelRow], sort_by: SortBy) {
    rows.sort_by(|a, b| cmp_totals_desc(&a.totals, &b.totals, sort_by));
}

fn sort_source_rows(rows: &mut [SourceRow], sort_by: SortBy) {
    rows.sort_by(|a, b| cmp_totals_desc(&a.totals, &b.totals, sort_by));
}

fn sort_project_rows(rows: &mut [ProjectRow], sort_by: SortBy) {
    rows.sort_by(|a, b| cmp_totals_desc(&a.totals, &b.totals, sort_by));
}

fn local_midnight_epoch(date: NaiveDate) -> i64 {
    let naive = date.and_hms_opt(0, 0, 0).expect("valid midnight");
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.timestamp())
        .unwrap_or(0)
}

pub fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else if n >= 1_000 {
        format!("{:.2}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn fmt_compact_bar_tokens(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1_000_000_000.0)
    } else if n >= 10_000_000 {
        format!("{:.0}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn fmt_comma(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn fmt_local_time(ts: i64) -> String {
    if ts <= 0 {
        return "-".to_string();
    }
    let Some(dt) = Local.timestamp_opt(ts, 0).single() else {
        return "-".to_string();
    };
    let now = Local::now();
    if dt.date_naive() == now.date_naive() {
        dt.format("Today %H:%M").to_string()
    } else if dt.date_naive() == now.date_naive() - Duration::days(1) {
        dt.format("Yest  %H:%M").to_string()
    } else {
        dt.format("%m-%d %H:%M").to_string()
    }
}

pub fn fmt_reset_countdown(reset_rfc3339: &str) -> String {
    let Ok(dt) = DateTime::parse_from_rfc3339(reset_rfc3339) else {
        return String::new();
    };
    if dt.timestamp() <= 86400 {
        return "full".to_string();
    }
    let secs = dt.timestamp() - Local::now().timestamp();
    if secs <= 0 {
        return "now".to_string();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("in {days}d{hours}h")
    } else if hours > 0 {
        format!("in {hours}h{mins}m")
    } else {
        format!("in {mins}m")
    }
}
