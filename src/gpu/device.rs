//! Running compiled GPU functions with `wgpu` (Vulkan, Metal, DX12 or
//! OpenGL, whichever the machine has).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use wgpu::util::DeviceExt;

use super::wgsl::{map_kernel, reduce_kernel, WORKGROUP};
use super::{eval_scalar, GResult, GpuFn, Step};
use crate::value::Value;

/// The device every `pod[gpu]` in this process uses.
pub struct Gpu {
    pub info: wgpu::AdapterInfo,
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// Compiled pipelines, by shader source.
    pipelines: Mutex<HashMap<String, Arc<wgpu::ComputePipeline>>>,
}

static GPU: OnceLock<Result<Gpu, String>> = OnceLock::new();

/// `FLOCK_GPU=off` makes Flock behave as if there were no GPU.
pub fn disabled() -> bool {
    std::env::var("FLOCK_GPU").is_ok_and(|v| v == "off" || v == "0")
}

fn instance() -> wgpu::Instance {
    wgpu::Instance::new(&wgpu::InstanceDescriptor::from_env_or_default())
}

/// Every adapter `wgpu` can see, best first.
pub fn adapters() -> Vec<wgpu::AdapterInfo> {
    let mut list: Vec<wgpu::AdapterInfo> = instance()
        .enumerate_adapters(wgpu::Backends::all())
        .iter()
        .map(|a| a.get_info())
        .collect();
    list.sort_by_key(|i| rank(i.device_type));
    list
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

pub fn describe(info: &wgpu::AdapterInfo) -> String {
    let kind = match info.device_type {
        wgpu::DeviceType::DiscreteGpu => "discrete GPU",
        wgpu::DeviceType::IntegratedGpu => "integrated GPU",
        wgpu::DeviceType::VirtualGpu => "virtual GPU",
        wgpu::DeviceType::Cpu => "software (runs on the CPU)",
        wgpu::DeviceType::Other => "other",
    };
    format!("{} — {:?}, {kind}", info.name, info.backend)
}

/// The GPU, set up on first use.
pub fn gpu() -> Result<&'static Gpu, String> {
    if disabled() {
        return Err("no GPU available: disabled by FLOCK_GPU=off".into());
    }
    GPU.get_or_init(init).as_ref().map_err(|e| e.clone())
}

fn init() -> Result<Gpu, String> {
    let inst = instance();
    let mut list = inst.enumerate_adapters(wgpu::Backends::all());
    list.sort_by_key(|a| rank(a.get_info().device_type));
    let mut last_error = String::from("no GPU adapters found");
    for adapter in list {
        let caps = adapter.get_downlevel_capabilities();
        if !caps.flags.contains(wgpu::DownlevelFlags::COMPUTE_SHADERS) {
            last_error = format!("{} can't run compute shaders", adapter.get_info().name);
            continue;
        }
        let desc = wgpu::DeviceDescriptor {
            label: Some("flock"),
            required_limits: adapter.limits(),
            ..Default::default()
        };
        match pollster::block_on(adapter.request_device(&desc)) {
            Ok((device, queue)) => {
                return Ok(Gpu {
                    info: adapter.get_info(),
                    device,
                    queue,
                    pipelines: Mutex::new(HashMap::new()),
                })
            }
            Err(e) => last_error = format!("{}: {e}", adapter.get_info().name),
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

    fn storage(&self, data: &[f32]) -> wgpu::Buffer {
        let data = if data.is_empty() { &[0.0][..] } else { data };
        let bytes: Vec<u8> = data.iter().flat_map(|x| x.to_le_bytes()).collect();
        self.device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: &bytes,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
            })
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

    fn read(&self, buf: &wgpu::Buffer, n: u32, mut enc: wgpu::CommandEncoder) -> Vec<f32> {
        let size = (n.max(1) as u64) * 4;
        let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        enc.copy_buffer_to_buffer(buf, 0, &staging, 0, size);
        self.queue.submit([enc.finish()]);
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        let data = slice.get_mapped_range();
        let (words, _) = data.as_chunks::<4>();
        words
            .iter()
            .take(n as usize)
            .map(|c| f32::from_le_bytes(*c))
            .collect()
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

fn to_f32s(v: &Value) -> Result<Vec<f32>, String> {
    match v {
        Value::Array(items) => items.iter().map(to_f32).collect(),
        other => Err(format!(
            "pod[gpu] expected an [f32], got a {}",
            other.type_name()
        )),
    }
}

/// Run a compiled function on the GPU with these arguments.
pub fn run(gf: &GpuFn, args: &[Value]) -> Result<Value, String> {
    let gpu = gpu()?;
    let n_arrays = gf.arrays.len();
    let mut scalars = vec![0f32; gf.n_scalars().max(1) as usize];
    let mut lens = vec![0u32; n_arrays];
    let mut buffers: Vec<Option<wgpu::Buffer>> = (0..n_arrays).map(|_| None).collect();

    // Upload parameters.
    let (mut si, mut ai) = (0usize, 0usize);
    for (arg, is_array) in args.iter().zip(&gf.param_is_array) {
        if *is_array {
            let data = to_f32s(arg)?;
            lens[ai] = u32::try_from(data.len())
                .map_err(|_| "this array is too large for the GPU".to_string())?;
            buffers[ai] = Some(gpu.storage(&data));
            ai += 1;
        } else {
            scalars[si] = to_f32(arg)?;
            si += 1;
        }
    }
    // Lengths of computed arrays; the arrays a map combines must match.
    for step in &gf.steps {
        if let Step::Map { out, inputs, .. } = step {
            let n = lens[inputs[0] as usize];
            for k in &inputs[1..] {
                if lens[*k as usize] != n {
                    return Err(format!(
                        "zip_with needs two arrays of the same length, got {} and {}",
                        n, lens[*k as usize]
                    ));
                }
            }
            lens[*out as usize] = n;
        }
    }
    let base = (gf.n_scalar_params + gf.n_reductions) as usize;
    for (a, n) in lens.iter().enumerate() {
        scalars[base + a] = *n as f32;
    }
    let scalar_buf = gpu.storage(&scalars);

    let mut enc = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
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
                input, op, slot, ..
            } => {
                let mut n = lens[*input as usize];
                if n == 0 {
                    return Err(
                        "`reduce` of an empty array (there's no first element to start from)"
                            .into(),
                    );
                }
                let pipeline = gpu.pipeline(&reduce_kernel(*op));
                let out_slot = gf.n_scalar_params + slot;
                let mut current: Option<wgpu::Buffer> = None;
                loop {
                    let groups = n.div_ceil(WORKGROUP);
                    let is_final = groups == 1;
                    let partial = gpu.empty(if is_final { 1 } else { groups });
                    let meta = gpu.meta(n, out_slot, is_final);
                    let input_buf = match &current {
                        Some(b) => b,
                        None => buffers[*input as usize].as_ref().expect("computed"),
                    };
                    gpu.dispatch(
                        &mut enc,
                        &pipeline,
                        &[&meta, input_buf, &partial, &scalar_buf],
                        n,
                    );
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
        GResult::Array(a) => {
            let n = lens[*a as usize];
            let buf = buffers[*a as usize].as_ref().expect("computed");
            let data = gpu.read(buf, n, enc);
            Value::array(data.into_iter().map(Value::F32).collect())
        }
        GResult::Scalar(e) => {
            let data = gpu.read(&scalar_buf, scalars.len() as u32, enc);
            Value::F32(eval_scalar(gf, e, &data))
        }
    };
    drop(temps);
    Ok(result)
}
