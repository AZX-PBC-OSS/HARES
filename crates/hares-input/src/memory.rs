//! Shared, saturating byte-estimation helpers.
//!
//! Every estimator is conservative: it counts the owner's own struct, every
//! owned heap allocation's capacity, and a small fixed allowance for map
//! buckets, and saturates rather than overflowing on absurd sizes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Checked addition that saturates at `usize::MAX`.
#[must_use]
pub(crate) fn add(left: usize, right: usize) -> usize {
    left.saturating_add(right)
}

/// Checked multiplication that saturates at `usize::MAX`.
#[must_use]
pub(crate) fn mul(left: usize, right: usize) -> usize {
    left.saturating_mul(right)
}

/// The bytes owned by an owned `String`: its struct header plus its heap
/// capacity, which may be larger than its logical length.
#[must_use]
pub(crate) fn string_bytes(value: &String) -> usize {
    add(std::mem::size_of::<String>(), value.capacity())
}

/// The bytes owned by an optional owned string.
#[must_use]
pub(crate) fn option_string_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, string_bytes)
}

/// The bytes retained by a shared `Arc<str>` slice: its length plus a
/// conservative header allowance, never a caller-owned capacity.
#[must_use]
pub(crate) fn shared_string_bytes(value: &Arc<str>) -> usize {
    add(std::mem::size_of::<String>(), value.len())
}

/// The bytes owned by a `Vec<T>`: its header plus its heap capacity.
#[must_use]
pub(crate) fn vec_bytes<T>(values: &Vec<T>) -> usize {
    add(
        std::mem::size_of::<Vec<T>>(),
        mul(values.capacity(), std::mem::size_of::<T>()),
    )
}

/// The bytes owned by an owned path's OS string buffer, using its allocated
/// capacity rather than its logical path length.
#[must_use]
pub(crate) fn path_bytes(path: &PathBuf) -> usize {
    path.capacity()
}

/// Heap storage owned by a schedule source beyond its inline representation.
#[must_use]
pub(crate) fn schedule_source_heap_bytes(source: &hares_types::ScheduleSourceConfig) -> usize {
    match source {
        hares_types::ScheduleSourceConfig::TimeWindows { windows, .. } => mul(
            windows.capacity(),
            std::mem::size_of::<hares_types::TimeWindow>(),
        ),
        hares_types::ScheduleSourceConfig::Constant(_)
        | hares_types::ScheduleSourceConfig::DailyProfile { .. }
        | hares_types::ScheduleSourceConfig::ColumnRef { .. }
        | hares_types::ScheduleSourceConfig::SolarAware { .. } => 0,
    }
}

/// A conservative hash-map allocation estimate: one entry slot plus an
/// allowance for hashbrown's control bytes per bucket.
#[must_use]
pub(crate) fn hash_map_bytes<K, V>(map: &HashMap<K, V>) -> usize {
    mul(
        map.capacity(),
        add(std::mem::size_of::<(K, V)>(), std::mem::size_of::<usize>()),
    )
}

#[cfg(test)]
mod tests {
    use super::{add, mul, path_bytes, string_bytes};

    #[test]
    fn arithmetic_saturates_instead_of_overflowing() {
        assert_eq!(add(usize::MAX, 1), usize::MAX);
        assert_eq!(mul(usize::MAX, 2), usize::MAX);
        assert_eq!(add(1, 2), 3);
        assert_eq!(mul(3, 4), 12);
    }

    #[test]
    fn owned_string_and_path_helpers_count_allocated_capacity() {
        let mut value = String::with_capacity(64);
        value.push('x');
        assert_eq!(
            string_bytes(&value),
            std::mem::size_of::<String>() + value.capacity()
        );

        let mut path = std::path::PathBuf::from("x");
        path.reserve(4096);
        assert_eq!(path_bytes(&path), path.capacity());
    }
}
