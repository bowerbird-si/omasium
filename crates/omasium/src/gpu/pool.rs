//! Ownership state machine for Omasium's exportable GPU frame slots.
//!
//! Tracks `Free -> Copying -> Ready -> InUse -> Released -> Free` per slot.
//! Supersedes unacquired `Ready` frames safely when newer paints arrive, never
//! reclaims an `InUse` slot while a consumer holds it, and retains held slots
//! across pool generation changes until explicitly released.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::GpuError;

/// Lifecycle state of a single Omasium-owned GPU slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotState {
    Free,
    Copying { sequence: u64 },
    Ready { sequence: u64 },
    InUse { sequence: u64 },
    Released { sequence: u64 },
}

/// Snapshot of pool slot utilization and lifetime counters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotPoolStats {
    pub pool_generation: u64,
    pub capacity: usize,
    pub free_slots: usize,
    pub copying_slots: usize,
    pub ready_slots: usize,
    pub in_use_slots: usize,
    pub retired_in_use_slots: usize,
    pub total_published: u64,
    pub superseded_ready: u64,
    pub skipped_pool_exhausted: u64,
}

struct SlotEntry<T> {
    state: SlotState,
    resource: T,
}

/// Generic pool managing fixed-capacity active slots plus retired `InUse` slots
/// from earlier pool generations (e.g. after a resize).
pub struct SlotPool<T> {
    generation: u64,
    next_sequence: u64,
    slots: Vec<SlotEntry<T>>,
    retired_in_use: BTreeMap<(u64, usize), (u64, T)>,
    total_published: u64,
    superseded_ready: u64,
    skipped_pool_exhausted: u64,
}

impl<T> SlotPool<T> {
    pub fn new(generation: u64, resources: Vec<T>) -> Self {
        let slots = resources
            .into_iter()
            .map(|resource| SlotEntry {
                state: SlotState::Free,
                resource,
            })
            .collect();
        Self {
            generation,
            next_sequence: 1,
            slots,
            retired_in_use: BTreeMap::new(),
            total_published: 0,
            superseded_ready: 0,
            skipped_pool_exhausted: 0,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    pub fn state(&self, index: usize) -> Option<SlotState> {
        self.slots.get(index).map(|s| s.state)
    }

    pub fn resource(&self, index: usize) -> Option<&T> {
        self.slots.get(index).map(|s| &s.resource)
    }

    pub fn resource_mut(&mut self, index: usize) -> Option<&mut T> {
        self.slots.get_mut(index).map(|s| &mut s.resource)
    }

    /// Retire active slots prior to allocating a replacement generation so idle
    /// (`Free`/`Ready`/`Released`/`Copying`) GPU memory can be destroyed before
    /// allocating the new pool, avoiding 2× peak VRAM during resize. Any `InUse`
    /// slots remain preserved in `retired_in_use` under the current generation
    /// until the consumer explicitly calls `release`.
    pub fn retire_active(&mut self) -> Vec<T> {
        let old_gen = self.generation;
        let old_slots = std::mem::take(&mut self.slots);
        let mut to_destroy = Vec::new();
        for (idx, entry) in old_slots.into_iter().enumerate() {
            match entry.state {
                SlotState::InUse { sequence } => {
                    self.retired_in_use
                        .insert((old_gen, idx), (sequence, entry.resource));
                }
                SlotState::Free
                | SlotState::Ready { .. }
                | SlotState::Released { .. }
                | SlotState::Copying { .. } => {
                    to_destroy.push(entry.resource);
                }
            }
        }
        to_destroy
    }

    /// Replace active slots with a new generation (e.g. on dimension/layout change).
    /// Returns any non-`InUse` resources from the old generation so the caller
    /// can destroy them immediately. Any `InUse` slots are preserved in
    /// `retired_in_use` until the consumer explicitly calls `release`.
    pub fn reallocate(&mut self, new_resources: Vec<T>) -> Vec<T> {
        let to_destroy = self.retire_active();
        self.generation = self.generation.wrapping_add(1).max(1);
        self.slots = new_resources
            .into_iter()
            .map(|resource| SlotEntry {
                state: SlotState::Free,
                resource,
            })
            .collect();
        to_destroy
    }

    /// Select a slot to receive a GPU copy (`Free -> Copying`, or superseding an
    /// unacquired `Ready` slot if no `Free` slot exists). Never touches `InUse`
    /// slots. Fails closed with `GpuError::PoolExhausted` if every slot is busy.
    pub fn begin_copy(&mut self) -> Result<(u64, usize, u64), GpuError> {
        let candidate = self
            .slots
            .iter()
            .position(|s| matches!(s.state, SlotState::Free))
            .or_else(|| {
                // Only supersede an unacquired Ready slot (oldest first) when no
                // Free slot exists. Never touch InUse or Copying slots.
                self.slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| match s.state {
                        SlotState::Ready { sequence } => Some((i, sequence)),
                        _ => None,
                    })
                    .min_by_key(|&(_, seq)| seq)
                    .map(|(i, _)| i)
            });

        let Some(index) = candidate else {
            self.skipped_pool_exhausted += 1;
            return Err(GpuError::PoolExhausted);
        };

        if matches!(self.slots[index].state, SlotState::Ready { .. }) {
            self.superseded_ready += 1;
        }
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        self.slots[index].state = SlotState::Copying { sequence };
        Ok((self.generation, index, sequence))
    }

    /// Abort a copy that failed before publishing (`Copying -> Free`).
    pub fn abort_copy(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index)
            && matches!(slot.state, SlotState::Copying { .. })
        {
            slot.state = SlotState::Free;
        }
    }

    /// Complete a copy (`Copying -> Ready`) and recycle any older unacquired
    /// `Ready` slots back to `Free` so capacity stays available for future paints.
    pub fn finish_copy(&mut self, index: usize, sequence: u64) -> Result<(), GpuError> {
        let Some(slot) = self.slots.get_mut(index) else {
            return Err(GpuError::InvalidSlot {
                generation: self.generation,
                slot_index: index,
            });
        };
        if slot.state != (SlotState::Copying { sequence }) {
            return Err(GpuError::InvalidSlotState {
                slot_index: index,
                expected: "Copying",
                actual: format!("{:?}", slot.state),
            });
        }
        slot.state = SlotState::Ready { sequence };
        self.total_published += 1;

        for (i, other) in self.slots.iter_mut().enumerate() {
            if i != index
                && let SlotState::Ready { sequence: old_seq } = other.state
                && old_seq < sequence
            {
                other.state = SlotState::Free;
                self.superseded_ready += 1;
            }
        }
        Ok(())
    }

    /// Acquire the newest `Ready` slot for consumer presentation/verification
    /// (`Ready -> InUse`).
    pub fn acquire_latest_ready(&mut self) -> Option<(u64, usize, u64)> {
        let (index, sequence) = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match s.state {
                SlotState::Ready { sequence } => Some((i, sequence)),
                _ => None,
            })
            .max_by_key(|&(_, seq)| seq)?;
        self.slots[index].state = SlotState::InUse { sequence };
        Some((self.generation, index, sequence))
    }

    /// Acquire a specific `Ready` slot (`Ready -> InUse`).
    pub fn acquire_slot(&mut self, generation: u64, index: usize) -> Result<u64, GpuError> {
        if generation != self.generation {
            return Err(GpuError::InvalidSlot {
                generation,
                slot_index: index,
            });
        }
        let Some(slot) = self.slots.get_mut(index) else {
            return Err(GpuError::InvalidSlot {
                generation,
                slot_index: index,
            });
        };
        match slot.state {
            SlotState::Ready { sequence } => {
                slot.state = SlotState::InUse { sequence };
                Ok(sequence)
            }
            other => Err(GpuError::InvalidSlotState {
                slot_index: index,
                expected: "Ready",
                actual: format!("{other:?}"),
            }),
        }
    }

    /// Release an `InUse` slot after GPU completion (`InUse -> Released -> Free`).
    /// If the slot was retired (either by `retire_active()` prior to reallocation
    /// or by an earlier pool generation), returns `Ok(Some(resource))` so the
    /// caller immediately destroys the retired GPU image.
    pub fn release(&mut self, generation: u64, index: usize) -> Result<Option<T>, GpuError> {
        if let Some((_, resource)) = self.retired_in_use.remove(&(generation, index)) {
            return Ok(Some(resource));
        }
        if generation != self.generation {
            return Err(GpuError::InvalidSlot {
                generation,
                slot_index: index,
            });
        }
        let Some(slot) = self.slots.get_mut(index) else {
            return Err(GpuError::InvalidSlot {
                generation,
                slot_index: index,
            });
        };
        match slot.state {
            SlotState::InUse { sequence } => {
                // Explicit Released transition before returning to Free.
                slot.state = SlotState::Released { sequence };
                slot.state = SlotState::Free;
                Ok(None)
            }
            other => Err(GpuError::InvalidSlotState {
                slot_index: index,
                expected: "InUse",
                actual: format!("{other:?}"),
            }),
        }
    }

    /// Drain all active and retired resources during shutdown.
    pub fn drain_all(&mut self) -> Vec<T> {
        let mut out: Vec<T> = self.slots.drain(..).map(|s| s.resource).collect();
        let retired = std::mem::take(&mut self.retired_in_use);
        out.extend(retired.into_values().map(|(_, res)| res));
        out
    }

    pub fn stats(&self) -> SlotPoolStats {
        let mut stats = SlotPoolStats {
            pool_generation: self.generation,
            capacity: self.slots.len(),
            retired_in_use_slots: self.retired_in_use.len(),
            total_published: self.total_published,
            superseded_ready: self.superseded_ready,
            skipped_pool_exhausted: self.skipped_pool_exhausted,
            ..Default::default()
        };
        for slot in &self.slots {
            match slot.state {
                SlotState::Free => stats.free_slots += 1,
                SlotState::Copying { .. } => stats.copying_slots += 1,
                SlotState::Ready { .. } => stats.ready_slots += 1,
                SlotState::InUse { .. } => stats.in_use_slots += 1,
                SlotState::Released { .. } => stats.free_slots += 1,
            }
        }
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retire_active_frees_idle_slots_while_preserving_in_use_until_release() {
        let mut pool = SlotPool::new(1, vec![10u32, 20, 30]);
        let (gen1, idx0, seq0) = pool.begin_copy().expect("begin 0");
        pool.finish_copy(idx0, seq0).expect("finish 0");
        pool.acquire_slot(gen1, idx0).expect("acquire 0");

        let (_, idx1, seq1) = pool.begin_copy().expect("begin 1");
        pool.finish_copy(idx1, seq1).expect("finish 1");

        // Slot 0 is InUse, slot 1 is Ready, slot 2 is Free.
        let freed = pool.retire_active();
        assert_eq!(freed, vec![20, 30]);
        assert_eq!(pool.capacity(), 0);
        assert_eq!(pool.stats().retired_in_use_slots, 1);

        // Installing the replacement pool bumps the generation and leaves retired slot 0 alive.
        let extra = pool.reallocate(vec![40, 50]);
        assert!(extra.is_empty());
        assert_eq!(pool.generation(), 2);
        assert_eq!(pool.capacity(), 2);
        assert_eq!(pool.stats().retired_in_use_slots, 1);

        // Releasing the retired gen1 slot returns its resource for destruction.
        assert_eq!(pool.release(gen1, idx0).expect("release gen1"), Some(10));
        assert_eq!(pool.stats().retired_in_use_slots, 0);
    }

    #[test]
    fn release_before_reallocation_frees_retired_in_use_slot() {
        let mut pool = SlotPool::new(1, vec![10u32, 20]);
        let (gen1, idx0, seq0) = pool.begin_copy().expect("begin 0");
        pool.finish_copy(idx0, seq0).expect("finish 0");
        pool.acquire_slot(gen1, idx0).expect("acquire 0");

        // Resize retires idle slots without advancing generation yet.
        let freed = pool.retire_active();
        assert_eq!(freed, vec![20]);
        assert_eq!(pool.capacity(), 0);
        assert_eq!(pool.stats().retired_in_use_slots, 1);

        // Consumer release arrives BEFORE replacement pool allocation:
        // must immediately return the retired image rather than failing with InvalidSlot.
        assert_eq!(
            pool.release(gen1, idx0).expect("release before reallocate"),
            Some(10)
        );
        assert_eq!(pool.stats().retired_in_use_slots, 0);

        // Subsequent replacement pool allocation starts cleanly with zero stranded slots.
        let extra = pool.reallocate(vec![30, 40]);
        assert!(extra.is_empty());
        assert_eq!(pool.generation(), 2);
        assert_eq!(pool.stats().retired_in_use_slots, 0);
    }
}
