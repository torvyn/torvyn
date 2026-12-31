//! Stream state and element reference types.
//!
//! A stream is the runtime connection between two components in a pipeline.
//! Each stream owns a [`BoundedQueue`] and tracks backpressure, demand,
//! and metrics.

use std::time::Instant;

use torvyn_types::{BackpressurePolicy, BufferHandle, ComponentId, ElementMeta, FlowId, StreamId};

use crate::backpressure::BackpressureState;
use crate::metrics::StreamMetrics;
use crate::queue::BoundedQueue;

// ---------------------------------------------------------------------------
// StreamElementRef
// ---------------------------------------------------------------------------

/// Reference to a stream element in the queue.
///
/// Does NOT own the underlying buffer — just references it via `BufferHandle`.
/// Per C04-1: uses `BufferHandle` (not `ResourceHandle`).
///
/// # HOT PATH — created per element, stored in the queue.
///
/// # Invariants
/// - `buffer_handle` refers to a valid buffer in the resource manager.
/// - `meta.sequence` is monotonically increasing within a stream.
#[derive(Clone, Debug)]
pub struct StreamElementRef {
    /// Sequence number within this stream (monotonically increasing).
    pub sequence: u64,
    /// Sequence number this element was given when it entered the pipeline at
    /// the source.
    ///
    /// `sequence` is reassigned at every emit site, so a single logical
    /// element carries a different `sequence` on each stream it crosses. This
    /// field is assigned once, at the source, and carried forward unchanged —
    /// it is what makes an element identifiable end to end, which per-element
    /// tracing needs in order to group a source's, a processor's, and a
    /// sink's work into one element's journey.
    ///
    /// At the source, `origin_sequence == sequence`.
    pub origin_sequence: u64,
    /// Handle to the payload buffer (managed by Resource Manager).
    /// Per C04-1: `BufferHandle` from `torvyn-types`.
    pub buffer_handle: BufferHandle,
    /// Element metadata (sequence, timestamp, content type).
    pub meta: ElementMeta,
    /// Timestamp when this element entered the queue.
    /// Per DI-12: `Instant::now()` cost is ~20-30ns, within budget.
    pub enqueued_at: Instant,
}

// ---------------------------------------------------------------------------
// StreamState
// ---------------------------------------------------------------------------

/// Runtime state of a stream connecting two components.
///
/// Owned exclusively by the flow driver task — no shared-memory
/// synchronization required.
///
/// # Invariants
/// - `queue.capacity()` equals the configured capacity.
/// - `demand >= 0` at all times.
/// - `producer_complete` is set at most once (monotonic).
pub struct StreamState {
    /// Unique stream identifier.
    pub id: StreamId,
    /// The flow this stream belongs to.
    pub flow_id: FlowId,
    /// Upstream component (producer).
    pub producer: ComponentId,
    /// Downstream component (consumer).
    pub consumer: ComponentId,
    /// Bounded ring buffer holding pending stream elements.
    pub queue: BoundedQueue<StreamElementRef>,
    /// Backpressure policy for this stream.
    pub backpressure_policy: BackpressurePolicy,
    /// Current backpressure state.
    pub backpressure: BackpressureState,
    /// Low watermark ratio (fraction of capacity for backpressure deactivation).
    pub low_watermark_ratio: f64,
    /// Demand credits: how many more elements the consumer is willing to accept.
    pub demand: u64,
    /// Whether the producer has signaled completion (no more elements).
    pub producer_complete: bool,
    /// Whether the consumer has been notified of completion.
    pub consumer_notified_complete: bool,
    /// Next sequence number to assign.
    pub next_sequence: u64,
    /// Cumulative metrics for this stream.
    pub metrics: StreamMetrics,
}

impl StreamState {
    /// Create a new `StreamState` from configuration.
    ///
    /// The initial demand is set to the queue capacity (per Doc 04 §4.2).
    ///
    /// # Panics
    /// As [`BoundedQueue::new`] does, if `capacity` is zero or more than there
    /// is memory for.
    ///
    /// # COLD PATH — called once per stream during flow setup.
    pub fn new(
        id: StreamId,
        flow_id: FlowId,
        producer: ComponentId,
        consumer: ComponentId,
        capacity: usize,
        backpressure_policy: BackpressurePolicy,
        low_watermark_ratio: f64,
    ) -> Self {
        Self::with_queue(
            id,
            flow_id,
            producer,
            consumer,
            BoundedQueue::new(capacity),
            backpressure_policy,
            low_watermark_ratio,
        )
    }

    /// Create a new `StreamState` around a queue that has been allocated.
    ///
    /// The initial demand is set to its capacity (per Doc 04 §4.2).
    ///
    /// # COLD PATH — called once per stream during flow setup.
    pub fn with_queue(
        id: StreamId,
        flow_id: FlowId,
        producer: ComponentId,
        consumer: ComponentId,
        queue: BoundedQueue<StreamElementRef>,
        backpressure_policy: BackpressurePolicy,
        low_watermark_ratio: f64,
    ) -> Self {
        // The initial demand grant.
        let demand = queue.capacity() as u64;
        Self {
            id,
            flow_id,
            producer,
            consumer,
            queue,
            backpressure_policy,
            backpressure: BackpressureState::Normal,
            low_watermark_ratio,
            demand,
            producer_complete: false,
            consumer_notified_complete: false,
            next_sequence: 0,
            metrics: StreamMetrics::new(),
        }
    }

    /// Returns `true` if this stream does not hold its producer back.
    ///
    /// Under [`BackpressurePolicy::BlockProducer`] that takes demand and room
    /// in the queue. Under any other policy the stream never holds its
    /// producer back: its queue being full is dealt with when an element is
    /// delivered to it, by discarding one or failing the flow.
    ///
    /// # HOT PATH
    #[inline]
    pub fn producer_can_produce(&self) -> bool {
        !self.producer_complete
            && (!self.backpressure_policy.blocks_producer()
                || (self.demand > 0 && !self.queue.is_full() && !self.backpressure.is_active()))
    }

    /// Returns `true` if this stream would discard an element delivered to it
    /// now: its queue is full, and its policy is to drop the newest.
    ///
    /// # HOT PATH
    #[inline]
    pub fn discards_arrivals(&self) -> bool {
        self.queue.is_full() && self.backpressure_policy == BackpressurePolicy::DropNewest
    }

    /// Returns `true` if the consumer has elements to consume.
    ///
    /// # HOT PATH
    #[inline]
    pub fn consumer_has_input(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Returns the low watermark depth (the queue depth at which
    /// backpressure is deactivated).
    ///
    /// # HOT PATH
    #[inline]
    pub fn low_watermark_depth(&self) -> usize {
        (self.queue.capacity() as f64 * self.low_watermark_ratio) as usize
    }

    /// Returns `true` if the stream is complete (producer done + queue drained).
    ///
    /// # WARM PATH
    #[inline]
    pub fn is_complete(&self) -> bool {
        self.producer_complete && self.queue.is_empty()
    }
}

impl std::fmt::Debug for StreamState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamState")
            .field("id", &self.id)
            .field("producer", &self.producer)
            .field("consumer", &self.consumer)
            .field("queue_len", &self.queue.len())
            .field("queue_cap", &self.queue.capacity())
            .field("demand", &self.demand)
            .field("backpressure", &self.backpressure)
            .field("producer_complete", &self.producer_complete)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_stream(capacity: usize) -> StreamState {
        StreamState::new(
            StreamId::new(1),
            FlowId::new(1),
            ComponentId::new(10),
            ComponentId::new(20),
            capacity,
            BackpressurePolicy::BlockProducer,
            0.5,
        )
    }

    #[test]
    fn test_stream_state_initial_demand() {
        let s = make_stream(64);
        assert_eq!(s.demand, 64);
    }

    #[test]
    fn test_stream_state_producer_can_produce_initial() {
        let s = make_stream(64);
        assert!(s.producer_can_produce());
    }

    #[test]
    fn test_stream_state_producer_cannot_produce_when_complete() {
        let mut s = make_stream(64);
        s.producer_complete = true;
        assert!(!s.producer_can_produce());
    }

    #[test]
    fn test_stream_state_producer_cannot_produce_when_no_demand() {
        let mut s = make_stream(64);
        s.demand = 0;
        assert!(!s.producer_can_produce());
    }

    fn full_stream(policy: BackpressurePolicy) -> StreamState {
        let mut s = make_stream(2);
        s.backpressure_policy = policy;
        for sequence in 0..2 {
            let pushed = s.queue.push(StreamElementRef {
                sequence,
                origin_sequence: sequence,
                buffer_handle: BufferHandle::new(torvyn_types::ResourceId::new(0, 0)),
                meta: ElementMeta::new(sequence, 0, String::new()),
                enqueued_at: Instant::now(),
            });
            assert!(matches!(pushed, crate::queue::PushResult::Ok));
        }
        s.demand = 0;
        s
    }

    /// Being full, being out of demand, and being under backpressure each
    /// hold a producer back, but only from a stream whose policy is to block.
    #[test]
    fn test_only_a_blocking_stream_holds_its_producer_back() {
        for policy in BackpressurePolicy::ALL {
            let blocks = policy == BackpressurePolicy::BlockProducer;
            assert_eq!(
                full_stream(policy).producer_can_produce(),
                !blocks,
                "{policy:?}"
            );

            let mut active = make_stream(2);
            active.backpressure_policy = policy;
            assert!(active.producer_can_produce(), "{policy:?}");
            assert!(active.backpressure.try_activate());
            assert_eq!(active.producer_can_produce(), !blocks, "{policy:?}");

            // A producer that has finished produces nothing, for any policy.
            let mut finished = make_stream(2);
            finished.backpressure_policy = policy;
            finished.producer_complete = true;
            assert!(!finished.producer_can_produce(), "{policy:?}");
        }
    }

    #[test]
    fn test_only_a_full_stream_that_drops_the_newest_discards_arrivals() {
        for policy in BackpressurePolicy::ALL {
            let mut s = full_stream(policy);
            assert_eq!(
                s.discards_arrivals(),
                policy == BackpressurePolicy::DropNewest,
                "{policy:?}"
            );
            assert!(s.queue.pop().is_some());
            assert!(!s.discards_arrivals(), "{policy:?} with room");
        }
    }

    #[test]
    fn test_stream_state_consumer_has_input_empty() {
        let s = make_stream(64);
        assert!(!s.consumer_has_input());
    }

    #[test]
    fn test_stream_state_low_watermark_depth() {
        let s = make_stream(64);
        assert_eq!(s.low_watermark_depth(), 32); // 64 * 0.5
    }

    #[test]
    fn test_stream_state_is_complete() {
        let mut s = make_stream(64);
        assert!(!s.is_complete());
        s.producer_complete = true;
        assert!(s.is_complete()); // queue is empty
    }
}
