//! Which values the app may set, before the plugin is activated or while it
//! is active, and which that the plugin reports the app may keep.

use std::collections::HashMap;

use clack_extensions::params::{ParamInfoBuffer, ParamInfoFlags, PluginParams};
use clack_host::events::event_types::ParamValueEvent;
use clack_host::prelude::*;
use pathos_plugin_ipc::message::Change;
use pathos_plugin_ipc::output::Output;

use crate::plugin::Failure;

/// The most parameters of a plugin. It is far more than any needs, and only
/// keeps a wrong count from taking hours.
const MAX_PARAMETERS: u32 = 1_000_000;

/// What the plugin says about a parameter.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    min: f64,
    max: f64,
    is_read_only: bool,
}

impl Limits {
    fn check(self, id: u32, value: f64) -> Result<(), Failure> {
        let Self { min, max, .. } = self;
        if self.is_read_only {
            return Err(format!(
                "the plugin does not let a host set its parameter {id}"
            ));
        }
        if !(min.is_finite() && max.is_finite() && min <= max) {
            return Err(format!(
                "the range of parameter {id} of the plugin is not valid"
            ));
        }
        // No infinity is in a finite range, and no NaN is in any range.
        if !(min..=max).contains(&value) {
            return Err(format!(
                "parameter {id} cannot be {value}: it is from {min} to {max}"
            ));
        }
        Ok(())
    }
}

/// The limits of every parameter that the plugin describes.
pub fn read(
    params: &PluginParams,
    plugin: &PluginMainThreadHandle,
) -> Result<HashMap<ClapId, Limits>, Failure> {
    let count = params.count(plugin);
    if count > MAX_PARAMETERS {
        return Err(format!(
            "the plugin has {count} parameters, and at most {MAX_PARAMETERS} are supported"
        ));
    }
    let mut limits = HashMap::new();
    for index in 0..count {
        let mut buffer = ParamInfoBuffer::new();
        if let Some(info) = params.get_info(plugin, index, &mut buffer) {
            let of_this = Limits {
                min: info.min_value,
                max: info.max_value,
                is_read_only: info.flags.contains(ParamInfoFlags::IS_READONLY),
            };
            limits.insert(info.id, of_this);
        }
    }
    Ok(limits)
}

/// `values` in this order, if all of them can be set.
pub fn checked(
    params: &PluginParams,
    plugin: &PluginMainThreadHandle,
    values: &[(u32, f64)],
) -> Result<Vec<(ClapId, f64)>, Failure> {
    let limits = read(params, plugin)?;
    let mut checked = Vec::with_capacity(values.len());
    for &(id, value) in values {
        let (known, limits) = ClapId::from_raw(id)
            .and_then(|known| Some((known, limits.get(&known)?)))
            .ok_or_else(|| format!("the plugin has no parameter {id}"))?;
        limits.check(id, value)?;
        checked.push((known, value));
    }
    Ok(checked)
}

/// What the app is told of an output of the plugin about a parameter whose
/// limits are `limits`, if the plugin describes it. `read` gives the value
/// that the plugin's main thread has. Nothing is told of a parameter that the
/// host cannot set, since it can be a meter. A value that may not be
/// recorded or is not in the range, and a parameter that the plugin does not
/// describe, are another change: it may still change what the plugin plays.
pub fn change(
    output: Output,
    limits: Option<Limits>,
    read: impl FnOnce(u32) -> Option<f64>,
) -> Option<Change> {
    let Some(limits) = limits else {
        return Some(Change::Other);
    };
    if limits.is_read_only {
        return None;
    }
    let valid = |id, value| limits.check(id, value).is_ok().then_some(value);
    let change = match output {
        Output::Begin(id) => Some(Change::Begin(id)),
        Output::Value {
            id,
            value,
            record: true,
        } => valid(id, value).map(|value| Change::Value { id, value }),
        Output::Value { record: false, .. } => None,
        Output::End(id) => read(id)
            .and_then(|value| valid(id, value))
            .map(|value| Change::End { id, value }),
    };
    Some(change.unwrap_or(Change::Other))
}

/// The identifier of the parameter of an output.
pub fn id(output: Output) -> u32 {
    match output {
        Output::Begin(id) | Output::End(id) | Output::Value { id, .. } => id,
    }
}

/// The event that sets a parameter at the first frame.
pub fn event((id, value): (ClapId, f64)) -> ParamValueEvent {
    ParamValueEvent::new(0, id, Pckn::match_all(), value)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn number() -> impl Strategy<Value = f64> {
        let special = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, f64::MAX];
        prop_oneof![
            prop::sample::select(special.to_vec()),
            -2.0..2.0,
            any::<f64>()
        ]
    }

    proptest! {
        #[test]
        fn a_value_can_be_set_only_in_a_finite_range(
            (min, max, value) in (number(), number()).prop_flat_map(|(min, max)| {
                let edges = [min, max, min.next_down(), max.next_up()];
                let value = prop_oneof![prop::sample::select(edges.to_vec()), number()];
                (Just(min), Just(max), value)
            }),
            is_read_only in prop::bool::weighted(0.2),
        ) {
            let limits = Limits { min, max, is_read_only };
            let finite = [min, max, value].into_iter().all(f64::is_finite);
            let valid = finite && min <= value && value <= max && !is_read_only;
            prop_assert_eq!(limits.check(7, value).is_ok(), valid);
        }
    }
}
