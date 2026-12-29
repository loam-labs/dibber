//! A limit on parallel requests to one model server.
//!
//! Local servers (llama.cpp with one slot, LM Studio) queue or reject parallel
//! requests, so with `max_parallel > 1` runs would time out or thrash. A
//! provider can set `max_concurrent`; every client of the same server then
//! shares one `Gate`, found by URL, and holds a `Permit` for a whole request.
//! Plain blocking code (Mutex + Condvar), like the rest of the core.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// How often a waiter looks at the cancel flag.
const SLICE: Duration = Duration::from_millis(250);
/// How often a long wait says it is still waiting.
const SAY_AGAIN: Duration = Duration::from_secs(30);

struct State {
    /// Requests in flight.
    used: usize,
    /// Most at once (config can change while the app runs).
    limit: usize,
}

/// Limits how many model calls run at once; `acquire` hands out a permit.
pub struct Gate {
    state: Mutex<State>,
    freed: Condvar,
}

/// The right to make one request. Dropping it (finished, failed, panicked) frees the slot.
pub struct Permit {
    gate: Option<Arc<Gate>>,
    /// The share of the graphics card this request uses, if it competes for one.
    pub(super) gpu: Option<super::gpu::ChatSlot>,
}

impl Permit {
    /// No limit applies: nothing to give back.
    pub fn unlimited() -> Self {
        Permit { gate: None, gpu: None }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(gate) = self.gate.take() {
            gate.lock().used -= 1;
            gate.freed.notify_one();
        }
    }
}

impl Gate {
    /// A gate that lets `limit` calls through at a time (at least one).
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(State { used: 0, limit: limit.max(1) }), freed: Condvar::new() })
    }

    /// Lock, ignoring poison: the counts stay right even if a holder panicked.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_limit(&self, limit: usize) {
        self.lock().limit = limit.max(1);
        self.freed.notify_all();
    }

    /// Wait for a free slot. `on_wait` is called when the wait starts and
    /// every 30 seconds after (so callers can show signs of life);
    /// `cancelled` is checked every 250 ms. None = cancelled while waiting.
    pub fn acquire(self: &Arc<Self>, cancelled: &dyn Fn() -> bool, on_wait: &mut dyn FnMut()) -> Option<Permit> {
        let mut state = self.lock();
        let mut said: Option<Instant> = None;
        while state.used >= state.limit {
            if cancelled() {
                return None;
            }
            if said.is_none_or(|at| at.elapsed() >= SAY_AGAIN) {
                said = Some(Instant::now());
                drop(state); // never call out while holding the lock
                on_wait();
                state = self.lock();
                continue; // the slot may have freed meanwhile
            }
            state = self.freed.wait_timeout(state, SLICE).unwrap_or_else(|e| e.into_inner()).0;
        }
        state.used += 1;
        Some(Permit { gate: Some(self.clone()), gpu: None })
    }
}

/// The gate shared by everything that talks to the server at `base_url`,
/// with its limit set to `limit`.
pub fn gate_for(base_url: &str, limit: usize) -> Arc<Gate> {
    static GATES: OnceLock<Mutex<HashMap<String, Arc<Gate>>>> = OnceLock::new();
    let key = base_url.trim().trim_end_matches('/').to_lowercase();
    let mut gates = GATES.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let gate = gates.entry(key).or_insert_with(|| Gate::new(limit)).clone();
    gate.set_limit(limit);
    gate
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn the_extra_request_waits_until_a_slot_frees() {
        let gate = Gate::new(2);
        let (a, b) = (gate.acquire(&|| false, &mut || {}).unwrap(), gate.acquire(&|| false, &mut || {}).unwrap());
        let got = Arc::new(AtomicBool::new(false));
        let waited = Arc::new(AtomicUsize::new(0));
        let t = {
            let (gate, got, waited) = (gate.clone(), got.clone(), waited.clone());
            std::thread::spawn(move || {
                let third = gate.acquire(&|| false, &mut || {
                    waited.fetch_add(1, Ordering::SeqCst);
                });
                let _third = third.unwrap();
                got.store(true, Ordering::SeqCst);
            })
        };
        std::thread::sleep(Duration::from_millis(400));
        assert!(!got.load(Ordering::SeqCst), "both slots are taken");
        assert_eq!(waited.load(Ordering::SeqCst), 1, "it said it was waiting, once");
        drop(a);
        t.join().unwrap();
        assert!(got.load(Ordering::SeqCst));
        drop(b);
        assert_eq!(gate.lock().used, 0, "every permit was given back");
    }

    #[test]
    fn cancelling_stops_a_wait() {
        let gate = Gate::new(1);
        let _held = gate.acquire(&|| false, &mut || {}).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let t = {
            let (gate, cancel) = (gate.clone(), cancel.clone());
            std::thread::spawn(move || gate.acquire(&|| cancel.load(Ordering::SeqCst), &mut || {}).is_none())
        };
        std::thread::sleep(Duration::from_millis(300));
        cancel.store(true, Ordering::SeqCst);
        assert!(t.join().unwrap(), "gave up without a permit");
        assert_eq!(gate.lock().used, 1);
    }

    #[test]
    fn a_panicking_holder_still_frees_its_slot() {
        let gate = Gate::new(1);
        let g = gate.clone();
        let _ = std::thread::spawn(move || {
            let _p = g.acquire(&|| false, &mut || {}).unwrap();
            panic!("request blew up");
        })
        .join();
        assert!(gate.acquire(&|| false, &mut || {}).is_some());
    }

    #[test]
    fn one_gate_per_server_and_the_latest_limit_wins() {
        let a = gate_for("http://Example.test:8080/v1/", 1);
        let b = gate_for("http://example.test:8080/v1", 3);
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(a.lock().limit, 3);
        assert!(!Arc::ptr_eq(&a, &gate_for("http://other.test/v1", 1)));
    }
}
