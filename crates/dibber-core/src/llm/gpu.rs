//! Who has the graphics card: chat calls or an asset pass.
//!
//! On one machine the chat model and the image model often don't fit in memory
//! together. So chat calls share a lease, and an asset pass (`assets::pass`)
//! holds it alone while the chat model is unloaded. There is one lease per app,
//! not per project: every open project uses the same card.
//!
//! A waiting pass goes before new chat calls. When one pass ends and another
//! project's is waiting, the image model stays warm for it.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::residency::Resident;

/// How often a waiter looks at the cancel flag.
const SLICE: Duration = Duration::from_millis(250);
/// How often a long wait says it is still waiting.
const SAY_AGAIN: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    /// Chat calls in flight.
    chats: usize,
    /// A pass holds the card.
    pass: bool,
    /// Passes waiting for it.
    waiting: usize,
    /// The last pass left the image model loaded for the next one, which then
    /// brings these chat models back.
    left: Option<Vec<Resident>>,
    /// How far the pass is, for whoever waits on it.
    note: String,
}

/// The lease itself. Use [`shared`]; tests make their own.
#[derive(Default)]
pub struct Gpu {
    state: Mutex<State>,
    changed: Condvar,
}

/// The app's one lease.
pub fn shared() -> Arc<Gpu> {
    static GPU: OnceLock<Arc<Gpu>> = OnceLock::new();
    GPU.get_or_init(Default::default).clone()
}

/// The right to make one chat call. Dropping it gives it back.
pub struct ChatSlot(Arc<Gpu>);

impl Drop for ChatSlot {
    fn drop(&mut self) {
        self.0.lock().chats -= 1;
        self.0.changed.notify_all();
    }
}

/// The card, held alone. Dropping it lets chat calls through again.
pub struct PassSlot {
    gpu: Arc<Gpu>,
    left: Vec<Resident>,
}

impl Drop for PassSlot {
    fn drop(&mut self) {
        let mut s = self.gpu.lock();
        s.pass = false;
        s.note.clear();
        drop(s);
        self.gpu.changed.notify_all();
    }
}

impl PassSlot {
    /// Say how far the pass is ("3 of 10 images").
    pub fn note(&self, note: impl Into<String>) {
        self.gpu.lock().note = note.into();
    }

    /// Chat models the pass before this one unloaded and left for this one to
    /// bring back.
    pub fn take_left(&mut self) -> Vec<Resident> {
        std::mem::take(&mut self.left)
    }

    /// Hand the loaded image model, and the chat models to bring back, to a
    /// pass that is already waiting. Some = nobody waits, so the caller does it.
    pub fn hand_over(&self, restore: Vec<Resident>) -> Option<Vec<Resident>> {
        let mut s = self.gpu.lock();
        if s.waiting == 0 {
            return Some(restore);
        }
        s.left = Some(restore);
        None
    }
}

impl Gpu {
    /// Lock, ignoring poison: the counts stay right even if a holder panicked.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wait until no pass has or wants the card. None = cancelled while waiting.
    pub fn chat(self: &Arc<Self>, cancelled: &dyn Fn() -> bool, on_wait: &mut dyn FnMut(&str)) -> Option<ChatSlot> {
        let mut s = self.wait(
            cancelled,
            on_wait,
            |s| !s.pass && s.waiting == 0,
            |s| {
                let how_far = if s.note.is_empty() { String::new() } else { format!(": {}", s.note) };
                format!("waiting while Dibber makes images{how_far}")
            },
        )?;
        s.chats += 1;
        drop(s);
        Some(ChatSlot(self.clone()))
    }

    /// Wait for the card alone. None = cancelled while waiting. A cancelled
    /// waiter that was promised a loaded image model still gets the card, so
    /// its cleanup can unload it: check the cancel flag before doing work.
    pub fn pass(self: &Arc<Self>, cancelled: &dyn Fn() -> bool, on_wait: &mut dyn FnMut(&str)) -> Option<PassSlot> {
        self.lock().waiting += 1;
        let got = self.wait(
            cancelled,
            on_wait,
            |s| !s.pass && s.chats == 0,
            |s| match s.pass {
                true => "waiting for another project's images".to_string(),
                false => "waiting for chat replies to finish".to_string(),
            },
        );
        match got {
            Some(mut s) => {
                s.waiting -= 1;
                s.pass = true;
                let left = s.left.take().unwrap_or_default();
                drop(s);
                Some(PassSlot { gpu: self.clone(), left })
            }
            None => {
                self.lock().waiting -= 1;
                self.changed.notify_all();
                None
            }
        }
    }

    fn wait(
        &self,
        cancelled: &dyn Fn() -> bool,
        on_wait: &mut dyn FnMut(&str),
        ready: fn(&State) -> bool,
        why: fn(&State) -> String,
    ) -> Option<MutexGuard<'_, State>> {
        let mut s = self.lock();
        let mut said: Option<Instant> = None;
        while !ready(&s) {
            if cancelled() && s.left.is_none() {
                return None;
            }
            if said.is_none_or(|at| at.elapsed() >= SAY_AGAIN) {
                said = Some(Instant::now());
                let note = why(&s);
                drop(s); // never call out while holding the lock
                on_wait(&note);
                s = self.lock();
                continue; // it may be free by now
            }
            s = self.changed.wait_timeout(s, SLICE).unwrap_or_else(|e| e.into_inner()).0;
        }
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn go() -> impl Fn() -> bool {
        || false
    }

    #[test]
    fn a_pass_waits_for_chats_and_holds_back_new_ones() {
        let gpu: Arc<Gpu> = Default::default();
        let a = gpu.chat(&go(), &mut |_| {}).unwrap();
        let _b = gpu.chat(&go(), &mut |_| {}).expect("chats share the card");
        drop(_b);
        let (g, order) = (gpu.clone(), Arc::new(Mutex::new(vec![])));
        let o = order.clone();
        let pass = std::thread::spawn(move || {
            let p = g.pass(&go(), &mut |_| {}).unwrap();
            p.note("1 of 2 images");
            o.lock().unwrap().push("pass");
            std::thread::sleep(Duration::from_millis(300));
            o.lock().unwrap().push("pass done");
        });
        while gpu.lock().waiting == 0 {
            std::thread::yield_now();
        }
        let (g, o) = (gpu.clone(), order.clone());
        let chat = std::thread::spawn(move || {
            let _c = g.chat(&go(), &mut |_| {}).unwrap();
            o.lock().unwrap().push("chat");
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(order.lock().unwrap().is_empty(), "the pass waits for the reply in flight");
        drop(a);
        pass.join().unwrap();
        chat.join().unwrap();
        assert_eq!(*order.lock().unwrap(), ["pass", "pass done", "chat"]);
    }

    #[test]
    fn a_waiting_chat_hears_how_far_the_pass_is_and_can_be_cancelled() {
        let gpu: Arc<Gpu> = Default::default();
        let p = gpu.pass(&go(), &mut |_| {}).unwrap();
        p.note("3 of 10 images");
        let stop = AtomicBool::new(false);
        let mut heard = String::new();
        let got = gpu.chat(&|| stop.load(Ordering::SeqCst), &mut |n| {
            heard = n.to_string();
            stop.store(true, Ordering::SeqCst);
        });
        assert!(got.is_none());
        assert_eq!(heard, "waiting while Dibber makes images: 3 of 10 images");
        assert_eq!(gpu.lock().chats, 0);
    }

    #[test]
    fn a_loaded_image_model_is_handed_over_even_to_a_cancelled_waiter() {
        let gpu: Arc<Gpu> = Default::default();
        let first = gpu.pass(&go(), &mut |_| {}).unwrap();
        assert!(first.hand_over(vec![]).is_some(), "nobody waits: unload it");
        let stop = Arc::new(AtomicBool::new(false));
        let (g, s) = (gpu.clone(), stop.clone());
        let second = std::thread::spawn(move || g.pass(&|| s.load(Ordering::SeqCst), &mut |_| {}).is_some());
        while gpu.lock().waiting == 0 {
            std::thread::yield_now();
        }
        assert!(first.hand_over(vec![]).is_none());
        stop.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        drop(first);
        assert!(second.join().unwrap(), "it gets the card, to unload the model");
        assert!(gpu.chat(&go(), &mut |_| {}).is_some());
    }

    #[test]
    fn a_panic_gives_the_card_back() {
        let gpu: Arc<Gpu> = Default::default();
        let g = gpu.clone();
        let _ = std::thread::spawn(move || {
            let _p = g.pass(&go(), &mut |_| {}).unwrap();
            panic!("pass blew up");
        })
        .join();
        assert!(gpu.chat(&go(), &mut |_| {}).is_some());
    }
}
