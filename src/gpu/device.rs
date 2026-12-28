//! Running compiled GPU functions with `wgpu` (Vulkan, Metal, DX12 or
//! OpenGL, whichever the machine has).

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use wgpu::util::DeviceExt;

use super::wgsl::{fused_reduce_kernel, map_kernel, reduce_kernel, WORKGROUP};
use super::{ArraySource, GResult, GpuFn, Step};
use crate::array::{Array, View, WeakArray};
use crate::interp::pool::blocking;
use crate::value::Value;

/// The device every `pod[gpu]` in this process uses.
pub struct Gpu {
    pub info: wgpu::AdapterInfo,
    /// Its number in `flock gpus` (from 1).
    pub number: usize,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// Compiled pipelines, by shader source.
    pipelines: Mutex<HashMap<String, Arc<wgpu::ComputePipeline>>>,
    /// wgpu's error scopes are shared by every thread using the device, so
    /// GPU pods take turns while they set up and submit work.
    submit: Mutex<()>,
    uploads: Mutex<UploadCache>,
    /// pod[gpu] submissions that may not have finished (oldest first), and
    /// the most there have been at once.
    queued: Mutex<std::collections::VecDeque<wgpu::SubmissionIndex>>,
    peak_in_flight: AtomicUsize,
}

/// The most pod[gpu] submissions queued on the GPU at once.
pub const MAX_IN_FLIGHT: usize = 16;

static GPU: OnceLock<Result<Gpu, String>> = OnceLock::new();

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
pub fn gpu() -> Result<&'static Gpu, String> {
    if disabled() {
        return Err("no GPU available: disabled by FLOCK_GPU=off".into());
    }
    GPU.get_or_init(init).as_ref().map_err(|e| e.clone())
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
        let adapter = &list[i];
        let caps = adapter.get_downlevel_capabilities();
        if !caps.flags.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS) {
            last_error = format!("{} can't run compute shaders", describe(&infos[i]));
            continue;
        }
        let desc = wgpu::DeviceDescriptor {
            label: Some("flock"),
            required_limits: adapter.limits(),
            ..Default::default()
        };
        match pollster::block_on(adapter.request_device(&desc)) {
            Ok((device, queue)) => {
                // wgpu panics on errors outside an error scope by default;
                // all GPU work runs inside one (see `Gpu::guarded`), so this
                // is only a fallback.
                device.on_uncaptured_error(Arc::new(|e| eprintln!("GPU error: {e}")));
                return Ok(Gpu {
                    info: infos[i].clone(),
                    number: i + 1,
                    device,
                    queue,
                    pipelines: Mutex::new(HashMap::new()),
                    submit: Mutex::new(()),
                    uploads: Mutex::new(UploadCache::default()),
                    queued: Mutex::new(Default::default()),
                    peak_in_flight: AtomicUsize::new(0),
                });
            }
            Err(e) => last_error = format!("{}: {e}", describe(&infos[i])),
        }
    }
    Err(format!(
        "no GPU available ({last_error}); `flock gpus` shows what Flock can see"
    ))
}

impl Gpu {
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

    /// A buffer holding `data` (or one 0 if it's empty: a buffer can't be),
    /// written straight into the buffer's memory.
    fn storage(&self, data: &[f32]) -> Result<wgpu::Buffer, String> {
        let data = if data.is_empty() { &[0.0][..] } else { data };
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: data.len() as u64 * 4,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: true,
        });
        let mut view = buffer
            .get_mapped_range_mut(..)
            .map_err(|e| format!("copying an array to the GPU failed: {e}"))?;
        let (words, _) = view.slice(..).into_chunks::<4>();
        words.write_iter(data.iter().map(|x| x.to_le_bytes()));
        drop(view); // before `unmap`
        buffer.unmap();
        Ok(buffer)
    }

    fn empty(&self, n: u32) -> wgpu::Buffer {
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (n.max(1) as u64) * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        })
    }

    fn meta(&self, n: u32, out_slot: u32, is_final: bool) -> wgpu::Buffer {
        let words = [n, out_slot, is_final as u32, 0];
        let bytes: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
        self.device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: &bytes,
                usage: wgpu::BufferUsages::UNIFORM,
            })
    }

    fn dispatch(
        &self,
        enc: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::ComputePipeline,
        buffers: &[&wgpu::Buffer],
        n: u32,
    ) {
        let layout = pipeline.get_bind_group_layout(0);
        let entries: Vec<wgpu::BindGroupEntry> = buffers
            .iter()
            .enumerate()
            .map(|(i, b)| wgpu::BindGroupEntry {
                binding: i as u32,
                resource: b.as_entire_binding(),
            })
            .collect();
        let group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &layout,
            entries: &entries,
        });
        let groups = n.div_ceil(WORKGROUP);
        let x = groups.min(65_535);
        let y = groups.div_ceil(65_535);
        let mut pass = enc.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(x, y, 1);
    }

    /// Run `f`, turning any GPU error it causes (invalid shader, buffer
    /// too large, out of memory...) into an `Err` instead of a panic.
    fn guarded<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let _turn = match self.submit.try_lock() {
            Ok(turn) => turn,
            Err(_) => blocking(|| self.submit.lock().unwrap_or_else(|e| e.into_inner())),
        };
        let filters = [
            wgpu::ErrorFilter::Validation,
            wgpu::ErrorFilter::OutOfMemory,
            wgpu::ErrorFilter::Internal,
        ];
        let scopes: Vec<wgpu::ErrorScopeGuard> = filters
            .iter()
            .map(|&filter| self.device.push_error_scope(filter))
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
            Some(e) => Err(format!("the GPU reported an error: {e}")),
            None => result,
        }
    }

    /// Copy `n` values of `buf` into a buffer the CPU can read, and submit
    /// everything recorded in `enc`.
    fn submit_read(
        &self,
        buf: &wgpu::Buffer,
        n: u32,
        mut enc: wgpu::CommandEncoder,
    ) -> wgpu::Buffer {
        let size = (n.max(1) as u64) * 4;
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        enc.copy_buffer_to_buffer(buf, 0, &staging, 0, size);
        self.queue.submit([enc.finish()]);
        staging
    }

    /// Wait for the GPU, then read `n` values from a buffer made by `submit_read`.
    fn wait_read(&self, staging: &wgpu::Buffer, n: u32) -> Result<Vec<f32>, String> {
        let slice = staging.slice(..);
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
        Ok(words
            .iter()
            .take(n as usize)
            .map(|c| f32::from_le_bytes(*c))
            .collect())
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
    buffer: wgpu::Buffer,
    len: u32,
    /// An `f32` result (one element) rather than an `[f32]`.
    scalar: bool,
}

impl Resident {
    /// Copy the result to the CPU (waiting for the GPU to finish it).
    pub fn download(&self) -> Result<Value, String> {
        let gpu = gpu()?;
        let staging = gpu.guarded(|| {
            let enc = gpu
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            Ok(gpu.submit_read(&self.buffer, self.len, enc))
        })?;
        let data = gpu.wait_read(&staging, self.len)?;
        if self.scalar {
            return Ok(Value::F32(data.first().copied().unwrap_or(f32::NAN)));
        }
        let items = Array::from(data);
        // Passing this array to another pod[gpu] won't upload it again.
        gpu.remember(&items, &self.buffer, self.len);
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
    buffer: wgpu::Buffer,
    len: u32,
}

const CACHE_BYTES: u64 = 512 << 20;

/// Frees the GPU copies of arrays that no longer exist. (Otherwise the next
/// upload does it; an isolated pod's process may never have one.)
pub fn free_unused_uploads() {
    if let Some(Ok(gpu)) = GPU.get() {
        let mut cache = gpu.uploads.lock().unwrap_or_else(|e| e.into_inner());
        cache.drop_dead();
        drop(cache);
        let _ = gpu.device.poll(wgpu::PollType::Poll);
    }
}

impl UploadCache {
    fn drop_dead(&mut self) {
        self.entries.retain(|e| e.array.is_alive());
        self.bytes = self.entries.iter().map(|e| e.len as u64 * 4).sum();
    }

    fn find(&mut self, items: &Array) -> Option<(wgpu::Buffer, u32)> {
        self.drop_dead();
        let hit = self
            .entries
            .iter()
            .find(|e| e.array.is(items))
            .map(|e| (e.buffer.clone(), e.len));
        hit
    }

    fn insert(&mut self, items: &Array, buffer: &wgpu::Buffer, len: u32) {
        let size = len as u64 * 4;
        if size > CACHE_BYTES {
            return;
        }
        while self.bytes + size > CACHE_BYTES && !self.entries.is_empty() {
            let old = self.entries.remove(0);
            self.bytes -= old.len as u64 * 4;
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
    fn remember(&self, items: &Array, buffer: &wgpu::Buffer, len: u32) {
        let mut cache = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        if cache.find(items).is_none() {
            cache.insert(items, buffer, len);
        }
    }

    /// The GPU copy of an array argument: from the cache, or uploaded now.
    /// A new upload is cached by [`Gpu::keep`] only once the whole
    /// submission has succeeded (a failed one may leave a broken buffer).
    fn upload(&self, v: &Value) -> Result<Upload, String> {
        let Value::Array(items) = v else {
            return Err(format!(
                "pod[gpu] expected an [f32], got a {}",
                v.type_name()
            ));
        };
        let mut cache = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((buffer, len)) = cache.find(items) {
            return Ok(Upload {
                buffer,
                len,
                new: None,
            });
        }
        drop(cache);
        let data = to_f32s(items)?;
        let len = u32::try_from(data.len())
            .map_err(|_| "this array is too large for the GPU".to_string())?;
        let buffer = self.storage(&data)?;
        Ok(Upload {
            buffer,
            len,
            new: Some(items.clone()),
        })
    }

    /// Cache arrays uploaded by a submission that succeeded.
    fn keep(&self, uploads: Vec<Upload>) {
        for u in uploads {
            if let Some(items) = &u.new {
                self.remember(items, &u.buffer, u.len);
            }
        }
    }

    #[cfg(test)]
    fn is_cached(&self, v: &Value) -> bool {
        let Value::Array(items) = v else { return false };
        let mut cache = self.uploads.lock().unwrap_or_else(|e| e.into_inner());
        cache.find(items).is_some()
    }
}

/// An array argument on the GPU; `new`: uploaded just now (not cached yet).
struct Upload {
    buffer: wgpu::Buffer,
    len: u32,
    new: Option<Array>,
}

/// Run a compiled function on the GPU. Returns once the work is submitted:
/// the result stays on the GPU until it's read back or used by another
/// pod[gpu]. Work is queued in order, so a later pod[gpu] that uses this
/// result runs after it without the CPU waiting.
pub fn run(gf: &GpuFn, args: &[GpuArg]) -> Result<(Resident, Moved), String> {
    let gpu = gpu()?;
    // Any GPU error while setting up becomes an error at `await`.
    let (resident, moved, uploads) = gpu.guarded(|| submit(gpu, gf, args))?;
    gpu.keep(uploads);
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

type Submitted = (Resident, Moved, Vec<Upload>);

fn submit(gpu: &Gpu, gf: &GpuFn, args: &[GpuArg]) -> Result<Submitted, String> {
    let mut moved = Moved::default();
    let mut uploads = Vec::new();
    let n_arrays = gf.arrays.len();
    let mut scalars = vec![0f32; gf.n_scalars().max(1) as usize];
    let mut lens = vec![0u32; n_arrays];
    let mut buffers: Vec<Option<wgpu::Buffer>> = (0..n_arrays).map(|_| None).collect();
    // Scalar parameters that are still on the GPU: copied in on the GPU.
    let mut gpu_scalars: Vec<(wgpu::Buffer, usize)> = Vec::new();

    // Parameters.
    let (mut si, mut ai) = (0usize, 0usize);
    for (arg, is_array) in args.iter().zip(&gf.param_is_array) {
        match (arg, *is_array) {
            (GpuArg::Gpu(r), true) => {
                buffers[ai] = Some(r.buffer.clone());
                lens[ai] = r.len;
                moved.chained += 1;
            }
            (GpuArg::Value(v), true) => {
                let up = gpu.upload(v)?;
                buffers[ai] = Some(up.buffer.clone());
                lens[ai] = up.len;
                let reused = up.new.is_none();
                uploads.push(up);
                if reused {
                    moved.reused += 1;
                } else {
                    moved.uploaded += 1;
                }
            }
            (GpuArg::Gpu(r), false) => {
                gpu_scalars.push((r.buffer.clone(), si));
                moved.chained += 1;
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
    let scalar_buf = gpu.storage(&scalars)?;

    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    for (src, index) in &gpu_scalars {
        enc.copy_buffer_to_buffer(src, 0, &scalar_buf, *index as u64 * 4, 4);
    }
    let mut temps = Vec::new(); // keep intermediate buffers alive until submit
    for step in &gf.steps {
        match step {
            Step::Map {
                out, inputs, body, ..
            } => {
                let n = lens[*out as usize];
                let out_buf = gpu.empty(n);
                if n > 0 {
                    let (src, used, uses_scalars) = map_kernel(gf, inputs.len(), body);
                    let pipeline = gpu.pipeline(&src);
                    let meta = gpu.meta(n, 0, false);
                    let mut bound: Vec<&wgpu::Buffer> = vec![&meta];
                    for k in &used {
                        bound.push(buffers[inputs[*k] as usize].as_ref().expect("computed"));
                    }
                    bound.push(&out_buf);
                    if uses_scalars {
                        bound.push(&scalar_buf);
                    }
                    gpu.dispatch(&mut enc, &pipeline, &bound, n);
                    temps.push(meta);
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
                let pipeline = gpu.pipeline(&reduce_kernel(*op));
                // The first pass computes the fused map's body, if any.
                let fused = (!step.is_plain_reduce())
                    .then(|| fused_reduce_kernel(gf, *op, inputs.len(), body));
                let out_slot = gf.n_scalar_params + slot;
                let mut current: Option<wgpu::Buffer> = None;
                loop {
                    let groups = n.div_ceil(WORKGROUP);
                    let is_final = groups == 1;
                    let partial = gpu.empty(if is_final { 1 } else { groups });
                    let meta = gpu.meta(n, out_slot, is_final);
                    match (&current, &fused) {
                        (None, Some((src, used))) => {
                            let first = gpu.pipeline(src);
                            let mut bound: Vec<&wgpu::Buffer> = vec![&meta];
                            for k in used {
                                bound
                                    .push(buffers[inputs[*k] as usize].as_ref().expect("computed"));
                            }
                            bound.push(&partial);
                            bound.push(&scalar_buf);
                            gpu.dispatch(&mut enc, &first, &bound, n);
                        }
                        _ => {
                            let input_buf = match &current {
                                Some(b) => b,
                                None => buffers[inputs[0] as usize].as_ref().expect("computed"),
                            };
                            gpu.dispatch(
                                &mut enc,
                                &pipeline,
                                &[&meta, input_buf, &partial, &scalar_buf],
                                n,
                            );
                        }
                    }
                    temps.push(meta);
                    if is_final {
                        temps.push(partial);
                        break;
                    }
                    if let Some(old) = current.replace(partial) {
                        temps.push(old);
                    }
                    n = groups;
                }
                if let Some(b) = current {
                    temps.push(b);
                }
            }
        }
    }

    let result = match &gf.result {
        GResult::Array(a) => Resident {
            buffer: buffers[*a as usize].clone().expect("computed"),
            len: lens[*a as usize],
            scalar: false,
        },
        GResult::Scalar(e) => {
            // One GPU thread computes the result from the reductions.
            let out = gpu.empty(1);
            let (src, _, uses_scalars) = map_kernel(gf, 0, e);
            let pipeline = gpu.pipeline(&src);
            let meta = gpu.meta(1, 0, false);
            let mut bound: Vec<&wgpu::Buffer> = vec![&meta, &out];
            if uses_scalars {
                bound.push(&scalar_buf);
            }
            gpu.dispatch(&mut enc, &pipeline, &bound, 1);
            temps.push(meta);
            Resident {
                buffer: out,
                len: 1,
                scalar: true,
            }
        }
    };
    // Results stay on the GPU and the future completes now, so a loop can
    // queue work faster than the GPU runs it: past a limit, wait for the
    // oldest submission to finish first. (Called under the submit lock.)
    let mut queued = gpu.queued.lock().unwrap_or_else(|e| e.into_inner());
    while queued.len() >= MAX_IN_FLIGHT {
        let oldest = queued.pop_front().expect("not empty");
        let done = wgpu::PollType::Wait {
            submission_index: Some(oldest),
            timeout: None,
        };
        blocking(|| gpu.device.poll(done))
            .map_err(|e| format!("the GPU stopped responding: {e}"))?;
    }
    // `None` only on the WebGPU backend, which can't wait for one
    // submission: there's nothing to keep in flight then.
    if let Some(index) = gpu.queue.submit([enc.finish()]) {
        queued.push_back(index);
    }
    gpu.peak_in_flight
        .fetch_max(queued.len(), Ordering::Relaxed);
    drop(temps);
    Ok((result, moved, uploads))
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
            let up = gpu.upload(&arr)?;
            let _ = gpu.pipeline("this is not WGSL either");
            Ok(up)
        });
        assert!(r.is_err());
        assert!(!gpu.is_cached(&arr));
        // After a submission that succeeds, it is.
        let up = gpu.guarded(|| gpu.upload(&arr).map(|u| vec![u])).unwrap();
        gpu.keep(up);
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
