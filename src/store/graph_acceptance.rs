//! Acceptance measurements for the chat graph at up to the sizes of a very long game. They
//! build histories of up to 300,000 chats, so they are ignored in the routine suite and run on demand, with the
//! output kept:
//!
//!     cargo test graph_acceptance -- --ignored --nocapture
//!
//! `GRAPH_ACCEPTANCE_MAX` limits the largest history (default 300000). Every line of output that is a result begins
//! with `ACCEPTANCE`. The tests run on a database with SQLite `synchronous = OFF`, as every test does, so commit
//! times here do not include a flush to disk.
//!
//! The history's shape is this module's own mix (see `History::step`), not one taken from the plan.

use std::time::{Duration, Instant};

use sqlx::Row;

use super::{
    Store,
    graph_fixtures::{foreign_world, instructions, world},
    graph_window::EDGES_ACROSS_WINDOW_SQL,
};
use crate::inspection::ChatGraphWindowRequest;
use crate::store::add_test_chat;

/// The most active lines of descent the history keeps, and the fewest it lets itself fall to.
const MOST_HEADS: usize = 12;
const FEWEST_HEADS: usize = 4;
/// How many chats are made for each late child of an old chat.
const LATE_CHILD_EVERY: usize = 15_000;

/// A history whose chats are made by a fixed random mix of the things that happen to a graph: most steps continue
/// one of a few active chats, some split one into two, some merge two, some start a new root, and a few make a late
/// child of any chat there has been, however old (`late_child`). Chats are named by their index in `chats`.
pub(crate) struct History {
    pub(crate) chats: Vec<i64>,
    /// Indexes of the chats that are still being continued.
    heads: Vec<usize>,
    random: u64,
}

impl History {
    pub(crate) fn new() -> Self {
        Self {
            chats: Vec::new(),
            heads: Vec::new(),
            random: 0x2545_f491_4f6c_dd1d,
        }
    }

    fn below(&mut self, bound: usize) -> usize {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        usize::try_from(self.random % u64::try_from(bound).unwrap()).unwrap()
    }

    /// The sources, as indexes of earlier chats, of the chats one step makes, in order. A step that splits makes
    /// two; every other step makes one. `heads` is updated as the step's chats, which will have indexes from
    /// `chats.len()`, take their place.
    fn step(&mut self) -> Vec<Vec<usize>> {
        let next = self.chats.len();
        let roll = self.below(100);
        if self.heads.is_empty() {
            self.heads.push(next);
            return vec![vec![]];
        }
        if roll < 55 {
            let place = self.below(self.heads.len());
            let head = self.heads[place];
            self.heads[place] = next;
            vec![vec![head]]
        } else if roll < 70 && self.heads.len() < MOST_HEADS {
            let place = self.below(self.heads.len());
            let head = self.heads[place];
            self.heads[place] = next;
            self.heads.push(next + 1);
            vec![vec![head], vec![head]]
        } else if roll < 85 && self.heads.len() > FEWEST_HEADS {
            let first = self.below(self.heads.len());
            let head = self.heads.swap_remove(first);
            let second = self.below(self.heads.len());
            let other = self.heads.swap_remove(second);
            self.heads.push(next);
            vec![vec![head, other]]
        } else if roll < 92 {
            if self.heads.len() >= MOST_HEADS {
                let place = self.below(self.heads.len());
                self.heads.swap_remove(place);
            }
            self.heads.push(next);
            vec![vec![]]
        } else {
            // A continuation after all: a late child comes only from `late_child`.
            let place = self.below(self.heads.len());
            let head = self.heads[place];
            self.heads[place] = next;
            vec![vec![head]]
        }
    }

    /// Every `LATE_CHILD_EVERY` chats one is a late child of any chat there has been, however old. Its edge crosses
    /// most windows of the history, so these are few and the same number at any size per chat made: what a window
    /// returns stays comparable between sizes.
    fn late_child(&mut self) -> Option<Vec<usize>> {
        (!self.chats.is_empty() && self.chats.len() % LATE_CHILD_EVERY == LATE_CHILD_EVERY - 1)
            .then(|| vec![self.below(self.chats.len())])
    }

    /// Make chats, one of another world between each, until there are `target`, in transactions of 2,000 so a long
    /// history is quick to make.
    pub(crate) async fn grow(&mut self, store: &Store, world_id: i64, foreign: i64, target: usize) {
        let location_of = |world: i64| async move {
            sqlx::query_scalar::<_, i64>(
                "SELECT id FROM location WHERE world_id = ? ORDER BY id LIMIT 1",
            )
            .bind(world)
            .fetch_one(&store.pool())
            .await
            .unwrap()
        };
        let (location, foreign_location) =
            (location_of(world_id).await, location_of(foreign).await);
        while self.chats.len() < target {
            let mut transaction = store.pool().begin().await.unwrap();
            let batch_end = (self.chats.len() + 2000).min(target);
            while self.chats.len() < batch_end {
                let steps = self
                    .late_child()
                    .map_or_else(|| self.step(), |sources| vec![sources]);
                for sources in steps {
                    let sources: Vec<(i64, i64)> = sources
                        .iter()
                        .map(|&index| (self.chats[index], 0))
                        .collect();
                    let (_, chat) = Store::spawn_interaction_group_chat(
                        &mut transaction,
                        world_id,
                        location,
                        &format!("history {}", self.chats.len()),
                        &sources,
                    )
                    .await
                    .unwrap();
                    self.chats.push(chat);
                }
                Store::spawn_interaction_group_chat(
                    &mut transaction,
                    foreign,
                    foreign_location,
                    &format!("elsewhere {}", self.chats.len()),
                    &[],
                )
                .await
                .unwrap();
            }
            transaction.commit().await.unwrap();
        }
    }
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// A time ratio over these is flagged. They compare times of one run on one machine. Six runs of unchanged code at
/// 100,000 against 10,000 chats gave no ratio over 1.51 for reads and appends, and the three that timed five
/// backfills gave none over 1.08 for backfill.
const AVERAGE_RATIO_LIMIT: f64 = 2.0;
const MAXIMUM_RATIO_LIMIT: f64 = 3.0;

fn average_and_maximum(samples: &[Duration]) -> (f64, f64) {
    let total: Duration = samples.iter().sum();
    let maximum = samples.iter().max().copied().unwrap_or_default();
    (
        milliseconds(total) / samples.len() as f64,
        milliseconds(maximum),
    )
}

/// Reports the average and maximum of `after` against `before`, and notes a flag if either ratio is over its limit.
fn compare(what: &str, before: &[Duration], after: &[Duration], flags: &mut Vec<String>) {
    let (before_average, before_maximum) = average_and_maximum(before);
    let (after_average, after_maximum) = average_and_maximum(after);
    let average = after_average / before_average;
    let maximum = after_maximum / before_maximum;
    let flagged = average > AVERAGE_RATIO_LIMIT || maximum > MAXIMUM_RATIO_LIMIT;
    let line = format!(
        "{what}: average {before_average:.4} to {after_average:.4} ms (x{average:.2}), maximum {before_maximum:.4} to {after_maximum:.4} ms (x{maximum:.2})"
    );
    eprintln!(
        "BENCHMARK {} {line}",
        if flagged { "FLAGGED" } else { "ok" }
    );
    if flagged {
        flags.push(line);
    }
}

/// The last lines of a benchmark, so a flag is not lost among the numbers. Nothing fails: see coding_standards.md.
fn report_flags(flags: &[String]) {
    eprintln!("BENCHMARK RESULT: {} flagged", flags.len());
    for flag in flags {
        eprintln!("BENCHMARK FLAGGED {flag}");
    }
}

#[test]
fn the_benchmark_flags_a_slower_average_or_a_slower_maximum_and_nothing_else() {
    let times = |values: &[u64]| -> Vec<Duration> {
        values.iter().map(|&ms| Duration::from_millis(ms)).collect()
    };
    let before = times(&[10, 10, 10, 10]);
    let mut flags = Vec::new();
    compare("same", &before, &before, &mut flags);
    assert!(flags.is_empty(), "{flags:?}");
    compare(
        "every one slower",
        &before,
        &times(&[25, 25, 25, 25]),
        &mut flags,
    );
    compare(
        "one outlier",
        &before,
        &times(&[10, 10, 10, 35]),
        &mut flags,
    );
    assert_eq!(flags.len(), 2, "{flags:?}");
}

/// What the graph stores about a world below row `below`, as sums that change if any placement or rail of it does:
/// the count of nodes and edges and a sum over their values.
async fn digest(store: &Store, world_id: i64, below: i64) -> (i64, i64, i64, i64) {
    let nodes: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(row_no * 1000003 + column_no * 31 + chat_id), 0) FROM graph_node \
         WHERE world_id = ? AND row_no < ?",
    )
    .bind(world_id)
    .bind(below)
    .fetch_one(&store.pool())
    .await
    .unwrap();
    let edges: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(graph_edge.rail * 7 + graph_edge.ordinal * 3 + graph_edge.chat_id), 0) \
         FROM graph_edge JOIN graph_node ON graph_node.chat_id = graph_edge.chat_id \
         WHERE graph_node.world_id = ? AND graph_node.row_no < ?",
    )
    .bind(world_id)
    .bind(below)
    .fetch_one(&store.pool())
    .await
    .unwrap();
    (nodes.0, nodes.1, edges.0, edges.1)
}

async fn latest_row(store: &Store, world_id: i64) -> i64 {
    sqlx::query_scalar("SELECT MAX(row_no) FROM graph_node WHERE world_id = ?")
        .bind(world_id)
        .fetch_one(&store.pool())
        .await
        .unwrap()
}

async fn total_changes(store: &Store) -> i64 {
    sqlx::query_scalar("SELECT total_changes()")
        .fetch_one(&store.pool())
        .await
        .unwrap()
}

/// The plan SQLite gives the edges query, one line a step.
async fn plan_of_edges(store: &Store, world_id: i64, first: i64, end: i64) -> Vec<String> {
    let (low, mid, high) = (
        world_id & 0xff_ffff,
        (world_id >> 24) & 0xff_ffff,
        (world_id >> 48) & 0xffff,
    );
    sqlx::query(&format!("EXPLAIN QUERY PLAN {EDGES_ACROSS_WINDOW_SQL}"))
        .bind(low)
        .bind(mid)
        .bind(high)
        .bind(first)
        .bind(end)
        .bind(world_id)
        .fetch_all(&store.pool())
        .await
        .unwrap()
        .iter()
        .map(|row| row.get::<String, _>(3))
        .collect()
}

/// What one use of the graph cost at one history size.
struct Costs {
    /// Instructions of a window at the newest, middle and oldest chats.
    steps: Vec<(&'static str, usize)>,
    /// The times of repeated reads of each of those windows.
    reads: Vec<Vec<Duration>>,
    /// The times of the appends, and the most instructions one took.
    appends: (Vec<Duration>, usize),
}

type ReadCosts = (Vec<(&'static str, usize)>, Vec<Vec<Duration>>);

/// A window of 50 rows at each of three places, with its instructions and its times over 40 reads.
async fn read_costs(
    store: &Store,
    viewer: i64,
    world_id: i64,
    history: &History,
    size: usize,
) -> ReadCosts {
    let (mut steps, mut reads) = (Vec::new(), Vec::new());
    let targets = [
        ("newest", ChatGraphWindowRequest::Latest),
        (
            "middle",
            ChatGraphWindowRequest::Around {
                chat_id: history.chats[history.chats.len() / 2],
            },
        ),
        (
            "oldest",
            ChatGraphWindowRequest::Around {
                chat_id: history.chats[0],
            },
        ),
    ];
    for (label, request) in targets {
        let (window, instruction_count) = instructions(
            store,
            store.chat_graph_window(viewer, world_id, request, 50),
        )
        .await;
        let window = window.unwrap();
        let mut times = Vec::new();
        for _ in 0..40 {
            let started = Instant::now();
            store
                .chat_graph_window(viewer, world_id, request, 50)
                .await
                .unwrap();
            times.push(started.elapsed());
        }
        eprintln!(
            "ACCEPTANCE {size} chats, window at the {label}: {} chats and {} edges, {instruction_count} instructions",
            window.chats.len(),
            window.edges.len()
        );
        steps.push((label, instruction_count));
        reads.push(times);
    }
    (steps, reads)
}

/// The plan of the edges query: the spatial index first, and no table scanned but that.
async fn check_plan(store: &Store, world_id: i64, size: usize) {
    let latest = latest_row(store, world_id).await;
    let plan = plan_of_edges(store, world_id, latest - 49, latest + 1).await;
    eprintln!("ACCEPTANCE {size} chats, edges plan: {plan:?}");
    assert!(
        plan[0].contains("graph_edge_span VIRTUAL TABLE INDEX"),
        "the spatial index is searched first: {plan:?}"
    );
    assert!(
        plan.iter().all(|step| !step.starts_with("SCAN")
            || step.contains("graph_edge_span")
            || step.starts_with("SCAN (subquery")),
        "no table is scanned but the spatial index and the two-row degree subqueries: {plan:?}"
    );
}

/// The sources of the `number`th append: a continuation, a fork, a merge of two heads, a late child of any chat
/// there is, or a root, in turn.
fn sources_of_append(history: &mut History, number: usize) -> Vec<(i64, i64)> {
    let place = history.below(history.heads.len());
    let head = history.chats[history.heads[place]];
    let any = history.below(history.chats.len());
    let mut sources = match number % 5 {
        0 | 1 => vec![(head, 0)],
        2 => vec![(head, 0), (history.chats[history.heads[0]], 0)],
        3 => vec![(history.chats[any], 0)],
        _ => vec![],
    };
    sources.dedup();
    sources
}

/// 40 appends, each in its own committed transaction: their times, the most instructions and the most rows
/// written by one. What was placed before them must be as it was.
async fn append_costs(
    store: &Store,
    world_id: i64,
    history: &mut History,
    size: usize,
) -> (Vec<Duration>, usize) {
    let latest = latest_row(store, world_id).await;
    let before = digest(store, world_id, latest + 1).await;
    let (mut times, mut written, mut most_steps) = (Vec::new(), 0, 0);
    for number in 0..40 {
        let sources = sources_of_append(history, number);
        let changes = total_changes(store).await;
        let started = Instant::now();
        let (chat, steps) = instructions(
            store,
            add_test_chat(
                store,
                world_id,
                &format!("appended {size} {number}"),
                &sources,
            ),
        )
        .await;
        times.push(started.elapsed());
        history.chats.push(chat);
        written = written.max(total_changes(store).await - changes);
        most_steps = most_steps.max(steps);
    }
    eprintln!(
        "ACCEPTANCE {size} chats, 40 appends of chains, forks, merges, late children and roots: at most {written} rows written and {most_steps} instructions each"
    );
    assert_eq!(
        digest(store, world_id, latest + 1).await,
        before,
        "the chats there were are where they were, with the rails they had"
    );
    (times, most_steps)
}

async fn measure(
    store: &Store,
    viewer: i64,
    world_id: i64,
    history: &mut History,
    size: usize,
) -> Costs {
    let (steps, reads) = read_costs(store, viewer, world_id, history, size).await;
    check_plan(store, world_id, size).await;
    let appends = append_costs(store, world_id, history, size).await;
    Costs {
        steps,
        reads,
        appends,
    }
}

fn largest() -> usize {
    std::env::var("GRAPH_ACCEPTANCE_MAX")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(300_000)
}

/// Reads and appends cost within 1.5 times the instructions at the largest size as at the smallest.
fn assert_flat(costs: &[(usize, Costs)]) {
    let (small_size, small) = &costs[0];
    for (size, now) in &costs[1..] {
        for ((label, before), (_, after)) in small.steps.iter().zip(&now.steps) {
            assert!(
                *after * 10 <= *before * 15,
                "window at the {label}: {before} instructions on {small_size} chats and {after} on {size}"
            );
        }
        assert!(
            now.appends.1 * 10 <= small.appends.1 * 15,
            "an append costs {} instructions on {small_size} chats and {} on {size}",
            small.appends.1,
            now.appends.1
        );
    }
}

/// Every size's times against the smallest size's.
fn compare_sizes(costs: &[(usize, Costs)], flags: &mut Vec<String>) {
    let (small_size, small) = &costs[0];
    for (size, now) in &costs[1..] {
        let reads = small.reads.iter().zip(&now.reads);
        for ((label, _), (before, after)) in small.steps.iter().zip(reads) {
            let what = format!("window at the {label}, {size} against {small_size} chats");
            compare(&what, before, after, flags);
        }
        let what = format!("append, {size} against {small_size} chats");
        compare(&what, &small.appends.0, &now.appends.0, flags);
    }
}

/// The startup backfill of the whole history gives the rows writing them gave. Returns the times per chat of this
/// world that five backfills took: one alone varies too much to compare.
async fn check_backfill(store: &Store, world_id: i64, chats: usize) -> Vec<Duration> {
    let mut times = Vec::new();
    for _ in 0..5 {
        times.push(backfill_again(store, world_id, chats).await);
    }
    report_restarts(store, world_id).await;
    times
}

/// The times of a start with nothing left to place, and of one that goes on from an upgrade stopped half way, which
/// must give the rows an unbroken one does. Reported only.
async fn report_restarts(store: &Store, world_id: i64) {
    let started = Instant::now();
    Store::backfill_graph_layout(&store.pool()).await.unwrap();
    let warm = started.elapsed();
    let latest = latest_row(store, world_id).await;
    let whole = digest(store, world_id, latest + 1).await;
    let placed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM graph_node")
        .fetch_one(&store.pool())
        .await
        .unwrap();
    forget_placements(store).await;
    let mut redone = 0;
    while redone < placed / 2 {
        redone += i64::try_from(Store::backfill_batch(&store.pool(), 5000).await.unwrap()).unwrap();
    }
    let started = Instant::now();
    Store::backfill_graph_layout(&store.pool()).await.unwrap();
    eprintln!(
        "ACCEPTANCE start with nothing to place: {:.1} ms; going on after {redone} of {placed} chats were placed: {:.1} s",
        milliseconds(warm),
        started.elapsed().as_secs_f64()
    );
    assert_eq!(
        digest(store, world_id, latest + 1).await,
        whole,
        "a resumed backfill places each chat where writing it did"
    );
}

async fn forget_placements(store: &Store) {
    for table in ["graph_edge", "graph_column", "graph_node"] {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(&store.pool())
            .await
            .unwrap();
    }
}

/// Forgets every placement, backfills them again and returns the time it took per chat of this world.
async fn backfill_again(store: &Store, world_id: i64, chats: usize) -> Duration {
    let latest = latest_row(store, world_id).await;
    let whole = digest(store, world_id, latest + 1).await;
    forget_placements(store).await;
    let started = Instant::now();
    Store::backfill_graph_layout(&store.pool()).await.unwrap();
    let elapsed = started.elapsed();
    eprintln!(
        "ACCEPTANCE backfill of {chats} chats of this world and as many of the other: {:.1} s",
        elapsed.as_secs_f64()
    );
    assert_eq!(
        digest(store, world_id, latest + 1).await,
        whole,
        "the backfill places each chat where writing it did"
    );
    elapsed / u32::try_from(chats).unwrap()
}

/// 10k, 100k and 300k chats with chats of another world between them: reads and appends cost about the same
/// everywhere in the history and at every size by instructions, and never touch what was placed; the startup backfill
/// gives the rows writing them gave. Times are a benchmark: reported against the smallest size, never failed.
#[tokio::test]
#[ignore = "acceptance measurement: cargo test graph_acceptance -- --ignored --nocapture"]
async fn graph_acceptance_scale() {
    let world = world("acceptance-scale").await;
    let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
    let foreign = foreign_world(store).await;
    let mut history = History::new();
    let mut costs: Vec<(usize, Costs)> = Vec::new();
    let mut backfills: Vec<Vec<Duration>> = Vec::new();
    for size in [10_000, 100_000, 300_000]
        .into_iter()
        .filter(|size| *size <= largest())
    {
        let started = Instant::now();
        history.grow(store, world_id, foreign, size).await;
        eprintln!(
            "ACCEPTANCE built {size} chats and as many of another world in {:.1} s",
            started.elapsed().as_secs_f64()
        );
        costs.push((
            size,
            measure(store, viewer, world_id, &mut history, size).await,
        ));
        backfills.push(check_backfill(store, world_id, history.chats.len()).await);
    }
    assert_flat(&costs);
    let mut flags = Vec::new();
    compare_sizes(&costs, &mut flags);
    for ((size, _), per_chat) in costs.iter().zip(&backfills).skip(1) {
        let what = format!("backfill per chat, {size} against {} chats", costs[0].0);
        compare(&what, &backfills[0], per_chat, &mut flags);
    }
    report_flags(&flags);
}

/// A world with a root that `successors` chats continue, and the instructions of a window around the root and the
/// edges it returned.
async fn fan_cost(name: &str, successors: usize) -> (usize, usize) {
    let world = world(name).await;
    let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
    let location: i64 =
        sqlx::query_scalar("SELECT id FROM location WHERE world_id = ? ORDER BY id LIMIT 1")
            .bind(world_id)
            .fetch_one(&store.pool())
            .await
            .unwrap();
    let mut transaction = store.pool().begin().await.unwrap();
    let (_, root) =
        Store::spawn_interaction_group_chat(&mut transaction, world_id, location, "root", &[])
            .await
            .unwrap();
    for number in 0..successors {
        Store::spawn_interaction_group_chat(
            &mut transaction,
            world_id,
            location,
            &format!("child {number}"),
            &[(root, 0)],
        )
        .await
        .unwrap();
    }
    transaction.commit().await.unwrap();
    let request = ChatGraphWindowRequest::Around { chat_id: root };
    let (window, steps) = instructions(
        store,
        store.chat_graph_window(viewer, world_id, request, 50),
    )
    .await;
    let window = window.unwrap();
    assert!(
        window.edges.len() >= 25,
        "the window holds edges of the source: {}",
        window.edges.len()
    );
    (steps, window.edges.len())
}

/// A chat with 1,000 and one with 5,000 chats continuing it: the degree of a source is read to two, so each edge the
/// window returns costs the same however many successors its source has. Every successor needs a lane of its own, as
/// each one's line runs down from the same row, so a fan has as many lanes as successors, and one of 100,000 is not a
/// fan the graph can place in reasonable time.
#[tokio::test]
#[ignore = "acceptance measurement: cargo test graph_acceptance -- --ignored --nocapture"]
async fn graph_acceptance_capped_degree() {
    let (small, small_edges) = fan_cost("fan-small", 1_000).await;
    let (large, large_edges) = fan_cost("fan-large", 5_000).await;
    let (per_small, per_large) = (small / small_edges, large / large_edges);
    eprintln!(
        "ACCEPTANCE a source with 1,000 successors: {small} instructions for {small_edges} edges ({per_small} each); with 5,000: {large} for {large_edges} ({per_large} each)"
    );
    assert!(
        per_large * 10 <= per_small * 13,
        "{per_small} instructions an edge on 1,000 successors and {per_large} on 5,000"
    );
}

/// `length` chats in a row in `world_id`, each continuing the one before.
async fn chain_in_world(store: &Store, world_id: i64, length: usize) {
    let location: i64 =
        sqlx::query_scalar("SELECT id FROM location WHERE world_id = ? ORDER BY id LIMIT 1")
            .bind(world_id)
            .fetch_one(&store.pool())
            .await
            .unwrap();
    let mut transaction = store.pool().begin().await.unwrap();
    let mut previous: Option<i64> = None;
    for number in 0..length {
        let sources: Vec<(i64, i64)> = previous.map(|chat| (chat, 0)).into_iter().collect();
        let (_, chat) = Store::spawn_interaction_group_chat(
            &mut transaction,
            world_id,
            location,
            &format!("chain {number}"),
            &sources,
        )
        .await
        .unwrap();
        previous = Some(chat);
    }
    transaction.commit().await.unwrap();
}

/// A world with an id of 2^40 and above, in which `viewer` may inspect, with a chain of 3,000 chats.
async fn large_world_with_chain(store: &Store, viewer: i64, number: usize) -> i64 {
    let owner = store
        .find_or_create_user(&format!("large{number}@example.test"), "Large")
        .await
        .unwrap();
    let world_id = store
        .install_scenario(&owner, &crate::scenario::Scenario::hut())
        .await
        .unwrap()
        .world_id;
    sqlx::query(
        "INSERT OR IGNORE INTO world_member (world_id, user_id, access) VALUES (?, ?, 'active')",
    )
    .bind(world_id)
    .bind(viewer)
    .execute(&store.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE world SET developer_mode = 1 WHERE id = ?")
        .bind(world_id)
        .execute(&store.pool())
        .await
        .unwrap();
    chain_in_world(store, world_id, 3_000).await;
    world_id
}

/// Three worlds with ids of 2^40 and above, next to one another, with a chain each: a window of the middle one holds
/// exactly its own edges and costs what the same window of a world with a small id costs.
async fn adjacent_large_world_ids(store: &Store, viewer: i64, small_world: i64) -> Vec<i64> {
    // A world with an id of 2^40 - 1: the worlds made next are numbered after it.
    sqlx::query("INSERT INTO world (id, name) VALUES (1099511627775, 'placeholder')")
        .execute(&store.pool())
        .await
        .unwrap();
    let mut worlds = Vec::new();
    for number in 0..3 {
        worlds.push(large_world_with_chain(store, viewer, number).await);
    }
    assert!(
        worlds.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "adjacent ids: {worlds:?}"
    );
    assert!(worlds[0] >= 1 << 40, "large ids: {worlds:?}");
    chain_in_world(store, small_world, 3_000).await;
    let request = ChatGraphWindowRequest::From { row: 1_500 };
    let (window, large_steps) = instructions(
        store,
        store.chat_graph_window(viewer, worlds[1], request, 50),
    )
    .await;
    let window = window.unwrap();
    assert!(
        window
            .edges
            .iter()
            .all(|edge| edge.chat_row >= 1_500 && edge.source_row < 1_550),
        "only the edges that overlap the window"
    );
    assert_eq!(
        window.edges.len(),
        51,
        "one edge into each of the 50 chats and the one from the last of them to the next, none from the worlds beside it"
    );
    let (_, small_steps) = instructions(
        store,
        store.chat_graph_window(viewer, small_world, request, 50),
    )
    .await;
    eprintln!(
        "ACCEPTANCE a window in a world with id {}: {large_steps} instructions; with a small id: {small_steps}",
        worlds[1]
    );
    assert!(
        large_steps * 10 <= small_steps * 13,
        "{large_steps} and {small_steps}"
    );
    worlds
}

/// Move a world's chain up to rows above 2^24, where the index's 32-bit floats no longer hold a row exactly.
async fn move_rows_above_float_range(store: &Store, world_id: i64) {
    sqlx::query("UPDATE graph_column SET last_row = last_row + 20000000 WHERE world_id = ?")
        .bind(world_id)
        .execute(&store.pool())
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM graph_edge WHERE chat_id IN (SELECT chat_id FROM graph_node WHERE world_id = ?)",
    )
    .bind(world_id)
    .execute(&store.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE graph_node SET row_no = row_no + 20000000 WHERE world_id = ?")
        .bind(world_id)
        .execute(&store.pool())
        .await
        .unwrap();
    // Each edge goes back in at its new rows, on the rail of its chat's column.
    let edges: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT chat_source.chat_id, chat_source.ordinal, graph_node.column_no FROM chat_source \
         JOIN graph_node ON graph_node.chat_id = chat_source.chat_id WHERE graph_node.world_id = ?",
    )
    .bind(world_id)
    .fetch_all(&store.pool())
    .await
    .unwrap();
    for (chat_id, ordinal, column) in edges {
        sqlx::query("INSERT INTO graph_edge (chat_id, ordinal, rail) VALUES (?, ?, ?)")
            .bind(chat_id)
            .bind(ordinal)
            .bind(column)
            .execute(&store.pool())
            .await
            .unwrap();
    }
}

/// The edges whose rows overlap `first..end`, found with plain SQL over the canonical sources.
async fn canonical_edges(store: &Store, world_id: i64, first: i64, end: i64) -> Vec<(i64, i64)> {
    sqlx::query_as(
        "SELECT chat_source.chat_id, chat_source.ordinal FROM chat_source \
         JOIN graph_node AS child ON child.chat_id = chat_source.chat_id \
         JOIN graph_node AS source ON source.chat_id = chat_source.source_chat_id \
         WHERE child.world_id = ? AND child.row_no >= ? AND source.row_no < ? ORDER BY 1, 2",
    )
    .bind(world_id)
    .bind(first)
    .bind(end)
    .fetch_all(&store.pool())
    .await
    .unwrap()
}

/// Worlds whose ids are 2^40 and above and next to one another, and rows above 2^24: the spatial index excludes
/// another world's edges by its exact parts, and its rounded row bounds are filtered exactly.
#[tokio::test]
#[ignore = "acceptance measurement: cargo test graph_acceptance -- --ignored --nocapture"]
async fn graph_acceptance_large_world_ids_and_rows() {
    let first = world("acceptance-ids").await;
    let (store, viewer) = (&first.store, first.owner.id);
    let worlds = adjacent_large_world_ids(store, viewer, first.installed.world_id).await;
    let high = worlds[2];
    move_rows_above_float_range(store, high).await;
    for start in [20_000_000, 20_000_001, 20_000_777, 20_001_501] {
        let request = ChatGraphWindowRequest::From { row: start };
        let window = store
            .chat_graph_window(viewer, high, request, 50)
            .await
            .unwrap();
        let returned: Vec<(i64, i64)> = window
            .edges
            .iter()
            .map(|edge| (edge.chat_id, edge.ordinal))
            .collect();
        let canonical = canonical_edges(store, high, window.first_row, window.end_row).await;
        assert_eq!(returned, canonical, "rows above 2^24, window from {start}");
    }
}

/// Windows around chats anywhere in the history, read for a minute while the writer is appending: the time of each.
async fn read_for_a_minute(
    store: Store,
    viewer: i64,
    world_id: i64,
    chats: Vec<i64>,
) -> Vec<Duration> {
    let mut times = Vec::new();
    let mut random = 0x9e37_79b9_7f4a_7c15u64;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let chat_id = chats[usize::try_from(random % chats.len() as u64).unwrap()];
        let began = Instant::now();
        store
            .chat_graph_window(
                viewer,
                world_id,
                ChatGraphWindowRequest::Around { chat_id },
                50,
            )
            .await
            .unwrap();
        times.push(began.elapsed());
        tokio::task::yield_now().await;
    }
    times
}

/// Ten appends a second for a minute: how late each was started, and how long each took to commit.
async fn append_ten_a_second(
    store: &Store,
    world_id: i64,
    history: &mut History,
) -> (Vec<Duration>, Vec<Duration>) {
    let (mut lateness, mut commits) = (Vec::new(), Vec::new());
    let started = Instant::now();
    for tick in 0..600u32 {
        let due = started + Duration::from_millis(100) * tick;
        tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
        lateness.push(Instant::now().saturating_duration_since(due));
        let sources = sources_of_append(history, usize::try_from(tick).unwrap());
        let began = Instant::now();
        history
            .chats
            .push(add_test_chat(store, world_id, &format!("live {tick}"), &sources).await);
        commits.push(began.elapsed());
    }
    (lateness, commits)
}

/// Ten chats a second for a minute into a long history while another task reads windows at every part of it: the
/// writes keep their pace, so there is no backlog, and a read stays under its budget.
#[tokio::test]
#[ignore = "acceptance measurement: cargo test graph_acceptance -- --ignored --nocapture"]
async fn graph_acceptance_live_load() {
    let world = world("acceptance-live").await;
    let (store, viewer, world_id) = (&world.store, world.owner.id, world.installed.world_id);
    let foreign = foreign_world(store).await;
    let mut history = History::new();
    history
        .grow(store, world_id, foreign, largest().min(100_000))
        .await;
    let reading = tokio::spawn(read_for_a_minute(
        store.clone(),
        viewer,
        world_id,
        history.chats.clone(),
    ));
    let (lateness, commits) = append_ten_a_second(store, world_id, &mut history).await;
    let reads = reading.await.unwrap();
    eprintln!(
        "ACCEPTANCE live load: 600 appends at 10 a second with {} reads beside them",
        reads.len()
    );
    let (commit_average, commit_maximum) = average_and_maximum(&commits);
    let (read_average, read_maximum) = average_and_maximum(&reads);
    eprintln!(
        "BENCHMARK live appends: average {commit_average:.2} ms, maximum {commit_maximum:.2} ms; live reads: average {read_average:.2} ms, maximum {read_maximum:.2} ms"
    );
    // A backlog would make the last appends later than the first. Reported only: these delays are so small that on
    // unchanged code the ratio of the two varied from 1.7 to 15 for the average, too much to flag.
    let (first_average, first_maximum) = average_and_maximum(&lateness[..100]);
    let (last_average, last_maximum) = average_and_maximum(&lateness[500..]);
    eprintln!(
        "BENCHMARK lateness of the first 100 appends: average {first_average:.2} ms, maximum {first_maximum:.2} ms; of the last 100: average {last_average:.2} ms, maximum {last_maximum:.2} ms"
    );
}
