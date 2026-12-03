//! Bounded decoded pixels, including payloads retained by a downstream writer.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{VncError, VncEvent};

pub const DECODED_PIXEL_BUDGET: usize = 64 * 1024 * 1024;

/// Anonymous per-connection decoded-pixel accounting, not process RSS.
#[derive(Clone, Debug, Default)]
pub struct PixelBudgetMetrics(Arc<PixelCounters>);

#[derive(Debug, Default)]
struct PixelCounters {
    current: AtomicUsize,
    peak: AtomicUsize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelBudgetUsage {
    pub current_bytes: usize,
    pub peak_bytes: usize,
}

impl PixelBudgetMetrics {
    pub fn snapshot(&self) -> PixelBudgetUsage {
        PixelBudgetUsage {
            current_bytes: self.0.current.load(Ordering::Relaxed),
            peak_bytes: self.0.peak.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
struct PixelReservation {
    _permit: OwnedSemaphorePermit,
    bytes: usize,
    metrics: PixelBudgetMetrics,
}

impl Drop for PixelReservation {
    fn drop(&mut self) {
        self.metrics
            .0
            .current
            .fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Shared credit for one decoded rectangle. TRLE tiles share the same lease.
/// Keep it alive until every derived pixel packet has finished being consumed.
#[derive(Clone, Debug)]
pub struct PixelLease(Arc<PixelReservation>);

impl PixelLease {
    pub fn bytes(&self) -> usize {
        self.0.bytes
    }

    /// A read-only handle that does not retain pixel credit.
    pub fn metrics(&self) -> PixelBudgetMetrics {
        self.0.metrics.clone()
    }
}

/// An event whose pixel budget remains charged after leaving the decode queue.
/// Unlike `VncEvent`, this envelope deliberately cannot clone its pixel payload.
pub struct LeasedVncEvent {
    event: VncEvent,
    lease: Option<PixelLease>,
}

impl std::fmt::Debug for LeasedVncEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeasedVncEvent")
            .field("event", &std::mem::discriminant(&self.event))
            .field("pixel_bytes", &self.lease.as_ref().map(PixelLease::bytes))
            .finish()
    }
}

impl LeasedVncEvent {
    pub(crate) fn new(event: VncEvent, lease: Option<PixelLease>) -> Self {
        Self { event, lease }
    }

    pub fn event(&self) -> &VncEvent {
        &self.event
    }

    pub fn into_parts(self) -> (VncEvent, Option<PixelLease>) {
        (self.event, self.lease)
    }

    /// Legacy ownership: releases queue credit as the event is received.
    pub fn into_event(self) -> VncEvent {
        self.event
    }
}

impl From<VncEvent> for LeasedVncEvent {
    fn from(event: VncEvent) -> Self {
        Self::new(event, None)
    }
}

pub(crate) struct PixelBudget {
    semaphore: Arc<Semaphore>,
    metrics: PixelBudgetMetrics,
}

impl PixelBudget {
    pub(crate) fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(DECODED_PIXEL_BUDGET)),
            metrics: PixelBudgetMetrics::default(),
        }
    }

    pub(crate) async fn acquire(&self, bytes: usize) -> Result<Option<PixelLease>, VncError> {
        if bytes == 0 {
            return Ok(None);
        }
        // A legal rectangle larger than the ordinary budget acquires it all.
        // It is admitted only when empty and excludes all other decoded pixels;
        // the independently validated per-rectangle limit still applies.
        let permits = bytes.min(DECODED_PIXEL_BUDGET) as u32;
        let permit = self
            .semaphore
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|_| VncError::ClientNotRunning)?;
        let current = self.metrics.0.current.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.metrics.0.peak.fetch_max(current, Ordering::Relaxed);
        Ok(Some(PixelLease(Arc::new(PixelReservation {
            _permit: permit,
            bytes,
            metrics: self.metrics.clone(),
        }))))
    }
}

#[cfg(test)]
mod tests {
    use crate::event_memory::{PixelBudget, DECODED_PIXEL_BUDGET};

    #[tokio::test]
    async fn tiles_retain_rectangle_credit_until_the_last_owner_is_dropped() {
        let budget = PixelBudget::new();
        let lease = budget.acquire(DECODED_PIXEL_BUDGET).await.unwrap().unwrap();
        let metrics = lease.metrics();
        let tile = lease.clone();
        assert_eq!(metrics.snapshot().current_bytes, DECODED_PIXEL_BUDGET);
        drop(lease);
        assert_eq!(metrics.snapshot().current_bytes, DECODED_PIXEL_BUDGET);
        let next = budget.acquire(1);
        tokio::pin!(next);
        assert!(futures::poll!(next.as_mut()).is_pending());
        drop(tile);
        assert_eq!(metrics.snapshot().current_bytes, 0);
        assert_eq!(metrics.snapshot().peak_bytes, DECODED_PIXEL_BUDGET);
        assert_eq!(next.await.unwrap().unwrap().bytes(), 1);
    }

    #[tokio::test]
    async fn oversized_legal_rectangle_waits_for_empty_and_excludes_other_pixels() {
        let budget = PixelBudget::new();
        let first = budget.acquire(4).await.unwrap();
        let large = budget.acquire(2 * DECODED_PIXEL_BUDGET);
        tokio::pin!(large);
        assert!(futures::poll!(large.as_mut()).is_pending());
        drop(first);
        let large = large.await.unwrap();
        let next = budget.acquire(4);
        tokio::pin!(next);
        assert!(futures::poll!(next.as_mut()).is_pending());
        drop(large);
        assert!(next.await.unwrap().is_some());
    }

    #[tokio::test]
    async fn cancelled_budget_wait_does_not_consume_returned_credit() {
        let budget = PixelBudget::new();
        let first = budget.acquire(DECODED_PIXEL_BUDGET).await.unwrap();
        {
            let blocked = budget.acquire(100);
            tokio::pin!(blocked);
            assert!(futures::poll!(blocked.as_mut()).is_pending());
        }
        drop(first);
        assert!(budget
            .acquire(DECODED_PIXEL_BUDGET)
            .await
            .unwrap()
            .is_some());
    }
}
