//! One turn of the graphics card: chat model out, image model in, and back.
//!
//! [`Swap::begin`] waits for the card and unloads the chat models. Dropping
//! the `Swap` puts everything back, whatever happened in between.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use super::maker::{Ask, AssetMaker, ImageServer};
use crate::config::GlobalConfig;
use crate::llm::ModelServer;
use crate::llm::gpu::{self, Gpu, PassSlot};
use crate::llm::residency::Resident;

/// With less than this free, loading a model would push the whole machine
/// into swapping.
const MIN_FREE_RAM_MB: u64 = 4_000;
/// No image model fits in less.
const MIN_FREE_GPU_MB: u64 = 2_000;
/// How long a driver gets to hand back memory after a model is unloaded.
const SETTLE: Duration = Duration::from_secs(10);

/// What making assets needs: who makes them, and who has to make room.
pub struct AssetSetup {
    pub maker: Arc<dyn AssetMaker>,
    /// The image model's name, for messages.
    pub model: String,
    /// Take turns with the chat models (`[assets] batch`).
    pub batch: bool,
    /// The chat models on this machine.
    pub chats: Vec<ModelServer>,
    /// The app's lease; tests use their own.
    pub gpu: Arc<Gpu>,
    /// Is there room for the image model once chat is out? [`enough_memory`],
    /// which looks at the real machine; tests pretend.
    pub room: fn() -> Result<()>,
}

impl AssetSetup {
    /// What the config says. None = no image model is picked.
    pub fn from_config(g: &GlobalConfig) -> Result<Option<Self>> {
        let Some(server) = g.image_server()? else { return Ok(None) };
        Ok(Some(Self {
            model: server.model.clone(),
            maker: Arc::new(ImageServer::new(server)),
            batch: g.batches_assets(),
            chats: g.local_chat_models(),
            gpu: gpu::shared(),
            room: enough_memory,
        }))
    }
}

/// What the Test button in Settings found out.
pub struct Trial {
    pub image: Vec<u8>,
    /// Making the image, with loading its model.
    pub made_in: Duration,
    /// The whole turn, until the chat model was back.
    pub total: Duration,
    /// Models that take turns but can't be asked to free their memory.
    pub stuck: Vec<String>,
}

/// Make one image the way a pass does, so a problem shows up in Settings and
/// not halfway through a request.
pub fn try_out(setup: &AssetSetup) -> Result<Trial> {
    let started = Instant::now();
    let swap = Swap::begin(setup, &|| false, &mut |_| {})?.context("stopped")?;
    let making = Instant::now();
    let image = setup.maker.make(&Ask {
        prompt: "A small garden trowel stuck in a mound of soil, one green sprout, flat illustration, plain \
                 background"
            .into(),
        width: 1024,
        height: 1024,
        seed: 1,
        clear: false,
    })?;
    let made_in = making.elapsed();
    let mut stuck = swap.stuck.clone();
    if setup.batch && !setup.maker.unload()? {
        stuck.push(setup.model.clone());
    }
    drop(swap);
    Ok(Trial { image, made_in, total: started.elapsed(), stuck })
}

/// The image model's turn.
pub struct Swap {
    maker: Arc<dyn AssetMaker>,
    /// None = not taking turns: both models stay loaded.
    slot: Option<PassSlot>,
    /// The chat models that can be asked about their memory.
    chats: Vec<Resident>,
    /// The ones that were loaded, to bring back.
    restore: Vec<Resident>,
    /// The ones that can't be asked, by name: they stay loaded.
    pub stuck: Vec<String>,
}

impl Swap {
    /// Wait for the card and make room. `say` hears what is happening.
    /// Ok(None) = cancelled while waiting.
    pub fn begin(setup: &AssetSetup, cancelled: &dyn Fn() -> bool, say: &mut dyn FnMut(&str)) -> Result<Option<Self>> {
        let maker = setup.maker.clone();
        if !setup.batch {
            return Ok(Some(Self { maker, slot: None, chats: vec![], restore: vec![], stuck: vec![] }));
        }
        let Some(mut slot) = setup.gpu.pass(cancelled, say) else { return Ok(None) };
        // From here on, dropping `swap` puts things back.
        let restore = slot.take_left();
        let mut swap = Self { maker, slot: Some(slot), chats: vec![], restore, stuck: vec![] };
        for server in &setup.chats {
            match Resident::find(server) {
                Some(r) => swap.chats.push(r),
                None => {
                    say(&format!("{} can't be asked to free its memory, so it stays loaded", server.name));
                    swap.stuck.push(server.name.clone());
                }
            }
        }
        for r in swap.chats.clone() {
            if cancelled() {
                return Ok(None);
            }
            if r.loaded()? {
                say(&format!("unloading {}", r.name()));
                swap.restore.push(r.clone());
                r.unload(cancelled).with_context(|| format!("{} is still loaded", r.name()))?;
            }
        }
        (setup.room)()?;
        Ok(Some(swap))
    }

    /// Say how far the work is, to the chat calls waiting for the card.
    pub fn note(&self, note: impl Into<String>) {
        if let Some(s) = &self.slot {
            s.note(note);
        }
    }

    /// The chat model that is loaded again, because another program used it.
    /// Both models at once can take the whole machine's memory.
    pub fn chat_came_back(&self) -> Option<&str> {
        self.chats.iter().find(|r| r.loaded().unwrap_or(false)).map(Resident::name)
    }

    /// After running out of memory: a clean start for one more try.
    pub fn free_images(&self) {
        let _ = self.maker.unload();
    }
}

impl Drop for Swap {
    fn drop(&mut self) {
        let Some(slot) = &self.slot else { return };
        // The next project's pass uses the loaded image model, then brings chat back.
        let Some(restore) = slot.hand_over(std::mem::take(&mut self.restore)) else { return };
        let _ = self.maker.unload();
        for r in restore {
            // Not fatal: the next chat request asks for the model again anyway.
            let _ = r.load();
        }
    }
}

/// Refuse to load an image model when there clearly is no room for one.
pub fn enough_memory() -> Result<()> {
    // Zero means the system didn't say, and then memory is not held against it.
    let ram = sysinfo::System::new().map_or(0, |mut sys| {
        sys.refresh_memory();
        sys.available_memory() / 1_000_000
    });
    if ram > 0 && ram < MIN_FREE_RAM_MB {
        bail!("this machine has only {:.1} GB of memory free, too little to load an image model", ram as f64 / 1e3);
    }
    let started = Instant::now();
    while let Some(gpu) = free_gpu_mb().filter(|mb| *mb < MIN_FREE_GPU_MB) {
        if started.elapsed() > SETTLE {
            bail!("the graphics card has only {:.1} GB free, too little for an image model", gpu as f64 / 1e3);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Free memory on the graphics card, where NVIDIA's tool can say. With
/// several cards, the one with the most room.
fn free_gpu_mb() -> Option<u64> {
    let out = crate::proc::command("nvidia-smi")
        .args(["--query-gpu=memory.free", "--format=csv,noheader,nounits"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).max()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::maker::MakeError;
    use super::*;
    use crate::llm::fake_http::{FakeHttp, Reply};
    use serde_json::json;
    use std::sync::Mutex;

    /// What happened, in order, on the pretend machine.
    pub(crate) type Log = Arc<Mutex<Vec<String>>>;

    /// A pretend Basalt that notes when its model is unloaded and loaded.
    pub(crate) fn fake_chat(log: &Log) -> (FakeHttp, ModelServer) {
        let (log, loaded) = (log.clone(), Mutex::new(true));
        let http = FakeHttp::start(move |_, path, _| match path {
            "/health" => Reply::json(json!({ "service": "basalt" })),
            "/v1/status" => Reply::json(json!({ "loaded": *loaded.lock().unwrap(), "loading": false })),
            "/v1/load" | "/v1/unload" => {
                *loaded.lock().unwrap() = path == "/v1/load";
                log.lock().unwrap().push(format!("chat {}", path.trim_start_matches("/v1/")));
                Reply::json(json!({}))
            }
            _ => Reply::status(404, ""),
        });
        let server = ModelServer {
            name: "chat".into(),
            model: "m".into(),
            base_url: format!("{}/v1", http.url),
            api_key: None,
            api_key_env: String::new(),
        };
        (http, server)
    }

    struct Images(Log);

    impl AssetMaker for Images {
        fn make(&self, _: &Ask) -> Result<Vec<u8>, MakeError> {
            Ok(vec![])
        }
        fn unload(&self) -> Result<bool, MakeError> {
            self.0.lock().unwrap().push("images unload".into());
            Ok(true)
        }
    }

    fn setup(log: &Log, batch: bool, chats: Vec<ModelServer>, gpu: &Arc<Gpu>) -> AssetSetup {
        AssetSetup {
            maker: Arc::new(Images(log.clone())),
            model: "klein".into(),
            batch,
            chats,
            gpu: gpu.clone(),
            room: || Ok(()),
        }
    }

    #[test]
    fn chat_is_out_during_the_pass_and_back_after_even_when_it_panics() {
        let (log, gpu) = (Log::default(), Arc::<Gpu>::default());
        let (_http, chat) = fake_chat(&log);
        let s = setup(&log, true, vec![chat], &gpu);
        let l = log.clone();
        let _ = std::thread::spawn(move || {
            let swap = Swap::begin(&s, &|| false, &mut |_| {}).unwrap().unwrap();
            assert_eq!(swap.chat_came_back(), None);
            l.lock().unwrap().push("work".into());
            panic!("the pass blew up");
        })
        .join();
        assert_eq!(*log.lock().unwrap(), ["chat unload", "work", "images unload", "chat load"]);
        assert!(gpu.chat(&|| false, &mut |_| {}).is_some(), "chat calls go through again");
    }

    #[test]
    fn two_projects_share_one_swap() {
        let (log, gpu) = (Log::default(), Arc::<Gpu>::default());
        let (_http, chat) = fake_chat(&log);
        let first = Swap::begin(&setup(&log, true, vec![chat.clone()], &gpu), &|| false, &mut |_| {}).unwrap();
        let s = setup(&log, true, vec![chat], &gpu);
        let (tx, rx) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            drop(Swap::begin(&s, &|| false, &mut |_| tx.send(()).unwrap()).unwrap().unwrap());
        });
        rx.recv().unwrap(); // it is waiting now
        drop(first);
        second.join().unwrap();
        assert_eq!(*log.lock().unwrap(), ["chat unload", "images unload", "chat load"]);
    }

    #[test]
    fn a_chat_model_used_by_another_program_is_noticed() {
        let (log, gpu) = (Log::default(), Arc::<Gpu>::default());
        let (http, chat) = fake_chat(&log);
        let swap = Swap::begin(&setup(&log, true, vec![chat], &gpu), &|| false, &mut |_| {}).unwrap().unwrap();
        crate::llm::residency::call(&format!("{}/v1/load", http.url), None, Some(json!({})), SETTLE).unwrap();
        assert_eq!(swap.chat_came_back(), Some("chat"));
    }

    #[test]
    fn no_room_for_the_image_model_brings_chat_back() {
        let (log, gpu) = (Log::default(), Arc::<Gpu>::default());
        let (_http, chat) = fake_chat(&log);
        let mut s = setup(&log, true, vec![chat], &gpu);
        s.room = || bail!("the graphics card is full");
        assert!(Swap::begin(&s, &|| false, &mut |_| {}).is_err());
        assert_eq!(*log.lock().unwrap(), ["chat unload", "images unload", "chat load"]);
    }

    #[test]
    fn without_batching_nothing_is_unloaded() {
        let (log, gpu) = (Log::default(), Arc::<Gpu>::default());
        let (_http, chat) = fake_chat(&log);
        let _chatting = gpu.chat(&|| false, &mut |_| {}).unwrap();
        drop(Swap::begin(&setup(&log, false, vec![chat], &gpu), &|| false, &mut |_| {}).unwrap().unwrap());
        assert!(log.lock().unwrap().is_empty());
    }

    /// The real thing, with the models in your own config:
    /// `DIBBER_TEST_IMAGE="<provider>|<model>" cargo test -p dibber-core live_swap -- --ignored --nocapture`
    #[test]
    #[ignore = "needs a real chat server and image server on this machine"]
    fn live_swap() {
        let mut g = crate::config::GlobalConfig::load_or_init().unwrap();
        let picked = std::env::var("DIBBER_TEST_IMAGE").expect("DIBBER_TEST_IMAGE");
        let (provider, model) = picked.split_once('|').expect("provider|model");
        g.assets.image_provider = provider.into();
        g.assets.image_model = model.into();
        assert!(g.batches_assets(), "both on this machine");
        let s = AssetSetup::from_config(&g).unwrap().unwrap();
        let maker = s.maker.clone();
        let t = Instant::now();
        let swap = Swap::begin(&s, &|| false, &mut |n| println!("{n}")).unwrap().unwrap();
        println!("card is free after {:.1?}", t.elapsed());
        let ask =
            Ask { prompt: "a red barrel, flat game sprite".into(), width: 1024, height: 1024, seed: 1, clear: false };
        let first = maker.make(&ask).unwrap();
        println!("first image after {:.1?}, {} bytes", t.elapsed(), first.len());
        let blue = Ask { prompt: "Make the barrel blue. Keep everything else the same.".into(), ..ask };
        println!("edited: {:?} bytes, {:.1?}", maker.edit(&first, &blue).unwrap().map(|b| b.len()), t.elapsed());
        assert_eq!(swap.chat_came_back(), None);
        drop(swap);
        println!("back after {:.1?}", t.elapsed());
    }
}
