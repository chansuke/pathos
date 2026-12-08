//! The state that a live plugin settled on, with which a capture compares
//! (ADR 41, `tla/PluginEdits.tla`).

use pathos_live::settled::{Saves, Settled};

fn saved(bytes: &[u8]) -> Result<Vec<u8>, String> {
    Ok(bytes.to_vec())
}

fn comparable(bytes: &[u8]) -> Settled {
    let (settled, saves) = Settled::new(saved(bytes), saved(bytes));
    assert_eq!(saves, Saves::Comparable);
    settled
}

/// Two saves with the same bytes make the saves comparable, and a capture
/// of those bytes is not stored. Other bytes are, and are settled then.
#[test]
fn a_capture_of_the_settled_bytes_is_not_stored() {
    let mut settled = comparable(b"one");
    assert_eq!(settled.capture(b"one".to_vec(), true), None);
    assert_eq!(
        settled.capture(b"two".to_vec(), true),
        Some(b"two".to_vec())
    );
    assert_eq!(settled.capture(b"two".to_vec(), true), None);
    assert_eq!(
        settled.capture(b"one".to_vec(), true),
        Some(b"one".to_vec())
    );
}

/// A capture that may not compare, such as the user's `Keep`, is stored
/// even with the settled bytes, and those stay settled.
#[test]
fn a_capture_that_may_not_compare_is_stored() {
    let mut settled = comparable(b"one");
    assert_eq!(
        settled.capture(b"one".to_vec(), false),
        Some(b"one".to_vec())
    );
    assert_eq!(settled.capture(b"one".to_vec(), true), None);
}

/// Saves that differ, or fail, make every capture stored, since bytes
/// cannot tell a change from an echo then.
#[test]
fn saves_that_differ_or_fail_are_not_comparable() {
    let (mut differ, saves) = Settled::new(saved(b"one"), saved(b"two"));
    assert_eq!(saves, Saves::Differ);
    assert_eq!(differ.capture(b"two".to_vec(), true), Some(b"two".to_vec()));
    assert_eq!(differ.capture(b"two".to_vec(), true), Some(b"two".to_vec()));

    let failed = Err::<Vec<u8>, _>("the plugin has no state".to_owned());
    for (first, second) in [(failed.clone(), saved(b"one")), (saved(b"one"), failed)] {
        let (mut settled, saves) = Settled::new(first, second);
        let reason = "the plugin has no state".to_owned();
        assert_eq!(saves, Saves::Failed(reason));
        assert_eq!(
            settled.capture(b"one".to_vec(), true),
            Some(b"one".to_vec())
        );
    }
}

/// After a group of values, the plugin's state is settled, unless it had
/// changed before: a capture must still find that change.
#[test]
fn values_settle_the_state_unless_the_plugin_changed_before() {
    let mut settled = comparable(b"one");
    settled.loaded(|| saved(b"values"));
    assert_eq!(settled.capture(b"values".to_vec(), true), None);

    settled.changed();
    settled.loaded(|| saved(b"changed and values"));
    assert_eq!(
        settled.capture(b"changed and values".to_vec(), true),
        Some(b"changed and values".to_vec())
    );
    // The capture settled it, so the next values do too.
    settled.loaded(|| saved(b"more values"));
    assert_eq!(settled.capture(b"more values".to_vec(), true), None);
}

/// A save after the values that fails makes the saves no longer
/// comparable, so the next capture is stored. One that is not comparable
/// does not save after the values.
#[test]
fn a_failed_save_after_the_values_stores_the_next_capture() {
    let mut settled = comparable(b"one");
    settled.loaded(|| Err::<Vec<u8>, _>("cannot save"));
    assert_eq!(
        settled.capture(b"one".to_vec(), true),
        Some(b"one".to_vec())
    );

    let (mut differ, _) = Settled::new(saved(b"one"), saved(b"two"));
    differ.loaded(|| -> Result<Vec<u8>, String> { panic!("saved for nothing") });
}
