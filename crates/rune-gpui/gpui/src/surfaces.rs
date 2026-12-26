//! Pictures that live on the GPU: an [`ImageId`] here stands for a dmabuf some other process drew.
//! Whatever paints the image pushes the buffer into its own Rune surface.
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use rune::NativeSurface;
use rune::native_surface::linux::{Dmabuf, DmabufBuffer};
use rune::native_surface::{ByteFrame, Format};

use crate::{GpuSpecs, ImageId};

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(|e| e.into_inner())
}

/// Told once a picture is off the screen for good and the GPU is done reading it.
type OnReleased = Box<dyn FnOnce() + Send>;
struct Lease(Mutex<Option<OnReleased>>);
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(released) = lock(&self.0).take() {
            released();
        }
    }
}

type OnFailed = Arc<dyn Fn(String) + Send + Sync>;
/// Where a picture's pixels are.
#[derive(Clone)]
pub enum Source {
    Dmabuf(Arc<DmabufBuffer>),
    /// Packed BGRA, for pictures made here rather than by a producer.
    Pixels {
        size: [u32; 2],
        bgra: Arc<[u8]>,
    },
}
impl Source {
    pub fn size(&self) -> [u32; 2] {
        match self {
            Self::Dmabuf(buffer) => buffer.size(),
            Self::Pixels { size, .. } => *size,
        }
    }
}
struct Picture {
    source: Source,
    lease: Arc<Lease>,
    failed: OnFailed,
}
static PICTURES: LazyLock<Mutex<HashMap<ImageId, Picture>>> = LazyLock::new(Mutex::default);
static ADAPTER: Mutex<Option<GpuSpecs>> = Mutex::new(None);

/// Draws `source` wherever image `id` is painted. `released` runs after [`unregister`] and the
/// last read of the GPU, and dropping the [`crate::RenderImage`] unregisters it too; `failed` when it can't import the buffer.
pub fn register(id: ImageId, source: Source, released: Option<OnReleased>, failed: OnFailed) {
    let lease = Arc::new(Lease(Mutex::new(released)));
    let old = lock(&PICTURES).insert(
        id,
        Picture {
            source,
            lease,
            failed,
        },
    );
    drop(old); // Its callback may come back here.
}
pub fn unregister(id: ImageId) -> bool {
    let old = lock(&PICTURES).remove(&id);
    old.is_some()
}
pub fn is_registered(id: ImageId) -> bool {
    lock(&PICTURES).contains_key(&id)
}
pub fn count() -> usize {
    lock(&PICTURES).len()
}
pub(crate) fn size(id: ImageId) -> Option<[f32; 2]> {
    lock(&PICTURES)
        .get(&id)
        .map(|p| p.source.size().map(|v| v as f32))
}
/// Shows picture `id` in `surface`, holding it until the GPU is through with it.
pub(crate) fn push(id: ImageId, surface: &NativeSurface, frame: u64) {
    let picture = lock(&PICTURES)
        .get(&id)
        .map(|p| (p.source.clone(), p.lease.clone(), p.failed.clone()));
    let Some((source, lease, failed)) = picture else {
        return;
    };
    let buffer = match source {
        Source::Dmabuf(buffer) => buffer,
        Source::Pixels {
            size: [width, height],
            bgra,
        } => {
            let _ = surface.push_bytes(bgra_frame(width, height, &bgra), frame);
            return;
        }
    };
    let report = failed.clone();
    let dmabuf = Dmabuf::new(buffer).on_read(move |read| {
        if let Err(reason) = read {
            report(reason);
        }
        drop(lease);
    });
    if let Err(reason) = surface.push_dmabuf(dmabuf, frame) {
        failed(reason);
    }
}

/// Draws `window` again. It isn't enough to wake the app: windows that share its state each
/// have a waker of their own, and only that makes them look at their surfaces.
pub(crate) fn redraw(window: &Option<rune::WindowHandle>) {
    if let Some(window) = window {
        window.wake_app();
    }
}
/// A surface whose frames draw `window` again.
pub(crate) fn new_surface(window: &Option<rune::WindowHandle>) -> NativeSurface {
    let surface = NativeSurface::new();
    let window = window.clone();
    surface.set_waker(Arc::new(move || redraw(&window)));
    surface
}

/// The GPU windows are drawn on, once there is one.
pub fn adapter() -> Option<GpuSpecs> {
    lock(&ADAPTER).clone()
}
pub(crate) fn set_adapter(adapter: GpuSpecs) {
    *lock(&ADAPTER) = Some(adapter);
}

pub(crate) fn bgra_frame(width: u32, height: u32, bgra: &[u8]) -> ByteFrame {
    ByteFrame {
        width,
        height,
        format: Format::Bgra,
        color: Default::default(),
        planes: [bgra.to_vec(), Vec::new()],
    }
}
