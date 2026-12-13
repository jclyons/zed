//! CPZed: the task chip on terminal thread rows (D7). One batched collector call
//! (`tree --session id1 --session id2 ...`) for every attach id the sidebar shows,
//! at most once per 60 s, only while the sidebar is visible and the setting is on,
//! on the background executor, and never while another collector run is going.
//! Failures and "owns nothing" mean no chip (fail quiet).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, Context, Entity, Global, Task};

use crate::model::{Node, NodeState, Tree};
use crate::remote::{is_valid_ref, split_ref};
use crate::runner::{OUTPUT_CAP, RUN_TIMEOUT, run_groups};
use crate::store::{Clock, DeliverablesStore, PROJECT, Provider};

/// At most one collector call per this long.
pub const CHIP_REFRESH: Duration = Duration::from_secs(60);
/// How often the store checks whether a run is due (the run itself is gated by
/// [`CHIP_REFRESH`], visibility and the setting).
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// A row that has not drawn for this long no longer counts as visible.
const SEEN_FOR: Duration = Duration::from_secs(180);
/// Chips from the last good run expire after this many failed runs in a row...
pub const CHIP_MAX_FAILURES: u32 = 5;
/// ...or when the last good run is this old, so a permanently failing collector
/// never leaves stale chips on the rows.
pub const CHIP_MAX_AGE: Duration = Duration::from_secs(300);
/// The chip text is at most this many characters.
pub const MAX_CHIP_CHARS: usize = 12;

/// True when chips from a run `age` ago, followed by `failures` failed runs, are stale.
pub fn chips_expired(failures: u32, age: Option<Duration>) -> bool {
    failures >= CHIP_MAX_FAILURES || age.is_some_and(|age| age >= CHIP_MAX_AGE)
}

/// The chip of one row: the label of the node its session works on, a "+N" suffix
/// when it owns more, and a tooltip naming them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowChip {
    pub text: String,
    pub tooltip: String,
}

fn label(node: &Node) -> String {
    let shortest = node
        .keys
        .iter()
        .map(String::as_str)
        .next()
        .filter(|key| !key.is_empty() && key.chars().count() < node.id.chars().count())
        .unwrap_or(&node.id);
    shortest.chars().take(MAX_CHIP_CHARS).collect()
}

/// Lower is more active: building, then in review, then queued.
fn activity(state: NodeState) -> Option<u8> {
    match state {
        NodeState::Building => Some(0),
        NodeState::Review => Some(1),
        NodeState::Queued => Some(2),
        NodeState::Other => Some(3),
        NodeState::Done | NodeState::Parked => None,
    }
}

fn walk<'a>(nodes: &'a [Node], out: &mut Vec<&'a Node>) {
    for node in nodes {
        out.push(node);
        walk(&node.children, out);
    }
}

/// The chip of every id in `ids` that owns an open task or item in `tree`.
/// An id owns a node when the node's `owners` name any identity the collector
/// resolved the id to (`scope.resolved`; the id itself when it has none).
pub fn chips_for(tree: &Tree, ids: &[String]) -> BTreeMap<String, RowChip> {
    let mut nodes = Vec::new();
    walk(&tree.workstreams, &mut nodes);
    let mut out = BTreeMap::new();
    for reference in ids {
        // A reference is `id` or `ssh:host:id`; the tree knows the bare id.
        let id = split_ref(reference).1;
        let identities: Vec<&str> = match tree.scope.as_ref().and_then(|s| s.resolved.get(id)) {
            Some(list) if !list.is_empty() => list.iter().map(String::as_str).collect(),
            _ => vec![id],
        };
        let mut owned: Vec<(u8, usize, &Node)> = nodes
            .iter()
            .enumerate()
            .filter(|(_, node)| node.level == "task" || node.level == "item")
            .filter(|(_, node)| node.owners.iter().any(|o| identities.contains(&o.as_str())))
            .filter_map(|(order, node)| Some((activity(node.state)?, order, *node)))
            .collect();
        owned.sort_by_key(|(rank, order, _)| (*rank, *order));
        let Some((_, _, first)) = owned.first() else {
            continue;
        };
        let extra = owned.len() - 1;
        let mut text = label(first);
        if extra > 0 {
            text.push_str(&format!(" +{extra}"));
        }
        let tooltip = owned
            .iter()
            .map(|(_, _, node)| {
                if node.title.is_empty() {
                    node.id.clone()
                } else {
                    format!("{}: {}", node.id, node.title)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        out.insert(reference.clone(), RowChip { text, tooltip });
    }
    out
}

/// Shared "a row-chip collector run is going" flag, so the Deliverables store waits.
#[derive(Clone, Default)]
struct BusyFlag(Arc<AtomicBool>);

impl Global for BusyFlag {}

fn busy_flag(cx: &mut App) -> Arc<AtomicBool> {
    if let Some(flag) = cx.try_global::<BusyFlag>() {
        return flag.0.clone();
    }
    let flag = BusyFlag::default();
    let inner = flag.0.clone();
    cx.set_global(flag);
    inner
}

/// True while a row-chip run is in flight (the Deliverables store defers).
pub(crate) fn chips_running(cx: &App) -> bool {
    cx.try_global::<BusyFlag>()
        .is_some_and(|flag| flag.0.load(Ordering::SeqCst))
}

/// Test helper: pretend a row-chip run is (or is no longer) in flight.
#[cfg(test)]
pub(crate) fn hold_chips_running(cx: &mut App, on: bool) {
    busy_flag(cx).store(on, Ordering::SeqCst);
}

/// Says whether a sidebar currently wants chips: `None` = that sidebar is gone,
/// `Some(false)` = hidden or the setting is off.
pub type ActiveSource = Box<dyn Fn(&App) -> Option<bool>>;

pub struct RowChipStore {
    provider: Provider,
    clock: Clock,
    chips: BTreeMap<String, RowChip>,
    /// Failed runs since the last good one.
    failures: u32,
    /// When `chips` came from a good run.
    chips_at: Option<Instant>,
    /// Attach ids rows asked for, with when they last drew.
    wanted: RefCell<BTreeMap<String, Instant>>,
    sources: Vec<ActiveSource>,
    /// Result of the last poll's sources: `None` until the first poll.
    active: Option<bool>,
    last_run: Option<Instant>,
    run: Option<Task<()>>,
    /// Held so the periodic check lives as long as the store.
    _ticker: Task<()>,
}

struct GlobalChips(Entity<RowChipStore>);

impl Global for GlobalChips {}

impl RowChipStore {
    /// One real collector call for all `ids`.
    pub fn collector_provider() -> Provider {
        Arc::new(move |ids: &[String]| {
            let groups = crate::store::collector_groups(PROJECT, ids, None);
            Box::pin(async move { run_groups(groups, RUN_TIMEOUT, OUTPUT_CAP).await })
        })
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalChips>().map(|g| g.0.clone())
    }

    /// The app-wide store, created on first use with the real collector.
    pub fn global(cx: &mut App) -> Entity<Self> {
        match Self::try_global(cx) {
            Some(store) => store,
            None => Self::install(Self::collector_provider(), Arc::new(Instant::now), cx),
        }
    }

    /// Installs the global store (tests install fakes).
    pub fn install(provider: Provider, clock: Clock, cx: &mut App) -> Entity<Self> {
        let store = cx.new(|cx| {
            let ticker = cx.spawn(async move |this: gpui::WeakEntity<Self>, cx| {
                loop {
                    cx.background_executor().timer(CHECK_EVERY).await;
                    if this.update(cx, |this, cx| this.poll(cx)).is_err() {
                        break;
                    }
                }
            });
            Self {
                provider,
                clock,
                chips: BTreeMap::new(),
                failures: 0,
                chips_at: None,
                wanted: RefCell::new(BTreeMap::new()),
                sources: Vec::new(),
                active: None,
                last_run: None,
                run: None,
                _ticker: ticker,
            }
        });
        busy_flag(cx);
        cx.set_global(GlobalChips(store.clone()));
        store
    }

    /// A sidebar registers how to tell whether it wants chips.
    pub fn add_source(&mut self, source: ActiveSource) {
        self.sources.push(source);
    }

    /// The chip of a row's attach id; also records that the row is on screen, so
    /// the next run covers it. Never starts a run by itself.
    pub fn chip_for(&self, id: &str) -> Option<RowChip> {
        if is_valid_ref(id) {
            self.wanted
                .borrow_mut()
                .insert(id.to_string(), (self.clock)());
        }
        let age = self
            .chips_at
            .map(|at| (self.clock)().saturating_duration_since(at));
        if chips_expired(self.failures, age) {
            return None;
        }
        self.chips.get(id).cloned()
    }

    /// False once a poll found every sidebar hidden or the setting off (rows then show
    /// no chip and register nothing). True before the first poll.
    pub fn is_enabled(&self) -> bool {
        self.active != Some(false)
    }

    pub fn is_running(&self) -> bool {
        self.run.is_some()
    }

    fn wanted_ids(&self, now: Instant) -> Vec<String> {
        let mut wanted = self.wanted.borrow_mut();
        wanted.retain(|_, seen| now.saturating_duration_since(*seen) < SEEN_FOR);
        wanted.keys().cloned().collect()
    }

    /// Starts ONE batched run when everything allows it: a sidebar wants chips,
    /// rows were drawn recently, the 60 s floor passed, and no other collector runs.
    pub fn poll(&mut self, cx: &mut Context<Self>) {
        self.sources.retain(|source| source(cx).is_some());
        let active = self.sources.iter().any(|source| source(cx) == Some(true));
        if self.active != Some(active) {
            self.active = Some(active);
            cx.notify();
        }
        if !active {
            return;
        }
        if self.run.is_some()
            || DeliverablesStore::try_global(cx).is_some_and(|s| s.read(cx).is_running())
        {
            return;
        }
        let now = (self.clock)();
        if self
            .last_run
            .is_some_and(|last| now.saturating_duration_since(last) < CHIP_REFRESH)
        {
            return;
        }
        let ids = self.wanted_ids(now);
        if ids.is_empty() {
            return;
        }
        self.last_run = Some(now);
        let busy = busy_flag(cx);
        busy.store(true, Ordering::SeqCst);
        let future = (self.provider)(&ids);
        self.run = Some(cx.spawn(async move |this, cx| {
            let for_parse = ids.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let text = future.await.map_err(|error| error.to_string())?;
                    let tree = Tree::parse(&text).map_err(|error| error.to_string())?;
                    Ok::<_, String>(chips_for(&tree, &for_parse))
                })
                .await;
            busy.store(false, Ordering::SeqCst);
            this.update(cx, |this, cx| {
                this.run = None;
                // Fail quiet = no change: only a successful run replaces the chips, so a
                // transient collector timeout never flickers them off.
                // Failed runs only count: after CHIP_MAX_FAILURES (or CHIP_MAX_AGE since the last
                // good run) `chip_for` stops returning the stale chips.
                match result {
                    Ok(chips) => {
                        this.chips = chips;
                        this.failures = 0;
                        this.chips_at = Some((this.clock)());
                    }
                    Err(_) => this.failures += 1,
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use gpui::TestAppContext;

    use super::*;
    use crate::runner::RunError;

    /// A fake `tree --session ...` answer: `cpzed-d7` (attach id `aa11bb22`) builds task
    /// `d7` and also owns item `d7x`; `cpzed-w1` (`cc33dd44`) only has a done task;
    /// nobody owns anything for `ee55ff66`.
    const REPLY: &str = r#"{
      "version": 2, "kind": "tree", "project": "cpzed", "as_of": "x", "stale": false,
      "install_tracking": true,
      "scope": {"sessions": ["cpzed-d7"], "all": false, "resolved": {
        "aa11bb22": ["aa11bb22", "cpzed-d7"], "cc33dd44": ["cc33dd44", "cpzed-w1"],
        "ee55ff66": ["ee55ff66"]}},
      "workstreams": [{"id": "ws", "level": "workstream", "title": "WS", "state": "building",
        "owners": ["cpzed-d7"], "keys": [], "children": [
          {"id": "queued-task", "level": "task", "title": "Queued", "state": "queued",
           "owners": ["cpzed-d7"], "keys": ["Q1"], "children": []},
          {"id": "d7", "level": "task", "title": "Task chip", "state": "building",
           "owners": ["cpzed-d7"], "keys": ["CPZED-D7"], "children": [
             {"id": "d7x", "level": "item", "title": "Item", "state": "review",
              "owners": ["cpzed-d7"], "keys": [], "children": []}]},
          {"id": "old", "level": "task", "title": "Old", "state": "done",
           "owners": ["cpzed-w1"], "keys": [], "children": []}]}],
      "unfiled": []
    }"#;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn a_fake_collector_response_gives_the_right_chip_on_the_right_rows() {
        let tree = Tree::parse(REPLY).unwrap();
        let chips = chips_for(&tree, &ids(&["aa11bb22", "cc33dd44", "ee55ff66"]));
        // d7 is building (wins), queued-task and d7x are the other two: "+2".
        assert_eq!(chips["aa11bb22"].text, "d7 +2");
        assert!(chips["aa11bb22"].tooltip.contains("d7: Task chip"));
        assert!(chips["aa11bb22"].tooltip.contains("queued-task: Queued"));
        // The only owned node is done: no chip. Nothing owned: no chip.
        assert!(!chips.contains_key("cc33dd44"));
        assert!(!chips.contains_key("ee55ff66"));
    }

    #[test]
    fn labels_use_the_shorter_first_key_and_stop_at_twelve_characters() {
        let tree = Tree::parse(
            r#"{"version": 2, "scope": {"resolved": {"a1": ["me"], "b2": ["you"]}},
            "workstreams": [{"id": "ws", "level": "workstream", "children": [
              {"id": "a-very-long-task-id", "level": "task", "state": "building",
               "owners": ["me"], "keys": ["T1"], "children": []},
              {"id": "another-very-long-task-id", "level": "task", "state": "building",
               "owners": ["you"], "keys": ["a-longer-key-than-id-aaaaaaaa"], "children": []}]}]}"#,
        )
        .unwrap();
        let chips = chips_for(&tree, &ids(&["a1", "b2"]));
        assert_eq!(chips["a1"].text, "T1");
        assert_eq!(chips["b2"].text, "another-very");
        assert!(chips["b2"].text.chars().count() <= MAX_CHIP_CHARS);
    }

    #[test]
    fn an_id_without_resolution_matches_owners_by_itself() {
        let tree = Tree::parse(
            r#"{"version": 2, "workstreams": [{"id": "ws", "level": "workstream", "children": [
              {"id": "t", "level": "task", "state": "queued", "owners": ["aa11bb22"],
               "children": []}]}]}"#,
        )
        .unwrap();
        assert_eq!(chips_for(&tree, &ids(&["aa11bb22"]))["aa11bb22"].text, "t");
    }

    struct Rig {
        store: Entity<RowChipStore>,
        calls: Arc<AtomicUsize>,
        log: Arc<Mutex<Vec<Vec<String>>>>,
        active: Rc<Cell<bool>>,
        now: Arc<Mutex<Instant>>,
    }

    fn rig(cx: &mut TestAppContext, reply: Result<String, RunError>) -> Rig {
        let calls = Arc::new(AtomicUsize::new(0));
        let log: Arc<Mutex<Vec<Vec<String>>>> = Default::default();
        let (counter, seen) = (calls.clone(), log.clone());
        let provider: Provider = Arc::new(move |sessions: &[String]| {
            seen.lock().unwrap().push(sessions.to_vec());
            counter.fetch_add(1, Ordering::SeqCst);
            let reply = reply.clone();
            Box::pin(async move { reply })
        });
        let now = Arc::new(Mutex::new(Instant::now()));
        let reader = now.clone();
        let clock: Clock = Arc::new(move || *reader.lock().unwrap());
        let active = Rc::new(Cell::new(true));
        let flag = active.clone();
        let store = cx.update(|cx| {
            let store = RowChipStore::install(provider, clock, cx);
            store.update(cx, |store, _| {
                store.add_source(Box::new(move |_| Some(flag.get())));
            });
            store
        });
        Rig {
            store,
            calls,
            log,
            active,
            now,
        }
    }

    impl Rig {
        /// Rows draw: they ask for their chips.
        fn draw(&self, cx: &mut TestAppContext, rows: &[&str]) -> Vec<Option<RowChip>> {
            cx.update(|cx| {
                rows.iter()
                    .map(|id| self.store.read(cx).chip_for(id))
                    .collect()
            })
        }

        fn poll(&self, cx: &mut TestAppContext) {
            self.store.update(cx, |store, cx| store.poll(cx));
            cx.run_until_parked();
        }

        fn advance(&self, cx: &mut TestAppContext, secs: u64) {
            *self.now.lock().unwrap() += Duration::from_secs(secs);
            cx.executor().advance_clock(Duration::from_secs(secs));
            cx.run_until_parked();
        }
    }

    const ROWS: [&str; 3] = ["aa11bb22", "cc33dd44", "ee55ff66"];

    #[gpui::test]
    async fn one_batched_call_serves_all_rows_and_chips_land_on_the_right_ones(
        cx: &mut TestAppContext,
    ) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        assert!(rig.draw(cx, &ROWS).iter().all(Option::is_none));
        rig.poll(cx);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 1, "one call for N rows");
        assert_eq!(*rig.log.lock().unwrap(), [ids(&ROWS)]);
        let chips = rig.draw(cx, &ROWS);
        assert_eq!(chips[0].as_ref().map(|c| c.text.as_str()), Some("d7 +2"));
        assert!(chips[1].is_none() && chips[2].is_none());
    }

    #[gpui::test]
    async fn at_most_one_call_per_sixty_seconds(cx: &mut TestAppContext) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        rig.advance(cx, 30);
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
        rig.advance(cx, 31);
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    async fn no_call_while_the_sidebar_is_hidden_or_the_setting_is_off(cx: &mut TestAppContext) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        rig.active.set(false);
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        rig.advance(cx, 600);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 0, "ran while inactive");
        assert!(rig.draw(cx, &ROWS).iter().all(Option::is_none));
        rig.active.set(true);
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
    }

    #[gpui::test]
    async fn no_call_when_no_row_was_drawn(cx: &mut TestAppContext) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        rig.poll(cx);
        rig.advance(cx, 600);
        assert_eq!(rig.calls.load(Ordering::SeqCst), 0);
    }

    #[gpui::test]
    async fn a_failing_or_garbled_collector_leaves_no_chip(cx: &mut TestAppContext) {
        for reply in [Err(RunError::TimedOut), Ok("not json".to_string())] {
            let rig = rig(cx, reply);
            rig.draw(cx, &ROWS);
            rig.poll(cx);
            assert_eq!(rig.calls.load(Ordering::SeqCst), 1);
            assert!(rig.draw(cx, &ROWS).iter().all(Option::is_none));
        }
    }

    #[gpui::test]
    async fn a_failure_after_a_success_keeps_the_last_good_chips(cx: &mut TestAppContext) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert!(rig.draw(cx, &ROWS)[0].is_some());
        rig.store.update(cx, |store, _| {
            store.provider =
                Arc::new(|_: &[String]| Box::pin(async { Err(RunError::Failed("boom".into())) }));
        });
        rig.advance(cx, 61);
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        let chips = rig.draw(cx, &ROWS);
        assert_eq!(chips[0].as_ref().map(|c| c.text.as_str()), Some("d7 +2"));
        // A later SUCCESSFUL run that says the session owns nothing drops the chip.
        rig.store.update(cx, |store, _| {
            store.provider = Arc::new(|_: &[String]| {
                Box::pin(async { Ok(r#"{"version": 2, "workstreams": []}"#.to_string()) })
            });
        });
        rig.advance(cx, 61);
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert!(rig.draw(cx, &ROWS).iter().all(Option::is_none));
    }

    #[test]
    fn chips_expire_after_five_failures_or_five_minutes() {
        assert!(!chips_expired(0, None));
        assert!(!chips_expired(4, Some(Duration::from_secs(299))));
        assert!(chips_expired(5, Some(Duration::from_secs(1))));
        assert!(chips_expired(0, Some(Duration::from_secs(300))));
    }

    fn fail(rig: &Rig, cx: &mut TestAppContext) {
        rig.store.update(cx, |store, _| {
            store.provider =
                Arc::new(|_: &[String]| Box::pin(async { Err(RunError::Failed("boom".into())) }));
        });
    }

    #[gpui::test]
    async fn chips_expire_after_five_failed_runs_in_a_row(cx: &mut TestAppContext) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert!(rig.draw(cx, &ROWS)[0].is_some());
        fail(&rig, cx);
        for run in 1..=5 {
            rig.advance(cx, 61);
            // Keep the chips young so only the failure count can expire them here (the age rule
            // has its own test).
            rig.store.update(cx, |store, _| {
                store.chips_at = Some((store.clock)());
            });
            rig.draw(cx, &ROWS);
            rig.poll(cx);
            let shown = rig.draw(cx, &ROWS)[0].is_some();
            assert_eq!(shown, run < 5, "after {run} failed run(s)");
        }
        // A good run brings them back.
        rig.store.update(cx, |store, _| {
            store.provider = Arc::new(|_: &[String]| Box::pin(async { Ok(REPLY.to_string()) }));
        });
        rig.advance(cx, 61);
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert!(rig.draw(cx, &ROWS)[0].is_some());
    }

    #[gpui::test]
    async fn chips_expire_after_five_minutes_without_a_good_run(cx: &mut TestAppContext) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        rig.draw(cx, &ROWS);
        rig.poll(cx);
        assert!(rig.draw(cx, &ROWS)[0].is_some());
        // No further run happens (the sidebar is hidden), the chips age out.
        rig.active.set(false);
        rig.advance(cx, 299);
        assert!(rig.draw(cx, &ROWS)[0].is_some());
        rig.advance(cx, 2);
        assert!(rig.draw(cx, &ROWS).iter().all(Option::is_none));
    }

    #[gpui::test]
    async fn rows_with_unsafe_ids_never_reach_the_collector(cx: &mut TestAppContext) {
        let rig = rig(cx, Ok(REPLY.to_string()));
        rig.draw(cx, &["aa11bb22", "x; rm -rf ~"]);
        rig.poll(cx);
        assert_eq!(*rig.log.lock().unwrap(), [ids(&["aa11bb22"])]);
    }
}
