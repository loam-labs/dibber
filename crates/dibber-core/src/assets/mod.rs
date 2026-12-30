//! Assets a project needs that no chat model can write: images today.
//!
//! An image goes through four steps, each its own file:
//! 1. `plan`: after the spec, a short model step lists the images it needs
//! 2. `pass`: chat model out, every ready image made, chat model back
//! 3. `judge`: the chat model looks at them and accepts, edits or redraws
//! 4. `ledger`: what a ticket remembers about each image, and the limits
//!
//! They look like one set because you pick the look from pictures first and it
//! becomes the project's art guide (`styles`), a variant is an edit of its
//! base (`ledger::BasedOn`), and the reviewer sees all of them side by side.
//!
//! While agents work, they can ask for more or send one back (`desk`).
//!
//! Underneath: `maker` (asks a server for one image), `swap` (one turn of the
//! graphics card, with `llm::gpu` and `llm::residency`) and `picture` (what
//! code can check and fix without a model). The orchestrator's `art.rs`
//! schedules it all.

pub mod desk;
pub mod judge;
pub mod ledger;
pub mod maker;
pub mod pass;
pub mod picture;
pub mod plan;
pub mod references;
pub mod styles;
pub mod swap;
