//! Activity city: districts are projects, towers are sessions, floors are
//! recorded actions stacked oldest at the ground to newest at the top.
//!
//! The 3D view is for a glance: who is working, where, and on what kind of
//! thing. The flat view (`f`, Enter, or any small pane) is for detail: every
//! session and every record of the selected one. Records are evidence of logged
//! activity; "active" only means a record arrived within the last few minutes.
use crate::activity_data::{compact_action, format_tokens, Collector, Event};
use crate::pixels::{mix, PixelCanvas, Rgb, Theme};
use crate::telemetry::quad;
use crate::{
    ColChar, Colour, DisplayMode, Face, Mesh3D, Modifier, Transform3D, Vec2D, Vec3D, Viewport,
};
use crossterm::event::{
    self, Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use std::collections::{BTreeSet, HashMap};
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::time::{Duration, Instant};

mod city_links;
mod family;
mod heat;
pub(crate) mod marks;
mod replay;

pub use replay::cast;

const FRAME_MS: u64 = 55; // ~18 FPS while the tour is flying
const POLL: Duration = Duration::from_secs(2);
const MAX_TOWERS: usize = 36;
const MAX_DISTRICTS: usize = 8;
const TOWER_HEIGHT: f64 = 14.0; // world height of the tallest tower
const MIN_BAND: f64 = 0.22; // thinner floors merge into their neighbour
const PITCH: f64 = 3.2; // spacing between tower centres
const LIVE_SECS: f64 = 300.0; // a record this recent counts as "active"
const DWELL_SECS: f64 = 6.0; // tour time on each session
const FOV: f64 = 48.0;
const PANEL: Rgb = (10, 14, 22);
const MUTED: Rgb = (126, 144, 164);
const BRIGHT: Rgb = (204, 219, 235);
const GREEN: Rgb = (123, 255, 203);
const RED: Rgb = (255, 70, 85);
const GOLD: Rgb = (240, 204, 82);

/// What a record is, for colour and floor height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Shell,
    Read,
    Edit,
    Web,
    Memory,
    Agent,
    Tool,
    Prompt,
    Failure,
    Receipt,
    Event,
}

const LEGEND: [Mark; 10] = [
    Mark::Shell,
    Mark::Read,
    Mark::Edit,
    Mark::Web,
    Mark::Memory,
    Mark::Agent,
    Mark::Tool,
    Mark::Prompt,
    Mark::Failure,
    Mark::Receipt,
];

impl Mark {
    fn of(event: &Event) -> Self {
        match event.kind.as_str() {
            "prompt" => Self::Prompt,
            "failure" => Self::Failure,
            "receipt" => Self::Receipt,
            "tool" => Self::of_tool(&event.text),
            _ => Self::Event,
        }
    }

    /// Classify a tool call by the tool's name, the first word of its text.
    fn of_tool(text: &str) -> Self {
        let name = text
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
        if has(&["todo", "plan"]) {
            Self::Tool
        } else if has(&["memory"]) {
            Self::Memory
        } else if has(&["web", "fetch", "browser", "perplexity", "scrape"]) {
            Self::Web
        } else if has(&["bash", "exec", "shell", "stdin", "terminal", "command"]) {
            Self::Shell
        } else if has(&["edit", "write", "patch"]) {
            Self::Edit
        } else if has(&["read", "grep", "glob", "search", "view", "list"]) || name == "ls" {
            Self::Read
        } else if has(&["agent", "task", "skill", "workflow", "sendmessage"]) {
            Self::Agent
        } else {
            Self::Tool
        }
    }

    fn hue(self) -> Rgb {
        match self {
            Self::Shell => (255, 150, 60),
            Self::Read => (90, 165, 255),
            Self::Edit => (130, 225, 110),
            Self::Web => (225, 120, 235),
            Self::Memory => (70, 220, 200),
            Self::Agent => (255, 120, 170),
            Self::Tool => (170, 160, 150),
            Self::Prompt => (255, 244, 185),
            Self::Failure => RED,
            Self::Receipt => (255, 215, 40),
            Self::Event => (110, 122, 140),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Shell => "shell",
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Web => "web",
            Self::Memory => "memory",
            Self::Agent => "agent",
            Self::Tool => "tool",
            Self::Prompt => "prompt",
            Self::Failure => "error",
            Self::Receipt => "commit",
            Self::Event => "event",
        }
    }

    /// Floor height of one record before the city-wide scale is applied.
    fn weight(self) -> f64 {
        match self {
            Self::Prompt => 0.25,
            Self::Failure | Self::Receipt => 0.4,
            Self::Event => 0.12,
            _ => 0.5,
        }
    }
}

/// Time window grouping for the activity city.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Scope {
    #[default]
    UtcDay,
    LocalDay,
    Rolling24h,
}

impl Scope {
    fn next(self) -> Self {
        match self {
            Self::UtcDay => Self::LocalDay,
            Self::LocalDay => Self::Rolling24h,
            Self::Rolling24h => Self::UtcDay,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::UtcDay => "",
            Self::LocalDay => " · LOCAL",
            Self::Rolling24h => " · 24H",
        }
    }
}

/// Quick session filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    Active,
    Attention,
}

impl Filter {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Active,
            Self::Active => Self::Attention,
            Self::Attention => Self::All,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::All => "",
            Self::Active => " · ACTIVE ONLY",
            Self::Attention => " · ERRORS/STUCK",
        }
    }
}

/// What drives tower height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum HeightMode {
    #[default]
    Actions,
    Tokens,
    Duration,
}

impl HeightMode {
    fn next(self) -> Self {
        match self {
            Self::Actions => Self::Tokens,
            Self::Tokens => Self::Duration,
            Self::Duration => Self::Actions,
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Actions => "",
            Self::Tokens => " · HEIGHT:TOKENS",
            Self::Duration => " · HEIGHT:TIME",
        }
    }
}

struct State {
    /// Index into the day's sessions, newest first; follows `key` across updates.
    selected: usize,
    key: String,
    /// The day being shown; `None` follows the newest day.
    day: Option<String>,
    /// Key of the selected record in the detail view; `None` is the newest.
    record: Option<String>,
    yaw: f64,
    lift: f64,
    dolly: f64,
    /// Seconds of flight.
    t: f64,
    tour: bool,
    dwell: f64,
    flat: bool,
    detail: bool,
    coverage: bool,
    strip: bool,
    links: city_links::Show,
    /// A replay of one day at a cut-off time; `None` is the live view.
    replay: Option<replay::Replay>,
    heat: heat::Heat,
    scope: Scope,
    filter: Filter,
    height_mode: HeightMode,
    theme: Theme,
    search: String,
    searching: bool,
    /// Projected screen bounds (session_index, col0, row0, col1, row1) for mouse click picking.
    hit_towers: Vec<(usize, i64, i64, i64, i64)>,
    /// Strip top row and item count for mouse picking.
    hit_strip: (i64, usize),
}

impl Default for State {
    fn default() -> Self {
        Self {
            selected: 0,
            key: String::new(),
            day: None,
            record: None,
            yaw: 0.0,
            lift: 0.0,
            dolly: 1.0,
            t: 0.0,
            tour: true,
            dwell: 0.0,
            flat: false,
            detail: false,
            coverage: false,
            strip: true,
            links: city_links::Show::default(),
            replay: None,
            heat: heat::Heat::default(),
            scope: Scope::UtcDay,
            filter: Filter::All,
            height_mode: HeightMode::Actions,
            theme: Theme::Midnight,
            search: String::new(),
            searching: false,
            hit_towers: Vec::new(),
            hit_strip: (0, 0),
        }
    }
}

struct Session<'a> {
    agent: &'a str,
    id: &'a str,
    project: &'a str,
    /// Oldest first.
    records: Vec<&'a Event>,
    /// Unix seconds of the newest record.
    last: f64,
}

impl Session<'_> {
    fn key(&self) -> String {
        format!("{}\u{1f}{}", self.agent, self.id)
    }

    fn count(&self, wanted: impl Fn(Mark) -> bool) -> usize {
        self.records.iter().filter(|e| wanted(Mark::of(e))).count()
    }

    fn newest(&self) -> &Event {
        self.records[self.records.len() - 1]
    }

    fn model(&self) -> Option<&str> {
        self.records.iter().rev().find_map(|e| e.model.as_deref())
    }

    fn total_tokens(&self) -> u64 {
        self.records.iter().filter_map(|e| e.tokens).sum()
    }

    fn duration_secs(&self) -> f64 {
        let first = seconds(&self.records[0].at);
        (self.last - first).max(0.0)
    }

    fn matches_query(&self, needle: &str) -> bool {
        if needle.is_empty() {
            return true;
        }
        let q = needle.to_ascii_lowercase();
        let has = |s: &str| s.to_ascii_lowercase().contains(&q);
        has(self.project)
            || has(self.agent)
            || has(self.id)
            || self.model().is_some_and(has)
            || self.records.iter().rev().take(20).any(|e| has(&e.text))
    }

    /// Status dot: stuck on a repeated failure, a recent failure, recent activity, or idle.
    fn status(&self, now: f64) -> (char, Rgb) {
        let age = now - self.last;
        if crate::insight::stuck_run(&self.records).is_some() {
            ('↻', RED)
        } else if Mark::of(self.newest()) == Mark::Failure && age < 3.0 * LIVE_SECS {
            ('!', RED)
        } else if age < LIVE_SECS {
            ('●', GREEN)
        } else {
            ('○', (90, 104, 122))
        }
    }
}

/// One day of recorded work, grouped into sessions, most recent first.
struct City<'a> {
    day: String,
    /// Every day with records, newest first, and the position of `day` in it.
    days: Vec<&'a str>,
    index: usize,
    sessions: Vec<Session<'a>>,
    /// While replaying, the whole day's tower scale and tallest tower height,
    /// so towers grow into a fixed skyline instead of rescaling.
    fixed: Option<(f64, f64)>,
}

fn seconds(at: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|v| v.timestamp_millis() as f64 / 1000.0)
        .unwrap_or(0.0)
}

fn local_day(at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(at)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|_| at.get(..10).unwrap_or("?").to_owned())
}

fn city<'a>(events: &'a [Event], state: &mut State) -> City<'a> {
    city_at(events, state, unix_now())
}

fn city_at<'a>(events: &'a [Event], state: &mut State, now: f64) -> City<'a> {
    let days: Vec<_> = events
        .iter()
        .filter_map(|e| e.at.get(..10))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .rev()
        .collect();
    // A chosen day is kept by date, so a new day arriving at midnight does not
    // shift the view; a day that has aged out of the history falls back to newest.
    let index = match state.day.as_deref() {
        Some(chosen) => days.iter().position(|d| *d == chosen).unwrap_or_else(|| {
            state.day = None;
            0
        }),
        None => 0,
    };
    let mut day = days.get(index).copied().unwrap_or("No history").to_owned();
    let mut by_session: HashMap<(&str, &str), usize> = HashMap::new();
    let mut sessions: Vec<Session<'a>> = Vec::new();
    let scope = if state.replay.is_some() {
        Scope::UtcDay
    } else {
        state.scope
    };
    let chosen_local = (scope == Scope::LocalDay).then(|| {
        state.day.clone().unwrap_or_else(|| {
            events
                .iter()
                .map(|e| local_day(&e.at))
                .max()
                .unwrap_or_else(|| "No history".into())
        })
    });
    if let Some(ref ld) = chosen_local {
        day = ld.clone();
    } else if scope == Scope::Rolling24h {
        day = "last 24h".into();
    }
    let cutoff_24h = now - 86_400.0;
    for event in events.iter().filter(|e| match scope {
        Scope::UtcDay => e.at.starts_with(&day),
        Scope::LocalDay => chosen_local
            .as_deref()
            .is_some_and(|ld| local_day(&e.at) == ld),
        Scope::Rolling24h => seconds(&e.at) >= cutoff_24h,
    }) {
        let slot = *by_session
            .entry((event.agent.as_str(), event.session.as_str()))
            .or_insert_with(|| {
                sessions.push(Session {
                    agent: &event.agent,
                    id: &event.session,
                    project: &event.project,
                    records: Vec::new(),
                    last: 0.0,
                });
                sessions.len() - 1
            });
        sessions[slot].records.push(event);
    }
    for session in &mut sessions {
        // Timestamps are normalised to UTC milliseconds, so they sort as text.
        session
            .records
            .sort_by(|a, b| a.at.cmp(&b.at).then(a.key.cmp(&b.key)));
        let newest = session.records[session.records.len() - 1];
        session.project = &newest.project;
        session.last = seconds(&newest.at);
    }
    // Apply status filter and search query (never during replay so replay stays faithful).
    if state.replay.is_none() {
        match state.filter {
            Filter::All => {}
            Filter::Active => sessions.retain(|s| now - s.last < LIVE_SECS),
            Filter::Attention => sessions.retain(|s| {
                crate::insight::stuck_run(&s.records).is_some()
                    || s.count(|m| m == Mark::Failure) > 0
            }),
        }
        if !state.search.is_empty() {
            let q = state.search.clone();
            sessions.retain(|s| s.matches_query(&q));
        }
    }
    sessions.sort_by(|a, b| {
        b.last
            .total_cmp(&a.last)
            .then_with(|| (a.agent, a.id).cmp(&(b.agent, b.id)))
    });
    // Keep the same session selected when newer work reorders the list.
    match sessions.iter().position(|s| s.key() == state.key) {
        Some(found) if !state.key.is_empty() => state.selected = found,
        _ => {
            state.selected = state.selected.min(sessions.len().saturating_sub(1));
            state.key = sessions
                .get(state.selected)
                .map(Session::key)
                .unwrap_or_default();
        }
    }
    City {
        day,
        days,
        index,
        sessions,
        fixed: None,
    }
}

fn select(state: &mut State, city: &City<'_>, index: usize) {
    if let Some(session) = city.sessions.get(index) {
        state.selected = index;
        state.key = session.key();
        state.record = None;
    }
}

/// Position of the selected record, counted from the newest.
fn record_index(state: &State, session: &Session<'_>) -> usize {
    state
        .record
        .as_deref()
        .and_then(|key| session.records.iter().rev().position(|e| e.key == key))
        .unwrap_or(0)
}

/// Move the record selection, anchored to the record's key so new records
/// arriving at the top do not shift it.
fn step_record(state: &mut State, session: &Session<'_>, delta: isize) {
    let last = session.records.len().saturating_sub(1);
    let index = record_index(state, session)
        .saturating_add_signed(delta)
        .min(last);
    state.record = (index > 0).then(|| session.records[last - index].key.clone());
}

/// Show an older (+1) or newer (-1) day. At either end nothing changes.
fn step_day(state: &mut State, city: &City<'_>, delta: isize) {
    let Some(index) = city
        .index
        .checked_add_signed(delta)
        .filter(|i| *i < city.days.len())
    else {
        return;
    };
    state.day = (index > 0).then(|| city.days[index].to_owned());
    state.key.clear();
    state.selected = 0;
    state.record = None;
}

/// Tour: fly, and every few seconds move on to the next active session, or to
/// the next session of any kind when nothing is active.
fn tour_step(events: &[Event], state: &mut State, dt: f64, now: f64) {
    if !state.tour || state.replay.is_some() {
        return;
    }
    let dt = dt.clamp(0.0, 1.0);
    state.t += dt;
    state.dwell += dt;
    if state.dwell < DWELL_SECS {
        return;
    }
    state.dwell = 0.0;
    let city = city(events, state);
    let visible = city.sessions.len().min(MAX_TOWERS);
    let live: Vec<usize> = (0..visible)
        .filter(|&i| now - city.sessions[i].last < LIVE_SECS)
        .collect();
    let pool = if live.is_empty() {
        (0..visible).collect()
    } else {
        live
    };
    if let Some(&first) = pool.first() {
        let next = pool
            .iter()
            .copied()
            .find(|&i| i > state.selected)
            .unwrap_or(first);
        select(state, &city, next);
    }
}

/// Last path component: the name a project goes by.
fn district_name(project: &str) -> &str {
    match project.rsplit('/').find(|part| !part.is_empty()) {
        Some("?") | None => "unknown",
        Some(name) => name,
    }
}

struct Tower {
    session: usize,
    x: f64,
    z: f64,
}

struct District {
    name: String,
    /// World x of the left and right screen edges (left is the larger x).
    left: f64,
    right: f64,
    /// World z of the front and back edges (front is the larger z).
    front: f64,
    back: f64,
}

struct Layout {
    towers: Vec<Tower>,
    districts: Vec<District>,
    width: f64,
    depth: f64,
    /// Sideways stretch: towers and spacing widen to use a wide pane.
    stretch: f64,
    /// Sessions beyond `MAX_TOWERS`, listed only in the flat view.
    hidden: usize,
}

/// Districts run left to right in order of recent activity (wrapping into two
/// campus rows when more than four projects are present so far-right districts
/// do not foreshorten into tiny nubs). Within a district the most recent
/// sessions stand at the front, and a subagent is anchored to its parent's
/// district and row so delegation arcs stay compact and local.
fn layout(city: &City<'_>, stretch: f64) -> Layout {
    let visible = city.sessions.len().min(MAX_TOWERS);
    // Anchor subagents to their parent's district whenever the parent is drawn,
    // preventing cross-city clothesline arcs when a subagent changed cwd.
    let parent_project: HashMap<(&str, &str), &str> = city.sessions[..visible]
        .iter()
        .map(|s| ((s.agent, s.id), s.project))
        .collect();
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, session) in city.sessions.iter().take(visible).enumerate() {
        let effective_project = city_links::parent_of(session)
            .and_then(|p| parent_project.get(&(session.agent, p)).copied())
            .unwrap_or(session.project);
        let name = district_name(effective_project);
        let slot = match groups.iter().position(|(n, _)| n == name) {
            Some(slot) => slot,
            None if groups.len() < MAX_DISTRICTS => {
                groups.push((name.to_owned(), Vec::new()));
                groups.len() - 1
            }
            None => {
                groups[MAX_DISTRICTS - 1].0 = "other projects".into();
                MAX_DISTRICTS - 1
            }
        };
        groups[slot].1.push(i);
    }
    let rows = 3usize;
    let row_depth = rows as f64 * PITCH;
    let (margin, gap) = (0.5 * stretch, 1.8 * stretch);
    let pitch = PITCH * stretch;
    // Subagents stand beside their parents, which may leave gaps in the grid.
    let slots: Vec<Vec<usize>> = groups
        .iter()
        .map(|(_, members)| family::slots(&city.sessions, members, rows))
        .collect();
    let columns = |slots: &[usize]| slots.iter().max().map_or(0, |s| s / rows + 1);
    let spans: Vec<f64> = slots
        .iter()
        .map(|s| columns(s) as f64 * pitch + 2.0 * margin)
        .collect();
    let two_rows = groups.len() > 4;
    let split = if two_rows {
        groups.len().div_ceil(2)
    } else {
        groups.len()
    };
    let row_width = |range: std::ops::Range<usize>| -> f64 {
        let count = range.end.saturating_sub(range.start);
        if count == 0 {
            return 0.0;
        }
        spans[range].iter().sum::<f64>() + gap * (count - 1) as f64
    };
    let front_w = row_width(0..split);
    let back_w = row_width(split..groups.len());
    let width = front_w.max(back_w);
    let row_gap = 3.0;
    let depth = if two_rows {
        2.0 * row_depth + row_gap
    } else {
        row_depth
    };
    let (mut towers, mut districts) = (Vec::new(), Vec::new());
    let band_specs: Vec<(std::ops::Range<usize>, f64, f64)> = if two_rows {
        vec![
            (0..split, front_w, depth / 2.0),
            (split..groups.len(), back_w, -row_gap / 2.0),
        ]
    } else {
        vec![(0..groups.len(), front_w, depth / 2.0)]
    };
    for (range, band_w, z_front) in band_specs {
        let z_back = z_front - row_depth;
        let to_x = |p: f64| band_w / 2.0 - p;
        let mut cursor = 0.0;
        for idx in range {
            let (ref name, ref members) = groups[idx];
            let mem_slots = &slots[idx];
            let span = spans[idx];
            for (&session, &i) in members.iter().zip(mem_slots.iter()) {
                towers.push(Tower {
                    session,
                    x: to_x(cursor + margin + ((i / rows) as f64 + 0.5) * pitch),
                    z: z_front - ((i % rows) as f64 + 0.5) * PITCH,
                });
            }
            districts.push(District {
                name: name.clone(),
                left: to_x(cursor),
                right: to_x(cursor + span),
                front: z_front,
                back: z_back,
            });
            cursor += span + gap;
        }
    }
    Layout {
        towers,
        districts,
        width,
        depth,
        stretch,
        hidden: city.sessions.len() - visible,
    }
}

/// Unscaled height of a session's full stack.
fn raw_height(session: &Session<'_>) -> f64 {
    session.records.iter().map(|e| Mark::of(e).weight()).sum()
}

/// Session height multiplier for alternative height modes (Tokens / Duration).
fn height_factor(session: &Session<'_>, mode: HeightMode) -> f64 {
    let base = raw_height(session).max(0.001);
    match mode {
        HeightMode::Actions => 1.0,
        HeightMode::Tokens => {
            let tok = session.total_tokens();
            if tok == 0 {
                1.0
            } else {
                // Scale smoothly by log/sqrt-like ratio so big token sessions stand out.
                (tok as f64 / 15_000.0).max(0.5) / base
            }
        }
        HeightMode::Duration => {
            let mins = (session.duration_secs() / 60.0).max(0.5);
            mins / base
        }
    }
}

/// A session's floors, ground to top. Records thinner than `MIN_BAND` after
/// scaling merge with their neighbours, so a tower never needs more than
/// `TOWER_HEIGHT / MIN_BAND` floors however many records it holds. A merged
/// floor takes the colour of its largest share, except that an error or a
/// commit inside it always shows (a floor holding both is split in two).
fn bands(session: &Session<'_>, scale: f64) -> Vec<(f64, Mark)> {
    let mut out: Vec<(f64, Mark)> = Vec::new();
    let mut shares: Vec<(Mark, f64)> = Vec::new();
    let mut height = 0.0;
    let mut flush = |height: &mut f64, shares: &mut Vec<(Mark, f64)>| {
        if shares.is_empty() {
            return;
        }
        // An error or commit always shows; when a floor holds both, it is split.
        let urgent: Vec<Mark> = shares
            .iter()
            .map(|(mark, _)| *mark)
            .filter(|mark| matches!(mark, Mark::Failure | Mark::Receipt))
            .collect();
        let largest = shares
            .iter()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(mark, _)| *mark)
            .unwrap_or(Mark::Tool);
        let marks = if urgent.is_empty() {
            vec![largest]
        } else {
            urgent
        };
        let part = *height / marks.len() as f64;
        for mark in marks {
            match out.last_mut() {
                Some((previous, same)) if *same == mark => *previous += part,
                _ => out.push((part, mark)),
            }
        }
        *height = 0.0;
        shares.clear();
    };
    for record in &session.records {
        let mark = Mark::of(record);
        let h = mark.weight() * scale;
        height += h;
        match shares.iter_mut().find(|(m, _)| *m == mark) {
            Some((_, share)) => *share += h,
            None => shares.push((mark, h)),
        }
        if height >= MIN_BAND {
            flush(&mut height, &mut shares);
        }
    }
    flush(&mut height, &mut shares);
    out
}

fn fill(c: Rgb) -> ColChar {
    ColChar::SOLID.with_mod(Modifier::Colour(Colour::rgb(c.0, c.1, c.2)))
}

/// One floor of a tower: the three sides the camera can see, plus a roof on
/// the top floor. Vertex and face ordering mirror `Mesh3D::default_cube()`.
fn floor(
    mesh: &mut Mesh3D,
    centre: (f64, f64),
    half_width: f64,
    y: (f64, f64),
    base: Rgb,
    roof: Option<Rgb>,
) {
    let b = mesh.vertices.len();
    for x in [centre.0 + half_width, centre.0 - half_width] {
        for height in [y.1, y.0] {
            for z in [centre.1 - 1.0, centre.1 + 1.0] {
                mesh.vertices.push(Vec3D::new(x, height, z));
            }
        }
    }
    let shade = |f: f64| mix((6, 8, 14), base, f);
    for (indices, c) in [
        ([2usize, 3, 1, 0], Some(shade(0.66))), // +x, catches key light
        ([4, 5, 7, 6], Some(shade(0.46))),      // -x, shaded side
        ([1, 3, 7, 5], Some(shade(0.90))),      // +z, facing the camera
        ([0, 1, 5, 4], roof),
    ] {
        if let Some(c) = c {
            mesh.faces
                .push(Face::new(indices.iter().map(|i| b + i).collect(), fill(c)));
        }
    }
}

/// World height given to the tallest tower. A small city gets shorter,
/// chunkier towers so the camera can come closer and fill the pane.
fn height_cap(lay: &Layout) -> f64 {
    (lay.width / lay.stretch * 0.5).clamp(6.0, TOWER_HEIGHT)
}

/// Scale applied to every visible tower so the tallest reaches `height_cap`.
/// Towers are never stretched: a quiet day stays a low skyline.
fn tower_scale(city: &City<'_>, lay: &Layout) -> f64 {
    if let Some((scale, _)) = city.fixed {
        return scale;
    }
    let tallest = lay
        .towers
        .iter()
        .map(|t| raw_height(&city.sessions[t.session]))
        .fold(0.0, f64::max);
    (height_cap(lay) / tallest.max(0.001)).min(1.0)
}

/// Ground plates and towers as two meshes; the ground is drawn first so the
/// engine's per-face depth sort never puts a plate over a tower.
#[allow(clippy::too_many_arguments)]
fn build_scene(
    city: &City<'_>,
    lay: &Layout,
    selected: usize,
    t: f64,
    now: f64,
    heat: Option<&heat::Tint>,
    height_mode: HeightMode,
    theme: Theme,
    ceiling: f64,
) -> (Mesh3D, Mesh3D) {
    let mut ground = Mesh3D::new(Vec::new(), Vec::new());
    let mut towers = Mesh3D::new(Vec::new(), Vec::new());
    let (_, horizon, _) = theme.sky();
    let two_rows = lay.districts.len() > 4;
    let selected_district = lay
        .towers
        .iter()
        .position(|t| t.session == selected)
        .map(|i| {
            let tw = &lay.towers[i];
            lay.districts.iter().position(|d| {
                tw.x <= d.left && tw.x >= d.right && tw.z <= d.front && tw.z >= d.back
            })
        });
    for (i, district) in lay.districts.iter().enumerate() {
        let lit = selected_district == Some(Some(i));
        let (x0, x1) = (district.right, district.left);
        let (z0, z1) = (district.back - 0.4, district.front + 0.4);
        // Soft contact-shadow apron grounding each district plate.
        quad(
            &mut ground,
            x0 - 0.35,
            x1 + 0.35,
            -0.02,
            z0 - 0.35,
            z1 + 0.35,
            mix(theme.panel(), (2, 4, 8), 0.72),
        );
        // Crisp bevelled rim border: electric accent for selected district, subtle slate for others.
        let rim = if lit {
            mix(theme.accent(), (255, 255, 255), 0.15)
        } else {
            mix(horizon, (80, 102, 134), 0.45)
        };
        quad(
            &mut ground,
            x0 - 0.14,
            x1 + 0.14,
            -0.005,
            z0 - 0.14,
            z1 + 0.14,
            rim,
        );
        let plate_c = if lit {
            mix(theme.pill_bg(), (64, 88, 122), 0.65)
        } else {
            mix(theme.panel(), (36, 47, 68), 0.78)
        };
        quad(&mut ground, x0, x1, 0.0, z0, z1, plate_c);
    }
    let scale = tower_scale(city, lay);
    let any_live = lay
        .towers
        .iter()
        .any(|t| now - city.sessions[t.session].last < LIVE_SECS);
    // When using an alternative height mode, re-normalise against the city cap.
    let mode_scale = if height_mode == HeightMode::Actions {
        1.0
    } else {
        let max_h = lay
            .towers
            .iter()
            .map(|t| {
                let s = &city.sessions[t.session];
                raw_height(s) * height_factor(s, height_mode)
            })
            .fold(0.001_f64, f64::max);
        (height_cap(lay) / max_h).min(1.0) / scale.max(1e-6)
    };
    for tower in &lay.towers {
        let session = &city.sessions[tower.session];
        let age_s = (now - session.last).max(0.0);
        let live = age_s < LIVE_SECS;
        let stuck = crate::insight::stuck_run(&session.records).is_some();
        let failed = Mark::of(session.newest()) == Mark::Failure && age_s < 3.0 * LIVE_SECS;
        let eff_scale = scale * height_factor(session, height_mode) * mode_scale;
        let floors = bands(session, eff_scale);
        let back_haze = if two_rows && tower.z < 0.0 { 0.15 } else { 0.0 };
        // Ambient contact shadow & subtle light puddle on the plate beneath each tower.
        if live || stuck || failed {
            let glow_c = if stuck || failed {
                RED
            } else {
                theme.tint(Mark::of(session.newest()).hue())
            };
            quad(
                &mut ground,
                tower.x - lay.stretch * 1.32,
                tower.x + lay.stretch * 1.32,
                0.015,
                tower.z - 1.32,
                tower.z + 1.32,
                mix(theme.pill_bg(), glow_c, 0.28),
            );
        } else {
            quad(
                &mut ground,
                tower.x - lay.stretch * 1.18,
                tower.x + lay.stretch * 1.18,
                0.01,
                tower.z - 1.18,
                tower.z + 1.18,
                mix(theme.panel(), (3, 5, 10), 0.65),
            );
        }
        let mut y = 0.0;
        // Graduated recency dimming: avoid turning the entire city muddy brown
        // the moment all sessions pass 5 minutes idle.
        let base_dim: f64 = if live {
            0.0
        } else if age_s < 1800.0 {
            0.16
        } else if age_s < 10_800.0 {
            0.30
        } else {
            0.44
        };
        let dim = if any_live {
            base_dim
        } else {
            (base_dim - 0.14).max(0.0)
        };
        for (i, (height, mark)) in floors.iter().enumerate() {
            let mut base = theme.tint(mark.hue());
            if dim > 0.0 {
                base = mix(base, (38, 46, 64), dim);
            }
            if tower.session == selected {
                base = mix(base, (255, 255, 255), 0.16);
            }
            if let Some(heat) = heat {
                base = heat.floor(
                    &session.records,
                    eff_scale,
                    (y, y + height),
                    tower.session == selected,
                );
            }
            if back_haze > 0.0 {
                base = mix(base, horizon, back_haze);
            }
            let is_top = i + 1 == floors.len();
            let roof_colour = is_top.then(|| {
                if stuck || failed {
                    let pulse = 0.25 + 0.25 * (t * 4.0).sin();
                    mix(RED, (255, 224, 140), pulse)
                } else if live {
                    let pulse = 0.38 + 0.30 * (t * 3.0).sin();
                    mix(base, (255, 255, 255), pulse)
                } else if tower.session == selected {
                    mix(base, GOLD, 0.38)
                } else {
                    mix(base, (255, 255, 255), 0.18)
                }
            });
            // Subdivide tall monochrome blocks into subtle architectural stories
            // so skyscrapers read with floor rhythm rather than flat slabs.
            let stories = ((*height / 0.55).floor() as usize).clamp(1, 8);
            let step = *height / stories as f64;
            for s in 0..stories {
                let sy0 = y + s as f64 * step;
                let sy1 = sy0 + step;
                let story_c = if stories > 1 && s % 2 == 1 {
                    mix(base, (8, 12, 22), 0.09)
                } else {
                    base
                };
                let story_roof = if s + 1 == stories { roof_colour } else { None };
                floor(
                    &mut towers,
                    (tower.x, tower.z),
                    lay.stretch,
                    (sy0, sy1),
                    story_c,
                    story_roof,
                );
            }
            y += height;
        }
        // Subtle glowing rooftop beacon spire on active, stuck or failed towers
        // when there is vertical headroom inside `ceiling`.
        if (live || stuck || failed) && y + 0.2 < ceiling {
            let spire_h = 0.65_f64.min(ceiling - y);
            let spire_c = if stuck || failed {
                let p = 0.35 + 0.35 * (t * 4.0).sin();
                mix(RED, (255, 232, 160), p)
            } else {
                let p = 0.4 + 0.35 * (t * 3.0).sin();
                mix(theme.accent(), (255, 255, 255), p)
            };
            floor(
                &mut towers,
                (tower.x, tower.z),
                0.24 * lay.stretch,
                (y, y + spire_h),
                spire_c,
                Some((255, 255, 255)),
            );
        }
    }
    (ground, towers)
}

fn age(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86_399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86_400),
    }
}

/// Truncate to `width` columns, marking the cut.
fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(width.saturating_sub(1)).collect();
    if width > 0 {
        cut.push('…');
    }
    cut
}

/// Shorten the home directory to `~` for display, only where it is a whole
/// path prefix: `/home/dev/x` becomes `~/x`, `/home/devuser/x` is untouched.
fn tidy(text: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) => tidy_home(text, home.trim_end_matches('/')),
        Err(_) => text.to_owned(),
    }
}

fn tidy_home(text: &str, home: &str) -> String {
    if home.len() < 2 {
        return text.to_owned();
    }
    let path_char = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(home) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + home.len()..].chars().next();
        let starts = before.is_none_or(|c| !path_char(c));
        let ends = after.is_none_or(|c| c == '/' || !path_char(c));
        out.push_str(&rest[..at]);
        out.push_str(if starts && ends { "~" } else { home });
        rest = &rest[at + home.len()..];
    }
    out.push_str(rest);
    out
}

fn short(id: &str) -> String {
    city_links::short_id(id)
}

/// Match gemini-engine's perspective transform, to place text labels over the
/// scene. Geometry itself is rendered and clipped by gemini-engine.
pub(crate) fn project(viewport: &Viewport, rotation: Transform3D, point: Vec3D) -> Vec2D {
    let camera = viewport
        .camera_transform
        .mul_mat4(&rotation)
        .transform_point3(point);
    let p = Transform3D::perspective_infinite_rh(
        viewport.fov.to_radians(),
        1.0,
        viewport.clipping_distace,
    )
    .project_point3(camera);
    let size = viewport.canvas_centre.x.max(viewport.canvas_centre.y) as f64;
    Vec2D::new(
        (p.x * viewport.character_width_multiplier * size) as i64 + viewport.canvas_centre.x,
        (-p.y * size) as i64 + viewport.canvas_centre.y,
    )
}

/// gemini-engine 1.2 does not clip polygons crossing the camera plane before
/// rasterisation. Clip in camera space to bound raster work during close flight.
pub(crate) fn clip_scene(mesh: Mesh3D, viewport: &Viewport, dims: (usize, usize)) -> Mesh3D {
    let transform = viewport.camera_transform.mul_mat4(&mesh.transform);
    let inverse = transform.inverse();
    let scale = viewport.canvas_centre.x.max(viewport.canvas_centre.y) as f64;
    let focal = 1.0 / (viewport.fov.to_radians() * 0.5).tan();
    let cx = viewport.canvas_centre.x as f64;
    let cy = viewport.canvas_centre.y as f64;
    let stretch = viewport.character_width_multiplier;
    let planes = [
        (Vec3D::Z, -2.0),
        (-Vec3D::Z, 600.0),
        (Vec3D::new(-1.0, 0.0, cx / (stretch * focal * scale)), 0.0),
        (
            Vec3D::new(1.0, 0.0, (dims.0 as f64 - cx) / (stretch * focal * scale)),
            0.0,
        ),
        (Vec3D::new(0.0, 1.0, cy / (focal * scale)), 0.0),
        (
            Vec3D::new(0.0, -1.0, (dims.1 as f64 - cy) / (focal * scale)),
            0.0,
        ),
    ];
    let mut output = Mesh3D::new(Vec::new(), Vec::new()).with_transform(mesh.transform);
    for face in &mesh.faces {
        let mut polygon: Vec<_> = face
            .v_indices
            .iter()
            .map(|&i| transform.transform_point3(mesh.vertices[i]))
            .collect();
        for (normal, offset) in planes {
            if polygon.is_empty() {
                break;
            }
            let mut clipped = Vec::new();
            for i in 0..polygon.len() {
                let a = polygon[i];
                let b = polygon[(i + 1) % polygon.len()];
                let da = normal.dot(a) + offset;
                let db = normal.dot(b) + offset;
                if da >= 0.0 {
                    clipped.push(a);
                }
                if (da >= 0.0) != (db >= 0.0) {
                    clipped.push(a.lerp(b, da / (da - db)));
                }
            }
            polygon = clipped;
        }
        if polygon.len() >= 3 {
            let first = output.vertices.len();
            output
                .vertices
                .extend(polygon.iter().map(|p| inverse.transform_point3(*p)));
            output.faces.push(crate::Face::new(
                (first..output.vertices.len()).collect(),
                face.fill_char,
            ));
        }
    }
    output
}

fn header(canvas: &mut PixelCanvas, city: &City<'_>, state: &State, demo: bool, now: f64) {
    let projects: BTreeSet<_> = city
        .sessions
        .iter()
        .map(|s| district_name(s.project))
        .collect();
    let active = city
        .sessions
        .iter()
        .filter(|s| now - s.last < LIVE_SECS)
        .count();
    let pill_bg = state.theme.pill_bg();
    let mut col = canvas.pill(0, 0, "SYSTEMSCAPE WORK", state.theme.accent(), pill_bg) + 1;
    if let Some(banner) = replay::banner(state) {
        col = canvas.pill(col, 0, &banner, GOLD, pill_bg) + 1;
    }
    let summary = format!(
        "{} (day {}/{}) · {} sessions · {} projects · {} active",
        city.day,
        city.index + 1,
        city.days.len().max(1),
        city.sessions.len(),
        projects.len(),
        active,
    );
    canvas.label(col, 0, &summary, MUTED);
    col += summary.chars().count() as i64 + 1;
    if state.replay.is_none() {
        let (mode_txt, mode_fg) = if state.tour {
            ("FOLLOWING LIVE", GREEN)
        } else {
            ("MANUAL", MUTED)
        };
        col = canvas.pill(col, 0, mode_txt, mode_fg, pill_bg) + 1;
    }
    if demo {
        col = canvas.pill(col, 0, "DEMO", GOLD, pill_bg) + 1;
    }
    if state.replay.is_none() {
        for tag in [
            state.scope.tag(),
            state.filter.tag(),
            state.height_mode.tag(),
        ] {
            let trimmed = tag.trim_start_matches(" · ");
            if !trimmed.is_empty() {
                col = canvas.pill(col, 0, trimmed, GOLD, pill_bg) + 1;
            }
        }
    }
    if !state.theme.name().is_empty() {
        col = canvas.pill(col, 0, state.theme.name(), state.theme.accent(), pill_bg) + 1;
    }
    if state.searching {
        canvas.pill(col, 0, &format!("/{}▏", state.search), BRIGHT, (36, 48, 72));
    } else if !state.search.is_empty() {
        canvas.pill(col, 0, &format!("/{}", state.search), GOLD, pill_bg);
    }
}

/// Sideways sway of the tour camera, in radians either side of `yaw`.
const SWAY: f64 = 0.38;

/// Camera aimed at the city's centre from `angle`, `distance` away.
fn city_camera(tallest: f64, angle: f64, distance: f64, lift: f64, centre: Vec2D) -> Viewport {
    let target = Vec3D::new(0.0, tallest * 0.3, 0.0);
    let eye = target
        + Vec3D::new(
            distance * angle.sin(),
            distance * 0.42 + lift,
            distance * angle.cos(),
        );
    let mut viewport = Viewport::new(
        Transform3D::look_at_lh(eye, target, Vec3D::NEG_Y),
        FOV,
        centre,
    );
    viewport.display_mode = DisplayMode::Solid;
    viewport.character_width_multiplier = 1.0; // samples are square
    viewport
}

/// Corners of everything the city draws: plates, towers and the district
/// names in front.
fn city_corners(lay: &Layout, tallest: f64) -> Vec<Vec3D> {
    let (x, z) = (lay.width / 2.0, lay.depth / 2.0 + 1.6);
    let mut corners = Vec::with_capacity(8);
    for y in [0.0, tallest] {
        for (cx, cz) in [(x, z), (-x, z), (x, -z), (-x, -z)] {
            corners.push(Vec3D::new(cx, y, cz));
        }
    }
    corners
}

/// The nearest camera distance at which the whole city stays inside `frame`
/// (sample-space x0, y0, x1, y1) from every angle the sway reaches. Found by
/// projecting the city's corners and scaling the distance by how far they
/// overflow, which converges in a few steps.
fn fit_distance(
    lay: &Layout,
    tallest: f64,
    yaw: f64,
    lift: f64,
    centre: Vec2D,
    frame: (f64, f64, f64, f64),
) -> f64 {
    let corners = city_corners(lay, tallest);
    let (x0, y0, x1, y1) = frame;
    let (cx, cy) = (f64::from(centre.x as i32), f64::from(centre.y as i32));
    let mut widest: f64 = 12.0;
    for angle in [yaw - SWAY, yaw, yaw + SWAY] {
        let mut distance = 40.0_f64.max(widest);
        for _ in 0..10 {
            let viewport = city_camera(tallest, angle, distance, lift, centre);
            let mut overflow: f64 = 0.0;
            for corner in &corners {
                let depth = viewport.camera_transform.transform_point3(*corner).z;
                if depth <= 1.0 {
                    overflow = overflow.max(2.0);
                    continue;
                }
                let p = project(&viewport, Transform3D::IDENTITY, *corner);
                let (px, py) = (p.x as f64, p.y as f64);
                let ratio = |offset: f64, room: f64| offset / room.max(1.0);
                overflow = overflow
                    .max(ratio(cx - px, cx - x0))
                    .max(ratio(px - cx, x1 - cx))
                    .max(ratio(cy - py, cy - y0))
                    .max(ratio(py - cy, y1 - cy));
            }
            distance *= overflow.clamp(0.5, 2.0);
            if (overflow - 1.0).abs() < 0.01 {
                break;
            }
        }
        widest = widest.max(distance * 1.04);
    }
    widest
}

/// The layout, tallest tower and camera distance for a city drawn into
/// `frame`. A wide pane fits a small city by its height, so the city is
/// stretched sideways as far as that costs no extra distance.
fn city_view(
    city: &City<'_>,
    yaw: f64,
    lift: f64,
    centre: Vec2D,
    frame: (f64, f64, f64, f64),
) -> (Layout, f64, f64) {
    let tallest_of = |lay: &Layout| {
        let scale = tower_scale(city, lay);
        lay.towers
            .iter()
            .map(|t| raw_height(&city.sessions[t.session]) * scale)
            .fold(city.fixed.map_or(1.0, |(_, tallest)| tallest), f64::max)
    };
    let distance = |lay: &Layout| fit_distance(lay, tallest_of(lay), yaw, lift, centre, frame);
    let plain = layout(city, 1.0);
    let closest = distance(&plain);
    let lay = [2.6, 2.2, 1.9, 1.6, 1.35, 1.15]
        .into_iter()
        .map(|stretch| layout(city, stretch))
        .find(|lay| distance(lay) <= closest * 1.03)
        .unwrap_or(plain);
    let tallest = tallest_of(&lay);
    let fitted = distance(&lay);
    (lay, tallest, fitted)
}

/// Scene area of a pane in samples: the centre the camera aims at, and the
/// frame (x0, y0, x1, y1) the city must stay inside, with a small margin.
fn scene_frame(
    dims: (usize, usize),
    scene_top: i64,
    scene_bottom: i64,
) -> (Vec2D, (f64, f64, f64, f64)) {
    let (width, height) = PixelCanvas::samples_for(dims.0, dims.1);
    let cell = height as i64 / (dims.1 as i64).max(1);
    let centre = Vec2D::new(width as i64 / 2, (scene_top + scene_bottom) * cell / 2);
    let frame = (
        4.0,
        (scene_top * cell) as f64 + 2.0,
        width as f64 - 4.0,
        (scene_bottom * cell) as f64 - 2.0,
    );
    (centre, frame)
}

/// The glance view: the city, a callout on the selected tower and a strip of
/// the most recently active sessions.
fn render_city(
    city: &City<'_>,
    links: &city_links::Links<'_>,
    coverage: &str,
    state: &mut State,
    dims: (usize, usize),
    demo: bool,
    now: f64,
) -> Vec<String> {
    let rows = dims.1 as i64;
    let columns = dims.0 as i64;
    let (zenith, horizon, fg_fade) = state.theme.sky();
    let mut canvas = PixelCanvas::new_atmospheric(dims.0, dims.1, zenith, horizon, fg_fade, 0.56);
    let strip = if state.strip {
        (city.sessions.len().min(5) as i64 + 1).min(rows / 3)
    } else {
        0
    };
    let scene_top = 2;
    let scene_bottom = rows - 1 - strip; // first row below the scene
    let (width, height) = canvas.sample_dims();
    let (centre, frame) = scene_frame(dims, scene_top, scene_bottom);
    let (lay, tallest, fitted) = city_view(city, state.yaw, state.lift, centre, frame);
    let scale = tower_scale(city, &lay);
    let selected_top = lay
        .towers
        .iter()
        .find(|t| t.session == state.selected)
        .map(|t| Vec3D::new(t.x, raw_height(&city.sessions[t.session]) * scale, t.z));

    // The camera sways in front of the city, always aimed at its centre.
    let radius = fitted * state.dolly;
    let angle = state.yaw + SWAY * (state.t * 0.11).sin();
    let viewport = city_camera(tallest, angle, radius, state.lift, centre);
    let heat = heat::view(&state.heat, &city.day, now);
    let tint = match &heat {
        heat::View::Ready(tint) => Some(tint),
        _ => None,
    };
    let (ground, mut towers) = build_scene(
        city,
        &lay,
        state.selected,
        state.t,
        now,
        tint,
        state.height_mode,
        state.theme,
        tallest,
    );
    let scene_rows = scene_bottom - scene_top;
    let (ghost, roads, drawn) = city_links::scene(
        city,
        links,
        &lay,
        scale,
        tallest,
        scene_rows,
        state.selected,
        state.t,
        &mut towers,
    );
    let mut viewport = viewport;
    for (mesh, wire) in [
        (ground, false),
        (ghost, true),
        (roads, false),
        (towers, false),
    ] {
        viewport.display_mode = if wire {
            DisplayMode::Wireframe {
                backface_culling: false,
            }
        } else {
            DisplayMode::Solid
        };
        viewport.objects = vec![clip_scene(mesh, &viewport, (width, height))];
        gemini_engine::core::CanDraw::draw_to(&viewport, &mut canvas);
    }
    let at = |point: Vec3D| PixelCanvas::cell_of(project(&viewport, Transform3D::IDENTITY, point));
    // Subtle wet-floor reflection directly beneath the front edge of the skyline.
    if !lay.districts.is_empty() {
        let (_, front_row) = at(Vec3D::new(0.0, 0.0, lay.depth / 2.0 + 0.4));
        if front_row > scene_top + 2 && front_row + 2 < scene_bottom {
            let band = ((scene_bottom - front_row) as usize).min(3);
            canvas.reflect_band(front_row as usize, band, 0.14);
        }
    }

    // Cache projected tower bounding rects for mouse click picking.
    state.hit_towers.clear();
    for tower in &lay.towers {
        let h = raw_height(&city.sessions[tower.session]) * scale;
        let (c0, r0) = at(Vec3D::new(tower.x + lay.stretch, h, tower.z));
        let (c1, r1) = at(Vec3D::new(tower.x - lay.stretch, 0.0, tower.z));
        state.hit_towers.push((
            tower.session,
            c0.min(c1) - 1,
            r0.min(r1),
            c0.max(c1) + 1,
            r0.max(r1),
        ));
    }
    state.hit_strip = (
        scene_bottom,
        if strip > 1 {
            city.sessions.len().min((strip - 1) as usize)
        } else {
            0
        },
    );

    // Callout tethered to the selected tower, placed first so district names
    // can keep clear of it.
    let mut callout: Option<(i64, i64, i64)> = None; // column, row, width
    if let (Some(top), Some(session)) = (selected_top, city.sessions.get(state.selected)) {
        let (col, row) = at(top);
        let newest = session.newest();
        let model_part = session
            .model()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
        let tok_part = {
            let tok = session.total_tokens();
            if tok > 0 {
                format!(" · {}", format_tokens(tok))
            } else {
                String::new()
            }
        };
        let dur_part = {
            let dur = session.duration_secs();
            if dur >= 60.0 {
                format!(" · {}", age(dur))
            } else {
                String::new()
            }
        };
        let lines = [
            format!(
                "{}{} · {} · {}",
                session.agent,
                model_part,
                district_name(session.project),
                short(session.id)
            ),
            format!(
                "{}  {}",
                Mark::of(newest).name(),
                compact_action(&tidy(&newest.text))
            ),
            format!(
                "{} actions · {} prompts · {} errors{}{} · {} ago",
                session.count(|m| !matches!(
                    m,
                    Mark::Prompt | Mark::Failure | Mark::Receipt | Mark::Event
                )),
                session.count(|m| m == Mark::Prompt),
                session.count(|m| m == Mark::Failure),
                tok_part,
                dur_part,
                age(now - session.last)
            ),
        ];
        let widest = (columns - 6).clamp(10, 68) as usize;
        let lines = lines.map(|line| fit(&line, widest));
        let energy_line =
            heat::session_energy(&heat, &session.records).map(|e| fit(&e.short(), widest));
        let longest = lines
            .iter()
            .chain(energy_line.iter())
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(0) as i64;
        let card_h = 3 + i64::from(energy_line.is_some());
        let col = (col + 2).min(columns - longest - 6).max(0);
        let row = row.clamp(scene_top, (scene_bottom - card_h).max(scene_top));
        let accent_c = state.theme.tint(Mark::of(newest).hue());
        // Dark translucent backdrop with left colour accent bar for crisp legibility.
        canvas.tint_rect(col + 3, row, longest + 3, card_h, state.theme.panel(), 0.84);
        canvas.label(col, row, "╶─", GOLD);
        for r in 0..card_h {
            canvas.label(col + 2, row + r, "┃", accent_c);
        }
        canvas.label(col + 4, row, &lines[0], BRIGHT);
        // Compact 10-cell colour composition micro-bar on the right of line 0 when room allows.
        let bar_col = col + 5 + lines[0].chars().count() as i64;
        let bar_len = 10usize;
        if bar_col + bar_len as i64 <= col + 4 + longest && !session.records.is_empty() {
            let total = session.records.len();
            for cell_i in 0..bar_len {
                let sample_idx = (cell_i * total) / bar_len;
                let mc = state
                    .theme
                    .tint(Mark::of(session.records[sample_idx]).hue());
                canvas.label(bar_col + cell_i as i64, row, "▪", mc);
            }
        }
        canvas.label(col + 4, row + 1, &lines[1], accent_c);
        canvas.label(col + 4, row + 2, &lines[2], MUTED);
        if let Some(energy) = energy_line {
            if row + 3 < scene_bottom {
                canvas.label(col + 4, row + 3, &energy, MUTED);
            }
        }
        callout = Some((col, row, longest + 6));
    }

    // District names along each district's front edge. Alternate districts drop
    // a row so a name may run on under its neighbour; any name the callout
    // covers moves down a row or is left out.
    let covered = |col: i64, row: i64, len: i64| {
        callout.is_some_and(|(c, r, w)| row >= r && row < r + 4 && col < c + w && col + len > c)
    };
    let fronts: Vec<(i64, i64)> = lay
        .districts
        .iter()
        .map(|d| at(Vec3D::new(d.left, 0.0, d.front + 1.0)))
        .collect();
    for (i, district) in lay.districts.iter().enumerate() {
        let (left, row) = fronts[i];
        let limit = fronts
            .get(i + 2)
            .filter(|next| (next.1 - row).abs() <= 3)
            .map_or(columns, |next| next.0 - 1);
        let name = fit(&district.name, (limit - left).max(0) as usize);
        let len = name.chars().count() as i64;
        let row = (row + (i % 2) as i64).clamp(scene_top, scene_bottom - 1);
        let row = [row, row + 1, row + 2]
            .into_iter()
            .find(|r| *r < scene_bottom && !covered(left, *r, len));
        if let Some(row) = row {
            canvas.label(left, row, &name, BRIGHT);
        }
    }

    header(&mut canvas, city, state, demo, now);
    let mut col = 1;
    for mark in LEGEND {
        canvas.label(col, 1, "■", mark.hue());
        canvas.label(col + 2, 1, mark.name(), MUTED);
        col += mark.name().len() as i64 + 4;
    }
    canvas.label(
        col,
        1,
        "floors: oldest at ground, newest on top",
        (86, 100, 120),
    );
    heat::legend(&mut canvas, &heat, 1, columns);
    if lay.hidden > 0 {
        canvas.label(
            1,
            2,
            &format!("+{} older sessions in the flat view (f)", lay.hidden),
            MUTED,
        );
    }
    // Always keep the overlay key visible on row 2; show `?` coverage on row 3.
    let from = if lay.hidden > 0 { 44 } else { 0 };
    city_links::key(&mut canvas, links, &drawn, 2, from, columns);
    if state.coverage && scene_bottom > 3 {
        canvas.tint_rect(0, 3, columns, 1, PANEL, 0.85);
        canvas.label(1, 3, coverage, MUTED);
    }
    if city.sessions.is_empty() {
        let msg = if !state.search.is_empty() || state.filter != Filter::All {
            "No matching sessions. Press Esc to clear filter/search."
        } else {
            "No recorded work found. Waiting for transcript or archive updates."
        };
        canvas.label(1, 4, msg, BRIGHT);
    }

    // Strip: the most recent sessions and what each last did.
    let panel = state.theme.panel();
    if strip > 0 {
        canvas.fill_rows(scene_bottom as usize, (rows - 1) as usize, panel);
    }
    canvas.fill_rows(0, 2, panel);
    canvas.fill_rows((rows - 1) as usize, rows as usize, panel);
    if strip > 0 {
        canvas.hairline(scene_bottom, state.theme.hairline());
        let after = canvas.pill(0, scene_bottom, "MOST RECENT", GOLD, state.theme.pill_bg());
        canvas.label(
            after + 1,
            scene_bottom,
            "● record in the last 5 min   ○ idle   ! ended on an error   ↻ stuck ",
            (96, 114, 136),
        );
        for (i, session) in city.sessions.iter().take((strip - 1) as usize).enumerate() {
            let row = scene_bottom + 1 + i as i64;
            let (dot, tint) = session.status(now);
            let chosen = i == state.selected;
            canvas.label(1, row, if chosen { ">" } else { " " }, GOLD);
            canvas.label(3, row, &dot.to_string(), tint);
            canvas.label(
                5,
                row,
                &fit(&city_links::who(session), 16),
                if chosen { BRIGHT } else { MUTED },
            );
            canvas.label(22, row, &fit(district_name(session.project), 18), MUTED);
            let room = (columns - 41 - 7).max(0) as usize;
            let newest = session.newest();
            canvas.label(
                41,
                row,
                &fit(&compact_action(&tidy(&newest.text)), room),
                mix(state.theme.tint(Mark::of(newest).hue()), BRIGHT, 0.35),
            );
            let ago = age(now - session.last);
            canvas.label(columns - 1 - ago.len() as i64, row, &ago, MUTED);
        }
    }
    canvas.label(
        1,
        rows - 1,
        &fit(
            "Space follow · j/k · Enter detail · / search · x filter · t height · z tz · C theme · r replay · [/] day · h strip · ? sources · q quit",
            (columns - 2).max(1) as usize,
        ),
        MUTED,
    );
    canvas.scene_rows()
}

/// The detail view: every session of the day, then every record of the
/// selected session, newest first. Also the layout for small panes.
fn render_flat(
    city: &City<'_>,
    links: &city_links::Links<'_>,
    coverage: &str,
    state: &mut State,
    dims: (usize, usize),
    demo: bool,
    now: f64,
) -> Vec<String> {
    let rows = dims.1 as i64;
    let columns = dims.0;
    let mut canvas = PixelCanvas::new(dims.0, dims.1, PANEL, PANEL);
    header(&mut canvas, city, state, demo, now);
    let Some(session) = city.sessions.get(state.selected) else {
        canvas.label(
            1,
            2,
            "No recorded work found. Waiting for transcript or archive updates.",
            BRIGHT,
        );
        canvas.label(1, 3, coverage, MUTED);
        canvas.label(1, rows - 1, "f 3D · q quit", MUTED);
        return canvas.rows();
    };

    // Sessions table.
    let listed = city.sessions.len().min(((rows - 7) / 3).max(2) as usize);
    let first = (state.selected + 1).saturating_sub(listed);
    for (line, (i, each)) in city
        .sessions
        .iter()
        .enumerate()
        .skip(first)
        .take(listed)
        .enumerate()
    {
        let row = 1 + line as i64;
        let chosen = i == state.selected;
        let (dot, tint) = each.status(now);
        let ago = age(now - each.last);
        canvas.label(0, row, if chosen { ">" } else { " " }, GOLD);
        canvas.label(1, row, &dot.to_string(), tint);
        canvas.label(3, row, &format!("{ago:>3}"), MUTED);
        canvas.label(
            7,
            row,
            &fit(&city_links::who(each), 14),
            if chosen { BRIGHT } else { MUTED },
        );
        canvas.label(
            22,
            row,
            &fit(district_name(each.project), 16),
            if chosen { BRIGHT } else { MUTED },
        );
        let counts = format!(
            "{}a {}p {}!",
            each.count(|m| !matches!(
                m,
                Mark::Prompt | Mark::Failure | Mark::Receipt | Mark::Event
            )),
            each.count(|m| m == Mark::Prompt),
            each.count(|m| m == Mark::Failure)
        );
        canvas.label(39, row, &counts, MUTED);
        let newest = each.newest();
        canvas.label(
            54,
            row,
            &fit(&tidy(&newest.text), columns.saturating_sub(55)),
            mix(Mark::of(newest).hue(), PANEL, 0.25),
        );
    }
    let below = 1 + listed as i64;
    let sep = format!(
        "── {}/{} · {} · {} · {} records ──",
        state.selected + 1,
        city.sessions.len(),
        session.agent,
        short(session.id),
        session.records.len()
    );
    canvas.label(0, below, &fit(&sep, columns), GOLD);
    let mut extra_meta = Vec::new();
    if let Some(m) = session.model() {
        extra_meta.push(m.to_owned());
    }
    let tok = session.total_tokens();
    if tok > 0 {
        extra_meta.push(format_tokens(tok));
    }
    let dur = session.duration_secs();
    if dur >= 60.0 {
        extra_meta.push(age(dur));
    }
    if let Some(energy) =
        heat::session_energy(&heat::view(&state.heat, &city.day, now), &session.records)
    {
        extra_meta.push(energy.long());
    }
    if !extra_meta.is_empty() {
        let from = 1 + sep.chars().count();
        if from + 2 < columns {
            canvas.label(
                from as i64,
                below,
                &fit(&extra_meta.join(" · "), columns.saturating_sub(from + 1)),
                MUTED,
            );
        }
    }

    // Records of the selected session, newest first.
    let chosen_record = record_index(state, session);
    // A line about the session's links, when the pane has rows to spare.
    let note = city_links::note(city, links, state.selected, columns.saturating_sub(2))
        .filter(|_| rows - below - 6 >= 3);
    let space = (rows - below - 5 - i64::from(note.is_some())).max(1) as usize;
    if let Some(note) = &note {
        canvas.label(1, rows - 5, note, mix(GOLD, MUTED, 0.4));
    }
    let first = (chosen_record + 1).saturating_sub(space);
    for (line, (i, record)) in session
        .records
        .iter()
        .rev()
        .enumerate()
        .skip(first)
        .take(space)
        .enumerate()
    {
        let row = below + 1 + line as i64;
        let mark = Mark::of(record);
        let chosen = i == chosen_record;
        canvas.label(0, row, if chosen { ">" } else { " " }, GOLD);
        canvas.label(2, row, record.at.get(11..19).unwrap_or("?"), MUTED);
        canvas.label(11, row, mark.name(), mark.hue());
        canvas.label(
            18,
            row,
            &fit(&tidy(&record.text), columns.saturating_sub(19)),
            if chosen {
                BRIGHT
            } else {
                mix(mark.hue(), BRIGHT, 0.45)
            },
        );
    }

    // Full text of the selected record, wrapped over two lines, then where it came from.
    let record = session.records[session.records.len() - 1 - chosen_record];
    let wide = columns.saturating_sub(2).max(1);
    let text: Vec<char> = record.text.chars().collect();
    for (line, chunk) in text.chunks(wide).take(2).enumerate() {
        canvas.label(
            1,
            rows - 4 + line as i64,
            &chunk.iter().collect::<String>(),
            BRIGHT,
        );
    }
    let origin = if state.detail {
        format!("Source: {}", record.source)
    } else if state.coverage {
        coverage.to_owned()
    } else {
        format!("Project: {}  Session: {}", session.project, session.id)
    };
    canvas.label(1, rows - 2, &fit(&origin, wide), MUTED);
    canvas.label(
        1,
        rows - 1,
        &fit(
            "j/k record · n/N err/commit · Tab session · / search · x filter · [/] day · Enter source · ? sources · f 3D · q quit",
            wide,
        ),
        MUTED,
    );
    canvas.rows()
}

fn render(
    events: &[Event],
    coverage: &str,
    state: &mut State,
    dims: (usize, usize),
    demo: bool,
    now: f64,
) -> Vec<String> {
    render_sized(events, coverage, state, dims, dims, demo, now)
}

/// Whether the view is the record list rather than the city. Decided from
/// the whole pane, so an alert banner taking a row never flips it (and with
/// it what `j` and `k` do).
fn in_list(state: &State, layout: (usize, usize)) -> bool {
    state.flat || layout.0 < 80 || layout.1 < 20
}

/// The view drawn at `dims`, laid out for the whole pane `layout`.
fn render_sized(
    events: &[Event],
    coverage: &str,
    state: &mut State,
    dims: (usize, usize),
    layout: (usize, usize),
    demo: bool,
    now: f64,
) -> Vec<String> {
    // A replay hands everything below the history and `now` of its cut-off.
    let (events, now, fixed) = replay::window(events, state, now);
    let mut city = city_at(&events, state, now);
    city.fixed = fixed;
    let links = city_links::Links::build(&events, &city, state.links, now);
    let mut rows = if in_list(state, layout) {
        render_flat(&city, &links, coverage, state, dims, demo, now)
    } else {
        render_city(&city, &links, coverage, state, dims, demo, now)
    };
    replay::footer(state, dims, &mut rows);
    rows
}

/// The animation clock. Frames advance the tour and a replay by the time
/// since the last frame; a view that was off screen starts again from its
/// return, so a replay does not leap ahead by the time it was hidden.
struct FrameClock {
    last: Instant,
    shown: bool,
}

impl FrameClock {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            shown: true,
        }
    }

    /// Note whether the view is on screen. Returns `Some(visible)` when
    /// that changed.
    fn sight(&mut self, visible: bool, now: Instant) -> Option<bool> {
        if visible == self.shown {
            return None;
        }
        self.shown = visible;
        if visible {
            self.last = now;
        }
        Some(visible)
    }

    fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.last)
    }

    fn tick(&mut self, now: Instant) {
        self.last = now;
    }
}

fn unix_now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// What a key press asks of the run loop.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Quit,
    Redraw,
    /// The key means nothing here: nothing changed.
    Ignore,
}

/// Jump to the next (+1) or previous (-1) high-signal record (error, commit or prompt).
fn jump_signal(state: &mut State, session: &Session<'_>, forward: bool) {
    let n = session.records.len();
    if n == 0 {
        return;
    }
    let current = record_index(state, session);
    let is_signal = |rev_idx: usize| {
        matches!(
            Mark::of(session.records[n - 1 - rev_idx]),
            Mark::Failure | Mark::Receipt | Mark::Prompt
        )
    };
    let found = if forward {
        ((current + 1)..n)
            .find(|&i| is_signal(i))
            .or_else(|| (0..current).find(|&i| is_signal(i)))
    } else {
        (0..current)
            .rev()
            .find(|&i| is_signal(i))
            .or_else(|| ((current + 1)..n).rev().find(|&i| is_signal(i)))
    };
    if let Some(target) = found {
        state.record = (target > 0).then(|| session.records[n - 1 - target].key.clone());
    }
}

/// Apply one key press to the view state. `in_list` is whether the detail
/// view is on screen, where `j`/`k` and Enter act on records.
fn handle_key(state: &mut State, key: KeyEvent, events: &[Event], in_list: bool) -> Action {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return Action::Quit;
    }
    if state.searching {
        match key.code {
            KeyCode::Esc => {
                state.search.clear();
                state.searching = false;
            }
            KeyCode::Enter => {
                state.searching = false;
            }
            KeyCode::Backspace => {
                state.search.pop();
            }
            KeyCode::Char(c) if !c.is_control() => {
                if state.search.chars().count() < 48 {
                    state.search.push(c);
                }
            }
            _ => return Action::Ignore,
        }
        return Action::Redraw;
    }
    if key.code == KeyCode::Esc && (!state.search.is_empty() || state.filter != Filter::All) {
        state.search.clear();
        state.filter = Filter::All;
        return Action::Redraw;
    }
    if let Some(action) = replay::handle_key(state, key, events) {
        return action;
    }
    if key.modifiers.is_empty() && city_links::toggle(&mut state.links, key.code) {
        return Action::Redraw; // a view toggle, like `h`, leaves the tour flying
    }
    if key.modifiers.is_empty() && heat::toggle(&mut state.heat, key.code) {
        return Action::Redraw;
    }
    if !matches!(
        key.code,
        KeyCode::Char(' ' | '?' | 'h' | 'q' | 'x' | 'z' | 't' | 'C') | KeyCode::Esc
    ) {
        state.tour = false;
    }
    let window = replay::cut(events, state);
    let city = city(&window, state);
    // In the city, only drawn towers can be selected.
    let count = if in_list {
        city.sessions.len()
    } else {
        city.sessions.len().min(MAX_TOWERS)
    };
    let step = |state: &mut State, forward: bool| {
        if count > 0 {
            let current = state.selected.min(count - 1);
            let next = if forward {
                (current + 1) % count
            } else {
                (current + count - 1) % count
            };
            select(state, &city, next);
        }
    };
    let session = city.sessions.get(state.selected);
    let records = |state: &mut State, delta: isize| {
        if let Some(session) = session {
            step_record(state, session, delta);
        }
    };
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
        KeyCode::Char('/') => {
            state.searching = true;
            state.tour = false;
        }
        KeyCode::Char('x') => state.filter = state.filter.next(),
        KeyCode::Char('z') => {
            state.scope = state.scope.next();
            state.day = None;
        }
        KeyCode::Char('t') => state.height_mode = state.height_mode.next(),
        KeyCode::Char('C') => state.theme = state.theme.next(),
        KeyCode::Char('n') if in_list => {
            if let Some(s) = session {
                jump_signal(state, s, true);
            }
        }
        KeyCode::Char('N') if in_list => {
            if let Some(s) = session {
                jump_signal(state, s, false);
            }
        }
        KeyCode::Char(' ') => {
            state.tour = !state.tour;
            state.dwell = 0.0;
        }
        KeyCode::Left => state.yaw = (state.yaw - 0.08).max(-1.1),
        KeyCode::Right => state.yaw = (state.yaw + 0.08).min(1.1),
        KeyCode::Up => state.lift = (state.lift + 2.0).min(60.0),
        KeyCode::Down => state.lift = (state.lift - 2.0).max(-12.0),
        KeyCode::Char('+') | KeyCode::Char('=') => state.dolly = (state.dolly * 0.9).max(0.4),
        KeyCode::Char('-') => state.dolly = (state.dolly * 1.1).min(3.0),
        KeyCode::Char('0') => (state.yaw, state.lift, state.dolly) = (0.0, 0.0, 1.0),
        KeyCode::Char('j') if in_list => records(state, 1),
        KeyCode::Char('k') if in_list => records(state, -1),
        KeyCode::PageDown => records(state, 10),
        KeyCode::PageUp => records(state, -10),
        KeyCode::Char('j') | KeyCode::Tab => step(state, true),
        KeyCode::Char('k') | KeyCode::BackTab => step(state, false),
        KeyCode::Char('[') => step_day(state, &city, 1),
        KeyCode::Char(']') => step_day(state, &city, -1),
        KeyCode::Char('f') => state.flat = !state.flat,
        KeyCode::Enter if in_list => state.detail = !state.detail,
        KeyCode::Enter => state.flat = true,
        KeyCode::Char('h') => state.strip = !state.strip,
        KeyCode::Char('?') => state.coverage = !state.coverage,
        _ => return Action::Ignore,
    }
    Action::Redraw
}

pub fn run(args: &[String]) -> io::Result<()> {
    let mut home_override = false;
    let mut home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    let mut workspace = PathBuf::from(
        std::env::var_os("WORKSPACE").unwrap_or_else(|| "/home/devuser/workspace".into()),
    );
    let mut archive = std::env::var_os("AGENTBOX_EVENT_ARCHIVE_DIR").map(PathBuf::from);
    let (mut demo, mut text, mut json, mut snapshot) = (false, false, false, false);
    let mut alerts_file: Option<PathBuf> = None;
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--activity" => (),
            "--demo" => demo = true,
            "--text" => text = true,
            "--json" => json = true,
            "--snapshot" => snapshot = true,
            "--home" | "--workspace" | "--archive" | "--alerts" => {
                let value = iter.next().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{arg} requires a path"),
                    )
                })?;
                match arg.as_str() {
                    "--home" => {
                        home = value.into();
                        home_override = true;
                    }
                    "--workspace" => workspace = value.into(),
                    "--alerts" => alerts_file = Some(value.into()),
                    _ => archive = Some(value.into()),
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown option: {arg}"),
                ))
            }
        }
    }
    let archive = archive.unwrap_or_else(|| workspace.join(".agentbox/agent-events"));
    let mut collector = Collector::new(home, workspace, archive);
    if !home_override {
        collector = collector.with_env_roots();
    }
    if !demo {
        collector.poll();
    }
    let mut events = if demo {
        crate::activity_data::demo_events()
    } else {
        collector.rows()
    };
    let mut coverage = if demo {
        "Synthetic fixture · no agent files opened".to_string()
    } else {
        collector.coverage()
    };
    let one_shot = text || json || snapshot || !io::stdout().is_terminal();
    if alerts_file.is_some() && one_shot {
        let why = "--alerts applies to the live view, not --text, --json or --snapshot";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
    }
    if text || json || (!snapshot && !io::stdout().is_terminal()) {
        if json {
            println!(
                "{}",
                serde_json::json!({"coverage": coverage, "events": events})
            );
        } else {
            println!("{coverage}");
            let mut previous = String::new();
            for e in &events {
                let branch = format!(
                    "{} / {} / {} / {}",
                    e.at.get(..10).unwrap_or("?"),
                    e.project,
                    e.agent,
                    e.session
                );
                if branch != previous {
                    println!("■ {branch}");
                    previous = branch;
                }
                println!(
                    "  └─ {} {} {}",
                    e.at.get(11..19).unwrap_or("?"),
                    e.kind,
                    e.text
                );
            }
        }
        return Ok(());
    }
    let mut state = State::default();
    if snapshot {
        if !io::stdout().is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--snapshot requires a terminal; use --text or --json for redirected output",
            ));
        }
        for row in render(&events, &coverage, &mut state, (120, 38), demo, unix_now()) {
            println!("{row}");
        }
        return Ok(());
    }
    let mut alerts =
        crate::alerts::Alerts::activity(alerts_file.as_deref(), demo).map_err(io::Error::other)?;
    state.heat = heat::Heat::new(demo);
    let _terminal = crate::Terminal::enter()?;
    let mut next_poll = Instant::now() + POLL;
    let mut dirty = true;
    let mut drawn = Instant::now();
    let mut sight = crate::Sight::new();
    let mut buffer = crate::FrameBuffer::default();
    let mut frames = FrameClock::new(Instant::now());
    // Smooth spring targets for interactive camera steering, zoom and reset.
    let mut cam_target = (state.yaw, state.lift, state.dolly);
    loop {
        if sight.tick() {
            dirty = true;
            next_poll = Instant::now();
        }
        #[cfg(feature = "tgk")]
        sight.probe_graphics()?;
        let visible = sight.visible();
        // Leaving the screen, rules stop: their tmux option must not go stale.
        if frames.sight(visible, Instant::now()) == Some(false) {
            alerts.rest();
        }
        // Off screen, the view neither polls nor draws. The transcripts are
        // append-only logs read from a saved offset, so everything written
        // meanwhile is picked up by the first poll once it is shown again.
        if visible && !demo && Instant::now() >= next_poll {
            collector.poll();
            let updated = collector.rows();
            let new_coverage = collector.coverage();
            dirty |= updated != events || coverage != new_coverage;
            events = updated;
            coverage = new_coverage;
            next_poll = Instant::now() + POLL;
        }
        // Rules see only what this view has read, so like it they rest off screen.
        if visible && alerts.due() {
            dirty |= alerts.observe_activity(&events);
        }
        let now = unix_now();
        dirty |= visible && state.heat.refresh(now);
        let dims = crate::term_dims();
        let in_list = in_list(&state, dims);
        // The tour animates only while the view has the keyboard. Visible but
        // unfocused, it stays current and redraws twice a second.
        let flying = sight.focused() && state.tour && !in_list;
        let playing = sight.focused() && replay::playing(&state);
        let mut settling = false;
        let ease = |cur: &mut f64, target: f64, eps: f64| -> bool {
            let d = target - *cur;
            if d.abs() <= eps {
                *cur = target;
                false
            } else {
                *cur += d * 0.28;
                true
            }
        };
        let elapsed = frames.elapsed(Instant::now());
        if visible && elapsed >= Duration::from_millis(FRAME_MS) {
            let dt = if flying { elapsed.as_secs_f64() } else { 0.0 };
            tour_step(&events, &mut state, dt, now);
            replay::advance(&mut state, &events, elapsed.as_secs_f64());
            settling |= ease(&mut state.yaw, cam_target.0, 0.002);
            settling |= ease(&mut state.lift, cam_target.1, 0.05);
            settling |= ease(&mut state.dolly, cam_target.2, 0.003);
            frames.tick(Instant::now());
        } else {
            settling = (cam_target.0 - state.yaw).abs() > 0.002
                || (cam_target.1 - state.lift).abs() > 0.05
                || (cam_target.2 - state.dolly).abs() > 0.003;
        }
        // A new or resized pane is always drawn once, so it is never blank.
        if buffer.dims != dims
            || visible
                && (dirty
                    || flying
                    || playing
                    || settling
                    || drawn.elapsed() >= Duration::from_millis(500))
        {
            let view = alerts.view_dims(dims);
            let rows = render_sized(&events, &coverage, &mut state, view, dims, demo, now);
            buffer.present_rows(alerts.dress(rows, dims), dims)?;
            dirty = false;
            drawn = Instant::now();
        }
        let wait = match (visible, flying || playing || settling) {
            (false, _) => Duration::from_secs(2),
            (true, true) => Duration::from_millis(FRAME_MS),
            (true, false) => Duration::from_millis(250),
        };
        if !event::poll(wait)? {
            continue;
        }
        match event::read()? {
            Input::Resize(..) => dirty = true,
            Input::FocusGained => {
                if sight.focus(true) {
                    next_poll = Instant::now(); // catch up straight away
                }
                dirty = true;
            }
            Input::FocusLost => {
                sight.focus(false);
            }
            Input::Key(key)
                if key.kind != KeyEventKind::Release && key.code == KeyCode::Char('!') =>
            {
                alerts.toggle_list();
                dirty = true;
            }
            Input::Key(key) if key.kind != KeyEventKind::Release => {
                // Capture current smoothed pose, apply key to targets, then restore current pose so easing glides smoothly.
                let cur = (state.yaw, state.lift, state.dolly);
                (state.yaw, state.lift, state.dolly) = cam_target;
                let action = handle_key(&mut state, key, &events, in_list);
                cam_target = (state.yaw, state.lift, state.dolly);
                (state.yaw, state.lift, state.dolly) = cur;
                match action {
                    Action::Quit => return Ok(()),
                    Action::Redraw => dirty = true,
                    Action::Ignore => (),
                }
            }
            Input::Mouse(m) => {
                let (col, row) = (i64::from(m.column), i64::from(m.row));
                let banner_offset = (dims.1.saturating_sub(alerts.view_dims(dims).1)) as i64;
                let view_row = row - banner_offset;
                match m.kind {
                    MouseEventKind::ScrollUp => {
                        if in_list {
                            let built = city_at(&events, &mut state, now);
                            if let Some(s) = built.sessions.get(state.selected) {
                                step_record(&mut state, s, -3);
                            }
                        } else {
                            state.tour = false;
                            cam_target.2 = (cam_target.2 * 0.9).max(0.4);
                        }
                        dirty = true;
                    }
                    MouseEventKind::ScrollDown => {
                        if in_list {
                            let built = city_at(&events, &mut state, now);
                            if let Some(s) = built.sessions.get(state.selected) {
                                step_record(&mut state, s, 3);
                            }
                        } else {
                            state.tour = false;
                            cam_target.2 = (cam_target.2 * 1.1).min(3.0);
                        }
                        dirty = true;
                    }
                    MouseEventKind::Down(MouseButton::Left) if !in_list => {
                        let (strip_top, strip_n) = state.hit_strip;
                        let clicked = if strip_n > 0
                            && view_row > strip_top
                            && view_row <= strip_top + strip_n as i64
                        {
                            Some((view_row - strip_top - 1) as usize)
                        } else {
                            state
                                .hit_towers
                                .iter()
                                .rev()
                                .find(|(_, c0, r0, c1, r1)| {
                                    col >= *c0 && col <= *c1 && view_row >= *r0 && view_row <= *r1
                                })
                                .map(|(s, ..)| *s)
                        };
                        if let Some(target) = clicked {
                            state.tour = false;
                            if target == state.selected {
                                state.flat = true;
                            } else {
                                let built = city_at(&events, &mut state, now);
                                select(&mut state, &built, target);
                            }
                            dirty = true;
                        }
                    }
                    _ => (),
                }
            }
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_data::demo_events;

    pub(super) fn plain(rows: &[String]) -> String {
        let mut text = String::new();
        for row in rows {
            let mut escape = false;
            for c in row.chars() {
                match (escape, c) {
                    (false, '\x1b') => escape = true,
                    (true, 'm') => escape = false,
                    (false, _) => text.push(c),
                    _ => {}
                }
            }
            text.push('\n');
        }
        text
    }

    fn event(key: usize, at: &str, session: &str, kind: &str, text: &str) -> Event {
        Event {
            key: format!("{key:05}"),
            at: at.into(),
            agent: "claude".into(),
            session: session.into(),
            project: "/work/alpha".into(),
            kind: kind.into(),
            text: text.into(),
            source: "fixture".into(),
            parent: None,
            path: None,
            ..Event::default()
        }
    }

    #[test]
    fn tools_are_classified_by_name() {
        for (text, mark) in [
            ("Bash cargo test", Mark::Shell),
            ("exec_command pwd", Mark::Shell),
            ("Read src/main.rs", Mark::Read),
            ("Grep fn main", Mark::Read),
            ("Edit src/main.rs", Mark::Edit),
            ("apply_patch src/lib.rs", Mark::Edit),
            ("WebSearch rust tui", Mark::Web),
            ("mcp__browser-gpu__click", Mark::Web),
            ("mcp__claude-flow__memory_search focus", Mark::Memory),
            ("Agent review the diff", Mark::Agent),
            ("update_plan", Mark::Tool),
            ("write_stdin session 3", Mark::Shell),
            ("TodoWrite", Mark::Tool),
            ("Write docs/a.md", Mark::Edit),
            ("", Mark::Tool),
        ] {
            assert_eq!(Mark::of_tool(text), mark, "{text}");
        }
    }

    #[test]
    fn sessions_sort_by_recency_and_selection_follows_its_session() {
        let mut events = vec![
            event(0, "2026-01-02T10:00:00.000Z", "old", "prompt", "first"),
            event(1, "2026-01-02T11:00:00.000Z", "new", "tool", "Read a"),
            event(2, "2026-01-01T09:00:00.000Z", "yesterday", "tool", "Read b"),
        ];
        let mut state = State::default();
        let built = city(&events, &mut state);
        assert_eq!((built.days.len(), built.sessions.len()), (2, 2));
        assert_eq!(built.sessions[0].id, "new");
        select(&mut state, &built, 0);
        // The other session records newer work and overtakes it.
        events.push(event(
            3,
            "2026-01-02T12:00:00.000Z",
            "old",
            "tool",
            "Bash ls",
        ));
        let built = city(&events, &mut state);
        assert_eq!(built.sessions[0].id, "old");
        assert_eq!(built.sessions[state.selected].id, "new");
        assert_eq!(built.sessions[0].records.len(), 2);
        assert_eq!(built.sessions[0].newest().text, "Bash ls");

        let mut empty = State {
            selected: usize::MAX,
            ..State::default()
        };
        assert!(city(&[], &mut empty).sessions.is_empty());
        assert_eq!(empty.selected, 0);
    }

    #[test]
    fn huge_sessions_compress_to_a_bounded_tower_that_keeps_errors() {
        let mut events: Vec<_> = (0..5000)
            .map(|i| {
                let at = format!(
                    "2026-01-02T10:{:02}:{:02}.{:03}Z",
                    i / 600,
                    (i / 10) % 60,
                    i % 10
                );
                event(
                    i,
                    &at,
                    "big",
                    "tool",
                    if i % 3 == 0 { "Bash x" } else { "Read y" },
                )
            })
            .collect();
        events[2500].kind = "failure".into();
        events.push(event(
            9000,
            "2026-01-02T09:00:00.000Z",
            "small",
            "tool",
            "Edit z",
        ));
        let mut state = State::default();
        let built = city(&events, &mut state);
        let lay = layout(&built, 1.0);
        let scale = tower_scale(&built, &lay);
        let big = built.sessions.iter().find(|s| s.id == "big").unwrap();
        let floors = bands(big, scale);
        assert!(
            floors.len() as f64 <= TOWER_HEIGHT / MIN_BAND + 1.0,
            "{} floors",
            floors.len()
        );
        let total: f64 = floors.iter().map(|(h, _)| h).sum();
        assert!((total - height_cap(&lay)).abs() < 1e-6);
        assert!(floors.iter().any(|(_, mark)| *mark == Mark::Failure));
        let (ground, towers) = build_scene(
            &built,
            &lay,
            0,
            0.0,
            0.0,
            None,
            HeightMode::Actions,
            Theme::Midnight,
            height_cap(&lay),
        );
        assert!(ground
            .vertices
            .iter()
            .chain(&towers.vertices)
            .all(|v| v.is_finite()));
        // An uncompressed session keeps one floor per run of like records.
        let small = built.sessions.iter().find(|s| s.id == "small").unwrap();
        assert_eq!(bands(small, 1.0), vec![(0.5, Mark::Edit)]);
    }

    #[test]
    fn layout_caps_towers_and_districts() {
        let events: Vec<_> = (0..60)
            .map(|i| {
                let mut e = event(
                    i,
                    &format!("2026-01-02T10:{i:02}:00.000Z"),
                    &format!("s{i}"),
                    "tool",
                    "Read",
                );
                e.project = format!("/work/p{}", i % 12);
                e
            })
            .collect();
        let built = city(&events, &mut State::default());
        let lay = layout(&built, 1.0);
        assert_eq!(
            (lay.towers.len(), lay.hidden),
            (MAX_TOWERS, 60 - MAX_TOWERS)
        );
        assert_eq!(lay.districts.len(), MAX_DISTRICTS);
        assert_eq!(lay.districts[MAX_DISTRICTS - 1].name, "other projects");
        for tower in &lay.towers {
            assert!(tower.x.abs() <= lay.width / 2.0 && tower.z.abs() <= lay.depth / 2.0);
        }
        assert_eq!(district_name("/home/u/workspace/agentbox/"), "agentbox");
        assert_eq!(district_name("?"), "unknown");
    }

    #[test]
    fn city_names_districts_and_describes_the_selection() {
        let events = demo_events();
        let now = unix_now();
        let mut state = State::default();
        let rows = render(&events, "fixture", &mut state, (165, 35), true, now);
        assert_eq!(rows.len(), 35);
        let text = plain(&rows);
        let built = city(&events, &mut state);
        for name in built.sessions.iter().map(|s| district_name(s.project)) {
            assert!(text.contains(name), "district {name} unnamed");
        }
        let chosen = &built.sessions[state.selected];
        assert!(
            text.contains(&fit(&chosen.newest().text, 40)),
            "callout text missing"
        );
        assert!(text.contains("MOST RECENT") && text.contains('●') && text.contains('▀'));
        assert!(text.contains("FOLLOWING LIVE") && text.contains("DEMO"));
        state.strip = false;
        assert!(!plain(&render(
            &events,
            "fixture",
            &mut state,
            (165, 35),
            true,
            now
        ))
        .contains("MOST RECENT"));
    }

    #[test]
    fn flat_view_lists_sessions_and_every_record_of_the_selected_one() {
        let events = demo_events();
        let now = unix_now();
        let mut state = State {
            flat: true,
            ..State::default()
        };
        let text = plain(&render(
            &events,
            "fixture",
            &mut state,
            (120, 40),
            true,
            now,
        ));
        let built = city(&events, &mut state);
        let chosen = &built.sessions[state.selected];
        assert!(text.contains(&format!("{} records", chosen.records.len())));
        assert!(text.contains("Project:"));
        state.detail = true;
        step_record(&mut state, chosen, isize::MAX); // clamps to the oldest record
        let text = plain(&render(
            &events,
            "fixture",
            &mut state,
            (120, 40),
            true,
            now,
        ));
        assert!(text.contains("Source: synthetic demo"));
        assert_eq!(record_index(&state, chosen), chosen.records.len() - 1);
        assert!(text.contains(chosen.records[0].at.get(11..19).unwrap()));
        // Small panes get the same list rather than a cramped city.
        let small = plain(&render(
            &events,
            "fixture",
            &mut State::default(),
            (47, 27),
            true,
            now,
        ));
        assert!(small.contains("records") && !small.contains("MOST RECENT"));
    }

    #[test]
    fn every_size_renders_full_rows_without_panicking() {
        let events = demo_events();
        let now = unix_now();
        for dims in [
            (1, 1),
            (20, 7),
            (30, 8),
            (47, 27),
            (80, 19),
            (80, 20),
            (80, 24),
            (120, 38),
            (512, 180),
        ] {
            for flat in [false, true] {
                for data in [&events[..], &[]] {
                    let mut state = State {
                        flat,
                        yaw: 1.1,
                        dolly: 0.4,
                        ..State::default()
                    };
                    assert_eq!(
                        render(data, "fixture", &mut state, dims, false, now).len(),
                        dims.1
                    );
                }
            }
        }
    }

    #[test]
    fn tour_follows_active_sessions_and_holds_when_paused() {
        let events = demo_events();
        let now = unix_now();
        let mut state = State::default();
        let built = city(&events, &mut state);
        let live: Vec<usize> = (0..built.sessions.len())
            .filter(|&i| now - built.sessions[i].last < LIVE_SECS)
            .collect();
        assert!(live.len() >= 2, "the demo needs several active sessions");
        let mut visited = BTreeSet::new();
        for _ in 0..200 {
            tour_step(&events, &mut state, 0.5, now);
            visited.insert(state.selected);
        }
        assert_eq!(visited.into_iter().collect::<Vec<_>>(), live);
        state.tour = false;
        let held = (state.selected, state.t);
        tour_step(&events, &mut state, 1.0, now);
        assert_eq!(held, (state.selected, state.t));
    }

    #[test]
    fn clipping_bounds_every_polygon_to_camera_and_screen() {
        let events = demo_events();
        let mut state = State::default();
        let built = city(&events, &mut state);
        let lay = layout(&built, 1.0);
        let (_, towers) = build_scene(
            &built,
            &lay,
            0,
            0.0,
            unix_now(),
            None,
            HeightMode::Actions,
            Theme::Midnight,
            height_cap(&lay),
        );
        for eye in [Vec3D::new(0.0, 6.0, 9.0), Vec3D::new(30.0, 20.0, 40.0)] {
            let mut viewport = Viewport::new(
                Transform3D::look_at_lh(eye, Vec3D::ZERO, Vec3D::NEG_Y),
                FOV,
                Vec2D::new(100, 32),
            );
            viewport.character_width_multiplier = 1.0;
            let clipped = clip_scene(towers.clone(), &viewport, (200, 65));
            assert!(!clipped.faces.is_empty());
            for point in clipped.vertices {
                let camera = viewport.camera_transform.transform_point3(point);
                assert!(camera.z >= 2.0 - 1e-8);
                let p = project(&viewport, Transform3D::IDENTITY, point);
                assert!((-1..=201).contains(&p.x) && (-1..=66).contains(&p.y));
            }
        }
    }

    #[test]
    fn the_whole_city_stays_in_frame_at_every_size_sway_and_selection() {
        let many: Vec<_> = (0..60)
            .map(|i| {
                let at = format!("2026-01-02T10:{:02}:00.000Z", i % 60);
                let mut e = event(i, &at, &format!("s{i}"), "tool", "Read");
                e.project = format!("/work/p{}", i % 12);
                e
            })
            .collect();
        let few: Vec<_> = (0..3)
            .map(|i| {
                let at = format!("2026-01-02T10:0{i}:00.000Z");
                event(i, &at, &format!("s{i}"), "tool", "Bash x")
            })
            .collect();
        for events in [demo_events(), many, few] {
            for dims in [
                (80usize, 20usize),
                (120, 38),
                (165, 35),
                (100, 60),
                (90, 180),
                (512, 180),
            ] {
                for selected in [0, 2] {
                    // t = 14.28 and 42.8 put the sway near its two extremes.
                    for t in [0.0, 14.28, 42.8] {
                        let mut state = State {
                            t,
                            ..State::default()
                        };
                        let built = city(&events, &mut state);
                        select(&mut state, &built, selected.min(built.sessions.len() - 1));
                        let rows = render(&events, "fixture", &mut state, dims, false, 0.0);
                        assert_eq!(rows.len(), dims.1);
                        // The same camera render_city uses.
                        let strip = (built.sessions.len().min(5) as i64 + 1).min(dims.1 as i64 / 3);
                        let bottom = dims.1 as i64 - 1 - strip;
                        let (centre, frame) = scene_frame(dims, 2, bottom);
                        let (lay, tallest, fitted) = city_view(&built, 0.0, 0.0, centre, frame);
                        let (width, height) = PixelCanvas::samples_for(dims.0, dims.1);
                        let (width, cell) = (width as i64, height as i64 / dims.1 as i64);
                        let angle = SWAY * (t * 0.11).sin();
                        let viewport = city_camera(tallest, angle, fitted, 0.0, centre);
                        for corner in city_corners(&lay, tallest) {
                            let p = project(&viewport, Transform3D::IDENTITY, corner);
                            assert!(
                                p.x >= 0 && p.x <= width && p.y >= 2 * cell && p.y <= bottom * cell,
                                "{dims:?} t {t} corner {corner:?} at {p:?} outside {width}x{}",
                                bottom * cell
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn days_are_kept_by_date_and_records_by_key() {
        let mut events = vec![
            event(0, "2026-01-01T10:00:00.000Z", "a", "prompt", "old day"),
            event(1, "2026-01-02T10:00:00.000Z", "b", "tool", "Read 1"),
            event(2, "2026-01-02T10:01:00.000Z", "b", "tool", "Read 2"),
            event(3, "2026-01-02T10:02:00.000Z", "b", "tool", "Read 3"),
        ];
        let mut state = State::default();
        let built = city(&events, &mut state);
        assert_eq!(built.day, "2026-01-02");
        step_day(&mut state, &built, -1); // already newest: nothing changes
        assert_eq!(state.day, None);
        step_day(&mut state, &built, 1);
        assert_eq!(state.day.as_deref(), Some("2026-01-01"));
        // A new day arrives at midnight; the chosen day stays put.
        events.push(event(
            4,
            "2026-01-03T00:00:01.000Z",
            "c",
            "tool",
            "Read new",
        ));
        let built = city(&events, &mut state);
        assert_eq!((built.day.as_str(), built.index), ("2026-01-01", 2));
        step_day(&mut state, &built, 1); // already oldest
        assert_eq!(state.day.as_deref(), Some("2026-01-01"));
        step_day(&mut state, &built, -2);
        assert_eq!(state.day, None, "back to following the newest day");

        // Records: select the second newest, then newer records arrive.
        state.day = Some("2026-01-02".into());
        let built = city(&events, &mut state);
        let session = &built.sessions[0];
        step_record(&mut state, session, 1);
        assert_eq!(state.record.as_deref(), Some("00002"));
        step_record(&mut state, session, 99);
        assert_eq!(
            state.record.as_deref(),
            Some("00001"),
            "clamped to the oldest"
        );
        step_record(&mut state, session, -99);
        assert_eq!(state.record, None, "newest");
        step_record(&mut state, session, 1);
        events.push(event(5, "2026-01-02T10:03:00.000Z", "b", "tool", "Read 4"));
        let built = city(&events, &mut state);
        assert_eq!(
            record_index(&state, &built.sessions[0]),
            2,
            "selection stays on its record"
        );
    }

    #[test]
    fn home_is_shortened_only_as_a_whole_path_prefix() {
        assert_eq!(tidy_home("Read /home/dev/x.rs", "/home/dev"), "Read ~/x.rs");
        assert_eq!(tidy_home("cd /home/dev", "/home/dev"), "cd ~");
        assert_eq!(
            tidy_home("Read /home/devuser/x", "/home/dev"),
            "Read /home/devuser/x"
        );
        assert_eq!(tidy_home("/srv/home/dev/x", "/home/dev"), "/srv/home/dev/x");
        assert_eq!(tidy_home("a=/home/dev/b c", "/home/dev"), "a=~/b c");
    }

    #[test]
    fn a_banner_row_does_not_switch_the_city_to_the_list() {
        let events = crate::activity_data::demo_events();
        let now = unix_now();
        let mut state = State::default();
        // 20 rows is a city; the banner leaves 19 to draw it in.
        assert!(!in_list(&state, (120, 20)));
        let city = plain(&render_sized(
            &events,
            "fixture",
            &mut state,
            (120, 19),
            (120, 20),
            true,
            now,
        ));
        let mut flat = State {
            flat: true,
            ..State::default()
        };
        let list = plain(&render(&events, "fixture", &mut flat, (120, 19), true, now));
        assert_eq!(city.lines().count(), 19);
        assert_ne!(
            city, list,
            "a banner row must not switch the city to the list"
        );
        let narrow = plain(&render(
            &events,
            "fixture",
            &mut State::default(),
            (120, 19),
            true,
            now,
        ));
        assert_eq!(narrow, list, "a pane of 19 rows is the list");
    }

    #[test]
    fn a_view_back_on_screen_animates_from_its_return_not_from_when_it_left() {
        let start = Instant::now();
        let mut frames = FrameClock::new(start);
        let hidden = start + Duration::from_secs(1);
        assert_eq!(frames.sight(false, hidden), Some(false));
        assert_eq!(frames.sight(false, hidden + Duration::from_secs(5)), None);
        let back = start + Duration::from_secs(3600);
        assert_eq!(frames.sight(true, back), Some(true));
        assert_eq!(frames.elapsed(back), Duration::ZERO);
        let next = back + Duration::from_millis(55);
        assert_eq!(frames.elapsed(next), Duration::from_millis(55));
        frames.tick(next);
        assert_eq!(frames.elapsed(next), Duration::ZERO);
    }

    #[test]
    fn a_merged_floor_with_an_error_and_a_commit_shows_both() {
        let events: Vec<_> = (0..4)
            .map(|i| {
                let kind = ["failure", "receipt", "tool", "tool"][i];
                event(
                    i,
                    &format!("2026-01-02T10:00:0{i}.000Z"),
                    "s",
                    kind,
                    "Read x",
                )
            })
            .collect();
        let built = city(&events, &mut State::default());
        let floors = bands(&built.sessions[0], 0.1); // everything merges into one floor
        let marks: Vec<Mark> = floors.iter().map(|(_, m)| *m).collect();
        assert_eq!(marks, vec![Mark::Failure, Mark::Receipt]);
        let total: f64 = floors.iter().map(|(h, _)| h).sum();
        assert!((total - (0.4 + 0.4 + 0.5 + 0.5) * 0.1).abs() < 1e-9);
    }

    #[test]
    fn a_stuck_session_is_marked_in_the_strip_and_the_list_at_every_size() {
        // The demo's 77e385bc session repeats one failing command three times.
        let events = demo_events();
        let now = unix_now();
        for (dims, flat) in [
            ((120, 38), false),
            ((165, 35), false),
            ((200, 65), false),
            ((47, 27), true),
            ((80, 24), true),
            ((120, 40), true),
        ] {
            let mut state = State {
                flat,
                ..State::default()
            };
            let text = plain(&render(&events, "fixture", &mut state, dims, true, now));
            let marked: Vec<&str> = text.lines().filter(|l| l.contains('↻')).collect();
            assert!(
                marked.iter().any(|l| l.contains("codex")),
                "{dims:?} flat={flat}: no stuck marker on the codex session"
            );
            let stuck_rows = marked.iter().filter(|l| !l.contains("stuck")).count();
            assert_eq!(stuck_rows, 1, "{dims:?}: only the stuck session is marked");
        }
    }

    #[test]
    fn subagent_anchors_to_parent_district_and_many_projects_use_two_row_campus() {
        // A subagent whose cwd changed to another project still lands in its parent's district.
        let mut events = vec![
            event(0, "2026-01-02T10:05:00.000Z", "p1", "tool", "Read a"),
            event(1, "2026-01-02T10:06:00.000Z", "p1/kid", "tool", "Read b"),
        ];
        events[0].project = "/work/alpha".into();
        events[1].project = "/work/other".into();
        events[1].parent = Some("p1".into());
        let built = city(&events, &mut State::default());
        let lay = layout(&built, 1.0);
        assert_eq!(lay.districts.len(), 1, "subagent stayed in parent district");
        assert_eq!(lay.districts[0].name, "alpha");

        // Six projects wrap into two campus rows (front and back z bands).
        let six: Vec<_> = (0..6)
            .map(|i| {
                let mut e = event(
                    i,
                    &format!("2026-01-02T10:{i:02}:00.000Z"),
                    &format!("s{i}"),
                    "tool",
                    "Read a",
                );
                e.project = format!("/work/p{i}");
                e
            })
            .collect();
        let built = city(&six, &mut State::default());
        let lay = layout(&built, 1.0);
        assert_eq!(lay.districts.len(), 6);
        assert!(
            lay.districts[0].front > lay.districts[5].front,
            "districts wrap into front and back rows"
        );
    }

    #[test]
    fn search_filter_signal_jump_and_coverage_coexist_cleanly() {
        let events = demo_events();
        let now = unix_now();
        let mut state = State::default();
        // Search filters down to VisionFlow sessions only.
        assert_eq!(
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
                &events,
                false
            ),
            Action::Redraw
        );
        for c in "VisionFlow".chars() {
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                &events,
                false,
            );
        }
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &events,
            false,
        );
        let built = city_at(&events, &mut state, now);
        assert!(!built.sessions.is_empty());
        assert!(built
            .sessions
            .iter()
            .all(|s| s.project.contains("VisionFlow")));
        // Esc clears search before quitting.
        assert_eq!(
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
                &events,
                false
            ),
            Action::Redraw
        );
        assert!(state.search.is_empty());

        // Coverage (?) leaves row 2 overlay key intact.
        state.coverage = true;
        let text = plain(&render(
            &events,
            "Sources: demo | 1 files",
            &mut state,
            (165, 35),
            true,
            now,
        ));
        assert!(text.contains("Sources: demo") && text.contains("delegation 1"));

        // `n` jumps directly to a high-signal record (error/commit/prompt) in detail view.
        let mut list = State {
            flat: true,
            ..State::default()
        };
        let built = city_at(&events, &mut list, now);
        let s = &built.sessions[0];
        jump_signal(&mut list, s, true);
        let idx = record_index(&list, s);
        let rec = s.records[s.records.len() - 1 - idx];
        assert!(matches!(
            Mark::of(rec),
            Mark::Failure | Mark::Receipt | Mark::Prompt
        ));
    }
}
