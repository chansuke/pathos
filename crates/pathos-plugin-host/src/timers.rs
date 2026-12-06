//! The timers that a plugin registers with CLAP's `timer-support`. The main
//! thread calls them; this only keeps what is due.

use std::time::{Duration, Instant};

/// The shortest period. CLAP lets a host make a shorter one longer, and asks
/// it to allow at least 30 Hz.
pub const SHORTEST: Duration = Duration::from_millis(16);

/// The most timers that one plugin has at once.
pub const MOST: usize = 256;

/// CLAP's `CLAP_INVALID_ID`, which no timer gets.
const INVALID: u32 = u32::MAX;

#[derive(Debug)]
struct Timer {
    id: u32,
    period: Duration,
    due: Instant,
}

/// The timers in the order of their registration. An identifier is never
/// given twice.
#[derive(Debug, Default)]
pub struct Timers {
    list: Vec<Timer>,
    next_id: u32,
}

impl Timers {
    /// Registers a timer that is first due one period after `now`. Returns
    /// its identifier, or `None` if the plugin has the most timers or has
    /// used every identifier.
    pub fn register(&mut self, period_ms: u32, now: Instant) -> Option<u32> {
        if self.list.len() >= MOST || self.next_id == INVALID {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        let period = Duration::from_millis(period_ms.into()).max(SHORTEST);
        self.list.push(Timer {
            id,
            period,
            due: now + period,
        });
        Some(id)
    }

    /// Returns whether the timer was registered.
    pub fn unregister(&mut self, id: u32) -> bool {
        let before = self.list.len();
        self.list.retain(|timer| timer.id != id);
        self.list.len() < before
    }

    /// When the next timer is due.
    pub fn next_due(&self) -> Option<Instant> {
        self.list.iter().map(|timer| timer.due).min()
    }

    /// The timers that are due at `now`, in the order of their registration.
    pub fn due(&self, now: Instant) -> Vec<u32> {
        let due = self.list.iter().filter(|timer| timer.due <= now);
        due.map(|timer| timer.id).collect()
    }

    /// Whether the timer is still registered and due at `now`. If it is, it
    /// is due next one period after it was due, or one period after `now` if
    /// that is not later, so that a late timer is called once and not for
    /// each period that it missed.
    pub fn fire(&mut self, id: u32, now: Instant) -> bool {
        let Some(timer) = self.list.iter_mut().find(|timer| timer.id == id) else {
            return false;
        };
        if timer.due > now {
            return false;
        }
        let next = timer.due + timer.period;
        timer.due = if next > now { next } else { now + timer.period };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::main_loop::now;

    fn ms(count: u64) -> Duration {
        Duration::from_millis(count)
    }

    #[test]
    fn a_period_below_the_shortest_is_made_the_shortest() {
        let start = now();
        let mut timers = Timers::default();
        for (period, due) in [(0, 16), (1, 16), (15, 16), (16, 16), (17, 17), (33, 33)] {
            let id = timers.register(period, start).unwrap();
            assert_eq!(timers.next_due(), Some(start + ms(due)), "{period}");
            assert_eq!(
                timers.due(start + ms(due - 1)),
                Vec::<u32>::new(),
                "{period}"
            );
            assert_eq!(timers.due(start + ms(due)), vec![id], "{period}");
            assert!(timers.unregister(id));
        }
        assert_eq!(timers.next_due(), None);
    }

    #[test]
    fn a_timer_is_due_at_its_time_and_then_one_period_later() {
        let start = now();
        let mut timers = Timers::default();
        let id = timers.register(33, start).unwrap();
        assert!(!timers.fire(id, start + ms(32)), "not due yet");
        assert!(timers.fire(id, start + ms(33)));
        assert!(!timers.fire(id, start + ms(33)), "called once");
        assert_eq!(timers.next_due(), Some(start + ms(66)));
        // A little late: the next time does not move.
        assert!(timers.fire(id, start + ms(70)));
        assert_eq!(timers.next_due(), Some(start + ms(99)));
    }

    #[test]
    fn a_late_timer_is_called_once_and_not_for_each_period_it_missed() {
        let start = now();
        let mut timers = Timers::default();
        let id = timers.register(16, start).unwrap();
        let late = start + ms(1000);
        assert_eq!(timers.due(late), vec![id]);
        assert!(timers.fire(id, late));
        assert_eq!(timers.due(late), Vec::<u32>::new());
        assert_eq!(timers.next_due(), Some(late + ms(16)));
        // Exactly one period late is late too.
        let mut timers = Timers::default();
        let id = timers.register(16, start).unwrap();
        assert!(timers.fire(id, start + ms(32)));
        assert_eq!(timers.next_due(), Some(start + ms(48)));
    }

    #[test]
    fn the_due_timers_are_in_the_order_of_their_registration() {
        let start = now();
        let mut timers = Timers::default();
        let slow = timers.register(50, start).unwrap();
        let fast = timers.register(20, start).unwrap();
        let later = timers.register(100, start).unwrap();
        assert_eq!(timers.next_due(), Some(start + ms(20)));
        assert_eq!(timers.due(start + ms(20)), vec![fast]);
        assert_eq!(timers.due(start + ms(60)), vec![slow, fast]);
        assert_eq!(timers.due(start + ms(100)), vec![slow, fast, later]);
    }

    #[test]
    fn a_timer_that_is_unregistered_is_neither_due_nor_fired() {
        let start = now();
        let mut timers = Timers::default();
        let first = timers.register(16, start).unwrap();
        let second = timers.register(16, start).unwrap();
        let now = start + ms(16);
        assert_eq!(timers.due(now), vec![first, second]);
        assert!(timers.unregister(second));
        assert!(!timers.unregister(second), "only once");
        assert!(!timers.fire(second, now));
        assert!(timers.fire(first, now));
        assert_eq!(timers.due(now), Vec::<u32>::new());
        assert!(!timers.unregister(7), "never registered");
    }

    #[test]
    fn identifiers_are_never_given_twice() {
        let start = now();
        let mut timers = Timers::default();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..3 * MOST {
            let id = timers.register(33, start).unwrap();
            assert!(seen.insert(id), "{id} again");
            assert_ne!(id, INVALID);
            assert!(timers.unregister(id));
        }
        timers.next_id = INVALID - 1;
        assert_eq!(timers.register(33, start), Some(INVALID - 1));
        assert_eq!(timers.register(33, start), None, "the invalid identifier");
        assert_eq!(timers.register(33, start), None);
    }

    #[test]
    fn a_plugin_has_at_most_the_most_timers() {
        let start = now();
        let mut timers = Timers::default();
        let ids: Vec<_> = (0..MOST)
            .map(|_| timers.register(33, start).unwrap())
            .collect();
        assert_eq!(timers.register(33, start), None);
        assert!(timers.unregister(ids[7]));
        assert!(timers.register(33, start).is_some(), "room again");
        assert_eq!(timers.register(33, start), None);
    }
}
