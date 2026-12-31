//! "How long until R-007 ships?" Monte Carlo over the board's open tickets.
//!
//! One run of the simulation:
//! 1. Every open task gets a duration, drawn from a finished ticket of the
//!    same size: its agent time (worker busy) and its time waiting on you
//!    (worker free, ticket blocked). Time already spent is subtracted.
//!    Under `min_samples` finished tickets of a size, the guesses in
//!    `[forecast]` are used instead (spread ×0.5–×2) and the forecast is
//!    marked low confidence. The guesses move with how fast finished tickets
//!    of any size went (`Pace`), so a new project isn't hours off for long.
//! 2. Tickets are handed to `max_parallel` workers in the scheduler's order,
//!    each starting once its dependencies are done.
//! 3. A request finishes when its last child does.
//!
//! Do that `runs` times; P50/P85 of the finish times are the ETAs. The seed
//! is fixed, so the same board always gives the same forecast (no jitter in
//! the UI, stable tests). Requests still being refined have no tasks yet, so
//! no ETA until their spec is approved.
//!
//! Every request's first forecast (right after fan-out) is recorded in
//! `.dibber/forecasts.jsonl`, so forecast vs. actual can be compared later.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{DIBBER_DIR, ForecastConfig, PriorityConfig};
use crate::metrics::{TicketHistory, TimeSplit};
use crate::priority;
use crate::ticket::{Kind, Size, Status, Ticket};

/// When something is likely done, counted from `Forecast::at`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Eta {
    pub p50_secs: f64,
    pub p85_secs: f64,
    /// Expected part of it spent waiting on you (summed over its tickets).
    pub human_secs: f64,
}

/// The latest forecast: an estimated finish for each open ticket and request.
#[derive(Clone, Debug, PartialEq)]
pub struct Forecast {
    pub at: DateTime<Utc>,
    /// Ticket or request id -> ETA. Only open, scheduled work has one.
    pub etas: BTreeMap<String, Eta>,
    /// Some ticket's size had too little history; guesses were used.
    pub low_confidence: bool,
    /// Finished tickets per size, i.e. how much history there is.
    pub history: BTreeMap<Size, usize>,
    /// Where every ticket's time has gone so far.
    pub splits: BTreeMap<String, TimeSplit>,
    /// Past request forecasts and how long those requests actually took.
    pub checks: Vec<Check>,
}

/// A request's first forecast, kept to compare with what happened.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Record {
    pub ticket: String,
    pub at: DateTime<Utc>,
    pub p50_secs: f64,
    pub p85_secs: f64,
    pub low_confidence: bool,
}

/// A past forecast compared with what actually happened.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub record: Record,
    /// From the forecast until done; None while still open.
    pub actual_secs: Option<f64>,
}

// ---------------------------------------------------------------------------
// The simulation
// ---------------------------------------------------------------------------

/// One open task, ready for simulating.
struct Item {
    id: String,
    size: Size,
    spent: TimeSplit,
    /// Past review: only waiting on you (merge review / PR) is left.
    agent_done: bool,
    /// Indices of open tickets it waits for.
    deps: Vec<usize>,
}

/// Everything not in these is either not work yet (backlog, refining) or over.
fn is_open_work(t: &Ticket) -> bool {
    t.meta.kind != Kind::Request && !matches!(t.meta.status, Status::Backlog | Status::Done | Status::Dismissed)
}

/// The scheduler's order: running first, then finishing work before new work.
fn rank(s: Status) -> u8 {
    match s {
        Status::InProgress | Status::InReview => 0,
        Status::Review => 1,
        Status::ChangesRequested => 2,
        Status::Todo => 3,
        _ => 4,
    }
}

/// (agent, human) seconds of finished tickets, per size.
type Pool = BTreeMap<Size, Vec<(f64, f64)>>;

/// How this project compares with the guesses in `[forecast]`, from finished
/// tickets of every size: 0.25 = four times as fast. The model, the machine and
/// you set the speed, and they are the same for a small ticket and a large one,
/// so the first small one says something about the large ones too.
#[derive(Clone, Copy, Debug)]
struct Pace {
    agent: f64,
    human: f64,
}

impl Pace {
    fn of(pool: &Pool, cfg: &ForecastConfig) -> Self {
        let ratio = |secs: f64, guess: f64| (secs / (guess * 60.0).max(1.0)).clamp(0.05, 20.0).ln();
        // The guess counts as one more ticket: a single fast one doesn't settle it.
        let mean = |logs: Vec<f64>| (logs.iter().sum::<f64>() / (logs.len() as f64 + 1.0)).exp();
        let done = || pool.iter().flat_map(|(size, all)| all.iter().map(|done| (*size, *done)));
        Self {
            agent: mean(done().map(|(size, (agent, _))| ratio(agent, cfg.agent_minutes(size))).collect()),
            human: mean(done().map(|(_, (_, human))| ratio(human, cfg.human_minutes)).collect()),
        }
    }
}

fn finished(hist: &BTreeMap<String, TicketHistory>) -> Pool {
    let mut pool = Pool::new();
    for h in hist.values() {
        if let (Some(size), Some(_), false) = (h.size, h.done, h.kind == Kind::Request) {
            pool.entry(size).or_default().push((h.split.agent_secs, h.split.human_secs));
        }
    }
    pool
}

/// Forecast when open work will finish, by simulating the history many times.
pub fn forecast(
    board: &[Ticket],
    hist: &BTreeMap<String, TicketHistory>,
    cfg: &ForecastConfig,
    prio: &PriorityConfig,
    workers: usize,
    now: DateTime<Utc>,
) -> Forecast {
    let pool = finished(hist);
    let pace = Pace::of(&pool, cfg);

    let mut open: Vec<&Ticket> = board.iter().filter(|t| is_open_work(t)).collect();
    // The scheduler's order, so ETAs follow what will actually run first.
    open.sort_by(|a, b| rank(a.meta.status).cmp(&rank(b.meta.status)).then_with(|| priority::order(a, b, prio)));
    let index: BTreeMap<&str, usize> = open.iter().enumerate().map(|(i, t)| (t.id(), i)).collect();
    let items: Vec<Item> = open
        .iter()
        .map(|t| Item {
            id: t.id().to_string(),
            size: t.meta.size.unwrap_or(Size::M),
            spent: hist.get(t.id()).map(|h| h.split).unwrap_or_default(),
            agent_done: matches!(t.meta.status, Status::MergeReview | Status::Merging),
            deps: t.meta.depends_on.iter().filter_map(|d| index.get(d.as_str()).copied()).collect(),
        })
        .collect();
    let low_confidence = items.iter().any(|i| pool.get(&i.size).map_or(0, Vec::len) < cfg.min_samples);

    // Requests being worked on: their open children.
    let requests: Vec<(String, Vec<usize>)> = board
        .iter()
        .filter(|t| t.meta.kind == Kind::Request && t.meta.status == Status::FannedOut)
        .map(|r| {
            let kids = open
                .iter()
                .enumerate()
                .filter(|(_, t)| t.meta.parent.as_deref() == Some(r.id()))
                .map(|(i, _)| i)
                .collect();
            (r.id().to_string(), kids)
        })
        .filter(|(_, kids): &(String, Vec<usize>)| !kids.is_empty())
        .collect();

    let runs = cfg.runs.max(1);
    let mut rng = Rng(0x00d1_bb3e_2024);
    let mut finishes = vec![Vec::with_capacity(runs); items.len()];
    let mut humans = vec![0.0; items.len()];
    let mut req_finishes = vec![Vec::with_capacity(runs); requests.len()];
    for _ in 0..runs {
        let (finish, human) = simulate(&items, &pool, pace, cfg, workers.max(1), &mut rng);
        for (i, f) in finish.iter().enumerate() {
            finishes[i].push(*f);
            humans[i] += human[i];
        }
        for (r, (_, kids)) in requests.iter().enumerate() {
            req_finishes[r].push(kids.iter().map(|&k| finish[k]).fold(0.0, f64::max));
        }
    }

    let mut etas = BTreeMap::new();
    for (i, item) in items.iter().enumerate() {
        etas.insert(item.id.clone(), eta(&mut finishes[i], humans[i] / runs as f64));
    }
    for (r, (id, kids)) in requests.iter().enumerate() {
        let human = kids.iter().map(|&k| humans[k]).sum::<f64>() / runs as f64;
        etas.insert(id.clone(), eta(&mut req_finishes[r], human));
    }

    Forecast {
        at: now,
        etas,
        low_confidence,
        history: pool.iter().map(|(s, v)| (*s, v.len())).collect(),
        splits: hist.iter().map(|(id, h)| (id.clone(), h.split)).collect(),
        checks: vec![],
    }
}

/// One possible future: (finish time, time waiting on you) per item, in seconds from now.
fn simulate(
    items: &[Item],
    pool: &Pool,
    pace: Pace,
    cfg: &ForecastConfig,
    workers: usize,
    rng: &mut Rng,
) -> (Vec<f64>, Vec<f64>) {
    let n = items.len();
    let mut free_at = vec![0.0_f64; workers];
    let mut finish = vec![0.0; n];
    let mut human = vec![0.0; n];
    let mut placed = vec![false; n];
    for _ in 0..n {
        // Highest-ranked ticket whose dependencies are placed (any, if deps loop).
        let ready = |i: &usize| !placed[*i] && items[*i].deps.iter().all(|d| placed[*d]);
        let i = (0..n).find(ready).or_else(|| (0..n).find(|i| !placed[*i])).unwrap();
        let item = &items[i];
        placed[i] = true;

        let (agent, wait) = draw(item.size, pool, pace, cfg, rng);
        let agent = if item.agent_done { 0.0 } else { remaining(agent, item.spent.agent_secs) };
        let wait = remaining(wait, item.spent.human_secs);
        let deps_done = item.deps.iter().map(|&d| finish[d]).fold(0.0, f64::max);

        let agent_end = if agent > 0.0 {
            // The worker that frees up first takes it.
            let w = (0..workers).min_by(|a, b| free_at[*a].total_cmp(&free_at[*b])).unwrap();
            let start = free_at[w].max(deps_done);
            free_at[w] = start + agent;
            start + agent
        } else {
            deps_done
        };
        // Waiting on you doesn't hold a worker.
        finish[i] = agent_end + wait;
        human[i] = wait;
    }
    (finish, human)
}

/// (agent, human) seconds for one ticket of this size.
fn draw(size: Size, pool: &Pool, pace: Pace, cfg: &ForecastConfig, rng: &mut Rng) -> (f64, f64) {
    match pool.get(&size) {
        Some(samples) if samples.len() >= cfg.min_samples => samples[rng.below(samples.len())],
        _ => (
            cfg.agent_minutes(size) * 60.0 * pace.agent * rng.spread(),
            cfg.human_minutes * 60.0 * pace.human * rng.spread(),
        ),
    }
}

/// What's left of a drawn duration after `spent`. Already past it? Then
/// it's running long: guess another quarter of the time spent so far.
fn remaining(drawn: f64, spent: f64) -> f64 {
    if drawn > spent { drawn - spent } else { spent * 0.25 }
}

fn eta(samples: &mut [f64], human_secs: f64) -> Eta {
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() as f64 - 1.0) * q).round() as usize];
    Eta { p50_secs: at(0.5), p85_secs: at(0.85), human_secs }
}

/// splitmix64: tiny, fast, and good enough for sampling. No dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, n: usize) -> usize {
        (self.unit() * n as f64) as usize % n
    }

    /// A multiplier between 0.5 and 2, as likely to halve as to double.
    fn spread(&mut self) -> f64 {
        (2f64.ln() * (2.0 * self.unit() - 1.0)).exp()
    }
}

// ---------------------------------------------------------------------------
// Expected effort per size (for weighting, not dates)
// ---------------------------------------------------------------------------

/// How much agent time one ticket of each size usually takes: the median of
/// finished tickets of that size once there are `min_samples` of them, else
/// the `[forecast]` guess at this project's pace. Unsized tickets count as M.
#[derive(Clone, Debug, PartialEq)]
pub struct Estimates {
    per_size: BTreeMap<Size, f64>,
}

impl Estimates {
    /// Typical agent time per size from finished tickets, or the configured defaults.
    pub fn new(hist: &BTreeMap<String, TicketHistory>, cfg: &ForecastConfig) -> Self {
        let mut per_size = BTreeMap::new();
        let pool = finished(hist);
        let pace = Pace::of(&pool, cfg);
        for size in [Size::XS, Size::S, Size::M, Size::L] {
            let mut done: Vec<f64> = pool.get(&size).into_iter().flatten().map(|(agent, _)| *agent).collect();
            let secs = if done.len() >= cfg.min_samples.max(1) {
                done.sort_by(f64::total_cmp);
                done[done.len() / 2]
            } else {
                cfg.agent_minutes(size) * 60.0 * pace.agent
            };
            per_size.insert(size, secs);
        }
        Self { per_size }
    }

    /// The guesses alone (no history), e.g. for a project not read yet.
    pub fn guesses(cfg: &ForecastConfig) -> Self {
        Self::new(&BTreeMap::new(), cfg)
    }

    /// Typical agent seconds for a ticket of `size` (medium when unset).
    pub fn agent_secs(&self, size: Option<Size>) -> f64 {
        self.per_size.get(&size.unwrap_or(Size::M)).copied().unwrap_or(0.0)
    }
}

// ---------------------------------------------------------------------------
// Forecast vs. actual
// ---------------------------------------------------------------------------

/// Where forecast records are kept.
pub fn records_path(repo: &Path) -> PathBuf {
    repo.join(DIBBER_DIR).join("forecasts.jsonl")
}

/// Read the saved forecast records.
pub fn load_records(repo: &Path) -> Vec<Record> {
    std::fs::read_to_string(records_path(repo))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Add a forecast record.
pub fn append_record(repo: &Path, r: &Record) -> Result<()> {
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(records_path(repo))?;
    writeln!(f, "{}", serde_json::to_string(r)?)?;
    Ok(())
}

/// Pair each recorded forecast with how long the request actually took.
pub fn checks(records: Vec<Record>, hist: &BTreeMap<String, TicketHistory>) -> Vec<Check> {
    records
        .into_iter()
        .map(|record| {
            let done = hist.get(&record.ticket).and_then(|h| h.done);
            let actual_secs = done.map(|d| ((d - record.at).num_seconds() as f64).max(0.0));
            Check { record, actual_secs }
        })
        .collect()
}

/// "3h10m", "45m", "2d4h": short and human.
pub fn human_duration(secs: f64) -> String {
    if secs < 60.0 {
        return "<1m".into();
    }
    let m = (secs / 60.0).round() as i64;
    match m {
        1..60 => format!("{m}m"),
        60..1440 if m % 60 == 0 => format!("{}h", m / 60),
        60..1440 => format!("{}h{}m", m / 60, m % 60),
        _ if (m % 1440) / 60 == 0 => format!("{}d", m / 1440),
        _ => format!("{}d{}h", m / 1440, (m % 1440) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: f64 = 60.0;

    fn task(id: &str, size: Size, status: Status) -> Ticket {
        let mut t = Ticket::new(id, id, Kind::Task, status);
        t.meta.size = Some(size);
        t
    }

    /// `n` finished S tickets that each took 20m of agent time and 10m of yours.
    fn history(n: usize) -> BTreeMap<String, TicketHistory> {
        (0..n)
            .map(|i| {
                let h = TicketHistory {
                    kind: Kind::Task,
                    size: Some(Size::S),
                    status: Status::Done,
                    split: TimeSplit { agent_secs: 20.0 * MIN, queue_secs: 5.0 * MIN, human_secs: 10.0 * MIN },
                    created: Utc::now(),
                    coder_runs: 1,
                    done: Some(Utc::now()),
                };
                (format!("T-9{i:02}"), h)
            })
            .collect()
    }

    fn cfg() -> ForecastConfig {
        ForecastConfig { runs: 500, ..ForecastConfig::default() }
    }

    #[test]
    fn one_worker_does_tickets_one_after_another() {
        let mut board = vec![task("T-001", Size::S, Status::Todo), task("T-002", Size::S, Status::Todo)];
        let mut r = Ticket::new("R-001", "epic", Kind::Request, Status::FannedOut);
        r.meta.status = Status::FannedOut;
        board[0].meta.parent = Some("R-001".into());
        board[1].meta.parent = Some("R-001".into());
        board.push(r);

        let f = forecast(&board, &history(5), &cfg(), &PriorityConfig::default(), 1, Utc::now());
        assert!(!f.low_confidence);
        assert_eq!(f.etas["T-001"].p50_secs, 30.0 * MIN); // 20m work + 10m waiting on you
        // The worker is free during your 10m, so T-002 starts at 20m.
        assert_eq!(f.etas["T-002"].p85_secs, 50.0 * MIN);
        assert_eq!(f.etas["R-001"], Eta { p50_secs: 50.0 * MIN, p85_secs: 50.0 * MIN, human_secs: 20.0 * MIN });

        // Two workers: both at once.
        let f = forecast(&board, &history(5), &cfg(), &PriorityConfig::default(), 2, Utc::now());
        assert_eq!(f.etas["R-001"].p50_secs, 30.0 * MIN);
    }

    #[test]
    fn dependencies_and_time_already_spent_count() {
        let mut board = vec![task("T-001", Size::S, Status::InProgress), task("T-002", Size::S, Status::Todo)];
        board[1].meta.depends_on = vec!["T-001".into()];
        let mut hist = history(5);
        let mut running = hist["T-900"].clone();
        running.status = Status::InProgress;
        running.done = None;
        running.split = TimeSplit { agent_secs: 15.0 * MIN, ..TimeSplit::default() };
        hist.insert("T-001".into(), running);

        let f = forecast(&board, &hist, &cfg(), &PriorityConfig::default(), 2, Utc::now());
        assert_eq!(f.etas["T-001"].p50_secs, 15.0 * MIN); // 5m left + 10m review
        assert_eq!(f.etas["T-002"].p50_secs, 45.0 * MIN); // waits for T-001 despite a free worker
        assert_eq!(f.splits["T-001"].agent_secs, 15.0 * MIN);
    }

    #[test]
    fn cold_start_uses_guesses_and_says_so() {
        let board = vec![task("T-001", Size::M, Status::Todo)];
        let f = forecast(&board, &history(5), &cfg(), &PriorityConfig::default(), 1, Utc::now());
        assert!(f.low_confidence, "no M history yet");
        let e = f.etas["T-001"];
        // Guess: 60m work + 30m yours, each ×0.5–×2.
        assert!(e.p50_secs > 45.0 * MIN && e.p50_secs < 180.0 * MIN, "{e:?}");
        assert!(e.p85_secs > e.p50_secs);
        assert_eq!(
            forecast(&board, &history(5), &cfg(), &PriorityConfig::default(), 1, f.at),
            f,
            "same board, same forecast"
        );
    }

    #[test]
    fn the_first_finished_tickets_move_the_guesses_for_every_size() {
        let board = vec![task("T-001", Size::M, Status::Todo)];
        // Small tickets that took a tenth of what `[forecast]` says.
        let fast = |n: usize| {
            let mut h = history(n);
            for t in h.values_mut() {
                t.split.agent_secs = cfg().agent_minutes(Size::S) * MIN / 10.0;
                t.split.human_secs = cfg().human_minutes * MIN / 10.0;
            }
            h
        };
        let p50 =
            |n| forecast(&board, &fast(n), &cfg(), &PriorityConfig::default(), 1, Utc::now()).etas["T-001"].p50_secs;
        let (none, one, four) = (p50(0), p50(1), p50(4));
        assert!(one < none / 2.0 && one > none / 5.0, "one ticket counts, but doesn't settle it: {none} {one}");
        assert!(four < none / 5.0 && four > none / 10.0, "{none} {four}");
        let m = |n| Estimates::new(&fast(n), &cfg()).agent_secs(Some(Size::M));
        assert_eq!(m(0), cfg().agent_minutes(Size::M) * MIN);
        assert!(m(4) < m(1) && m(1) < m(0));
        assert!(forecast(&board, &fast(9), &cfg(), &PriorityConfig::default(), 1, Utc::now()).low_confidence);
    }

    #[test]
    fn checks_pair_forecasts_with_actuals() {
        let at = Utc::now() - chrono::Duration::hours(3);
        let rec = Record { ticket: "R-001".into(), at, p50_secs: 0.0, p85_secs: 0.0, low_confidence: true };
        let mut hist = history(1);
        let mut req = hist["T-900"].clone();
        req.done = Some(at + chrono::Duration::hours(2));
        hist.insert("R-001".into(), req);
        let c = checks(vec![rec.clone(), Record { ticket: "R-002".into(), ..rec }], &hist);
        assert_eq!(c[0].actual_secs, Some(7200.0));
        assert_eq!(c[1].actual_secs, None);
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(human_duration(30.0), "<1m");
        assert_eq!(human_duration(45.0 * MIN), "45m");
        assert_eq!(human_duration(190.0 * MIN), "3h10m");
        assert_eq!(human_duration(120.0 * MIN), "2h");
        assert_eq!(human_duration(52.0 * 60.0 * MIN), "2d4h");
    }
}
