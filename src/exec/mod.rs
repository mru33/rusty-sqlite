//! Query execution engine.

mod accumulator;
mod alter;
pub mod batch;
pub mod datetime;
pub mod eval;
pub mod executor;
pub mod params;
pub mod pragma;
mod sequence;
mod trigger;
pub mod vacuum;
mod values;
pub mod vector;
