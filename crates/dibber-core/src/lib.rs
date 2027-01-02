//! dibber-core: the agile process on rails, with no UI.
//!
//! Reading order for humans:
//! 1. `ticket`: the self-contained artifact every agent works from;
//!    `research`: what the refiner looked up, kept on it
//! 2. `workflow`: the rails (who does what, which moves are legal)
//! 3. `agent`: the LLM loop (prompt -> model -> tools -> outcome)
//! 4. `roles` + `prompts/`: what each agent is told and which tools it gets;
//!    `skills`: how-to guides agents load on demand (`use_skill`)
//! 5. `tools`: what agents can do (files, shell, terminal tools);
//!    `command_times`: how long commands usually take here, so a hung one is
//!    noticed in seconds
//! 6. `llm`: talking to models (OpenAI-compatible: Ollama, LM Studio, OpenRouter, ...)
//! 7. `orchestrator` + `events`: the single writer that schedules agents and
//!    applies their outcomes; the UI talks to it only through Command/Event.
//!    `orchestrator/mod.rs` has the loop and state; read the rest by topic:
//!    `lifecycle` (startup, saving, watchdog), `commands`, `workers`
//!    (scheduling, start/finish a run), `merging` + `landing` (local merges,
//!    PRs), `trunk`, `setup_card`, `acceptance`, `ceremony_runs`, `approvals`
//!    (assumptions, trust), `model_health`, `chat`, `effects`
//! 8. `escalation`, `board`, `git`, `github`, `metrics`, `config`: asking the
//!    human, tickets on disk, worktrees/commits/PRs, history, settings
//!    `archive`: finished tickets filed off the board, one index line each
//! 9. `setup`: is git ready, and where does finished work go (local or PRs);
//!    `autonomy`: which specs and merges get approved without you;
//!    `trust`: loosening or tightening that dial from your approval history
//! 10. `forecast`: when will it ship (Monte Carlo over `metrics` history);
//!     `inbox`: everything waiting on you, most urgent first (and what you
//!     can decide right there; `snooze` holds one until office hours);
//!     `digest`: what happened since you last looked; `health`: one light per project for the Home view;
//!     `priority`: which ticket goes first (score + manual rank)
//! 11. `ceremonies`: scheduled background agents that only propose tickets;
//!     `retro`: the numbers the retro ceremony works from (and the forecast
//!     calibration it applies); `docs` + `decisions`: what the docs gardener
//!     works from (merged code, your decisions for ADRs);
//!     `skillsmith`: each skill's scorecard, and the gate and approval for
//!     adding, keeping and retiring project skills
//! 12. `browser` + `shots`: a headless browser agents use to check UI work
//!     (`check_page`), and the before/after screenshots shown to you and in PRs;
//!     `files_server`: serves project files to it when no app is configured;
//!     `tdd`: the red-green proof that a change's new tests actually test it;
//!     `web`: keyless web search and page reading (`web_search`, `fetch_url`);
//!     `registry`: package pages, read from the registry's API
//! 13. `services`: backing services (databases…) in Docker, one copy per
//!     ticket, whose connection details reach every command as env vars
//!     `guide`: the first-run guide (tools on this computer, trying a model)
//! 14. `onboarding`: the one setup run of a new project (checks, preview,
//!     services, AGENTS.md) as a single card you approve
//! 15. `product`: `.dibber/product.md` (vision, users, goals, non-goals,
//!     constitution) that steers what agents refine and propose
//! 16. `walkthrough`: request-level acceptance: the tester walks a finished
//!     request's scenarios on the merged base. What looks broken is fixed
//!     first, then you accept or reply
//!
//! 17. `bench`: a fixed suite of requests run headless to A/B a prompt,
//!     skill or harness change (see docs/BENCHMARKS.md)
//! 18. `update`: is there a newer Dibber, and swapping to it when you click
//! 19. `assets`: images made by an image model, in one batch around one swap of
//!     the models, then looked at and corrected; `orchestrator/art.rs`
//!     schedules it, `llm::gpu` shares the graphics card
//!
//! Dibber is project-agnostic: everything about a specific codebase lives in
//! that repo's `.dibber/` folder (see `config.rs`).

pub mod agent;
pub mod archive;
pub mod ask;
pub mod assets;
pub mod assumptions;
pub mod autonomy;
pub mod bench;
pub mod board;
pub mod browser;
pub mod ceremonies;
pub mod command_times;
pub mod config;
pub mod decisions;
pub mod deeplink;
pub mod devcontainer;
pub mod digest;
pub mod docs;
pub mod egress;
pub mod envscrub;
pub mod escalation;
pub mod events;
pub mod features;
pub mod files_server;
pub mod forecast;
pub mod git;
pub mod github;
pub mod glance;
pub mod guide;
pub mod health;
pub mod holders;
pub mod inbox;
pub mod llm;
pub mod metrics;
pub mod onboarding;
pub mod orchestrator;
pub mod priority;
pub mod proc;
pub mod product;
pub mod registry;
pub mod research;
pub mod retro;
pub mod review;
pub mod roles;
pub mod services;
pub mod setup;
pub mod shots;
pub mod skills;
pub mod skillsmith;
pub mod smoke;
pub mod snooze;
pub mod tdd;
pub mod ticket;
pub mod timeline;
pub mod toolchain;
pub mod tools;
pub mod trust;
pub mod update;
pub mod volume;
pub mod walkthrough;
pub mod web;
pub mod workflow;
