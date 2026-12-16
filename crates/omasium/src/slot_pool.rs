//! Bounded slot state machine, generation/sequence validation, congestion
//! handling, and GPU-completion-gated slot recycling (`docs/phase-2.md` §2.4).
//!
//! Pure state machine with zero GPU or window dependencies so every invariant
//! can be tested deterministically.

use crate::frame_protocol::{
    ConsumerMessage, DocumentId, FrameSequence, FreshFrameReason, GeometryRevision, MAX_SLOT_COUNT,
    PoolGeneration, PoolRebuildReason, SessionId, SlotIndex, SurfaceKind,
};

/// Lifecycle state of one owned GPU slot in the active pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotState {
    Free,
    Copying {
        sequence: FrameSequence,
    },
    Ready {
        document: DocumentId,
        geometry: GeometryRevision,
        sequence: FrameSequence,
    },
    InUse {
        document: DocumentId,
        geometry: GeometryRevision,
        sequence: FrameSequence,
        gpui_retained: bool,
        in_flight_gpu: u32,
    },
    Releasing {
        sequence: FrameSequence,
        gpui_retained: bool,
        in_flight_gpu: u32,
    },
}

/// Reason a pool allocation or frame publication was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    WrongSession,
    WrongSurface,
    StaleGeometry,
    StalePool,
    StaleDocument,
    NonMonotonicSequence,
    InvalidSlotCount,
    DuplicateSlotIndex,
    InvalidSlotIndex,
    SlotBusy,
    HiddenThrottled,
    NoActivePool,
}

/// Result of publishing a frame into the slot pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    Accepted {
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
        superseded: Option<(SlotIndex, FrameSequence)>,
    },
    Rejected(RejectReason),
}

/// Currently acquired slot for GPUI presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PresentedFrame {
    pub pool: PoolGeneration,
    pub slot: SlotIndex,
    pub document: DocumentId,
    pub geometry: GeometryRevision,
    pub sequence: FrameSequence,
}

/// Observable diagnostics for tests and Phase 2 telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotPoolStats {
    pub accepted_frames: u64,
    pub presented_frames: u64,
    pub superseded_frames: u64,
    pub dropped_wrong_session: u64,
    pub dropped_wrong_surface: u64,
    pub dropped_stale_document: u64,
    pub dropped_stale_geometry: u64,
    pub dropped_stale_pool: u64,
    pub dropped_stale_sequence: u64,
    pub dropped_hidden: u64,
    pub congested_frames: u64,
    pub slots_released: u64,
    pub fresh_frame_requests: u64,
    pub pool_rebuild_requests: u64,
    pub device_recoveries: u64,
}

/// Bounded per-view slot pool enforcing generation/sequence checks and
/// release-only-on-GPU-completion semantics.
#[derive(Debug)]
pub struct SlotPool {
    session: SessionId,
    surface: SurfaceKind,
    active_document: DocumentId,
    active_geometry: GeometryRevision,
    active_pool: Option<PoolGeneration>,
    highest_pool: u64,
    highest_sequence: u64,
    device_generation: u64,
    visible: bool,
    congested: bool,
    slots: Vec<SlotState>,
    presented: Option<PresentedFrame>,
    outgoing: Vec<ConsumerMessage>,
    stats: SlotPoolStats,
}

impl SlotPool {
    pub fn new(
        session: SessionId,
        surface: SurfaceKind,
        initial_geometry: GeometryRevision,
        device_generation: u64,
    ) -> Self {
        Self {
            session,
            surface,
            active_document: DocumentId(0),
            active_geometry: initial_geometry,
            active_pool: None,
            highest_pool: 0,
            highest_sequence: 0,
            device_generation,
            visible: true,
            congested: false,
            slots: Vec::new(),
            presented: None,
            outgoing: Vec::new(),
            stats: SlotPoolStats::default(),
        }
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn surface(&self) -> SurfaceKind {
        self.surface
    }

    pub fn active_document(&self) -> DocumentId {
        self.active_document
    }

    pub fn active_geometry(&self) -> GeometryRevision {
        self.active_geometry
    }

    pub fn active_pool(&self) -> Option<PoolGeneration> {
        self.active_pool
    }

    pub fn device_generation(&self) -> u64 {
        self.device_generation
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    pub fn is_congested(&self) -> bool {
        self.congested
    }

    pub fn presented(&self) -> Option<PresentedFrame> {
        self.presented
    }

    pub fn slots(&self) -> &[SlotState] {
        &self.slots
    }

    pub fn stats(&self) -> SlotPoolStats {
        self.stats
    }

    pub fn free_slot_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| matches!(s, SlotState::Free))
            .count()
    }

    pub fn drain_outgoing(&mut self) -> Vec<ConsumerMessage> {
        std::mem::take(&mut self.outgoing)
    }

    /// Registers a newly allocated bounded pool of `slot_count` owned slots.
    pub fn install_pool(
        &mut self,
        session: SessionId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        pool: PoolGeneration,
        slot_count: usize,
    ) -> Result<(), RejectReason> {
        if session != self.session {
            self.stats.dropped_wrong_session += 1;
            return Err(RejectReason::WrongSession);
        }
        if surface != self.surface {
            self.stats.dropped_wrong_surface += 1;
            return Err(RejectReason::WrongSurface);
        }
        if geometry != self.active_geometry {
            self.stats.dropped_stale_geometry += 1;
            return Err(RejectReason::StaleGeometry);
        }
        if pool.0 == 0 || pool.0 <= self.highest_pool {
            self.stats.dropped_stale_pool += 1;
            return Err(RejectReason::StalePool);
        }
        if slot_count == 0 || slot_count > MAX_SLOT_COUNT {
            return Err(RejectReason::InvalidSlotCount);
        }

        self.highest_pool = pool.0;
        self.active_pool = Some(pool);
        self.highest_sequence = 0;
        self.congested = false;
        self.presented = None;
        self.slots = vec![SlotState::Free; slot_count];
        Ok(())
    }

    /// Destroys a pool when signaled by the producer.
    pub fn destroy_pool(&mut self, session: SessionId, pool: PoolGeneration) {
        if session == self.session && self.active_pool == Some(pool) {
            self.active_pool = None;
            self.presented = None;
            self.slots.clear();
        }
    }

    /// Marks a slot as currently being copied into by the producer (useful for
    /// deterministic state-machine verification and in-process integration).
    pub fn mark_copying(
        &mut self,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    ) -> Result<(), RejectReason> {
        if self.active_pool != Some(pool) {
            return Err(RejectReason::StalePool);
        }
        let Some(entry) = self.slots.get_mut(slot.0 as usize) else {
            return Err(RejectReason::InvalidSlotIndex);
        };
        if !matches!(entry, SlotState::Free) {
            self.congested = true;
            self.stats.congested_frames += 1;
            return Err(RejectReason::SlotBusy);
        }
        *entry = SlotState::Copying { sequence };
        Ok(())
    }

    /// Updates the committed document ID. Immediately clears any displayed or
    /// ready frame so an old document's pixels can never appear under a newly
    /// committed origin (including rapid `A -> B -> A` navigation).
    pub fn set_document(&mut self, document: DocumentId) -> Option<PresentedFrame> {
        if document <= self.active_document {
            return None;
        }
        self.active_document = document;
        self.retire_all_ready_slots();
        self.retire_presented_slot()
    }

    /// Updates the active geometry revision. Clears displayed/ready frames from
    /// retired layouts.
    pub fn set_geometry(&mut self, geometry: GeometryRevision) -> Option<PresentedFrame> {
        if geometry <= self.active_geometry {
            return None;
        }
        self.active_geometry = geometry;
        self.retire_all_ready_slots();
        self.retire_presented_slot()
    }

    /// Throttles hidden views and requests a fresh frame when revealed again.
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.outgoing.push(ConsumerMessage::SetThrottled {
            session: self.session,
            throttled: !visible,
        });
        if !visible {
            self.retire_all_ready_slots();
        } else {
            self.request_fresh_frame(FreshFrameReason::Revealed);
        }
    }

    /// Rebuilds state after GPU device loss.
    pub fn on_device_lost(&mut self, new_device_generation: u64) {
        if new_device_generation <= self.device_generation {
            return;
        }
        self.device_generation = new_device_generation;
        self.active_pool = None;
        self.presented = None;
        self.congested = false;
        self.slots.clear();
        self.stats.device_recoveries += 1;
        self.stats.pool_rebuild_requests += 1;
        self.outgoing.push(ConsumerMessage::RequestPoolRebuild {
            session: self.session,
            geometry: self.active_geometry,
            surface: self.surface,
            reason: PoolRebuildReason::DeviceLost,
        });
    }

    /// Records that the producer skipped an incoming frame because every slot
    /// was occupied. A fresh frame is requested as soon as any slot frees.
    pub fn on_producer_congested(
        &mut self,
        session: SessionId,
        document: DocumentId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        pool: PoolGeneration,
    ) {
        if session != self.session
            || surface != self.surface
            || document != self.active_document
            || geometry != self.active_geometry
            || self.active_pool != Some(pool)
        {
            return;
        }
        self.stats.congested_frames += 1;
        if self.free_slot_count() > 0 {
            self.congested = false;
            self.request_fresh_frame(FreshFrameReason::CongestionCleared);
        } else {
            self.congested = true;
        }
    }

    /// Validates and accepts a `FrameReady` publication from the producer.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_frame(
        &mut self,
        session: SessionId,
        document: DocumentId,
        geometry: GeometryRevision,
        surface: SurfaceKind,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    ) -> PublishOutcome {
        if session != self.session {
            self.stats.dropped_wrong_session += 1;
            return PublishOutcome::Rejected(RejectReason::WrongSession);
        }
        if surface != self.surface {
            self.stats.dropped_wrong_surface += 1;
            return PublishOutcome::Rejected(RejectReason::WrongSurface);
        }
        let Some(active_pool) = self.active_pool else {
            self.stats.dropped_stale_pool += 1;
            return PublishOutcome::Rejected(RejectReason::NoActivePool);
        };
        if pool != active_pool {
            self.stats.dropped_stale_pool += 1;
            return PublishOutcome::Rejected(RejectReason::StalePool);
        }
        let idx = slot.0 as usize;
        if idx >= self.slots.len() {
            return PublishOutcome::Rejected(RejectReason::InvalidSlotIndex);
        }

        // For active-pool rejections on a non-busy slot, release the slot back
        // to the producer so stale frames never strand pool capacity.
        let slot_is_idle = matches!(self.slots[idx], SlotState::Free | SlotState::Copying { .. });

        if geometry != self.active_geometry {
            self.stats.dropped_stale_geometry += 1;
            if slot_is_idle {
                self.slots[idx] = SlotState::Free;
                self.emit_slot_released(pool, slot, sequence);
            }
            return PublishOutcome::Rejected(RejectReason::StaleGeometry);
        }
        if self.active_document.0 == 0 || document != self.active_document {
            self.stats.dropped_stale_document += 1;
            if slot_is_idle {
                self.slots[idx] = SlotState::Free;
                self.emit_slot_released(pool, slot, sequence);
            }
            return PublishOutcome::Rejected(RejectReason::StaleDocument);
        }
        if sequence.0 == 0 || sequence.0 <= self.highest_sequence {
            self.stats.dropped_stale_sequence += 1;
            if slot_is_idle {
                self.slots[idx] = SlotState::Free;
                self.emit_slot_released(pool, slot, sequence);
            }
            return PublishOutcome::Rejected(RejectReason::NonMonotonicSequence);
        }
        if !self.visible {
            self.stats.dropped_hidden += 1;
            if slot_is_idle {
                self.slots[idx] = SlotState::Free;
                self.emit_slot_released(pool, slot, sequence);
            }
            return PublishOutcome::Rejected(RejectReason::HiddenThrottled);
        }
        if !slot_is_idle {
            self.congested = true;
            self.stats.congested_frames += 1;
            return PublishOutcome::Rejected(RejectReason::SlotBusy);
        }

        // Safely retire any earlier unpresented `Ready` frame before promoting
        // this newer sequence.
        let mut superseded = None;
        for (i, state) in self.slots.iter_mut().enumerate() {
            if let SlotState::Ready {
                sequence: old_seq, ..
            } = *state
            {
                *state = SlotState::Free;
                superseded = Some((SlotIndex(i as u32), old_seq));
                break;
            }
        }
        if let Some((old_slot, old_seq)) = superseded {
            self.stats.superseded_frames += 1;
            self.emit_slot_released(pool, old_slot, old_seq);
        }

        self.highest_sequence = sequence.0;
        self.slots[idx] = SlotState::Ready {
            document,
            geometry,
            sequence,
        };
        self.stats.accepted_frames += 1;

        PublishOutcome::Accepted {
            pool,
            slot,
            sequence,
            superseded,
        }
    }

    /// Acquires the latest `Ready` slot for GPUI presentation, moving any
    /// previously `InUse` slot into `Releasing` (still gated on GPUI drop +
    /// GPU completion before `SlotReleased` is emitted).
    pub fn acquire_for_present(&mut self) -> Option<(PresentedFrame, Option<PresentedFrame>)> {
        if !self.visible {
            return None;
        }
        let pool = self.active_pool?;
        let ready_idx = self
            .slots
            .iter()
            .position(|s| matches!(s, SlotState::Ready { .. }))?;
        let SlotState::Ready {
            document,
            geometry,
            sequence,
        } = self.slots[ready_idx]
        else {
            unreachable!()
        };

        let retired_previous = self.retire_presented_slot();

        self.slots[ready_idx] = SlotState::InUse {
            document,
            geometry,
            sequence,
            gpui_retained: true,
            in_flight_gpu: 0,
        };
        let presented = PresentedFrame {
            pool,
            slot: SlotIndex(ready_idx as u32),
            document,
            geometry,
            sequence,
        };
        self.presented = Some(presented);
        self.stats.presented_frames += 1;
        Some((presented, retired_previous))
    }

    /// Records that GPUI submitted a GPU command buffer sampling `(pool, slot, sequence)`.
    pub fn mark_gpu_submitted(
        &mut self,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    ) {
        if self.active_pool != Some(pool) {
            return;
        }
        let Some(entry) = self.slots.get_mut(slot.0 as usize) else {
            return;
        };
        match entry {
            SlotState::InUse {
                sequence: s,
                in_flight_gpu,
                ..
            }
            | SlotState::Releasing {
                sequence: s,
                in_flight_gpu,
                ..
            } if *s == sequence => {
                *in_flight_gpu = in_flight_gpu.saturating_add(1);
            }
            _ => {}
        }
    }

    /// Records that GPUI's `WindowImageAtlasCache` no longer retains this frame
    /// for redraw. Only releases the slot if `in_flight_gpu == 0`.
    pub fn mark_gpui_dropped(
        &mut self,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    ) {
        if self.active_pool != Some(pool) {
            return;
        }
        let Some(entry) = self.slots.get_mut(slot.0 as usize) else {
            return;
        };
        let should_release = match entry {
            SlotState::InUse {
                sequence: s,
                gpui_retained,
                ..
            } if *s == sequence => {
                *gpui_retained = false;
                false
            }
            SlotState::Releasing {
                sequence: s,
                gpui_retained,
                in_flight_gpu,
            } if *s == sequence => {
                *gpui_retained = false;
                *in_flight_gpu == 0
            }
            _ => false,
        };
        if should_release {
            self.slots[slot.0 as usize] = SlotState::Free;
            self.emit_slot_released(pool, slot, sequence);
        }
    }

    /// Records that one GPU command buffer sampling `(pool, slot, sequence)`
    /// has finished executing on the GPU (`wgpu::Queue::on_submitted_work_done`).
    /// Transitions `Releasing -> Free` and emits `SlotReleased` ONLY once GPUI
    /// no longer retains the frame AND `in_flight_gpu` reaches zero.
    pub fn mark_gpu_completed(
        &mut self,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    ) {
        if self.active_pool != Some(pool) {
            return;
        }
        let Some(entry) = self.slots.get_mut(slot.0 as usize) else {
            return;
        };
        let should_release = match entry {
            SlotState::InUse {
                sequence: s,
                in_flight_gpu,
                ..
            } if *s == sequence => {
                *in_flight_gpu = in_flight_gpu.saturating_sub(1);
                false
            }
            SlotState::Releasing {
                sequence: s,
                gpui_retained,
                in_flight_gpu,
            } if *s == sequence => {
                *in_flight_gpu = in_flight_gpu.saturating_sub(1);
                !*gpui_retained && *in_flight_gpu == 0
            }
            _ => false,
        };
        if should_release {
            self.slots[slot.0 as usize] = SlotState::Free;
            self.emit_slot_released(pool, slot, sequence);
        }
    }

    /// Convenience when the `ExternalSurfaceRegistry` release callback fires
    /// (which already guarantees BOTH GPUI dropped it AND all GPU submissions
    /// referencing that binding completed).
    pub fn mark_binding_released(
        &mut self,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    ) {
        if self.active_pool != Some(pool) {
            // A retired pool generation from this session finished GPU work
            // after a newer pool replaced it. Still notify the producer so its
            // retired GPU image and DMA-BUF fd are destroyed promptly.
            if pool.0 > 0 && pool.0 < self.highest_pool {
                self.stats.slots_released += 1;
                self.outgoing.push(ConsumerMessage::SlotReleased {
                    session: self.session,
                    pool,
                    slot,
                    sequence,
                });
            }
            return;
        }
        let Some(entry) = self.slots.get_mut(slot.0 as usize) else {
            return;
        };
        match *entry {
            SlotState::Releasing { sequence: s, .. } | SlotState::InUse { sequence: s, .. }
                if s == sequence =>
            {
                if self
                    .presented
                    .is_some_and(|p| p.pool == pool && p.slot == slot && p.sequence == sequence)
                {
                    self.presented = None;
                }
                *entry = SlotState::Free;
                self.emit_slot_released(pool, slot, sequence);
            }
            _ => {}
        }
    }

    fn retire_all_ready_slots(&mut self) {
        let Some(pool) = self.active_pool else {
            return;
        };
        let mut to_release = Vec::new();
        for (i, state) in self.slots.iter_mut().enumerate() {
            if let SlotState::Ready { sequence, .. } = *state {
                *state = SlotState::Free;
                to_release.push((SlotIndex(i as u32), sequence));
            }
        }
        for (slot, seq) in to_release {
            self.emit_slot_released(pool, slot, seq);
        }
    }

    fn retire_presented_slot(&mut self) -> Option<PresentedFrame> {
        let old = self.presented.take()?;
        if self.active_pool != Some(old.pool) {
            return Some(old);
        }
        let idx = old.slot.0 as usize;
        if let Some(SlotState::InUse {
            sequence,
            gpui_retained,
            in_flight_gpu,
            ..
        }) = self.slots.get(idx).copied()
        {
            if !gpui_retained && in_flight_gpu == 0 {
                self.slots[idx] = SlotState::Free;
                self.emit_slot_released(old.pool, old.slot, sequence);
            } else {
                self.slots[idx] = SlotState::Releasing {
                    sequence,
                    gpui_retained,
                    in_flight_gpu,
                };
            }
        }
        Some(old)
    }

    fn emit_slot_released(
        &mut self,
        pool: PoolGeneration,
        slot: SlotIndex,
        sequence: FrameSequence,
    ) {
        self.stats.slots_released += 1;
        self.outgoing.push(ConsumerMessage::SlotReleased {
            session: self.session,
            pool,
            slot,
            sequence,
        });
        if self.congested && self.free_slot_count() > 0 {
            self.congested = false;
            self.request_fresh_frame(FreshFrameReason::CongestionCleared);
        }
    }

    fn request_fresh_frame(&mut self, reason: FreshFrameReason) {
        self.stats.fresh_frame_requests += 1;
        self.outgoing.push(ConsumerMessage::RequestFreshFrame {
            session: self.session,
            geometry: self.active_geometry,
            surface: self.surface,
            reason,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_protocol::DEFAULT_SLOT_COUNT;

    fn setup_pool() -> SlotPool {
        let mut pool = SlotPool::new(SessionId(1), SurfaceKind::MainPage, GeometryRevision(1), 1);
        pool.set_document(DocumentId(1));
        pool.install_pool(
            SessionId(1),
            GeometryRevision(1),
            SurfaceKind::MainPage,
            PoolGeneration(1),
            DEFAULT_SLOT_COUNT,
        )
        .unwrap();
        pool
    }

    #[test]
    fn release_waits_for_both_gpui_drop_and_gpu_completion() {
        let mut pool = setup_pool();

        pool.mark_copying(PoolGeneration(1), SlotIndex(0), FrameSequence(1))
            .unwrap();
        assert_eq!(
            pool.slots()[0],
            SlotState::Copying {
                sequence: FrameSequence(1)
            }
        );

        assert_eq!(
            pool.publish_frame(
                SessionId(1),
                DocumentId(1),
                GeometryRevision(1),
                SurfaceKind::MainPage,
                PoolGeneration(1),
                SlotIndex(0),
                FrameSequence(1),
            ),
            PublishOutcome::Accepted {
                pool: PoolGeneration(1),
                slot: SlotIndex(0),
                sequence: FrameSequence(1),
                superseded: None,
            }
        );

        let (presented, retired) = pool.acquire_for_present().unwrap();
        assert_eq!(presented.slot, SlotIndex(0));
        assert!(retired.is_none());

        // GPUI submits two redraws sampling slot 0.
        pool.mark_gpu_submitted(PoolGeneration(1), SlotIndex(0), FrameSequence(1));
        pool.mark_gpu_submitted(PoolGeneration(1), SlotIndex(0), FrameSequence(1));

        // Frame 2 arrives in slot 1 and replaces slot 0 in GPUI.
        pool.publish_frame(
            SessionId(1),
            DocumentId(1),
            GeometryRevision(1),
            SurfaceKind::MainPage,
            PoolGeneration(1),
            SlotIndex(1),
            FrameSequence(2),
        );
        let (p2, r1) = pool.acquire_for_present().unwrap();
        assert_eq!(p2.slot, SlotIndex(1));
        assert_eq!(r1.unwrap().slot, SlotIndex(0));

        // Slot 0 MUST NOT be released on receipt or replacement alone!
        assert!(pool.drain_outgoing().is_empty());
        assert!(matches!(
            pool.slots()[0],
            SlotState::Releasing {
                gpui_retained: true,
                in_flight_gpu: 2,
                ..
            }
        ));

        // First GPU completion fires, GPUI still retains it -> still Releasing.
        pool.mark_gpu_completed(PoolGeneration(1), SlotIndex(0), FrameSequence(1));
        assert!(pool.drain_outgoing().is_empty());

        // GPUI drops it, 1 GPU submission still in flight -> still Releasing!
        pool.mark_gpui_dropped(PoolGeneration(1), SlotIndex(0), FrameSequence(1));
        assert!(pool.drain_outgoing().is_empty());
        assert!(matches!(
            pool.slots()[0],
            SlotState::Releasing {
                gpui_retained: false,
                in_flight_gpu: 1,
                ..
            }
        ));

        // Final GPU completion fires -> NOW slot 0 transitions to Free & emits SlotReleased!
        pool.mark_gpu_completed(PoolGeneration(1), SlotIndex(0), FrameSequence(1));
        assert_eq!(pool.slots()[0], SlotState::Free);
        assert_eq!(
            pool.drain_outgoing(),
            vec![ConsumerMessage::SlotReleased {
                session: SessionId(1),
                pool: PoolGeneration(1),
                slot: SlotIndex(0),
                sequence: FrameSequence(1),
            }]
        );
    }

    #[test]
    fn superseded_ready_frame_retires_safely_and_congestion_requests_fresh_frame() {
        let mut pool = setup_pool();

        // Frame 1 in slot 0 is presented and busy on GPU.
        pool.publish_frame(
            SessionId(1),
            DocumentId(1),
            GeometryRevision(1),
            SurfaceKind::MainPage,
            PoolGeneration(1),
            SlotIndex(0),
            FrameSequence(1),
        );
        pool.acquire_for_present().unwrap();
        pool.mark_gpu_submitted(PoolGeneration(1), SlotIndex(0), FrameSequence(1));

        // Frame 2 in slot 1 arrives as Ready, then Frame 3 in slot 2 supersedes it
        // BEFORE GPUI ever presents Frame 2.
        pool.publish_frame(
            SessionId(1),
            DocumentId(1),
            GeometryRevision(1),
            SurfaceKind::MainPage,
            PoolGeneration(1),
            SlotIndex(1),
            FrameSequence(2),
        );
        let outcome = pool.publish_frame(
            SessionId(1),
            DocumentId(1),
            GeometryRevision(1),
            SurfaceKind::MainPage,
            PoolGeneration(1),
            SlotIndex(2),
            FrameSequence(3),
        );
        assert_eq!(
            outcome,
            PublishOutcome::Accepted {
                pool: PoolGeneration(1),
                slot: SlotIndex(2),
                sequence: FrameSequence(3),
                superseded: Some((SlotIndex(1), FrameSequence(2))),
            }
        );
        assert_eq!(pool.slots()[1], SlotState::Free);
        assert_eq!(
            pool.drain_outgoing(),
            vec![ConsumerMessage::SlotReleased {
                session: SessionId(1),
                pool: PoolGeneration(1),
                slot: SlotIndex(1),
                sequence: FrameSequence(2),
            }]
        );

        // Now occupy all 3 slots: slot 0 Releasing, slot 2 InUse, slot 1 Copying.
        pool.acquire_for_present().unwrap(); // slot 2 InUse, slot 0 Releasing
        pool.mark_gpu_submitted(PoolGeneration(1), SlotIndex(2), FrameSequence(3));
        pool.mark_copying(PoolGeneration(1), SlotIndex(1), FrameSequence(4))
            .unwrap();
        assert_eq!(pool.free_slot_count(), 0);

        // Producer reports congestion while all slots are busy.
        pool.on_producer_congested(
            SessionId(1),
            DocumentId(1),
            GeometryRevision(1),
            SurfaceKind::MainPage,
            PoolGeneration(1),
        );
        assert!(pool.is_congested());
        assert!(pool.drain_outgoing().is_empty());

        // When slot 0 finishes GPU work and GPUI drops it, capacity returns and
        // consumer emits SlotReleased + RequestFreshFrame(CongestionCleared).
        pool.mark_gpui_dropped(PoolGeneration(1), SlotIndex(0), FrameSequence(1));
        pool.mark_gpu_completed(PoolGeneration(1), SlotIndex(0), FrameSequence(1));
        assert!(!pool.is_congested());
        assert_eq!(
            pool.drain_outgoing(),
            vec![
                ConsumerMessage::SlotReleased {
                    session: SessionId(1),
                    pool: PoolGeneration(1),
                    slot: SlotIndex(0),
                    sequence: FrameSequence(1),
                },
                ConsumerMessage::RequestFreshFrame {
                    session: SessionId(1),
                    geometry: GeometryRevision(1),
                    surface: SurfaceKind::MainPage,
                    reason: FreshFrameReason::CongestionCleared,
                },
            ]
        );
    }

    #[test]
    fn rapid_a_b_a_navigation_rejects_old_document_frames_and_recovers_on_device_loss() {
        let mut pool = setup_pool();

        // Origin A (doc 1) paints seq 1.
        pool.publish_frame(
            SessionId(1),
            DocumentId(1),
            GeometryRevision(1),
            SurfaceKind::MainPage,
            PoolGeneration(1),
            SlotIndex(0),
            FrameSequence(1),
        );
        pool.acquire_for_present().unwrap();
        pool.mark_gpui_dropped(PoolGeneration(1), SlotIndex(0), FrameSequence(1));

        // Navigate A (1) -> B (2) -> A (3).
        let retired = pool.set_document(DocumentId(2));
        assert_eq!(retired.unwrap().document, DocumentId(1));
        assert!(pool.presented().is_none());
        let _ = pool.drain_outgoing();

        pool.set_document(DocumentId(3));

        // A late frame from doc 1 (original A!) MUST be rejected under doc 3 (new A)!
        assert_eq!(
            pool.publish_frame(
                SessionId(1),
                DocumentId(1),
                GeometryRevision(1),
                SurfaceKind::MainPage,
                PoolGeneration(1),
                SlotIndex(1),
                FrameSequence(2),
            ),
            PublishOutcome::Rejected(RejectReason::StaleDocument)
        );
        // Its slot is still returned so pool capacity isn't leaked!
        assert_eq!(
            pool.drain_outgoing(),
            vec![ConsumerMessage::SlotReleased {
                session: SessionId(1),
                pool: PoolGeneration(1),
                slot: SlotIndex(1),
                sequence: FrameSequence(2),
            }]
        );

        // Stale session, surface, geometry, pool, and sequence all rejected.
        assert_eq!(
            pool.publish_frame(
                SessionId(99),
                DocumentId(3),
                GeometryRevision(1),
                SurfaceKind::MainPage,
                PoolGeneration(1),
                SlotIndex(1),
                FrameSequence(3),
            ),
            PublishOutcome::Rejected(RejectReason::WrongSession)
        );
        assert_eq!(
            pool.publish_frame(
                SessionId(1),
                DocumentId(3),
                GeometryRevision(1),
                SurfaceKind::Popup,
                PoolGeneration(1),
                SlotIndex(1),
                FrameSequence(3),
            ),
            PublishOutcome::Rejected(RejectReason::WrongSurface)
        );
        assert_eq!(
            pool.publish_frame(
                SessionId(1),
                DocumentId(3),
                GeometryRevision(99),
                SurfaceKind::MainPage,
                PoolGeneration(1),
                SlotIndex(1),
                FrameSequence(3),
            ),
            PublishOutcome::Rejected(RejectReason::StaleGeometry)
        );
        let _ = pool.drain_outgoing();

        // Valid doc 3 frame accepted.
        assert!(matches!(
            pool.publish_frame(
                SessionId(1),
                DocumentId(3),
                GeometryRevision(1),
                SurfaceKind::MainPage,
                PoolGeneration(1),
                SlotIndex(1),
                FrameSequence(3),
            ),
            PublishOutcome::Accepted { .. }
        ));
        // Duplicate/older sequence rejected.
        assert_eq!(
            pool.publish_frame(
                SessionId(1),
                DocumentId(3),
                GeometryRevision(1),
                SurfaceKind::MainPage,
                PoolGeneration(1),
                SlotIndex(2),
                FrameSequence(3),
            ),
            PublishOutcome::Rejected(RejectReason::NonMonotonicSequence)
        );
        let _ = pool.drain_outgoing();

        // Hidden view throttles; reveal requests fresh frame.
        pool.set_visible(false);
        assert_eq!(
            pool.drain_outgoing(),
            vec![
                ConsumerMessage::SetThrottled {
                    session: SessionId(1),
                    throttled: true,
                },
                ConsumerMessage::SlotReleased {
                    session: SessionId(1),
                    pool: PoolGeneration(1),
                    slot: SlotIndex(1),
                    sequence: FrameSequence(3),
                },
            ]
        );
        pool.set_visible(true);
        assert_eq!(
            pool.drain_outgoing(),
            vec![
                ConsumerMessage::SetThrottled {
                    session: SessionId(1),
                    throttled: false,
                },
                ConsumerMessage::RequestFreshFrame {
                    session: SessionId(1),
                    geometry: GeometryRevision(1),
                    surface: SurfaceKind::MainPage,
                    reason: FreshFrameReason::Revealed,
                },
            ]
        );

        // Device loss tears down pool and requests rebuild.
        pool.on_device_lost(2);
        assert!(pool.active_pool().is_none());
        assert_eq!(pool.stats().device_recoveries, 1);
        assert_eq!(
            pool.drain_outgoing(),
            vec![ConsumerMessage::RequestPoolRebuild {
                session: SessionId(1),
                geometry: GeometryRevision(1),
                surface: SurfaceKind::MainPage,
                reason: PoolRebuildReason::DeviceLost,
            }]
        );
    }
}
