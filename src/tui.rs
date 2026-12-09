use crate::discovery::{DataRoot, discover_roots};
use crate::pricing::{fmt_usd, fmt_usd_compact};
use crate::quota::{QuotaSnapshot, QuotaState, fetch_quota_blocking};
use crate::scanner::{ScanStats, scan_roots};
use crate::stats::{
    AggregatedReport, SortBy, TimeRange, aggregate, fmt_comma, fmt_compact_bar_tokens,
    fmt_local_time, fmt_reset_countdown, fmt_tokens,
};
use crate::store::{Dataset, Store};
#[cfg(not(unix))]
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Bar, BarChart, BarGroup, Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap,
};
use ratatui::{Frame, Terminal};
use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Overview,
    Models,
    Projects,
}

impl ActiveTab {
    const ALL: [ActiveTab; 3] = [ActiveTab::Overview, ActiveTab::Models, ActiveTab::Projects];

    fn title(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Models => "Models",
            Self::Projects => "Projects",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Overview => Self::Models,
            Self::Models => Self::Projects,
            Self::Projects => Self::Overview,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Overview => Self::Projects,
            Self::Models => Self::Overview,
            Self::Projects => Self::Models,
        }
    }
}

enum BgMsg {
    DatasetUpdated {
        dataset: Dataset,
        roots: Vec<DataRoot>,
        stats: ScanStats,
    },
    ScanHeartbeat {
        roots: Vec<DataRoot>,
        stats: ScanStats,
    },
    QuotaUpdated(QuotaState),
}

pub struct TuiConfig {
    pub initial_range: TimeRange,
    pub initial_source: Option<String>,
    pub extra_roots: Vec<String>,
    pub cache_path: Option<PathBuf>,
    pub refresh_secs: u64,
    pub fetch_quota: bool,
    pub show_cost: bool,
}

#[derive(Debug, Default)]
struct HitZones {
    live_badge: Option<Rect>,
    ranges: Vec<(Rect, TimeRange)>,
    source_pill: Option<Rect>,
    quota_strip: Option<Rect>,
    tabs: Vec<(Rect, ActiveTab)>,
    cost_pill: Option<Rect>,
    sort_pill: Option<Rect>,
    overview_source_rows: Vec<(Rect, String)>,
    active_table_rows: Option<Rect>,
    footer_help: Option<Rect>,
}

impl HitZones {
    fn clear(&mut self) {
        self.live_badge = None;
        self.ranges.clear();
        self.source_pill = None;
        self.quota_strip = None;
        self.tabs.clear();
        self.cost_pill = None;
        self.sort_pill = None;
        self.overview_source_rows.clear();
        self.active_table_rows = None;
        self.footer_help = None;
    }
}

struct App {
    dataset: Dataset,
    roots: Vec<DataRoot>,
    last_scan: ScanStats,
    report: AggregatedReport,
    quota: QuotaState,

    tab: ActiveTab,
    range: TimeRange,
    source_filter: Option<String>,
    show_cost: bool,
    sort_by: SortBy,

    models_state: TableState,
    projects_state: TableState,
    show_help: bool,

    last_new_data_at: Option<Instant>,
    status_toast: Option<(String, Instant)>,
    hits: HitZones,
}

impl App {
    fn new(
        dataset: Dataset,
        roots: Vec<DataRoot>,
        last_scan: ScanStats,
        range: TimeRange,
        source_filter: Option<String>,
        fetch_quota: bool,
        show_cost: bool,
    ) -> Self {
        let sort_by = if show_cost {
            SortBy::Cost
        } else {
            SortBy::Total
        };
        let report = aggregate(&dataset, range, source_filter.as_deref(), sort_by);
        let mut models_state = TableState::default();
        if !report.by_model.is_empty() {
            models_state.select(Some(0));
        }
        let mut projects_state = TableState::default();
        if !report.by_project.is_empty() {
            projects_state.select(Some(0));
        }

        Self {
            dataset,
            roots,
            last_scan,
            report,
            quota: if fetch_quota {
                QuotaState::Loading
            } else {
                QuotaState::Disabled
            },
            tab: ActiveTab::Overview,
            range,
            source_filter,
            show_cost,
            sort_by,
            models_state,
            projects_state,
            show_help: false,
            last_new_data_at: None,
            status_toast: None,
            hits: HitZones::default(),
        }
    }

    fn toggle_cost(&mut self) {
        self.show_cost = !self.show_cost;
        if !self.show_cost && self.sort_by == SortBy::Cost {
            self.sort_by = SortBy::Total;
            self.recompute();
        }
    }

    fn recompute(&mut self) {
        self.report = aggregate(
            &self.dataset,
            self.range,
            self.source_filter.as_deref(),
            self.sort_by,
        );
        clamp_table_state(&mut self.models_state, self.report.by_model.len());
        clamp_table_state(&mut self.projects_state, self.report.by_project.len());
    }

    fn cycle_source(&mut self) {
        let sources = &self.report.available_sources;
        if sources.is_empty() {
            self.source_filter = None;
            return;
        }
        self.source_filter = match &self.source_filter {
            None => Some(sources[0].clone()),
            Some(cur) => match sources.iter().position(|s| s == cur) {
                Some(idx) if idx + 1 < sources.len() => Some(sources[idx + 1].clone()),
                _ => None,
            },
        };
        self.recompute();
    }

    fn move_selection(&mut self, delta: isize) {
        match self.tab {
            ActiveTab::Models => {
                move_table_state(&mut self.models_state, self.report.by_model.len(), delta);
            }
            ActiveTab::Projects => {
                move_table_state(&mut self.projects_state, self.report.by_project.len(), delta);
            }
            ActiveTab::Overview => {}
        }
    }

    fn select_first(&mut self) {
        match self.tab {
            ActiveTab::Models if !self.report.by_model.is_empty() => {
                self.models_state.select(Some(0))
            }
            ActiveTab::Projects if !self.report.by_project.is_empty() => {
                self.projects_state.select(Some(0))
            }
            _ => {}
        }
    }

    fn select_last(&mut self) {
        match self.tab {
            ActiveTab::Models if !self.report.by_model.is_empty() => {
                self.models_state.select(Some(self.report.by_model.len() - 1))
            }
            ActiveTab::Projects if !self.report.by_project.is_empty() => self
                .projects_state
                .select(Some(self.report.by_project.len() - 1)),
            _ => {}
        }
    }

    fn toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now()));
    }
}

fn clamp_table_state(state: &mut TableState, len: usize) {
    if len == 0 {
        state.select(None);
    } else {
        let cur = state.selected().unwrap_or(0);
        state.select(Some(cur.min(len - 1)));
    }
}

fn move_table_state(state: &mut TableState, len: usize, delta: isize) {
    if len == 0 {
        state.select(None);
        return;
    }
    let cur = state.selected().unwrap_or(0) as isize;
    let next = (cur + delta).clamp(0, len as isize - 1) as usize;
    state.select(Some(next));
}

/// Enable click & scroll-wheel mouse reporting (VT200 + SGR extended coords),
/// deliberately omitting `?1003h` (any-event hover motion) and `?1002h` (drag)
/// so cursor movement over an unfocused window never floods SSH with motion sequences.
#[cfg(unix)]
fn enable_mouse_clicks(w: &mut impl io::Write) -> io::Result<()> {
    w.write_all(b"\x1b[?1000h\x1b[?1006h")?;
    w.flush()
}

#[cfg(unix)]
fn disable_mouse_clicks(w: &mut impl io::Write) -> io::Result<()> {
    w.write_all(b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l")?;
    w.flush()
}

#[cfg(not(unix))]
fn enable_mouse_clicks(w: &mut impl io::Write) -> io::Result<()> {
    execute!(w, EnableMouseCapture)
}

#[cfg(not(unix))]
fn disable_mouse_clicks(w: &mut impl io::Write) -> io::Result<()> {
    execute!(w, DisableMouseCapture)
}

pub fn run_tui(
    initial_dataset: Dataset,
    initial_roots: Vec<DataRoot>,
    initial_scan: ScanStats,
    cfg: TuiConfig,
) -> io::Result<()> {
    let orig_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = disable_mouse_clicks(&mut out);
        let _ = execute!(out, LeaveAlternateScreen);
        orig_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    enable_mouse_clicks(&mut stdout)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let (tx, rx) = mpsc::channel::<BgMsg>();

    // Background incremental scanner thread
    let (scan_trig_tx, scan_trig_rx) = mpsc::channel::<bool>();
    {
        let tx = tx.clone();
        let extra_roots = cfg.extra_roots.clone();
        let cache_path = cfg.cache_path.clone();
        let refresh_interval = Duration::from_secs(cfg.refresh_secs.max(1));
        let mut roots = initial_roots.clone();

        thread::spawn(move || {
            let Ok(mut store) = Store::open(cache_path.as_deref()) else {
                return;
            };
            let Ok(mut file_states) = store.load_file_states() else {
                return;
            };
            let Ok(mut dataset) = store.load_dataset() else {
                return;
            };
            let mut last_rediscover = Instant::now();

            loop {
                let manual = match scan_trig_rx.recv_timeout(refresh_interval) {
                    Ok(m) => m,
                    Err(mpsc::RecvTimeoutError::Timeout) => false,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };

                if manual || last_rediscover.elapsed() >= Duration::from_secs(15) {
                    roots = discover_roots(&extra_roots);
                    last_rediscover = Instant::now();
                }

                let batch = scan_roots(&roots, &file_states);
                let has_changes =
                    batch.stats.new_events > 0 || !batch.conv_metas.is_empty() || manual;

                if store.apply_batch(&batch).is_ok() {
                    for fr in &batch.file_results {
                        file_states.insert(fr.new_state.path.clone(), fr.new_state.clone());
                    }
                    for s in &batch.summary_db_states {
                        file_states.insert(s.path.clone(), s.clone());
                    }
                    dataset.apply_batch(&batch);
                }

                let msg = if has_changes {
                    BgMsg::DatasetUpdated {
                        dataset: dataset.clone(),
                        roots: roots.clone(),
                        stats: batch.stats,
                    }
                } else {
                    BgMsg::ScanHeartbeat {
                        roots: roots.clone(),
                        stats: batch.stats,
                    }
                };
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
    }

    // Decoupled background quota fetcher
    let (quota_trig_tx, quota_trig_rx) = mpsc::channel::<()>();
    if cfg.fetch_quota {
        let tx = tx.clone();
        thread::spawn(move || {
            loop {
                let res = match fetch_quota_blocking() {
                    Ok(snap) => QuotaState::Ready(snap),
                    Err(err) => QuotaState::Error(err),
                };
                if tx.send(BgMsg::QuotaUpdated(res)).is_err() {
                    break;
                }
                match quota_trig_rx.recv_timeout(Duration::from_secs(180)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        });
    }

    let mut app = App::new(
        initial_dataset,
        initial_roots,
        initial_scan,
        cfg.initial_range,
        cfg.initial_source,
        cfg.fetch_quota,
        cfg.show_cost,
    );

    let result = run_event_loop(
        &mut terminal,
        &mut app,
        &rx,
        &scan_trig_tx,
        &quota_trig_tx,
        cfg.fetch_quota,
    );

    let _ = disable_raw_mode();
    let _ = disable_mouse_clicks(terminal.backend_mut());
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    result
}

fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    rx: &mpsc::Receiver<BgMsg>,
    scan_trig_tx: &mpsc::Sender<bool>,
    quota_trig_tx: &mpsc::Sender<()>,
    quota_enabled: bool,
) -> io::Result<()> {
    let mut dirty = true;

    loop {
        while let Ok(msg) = rx.try_recv() {
            match msg {
                BgMsg::DatasetUpdated {
                    dataset,
                    roots,
                    stats,
                } => {
                    if stats.new_events > 0 {
                        app.last_new_data_at = Some(Instant::now());
                    }
                    app.dataset = dataset;
                    app.roots = roots;
                    app.last_scan = stats;
                    app.recompute();
                    dirty = true;
                }
                BgMsg::ScanHeartbeat { roots, stats } => {
                    app.roots = roots;
                    app.last_scan = stats;
                    dirty = true;
                }
                BgMsg::QuotaUpdated(q) => {
                    app.quota = q;
                    dirty = true;
                }
            }
        }

        if let Some((_, at)) = &app.status_toast
            && at.elapsed() >= Duration::from_secs(3)
        {
            app.status_toast = None;
            dirty = true;
        }

        if dirty {
            terminal.draw(|f| render_ui(f, app))?;
            dirty = false;
        }

        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    if handle_key(app, key, scan_trig_tx, quota_trig_tx, quota_enabled) {
                        return Ok(());
                    }
                    dirty = true;
                }
                Event::Mouse(mouse) => {
                    if handle_mouse(app, mouse, scan_trig_tx, quota_trig_tx, quota_enabled) {
                        dirty = true;
                    }
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }
    }
}

fn handle_key(
    app: &mut App,
    key: KeyEvent,
    scan_trig_tx: &mpsc::Sender<bool>,
    quota_trig_tx: &mpsc::Sender<()>,
    quota_enabled: bool,
) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return true;
    }

    // Ignore Ctrl/Alt-modified keys so stray escape sequences (e.g. ESC ] parsed as Alt+])
    // can never trigger single-character navigation or range shortcuts.
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return false;
    }

    if app.show_help {
        match key.code {
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') | KeyCode::Enter => {
                app.show_help = false;
            }
            _ => {}
        }
        return false;
    }

    match key.code {
        KeyCode::Char('q') => return true,
        KeyCode::Char('?') => app.show_help = true,
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => app.tab = app.tab.next(),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => app.tab = app.tab.prev(),
        KeyCode::Char('1') => {
            app.range = TimeRange::Today;
            app.recompute();
        }
        KeyCode::Char('2') => {
            app.range = TimeRange::Last24h;
            app.recompute();
        }
        KeyCode::Char('3') => {
            app.range = TimeRange::Last7d;
            app.recompute();
        }
        KeyCode::Char('4') => {
            app.range = TimeRange::Last30d;
            app.recompute();
        }
        KeyCode::Char('5') => {
            app.range = TimeRange::All;
            app.recompute();
        }
        KeyCode::Char('[') => {
            app.range = app.range.prev();
            app.recompute();
        }
        KeyCode::Char(']') => {
            app.range = app.range.next();
            app.recompute();
        }
        KeyCode::Char('s') => app.cycle_source(),
        KeyCode::Char('c') => app.toggle_cost(),
        KeyCode::Char('o') => {
            app.sort_by = app.sort_by.next(app.show_cost);
            app.recompute();
        }
        KeyCode::Char('r') => {
            let _ = scan_trig_tx.send(true);
            app.toast("Refreshing local transcripts...");
        }
        KeyCode::Char('u') => {
            if quota_enabled {
                app.quota = QuotaState::Loading;
                let _ = quota_trig_tx.send(());
                app.toast("Fetching agy account quota...");
            }
        }
        KeyCode::Down | KeyCode::Char('j') => app.move_selection(1),
        KeyCode::Up | KeyCode::Char('k') => app.move_selection(-1),
        KeyCode::PageDown => app.move_selection(12),
        KeyCode::PageUp => app.move_selection(-12),
        KeyCode::Home => app.select_first(),
        KeyCode::End => app.select_last(),
        _ => {}
    }

    false
}

/// Returns `true` if UI state changed and needs redraw (ignores plain mouse moves).
fn handle_mouse(
    app: &mut App,
    mouse: MouseEvent,
    scan_trig_tx: &mpsc::Sender<bool>,
    quota_trig_tx: &mpsc::Sender<()>,
    quota_enabled: bool,
) -> bool {
    let pos = Position::new(mouse.column, mouse.row);

    match mouse.kind {
        MouseEventKind::ScrollDown => {
            if matches!(app.tab, ActiveTab::Models | ActiveTab::Projects) && !app.show_help {
                app.move_selection(3);
                return true;
            }
            return false;
        }
        MouseEventKind::ScrollUp => {
            if matches!(app.tab, ActiveTab::Models | ActiveTab::Projects) && !app.show_help {
                app.move_selection(-3);
                return true;
            }
            return false;
        }
        MouseEventKind::Down(MouseButton::Right) => {
            if app.show_help {
                app.show_help = false;
                return true;
            }
            if app.hits.source_pill.is_some_and(|r| r.contains(pos))
                && app.source_filter.is_some()
            {
                app.source_filter = None;
                app.recompute();
                return true;
            }
            return false;
        }
        MouseEventKind::Down(MouseButton::Left) => {}
        _ => return false,
    }

    if app.show_help {
        app.show_help = false;
        return true;
    }

    // 1. Header range pills
    for &(rect, range) in &app.hits.ranges {
        if rect.contains(pos) {
            if app.range != range {
                app.range = range;
                app.recompute();
                return true;
            }
            return false;
        }
    }

    // 2. Header source filter pill
    if app.hits.source_pill.is_some_and(|r| r.contains(pos)) {
        app.cycle_source();
        return true;
    }

    // 3. Header LIVE badge -> manual scan
    if app.hits.live_badge.is_some_and(|r| r.contains(pos)) {
        let _ = scan_trig_tx.send(true);
        app.toast("Refreshing local transcripts...");
        return true;
    }

    // 4. Quota strip -> manual quota refresh
    if app.hits.quota_strip.is_some_and(|r| r.contains(pos)) && quota_enabled {
        app.quota = QuotaState::Loading;
        let _ = quota_trig_tx.send(());
        app.toast("Fetching agy account quota...");
        return true;
    }

    // 5. Tab bar tabs
    for &(rect, tab) in &app.hits.tabs {
        if rect.contains(pos) {
            if app.tab != tab {
                app.tab = tab;
                return true;
            }
            return false;
        }
    }

    // 6. Tab bar Cost toggle / Sort pills
    if app.hits.cost_pill.is_some_and(|r| r.contains(pos)) {
        app.toggle_cost();
        return true;
    }
    if app.hits.sort_pill.is_some_and(|r| r.contains(pos)) {
        app.sort_by = app.sort_by.next(app.show_cost);
        app.recompute();
        return true;
    }

    // 7. Footer ?:Help
    if app.hits.footer_help.is_some_and(|r| r.contains(pos)) {
        app.show_help = true;
        return true;
    }

    // 8. Overview: click a Source row to toggle filtering that source
    // (Deliberately do NOT bind whole chart/panel clicks so window-focus clicks never misfire)
    if app.tab == ActiveTab::Overview {
        for (rect, src) in &app.hits.overview_source_rows {
            if rect.contains(pos) {
                let next = if app.source_filter.as_deref() == Some(src.as_str()) {
                    None
                } else {
                    Some(src.clone())
                };
                app.source_filter = next;
                app.recompute();
                return true;
            }
        }
    }

    // 9. Table row click selection (Models / Projects)
    if let Some(rows_area) = app.hits.active_table_rows
        && rows_area.contains(pos)
    {
        let rel_row = (pos.y - rows_area.y) as usize;
        match app.tab {
            ActiveTab::Models => {
                let idx = app.models_state.offset() + rel_row;
                if idx < app.report.by_model.len() {
                    app.models_state.select(Some(idx));
                    return true;
                }
            }
            ActiveTab::Projects => {
                let idx = app.projects_state.offset() + rel_row;
                if idx < app.report.by_project.len() {
                    app.projects_state.select(Some(idx));
                    return true;
                }
            }
            ActiveTab::Overview => {}
        }
    }

    false
}

fn render_ui(f: &mut Frame, app: &mut App) {
    app.hits.clear();
    let area = f.area();
    let show_quota = !matches!(app.quota, QuotaState::Disabled) && area.height >= 20;
    let quota_spaced = area.height >= 24;
    let quota_height = if !show_quota {
        0
    } else {
        match &app.quota {
            QuotaState::Ready(snap) => {
                let n = snap.groups.len().clamp(1, 4) as u16;
                let inner_rows = if quota_spaced && n > 1 {
                    n * 2 - 1
                } else {
                    n
                };
                inner_rows + 2
            }
            // Reserve steady height (2 groups + spacer + borders) so layout never jumps once quota arrives
            QuotaState::Loading => if quota_spaced { 5 } else { 4 },
            QuotaState::Error(_) => 3,
            QuotaState::Disabled => 0,
        }
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(quota_height),
            Constraint::Length(4),
            Constraint::Length(1),
            Constraint::Min(8),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(f, chunks[0], app);
    if show_quota {
        app.hits.quota_strip = Some(chunks[1]);
        render_quota_strip(f, chunks[1], &app.quota);
    }
    render_kpi_cards(f, chunks[2], app);
    render_tab_bar(f, chunks[3], app);

    match app.tab {
        ActiveTab::Overview => render_overview(f, chunks[4], app),
        ActiveTab::Models => render_models_tab(f, chunks[4], app),
        ActiveTab::Projects => render_projects_tab(f, chunks[4], app),
    }

    render_footer(f, chunks[5], app);

    if app.show_help {
        render_help_modal(f, area, &app.roots, &app.last_scan);
    }
}

fn render_header(f: &mut Frame, area: Rect, app: &mut App) {
    let recent_pulse = app
        .last_new_data_at
        .map(|t| t.elapsed() < Duration::from_secs(3))
        .unwrap_or(false);

    let brand = " ⚡ agystat ";
    let live_txt = if recent_pulse { "● LIVE+" } else { "● LIVE" };
    let left_spans = vec![
        Span::styled(
            brand,
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            live_txt,
            Style::default()
                .fg(if recent_pulse {
                    Color::LightGreen
                } else {
                    Color::Green
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  {:.1}ms · {} roots",
                app.last_scan.elapsed_ms, app.last_scan.roots_discovered
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ];

    let mut right_spans: Vec<Span> = Vec::new();
    let mut range_meta: Vec<(TimeRange, u16)> = Vec::with_capacity(5);
    let mut right_total_w: u16 = 0;

    for (idx, &r) in [
        TimeRange::Today,
        TimeRange::Last24h,
        TimeRange::Last7d,
        TimeRange::Last30d,
        TimeRange::All,
    ]
    .iter()
    .enumerate()
    {
        let active = r == app.range;
        let label = format!(" [{}]{} ", idx + 1, r.label());
        let w = label.width() as u16;
        range_meta.push((r, w));
        right_total_w = right_total_w.saturating_add(w);
        if active {
            right_spans.push(Span::styled(
                label,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            right_spans.push(Span::styled(label, Style::default().fg(Color::Gray)));
        }
    }

    let src_label = format!(" Src:{} ", app.source_filter.as_deref().unwrap_or("All"));
    let src_w = src_label.width() as u16;
    right_spans.push(Span::raw(" "));
    right_spans.push(Span::styled(
        src_label,
        Style::default()
            .fg(Color::Black)
            .bg(if app.source_filter.is_some() {
                Color::Yellow
            } else {
                Color::DarkGray
            })
            .add_modifier(Modifier::BOLD),
    ));
    right_total_w = right_total_w.saturating_add(1 + src_w);

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(24),
            Constraint::Length(right_total_w.max(52)),
        ])
        .split(area);

    // Record exact hit-boxes for LIVE badge, range pills, and source pill
    let live_x = split[0].x + brand.width() as u16 + 1;
    let live_w = live_txt.width() as u16;
    app.hits.live_badge = Some(Rect::new(live_x, split[0].y, live_w, 1));

    let mut cur_x = split[1]
        .x
        .saturating_add(split[1].width.saturating_sub(right_total_w));
    for (r, w) in range_meta {
        app.hits
            .ranges
            .push((Rect::new(cur_x, split[1].y, w, 1), r));
        cur_x = cur_x.saturating_add(w);
    }
    cur_x = cur_x.saturating_add(1);
    app.hits.source_pill = Some(Rect::new(cur_x, split[1].y, src_w, 1));

    f.render_widget(Paragraph::new(Line::from(left_spans)), split[0]);
    f.render_widget(
        Paragraph::new(Line::from(right_spans)).alignment(Alignment::Right),
        split[1],
    );
}

fn render_quota_strip(f: &mut Frame, area: Rect, quota: &QuotaState) {
    let title = match quota {
        QuotaState::Ready(snap) => format!(
            " Account Quota (agy usage · @{} · {:.1}s) ",
            snap.fetched_at,
            snap.elapsed_ms / 1000.0
        ),
        QuotaState::Loading => {
            " Account Quota (fetching `agy usage --json` in background...) ".to_string()
        }
        QuotaState::Error(_) => " Account Quota (unavailable · press `u` to retry) ".to_string(),
        QuotaState::Disabled => return,
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(title, Style::default().fg(Color::DarkGray)));

    let inner = block.inner(area);
    f.render_widget(block, area);

    match quota {
        QuotaState::Loading => {
            f.render_widget(
                Paragraph::new(Span::styled(
                    " ⏳ Loading account 5h / weekly quota limits (local token stats are already live)...",
                    Style::default().fg(Color::Yellow),
                )),
                inner,
            );
        }
        QuotaState::Error(err) => {
            f.render_widget(
                Paragraph::new(Span::styled(
                    format!(" ⚠ {err}"),
                    Style::default().fg(Color::Red),
                )),
                inner,
            );
        }
        QuotaState::Ready(snap) => render_quota_groups(f, inner, snap),
        QuotaState::Disabled => {}
    }
}

fn render_quota_groups(f: &mut Frame, area: Rect, snap: &QuotaSnapshot) {
    if snap.groups.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                " No quota groups reported",
                Style::default().fg(Color::DarkGray),
            )),
            area,
        );
        return;
    }

    let n = snap.groups.len().min(4);
    let spaced = n > 1 && (area.height as usize) >= n * 2 - 1;
    let max_fit = if spaced {
        n
    } else {
        n.min(area.height as usize)
    };
    if max_fit == 0 {
        return;
    }

    let mut row_constraints: Vec<Constraint> = Vec::with_capacity(if spaced { max_fit * 2 - 1 } else { max_fit });
    for i in 0..max_fit {
        if spaced && i > 0 {
            row_constraints.push(Constraint::Length(1)); // breathing spacer row
        }
        row_constraints.push(Constraint::Length(1));
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(row_constraints)
        .split(area);

    let label_col_w: u16 = 13;

    for (i, group) in snap.groups.iter().take(max_fit).enumerate() {
        let row_area = rows[if spaced { i * 2 } else { i }];
        let short_name = if group.name.contains("Gemini") {
            "Gemini"
        } else if group.name.contains("Claude") {
            "Claude/GPT"
        } else {
            &group.name
        };

        let row_split = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(label_col_w), Constraint::Min(10)])
            .split(row_area);

        let name_color = if short_name == "Gemini" {
            Color::Cyan
        } else {
            Color::Magenta
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!("{:<11}", truncate_display(short_name, 11)),
                    Style::default()
                        .fg(name_color)
                        .add_modifier(Modifier::BOLD),
                ),
            ])),
            row_split[0],
        );

        let mut buckets = group.buckets.clone();
        buckets.sort_by_key(|b| if b.window == "5h" { 0 } else { 1 });

        if buckets.is_empty() {
            continue;
        }

        let bcount = buckets.len();
        let b_constraints: Vec<Constraint> = (0..bcount)
            .map(|_| Constraint::Ratio(1, bcount as u32))
            .collect();
        let b_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(b_constraints)
            .split(row_split[1]);

        for (bi, b) in buckets.iter().enumerate() {
            let pct = (b.remaining_fraction * 100.0).clamp(0.0, 100.0);
            let color = if pct >= 50.0 {
                Color::Green
            } else if pct >= 20.0 {
                Color::Yellow
            } else {
                Color::Red
            };
            let wlabel = if b.window == "5h" { "5h    " } else { "Weekly" };
            let reset = fmt_reset_countdown(&b.reset_time);
            let reset_txt = if !reset.is_empty() {
                format!(" ({reset})")
            } else if b.remaining_fraction >= 0.9995 {
                " (full)".to_string()
            } else {
                String::new()
            };
            let sep_txt = if bi > 0 { "│ " } else { "" };

            // Dynamically fill available column width with the progress bar
            let fixed_w = sep_txt.width()
                + wlabel.len()
                + 1 // space after label
                + 5 // " 100%"
                + reset_txt.len()
                + 2; // right padding
            let bar_w = (b_cols[bi].width as usize).saturating_sub(fixed_w).clamp(6, 36);
            let frac = (pct / 100.0).clamp(0.0, 1.0);
            let filled = (frac * bar_w as f64).round() as usize;
            let empty = bar_w.saturating_sub(filled);

            let mut spans = Vec::with_capacity(7);
            if !sep_txt.is_empty() {
                spans.push(Span::styled(sep_txt, Style::default().fg(Color::DarkGray)));
            }
            spans.push(Span::styled(
                format!("{wlabel} "),
                Style::default().fg(Color::DarkGray),
            ));
            if filled > 0 {
                spans.push(Span::styled(
                    "█".repeat(filled),
                    Style::default().fg(color),
                ));
            }
            if empty > 0 {
                spans.push(Span::styled(
                    "░".repeat(empty),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            spans.push(Span::styled(
                format!(" {:>3.0}%", pct),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
            if !reset_txt.is_empty() {
                spans.push(Span::styled(reset_txt, Style::default().fg(Color::DarkGray)));
            }

            f.render_widget(Paragraph::new(Line::from(spans)), b_cols[bi]);
        }
    }
}

fn render_kpi_cards(f: &mut Frame, area: Rect, app: &App) {
    let t = &app.report.totals;
    let avg_total = if t.calls > 0 {
        t.total_tokens() / t.calls
    } else {
        0
    };
    let avg_uncached = if t.calls > 0 {
        t.input_tokens / t.calls
    } else {
        0
    };
    let avg_output = if t.calls > 0 {
        t.output_tokens / t.calls
    } else {
        0
    };
    let hit = t.cache_hit_pct();
    let hit_color = if hit >= 70.0 {
        Color::Green
    } else if hit >= 40.0 {
        Color::Yellow
    } else {
        Color::Gray
    };

    if app.show_cost {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Ratio(1, 5),
                Constraint::Ratio(1, 5),
                Constraint::Ratio(1, 5),
                Constraint::Ratio(1, 5),
                Constraint::Ratio(1, 5),
            ])
            .split(area);

        let cost_sub = if cols[0].width >= 27 {
            format!(
                "in {} · cr {} · out {}",
                fmt_usd_compact(t.cost_input_usd),
                fmt_usd_compact(t.cost_cache_usd),
                fmt_usd_compact(t.cost_output_usd),
            )
        } else {
            format!(
                "in {} · out {}",
                fmt_usd_compact(t.cost_input_usd),
                fmt_usd_compact(t.cost_output_usd),
            )
        };
        let cost_title = if cols[0].width >= 19 {
            "Est. Cost (USD)"
        } else {
            "Est. Cost $"
        };
        let uncached_title = if cols[2].width >= 18 {
            "Uncached Input"
        } else {
            "Uncached In"
        };
        let output_title = if cols[4].width >= 17 {
            "Output Tokens"
        } else {
            "Output"
        };

        render_kpi_card(
            f,
            cols[0],
            cost_title,
            fmt_usd(t.cost_usd),
            Color::LightGreen,
            cost_sub,
            Color::Gray,
        );
        render_kpi_card(
            f,
            cols[1],
            "Total Tokens",
            fmt_tokens(t.total_tokens()),
            Color::Cyan,
            format!("{} calls · avg {}", fmt_comma(t.calls), fmt_tokens(avg_total)),
            Color::Gray,
        );
        render_kpi_card(
            f,
            cols[2],
            uncached_title,
            fmt_tokens(t.input_tokens),
            Color::Yellow,
            format!(
                "avg {}/call · {}",
                fmt_tokens(avg_uncached),
                fmt_usd_compact(t.cost_input_usd)
            ),
            Color::Gray,
        );
        render_kpi_card(
            f,
            cols[3],
            "Cache Read",
            fmt_tokens(t.cache_read_tokens),
            Color::Green,
            format!(
                "{:.1}% hit · saved {}",
                hit,
                fmt_usd_compact(t.cache_saved_usd)
            ),
            hit_color,
        );
        render_kpi_card(
            f,
            cols[4],
            output_title,
            fmt_tokens(t.output_tokens),
            Color::Magenta,
            format!("avg {} · {} cmp", fmt_tokens(avg_output), t.compactions),
            Color::Gray,
        );
    } else {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Ratio(1, 4),
                Constraint::Ratio(1, 4),
                Constraint::Ratio(1, 4),
                Constraint::Ratio(1, 4),
            ])
            .split(area);

        render_kpi_card(
            f,
            cols[0],
            "Total Tokens",
            fmt_tokens(t.total_tokens()),
            Color::Cyan,
            format!("{} calls · avg {}/call", fmt_comma(t.calls), fmt_tokens(avg_total)),
            Color::Gray,
        );
        render_kpi_card(
            f,
            cols[1],
            "Uncached Input",
            fmt_tokens(t.input_tokens),
            Color::Yellow,
            format!(
                "avg {}/call · non-cache {}",
                fmt_tokens(avg_uncached),
                fmt_tokens(t.non_cached_tokens())
            ),
            Color::Gray,
        );
        render_kpi_card(
            f,
            cols[2],
            "Cache Read",
            fmt_tokens(t.cache_read_tokens),
            Color::Green,
            format!("Cache Hit: {:.1}%", hit),
            hit_color,
        );
        render_kpi_card(
            f,
            cols[3],
            "Output Tokens",
            fmt_tokens(t.output_tokens),
            Color::Magenta,
            format!(
                "avg {}/call · {} compactions",
                fmt_tokens(avg_output),
                t.compactions
            ),
            Color::Gray,
        );
    }
}

fn render_kpi_card(
    f: &mut Frame,
    area: Rect,
    title: &str,
    big_val: String,
    val_color: Color,
    sub: String,
    sub_color: Color,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            format!(" {title} "),
            Style::default().fg(Color::Gray),
        ));
    let text = vec![
        Line::from(Span::styled(
            format!(" {big_val}"),
            Style::default().fg(val_color).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(format!(" {sub}"), Style::default().fg(sub_color))),
    ];
    f.render_widget(Paragraph::new(text).block(block), area);
}

fn render_tab_bar(f: &mut Frame, area: Rect, app: &mut App) {
    let mut left_spans = vec![Span::raw(" ")];
    let mut tab_meta: Vec<(ActiveTab, u16, u16)> = Vec::with_capacity(3);
    let mut left_x: u16 = 1;

    for (i, &tab) in ActiveTab::ALL.iter().enumerate() {
        if i > 0 {
            let sep = " │ ";
            left_x = left_x.saturating_add(sep.width() as u16);
            left_spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
        }
        let active = tab == app.tab;
        let label = match tab {
            ActiveTab::Overview => format!(" {} ", tab.title()),
            ActiveTab::Models => format!(" {} ({}) ", tab.title(), app.report.by_model.len()),
            ActiveTab::Projects => format!(" {} ({}) ", tab.title(), app.report.by_project.len()),
        };
        let w = label.width() as u16;
        tab_meta.push((tab, left_x, w));
        left_x = left_x.saturating_add(w);

        if active {
            left_spans.push(Span::styled(
                label,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            left_spans.push(Span::styled(label, Style::default().fg(Color::Gray)));
        }
    }

    let cost_state_txt = if app.show_cost { "On" } else { "Off" };
    let cost_part = format!("Cost: {cost_state_txt} [c]");
    let gap_part = "   ";
    let sort_part = format!("Sort: {} [o] ", app.sort_by.label());
    let cost_w = cost_part.width() as u16;
    let gap_w = gap_part.width() as u16;
    let sort_w = sort_part.width() as u16;
    let right_total_w = cost_w + gap_w + sort_w;

    let right = Line::from(vec![
        Span::styled("Cost: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            cost_state_txt,
            Style::default()
                .fg(if app.show_cost {
                    Color::LightGreen
                } else {
                    Color::DarkGray
                })
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" [c]   Sort: ", Style::default().fg(Color::DarkGray)),
        Span::styled(app.sort_by.label(), Style::default().fg(Color::Yellow)),
        Span::styled(" [o] ", Style::default().fg(Color::DarkGray)),
    ]);

    let split = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(32),
            Constraint::Length(right_total_w.max(36)),
        ])
        .split(area);

    for (tab, rel_x, w) in tab_meta {
        app.hits
            .tabs
            .push((Rect::new(split[0].x + rel_x, split[0].y, w, 1), tab));
    }

    let rx = split[1]
        .x
        .saturating_add(split[1].width.saturating_sub(right_total_w));
    app.hits.cost_pill = Some(Rect::new(rx, split[1].y, cost_w, 1));
    app.hits.sort_pill = Some(Rect::new(rx + cost_w + gap_w, split[1].y, sort_w, 1));

    f.render_widget(Paragraph::new(Line::from(left_spans)), split[0]);
    f.render_widget(Paragraph::new(right).alignment(Alignment::Right), split[1]);
}

fn render_overview(f: &mut Frame, area: Rect, app: &mut App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(44), Constraint::Percentage(56)])
        .split(area);

    render_trend_chart(f, rows[0], app);

    let bottom_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(rows[1]);

    render_overview_models(f, bottom_cols[0], app);

    let right_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(44), Constraint::Percentage(56)])
        .split(bottom_cols[1]);

    // Register each visible row of By Source (App) so clicking toggles source filter
    let src_data_y = right_rows[0].y + 2; // top border (1) + header row (1)
    let src_max_y = right_rows[0].y + right_rows[0].height.saturating_sub(1);
    for (i, s) in app.report.by_source.iter().enumerate() {
        let y = src_data_y + i as u16;
        if y < src_max_y {
            app.hits.overview_source_rows.push((
                Rect::new(
                    right_rows[0].x + 1,
                    y,
                    right_rows[0].width.saturating_sub(2),
                    1,
                ),
                s.source.clone(),
            ));
        }
    }
    render_overview_sources(f, right_rows[0], app);
    render_overview_projects(f, right_rows[1], app);
}

fn render_trend_chart(f: &mut Frame, area: Rect, app: &App) {
    let max_val = app
        .report
        .trend
        .iter()
        .map(|b| b.totals.total_tokens())
        .max()
        .unwrap_or(0);

    let unit_label = if matches!(app.range, TimeRange::Today | TimeRange::Last24h) {
        "Hourly"
    } else {
        "Daily"
    };
    let title = format!(
        " {} Activity · Total Tokens (Peak: {}) ",
        unit_label,
        fmt_tokens(max_val)
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            title,
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ));

    if app.report.trend.is_empty() || max_val == 0 {
        f.render_widget(
            Paragraph::new(" No token activity in this time range.")
                .style(Style::default().fg(Color::DarkGray))
                .block(block),
            area,
        );
        return;
    }

    let inner_width = area.width.saturating_sub(2) as usize;
    let total_buckets = app.report.trend.len();
    let (bar_width, bar_gap, max_visible) = if inner_width >= total_buckets * 7 {
        (5u16, 2u16, total_buckets)
    } else if inner_width >= total_buckets * 5 {
        (4u16, 1u16, total_buckets)
    } else if inner_width >= total_buckets * 4 {
        (3u16, 1u16, total_buckets)
    } else {
        let vis = (inner_width / 4).max(1);
        (3u16, 1u16, vis)
    };

    let start = total_buckets.saturating_sub(max_visible);
    let visible = &app.report.trend[start..];

    let bars: Vec<Bar> = visible
        .iter()
        .map(|b| {
            let v = b.totals.total_tokens();
            let txt = if v == 0 {
                String::new()
            } else {
                fmt_compact_bar_tokens(v)
            };
            Bar::default()
                .value(v)
                .label(Line::from(b.label.as_str()))
                .text_value(txt)
                .style(Style::default().fg(Color::Cyan))
                .value_style(
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )
        })
        .collect();

    let chart = BarChart::default()
        .block(block)
        .data(BarGroup::default().bars(&bars))
        .bar_width(bar_width)
        .bar_gap(bar_gap)
        .max(max_val.max(1));

    f.render_widget(chart, area);
}

fn render_overview_models(f: &mut Frame, area: Rect, app: &App) {
    let grand = app.report.totals.total_tokens().max(1) as f64;
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let (header, widths): (Row, Vec<Constraint>) = if app.show_cost {
        (
            Row::new(["Model", "Calls", "Uncached", "Cache", "Output", "Cost", "Share"])
                .style(header_style),
            vec![
                Constraint::Min(18),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(12),
            ],
        )
    } else {
        (
            Row::new(["Model", "Calls", "Uncached", "Cache", "Output", "Hit%", "Share"])
                .style(header_style),
            vec![
                Constraint::Min(18),
                Constraint::Length(6),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(8),
                Constraint::Length(5),
                Constraint::Length(13),
            ],
        )
    };

    let rows: Vec<Row> = app
        .report
        .by_model
        .iter()
        .map(|m| {
            let frac = (m.totals.total_tokens() as f64 / grand).clamp(0.0, 1.0);
            let color = model_color(&m.model);
            let col6 = if app.show_cost {
                let cost_txt = if m.rate.is_some() {
                    fmt_usd(m.totals.cost_usd)
                } else {
                    "-".to_string()
                };
                Cell::from(Span::styled(cost_txt, Style::default().fg(Color::LightGreen)))
            } else {
                Cell::from(format!("{:.0}%", m.totals.cache_hit_pct()))
            };
            let bar_w = if app.show_cost { 5 } else { 6 };
            Row::new([
                Cell::from(Span::styled(
                    truncate_display(&m.model, 24),
                    Style::default().fg(color),
                )),
                Cell::from(fmt_comma(m.totals.calls)),
                Cell::from(fmt_tokens(m.totals.input_tokens)),
                Cell::from(fmt_tokens(m.totals.cache_read_tokens)),
                Cell::from(fmt_tokens(m.totals.output_tokens)),
                col6,
                Cell::from(format!("{} {:>4.1}%", mini_bar(frac, bar_w), frac * 100.0)),
            ])
        })
        .collect();

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " By Model ",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )),
    );

    f.render_widget(table, area);
}

fn render_overview_sources(f: &mut Frame, area: Rect, app: &App) {
    let grand = app.report.totals.total_tokens().max(1) as f64;
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let (header, widths): (Row, Vec<Constraint>) = if app.show_cost {
        (
            Row::new(["Source", "Calls", "Total", "Cost", "Share"]).style(header_style),
            vec![
                Constraint::Min(11),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(12),
            ],
        )
    } else {
        (
            Row::new(["Source", "Calls", "Uncached", "Total", "Share"]).style(header_style),
            vec![
                Constraint::Min(11),
                Constraint::Length(6),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(13),
            ],
        )
    };

    let rows: Vec<Row> = app
        .report
        .by_source
        .iter()
        .map(|s| {
            let frac = (s.totals.total_tokens() as f64 / grand).clamp(0.0, 1.0);
            if app.show_cost {
                Row::new([
                    Cell::from(Span::styled(
                        s.source.clone(),
                        Style::default()
                            .fg(source_color(&s.source))
                            .add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(fmt_comma(s.totals.calls)),
                    Cell::from(fmt_tokens(s.totals.total_tokens())),
                    Cell::from(Span::styled(
                        fmt_usd(s.totals.cost_usd),
                        Style::default().fg(Color::LightGreen),
                    )),
                    Cell::from(format!("{} {:>4.1}%", mini_bar(frac, 5), frac * 100.0)),
                ])
            } else {
                Row::new([
                    Cell::from(Span::styled(
                        s.source.clone(),
                        Style::default()
                            .fg(source_color(&s.source))
                            .add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(fmt_comma(s.totals.calls)),
                    Cell::from(fmt_tokens(s.totals.input_tokens)),
                    Cell::from(fmt_tokens(s.totals.total_tokens())),
                    Cell::from(format!("{} {:>4.1}%", mini_bar(frac, 6), frac * 100.0)),
                ])
            }
        })
        .collect();

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " By Source (App) ",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )),
    );

    f.render_widget(table, area);
}

fn render_overview_projects(f: &mut Frame, area: Rect, app: &App) {
    let grand = app.report.totals.total_tokens().max(1) as f64;
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let (header, widths): (Row, Vec<Constraint>) = if app.show_cost {
        (
            Row::new(["Project", "Calls", "Total", "Cost", "Share"]).style(header_style),
            vec![
                Constraint::Min(12),
                Constraint::Length(6),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Length(12),
            ],
        )
    } else {
        (
            Row::new(["Project", "Calls", "Uncached", "Total", "Share"]).style(header_style),
            vec![
                Constraint::Min(12),
                Constraint::Length(6),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(13),
            ],
        )
    };

    let rows: Vec<Row> = app
        .report
        .by_project
        .iter()
        .map(|p| {
            let frac = (p.totals.total_tokens() as f64 / grand).clamp(0.0, 1.0);
            if app.show_cost {
                Row::new([
                    Cell::from(truncate_display(&p.project, 20)),
                    Cell::from(fmt_comma(p.totals.calls)),
                    Cell::from(fmt_tokens(p.totals.total_tokens())),
                    Cell::from(Span::styled(
                        fmt_usd(p.totals.cost_usd),
                        Style::default().fg(Color::LightGreen),
                    )),
                    Cell::from(format!("{} {:>4.1}%", mini_bar(frac, 5), frac * 100.0)),
                ])
            } else {
                Row::new([
                    Cell::from(truncate_display(&p.project, 20)),
                    Cell::from(fmt_comma(p.totals.calls)),
                    Cell::from(fmt_tokens(p.totals.input_tokens)),
                    Cell::from(fmt_tokens(p.totals.total_tokens())),
                    Cell::from(format!("{} {:>4.1}%", mini_bar(frac, 6), frac * 100.0)),
                ])
            }
        })
        .collect();

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " Top Projects ",
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )),
    );

    f.render_widget(table, area);
}

fn render_models_tab(f: &mut Frame, area: Rect, app: &mut App) {
    let grand = app.report.totals.total_tokens().max(1) as f64;
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let (header, widths, rows): (Row, Vec<Constraint>, Vec<Row>) = if app.show_cost {
        let header = Row::new([
            "Model",
            "Calls",
            "Uncached",
            "Cache",
            "Output",
            "Total",
            "Hit%",
            "$/1M (I/C/O)",
            "Cost",
            "Share",
        ])
        .style(header_style);
        let widths = vec![
            Constraint::Min(22),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(9),
            Constraint::Length(5),
            Constraint::Length(13),
            Constraint::Length(9),
            Constraint::Length(16),
        ];
        let rows = app
            .report
            .by_model
            .iter()
            .map(|m| {
                let frac = (m.totals.total_tokens() as f64 / grand).clamp(0.0, 1.0);
                let rate_str = m
                    .rate
                    .map(|r| r.short_label())
                    .unwrap_or_else(|| "unpriced".to_string());
                let cost_str = if m.rate.is_some() {
                    fmt_usd(m.totals.cost_usd)
                } else {
                    "-".to_string()
                };
                Row::new([
                    Cell::from(Span::styled(
                        m.model.clone(),
                        Style::default()
                            .fg(model_color(&m.model))
                            .add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(fmt_comma(m.totals.calls)),
                    Cell::from(fmt_tokens(m.totals.input_tokens)),
                    Cell::from(fmt_tokens(m.totals.cache_read_tokens)),
                    Cell::from(fmt_tokens(m.totals.output_tokens)),
                    Cell::from(fmt_tokens(m.totals.total_tokens())),
                    Cell::from(format!("{:.0}%", m.totals.cache_hit_pct())),
                    Cell::from(Span::styled(rate_str, Style::default().fg(Color::DarkGray))),
                    Cell::from(Span::styled(
                        cost_str,
                        Style::default()
                            .fg(Color::LightGreen)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(format!("{} {:>5.1}%", mini_bar(frac, 8), frac * 100.0)),
                ])
            })
            .collect();
        (header, widths, rows)
    } else {
        let header = Row::new([
            "Model",
            "Calls",
            "Compact",
            "Uncached In",
            "Cache Read",
            "Output",
            "Total",
            "Avg/Call",
            "Cache%",
            "Share",
        ])
        .style(header_style);
        let widths = vec![
            Constraint::Min(24),
            Constraint::Length(7),
            Constraint::Length(8),
            Constraint::Length(12),
            Constraint::Length(11),
            Constraint::Length(9),
            Constraint::Length(10),
            Constraint::Length(9),
            Constraint::Length(7),
            Constraint::Length(18),
        ];
        let rows = app
            .report
            .by_model
            .iter()
            .map(|m| {
                let frac = (m.totals.total_tokens() as f64 / grand).clamp(0.0, 1.0);
                let avg = if m.totals.calls > 0 {
                    m.totals.total_tokens() / m.totals.calls
                } else {
                    0
                };
                Row::new([
                    Cell::from(Span::styled(
                        m.model.clone(),
                        Style::default()
                            .fg(model_color(&m.model))
                            .add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(fmt_comma(m.totals.calls)),
                    Cell::from(m.totals.compactions.to_string()),
                    Cell::from(fmt_tokens(m.totals.input_tokens)),
                    Cell::from(fmt_tokens(m.totals.cache_read_tokens)),
                    Cell::from(fmt_tokens(m.totals.output_tokens)),
                    Cell::from(fmt_tokens(m.totals.total_tokens())),
                    Cell::from(fmt_tokens(avg)),
                    Cell::from(format!("{:.1}%", m.totals.cache_hit_pct())),
                    Cell::from(format!("{} {:>5.1}%", mini_bar(frac, 10), frac * 100.0)),
                ])
            })
            .collect();
        (header, widths, rows)
    };

    let title = if app.show_cost {
        format!(
            " Models ({}) · Official API Est. · Sort: {} [o] ",
            app.report.by_model.len(),
            app.sort_by.label()
        )
    } else {
        format!(
            " Models ({}) · Sort: {} [o] ",
            app.report.by_model.len(),
            app.sort_by.label()
        )
    };

    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    title,
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )),
        );

    if area.height > 3 && area.width > 2 {
        app.hits.active_table_rows = Some(Rect::new(
            area.x + 1,
            area.y + 2,
            area.width - 2,
            area.height - 3,
        ));
    }

    f.render_stateful_widget(table, area, &mut app.models_state);
}

fn render_projects_tab(f: &mut Frame, area: Rect, app: &mut App) {
    let grand = app.report.totals.total_tokens().max(1) as f64;
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let (header, widths, rows): (Row, Vec<Constraint>, Vec<Row>) = if app.show_cost {
        let header = Row::new([
            "Project",
            "Sources",
            "Calls",
            "Uncached",
            "Cache",
            "Output",
            "Total",
            "Hit%",
            "Cost",
            "Share",
            "Last Active",
        ])
        .style(header_style);
        let widths = vec![
            Constraint::Min(16),
            Constraint::Length(17),
            Constraint::Length(6),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(5),
            Constraint::Length(8),
            Constraint::Length(13),
            Constraint::Length(11),
        ];
        let rows = app
            .report
            .by_project
            .iter()
            .map(|p| {
                let frac = (p.totals.total_tokens() as f64 / grand).clamp(0.0, 1.0);
                Row::new([
                    Cell::from(Span::styled(
                        truncate_display(&p.project, 22),
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(truncate_display(&p.sources.join(","), 16)),
                    Cell::from(fmt_comma(p.totals.calls)),
                    Cell::from(fmt_tokens(p.totals.input_tokens)),
                    Cell::from(fmt_tokens(p.totals.cache_read_tokens)),
                    Cell::from(fmt_tokens(p.totals.output_tokens)),
                    Cell::from(fmt_tokens(p.totals.total_tokens())),
                    Cell::from(format!("{:.0}%", p.totals.cache_hit_pct())),
                    Cell::from(Span::styled(
                        fmt_usd(p.totals.cost_usd),
                        Style::default()
                            .fg(Color::LightGreen)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(format!("{} {:>4.1}%", mini_bar(frac, 6), frac * 100.0)),
                    Cell::from(fmt_local_time(p.last_ts)),
                ])
            })
            .collect();
        (header, widths, rows)
    } else {
        let header = Row::new([
            "Project",
            "Sources",
            "Calls",
            "Uncached",
            "Cache",
            "Output",
            "Total",
            "Hit%",
            "Share",
            "Last Active",
        ])
        .style(header_style);
        let widths = vec![
            Constraint::Min(18),
            Constraint::Length(19),
            Constraint::Length(7),
            Constraint::Length(9),
            Constraint::Length(9),
            Constraint::Length(8),
            Constraint::Length(9),
            Constraint::Length(5),
            Constraint::Length(15),
            Constraint::Length(11),
        ];
        let rows = app
            .report
            .by_project
            .iter()
            .map(|p| {
                let frac = (p.totals.total_tokens() as f64 / grand).clamp(0.0, 1.0);
                Row::new([
                    Cell::from(Span::styled(
                        truncate_display(&p.project, 24),
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    Cell::from(truncate_display(&p.sources.join(","), 18)),
                    Cell::from(fmt_comma(p.totals.calls)),
                    Cell::from(fmt_tokens(p.totals.input_tokens)),
                    Cell::from(fmt_tokens(p.totals.cache_read_tokens)),
                    Cell::from(fmt_tokens(p.totals.output_tokens)),
                    Cell::from(fmt_tokens(p.totals.total_tokens())),
                    Cell::from(format!("{:.0}%", p.totals.cache_hit_pct())),
                    Cell::from(format!("{} {:>4.1}%", mini_bar(frac, 8), frac * 100.0)),
                    Cell::from(fmt_local_time(p.last_ts)),
                ])
            })
            .collect();
        (header, widths, rows)
    };

    let table = Table::new(rows, widths)
        .header(header)
        .row_highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Span::styled(
                    format!(
                        " Projects ({}) · Sort: {} [o] ",
                        app.report.by_project.len(),
                        app.sort_by.label()
                    ),
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                )),
        );

    if area.height > 3 && area.width > 2 {
        app.hits.active_table_rows = Some(Rect::new(
            area.x + 1,
            area.y + 2,
            area.width - 2,
            area.height - 3,
        ));
    }

    f.render_stateful_widget(table, area, &mut app.projects_state);
}

fn render_help_modal(f: &mut Frame, area: Rect, roots: &[DataRoot], scan: &ScanStats) {
    let popup = centered_rect(76, 70, area);
    f.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            " agystat Help & Discovered Data Roots (Esc/? to close) ",
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        ));

    let mut lines = vec![
        Line::from(Span::styled(
            "Keybindings",
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )),
        Line::raw("  1-5 / [ ]        Switch time range (Today / 24h / 7d / 30d / All)"),
        Line::raw("  Tab / ← → / h l  Switch view (Overview / Models / Projects)"),
        Line::raw("  j k / ↑ ↓        Navigate table rows (in Models / Projects)"),
        Line::raw("  s                Cycle source filter (All / t3code / agy-cli / ...)"),
        Line::raw("  c                Toggle USD cost display (On / Off)"),
        Line::raw("  o                Cycle table sort order (Cost/Total/Uncached/Cache/Out/Calls)"),
        Line::raw("  r / u            Force local incremental scan / Refresh agy account quota"),
        Line::raw("  Mouse            Click range/tabs/source/cost/sort/quota; wheel scrolls tables"),
        Line::raw("  q / Ctrl-C       Quit"),
        Line::raw(""),
        Line::from(Span::styled(
            format!(
                "Discovered Data Roots ({} · {} transcripts · last scan {:.2}ms)",
                roots.len(),
                scan.files_total,
                scan.elapsed_ms
            ),
            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        )),
    ];

    for root in roots {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  [{:<11}] ", root.label),
                Style::default()
                    .fg(source_color(&root.label))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(root.path.to_string_lossy().into_owned()),
        ]));
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Tip: Customize roots or `model_prices` (USD/1M) in `~/.config/agystat/config.json`.",
        Style::default().fg(Color::DarkGray),
    )));

    f.render_widget(
        Paragraph::new(lines).block(block).wrap(Wrap { trim: false }),
        popup,
    );
}

fn render_footer(f: &mut Frame, area: Rect, app: &mut App) {
    if let Some((msg, _)) = &app.status_toast {
        f.render_widget(
            Paragraph::new(Span::styled(
                format!(" ℹ {msg}"),
                Style::default().fg(Color::Yellow),
            )),
            area,
        );
        return;
    }

    let hint = " 1-5:Range  Tab:Views  s:Source  c:Cost  o:Sort  r:Scan  u:Quota  Mouse:Click/Scroll  ?:Help  q:Quit";
    if let Some(help_idx) = hint.find("?:Help") {
        app.hits.footer_help = Some(Rect::new(area.x + help_idx as u16, area.y, 6, 1));
    }
    f.render_widget(
        Paragraph::new(Span::styled(hint, Style::default().fg(Color::DarkGray))),
        area,
    );
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}

fn mini_bar(frac: f64, width: usize) -> String {
    let clamped = frac.clamp(0.0, 1.0);
    let filled = (clamped * width as f64).round() as usize;
    let empty = width.saturating_sub(filled);
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

fn model_color(model: &str) -> Color {
    let m = model.to_ascii_lowercase();
    if m.contains("claude") {
        Color::Magenta
    } else if m.contains("neon") {
        Color::Cyan
    } else if m.contains("carbon") {
        Color::Green
    } else if m.contains("hydrogen") {
        Color::Blue
    } else if m.contains("gpt") {
        Color::Yellow
    } else {
        Color::White
    }
}

fn source_color(src: &str) -> Color {
    match src {
        "t3code" => Color::Cyan,
        "agy-cli" => Color::Green,
        "antigravity" => Color::Blue,
        "orca" => Color::Magenta,
        _ => Color::Yellow,
    }
}

fn truncate_display(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let mut truncated = false;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw > max_width {
            truncated = true;
            break;
        }
        out.push(ch);
        w += cw;
    }
    if truncated && max_width >= 2 {
        while w + 1 > max_width {
            if let Some(last) = out.pop() {
                w = w.saturating_sub(last.width().unwrap_or(0));
            } else {
                break;
            }
        }
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        App::new(
            Dataset::default(),
            Vec::new(),
            ScanStats::default(),
            TimeRange::All,
            None,
            false,
            true,
        )
    }

    #[test]
    fn handle_key_ignores_alt_and_ctrl_modified_shortcuts() {
        let mut app = test_app();
        let (scan_tx, _scan_rx) = mpsc::channel();
        let (quota_tx, _quota_rx) = mpsc::channel();

        // Alt+] (how crossterm parses ESC ]) and Alt+3 / Ctrl+3 must NOT mutate range
        for (code, mods) in [
            (KeyCode::Char(']'), KeyModifiers::ALT),
            (KeyCode::Char('['), KeyModifiers::ALT),
            (KeyCode::Char('3'), KeyModifiers::ALT),
            (KeyCode::Char('3'), KeyModifiers::CONTROL),
            (KeyCode::Char('c'), KeyModifiers::ALT),
            (KeyCode::Char('q'), KeyModifiers::ALT),
        ] {
            let quit = handle_key(
                &mut app,
                KeyEvent::new(code, mods),
                &scan_tx,
                &quota_tx,
                false,
            );
            assert!(!quit);
            assert_eq!(app.range, TimeRange::All);
            assert!(app.show_cost);
        }

        // Plain '3' and Ctrl+C still work as expected
        assert!(!handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
            &scan_tx,
            &quota_tx,
            false,
        ));
        assert_eq!(app.range, TimeRange::Last7d);

        assert!(handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &scan_tx,
            &quota_tx,
            false,
        ));
    }
}
