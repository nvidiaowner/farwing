//! Lane selection and bounded reordering before sequential file writes.
use super::plan::MAX_FILES;
use crate::i18n::t;
use crate::transport::transfer::{CHUNK, Chunk, MAX_WINDOW, Window};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;

pub const DUAL_LANE_THRESHOLD: u64 = 10 * 1024 * 1024;

pub fn large(size: u64) -> bool {
    size > DUAL_LANE_THRESHOLD
}

/// Tie-breaker when both lanes have similar outstanding data.
#[derive(Clone, Copy, Debug, Eq, PartialEq, prost::Enumeration)]
pub enum Lane {
    DirectOnly = 0,
    PreferDirect = 1,
    PreferRelay = 2,
}

// SCTP releases buffered bytes on acknowledgement. Ignore sub-chunk
// differences so small control frames do not starve either lane.
pub fn prefer_relay(lane: Lane, direct: usize, relay: usize) -> bool {
    if direct.abs_diff(relay) < CHUNK {
        lane == Lane::PreferRelay
    } else {
        relay < direct
    }
}

pub struct Lanes {
    sequence: Option<u64>,
    next_relay: bool,
}

impl Lanes {
    pub fn new(dual: bool) -> Self {
        Self {
            sequence: dual.then_some(0),
            next_relay: false,
        }
    }

    pub fn route(&mut self, chunk: &mut Chunk, size: u64) -> Lane {
        let Some(sequence) = &mut self.sequence else {
            return Lane::DirectOnly;
        };
        *sequence += 1;
        chunk.sequence = *sequence;
        if !large(size) || chunk.data.is_empty() {
            self.next_relay &= !chunk.last;
            return Lane::DirectOnly;
        }
        let preferred = if self.next_relay {
            Lane::PreferRelay
        } else {
            Lane::PreferDirect
        };
        self.next_relay = !self.next_relay && !chunk.last;
        preferred
    }
}

/// Reorder before passing data to the existing sequential writer.
/// Bytes held here spend receive credit and release it only after writing.
#[derive(Default)]
pub struct ReceiveWindow {
    window: Window,
    next: Option<u64>,
    waiting: BTreeMap<u64, Chunk>,
}

impl ReceiveWindow {
    pub fn receive(
        &mut self,
        chunk: Chunk,
        mut deliver: impl FnMut(Chunk) -> Result<()>,
    ) -> Result<()> {
        // A legacy stream has no sequence numbers. A dual stream starts at
        // one, even if the first packet we see arrived over the faster lane.
        let next = self.next.get_or_insert(u64::from(chunk.sequence != 0));
        let out_of_order = chunk.sequence != *next;
        if out_of_order {
            ensure!(
                *next != 0
                    && chunk.sequence > *next
                    && self.waiting.len() < MAX_FILES + MAX_WINDOW as usize / CHUNK
                    && !self.waiting.contains_key(&chunk.sequence),
                "{}",
                t().session.transfer_not_contiguous,
            );
        }
        self.window
            .receive(self.window.received(), chunk.data.len())?;
        if out_of_order {
            self.waiting.insert(chunk.sequence, chunk);
        } else {
            deliver(chunk)?;
            if *next != 0 {
                *next += 1;
                while let Some(chunk) = self.waiting.remove(next) {
                    deliver(chunk)?;
                    *next += 1;
                }
            }
        }
        Ok(())
    }

    pub fn deliver(&mut self, len: usize) -> Option<u64> {
        self.window.deliver(len)
    }
}

/// The file data plane selected for an upload or download. Desktop is the
/// existing transport for small files and for peers without independent lanes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, prost::Enumeration)]
pub enum Paths {
    Desktop = 0,
    Direct = 1,
    Relay = 2,
    Both = 3,
}

impl Paths {
    pub fn available(direct: bool, relay: bool) -> Option<Self> {
        match (direct, relay) {
            (true, true) => Some(Self::Both),
            (true, false) => Some(Self::Direct),
            (false, true) => Some(Self::Relay),
            (false, false) => None,
        }
    }
}
