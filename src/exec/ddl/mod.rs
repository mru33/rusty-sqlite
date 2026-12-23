#[allow(clippy::wildcard_imports)]
use super::*;

mod alter;
mod create;
mod drop;
mod index;
mod trigger;
mod view;

pub(in crate::exec) use alter::*;
pub(in crate::exec) use create::*;
pub(in crate::exec) use drop::*;
pub(in crate::exec) use index::*;
pub(in crate::exec) use trigger::*;
pub(in crate::exec) use view::*;
