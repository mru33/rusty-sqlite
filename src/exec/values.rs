//! Value helpers shared by hashing, grouping and aggregation.

use std::cmp::Ordering;

use crate::storage::record::Value;

/// Hashes a grouping key so that values SQLite considers equal collide.
///
/// Integers and the reals they equal hash the same, NaN hashes like NULL and
/// -0.0 hashes like 0.
pub fn hash_values(values: &[Value]) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for value in values {
        match value {
            Value::Null => 0u8.hash(&mut hasher),
            Value::Integer(integer) => {
                1u8.hash(&mut hasher);
                (*integer as f64).to_bits().hash(&mut hasher);
            }
            Value::Real(real) if real.is_nan() => 0u8.hash(&mut hasher),
            Value::Real(real) => {
                1u8.hash(&mut hasher);
                // Normalize -0.0 so it hashes like 0.
                let real = if *real == 0.0 { 0.0 } else { *real };
                real.to_bits().hash(&mut hasher);
            }
            Value::Text(text) => {
                3u8.hash(&mut hasher);
                text.hash(&mut hasher);
            }
            Value::Blob(blob) => {
                4u8.hash(&mut hasher);
                blob.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// Whether two keys are equal under SQLite's value ordering.
pub fn values_equal(left: &[Value], right: &[Value]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.sort_cmp(b) == Ordering::Equal)
}
