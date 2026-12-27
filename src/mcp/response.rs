//! Shared JSON field and response fitting operations. Tool handlers supply
//! candidates and envelope size checks. This layer never invokes a tool.

use serde_json::{json, Value};

pub(super) fn set_optional(object: &mut Value, key: &str, value: Option<impl serde::Serialize>) {
    if let Some(value) = value {
        object[key] = json!(value);
    } else {
        object.as_object_mut().expect("JSON object").remove(key);
    }
}

pub(super) fn set_omission(object: &mut Value, key: &str, count: usize) {
    set_optional(object, key, (count > 0).then_some(count));
}

pub(super) fn fitting_item_count(maximum: usize, mut fits: impl FnMut(usize) -> bool) -> usize {
    let (mut low, mut high) = (0, maximum + 1);
    while high - low > 1 {
        let mid = (low + high) / 2;
        if fits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

pub(super) fn fit_response_prefix(
    maximum: usize,
    candidate: impl FnMut(usize) -> Value,
    fits: impl Fn(&Value) -> bool,
) -> Option<Value> {
    fit_response_prefix_with_bounds(maximum, None, None, candidate, fits)
}

pub(super) fn fit_response_prefix_with_bounds(
    maximum: usize,
    known_full_fits: Option<bool>,
    known_empty: Option<Value>,
    mut candidate: impl FnMut(usize) -> Value,
    fits: impl Fn(&Value) -> bool,
) -> Option<Value> {
    if known_full_fits != Some(false) {
        let full = candidate(maximum);
        if fits(&full) {
            return Some(full);
        }
    }
    let empty = match known_empty {
        Some(empty) => empty,
        None => {
            let empty = candidate(0);
            if !fits(&empty) {
                return None;
            }
            empty
        }
    };
    let count = fitting_item_count(maximum, |count| fits(&candidate(count)));
    Some(if count == 0 { empty } else { candidate(count) })
}
