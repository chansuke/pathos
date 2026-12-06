//! Which changes of a live plugin are one clean value (ADR 41): generated
//! gestures in all orders, with wrong, repeated and overlapping parameters,
//! old settings and other changes between them.

use pathos_live::gesture::{Change, Gesture, Gestures};
use proptest::prelude::*;

/// Takes each change under its settings number, and gives what each made.
fn take(gestures: &mut Gestures, changes: &[(u64, Change)]) -> Vec<Gesture> {
    let each = changes
        .iter()
        .map(|&(number, change)| gestures.take(number, change));
    each.collect()
}

fn value(id: u32, value: f64) -> Change {
    Change::Value { id, value }
}

fn end(id: u32, value: f64) -> Change {
    Change::End { id, value }
}

#[test]
fn a_clean_gesture_ends_with_its_last_value_or_the_one_at_its_end() {
    let mut gestures = Gestures::default();
    let changes = [
        (1, Change::Begin(7)),
        (1, value(7, 0.25)),
        (1, value(7, 0.5)),
        (1, end(7, 0.75)),
    ];
    let open = [Gesture::Open; 3];
    let ended = Gesture::Ended { id: 7, value: 0.5 };
    assert_eq!(
        take(&mut gestures, &changes),
        [&open[..], &[ended]].concat()
    );
    let without_value = [(2, Change::Begin(3)), (2, end(3, 0.75))];
    let ended = Gesture::Ended { id: 3, value: 0.75 };
    let made = take(&mut gestures, &without_value);
    assert_eq!(made, [Gesture::Open, ended]);
}

#[test]
fn whatever_does_not_fit_a_clean_gesture_is_unclear_and_closes_it() {
    let begin = (1, Change::Begin(7));
    for wrong in [
        (1, Change::Other),
        (1, Change::Begin(7)),
        (1, Change::Begin(8)),
        (1, value(8, 0.5)),
        (1, end(8, 0.5)),
        (2, value(7, 0.5)),
        (2, end(7, 0.5)),
    ] {
        let mut gestures = Gestures::default();
        let made = take(&mut gestures, &[begin, wrong]);
        assert_eq!(made, [Gesture::Open, Gesture::Unclear], "{wrong:?}");
        // The gesture that was open is closed, so its end is unclear too.
        assert_eq!(gestures.take(1, end(7, 0.5)), Gesture::Unclear, "{wrong:?}");
    }
    for alone in [value(7, 0.5), end(7, 0.5), Change::Other] {
        let mut gestures = Gestures::default();
        assert_eq!(gestures.take(1, alone), Gesture::Unclear, "{alone:?}");
    }
}

fn change() -> impl Strategy<Value = (u64, Change)> {
    let id = 1u32..4;
    let number = 1u64..3;
    let kind = prop_oneof![
        id.clone().prop_map(Change::Begin),
        (id.clone(), 0.0..1.0).prop_map(|(id, it)| value(id, it)),
        (id, 0.0..1.0).prop_map(|(id, it)| end(id, it)),
        Just(Change::Other),
    ];
    (number, kind)
}

proptest! {
    /// After any changes and then one that is unclear, a clean gesture ends
    /// once, with its last value. Each change of it that is replaced by
    /// another one is unclear, and no gesture ends after it, so no change
    /// disappears into a gesture that does not say it. The next clean
    /// gesture ends again.
    #[test]
    fn a_clean_gesture_ends_after_anything_and_anything_inside_it_is_unclear(
        before in prop::collection::vec(change(), 0..12),
        number in 1u64..3,
        id in 1u32..4,
        values in prop::collection::vec(0.0f64..1.0, 0..4),
        at_end in 0.0f64..1.0,
        foreign in change(),
        place in any::<prop::sample::Index>(),
    ) {
        let mut gestures = Gestures::default();
        take(&mut gestures, &before);
        prop_assert_eq!(gestures.take(1, Change::Other), Gesture::Unclear);
        let mut clean = vec![(number, Change::Begin(id))];
        clean.extend(values.iter().map(|&it| (number, value(id, it))));
        clean.push((number, end(id, at_end)));
        let last = values.last().copied().unwrap_or(at_end);
        let ended = Gesture::Ended { id, value: last };

        let made = take(&mut gestures, &clean);
        prop_assert_eq!(made.last(), Some(&ended));
        prop_assert!(made[..made.len() - 1].iter().all(|it| *it == Gesture::Open));

        let at = 1 + place.index(clean.len() - 1);
        let fits = match foreign {
            (n, Change::Value { id: other, .. }) => n == number && other == id,
            (n, Change::End { id: other, .. }) => n == number && other == id,
            _ => false,
        };
        let mut broken = clean.clone();
        broken.insert(at, foreign);
        let made = take(&mut gestures, &broken);
        if !fits {
            prop_assert_eq!(made[at], Gesture::Unclear);
            let ends = made[at..].iter().any(|it| matches!(it, Gesture::Ended { .. }));
            prop_assert!(!ends, "{:?}", made);
        }
        prop_assert_eq!(gestures.take(1, Change::Other), Gesture::Unclear);
        let made = take(&mut gestures, &clean);
        prop_assert_eq!(made.last(), Some(&ended));
    }
}
