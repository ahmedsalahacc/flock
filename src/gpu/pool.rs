//! GPU buffers that are used again instead of making new ones: making one
//! costs more than the work of a small `pod[gpu]` call.
//!
//! A [`PoolBuffer`] is shared with `Arc` by everything that uses the buffer:
//! the call that's recording work with it, a result that stays on the GPU,
//! the cache of uploaded arrays. It goes back to the pool when the last one
//! drops it. A call keeps its buffers until its work is submitted, and the
//! GPU runs submissions (and `queue.write_buffer`, which happens just before
//! the next submission) in order, so whoever gets the buffer next can't
//! change what earlier work reads.
//!
//! A used buffer still holds its old data, unlike a new one (zeros). That's
//! fine because every kernel writes its whole output, and only the part of
//! the buffer that was asked for is ever bound or copied.

use std::collections::VecDeque;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// What a buffer is for. Buffers are only used again for the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    /// Arrays and scalars that kernels read and write.
    Storage,
    /// A kernel's small constant input.
    Uniform,
    /// What the CPU reads results from.
    Readback,
}

impl Kind {
    fn usage(self) -> wgpu::BufferUsages {
        use wgpu::BufferUsages as U;
        match self {
            Kind::Storage => U::STORAGE | U::COPY_SRC | U::COPY_DST,
            Kind::Uniform => U::UNIFORM | U::COPY_DST,
            Kind::Readback => U::MAP_READ | U::COPY_DST,
        }
    }
}

/// The most memory unused buffers may hold, and the most of them.
const MAX_BYTES: u64 = 128 << 20;
const MAX_BUFFERS: usize = 256;

/// The size of the buffer made for `bytes` bytes. Small sizes are rounded up
/// to a power of two, so arrays of similar lengths share buffers. Large ones
/// are exact: rounding up would waste memory, and could pass the GPU's limit
/// for an array that fits.
fn size_class(bytes: u64) -> u64 {
    if bytes <= 1 << 20 {
        bytes.next_power_of_two().max(256)
    } else {
        bytes
    }
}

pub(super) struct Pool {
    free: Mutex<Free>,
    max_bytes: u64,
    max_buffers: usize,
    created: AtomicUsize,
    reused: AtomicUsize,
}

/// The unused buffers, oldest first.
#[derive(Default)]
struct Free {
    buffers: VecDeque<(Kind, wgpu::Buffer)>,
    bytes: u64,
}

/// How many buffers `pod[gpu]` has made and used again, and how much memory
/// the unused ones hold now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferStats {
    pub created: usize,
    pub reused: usize,
    pub unused: usize,
    pub unused_bytes: u64,
}

impl Pool {
    pub fn new() -> Arc<Pool> {
        Pool::with_limits(MAX_BYTES, MAX_BUFFERS)
    }

    fn with_limits(max_bytes: u64, max_buffers: usize) -> Arc<Pool> {
        Arc::new(Pool {
            free: Mutex::default(),
            max_bytes,
            max_buffers,
            created: AtomicUsize::new(0),
            reused: AtomicUsize::new(0),
        })
    }

    fn free(&self) -> MutexGuard<'_, Free> {
        self.free.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An unused buffer for `bytes` bytes (with old data in it), if any.
    pub fn take(self: &Arc<Self>, kind: Kind, bytes: u64) -> Option<Arc<PoolBuffer>> {
        let size = size_class(bytes);
        let mut free = self.free();
        // The one used last is the most likely to still be in a cache.
        let i = free
            .buffers
            .iter()
            .rposition(|(k, b)| *k == kind && b.size() == size)?;
        let (_, buffer) = free.buffers.remove(i)?;
        free.bytes -= size;
        drop(free);
        self.reused.fetch_add(1, Ordering::Relaxed);
        Some(self.wrap(kind, buffer, bytes))
    }

    /// A new buffer for `bytes` bytes. `mapped`: the CPU can write to it
    /// until it's unmapped.
    pub fn create(
        self: &Arc<Self>,
        device: &wgpu::Device,
        kind: Kind,
        bytes: u64,
        mapped: bool,
    ) -> Arc<PoolBuffer> {
        self.created.fetch_add(1, Ordering::Relaxed);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: size_class(bytes),
            usage: kind.usage(),
            mapped_at_creation: mapped,
        });
        self.wrap(kind, buffer, bytes)
    }

    fn wrap(self: &Arc<Self>, kind: Kind, buffer: wgpu::Buffer, bytes: u64) -> Arc<PoolBuffer> {
        Arc::new(PoolBuffer {
            pool: self.clone(),
            kind,
            buffer,
            bytes,
            reusable: AtomicBool::new(false),
        })
    }

    fn put(&self, kind: Kind, buffer: wgpu::Buffer) {
        let size = buffer.size();
        if size > self.max_bytes {
            return;
        }
        let mut dropped = Vec::new();
        let mut free = self.free();
        free.bytes += size;
        free.buffers.push_back((kind, buffer));
        while free.bytes > self.max_bytes || free.buffers.len() > self.max_buffers {
            let Some((_, old)) = free.buffers.pop_front() else {
                break;
            };
            free.bytes -= old.size();
            dropped.push(old);
        }
        drop(free); // before the buffers are destroyed
    }

    /// Give the memory of every unused buffer back to the GPU.
    pub fn clear(&self) {
        let unused = std::mem::take(&mut *self.free());
        drop(unused);
    }

    pub fn stats(&self) -> BufferStats {
        let free = self.free();
        BufferStats {
            created: self.created.load(Ordering::Relaxed),
            reused: self.reused.load(Ordering::Relaxed),
            unused: free.buffers.len(),
            unused_bytes: free.bytes,
        }
    }
}

/// A buffer from the pool, and the part of it that's in use.
pub(super) struct PoolBuffer {
    pool: Arc<Pool>,
    kind: Kind,
    buffer: wgpu::Buffer,
    /// How much was asked for. The buffer can be larger.
    bytes: u64,
    reusable: AtomicBool,
}

impl PoolBuffer {
    /// The whole buffer: use only the first [`PoolBuffer::bytes`] of it.
    pub fn raw(&self) -> &wgpu::Buffer {
        &self.buffer
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The memory it takes on the GPU.
    pub fn size(&self) -> u64 {
        self.buffer.size()
    }

    pub fn binding(&self) -> wgpu::BindingResource<'_> {
        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: &self.buffer,
            offset: 0,
            size: NonZeroU64::new(self.bytes),
        })
    }

    /// Let the pool have the buffer back once nothing uses it. Only for a
    /// buffer whose work succeeded (after a GPU error it may be broken) and
    /// that isn't mapped.
    pub fn allow_reuse(&self) {
        self.reusable.store(true, Ordering::Relaxed);
    }
}

impl Drop for PoolBuffer {
    fn drop(&mut self) {
        if *self.reusable.get_mut() {
            self.pool.put(self.kind, self.buffer.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_classes() {
        assert_eq!(size_class(4), 256);
        assert_eq!(size_class(256), 256);
        assert_eq!(size_class(260), 512);
        assert_eq!(size_class(1 << 20), 1 << 20);
        // Large arrays get exactly what they need.
        assert_eq!(size_class((1 << 20) + 4), (1 << 20) + 4);
    }

    /// The buffers the pool keeps are bounded in bytes and in number, and
    /// the oldest go first.
    #[test]
    fn unused_buffers_are_bounded() {
        let Ok(gpu) = super::super::device::gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        let device = gpu.device();
        let give_back = |pool: &Arc<Pool>, bytes: u64| {
            pool.create(device, Kind::Storage, bytes, false)
                .allow_reuse()
        };
        let pool = Pool::with_limits(4096, 3);
        for bytes in [1024, 2048, 2048, 1024] {
            give_back(&pool, bytes);
            assert!(pool.stats().unused_bytes <= 4096, "{:?}", pool.stats());
        }
        // The first 1024 and the first 2048 made room for the others.
        let s = pool.stats();
        assert_eq!((s.unused, s.unused_bytes), (2, 3072));
        for _ in 0..10 {
            give_back(&pool, 256);
        }
        assert_eq!(pool.stats().unused, 3);
        // One larger than the limit isn't kept (nor makes the others go).
        give_back(&pool, 8192);
        assert_eq!(pool.stats().unused, 3);
        pool.clear();
        let s = pool.stats();
        assert_eq!((s.unused, s.unused_bytes), (0, 0));
    }

    /// A buffer goes back only when its last user is gone, only if its work
    /// succeeded, and only comes out for the same kind and size.
    #[test]
    fn a_buffer_in_use_is_never_handed_out() {
        let Ok(gpu) = super::super::device::gpu() else {
            assert!(std::env::var_os("CI").is_none(), "no usable GPU on CI");
            return;
        };
        let device = gpu.device();
        let pool = Pool::new();
        let a = pool.create(device, Kind::Storage, 1000, false);
        let raw = a.raw().clone();
        a.allow_reuse();
        let other_user = a.clone();
        drop(a);
        assert!(pool.take(Kind::Storage, 1000).is_none());
        drop(other_user);
        assert!(pool.take(Kind::Uniform, 1000).is_none());
        assert!(pool.take(Kind::Storage, 100).is_none());
        let again = pool.take(Kind::Storage, 600).expect("free now");
        assert_eq!(again.raw(), &raw);
        assert_eq!((again.bytes(), again.size()), (600, 1024));
        // This time its work "failed" (reuse wasn't allowed again).
        drop(again);
        assert!(pool.take(Kind::Storage, 600).is_none());
    }
}
