//! The cell that holds the state of a track, and the states that snapshots
//! share (ADR 39). The loom test runs every interleaving of its threads.

#![expect(
    clippy::unwrap_used,
    reason = "helpers outside #[test] functions fail the test by panicking"
)]

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(not(loom))]
use std::{sync::Arc, thread};

use pathos_playback::state::StateCell;

/// Two threads try twice each to take the state, count the time they got it
/// in both of its numbers, and give it back. They never hold it at once, each
/// sees what the one before wrote, and no one has it at the end. Under loom,
/// each access also fails unless it happens after every earlier one.
fn take_from_two_threads() {
    fn take_twice(cell: &StateCell<[usize; 2]>) -> usize {
        let mut held = 0;
        for _ in 0..2 {
            if let Some(mut state) = cell.take() {
                assert_eq!(state[0], state[1]);
                state[0] += 1;
                thread::yield_now();
                state[1] += 1;
                held += 1;
            }
        }
        held
    }
    let cell = Arc::new(StateCell::new([0; 2]));
    let other = {
        let cell = cell.clone();
        thread::spawn(move || take_twice(&cell))
    };
    let held = take_twice(&cell) + other.join().unwrap();
    let state = cell.take().unwrap();
    assert!(held >= 2, "a thread alone gets the state each time");
    assert_eq!(*state, [held; 2]);
}

#[cfg(loom)]
#[test]
fn every_interleaving_gives_a_state_to_one_thread_at_a_time() {
    loom::model(take_from_two_threads);
}

#[cfg(not(loom))]
mod sequential {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Mutex;

    use pathos_playback::state::States;

    use super::*;

    #[test]
    fn concurrent_runs_give_a_state_to_one_thread_at_a_time() {
        for _ in 0..1000 {
            take_from_two_threads();
        }
    }

    /// A state stays taken while its guard lives, also after others found it
    /// taken, and what the guard wrote is there for the next one.
    #[test]
    fn a_state_is_taken_until_its_guard_is_dropped() {
        let cell = StateCell::new(1);
        let mut state = cell.take().unwrap();
        assert!(cell.take().is_none());
        assert!(cell.take().is_none());
        *state += 1;
        assert_eq!(*state, 2);
        drop(state);
        assert_eq!(cell.take().map(|state| *state), Some(2));
        assert_eq!(cell.take().map(|state| *state), Some(2));
    }

    #[test]
    fn a_panic_gives_the_state_back() {
        let cell = StateCell::new(1);
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let mut state = cell.take().unwrap();
            *state = 2;
            panic!("while the state is taken");
        }));
        assert!(panicked.is_err());
        assert_eq!(cell.take().map(|state| *state), Some(2));
    }

    /// The number that each of the states of a snapshot holds.
    fn numbers(states: &[std::sync::Arc<StateCell<usize>>]) -> Vec<usize> {
        states.iter().map(|state| *state.take().unwrap()).collect()
    }

    #[test]
    fn snapshots_share_the_states_of_the_tracks_they_have_in_common() {
        let made = Mutex::new(0);
        let mut states = States::default();
        let mut of = |tracks: usize| {
            states.of(&vec![(); tracks], |()| {
                *made.lock().unwrap() += 1;
                *made.lock().unwrap()
            })
        };
        let first = of(2);
        assert_eq!(numbers(&first), [1, 2]);
        let second = of(3);
        assert_eq!(numbers(&second), [1, 2, 3]);
        // The third track leaves and comes back with a new state, though a
        // snapshot that has its old one still lives.
        let third = of(2);
        assert_eq!(numbers(&third), [1, 2]);
        let fourth = of(3);
        assert_eq!(numbers(&fourth), [1, 2, 4]);
        assert_eq!(numbers(&second), [1, 2, 3]);
    }

    /// Between two snapshots, undo can remove a track and another edit can
    /// add one at its place.
    #[test]
    fn a_track_that_left_between_two_snapshots_gets_a_new_state() {
        let mut states = States::default();
        let _first = states.of(&[1, 2, 3], |&track| track);
        states.keep(3);
        states.keep(1);
        let second = states.of(&[10, 20, 30], |&track| track);
        assert_eq!(numbers(&second), [1, 20, 30]);
    }

    /// The last snapshot that has a state frees it, and a later one gets a
    /// new state: `States` keeps none alive.
    #[test]
    fn a_state_lives_as_long_as_the_snapshots_that_have_it() {
        let mut states = States::default();
        let first = states.of(&[1, 2], |&track| track);
        let second = states.of(&[1], |&track| track);
        let kept = std::sync::Arc::downgrade(&first[0]);
        let left = std::sync::Arc::downgrade(&first[1]);
        drop(first);
        assert!(kept.upgrade().is_some());
        assert!(left.upgrade().is_none());
        drop(second);
        assert!(kept.upgrade().is_none());
        assert_eq!(numbers(&states.of(&[10], |&track| track)), [10]);
    }
}
