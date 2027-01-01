//! Running compiled GPU functions with `wgpu` (Vulkan, Metal, DX12 or
//! OpenGL, whichever the machine has).

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

pub use super::pool::BufferStats;
use super::pool::{Kind, Pool, PoolBuffer};
use super::wgsl::{fused_reduce_kernel, map_kernel, reduce_kernel, WORKGROUP};
use super::{ArraySource, GResult, GpuFn, Step};
use crate::array::{Array, View, WeakArray};
use crate::interp::pool::blocking;
use crate::value::Value;

/// The device every `pod[gpu]` in this process uses, until it's lost (see
/// [`gpu`]).
pub struct Gpu {
    lost: Arc<AtomicBool>,
    pub info: wgpu::AdapterInfo,
    /// Its number in `flock gpus` (from 1).
    pub number: usize,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// Compiled pipelines, by shader source.
    pipelines: Mutex<HashMap<String, Arc<wgpu::ComputePipeline>>>,
    /// Each function's kernels, by [`Kernels::id`].
    kernels: Mutex<HashMap<u64, Vec<Option<Arc<Kernel>>>>>,
    /// The results that stay on the GPU, by [`Resident::id`]: here, so that
    /// they go when the GPU is lost, also when nobody awaits them.
    results: Mutex<HashMap<u64, Arc<PoolBuffer>>>,
    /// Only for OpenGL: pods take turns while they set up and submit work.
    /// wgpu's OpenGL context has a lock of its own, which panics when a
    /// thread waits for it for more than a second (Windows) or six.
    turns: Option<Mutex<()>>,
    uploads: Mutex<UploadCache>,
    /// Held by a call that uploads arrays until they're in the cache, so
    /// pods that start together with the same array upload it once.
    uploading: Mutex<()>,
    buffers: Arc<Pool>,
    /// What `std.game` keeps on the GPU between pictures.
    #[cfg(feature = "game")]
    painter: Mutex<Option<crate::game::render::Painter>>,
    /// The kernels' constant inputs (see `Gpu::meta`), oldest first. They
    /// never change, so calls share them.
    metas: Mutex<VecDeque<(Meta, Arc<PoolBuffer>)>>,
    /// For tests (`FLOCK_GPU_BUFFERS=nan`): fill used buffers with NaN before
    /// using them again, so a kernel that doesn't write its whole output shows.
    fill_reused: bool,
    /// pod[gpu] submissions that may not have finished (oldest first), and
    /// the most there have been at once.
    queued: Mutex<VecDeque<wgpu::SubmissionIndex>>,
    peak_in_flight: AtomicUsize,
}

/// The most pod[gpu] submissions queued on the GPU at once.
pub const MAX_IN_FLIGHT: usize = 16;

/// A kernel's constant input: the number of elements, the scalar a
/// reduction writes, and whether this is the reduction's last pass.
type Meta = [u32; 3];

/// The most constant inputs kept for later calls.
const MAX_METAS: usize = 64;

static GPU: Mutex<Now> = Mutex::new(Now::New);

/// The device in use.
enum Now {
    New,
    Open(Arc<Gpu>),
    /// There never was one that works.
    Failed(String),
    /// This one was lost, and no other one has been opened since.
    Lost(Box<Before>),
}

/// What's known about a lost GPU.
struct Before {
    info: wgpu::AdapterInfo,
    number: usize,
    since: Instant,
}

/// Which GPU the `FLOCK_GPU` environment variable asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Choice {
    /// Not set: the best one that works.
    Auto,
    /// `off` or `0`: behave as if there were no GPU.
    Off,
    /// A number from `flock gpus` (from 1).
    Number(usize),
    /// A graphics API: `vulkan`, `metal`, `dx12` or `gl`.
    Api(wgpu::Backend),
    /// Part of a GPU's name (any case), e.g. `nvidia` or `basic`.
    Name(String),
}

impl Choice {
    pub fn parse(value: Option<&str>) -> Choice {
        let v = match value {
            Some(v) => v.trim().to_lowercase(),
            None => return Choice::Auto,
        };
        match v.as_str() {
            "" | "auto" => Choice::Auto,
            "off" | "0" | "none" => Choice::Off,
            "vulkan" | "vk" => Choice::Api(wgpu::Backend::Vulkan),
            "metal" => Choice::Api(wgpu::Backend::Metal),
            "dx12" | "d3d12" | "directx" => Choice::Api(wgpu::Backend::Dx12),
            "gl" | "opengl" | "gles" => Choice::Api(wgpu::Backend::Gl),
            _ => match v.parse::<usize>() {
                Ok(n) => Choice::Number(n),
                Err(_) => Choice::Name(v),
            },
        }
    }

    pub fn from_env() -> Choice {
        Choice::parse(std::env::var("FLOCK_GPU").ok().as_deref())
    }

    /// The numbers (indexes into `list`, which is in `flock gpus` order)
    /// this choice allows, best first.
    pub fn candidates(&self, list: &[wgpu::AdapterInfo]) -> Result<Vec<usize>, String> {
        let all = 0..list.len();
        let found: Vec<usize> = match self {
            Choice::Off => return Err("no GPU available: disabled by FLOCK_GPU=off".into()),
            Choice::Auto => all.collect(),
            Choice::Number(n) => {
                if *n > list.len() {
                    return Err(format!(
                        "FLOCK_GPU={n}, but there {} only {} GPU entr{}",
                        if list.len() == 1 { "is" } else { "are" },
                        list.len(),
                        if list.len() == 1 { "y" } else { "ies" }
                    ));
                }
                vec![n - 1]
            }
            Choice::Api(b) => all.filter(|&i| list[i].backend == *b).collect(),
            Choice::Name(s) => all
                .filter(|&i| list[i].name.to_lowercase().contains(s.as_str()))
                .collect(),
        };
        if found.is_empty() {
            return Err(match self {
                Choice::Api(b) => format!("FLOCK_GPU={} matches no GPU", api_name(*b)),
                Choice::Name(n) => format!("FLOCK_GPU={n} matches no GPU"),
                _ => "no GPU adapters found".to_string(),
            });
        }
        Ok(found)
    }
}

/// `FLOCK_GPU=off` makes Flock behave as if there were no GPU.
pub fn disabled() -> bool {
    Choice::from_env() == Choice::Off
}

fn instance() -> wgpu::Instance {
    wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env())
}

fn rank(t: wgpu::DeviceType) -> u8 {
    match t {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        wgpu::DeviceType::VirtualGpu => 2,
        wgpu::DeviceType::Other => 3,
        wgpu::DeviceType::Cpu => 4,
    }
}

fn api_rank(b: wgpu::Backend) -> u8 {
    match b {
        wgpu::Backend::Vulkan => 0,
        wgpu::Backend::Metal => 1,
        wgpu::Backend::Dx12 => 2,
        wgpu::Backend::Gl => 3,
        _ => 4,
    }
}

/// The name of a graphics API, as `flock gpus` shows it.
pub fn api_name(b: wgpu::Backend) -> &'static str {
    match b {
        wgpu::Backend::Vulkan => "Vulkan",
        wgpu::Backend::Metal => "Metal",
        wgpu::Backend::Dx12 => "DX12",
        wgpu::Backend::Gl => "OpenGL",
        wgpu::Backend::BrowserWebGpu => "WebGPU",
        _ => "other",
    }
}

pub fn kind_name(t: wgpu::DeviceType) -> &'static str {
    match t {
        wgpu::DeviceType::DiscreteGpu => "discrete GPU",
        wgpu::DeviceType::IntegratedGpu => "integrated GPU",
        wgpu::DeviceType::VirtualGpu => "virtual GPU",
        wgpu::DeviceType::Cpu => "software (runs on the CPU)",
        wgpu::DeviceType::Other => "other",
    }
}

/// The physical card behind an adapter. OpenGL adds driver details after a
/// `/` ("NVIDIA GeForce RTX 3080 Ti/PCIe/SSE2"), so they're left out.
fn card_key(info: &wgpu::AdapterInfo) -> String {
    let name = info.name.split('/').next().unwrap_or("");
    name.trim().to_lowercase()
}

/// One physical card and the ways (graphics APIs) to reach it.
pub struct Card {
    pub name: String,
    pub kind: wgpu::DeviceType,
    /// Indexes into the ordered adapter list.
    pub entries: Vec<usize>,
}

/// Puts adapters in `flock gpus` order: cards best first (discrete, then
/// integrated, virtual, software), and each card's APIs together (Vulkan,
/// Metal, DX12, then OpenGL). Returns the new order and the cards.
pub fn arrange(infos: &[wgpu::AdapterInfo]) -> (Vec<usize>, Vec<Card>) {
    let mut cards: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, info) in infos.iter().enumerate() {
        let key = card_key(info);
        match cards.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.push(i),
            None => cards.push((key, vec![i])),
        }
    }
    // OpenGL can't tell what kind of device it is ("other"), so a card's
    // kind is the best one any of its APIs reports.
    let kind_of = |list: &[usize]| {
        let known: Vec<wgpu::DeviceType> = list
            .iter()
            .map(|&i| infos[i].device_type)
            .filter(|t| *t != wgpu::DeviceType::Other)
            .collect();
        known
            .into_iter()
            .min_by_key(|t| rank(*t))
            .unwrap_or(wgpu::DeviceType::Other)
    };
    cards.sort_by_key(|(_, list)| rank(kind_of(list)));
    let mut order = Vec::new();
    let mut out = Vec::new();
    for (_, mut list) in cards {
        list.sort_by_key(|&i| api_rank(infos[i].backend));
        let kind = kind_of(&list);
        let name = infos[list[0]]
            .name
            .split('/')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        let start = order.len();
        order.extend(list.iter().copied());
        out.push(Card {
            name,
            kind,
            entries: (start..order.len()).collect(),
        });
    }
    (order, out)
}

/// Every adapter `wgpu` can see, in `flock gpus` order, and the cards.
fn listed(inst: &wgpu::Instance) -> (Vec<wgpu::Adapter>, Vec<Card>) {
    let adapters = pollster::block_on(inst.enumerate_adapters(wgpu::Backends::all()));
    let infos: Vec<wgpu::AdapterInfo> = adapters.iter().map(|a| a.get_info()).collect();
    let (order, cards) = arrange(&infos);
    let mut slots: Vec<Option<wgpu::Adapter>> = adapters.into_iter().map(Some).collect();
    let sorted = order.iter().map(|&i| slots[i].take().unwrap()).collect();
    (sorted, cards)
}

/// Every adapter, in `flock gpus` order, grouped by card.
pub fn adapters() -> (Vec<wgpu::AdapterInfo>, Vec<Card>) {
    let (list, cards) = listed(&instance());
    (list.iter().map(|a| a.get_info()).collect(), cards)
}

pub fn describe(info: &wgpu::AdapterInfo) -> String {
    let name = info.name.split('/').next().unwrap_or("").trim();
    format!("{name} through {}", api_name(info.backend))
}

/// The GPU, set up on first use.
///
/// It can be lost: its driver restarts (after a kernel that takes too long,
/// for example) or the card is unplugged. Everything on it is gone then, and
/// it never works again. So the next call opens a new one: the same card, or
/// another one if that's gone.
///
/// With DX12 a process has one device for each card, and can't open a new one
/// while anything still holds the lost one. So only this and running calls
/// hold a `Gpu`. Results and kernels are kept inside it (see `Gpu::results`).
pub fn gpu() -> Result<Arc<Gpu>, String> {
    if disabled() {
        return Err("no GPU available: disabled by FLOCK_GPU=off".into());
    }
    let mut now = lock(&GPU);
    match &*now {
        Now::Open(gpu) if !gpu.is_lost() => return Ok(gpu.clone()),
        Now::Failed(e) => return Err(e.clone()),
        Now::Open(gpu) => {
            let (info, number, last) = (gpu.info.clone(), gpu.number, Arc::downgrade(gpu));
            let since = Instant::now();
            *now = Now::Lost(Box::new(Before {
                info,
                number,
                since,
            }));
            // Calls on other threads find out soon too.
            blocking(|| {
                while last.strong_count() > 0 && since.elapsed() < SAME_CARD {
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        Now::New | Now::Lost(_) => {}
    }
    let opened = match &*now {
        Now::Lost(before) => match blocking(|| reopen(before)) {
            Ok(gpu) => gpu,
            // Not kept: the driver may still be starting.
            Err(e) => return Err(format!("{LOST}, and then: {e}")),
        },
        _ => match init() {
            Ok(gpu) => gpu,
            Err(e) => {
                *now = Now::Failed(e.clone());
                return Err(e);
            }
        },
    };
    let gpu = Arc::new(opened);
    *now = Now::Open(gpu.clone());
    Ok(gpu)
}

/// How long to try for the same card after it was lost: a driver takes a
/// moment to start.
const SAME_CARD: Duration = Duration::from_secs(2);

/// Is it the same card, through the same API?
fn same_entry(a: &wgpu::AdapterInfo, b: &wgpu::AdapterInfo) -> bool {
    let key = |i: &wgpu::AdapterInfo| (i.backend, i.vendor, i.device);
    key(a) == key(b) && a.name == b.name && a.device_pci_bus_id == b.device_pci_bus_id
}

/// Opens the lost GPU again, or after a while another one that `FLOCK_GPU`
/// allows.
fn reopen(before: &Before) -> Result<Gpu, String> {
    let was = describe(&before.info);
    loop {
        let (list, _) = listed(&instance());
        let same = list
            .iter()
            .find(|a| same_entry(&a.get_info(), &before.info));
        let why = match same.map(|a| open(a, before.number)) {
            Some(Ok(gpu)) => return Ok(gpu),
            Some(Err(e)) => e,
            None => format!("{was} isn't there any more"),
        };
        if before.since.elapsed() > SAME_CARD {
            // Its number can be another card's now.
            if let Choice::Number(_) = Choice::from_env() {
                return Err(why);
            }
            break;
        }
        drop(list);
        std::thread::sleep(Duration::from_millis(50));
    }
    let gpu = init()?;
    if !same_entry(&gpu.info, &before.info) {
        eprintln!(
            "warning: {was} was lost and can't be opened again: pod[gpu] now uses {}",
            describe(&gpu.info)
        );
    }
    Ok(gpu)
}

/// The start of an error message.
const LOST: &str = "the GPU was lost (its driver restarted, or it was unplugged)";

/// Lets `std.game` draw on the GPU. If the GPU is lost meanwhile, `draw` runs
/// once more on the new one.
#[cfg(feature = "game")]
pub(crate) fn draw_with<T>(
    draw: impl Fn(
        &wgpu::Device,
        &wgpu::Queue,
        &mut Option<crate::game::render::Painter>,
    ) -> Result<T, String>,
) -> Result<T, String> {
    let once = |gpu: &Gpu| {
        let mut painter = lock(&gpu.painter);
        let r = gpu.guarded(|| draw(&gpu.device, &gpu.queue, &mut painter));
        if r.is_err() {
            *painter = None; // it may be half done
        }
        r
    };
    let old = gpu()?;
    let r = once(&old);
    if !old.is_lost() {
        return r;
    }
    drop((r, old)); // before opening a new one
    let new = gpu()?;
    let r = once(&new);
    match new.is_lost() {
        true => Err(LOST.into()),
        false => r,
    }
}

/// For tests: the device itself.
#[doc(hidden)]
pub fn with_device(f: impl FnOnce(&wgpu::Device)) {
    if let Ok(gpu) = gpu() {
        f(&gpu.device);
    }
}

/// For tests: what happens when the driver restarts. With `in_use`, other
/// threads may be using the GPU: then it's only taken for lost, because
/// `destroy` panics while one of them copies something.
#[doc(hidden)]
pub fn lose_gpu(in_use: bool) {
    let Ok(gpu) = gpu() else { return };
    if in_use {
        gpu.lost.store(true, Ordering::Release);
    } else {
        gpu.device.destroy();
        // It says so once its work has ended.
        let _ = gpu.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

fn init() -> Result<Gpu, String> {
    let (list, _) = listed(&instance());
    let infos: Vec<wgpu::AdapterInfo> = list.iter().map(|a| a.get_info()).collect();
    let choice = Choice::from_env();
    let candidates = choice
        .candidates(&infos)
        .map_err(|e| format!("no GPU available ({e}); `flock gpus` shows what Flock can see"))?;
    let mut last_error = String::from("no GPU adapters found");
    for i in candidates {
        match open(&list[i], i + 1) {
            Ok(gpu) => return Ok(gpu),
            Err(e) => last_error = e,
        }
    }
    Err(format!(
        "no GPU available ({last_error}); `flock gpus` shows what Flock can see"
    ))
}

/// `number`: its place in `flock gpus`.
fn open(adapter: &wgpu::Adapter, number: usize) -> Result<Gpu, String> {
    let info = adapter.get_info();
    let caps = adapter.get_downlevel_capabilities();
    if !caps.flags.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS) {
        return Err(format!("{} can't run compute shaders", describe(&info)));
    }
    let desc = wgpu::DeviceDescriptor {
        label: Some("flock"),
        required_limits: adapter.limits(),
        ..Default::default()
    };
    let (device, queue) = pollster::block_on(adapter.request_device(&desc))
        .map_err(|e| format!("{}: {e}", describe(&info)))?;
    // wgpu panics on errors outside an error scope by default; all GPU work
    // runs inside one (see `Gpu::guarded`), so this is only a fallback.
    device.on_uncaptured_error(Arc::new(|e| eprintln!("GPU error: {e}")));
    // wgpu reports a lost device only here: calls that use it afterwards do
    // nothing, and may give no error.
    let lost = Arc::new(AtomicBool::new(false));
    let said = lost.clone();
    device.set_device_lost_callback(move |_, _| said.store(true, Ordering::Release));
    Ok(Gpu {
        lost,
        turns: (info.backend == wgpu::Backend::Gl).then(Mutex::default),
        info,
        number,
        device,
        queue,
        pipelines: Mutex::new(HashMap::new()),
        kernels: Mutex::default(),
        results: Mutex::default(),
        uploads: Mutex::new(UploadCache::default()),
        uploading: Mutex::default(),
        buffers: Pool::new(),
        #[cfg(feature = "game")]
        painter: Mutex::default(),
        metas: Mutex::default(),
        fill_reused: std::env::var_os("FLOCK_GPU_BUFFERS").is_some_and(|v| v == "nan"),
        queued: Mutex::new(Default::default()),
        peak_in_flight: AtomicUsize::new(0),
    })
}

/// A number that nothing else in this process has.
fn new_id() -> u64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed) + 1
}

impl Gpu {
    fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    fn kept_results(&self) -> MutexGuard<'_, HashMap<u64, Arc<PoolBuffer>>> {
        self.results.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn kept_kernels(&self) -> MutexGuard<'_, HashMap<u64, Vec<Option<Arc<Kernel>>>>> {
        self.kernels.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pipeline(&self, src: &str) -> Arc<wgpu::ComputePipeline> {
        let mut cache = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = cache.get(src) {
            return p.clone();
        }
        let module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("flock kernel"),
                source: wgpu::ShaderSource::Wgsl(src.into()),
            });
        let p = Arc::new(
            self.device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some("flock kernel"),
                    layout: None,
                    module: &module,
                    entry_point: Some("main"),
                    compilation_options: Default::default(),
                    cache: None,
                }),
        );
        cache.insert(src.to_string(), p.clone());
        p
    }

    /// A buffer for `bytes` bytes that the caller writes in full.
    fn buffer(&self, kind: Kind, bytes: u64) -> Arc<PoolBuffer> {
        self.used(kind, bytes)
            .unwrap_or_else(|| self.buffers.create(&self.device, kind, bytes, false))
    }

    /// A used buffer from the pool, with old data in it.
    fn used(&self, kind: Kind, bytes: u64) -> Option<Arc<PoolBuffer>> {
        let b = self.buffers.take(kind, bytes)?;
        if self.fill_reused {
            let nans = f32::NAN.to_le_bytes().repeat(b.size() as usize / 4);
            self.queue.write_buffer(b.raw(), 0, &nans);
        }
        Some(b)
    }

    /// A buffer holding `words`, written straight into memory the GPU can
    /// copy from.
    fn filled(
        &self,
        kind: Kind,
        words: impl ExactSizeIterator<Item = [u8; 4]>,
    ) -> Result<Arc<PoolBuffer>, String> {
        let bytes = words.len() as u64 * 4;
        if let Some(b) = self.used(kind, bytes) {
            // Written just before the next submission, so after everything
            // submitted so far, which may still be using the buffer.
            let size = wgpu::BufferSize::new(bytes).expect("not empty");
            let mut view = self
                .queue
                .write_buffer_with(b.raw(), 0, size)
                .ok_or("copying an array to the GPU failed")?;
            view.slice(..).into_chunks::<4>().0.write_iter(words);
            return Ok(b);
        }
        let b = self.buffers.create(&self.device, kind, bytes, true);
        let mut view = b
            .raw()
            .get_mapped_range_mut(..bytes)
            .map_err(|e| format!("copying an array to the GPU failed: {e}"))?;
        view.slice(..).into_chunks::<4>().0.write_iter(words);
        drop(view); // before `unmap`
        b.raw().unmap();
        Ok(b)
    }

    /// A buffer holding `data` (or one 0 if it's empty: a buffer can't be).
    fn storage(&self, data: &[f32]) -> Result<Arc<PoolBuffer>, String> {
        let data = if data.is_empty() { &[0.0][..] } else { data };
        self.filled(Kind::Storage, data.iter().map(|x| x.to_le_bytes()))
    }

    /// A buffer for `n` values that a kernel writes.
    fn empty(&self, n: u32) -> Arc<PoolBuffer> {
        self.buffer(Kind::Storage, n.max(1) as u64 * 4)
    }

    fn meta(&self, call: &mut Call<'_>, meta: Meta) -> Result<Arc<PoolBuffer>, String> {
        let metas = self.metas.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, b)) = metas.iter().find(|(m, _)| *m == meta) {
            return Ok(call.holds(b.clone()));
        }
        drop(metas);
        let [n, out_slot, is_final] = meta;
        let words = [n, out_slot, is_final, 0].map(u32::to_le_bytes);
        let b = self.filled(Kind::Uniform, words.into_iter())?;
        call.metas.push((meta, b.clone()));
        Ok(call.holds(b))
    }

    /// The pipeline of one of `gf`'s kernels, built the first time.
    fn kernel(
        &self,
        gf: &GpuFn,
        call: &mut Call<'_>,
        slot: usize,
        code: impl FnOnce() -> (String, Vec<usize>, bool),
    ) -> Arc<Kernel> {
        if let Some(k) = gf.kernels.get(self, slot) {
            return k;
        }
        let (src, used, uses_scalars) = code();
        let pipeline = self.pipeline(&src);
        let k = Arc::new(Kernel {
            layout: pipeline.get_bind_group_layout(0),
            pipeline,
            used,
            uses_scalars,
        });
        call.kernels.push((slot, k.clone()));
        k
    }

    fn dispatch(
        &self,
        enc: &mut wgpu::CommandEncoder,
        kernel: &Kernel,
        buffers: &[Arc<PoolBuffer>],
        n: u32,
    ) {
        let entries: Vec<wgpu::BindGroupEntry> = buffers
            .iter()
            .enumerate()
            .map(|(i, b)| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: b.binding(),
            })
            .collect();
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &kernel.layout,
            entries: &entries,
        });
        let groups = n.div_ceil(WORKGROUP);
        let x = groups.min(65_535);
        let y = groups.div_ceil(65_535);
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(&kernel.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(x, y, 1);
    }

    /// Run `f`, turning any GPU error it causes (invalid shader, buffer
    /// too large, out of memory...) into an `Err` instead of a panic. Each
    /// thread has its own error scopes, so a pod only sees its own errors.
    fn guarded<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _turn = self.turns.as_ref().map(lock);
        guarded_or(&self.device, f, || self.buffers.clear())
    }

    /// Queues a call's work on the GPU, or only its uploads if the call
    /// failed. Results stay on the GPU and the future completes now, so a
    /// loop can do this faster than the GPU runs it: past a limit, this waits
    /// for the oldest submission to finish first. The lock on `queued` is
    /// held until this one is submitted and counted, so threads can't pass
    /// the limit together.
    fn submit(&self, work: Option<wgpu::CommandBuffer>) -> Result<(), String> {
        let mut queued = lock(&self.queued);
        while queued.len() >= MAX_IN_FLIGHT {
            let oldest = queued.pop_front().expect("not empty");
            let done = wgpu::PollType::Wait {
                submission_index: Some(oldest),
                timeout: None,
            };
            blocking(|| self.device.poll(done))
                .map_err(|e| format!("the GPU stopped responding: {e}"))?;
        }
        // `None` only on the WebGPU backend, which can't wait for one
        // submission: there's nothing to keep in flight then.
        if let Some(index) = self.queue.submit(work) {
            queued.push_back(index);
        }
        self.peak_in_flight
            .fetch_max(queued.len(), Ordering::Relaxed);
        Ok(())
    }

    /// Copy `n` values of `buf` into a buffer the CPU can read, and submit
    /// everything recorded in `enc`.
    fn submit_read(
        &self,
        buf: &PoolBuffer,
        n: u32,
        mut enc: wgpu::CommandEncoder,
    ) -> Arc<PoolBuffer> {
        let size = (n.max(1) as u64) * 4;
        let staging = self.buffer(Kind::Readback, size);
        enc.copy_buffer_to_buffer(buf.raw(), 0, staging.raw(), 0, size);
        self.queue.submit([enc.finish()]);
        staging
    }

    /// Wait for the GPU, then read `n` values from a buffer made by `submit_read`.
    fn wait_read(&self, staging: &PoolBuffer, n: u32) -> Result<Vec<f32>, String> {
        let slice = staging.raw().slice(..staging.bytes());
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| format!("the GPU stopped responding: {e}"))?;
        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(format!("reading the result back from the GPU failed: {e}")),
            Err(_) => return Err("reading the result back from the GPU failed".into()),
        }
        let data = slice
            .get_mapped_range()
            .map_err(|e| format!("reading the result back from the GPU failed: {e}"))?;
        let (words, _) = data.as_chunks::<4>();
        let values = words
            .iter()
            .take(n as usize)
            .map(|c| f32::from_le_bytes(*c))
            .collect();
        drop(data); // before `unmap`
        staging.raw().unmap();
        staging.allow_reuse();
        Ok(values)
    }

    /// How many buffers were made and used again so far.
    pub fn buffer_stats(&self) -> BufferStats {
        self.buffers.stats()
    }

    #[cfg(test)]
    pub(super) fn device(&self) -> &wgpu::Device {
        &self.device
    }
}

/// The same for a device that isn't a [`Gpu`]: a window's.
#[cfg(feature = "game")]
pub(crate) fn guarded<T>(
    device: &wgpu::Device,
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    guarded_or(device, f, || {})
}

fn guarded_or<T>(
    device: &wgpu::Device,
    f: impl FnOnce() -> Result<T, String>,
    out_of_memory: impl FnOnce(),
) -> Result<T, String> {
    let filters = [
        wgpu::ErrorFilter::Validation,
        wgpu::ErrorFilter::OutOfMemory,
        wgpu::ErrorFilter::Internal,
    ];
    let scopes: Vec<wgpu::ErrorScopeGuard> = filters
        .iter()
        .map(|&filter| device.push_error_scope(filter))
        .collect();
    let result = f();
    let mut error = None;
    // Scopes are a stack: pop the last one pushed first.
    for scope in scopes.into_iter().rev() {
        if let Some(e) = pollster::block_on(scope.pop()) {
            error = Some(e);
        }
    }
    match error {
        Some(e) => {
            if matches!(e, wgpu::Error::OutOfMemory { .. }) {
                // Leave as much room as possible for the next call.
                out_of_memory();
            }
            Err(format!("the GPU reported an error: {e}"))
        }
        None => result,
    }
}

/// The GPU that draws in a window: the one `FLOCK_GPU` names, like
/// `pod[gpu]`, or another one if that can't.
#[cfg(feature = "game")]
pub(crate) fn for_window(
    instance: &wgpu::Instance,
    surface: &wgpu::Surface,
) -> Result<wgpu::Adapter, String> {
    let (mut list, _) = listed(instance);
    let infos: Vec<wgpu::AdapterInfo> = list.iter().map(|a| a.get_info()).collect();
    if disabled() {
        return Err("there's no GPU: disabled by FLOCK_GPU=off".into());
    }
    let mut order = Choice::from_env().candidates(&infos).unwrap_or_default();
    order.extend(0..list.len());
    let found = order.into_iter().find(|&i| {
        let can = surface.get_capabilities(&list[i]);
        !can.formats.is_empty() && !can.present_modes.is_empty()
    });
    found
        .map(|i| list.swap_remove(i))
        .ok_or_else(|| "no GPU can draw in a window here".into())
}

/// Locks something another pod may hold while it waits for the GPU or copies
/// a large array: meanwhile the pool lets another pod run.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.try_lock() {
        Ok(guard) => guard,
        Err(_) => blocking(|| m.lock().unwrap_or_else(|e| e.into_inner())),
    }
}

fn to_f32(v: &Value) -> Result<f32, String> {
    match v {
        Value::F32(x) => Ok(*x),
        other => Err(format!(
            "pod[gpu] expected an f32, got a {}",
            other.type_name()
        )),
    }
}

/// The numbers in an `[f32]`, copied only if they're stored as `Value`s.
pub(crate) fn to_f32s(items: &Array) -> Result<Cow<'_, [f32]>, String> {
    match items.view() {
        View::F32(xs) => Ok(Cow::Borrowed(xs)),
        _ => items.iter().map(|v| to_f32(&v)).collect(),
    }
}

/// A pod[gpu] argument: a value from the CPU, or the result of an earlier
/// pod[gpu] that's still on the GPU (future chaining).
pub enum GpuArg {
    Value(Value),
    Gpu(Arc<Resident>),
}

/// A pod[gpu] result that stays on the GPU until someone needs it on the
/// CPU: `await` reads it back; another `pod[gpu]` uses it directly.
pub struct Resident {
    gpu: Weak<Gpu>,
    /// Its buffer in `Gpu::results`.
    id: u64,
    len: u32,
    /// An `f32` result (one element) rather than an `[f32]`.
    scalar: bool,
}

impl Drop for Resident {
    fn drop(&mut self) {
        if let Some(gpu) = self.gpu.upgrade() {
            let buffer = gpu.kept_results().remove(&self.id);
            drop(buffer);
        }
    }
}

impl Resident {
    fn new(gpu: &Arc<Gpu>, buffer: Arc<PoolBuffer>, len: u32, scalar: bool) -> Resident {
        let id = new_id();
        gpu.kept_results().insert(id, buffer);
        Resident {
            gpu: Arc::downgrade(gpu),
            id,
            len,
            scalar,
        }
    }

    /// `None`: it's on another GPU, which was lost.
    fn buffer(&self, gpu: &Gpu) -> Option<Arc<PoolBuffer>> {
        gpu.kept_results().get(&self.id).cloned()
    }

    /// Copy the result to the CPU (waiting for the GPU to finish it).
    pub fn download(&self) -> Result<Value, String> {
        let gone = || format!("{LOST} before this result was read back");
        let gpu = self.gpu.upgrade().ok_or_else(gone)?;
        let r = self.read(&gpu);
        match gpu.is_lost() {
            true => Err(gone()),
            false => r,
        }
    }

    fn read(&self, gpu: &Gpu) -> Result<Value, String> {
        let buffer = self.buffer(gpu).ok_or(LOST)?;
        let staging = gpu.guarded(|| {
            let enc = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            Ok(gpu.submit_read(&buffer, self.len, enc))
        })?;
        let data = gpu.wait_read(&staging, self.len)?;
        if self.scalar {
            return Ok(Value::F32(data.first().copied().unwrap_or(f32::NAN)));
        }
        let items = Array::from(data);
        // Passing this array to another pod[gpu] won't upload it again.
        gpu.remember(&items, &buffer, self.len);
        Ok(Value::Array(items))
    }
}

/// Arrays already on the GPU, by identity: an array passed to several
/// pod[gpu] calls is uploaded once, and an awaited pod[gpu] result passed
/// back in isn't uploaded at all. Arrays are values that never change, so
/// a live array with the same address is the same array. Entries for
/// arrays that no longer exist are dropped; the cache holds at most
/// `CACHE_BYTES` (oldest dropped first).
#[derive(Default)]
pub(crate) struct UploadCache {
    entries: Vec<CacheEntry>,
    bytes: u64,
}

struct CacheEntry {
    array: WeakArray,
    buffer: Arc<PoolBuffer>,
    len: u32,
}

const CACHE_BYTES: u64 = 512 << 20;

/// Frees the GPU copies of arrays that no longer exist. (Otherwise the next
/// upload does it; an isolated pod's process may never have one.)
pub fn free_unused_uploads() {
    let gpu = match &*lock(&GPU) {
        Now::Open(gpu) => gpu.clone(),
        _ => return,
    };
    {
        let mut cache = gpu.uploads.lock().unwrap_or_else(|e| e.into_inner());
        cache.drop_dead();
        drop(cache);
        let _ = gpu.device.poll(wgpu::PollType::Poll);
    }
}

impl UploadCache {
    fn drop_dead(&mut self) {
        self.entries.retain(|e| e.array.is_alive());
        self.bytes = self.entries.iter().map(|e| e.buffer.size()).sum();
    }

    fn find(&mut self, items: &Array) -> Option<(Arc<PoolBuffer>, u32)> {
        self.drop_dead();
        let hit = self
            .entries
            .iter()
            .find(|e| e.array.is(items))
            .map(|e| (e.buffer.clone(), e.len));
        hit
    }

    fn insert(&mut self, items: &Array, buffer: &Arc<PoolBuffer>, len: u32) {
        let size = buffer.size();
        if size > CACHE_BYTES {
            return;
        }
        while self.bytes + size > CACHE_BYTES && !self.entries.is_empty() {
            let old = self.entries.remove(0);
            self.bytes -= old.buffer.size();
        }
        self.entries.push(CacheEntry {
            array: items.downgrade(),
            buffer: buffer.clone(),
            len,
        });
        self.bytes += size;
    }
}

impl Gpu {
    fn remember(&self, items: &Array, buffer: &Arc<PoolBuffer>, len: u32) {
        let mut cache = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        if cache.find(items).is_none() {
            cache.insert(items, buffer, len);
        }
    }

    fn cached(&self, items: &Array) -> Option<(Arc<PoolBuffer>, u32)> {
        let mut cache = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        cache.find(items)
    }

    /// The GPU copy of an array argument: from the cache, or uploaded now.
    /// A new upload is cached by [`Gpu::keep`] only once the whole
    /// submission has succeeded (a failed one may leave a broken buffer).
    fn upload<'a>(
        &'a self,
        call: &mut Call<'a>,
        v: &Value,
    ) -> Result<(Arc<PoolBuffer>, u32), String> {
        let Value::Array(items) = v else {
            return Err(format!(
                "pod[gpu] expected an [f32], got a {}",
                v.type_name()
            ));
        };
        let mut cached = self.cached(items);
        if cached.is_none() && call.uploading.is_none() {
            call.uploading = Some(lock(&self.uploading));
            // The call this one waited for may have uploaded it.
            cached = self.cached(items);
        }
        if let Some((buffer, len)) = cached {
            call.moved.reused += 1;
            return Ok((call.holds(buffer), len));
        }
        let data = to_f32s(items)?;
        let len = u32::try_from(data.len())
            .map_err(|_| "this array is too large for the GPU".to_string())?;
        let buffer = call.holds(self.storage(&data)?);
        call.uploads.push((items.clone(), buffer.clone(), len));
        call.moved.uploaded += 1;
        Ok((buffer, len))
    }

    /// Keep what a call that succeeded made for later calls: the arrays it
    /// uploaded, its kernels and their constant inputs. Its other buffers go
    /// back to the pool once nothing uses them.
    fn keep(self: &Arc<Self>, gf: Option<&GpuFn>, call: Call) {
        call.buffers.iter().for_each(|b| b.allow_reuse());
        for (items, buffer, len) in &call.uploads {
            self.remember(items, buffer, *len);
        }
        if let Some(gf) = gf {
            gf.kernels.keep(self, call.kernels);
        }
        if !call.metas.is_empty() {
            let mut metas = self.metas.lock().unwrap_or_else(|e| e.into_inner());
            metas.extend(call.metas);
            let extra = metas.len().saturating_sub(MAX_METAS);
            metas.drain(..extra);
        }
    }

    #[cfg(test)]
    fn is_cached(&self, v: &Value) -> bool {
        matches!(v, Value::Array(items) if self.cached(items).is_some())
    }
}

/// What a pod[gpu] call uses while it's being set up.
#[derive(Default)]
struct Call<'a> {
    /// Every buffer it uses, except results of earlier calls (its arguments
    /// hold those): none goes back to the pool before the work is submitted.
    buffers: Vec<Arc<PoolBuffer>>,
    uploads: Vec<(Array, Arc<PoolBuffer>, u32)>,
    kernels: Vec<(usize, Arc<Kernel>)>,
    metas: Vec<(Meta, Arc<PoolBuffer>)>,
    moved: Moved,
    /// From the first upload until the call is kept or fails.
    uploading: Option<MutexGuard<'a, ()>>,
}

impl Call<'_> {
    fn holds(&mut self, b: Arc<PoolBuffer>) -> Arc<PoolBuffer> {
        self.buffers.push(b.clone());
        b
    }
}

/// A kernel ready to run.
struct Kernel {
    pipeline: Arc<wgpu::ComputePipeline>,
    layout: wgpu::BindGroupLayout,
    /// The step's inputs that it reads.
    used: Vec<usize>,
    uses_scalars: bool,
}

/// A [`GpuFn`]'s kernels, by position: two for each step (a reduction's
/// first pass and its other passes), then the one that computes a scalar
/// result. Built the first time they run, so later calls don't generate the
/// shader code again. They're in `Gpu::kernels`, and go with the GPU.
pub struct Kernels {
    id: u64,
    /// The last GPU that has some.
    gpu: Mutex<Weak<Gpu>>,
}

impl Default for Kernels {
    fn default() -> Kernels {
        Kernels {
            id: new_id(),
            gpu: Mutex::default(),
        }
    }
}

impl Drop for Kernels {
    fn drop(&mut self) {
        let gpu = self.gpu.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(gpu) = gpu.upgrade() {
            let list = gpu.kept_kernels().remove(&self.id);
            drop(list);
        }
    }
}

impl Kernels {
    fn get(&self, gpu: &Gpu, slot: usize) -> Option<Arc<Kernel>> {
        gpu.kept_kernels().get(&self.id)?.get(slot)?.clone()
    }

    fn keep(&self, gpu: &Arc<Gpu>, new: Vec<(usize, Arc<Kernel>)>) {
        if new.is_empty() {
            return;
        }
        *self.gpu.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(gpu);
        let mut kept = gpu.kept_kernels();
        let list = kept.entry(self.id).or_default();
        for (slot, k) in new {
            if list.len() <= slot {
                list.resize(slot + 1, None);
            }
            list[slot] = Some(k);
        }
    }
}

/// A copy of a function may be changed, so it builds its own.
impl Clone for Kernels {
    fn clone(&self) -> Kernels {
        Kernels::default()
    }
}

impl std::fmt::Debug for Kernels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Kernels")
    }
}

/// Run a compiled function on the GPU. Returns once the work is submitted:
/// the result stays on the GPU until it's read back or used by another
/// pod[gpu]. Work is queued in order, so a later pod[gpu] that uses this
/// result runs after it without the CPU waiting.
pub fn run(gf: &GpuFn, args: &[GpuArg]) -> Result<(Resident, Moved), String> {
    let gpu = gpu()?;
    let r = run_on(&gpu, gf, args);
    if !gpu.is_lost() {
        return r;
    }
    // Often it's this call that finds out. A new GPU can run it, if it has
    // all its arguments. Only once: this call may be the reason.
    drop((r, gpu)); // before opening a new one
    let gpu = self::gpu()?;
    let r = run_on(&gpu, gf, args);
    match gpu.is_lost() {
        true => Err(LOST.into()),
        false => r,
    }
}

fn run_on(gpu: &Arc<Gpu>, gf: &GpuFn, args: &[GpuArg]) -> Result<(Resident, Moved), String> {
    // Any GPU error while setting up becomes an error at `await`.
    let (resident, call) = gpu.guarded(|| {
        submit(gpu, gf, args).inspect_err(|_| {
            // The arguments may have been uploaded already. The queue keeps
            // them until the next submission, which can be a long time.
            let _ = gpu.submit(None);
        })
    })?;
    let moved = call.moved;
    if !gpu.is_lost() {
        gpu.keep(Some(gf), call);
    }
    Ok((resident, moved))
}

/// How a pod[gpu]'s array arguments got to the GPU (for `--trace`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    /// Copied from the CPU now.
    pub uploaded: u32,
    /// Already on the GPU from an earlier call (same array).
    pub reused: u32,
    /// Results of earlier pod[gpu]s, never copied to the CPU.
    pub chained: u32,
}

fn submit<'a>(
    gpu: &'a Arc<Gpu>,
    gf: &GpuFn,
    args: &[GpuArg],
) -> Result<(Resident, Call<'a>), String> {
    let mut call = Call::default();
    let n_arrays = gf.arrays.len();
    let mut scalars = vec![0f32; gf.n_scalars().max(1) as usize];
    let mut lens = vec![0u32; n_arrays];
    let mut buffers: Vec<Option<Arc<PoolBuffer>>> = vec![None; n_arrays];
    // Scalar parameters that are still on the GPU: copied in on the GPU.
    let mut gpu_scalars: Vec<(Arc<PoolBuffer>, usize)> = Vec::new();
    let on_gpu = |r: &Resident| {
        r.buffer(gpu).ok_or_else(|| {
            format!("{LOST}, and with it the result of an earlier pod[gpu] that this one uses")
        })
    };

    // Parameters.
    let (mut si, mut ai) = (0usize, 0usize);
    for (arg, is_array) in args.iter().zip(&gf.param_is_array) {
        match (arg, *is_array) {
            (GpuArg::Gpu(r), true) => {
                buffers[ai] = Some(on_gpu(r)?);
                lens[ai] = r.len;
                call.moved.chained += 1;
            }
            (GpuArg::Value(v), true) => {
                let (buffer, len) = gpu.upload(&mut call, v)?;
                buffers[ai] = Some(buffer);
                lens[ai] = len;
            }
            (GpuArg::Gpu(r), false) => {
                gpu_scalars.push((on_gpu(r)?, si));
                call.moved.chained += 1;
            }
            (GpuArg::Value(v), false) => scalars[si] = to_f32(v)?,
        }
        if *is_array {
            ai += 1;
        } else {
            si += 1;
        }
    }
    // Lengths of computed arrays (in order: each depends on an earlier one).
    for (a, src) in gf.arrays.iter().enumerate() {
        if let ArraySource::Computed { len_of } = src {
            lens[a] = lens[*len_of as usize];
        }
    }
    // The arrays a zip_with combines must match.
    for group in &gf.same_len {
        let n = lens[group[0] as usize];
        for k in &group[1..] {
            if lens[*k as usize] != n {
                return Err(format!(
                    "zip_with needs two arrays of the same length, got {} and {}",
                    n, lens[*k as usize]
                ));
            }
        }
    }
    let base = (gf.n_scalar_params + gf.n_reductions) as usize;
    for (a, n) in lens.iter().enumerate() {
        scalars[base + a] = *n as f32;
    }
    let scalar_buf = call.holds(gpu.storage(&scalars)?);

    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    for (src, index) in &gpu_scalars {
        enc.copy_buffer_to_buffer(src.raw(), 0, scalar_buf.raw(), *index as u64 * 4, 4);
    }
    let computed = |b: &Option<Arc<PoolBuffer>>| b.clone().expect("computed");
    for (i, step) in gf.steps.iter().enumerate() {
        match step {
            Step::Map {
                out, inputs, body, ..
            } => {
                let n = lens[*out as usize];
                let out_buf = call.holds(gpu.empty(n));
                if n > 0 {
                    let kernel =
                        gpu.kernel(gf, &mut call, 2 * i, || map_kernel(gf, inputs.len(), body));
                    let mut bound = vec![gpu.meta(&mut call, [n, 0, 0])?];
                    for k in &kernel.used {
                        bound.push(computed(&buffers[inputs[*k] as usize]));
                    }
                    bound.push(out_buf.clone());
                    if kernel.uses_scalars {
                        bound.push(scalar_buf.clone());
                    }
                    gpu.dispatch(&mut enc, &kernel, &bound, n);
                }
                buffers[*out as usize] = Some(out_buf);
            }
            Step::Reduce {
                inputs,
                body,
                op,
                slot,
                ..
            } => {
                let mut n = lens[inputs[0] as usize];
                if n == 0 {
                    return Err(
                        "`reduce` of an empty array (there's no first element to start from)"
                            .into(),
                    );
                }
                let plain = gpu.kernel(gf, &mut call, 2 * i + 1, || {
                    (reduce_kernel(*op), vec![0], true)
                });
                // The first pass computes the fused map's body, if any.
                let mut kernel = if step.is_plain_reduce() {
                    plain.clone()
                } else {
                    gpu.kernel(gf, &mut call, 2 * i, || {
                        let (src, used) = fused_reduce_kernel(gf, *op, inputs.len(), body);
                        (src, used, true)
                    })
                };
                let out_slot = gf.n_scalar_params + slot;
                let mut sources: Vec<Arc<PoolBuffer>> = kernel
                    .used
                    .iter()
                    .map(|k| computed(&buffers[inputs[*k] as usize]))
                    .collect();
                loop {
                    let groups = n.div_ceil(WORKGROUP);
                    let is_final = groups == 1;
                    let partial = call.holds(gpu.empty(groups));
                    let mut bound = vec![gpu.meta(&mut call, [n, out_slot, is_final as u32])?];
                    bound.append(&mut sources);
                    bound.push(partial.clone());
                    bound.push(scalar_buf.clone());
                    gpu.dispatch(&mut enc, &kernel, &bound, n);
                    if is_final {
                        break;
                    }
                    // The next pass combines this one's results.
                    sources.push(partial);
                    kernel = plain.clone();
                    n = groups;
                }
            }
        }
    }

    let result = match &gf.result {
        GResult::Array(a) => {
            let out = computed(&buffers[*a as usize]);
            Resident::new(gpu, out, lens[*a as usize], false)
        }
        GResult::Scalar(e) => {
            // One GPU thread computes the result from the reductions.
            let out = call.holds(gpu.empty(1));
            let kernel = gpu.kernel(gf, &mut call, 2 * gf.steps.len(), || map_kernel(gf, 0, e));
            let mut bound = vec![gpu.meta(&mut call, [1, 0, 0])?, out.clone()];
            if kernel.uses_scalars {
                bound.push(scalar_buf.clone());
            }
            gpu.dispatch(&mut enc, &kernel, &bound, 1);
            Resident::new(gpu, out, 1, true)
        }
    };
    gpu.submit(Some(enc.finish()))?;
    Ok((result, call))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::{Backend, DeviceType};

    fn info(name: &str, kind: DeviceType, backend: Backend) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: name.into(),
            ..wgpu::AdapterInfo::new(kind, backend)
        }
    }

    /// What `wgpu` reports on a Windows PC with an NVIDIA card, in the
    /// order it reports it.
    fn windows_pc() -> Vec<wgpu::AdapterInfo> {
        vec![
            info(
                "Microsoft Basic Render Driver",
                DeviceType::Cpu,
                Backend::Dx12,
            ),
            info(
                "NVIDIA GeForce RTX 3080 Ti/PCIe/SSE2",
                DeviceType::Other,
                Backend::Gl,
            ),
            info(
                "NVIDIA GeForce RTX 3080 Ti",
                DeviceType::DiscreteGpu,
                Backend::Dx12,
            ),
            info(
                "NVIDIA GeForce RTX 3080 Ti",
                DeviceType::DiscreteGpu,
                Backend::Vulkan,
            ),
        ]
    }

    fn ordered() -> Vec<wgpu::AdapterInfo> {
        let infos = windows_pc();
        let (order, _) = arrange(&infos);
        order.iter().map(|&i| infos[i].clone()).collect()
    }

    #[test]
    fn one_card_reached_through_several_apis_is_listed_once() {
        let infos = windows_pc();
        let (order, cards) = arrange(&infos);
        assert_eq!(order, vec![3, 2, 1, 0]);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].name, "NVIDIA GeForce RTX 3080 Ti");
        assert_eq!(cards[0].kind, DeviceType::DiscreteGpu);
        assert_eq!(cards[0].entries, vec![0, 1, 2]);
        assert_eq!(cards[1].name, "Microsoft Basic Render Driver");
        assert_eq!(cards[1].kind, DeviceType::Cpu);
        assert_eq!(cards[1].entries, vec![3]);
    }

    /// An array uploaded by a submission that failed with a GPU error isn't
    /// cached (the buffer may be broken), so the next call uploads it again.
    #[test]
    fn failed_uploads_are_not_cached() {
        let Ok(gpu) = gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        let arr = Value::array(vec![Value::F32(1.0), Value::F32(2.0)]);
        let r = gpu.guarded(|| {
            let mut call = Call::default();
            gpu.upload(&mut call, &arr)?;
            let _ = gpu.pipeline("this is not WGSL either");
            Ok(call)
        });
        assert!(r.is_err());
        assert!(!gpu.is_cached(&arr));
        // After a submission that succeeds, it is.
        let call = gpu.guarded(|| {
            let mut call = Call::default();
            gpu.upload(&mut call, &arr)?;
            Ok(call)
        });
        gpu.keep(None, call.unwrap());
        assert!(gpu.is_cached(&arr));
    }

    /// A loop that queues pod[gpu] steps without awaiting doesn't queue
    /// more than MAX_IN_FLIGHT submissions on the GPU.
    #[test]
    fn queued_gpu_work_is_bounded() {
        let Ok(gpu) = gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        let src = "fn step(w: [f32]) -> [f32] { return map(w, (x) => x * 0.5 + 1.0) }\nvar w = pod[gpu] step(map(0..1000, (i) => f32(i)))\nfor i in 0..100 { w = pod[gpu] step(w) }\nshow(len(await w))\n";
        crate::run_source(src, Box::new(std::io::sink()), false).unwrap();
        let peak = gpu.peak_in_flight.load(Ordering::Relaxed);
        assert!(
            peak <= MAX_IN_FLIGHT,
            "{peak} submissions were queued at once"
        );
    }

    /// GPU errors (here: invalid shader code) become errors, not panics.
    #[test]
    fn gpu_errors_are_errors_not_panics() {
        let Ok(gpu) = gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            eprintln!("note: no usable GPU here, skipping");
            return;
        };
        let r = gpu.guarded(|| {
            let _ = gpu.pipeline("this is not WGSL");
            Ok(())
        });
        let err = r.unwrap_err();
        assert!(err.starts_with("the GPU reported an error"), "{err}");
        // Later work on the same device still runs.
        assert_eq!(gpu.guarded(|| Ok(1)), Ok(1));
    }

    /// The only pod[gpu] function in a program.
    fn compiled(src: &str) -> Arc<GpuFn> {
        let (mut program, _) = crate::modules::load(src).unwrap();
        let mut checker = crate::check::Checker::new(false);
        checker.check_program(&mut program).unwrap();
        checker.gpu_fns().into_values().next().unwrap()
    }

    /// None of a call's buffers goes back to the pool before its work is
    /// submitted: another thread could write to it too early.
    #[test]
    fn a_call_keeps_its_buffers_until_its_work_is_submitted() {
        // A GPU of its own, so other tests don't change the counts.
        let Ok(gpu) = init().map(Arc::new) else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        let gf = compiled("fn f(xs: [f32]) -> [f32] {\n  let a = reduce(map(xs, (x) => x * x), max)\n  let b = reduce(xs, min)\n  return map(xs, (x) => (x + a) * b)\n}\nlet xs: [f32] = [1, 2]\nshow(await pod[gpu] f(xs))\n");
        // Enough elements for three passes of each reduction.
        let xs = Array::from((0..70_000).map(|i| i as f32).collect::<Vec<f32>>());
        let call = || {
            let args = [GpuArg::Value(Value::Array(xs.clone()))];
            gpu.guarded(|| submit(&gpu, &gf, &args)).unwrap()
        };
        let (_, first) = call();
        gpu.keep(Some(&gf), first);
        let before = gpu.buffer_stats();
        let (result, second) = call();
        let during = gpu.buffer_stats();
        let taken = during.reused - before.reused;
        assert!(taken > 5, "only {taken} buffers were used again");
        assert_eq!(before.unused - during.unused, taken);
        drop(result);
        gpu.keep(Some(&gf), second);
        assert!(gpu.buffer_stats().unused > during.unused);
    }

    /// The shader code is generated for a function's first call only.
    #[test]
    fn later_calls_dont_generate_the_shader_code_again() {
        let Ok(gpu) = gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        let gf = compiled("fn f(xs: [f32]) -> f32 { return reduce(map(xs, (x) => x * x), max) + reduce(xs, min) }\nlet xs: [f32] = [1, 2]\nshow(await pod[gpu] f(xs))\n");
        let arg = || {
            let xs = vec![Value::F32(-3.0), Value::F32(2.0)];
            [GpuArg::Value(Value::array(xs))]
        };
        let (r, _) = run(&gf, &arg()).unwrap();
        assert!(matches!(r.download(), Ok(Value::F32(6.0))));
        // A fused reduction (two kernels), a plain one, and the result.
        for slot in [0, 1, 3, 4] {
            gpu.kernel(&gf, &mut Call::default(), slot, || {
                panic!("kernel {slot} was generated again")
            });
        }
    }

    /// GPU errors that happen on two threads at the same time each reach
    /// the thread that caused them, and not one that did nothing wrong.
    /// (With OpenGL pods take turns, so there they aren't at the same time.)
    #[test]
    fn each_thread_gets_its_own_gpu_errors() {
        let Ok(gpu) = gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        let (inside, all_inside) = std::sync::mpsc::channel();
        let (failed, both_failed) = std::sync::mpsc::channel();
        let together = gpu.turns.is_none();
        let bad = |cause: fn(&Gpu)| {
            let (gpu, inside, failed) = (gpu.clone(), inside.clone(), failed.clone());
            move || {
                gpu.guarded(|| {
                    inside.send(()).unwrap();
                    cause(&gpu);
                    failed.send(()).unwrap();
                    Ok(())
                })
            }
        };
        let bad_shader = bad(|gpu| drop(gpu.pipeline("neither is this WGSL")));
        let bad_buffer = bad(|gpu| {
            let too_large = gpu.device.limits().max_buffer_size + 4;
            gpu.buffer(Kind::Storage, too_large);
        });
        std::thread::scope(|s| {
            // This thread is inside `guarded` before, while and after both
            // others fail.
            let good = if together {
                gpu.guarded(|| {
                    let threads = [s.spawn(bad_shader), s.spawn(bad_buffer)];
                    for wait in [&all_inside, &both_failed] {
                        for _ in 0..2 {
                            wait.recv_timeout(std::time::Duration::from_secs(20))
                                .map_err(|_| "threads can't use the GPU at the same time")?;
                        }
                    }
                    Ok(threads)
                })
            } else {
                Ok([s.spawn(bad_shader), s.spawn(bad_buffer)])
            };
            let [a, b] = good.expect("this thread did nothing wrong");
            let a = a.join().unwrap().unwrap_err();
            let b = b.join().unwrap().unwrap_err();
            assert!(a.contains("In Device::create_shader_module"), "{a}");
            assert!(b.contains("In Device::create_buffer"), "{b}");
        });
    }

    /// Pods that start at the same time with the same array upload it once.
    #[test]
    fn threads_that_start_together_upload_an_array_once() {
        if gpu().is_err() {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        }
        let gf = compiled("fn double(xs: [f32]) -> [f32] { return map(xs, (x) => x * 2.0) }\nlet xs: [f32] = [1, 2]\nshow(await pod[gpu] double(xs))\n");
        let xs = Array::from(vec![1.5f32; 200_000]);
        let start = std::sync::Barrier::new(8);
        let uploaded: u32 = std::thread::scope(|s| {
            let pods: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        let args = [GpuArg::Value(Value::Array(xs.clone()))];
                        start.wait();
                        run(&gf, &args).unwrap().1.uploaded
                    })
                })
                .collect();
            pods.into_iter().map(|p| p.join().unwrap()).sum()
        });
        assert_eq!(uploaded, 1);
    }

    /// Pods on several threads at once give the same results as alone, and
    /// together stay within MAX_IN_FLIGHT.
    #[test]
    fn many_threads_share_the_gpu() {
        let Ok(gpu) = gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        std::thread::scope(|s| {
            for t in 0..4 {
                s.spawn(move || {
                    let src = format!("fn add(w: [f32], k: f32) -> [f32] {{ return map(w, (x) => x + k) }}\nfn total(w: [f32]) -> f32 {{ return reduce(w, (a, b) => a + b) }}\nfor round in 0..10 {{\n  var w = pod[gpu] add(map(0..600, (i) => f32({t})), f32(round))\n  for i in 0..20 {{ w = pod[gpu] add(w, f32(1)) }}\n  assert(await pod[gpu] total(w) == f32(600 * ({t} + round + 20)))\n}}\n");
                    crate::run_source(&src, Box::new(std::io::sink()), false).unwrap();
                });
            }
        });
        let peak = gpu.peak_in_flight.load(Ordering::Relaxed);
        assert!(
            peak <= MAX_IN_FLIGHT,
            "{peak} submissions were queued at once"
        );
    }

    #[test]
    fn flock_gpu_values() {
        assert_eq!(Choice::parse(None), Choice::Auto);
        assert_eq!(Choice::parse(Some(" ")), Choice::Auto);
        assert_eq!(Choice::parse(Some("off")), Choice::Off);
        assert_eq!(Choice::parse(Some("0")), Choice::Off);
        assert_eq!(Choice::parse(Some("2")), Choice::Number(2));
        assert_eq!(Choice::parse(Some("DX12")), Choice::Api(Backend::Dx12));
        assert_eq!(Choice::parse(Some("opengl")), Choice::Api(Backend::Gl));
        assert_eq!(Choice::parse(Some("Basic")), Choice::Name("basic".into()));
    }

    #[test]
    fn flock_gpu_picks_among_the_listed_entries() {
        let list = ordered();
        assert_eq!(Choice::Auto.candidates(&list), Ok(vec![0, 1, 2, 3]));
        assert_eq!(Choice::Number(4).candidates(&list), Ok(vec![3]));
        assert_eq!(Choice::Api(Backend::Dx12).candidates(&list), Ok(vec![1, 3]));
        assert_eq!(Choice::Name("basic".into()).candidates(&list), Ok(vec![3]));
        assert_eq!(
            Choice::Name("rtx".into()).candidates(&list),
            Ok(vec![0, 1, 2])
        );
        let err = Choice::Number(5).candidates(&list).unwrap_err();
        assert!(err.contains("only 4 GPU entries"), "{err}");
        assert!(Choice::Api(Backend::Metal).candidates(&list).is_err());
        assert_eq!(
            Choice::Name("amd".into()).candidates(&list),
            Err("FLOCK_GPU=amd matches no GPU".into())
        );
        assert!(Choice::Off.candidates(&list).is_err());
    }
}
