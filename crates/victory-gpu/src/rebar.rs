//! Windows of title memory in card memory the CPU maps, chosen by what they
//! cost (`VICTORY_BAR_SMART_MB=<MB>`; unset or 0: off, and nothing here
//! runs).
//!
//! A window there (`crate::shadow`'s mapped windows: one buffer of
//! `D3D12_HEAP_TYPE_GPU_UPLOAD`, the CPU writes it through the resizable
//! BAR) has no CPU's side, no list of changes and nothing to send, and the
//! card reads it from its own memory instead of over the bus. Unlike
//! `VICTORY_WINDOWS_BAR_MB` (first come, first served, at creation only):
//! - at creation a window goes there if it was learned hot earlier in the
//!   run, or if it would get a card side in the card's memory anyway
//!   (`VICTORY_CARD_WINDOWS_MB`): that costs no more of the card;
//! - once a second ([`pick`]) the windows that cost the most lately (bytes
//!   the lists asked to read, bytes refreshed, bytes sent: a heat that
//!   halves each second) are moved there, and a cold one makes way for one
//!   at least [`SWAP`] times hotter when the bytes run out;
//! - a window shaders are declared to write is moved out (its snapshot and
//!   compare would read through the bus).
//!
//! A move lets the window go and marks its range: the next ask makes the
//! new copy, in the card's memory, and copies the window whole again. It is
//! only done on `let_go_idle`'s rule (only the table holds the copy, only
//! the copy its buffer), idle or not: a title slot finds its copy again by
//! title address at each draw (`descriptor::host::buffer_copy`), so after a
//! swap under a slot it would show the old buffer while refreshes went to
//! the new one. A hot window that is held is only marked, and goes to the
//! card's memory when it is next made.
//!
//! The bytes not yet taken are kept free from the texture queue
//! ([`kept`], counted as used by `resource::room`).

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The lowest card budget asked here in the last 2 s, `latest` (asked now)
/// among them: the system's budget swings by hundreds of MB several times a
/// second (`crate::vram::planning` has samples only with its controller on).
pub(crate) fn low_budget(latest: u64) -> u64 {
    static SEEN: Mutex<VecDeque<(u64, u64)>> = Mutex::new(VecDeque::new());
    let now = crate::host::now_ms();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    while seen.front().is_some_and(|&(at, _)| at + 2000 < now) {
        seen.pop_front();
    }
    // A sample each 50 ms at most, or a lower one.
    if latest > 0 && seen.back().is_none_or(|&(at, budget)| now >= at + 50 || latest < budget) {
        seen.push_back((now, latest));
    }
    seen.iter().map(|s| s.1).min().unwrap_or(latest)
}

/// The most bytes of windows in card memory the CPU maps; 0: off.
pub(crate) fn most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_BAR_SMART_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0).min(8192) << 20
    })
}

/// Whether the smart placement runs.
pub(crate) fn on() -> bool {
    most() > 0
}

/// A window's costs since the last [`pick`], and its heat.
#[derive(Default)]
pub(crate) struct Cost {
    /// Bytes lists asked to have current (what shaders read).
    read: AtomicU64,
    /// Bytes refreshed from title memory.
    copied: AtomicU64,
    /// Bytes sent to a card side.
    sent: AtomicU64,
    /// Microseconds of refreshes.
    us: AtomicU64,
    /// The heat before this second's costs.
    heat: AtomicU64,
}

impl Cost {
    /// A refresh of `read` bytes that copied `copied` in `us`.
    pub(crate) fn refreshed(&self, read: u64, copied: u64, us: u64) {
        self.read.fetch_add(read, Ordering::Relaxed);
        if copied > 0 {
            self.copied.fetch_add(copied, Ordering::Relaxed);
        }
        if us > 0 {
            self.us.fetch_add(us, Ordering::Relaxed);
        }
    }

    pub(crate) fn sent(&self, bytes: u64) {
        self.sent.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Takes the costs since the last look: (heat now, read, copied, sent,
    /// microseconds).
    pub(crate) fn take(&self) -> [u64; 5] {
        let [read, copied, sent, us] = [&self.read, &self.copied, &self.sent, &self.us].map(|c| c.swap(0, Ordering::Relaxed));
        let heat = self.heat.load(Ordering::Relaxed) / 2 + read + copied + sent;
        self.heat.store(heat, Ordering::Relaxed);
        [heat, read, copied, sent, us]
    }
}

/// What was learned of a window's range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    /// Hot: made in card memory the CPU maps when there is room.
    Hot,
    /// Moved out to make room: not put back at creation by the first rule.
    Cold,
    /// Shaders write it: never there.
    Written,
}

/// Marks by window (start, bytes), kept for the run.
static MARKS: Mutex<Option<HashMap<(u64, u64), Mark>>> = Mutex::new(None);

pub(crate) fn mark(key: (u64, u64)) -> Option<Mark> {
    MARKS.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(&key).copied()
}

fn set_marks(marks: impl IntoIterator<Item = ((u64, u64), Mark)>) {
    let mut all = MARKS.lock().unwrap_or_else(|e| e.into_inner());
    let all = all.get_or_insert_with(HashMap::new);
    for (key, mark) in marks {
        // Written stays written.
        if all.get(&key) != Some(&Mark::Written) {
            all.insert(key, mark);
        }
    }
}

/// Bytes alive of windows in card memory the CPU maps (also those of
/// `VICTORY_WINDOWS_BAR_MB`), counted by `crate::shadow`.
pub(crate) static BYTES: AtomicU64 = AtomicU64::new(0);

/// The bytes of the card the texture queue leaves free for windows not
/// moved yet: what of [`most`] is not taken.
pub(crate) fn kept() -> u64 {
    if !on() {
        return 0;
    }
    most().saturating_sub(BYTES.load(Ordering::Relaxed))
}

/// A window, as [`pick`] sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) key: (u64, u64),
    pub(crate) len: u64,
    pub(crate) heat: u64,
    /// In card memory the CPU maps already.
    pub(crate) mapped: bool,
    /// Its card side is in the card's own memory: moving it frees as much.
    pub(crate) carded: bool,
    /// Only the table holds the copy and only the copy its buffer: it may be
    /// let go now.
    pub(crate) free: bool,
    pub(crate) written: bool,
}

/// What [`pick`] decided.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// To be let go and made again in card memory the CPU maps.
    pub(crate) promote: Vec<(u64, u64)>,
    /// To be let go and made again as before; whether shaders write it.
    pub(crate) demote: Vec<((u64, u64), bool)>,
    /// Hot but held: made there when next made.
    pub(crate) learn: Vec<(u64, u64)>,
}

/// The heat a window needs per second, in bytes, to be moved (a 4 MiB
/// window copied once costs as much).
pub(crate) const HOT: u64 = 4 << 20;
/// Moves per [`pick`]: each copies its window whole again.
pub(crate) const MOVES: usize = 4;
/// How much hotter a window must be than the one it takes the room of.
pub(crate) const SWAP: u64 = 2;

/// Which windows go to card memory the CPU maps and which leave it. `taken`:
/// its bytes in use, of `most`; `room`: the card's bytes free for windows
/// whose card side is not there already.
pub(crate) fn pick(seen: &[Seen], taken: u64, most: u64, room: u64) -> Plan {
    let mut plan = Plan::default();
    let mut left = most.saturating_sub(taken);
    let mut room = room;
    // Written ones out first.
    for s in seen.iter().filter(|s| s.mapped && s.written && s.free) {
        plan.demote.push((s.key, true));
        left = left.saturating_add(s.len);
        room = room.saturating_add(s.len);
    }
    // The ones that may make way, coldest first.
    let mut cold: Vec<&Seen> = seen.iter().filter(|s| s.mapped && !s.written && s.free).collect();
    cold.sort_by_key(|s| s.heat);
    let mut next_cold = 0;
    // Candidates: those whose card side is on the card first, then by heat.
    let mut hot: Vec<&Seen> = seen.iter().filter(|s| !s.mapped && !s.written && s.heat >= HOT).collect();
    hot.sort_by_key(|s| (!s.carded, std::cmp::Reverse(s.heat)));
    for s in hot {
        if plan.promote.len() >= MOVES {
            break;
        }
        if !s.free {
            plan.learn.push(s.key);
            continue;
        }
        // Out of bytes: the coldest make way (their card memory with them),
        // if this one is much hotter and then fits.
        let card = if s.carded { 0 } else { s.len };
        let (mut until, mut more) = (next_cold, 0);
        while (s.len > left.saturating_add(more) || card > room.saturating_add(more))
            && cold.get(until).is_some_and(|c| c.heat.saturating_mul(SWAP) < s.heat)
        {
            more += cold[until].len;
            until += 1;
        }
        if s.len <= left.saturating_add(more) && card <= room.saturating_add(more) {
            plan.demote.extend(cold[next_cold..until].iter().map(|c| (c.key, false)));
            next_cold = until;
            plan.promote.push(s.key);
            left = left.saturating_add(more) - s.len;
            room = room.saturating_add(more) - card;
        }
    }
    plan
}

/// Since the last log line: windows moved in and out, and of those that
/// would have been moved, the ones held by a slot or a list.
static MOVED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Applies the marks of `plan` and counts its moves.
pub(crate) fn decided(plan: &Plan) {
    set_marks(
        plan.promote
            .iter()
            .chain(&plan.learn)
            .map(|&k| (k, Mark::Hot))
            .chain(plan.demote.iter().map(|&(k, written)| (k, if written { Mark::Written } else { Mark::Cold }))),
    );
    MOVED[0].fetch_add(plan.promote.len() as u64, Ordering::Relaxed);
    MOVED[1].fetch_add(plan.demote.len() as u64, Ordering::Relaxed);
    MOVED[2].fetch_add(plan.learn.len() as u64, Ordering::Relaxed);
}

/// A window found written that is in card memory the CPU maps but held: it
/// is not put there again.
pub(crate) fn written(key: (u64, u64)) {
    set_marks([(key, Mark::Written)]);
}

/// Every five seconds, from [`crate::shadow`]'s pick: what is there and
/// what it saved. `there`: windows and bytes in card memory the CPU maps,
/// and what those took since the last pick (read, copied, microseconds of
/// refreshes), summed since the last line.
pub(crate) fn line(there: (u64, u64), took: [u64; 3]) {
    static LAST: AtomicU64 = AtomicU64::new(0);
    static SUM: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    for (sum, n) in SUM.iter().zip(took) {
        sum.fetch_add(n, Ordering::Relaxed);
    }
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if last == 0 {
        LAST.store(now, Ordering::Relaxed);
        return;
    }
    if now < last + 5000 {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    let secs = (now - last) as f64 / 1000.0;
    let [read, copied, us] = SUM.each_ref().map(|s| s.swap(0, Ordering::Relaxed));
    let [promoted, demoted, held] = MOVED.each_ref().map(|s| s.swap(0, Ordering::Relaxed));
    let hot = MARKS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, |m| m.values().filter(|&&m| m == Mark::Hot).count());
    // shortcut: the bus is taken at 12 GB/s (PCIe 4.0 x8 as measured on
    // such cards), not timed; measure the lists in a replay to know.
    const BUS: f64 = 12e9;
    tracing::info!(
        "windows in card memory the CPU maps (VICTORY_BAR_SMART_MB): {} of {} MB in {} windows; {promoted} moved in, {demoted} out, \
         {held} hot but held by a slot or list in {secs:.0} s; {hot} ranges learned hot; per second they took {:.1} MB of reads from \
         the card's own memory (about {:.1} ms of bus a second, at 12 GB/s), {:.1} MB written through the bus by refreshes in \
         {:.1} ms, with no CPU's side to send",
        there.1 >> 20,
        most() >> 20,
        there.0,
        read as f64 / secs / 1e6,
        read as f64 / secs / BUS * 1e3,
        copied as f64 / secs / 1e6,
        us as f64 / secs / 1e3,
    );
}

#[cfg(test)]
mod tests {
    use super::{HOT, MOVES, Plan, Seen, pick};

    const MB: u64 = 1 << 20;

    fn seen(start: u64, heat: u64) -> Seen {
        Seen { key: (start, 4 * MB), len: 4 * MB, heat, mapped: false, carded: false, free: true, written: false }
    }

    #[test]
    fn card_sides_go_first_then_the_hottest() {
        let all = [
            seen(0, 10 * HOT),
            Seen { carded: true, ..seen(1, HOT) },
            seen(2, 20 * HOT),
            seen(3, HOT - 1),
        ];
        // Room for two: the carded one, then the hottest.
        let plan = pick(&all, 0, 8 * MB, u64::MAX);
        assert_eq!(plan.promote, [(1, 4 * MB), (2, 4 * MB)]);
        assert!(plan.demote.is_empty());
    }

    #[test]
    fn the_cards_room_bounds_all_but_card_sides() {
        let all = [seen(0, 10 * HOT), Seen { carded: true, ..seen(1, HOT) }];
        let plan = pick(&all, 0, 64 * MB, 0);
        assert_eq!(plan.promote, [(1, 4 * MB)]);
    }

    #[test]
    fn held_ones_are_learned_and_written_ones_never_go() {
        let all = [Seen { free: false, ..seen(0, 10 * HOT) }, Seen { written: true, ..seen(1, 10 * HOT) }];
        let plan = pick(&all, 0, 64 * MB, u64::MAX);
        assert_eq!(plan, Plan { learn: vec![(0, 4 * MB)], ..Plan::default() });
    }

    #[test]
    fn written_ones_leave_and_make_room() {
        let all = [Seen { mapped: true, written: true, ..seen(0, 0) }, seen(1, HOT)];
        let plan = pick(&all, 4 * MB, 4 * MB, u64::MAX);
        assert_eq!(plan.demote, [((0, 4 * MB), true)]);
        assert_eq!(plan.promote, [(1, 4 * MB)]);
    }

    #[test]
    fn a_cold_one_makes_way_only_for_a_much_hotter_one() {
        let there = Seen { mapped: true, ..seen(0, 3 * HOT) };
        // Twice as hot: not enough.
        let plan = pick(&[there, seen(1, 6 * HOT)], 4 * MB, 4 * MB, u64::MAX);
        assert_eq!(plan, Plan::default());
        let plan = pick(&[there, seen(1, 6 * HOT + 1)], 4 * MB, 4 * MB, u64::MAX);
        assert_eq!(plan.demote, [((0, 4 * MB), false)]);
        assert_eq!(plan.promote, [(1, 4 * MB)]);
        // One held by a slot does not move.
        let plan = pick(&[Seen { free: false, ..there }, seen(1, 100 * HOT)], 4 * MB, 4 * MB, u64::MAX);
        assert!(plan.promote.is_empty() && plan.demote.is_empty());
    }

    #[test]
    fn moves_are_few_at_a_time() {
        let all: Vec<Seen> = (0..10).map(|i| seen(i, HOT)).collect();
        assert_eq!(pick(&all, 0, u64::MAX, u64::MAX).promote.len(), MOVES);
    }
}
