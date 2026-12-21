//! Linux DMA-BUF synchronization and file descriptor helpers.
//!
//! Chromium's Linux `OnAcceleratedPaint` callback passes DMA-BUF file
//! descriptors without an explicit fence field. Linux's DMA-BUF contract
//! bridges implicit `dma_resv` fences into explicit Vulkan semaphores via
//! `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (and back via `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`).

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};

use super::GpuError;

/// `DRM_FORMAT_MOD_INVALID` (`fourcc_mod_code(NONE, DRM_FORMAT_RESERVED)`).
/// Never guess linear layout when this modifier is reported.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// `DRM_FORMAT_MOD_LINEAR`.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// `I915_FORMAT_MOD_X_TILED` (Intel single-plane X-tiled).
pub const I915_FORMAT_MOD_X_TILED: u64 = 0x0100_0000_0000_0001;

/// `I915_FORMAT_MOD_Y_TILED` (Intel single-plane Y-tiled).
pub const I915_FORMAT_MOD_Y_TILED: u64 = 0x0100_0000_0000_0002;

/// `I915_FORMAT_MOD_4_TILED` (Intel Gen12.5+ / DG2 / MTL / Xe single-plane Tile4).
pub const I915_FORMAT_MOD_4_TILED: u64 = 0x0100_0000_0000_0009;

/// `DRM_FORMAT_MOD_APPLE_GPU_TILED`.
pub const DRM_FORMAT_MOD_APPLE_GPU_TILED: u64 = 0x0c00_0000_0000_0001;

/// `DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED`.
pub const DRM_FORMAT_MOD_APPLE_GPU_TILED_COMPRESSED: u64 = 0x0c00_0000_0000_0002;

/// Wait for all writers on the DMA-BUF before reading (`DMA_BUF_SYNC_READ`).
pub const DMA_BUF_SYNC_READ: u32 = 1 << 0;

/// Wait for all readers and writers on the DMA-BUF before writing (`DMA_BUF_SYNC_WRITE`).
pub const DMA_BUF_SYNC_WRITE: u32 = 1 << 1;

// Verified against <linux/dma-buf.h>:
// _IOWR('b', 2, struct dma_buf_export_sync_file) = 0xc008_6202
// _IOW('b', 3, struct dma_buf_import_sync_file)  = 0x4008_6203
const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xc008_6202;
const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::c_ulong = 0x4008_6203;

#[repr(C)]
struct DmaBufExportSyncFile {
    flags: u32,
    fd: i32,
}

#[repr(C)]
struct DmaBufImportSyncFile {
    flags: u32,
    fd: i32,
}

/// Snapshot the current kernel `dma_resv` fences on a DMA-BUF into an explicit
/// Linux `sync_file` descriptor. Fails closed if the descriptor is not a
/// DMA-BUF or the kernel/driver does not support sync-file export.
pub fn export_sync_file(dmabuf: BorrowedFd<'_>, flags: u32) -> Result<OwnedFd, GpuError> {
    if flags == 0 || (flags & !(DMA_BUF_SYNC_READ | DMA_BUF_SYNC_WRITE)) != 0 {
        return Err(GpuError::UnsupportedSync(format!(
            "invalid DMA_BUF_SYNC flags: 0x{flags:x}"
        )));
    }
    let mut arg = DmaBufExportSyncFile { flags, fd: -1 };
    loop {
        // SAFETY: `arg` matches kernel `struct dma_buf_export_sync_file` ABI.
        let rc = unsafe {
            libc::ioctl(
                dmabuf.as_raw_fd(),
                DMA_BUF_IOCTL_EXPORT_SYNC_FILE as _,
                &mut arg,
            )
        };
        if rc == 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(GpuError::UnsupportedSync(format!(
            "DMA_BUF_IOCTL_EXPORT_SYNC_FILE failed: {err}"
        )));
    }
    if arg.fd < 0 {
        return Err(GpuError::UnsupportedSync(
            "DMA_BUF_IOCTL_EXPORT_SYNC_FILE returned an invalid descriptor".into(),
        ));
    }
    // Ensure close-on-exec so sync files are never leaked across exec boundaries.
    // SAFETY: `arg.fd` is a newly created fd returned by the kernel ioctl above.
    let owned = unsafe { OwnedFd::from_raw_fd(arg.fd) };
    let _ = unsafe { libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    Ok(owned)
}

/// Insert an explicit Linux `sync_file` fence into a DMA-BUF's kernel `dma_resv`
/// object. Does not consume `sync_fd`.
pub fn import_sync_file(
    dmabuf: BorrowedFd<'_>,
    flags: u32,
    sync_fd: BorrowedFd<'_>,
) -> Result<(), GpuError> {
    if flags == 0 || (flags & !(DMA_BUF_SYNC_READ | DMA_BUF_SYNC_WRITE)) != 0 {
        return Err(GpuError::UnsupportedSync(format!(
            "invalid DMA_BUF_SYNC flags: 0x{flags:x}"
        )));
    }
    let arg = DmaBufImportSyncFile {
        flags,
        fd: sync_fd.as_raw_fd(),
    };
    loop {
        // SAFETY: `arg` matches kernel `struct dma_buf_import_sync_file` ABI.
        let rc = unsafe {
            libc::ioctl(
                dmabuf.as_raw_fd(),
                DMA_BUF_IOCTL_IMPORT_SYNC_FILE as _,
                &arg,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(GpuError::UnsupportedSync(format!(
            "DMA_BUF_IOCTL_IMPORT_SYNC_FILE failed: {err}"
        )));
    }
}

/// Non-blocking check whether a `sync_file` fence has already signaled.
pub fn sync_file_is_signaled(sync_fd: BorrowedFd<'_>) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd: sync_fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `pfd` points to a single valid `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        if rc == 0 {
            return Ok(false);
        }
        if rc > 0 {
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                return Err(io::Error::other(format!(
                    "sync_file poll reported error flags 0x{:x}",
                    pfd.revents
                )));
            }
            return Ok((pfd.revents & libc::POLLIN) != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Duplicate a borrowed file descriptor with `O_CLOEXEC`.
///
/// Strictly for short-lived ownership inside a callback (e.g. Vulkan
/// `vkAllocateMemory` takes ownership of the imported fd). Never retain a
/// duplicated CEF source descriptor beyond `OnAcceleratedPaint`.
pub fn dup_fd_cloexec(fd: RawFd) -> Result<OwnedFd, GpuError> {
    if fd < 0 {
        return Err(GpuError::InvalidLayout(format!(
            "invalid negative file descriptor: {fd}"
        )));
    }
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` is safe for any integer fd and returns
    // `-1` with `EBADF` if invalid.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(GpuError::Io(format!(
            "failed to duplicate descriptor: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: `dup` is a freshly allocated valid file descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

/// Query the kernel allocation size of a DMA-BUF via `lseek(SEEK_END)`.
pub fn dmabuf_byte_size(fd: BorrowedFd<'_>) -> Result<u64, GpuError> {
    // SAFETY: `lseek(fd, 0, SEEK_END)` is supported by Linux `dma_buf_llseek`
    // and returns the exact buffer size in bytes without mutating content.
    let end = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) };
    if end < 0 {
        return Err(GpuError::InvalidLayout(format!(
            "cannot query DMA-BUF byte size via lseek: {}",
            io::Error::last_os_error()
        )));
    }
    let _ = unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET) };
    Ok(end as u64)
}

/// Count currently open file descriptors in `/proc/self/fd`.
pub fn open_fd_count() -> io::Result<usize> {
    let mut count = 0usize;
    for entry in std::fs::read_dir("/proc/self/fd")? {
        if entry.is_ok() {
            count += 1;
        }
    }
    Ok(count)
}

/// Breakdown of open file descriptors by category (no raw fd numbers exposed).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FdSnapshot {
    pub total: usize,
    pub dmabuf: usize,
    pub sync_file: usize,
}

/// Snapshot open FD counts including `dmabuf` and `sync_file` kernel objects.
pub fn open_fd_snapshot() -> io::Result<FdSnapshot> {
    let mut snap = FdSnapshot::default();
    for entry in std::fs::read_dir("/proc/self/fd")?.flatten() {
        snap.total += 1;
        if let Ok(target) = std::fs::read_link(entry.path()) {
            let s = target.to_string_lossy();
            if s.contains("dmabuf") {
                snap.dmabuf += 1;
            } else if s.contains("sync_file") {
                snap.sync_file += 1;
            }
        }
    }
    Ok(snap)
}

/// Human-readable label for common DRM format modifiers.
pub fn modifier_name(modifier: u64) -> String {
    crate::diagnostics::drm_modifier_name(modifier)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("0x{modifier:016x}"))
}
