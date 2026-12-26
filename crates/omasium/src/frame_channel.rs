//! Private Unix `SOCK_SEQPACKET` frame channel with `SCM_RIGHTS` descriptor
//! passing.
//!
//! Kept completely separate from the control channel so frame congestion can
//! never delay window close, focus changes, or navigation events.

use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::frame_protocol::{
    ConsumerMessage, DeviceIdentity, DocumentId, ExtraPlaneFd, ExtraPlaneLayout, FramePublication,
    FrameSequence, GeometryRevision, MAX_DMABUF_PLANES, MAX_SLOT_COUNT, PoolAllocation,
    PoolGeneration, ProducerMessage, ProducerSync, SessionId, SinglePlaneLayout,
    SlotAllocationDescriptor, SlotIndex, SurfaceKind,
};

/// Upper bound on JSON frame header payload bytes per packet.
pub const MAX_FRAME_MSG_BYTES: usize = 16 * 1024;

/// Upper bound on file descriptors per `SCM_RIGHTS` control message (up to
/// `MAX_DMABUF_PLANES` per slot for Intel CCS / AMD DCC multi-plane modifiers).
pub const MAX_FRAME_FDS: usize = MAX_SLOT_COUNT * MAX_DMABUF_PLANES + 2;

/// Separate private socket for GPU frame pool allocation, frame publication,
/// and GPU-completion slot release messages.
#[derive(Debug)]
pub struct FrameChannel {
    fd: OwnedFd,
}

#[derive(Debug, Serialize, Deserialize)]
struct SlotAllocationWire {
    slot: SlotIndex,
    plane: SinglePlaneLayout,
    #[serde(default)]
    extra_planes: Vec<ExtraPlaneLayout>,
}

#[derive(Debug, Serialize, Deserialize)]
enum ProducerWireMessage {
    PoolAllocate {
        session: SessionId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        pool: PoolGeneration,
        device: Option<DeviceIdentity>,
        slots: Vec<SlotAllocationWire>,
    },
    FrameReady {
        session: SessionId,
        document: DocumentId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
        width: u32,
        height: u32,
        has_sync_file: bool,
    },
    ProducerCongested {
        session: SessionId,
        document: DocumentId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        pool: PoolGeneration,
        skipped_sequence: FrameSequence,
    },
    PoolDestroy {
        session: SessionId,
        pool: PoolGeneration,
    },
    AcceleratedUnavailable {
        session: SessionId,
        reason: String,
        missing_guarantees: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncWaitError {
    TimedOut,
    PollError(String),
}

impl std::fmt::Display for SyncWaitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut => write!(f, "timed out waiting for producer sync_file fence"),
            Self::PollError(msg) => write!(f, "sync_file poll failed: {msg}"),
        }
    }
}

impl std::error::Error for SyncWaitError {}

/// Waits for a Linux `sync_file` fd to signal readiness via `poll(POLLIN)`
/// within `timeout`, then closes the fd. Intended to run off the GPUI UI
/// thread when `VK_KHR_external_semaphore_fd` is unavailable.
pub fn wait_sync_file(fd: OwnedFd, timeout: Duration) -> Result<(), SyncWaitError> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` points to one valid `libc::pollfd` for the duration of `poll`.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc > 0 {
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                return Err(SyncWaitError::PollError(format!(
                    "unexpected revents {:#x}",
                    pfd.revents
                )));
            }
            return Ok(());
        }
        if rc == 0 {
            return Err(SyncWaitError::TimedOut);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(SyncWaitError::PollError(err.to_string()));
    }
}

impl FrameChannel {
    /// Creates a connected pair of private `SOCK_SEQPACKET | SOCK_CLOEXEC`
    /// Unix sockets for one browser helper session.
    pub fn pair() -> io::Result<(Self, Self)> {
        let mut fds = [-1 as RawFd; 2];
        // SAFETY: `fds` is a valid 2-element array of `c_int`.
        let rc = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `socketpair` returned 0, so both descriptors are newly owned.
        unsafe {
            Ok((
                Self {
                    fd: OwnedFd::from_raw_fd(fds[0]),
                },
                Self {
                    fd: OwnedFd::from_raw_fd(fds[1]),
                },
            ))
        }
    }

    pub fn from_owned_fd(fd: OwnedFd) -> Self {
        Self { fd }
    }

    pub fn into_owned_fd(self) -> OwnedFd {
        self.fd
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Duplicates the socket with `FD_CLOEXEC` so one thread can read while
    /// another writes.
    pub fn try_clone(&self) -> io::Result<Self> {
        // SAFETY: `self.fd` is a valid open descriptor.
        let dup = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup` is a freshly duplicated owned descriptor.
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(dup) },
        })
    }

    /// Duplicates the socket WITHOUT `FD_CLOEXEC` strictly for passing to a
    /// freshly spawned helper child across `exec`.
    pub fn dup_inheritable(&self) -> io::Result<OwnedFd> {
        // SAFETY: `self.fd` is a valid open descriptor.
        let dup = unsafe { libc::dup(self.fd.as_raw_fd()) };
        if dup < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `dup` is a freshly duplicated owned descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(dup) })
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        // SAFETY: `self.fd` is a valid open descriptor.
        let flags = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let next = if nonblocking {
            flags | libc::O_NONBLOCK
        } else {
            flags & !libc::O_NONBLOCK
        };
        // SAFETY: updating `O_NONBLOCK` on a valid open descriptor.
        if unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_SETFL, next) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn shutdown(&self) {
        // SAFETY: `self.fd` is a valid socket descriptor.
        unsafe {
            libc::shutdown(self.fd.as_raw_fd(), libc::SHUT_RDWR);
        }
    }

    /// Sends one producer message with its attached descriptors via `SCM_RIGHTS`.
    /// Passing by value ensures the caller releases its local `OwnedFd`s after
    /// `sendmsg` duplicates them into the kernel socket queue.
    pub fn send_producer(&self, message: ProducerMessage) -> io::Result<()> {
        self.send_producer_with_flags(message, 0)
    }

    /// Non-blocking variant of [`Self::send_producer`] using `MSG_DONTWAIT` so
    /// a cloned blocking reader on the same socket description is unaffected.
    pub fn send_producer_nonblocking(&self, message: ProducerMessage) -> io::Result<()> {
        self.send_producer_with_flags(message, libc::MSG_DONTWAIT)
    }

    fn send_producer_with_flags(
        &self,
        message: ProducerMessage,
        flags: libc::c_int,
    ) -> io::Result<()> {
        let mut fds = Vec::new();
        let wire = match &message {
            ProducerMessage::PoolAllocate(alloc) => {
                if alloc.slots.is_empty() || alloc.slots.len() > MAX_SLOT_COUNT {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "slot count {} outside 1..={MAX_SLOT_COUNT}",
                            alloc.slots.len()
                        ),
                    ));
                }
                let mut slots = Vec::with_capacity(alloc.slots.len());
                for slot in &alloc.slots {
                    let plane_count = 1 + slot.extra_planes.len();
                    if plane_count > MAX_DMABUF_PLANES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("slot plane count {plane_count} exceeds {MAX_DMABUF_PLANES}"),
                        ));
                    }
                    fds.push(slot.fd.as_raw_fd());
                    let mut extra_layouts = Vec::with_capacity(slot.extra_planes.len());
                    for extra in &slot.extra_planes {
                        fds.push(extra.fd.as_raw_fd());
                        extra_layouts.push(extra.layout);
                    }
                    slots.push(SlotAllocationWire {
                        slot: slot.slot,
                        plane: slot.plane,
                        extra_planes: extra_layouts,
                    });
                }
                ProducerWireMessage::PoolAllocate {
                    session: alloc.session,
                    geometry: alloc.geometry,
                    surface: alloc.surface,
                    pool: alloc.pool,
                    device: alloc.device,
                    slots,
                }
            }
            ProducerMessage::FrameReady(frame) => {
                let has_sync_file = match &frame.sync {
                    ProducerSync::ProducerCompleted => false,
                    ProducerSync::SyncFile(fd) => {
                        fds.push(fd.as_raw_fd());
                        true
                    }
                };
                ProducerWireMessage::FrameReady {
                    session: frame.session,
                    document: frame.document,
                    geometry: frame.geometry,
                    surface: frame.surface,
                    pool: frame.pool,
                    slot: frame.slot,
                    sequence: frame.sequence,
                    width: frame.width,
                    height: frame.height,
                    has_sync_file,
                }
            }
            ProducerMessage::ProducerCongested {
                session,
                document,
                geometry,
                surface,
                pool,
                skipped_sequence,
            } => ProducerWireMessage::ProducerCongested {
                session: *session,
                document: *document,
                geometry: *geometry,
                surface: *surface,
                pool: *pool,
                skipped_sequence: *skipped_sequence,
            },
            ProducerMessage::PoolDestroy { session, pool } => ProducerWireMessage::PoolDestroy {
                session: *session,
                pool: *pool,
            },
            ProducerMessage::AcceleratedUnavailable {
                session,
                reason,
                missing_guarantees,
            } => ProducerWireMessage::AcceleratedUnavailable {
                session: *session,
                reason: reason.clone(),
                missing_guarantees: missing_guarantees.clone(),
            },
        };
        let payload = serde_json::to_vec(&wire)?;
        send_packet(self.fd.as_raw_fd(), &payload, &fds, flags)
    }

    /// Receives one producer message and validates that its attached descriptor
    /// count matches the wire payload. On any error, all received descriptors
    /// are closed immediately.
    pub fn recv_producer(&self) -> io::Result<ProducerMessage> {
        let (payload, mut fds) = recv_packet(self.fd.as_raw_fd())?;
        let wire: ProducerWireMessage = serde_json::from_slice(&payload)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        match wire {
            ProducerWireMessage::PoolAllocate {
                session,
                geometry,
                surface,
                pool,
                device,
                slots,
            } => {
                if slots.is_empty() || slots.len() > MAX_SLOT_COUNT {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid slot count {}", slots.len()),
                    ));
                }
                let mut expected_fds = 0usize;
                for wire in &slots {
                    let planes = 1 + wire.extra_planes.len();
                    if planes > MAX_DMABUF_PLANES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid slot plane count {planes} (max {MAX_DMABUF_PLANES})"),
                        ));
                    }
                    expected_fds += planes;
                }
                if fds.len() != expected_fds {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "pool allocate expected {expected_fds} fds, got {}",
                            fds.len()
                        ),
                    ));
                }
                let mut fd_iter = fds.into_iter();
                let slots = slots
                    .into_iter()
                    .map(|wire| {
                        let fd = fd_iter.next().expect("validated fd count");
                        let extra_planes = wire
                            .extra_planes
                            .into_iter()
                            .map(|layout| ExtraPlaneFd {
                                layout,
                                fd: fd_iter.next().expect("validated extra plane fd count"),
                            })
                            .collect();
                        SlotAllocationDescriptor {
                            slot: wire.slot,
                            plane: wire.plane,
                            fd,
                            extra_planes,
                        }
                    })
                    .collect();
                Ok(ProducerMessage::PoolAllocate(PoolAllocation {
                    session,
                    geometry,
                    surface,
                    pool,
                    device,
                    slots,
                }))
            }
            ProducerWireMessage::FrameReady {
                session,
                document,
                geometry,
                surface,
                pool,
                slot,
                sequence,
                width,
                height,
                has_sync_file,
            } => {
                let expected = usize::from(has_sync_file);
                if fds.len() != expected {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("frame ready expected {expected} fds, got {}", fds.len()),
                    ));
                }
                let sync = if has_sync_file {
                    ProducerSync::SyncFile(fds.remove(0))
                } else {
                    ProducerSync::ProducerCompleted
                };
                Ok(ProducerMessage::FrameReady(FramePublication {
                    session,
                    document,
                    geometry,
                    surface,
                    pool,
                    slot,
                    sequence,
                    width,
                    height,
                    sync,
                }))
            }
            ProducerWireMessage::ProducerCongested {
                session,
                document,
                geometry,
                surface,
                pool,
                skipped_sequence,
            } => {
                if !fds.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected descriptors on ProducerCongested",
                    ));
                }
                Ok(ProducerMessage::ProducerCongested {
                    session,
                    document,
                    geometry,
                    surface,
                    pool,
                    skipped_sequence,
                })
            }
            ProducerWireMessage::PoolDestroy { session, pool } => {
                if !fds.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected descriptors on PoolDestroy",
                    ));
                }
                Ok(ProducerMessage::PoolDestroy { session, pool })
            }
            ProducerWireMessage::AcceleratedUnavailable {
                session,
                reason,
                missing_guarantees,
            } => {
                if !fds.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected descriptors on AcceleratedUnavailable",
                    ));
                }
                Ok(ProducerMessage::AcceleratedUnavailable {
                    session,
                    reason,
                    missing_guarantees,
                })
            }
        }
    }

    pub fn send_consumer(&self, message: &ConsumerMessage) -> io::Result<()> {
        let payload = serde_json::to_vec(message)?;
        send_packet(self.fd.as_raw_fd(), &payload, &[], 0)
    }

    pub fn recv_consumer(&self) -> io::Result<ConsumerMessage> {
        let (payload, fds) = recv_packet(self.fd.as_raw_fd())?;
        if !fds.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected descriptors on ConsumerMessage",
            ));
        }
        serde_json::from_slice(&payload)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

fn send_packet(
    sock: RawFd,
    payload: &[u8],
    fds: &[RawFd],
    extra_flags: libc::c_int,
) -> io::Result<()> {
    if payload.is_empty() || payload.len() > MAX_FRAME_MSG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "frame packet size {} outside 1..={MAX_FRAME_MSG_BYTES}",
                payload.len()
            ),
        ));
    }
    if fds.len() > MAX_FRAME_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("too many descriptors ({} > {MAX_FRAME_FDS})", fds.len()),
        ));
    }

    let mut iov = libc::iovec {
        iov_base: payload.as_ptr() as *mut libc::c_void,
        iov_len: payload.len(),
    };
    let mut cmsg_buf = vec![
        0u8;
        // SAFETY: `CMSG_SPACE` is a pure alignment calculation.
        unsafe { libc::CMSG_SPACE((MAX_FRAME_FDS * size_of::<RawFd>()) as u32) as usize }
    ];

    // SAFETY: zero-initializing `msghdr` and populating pointers valid for the
    // duration of `sendmsg`.
    let mut msg: libc::msghdr = unsafe { MaybeUninit::zeroed().assume_init() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;

    if !fds.is_empty() {
        let fd_bytes = std::mem::size_of_val(fds);
        // SAFETY: `cmsg_buf` was sized with `CMSG_SPACE(MAX_FRAME_FDS * size_of::<RawFd>())`.
        unsafe {
            msg.msg_control = cmsg_buf.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(fd_bytes as u32) as _;
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
            ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(cmsg), fd_bytes);
        }
    }

    loop {
        // SAFETY: `msg` and its buffers are valid for the duration of `sendmsg`.
        let sent = unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL | extra_flags) };
        if sent < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if sent as usize != payload.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "short SOCK_SEQPACKET sendmsg",
            ));
        }
        return Ok(());
    }
}

fn recv_packet(sock: RawFd) -> io::Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut payload = vec![0u8; MAX_FRAME_MSG_BYTES];
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    let mut cmsg_buf = vec![
        0u8;
        // SAFETY: `CMSG_SPACE` is a pure alignment calculation.
        unsafe { libc::CMSG_SPACE((MAX_FRAME_FDS * size_of::<RawFd>()) as u32) as usize }
    ];

    // SAFETY: zero-initializing `msghdr` and populating buffers valid for `recvmsg`.
    let mut msg: libc::msghdr = unsafe { MaybeUninit::zeroed().assume_init() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast();
    msg.msg_controllen = cmsg_buf.len() as _;

    let received = loop {
        // SAFETY: `msg` and its buffers are valid for the duration of `recvmsg`.
        let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break n as usize;
    };

    // Always harvest every received fd into `OwnedFd` FIRST so even if the
    // packet is truncated or invalid below, Rust RAII closes every descriptor.
    let mut fds = Vec::new();
    // SAFETY: iterating kernel-populated control messages within `cmsg_buf`.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let header_len = libc::CMSG_LEN(0) as usize;
                let total_len = (*cmsg).cmsg_len as usize;
                if total_len >= header_len {
                    let data_len = total_len - header_len;
                    let count = data_len / size_of::<RawFd>();
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    for i in 0..count {
                        let mut raw_fd: RawFd = -1;
                        ptr::copy_nonoverlapping(
                            data_ptr.add(i * size_of::<RawFd>()),
                            (&mut raw_fd as *mut RawFd).cast::<u8>(),
                            size_of::<RawFd>(),
                        );
                        if raw_fd >= 0 {
                            fds.push(OwnedFd::from_raw_fd(raw_fd));
                        }
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    if received == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "frame channel closed",
        ));
    }
    if (msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC)) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated frame packet or SCM_RIGHTS ancillary data",
        ));
    }
    payload.truncate(received);
    Ok((payload, fds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_protocol::{
        DRM_FORMAT_MOD_LINEAR, ImageLayoutContract, PixelFormat, SinglePlaneLayout,
    };
    use std::io::{Read, Write};

    fn test_pipe_fd(tag: &[u8]) -> (OwnedFd, OwnedFd) {
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let mut file = std::fs::File::from(w);
        file.write_all(tag).unwrap();
        let w = OwnedFd::from(file);
        (r, w)
    }

    #[test]
    fn scm_rights_pool_allocate_and_frame_ready_roundtrip() {
        let (producer, consumer) = FrameChannel::pair().unwrap();
        let (r0, _w0) = test_pipe_fd(b"slot-0");
        let (r1, _w1) = test_pipe_fd(b"slot-1");
        let (r2, _w2) = test_pipe_fd(b"slot-2");

        let plane = SinglePlaneLayout {
            width: 800,
            height: 600,
            format: PixelFormat::Bgra8Unorm,
            drm_modifier: DRM_FORMAT_MOD_LINEAR,
            stride: 3200,
            offset: 0,
            size_bytes: 1_920_000,
            layout: ImageLayoutContract::General,
        };
        producer
            .send_producer(ProducerMessage::PoolAllocate(PoolAllocation {
                session: SessionId(7),
                geometry: GeometryRevision(2),
                surface: SurfaceKind::MainPage,
                pool: PoolGeneration(1),
                device: None,
                slots: vec![
                    SlotAllocationDescriptor {
                        slot: SlotIndex(0),
                        plane,
                        fd: r0,
                        extra_planes: Vec::new(),
                    },
                    SlotAllocationDescriptor {
                        slot: SlotIndex(1),
                        plane,
                        fd: r1,
                        extra_planes: Vec::new(),
                    },
                    SlotAllocationDescriptor {
                        slot: SlotIndex(2),
                        plane,
                        fd: r2,
                        extra_planes: Vec::new(),
                    },
                ],
            }))
            .unwrap();

        let msg = consumer.recv_producer().unwrap();
        let ProducerMessage::PoolAllocate(alloc) = msg else {
            panic!("expected PoolAllocate");
        };
        assert_eq!(alloc.session, SessionId(7));
        assert_eq!(alloc.pool, PoolGeneration(1));
        assert_eq!(alloc.slots.len(), 3);
        for (i, slot) in alloc.slots.into_iter().enumerate() {
            assert_eq!(slot.slot, SlotIndex(i as u32));
            let mut f = std::fs::File::from(slot.fd);
            let mut buf = [0u8; 6];
            f.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, format!("slot-{i}").as_bytes());
        }

        // Steady-state frame carries 0 descriptors for ProducerCompleted.
        producer
            .send_producer(ProducerMessage::FrameReady(FramePublication {
                session: SessionId(7),
                document: DocumentId(1),
                geometry: GeometryRevision(2),
                surface: SurfaceKind::MainPage,
                pool: PoolGeneration(1),
                slot: SlotIndex(0),
                sequence: FrameSequence(1),
                width: 800,
                height: 600,
                sync: ProducerSync::ProducerCompleted,
            }))
            .unwrap();
        let ProducerMessage::FrameReady(frame) = consumer.recv_producer().unwrap() else {
            panic!("expected FrameReady");
        };
        assert_eq!(frame.sequence, FrameSequence(1));
        assert!(matches!(frame.sync, ProducerSync::ProducerCompleted));

        // SyncFile fd attachment + poll readiness check.
        let (sync_r, _sync_w) = test_pipe_fd(b"!");
        producer
            .send_producer(ProducerMessage::FrameReady(FramePublication {
                session: SessionId(7),
                document: DocumentId(1),
                geometry: GeometryRevision(2),
                surface: SurfaceKind::MainPage,
                pool: PoolGeneration(1),
                slot: SlotIndex(1),
                sequence: FrameSequence(2),
                width: 800,
                height: 600,
                sync: ProducerSync::SyncFile(sync_r),
            }))
            .unwrap();
        let ProducerMessage::FrameReady(frame2) = consumer.recv_producer().unwrap() else {
            panic!("expected FrameReady with SyncFile");
        };
        let ProducerSync::SyncFile(sync_fd) = frame2.sync else {
            panic!("expected SyncFile");
        };
        wait_sync_file(sync_fd, Duration::from_millis(50)).unwrap();

        // Release message goes back consumer -> producer.
        consumer
            .send_consumer(&ConsumerMessage::SlotReleased {
                session: SessionId(7),
                pool: PoolGeneration(1),
                slot: SlotIndex(0),
                sequence: FrameSequence(1),
            })
            .unwrap();
        assert_eq!(
            producer.recv_consumer().unwrap(),
            ConsumerMessage::SlotReleased {
                session: SessionId(7),
                pool: PoolGeneration(1),
                slot: SlotIndex(0),
                sequence: FrameSequence(1),
            }
        );
    }

    #[test]
    fn nonblocking_congestion_does_not_block_and_bad_fd_counts_close_cleanly() {
        let (producer, consumer) = FrameChannel::pair().unwrap();
        producer.set_nonblocking(true).unwrap();

        // Send an invalid raw packet claiming 1 sync fd but attaching 0 fds.
        let bad = serde_json::to_vec(&ProducerWireMessage::FrameReady {
            session: SessionId(1),
            document: DocumentId(1),
            geometry: GeometryRevision(1),
            surface: SurfaceKind::MainPage,
            pool: PoolGeneration(1),
            slot: SlotIndex(0),
            sequence: FrameSequence(1),
            width: 100,
            height: 100,
            has_sync_file: true,
        })
        .unwrap();
        send_packet(producer.as_raw_fd(), &bad, &[], 0).unwrap();
        assert_eq!(
            consumer.recv_producer().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // Send unexpected fd on PoolDestroy -> rejected and closed cleanly.
        let (r, _w) = test_pipe_fd(b"x");
        let bad_destroy = serde_json::to_vec(&ProducerWireMessage::PoolDestroy {
            session: SessionId(1),
            pool: PoolGeneration(1),
        })
        .unwrap();
        send_packet(producer.as_raw_fd(), &bad_destroy, &[r.as_raw_fd()], 0).unwrap();
        assert_eq!(
            consumer.recv_producer().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn scm_rights_multi_plane_pool_allocate_roundtrip() {
        let (producer, consumer) = FrameChannel::pair().unwrap();
        let (p0_a, _w0_a) = test_pipe_fd(b"p0-a");
        let (p1_a, _w1_a) = test_pipe_fd(b"p1-a");
        let (p0_b, _w0_b) = test_pipe_fd(b"p0-b");
        let (p1_b, _w1_b) = test_pipe_fd(b"p1-b");

        let plane = SinglePlaneLayout {
            width: 800,
            height: 600,
            format: PixelFormat::Bgra8Unorm,
            drm_modifier: 0x0100_0000_0000_0004,
            stride: 3200,
            offset: 0,
            size_bytes: 1_920_000,
            layout: ImageLayoutContract::General,
        };
        let ccs = ExtraPlaneLayout {
            stride: 128,
            offset: 1_921_024,
            size_bytes: 8192,
        };

        producer
            .send_producer(ProducerMessage::PoolAllocate(PoolAllocation {
                session: SessionId(9),
                geometry: GeometryRevision(3),
                surface: SurfaceKind::MainPage,
                pool: PoolGeneration(4),
                device: None,
                slots: vec![
                    SlotAllocationDescriptor {
                        slot: SlotIndex(0),
                        plane,
                        fd: p0_a,
                        extra_planes: vec![ExtraPlaneFd {
                            layout: ccs,
                            fd: p1_a,
                        }],
                    },
                    SlotAllocationDescriptor {
                        slot: SlotIndex(1),
                        plane,
                        fd: p0_b,
                        extra_planes: vec![ExtraPlaneFd {
                            layout: ccs,
                            fd: p1_b,
                        }],
                    },
                ],
            }))
            .unwrap();

        let ProducerMessage::PoolAllocate(alloc) = consumer.recv_producer().unwrap() else {
            panic!("expected PoolAllocate");
        };
        assert_eq!(alloc.slots.len(), 2);
        let expected_tags = [(&b"p0-a"[..], &b"p1-a"[..]), (&b"p0-b"[..], &b"p1-b"[..])];
        for (slot, (tag0, tag1)) in alloc.slots.into_iter().zip(expected_tags) {
            assert_eq!(slot.extra_planes.len(), 1);
            assert_eq!(slot.extra_planes[0].layout, ccs);
            let mut f0 = std::fs::File::from(slot.fd);
            let mut b0 = [0u8; 4];
            f0.read_exact(&mut b0).unwrap();
            assert_eq!(&b0, tag0);
            let mut f1 = std::fs::File::from(slot.extra_planes.into_iter().next().unwrap().fd);
            let mut b1 = [0u8; 4];
            f1.read_exact(&mut b1).unwrap();
            assert_eq!(&b1, tag1);
        }
    }
}
