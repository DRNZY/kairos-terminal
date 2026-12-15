use std::collections::VecDeque;
use tracing::{info, warn};
use super::types::MarketEvent;

#[derive(Debug, PartialEq, Eq)]
pub enum SyncState {
    AwaitingSnapshot,
    Synchronized,
}

pub struct OrderBookSequencer {
    state: SyncState,
    last_processed_u: u64,
    buffered_deltas: VecDeque<MarketEvent>,
}

impl Default for OrderBookSequencer {
    fn default() -> Self {
        Self {
            state: SyncState::AwaitingSnapshot,
            last_processed_u: 0,
            buffered_deltas: VecDeque::with_capacity(512),
        }
    }
}

impl OrderBookSequencer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.state = SyncState::AwaitingSnapshot;
        self.last_processed_u = 0;
        self.buffered_deltas.clear();
    }

    pub fn is_synchronized(&self) -> bool {
        self.state == SyncState::Synchronized
    }

    /// Buffer an incoming depth delta while awaiting snapshot.
    pub fn buffer_delta(&mut self, event: MarketEvent) {
        self.buffered_deltas.push_back(event);
        if self.buffered_deltas.len() > 1000 {
            self.buffered_deltas.pop_front();
        }
    }

    /// Apply an incoming snapshot and drain matching buffered deltas.
    /// Returns the verified deltas ready to apply in order.
    pub fn apply_snapshot(&mut self, snapshot_last_u: u64) -> Vec<MarketEvent> {
        info!("Sequencer: applying snapshot with lastUpdateId: {}", snapshot_last_u);
        self.last_processed_u = snapshot_last_u;
        self.state = SyncState::Synchronized;

        let mut ready = Vec::new();
        let mut initial_found = false;

        while let Some(event) = self.buffered_deltas.pop_front() {
            if let MarketEvent::DepthDelta { first_update_id, final_update_id, .. } = &event {
                // Drop if entirely before snapshot
                if *final_update_id <= snapshot_last_u {
                    continue;
                }

                // Check for initial bridging event:
                // U <= lastUpdateId + 1 AND u >= lastUpdateId + 1
                if !initial_found {
                    if *first_update_id <= snapshot_last_u + 1 && *final_update_id >= snapshot_last_u + 1 {
                        initial_found = true;
                        self.last_processed_u = *final_update_id;
                        ready.push(event);
                    }
                } else {
                    // Subsequent continuous events
                    if *first_update_id <= self.last_processed_u + 1 && *final_update_id >= self.last_processed_u + 1 {
                        self.last_processed_u = *final_update_id;
                        ready.push(event);
                    } else if *first_update_id > self.last_processed_u + 1 {
                        warn!(
                            "Sequencer gap detected in buffer: U={} > prev_u={}+1",
                            first_update_id, self.last_processed_u
                        );
                        self.reset();
                        return Vec::new();
                    }
                }
            }
        }

        ready
    }

    /// Validate a live incoming delta against current sequence state.
    /// Returns Some(event) if valid and in sequence, None if skipped or out of sequence.
    pub fn validate_live_delta(&mut self, event: MarketEvent) -> Option<MarketEvent> {
        if self.state != SyncState::Synchronized {
            self.buffer_delta(event);
            return None;
        }

        if let MarketEvent::DepthDelta { first_update_id, final_update_id, .. } = &event {
            // Drop outdated
            if *final_update_id <= self.last_processed_u {
                return None;
            }

            // Check continuity
            if *first_update_id <= self.last_processed_u + 1 && *final_update_id >= self.last_processed_u + 1 {
                self.last_processed_u = *final_update_id;
                Some(event)
            } else if *first_update_id > self.last_processed_u + 1 {
                warn!(
                    "Sequencer gap in live stream: U={} > expected {}",
                    first_update_id, self.last_processed_u + 1
                );
                self.reset();
                None
            } else {
                // Old overlap
                None
            }
        } else {
            Some(event)
        }
    }
}
