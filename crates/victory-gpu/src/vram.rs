//! A controller for the card's own memory (`VICTORY_VRAM_CONTROL=1`; off
//! by default, and then nothing here runs).
//!
//! The system's budget for the card's memory moves under the process: in
//! one run it swung between 6.5 and 6.97 GB several times a second while
//! 6.83 GB were in use, a swing larger than the margin of a 95 % line. So
//! - plans are made against the lowest budget of the last 2 s
//!   ([`Window::planning`]), sampled every 100 ms before a submission;
//! - the texture queue (`resource::room`) closes when what is in use, with
//!   what is kept for copies not made yet, would pass 90 % of that, and
//!   opens again only after it stayed under 88 % for 2 s ([`Gate`]); the
//!   texture floor and `VICTORY_TEXTURE_BUDGET_MB` no longer pass it;
//! - past 95 % of the latest budget the sweep of idle texture copies runs
//!   at the next submission (every 500 ms at most: one look costs 8.6 ms
//!   on the submitting thread) instead of once a second, with the same idle
//!   times, and the trim counts the bytes let go in the last 3 s as gone
//!   already ([`pending`]).
//!
//! What the sweep may let go is bounded: copies of textures the title fills
//! (1.4 GB of 6.8 GB in use in that run, inside 2.4 GB of blocks that go
//! back only when empty). Render targets, card copies of title buffers and
//! uploads read at once are not gated here: a copy turned down is not asked
//! for again, and an upload denied changes the image.
//!
//! shortcut: sampled, not told: the system's budget notification is not
//! used; the 100 ms poll rides on submissions.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Whether the controller runs.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VRAM_CONTROL").is_some_and(|v| v == "1"))
}

/// How long the planning budget looks back, in ms.
const LOOK_BACK: u64 = 2000;
/// How long bytes let go count as on their way back, in ms (a piece of a
/// block rests 2.5 s; objects wait for the submissions that may use them).
const RELEASING: u64 = 3000;
/// The queue closes past this share of the planning budget, in percent,
const CLOSE: u64 = 90;
/// and opens again under this one, held for [`LOOK_BACK`].
const REOPEN: u64 = 88;
/// The sweep runs at once past this share of the latest budget.
const URGENT: u64 = 95;

/// Samples of the budget, (ms, bytes), oldest first.
#[derive(Default)]
struct Window(VecDeque<(u64, u64)>);

impl Window {
    /// Adds the budget seen at `now` (none: a zero budget).
    fn note(&mut self, now: u64, budget: u64) {
        if budget == 0 {
            return;
        }
        while self.0.front().is_some_and(|&(at, _)| at + LOOK_BACK < now) {
            self.0.pop_front();
        }
        self.0.push_back((now, budget));
    }

    /// The lowest budget seen in the last [`LOOK_BACK`] at `now`, with
    /// `latest` among them.
    fn planning(&self, now: u64, latest: u64) -> u64 {
        let low = self.0.iter().filter(|&&(at, _)| at + LOOK_BACK >= now).map(|&(_, b)| b).min();
        match (low, latest) {
            (Some(low), 0) => low,
            (Some(low), latest) => low.min(latest),
            (None, latest) => latest,
        }
    }
}

/// The texture queue's door: open, or closed and since when it stayed low.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Gate {
    Open,
    Closed { low_since: Option<u64>, since: u64 },
}

impl Gate {
    /// The door at `now` for `used` bytes against `budget`: whether it is open.
    fn step(&mut self, now: u64, used: u64, budget: u64) -> bool {
        let share = |percent: u64| u128::from(budget) * u128::from(percent) / 100;
        let used = u128::from(used);
        match *self {
            Gate::Open if used >= share(CLOSE) => *self = Gate::Closed { low_since: None, since: now },
            Gate::Open => {}
            Gate::Closed { low_since, since } => {
                if used >= share(REOPEN) {
                    *self = Gate::Closed { low_since: None, since };
                } else {
                    let low = low_since.unwrap_or(now);
                    *self = if now >= low + LOOK_BACK { Gate::Open } else { Gate::Closed { low_since: Some(low), since } };
                }
            }
        }
        *self == Gate::Open
    }
}

/// Bytes let go at moments, (ms, bytes), oldest first.
#[derive(Default)]
struct Released(VecDeque<(u64, u64)>);

impl Released {
    fn note(&mut self, now: u64, bytes: u64) {
        self.0.push_back((now, bytes));
    }

    /// The bytes let go in the last [`RELEASING`] at `now`.
    fn pending(&mut self, now: u64) -> u64 {
        while self.0.front().is_some_and(|&(at, _)| at + RELEASING < now) {
            self.0.pop_front();
        }
        self.0.iter().map(|&(_, b)| b).sum()
    }
}

struct State {
    window: Window,
    gate: Gate,
    released: Released,
}

static STATE: Mutex<State> =
    Mutex::new(State { window: Window(VecDeque::new()), gate: Gate::Open, released: Released(VecDeque::new()) });

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The latest budget and use seen, and when the use was last under the
/// budget (ms).
static LATEST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Since the last log line: ms over the latest budget, ms with the door
/// closed, bytes let go by the sweep, urgent sweeps.
static SINCE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The lowest budget of the last 2 s, `latest` (the budget asked now) among
/// them.
pub(crate) fn planning(latest: u64) -> u64 {
    state().window.planning(crate::host::now_ms(), latest)
}

/// The line the texture queue closes at, in bytes, with `latest` the budget
/// asked now: [`CLOSE`] of the planning budget.
pub(crate) fn line(latest: u64) -> u64 {
    planning(latest) / 100 * CLOSE
}

/// Whether the texture queue may make more copies with `projected` bytes in
/// use (what is kept for copies not made yet counted in) and `latest` the
/// budget asked now.
pub(crate) fn admit(projected: u64, latest: u64) -> bool {
    let now = crate::host::now_ms();
    let mut s = state();
    s.window.note(now, latest);
    let budget = s.window.planning(now, latest);
    s.gate.step(now, projected, budget)
}

/// The bytes the sweep let go lately, not yet given back to the system.
pub(crate) fn pending() -> u64 {
    state().released.pending(crate::host::now_ms())
}

/// The sweep let `bytes` go.
pub(crate) fn released(bytes: u64) {
    if bytes > 0 {
        state().released.note(crate::host::now_ms(), bytes);
        SINCE[2].fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Before a submission: samples the budget every 100 ms and, past
/// [`URGENT`] of it, sweeps idle texture copies (every 500 ms at most).
pub(crate) fn tick(host: &crate::host::Host) {
    static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    let now = crate::host::now_ms();
    let last = LAST[0].load(Ordering::Relaxed);
    if now < last + 100 || LAST[0].compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    let Some([budget, used, ..]) = host.video_memory_quiet() else {
        return;
    };
    let gap = now - last.min(now);
    {
        let mut s = state();
        s.window.note(now, budget);
        if matches!(s.gate, Gate::Closed { .. }) {
            SINCE[1].fetch_add(gap.min(1000), Ordering::Relaxed);
        }
    }
    let over = used > budget && budget > 0;
    if over {
        SINCE[0].fetch_add(gap.min(1000), Ordering::Relaxed);
    }
    LATEST[0].store(budget, Ordering::Relaxed);
    LATEST[1].store(used, Ordering::Relaxed);
    if budget > 0 && u128::from(used) * 100 >= u128::from(budget) * u128::from(URGENT) {
        let swept = LAST[1].load(Ordering::Relaxed);
        if now >= swept + 500 && LAST[1].compare_exchange(swept, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            SINCE[3].fetch_add(1, Ordering::Relaxed);
            crate::pool::room(Some([budget, used, 0, 0]));
            crate::resource::let_go_idle();
        }
    }
    let said = LAST[2].load(Ordering::Relaxed);
    if now >= said + 5000 && LAST[2].compare_exchange(said, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let planning = planning(budget);
        let [over_ms, closed_ms, let_go, urgent] = [0, 1, 2, 3].map(|i| SINCE[i].swap(0, Ordering::Relaxed));
        tracing::info!(
            planning_mb = planning >> 20,
            budget_mb = budget >> 20,
            used_mb = used >> 20,
            over_budget_s = over_ms as f64 / 1000.0,
            queue_closed_s = closed_ms as f64 / 1000.0,
            let_go_mb = let_go >> 20,
            pending_mb = pending() >> 20,
            reclaimable_mb = crate::resource::filled_bytes() >> 20,
            urgent_sweeps = urgent,
            "card memory control (VICTORY_VRAM_CONTROL)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_planning_budget_is_the_lowest_of_the_last_two_seconds() {
        let mut w = Window::default();
        assert_eq!(w.planning(0, 7000), 7000, "nothing seen: the latest");
        w.note(0, 6970);
        w.note(500, 6500);
        w.note(1000, 0);
        w.note(1500, 6900);
        assert_eq!(w.planning(1500, 6950), 6500);
        assert_eq!(w.planning(2400, 6950), 6500);
        // The 6,500 of 500 ms is past 2 s at 2,501.
        w.note(2501, 6950);
        assert_eq!(w.planning(2501, 6950), 6900);
        assert_eq!(w.planning(2501, 6000), 6000, "the latest counts too");
        assert_eq!(w.planning(2501, 0), 6900);
    }

    #[test]
    fn the_door_closes_at_ninety_and_opens_under_eighty_eight_held() {
        let mut g = Gate::Open;
        assert!(g.step(0, 890, 1000));
        assert!(!g.step(10, 900, 1000), "closes at 90 %");
        assert!(!g.step(20, 870, 1000));
        assert!(!g.step(1000, 879, 1000));
        assert!(!g.step(2000, 875, 1000), "low since 20: not 2 s yet");
        assert!(g.step(2020, 875, 1000), "2 s under 88 %");
        assert!(!g.step(2030, 950, 1000));
        assert!(!g.step(2040, 870, 1000));
        assert!(!g.step(3000, 885, 1000), "back over 88 %: the wait starts again");
        assert!(!g.step(4000, 800, 1000));
        assert!(g.step(6000, 800, 1000));
    }

    #[test]
    fn bytes_let_go_count_for_three_seconds() {
        let mut r = Released::default();
        r.note(0, 100);
        r.note(2000, 50);
        assert_eq!(r.pending(2000), 150);
        assert_eq!(r.pending(3000), 150);
        assert_eq!(r.pending(3001), 50);
        assert_eq!(r.pending(5001), 0);
    }
}
