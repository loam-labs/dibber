//! Assets a project needs that no chat model can write: images today.
//!
//! Reading order: `maker` (asks a server for one image), `swap` (chat model
//! out, image model in, and back).

pub mod maker;
pub mod swap;
