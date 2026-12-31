//! Point-in-time metric snapshots for export and comparison.

use serde::{Deserialize, Serialize};
use torvyn_types::{ComponentId, FlowId, StreamId};

use super::flow_metrics::FlowMetrics;
use super::histogram::HistogramSnapshot;

/// Snapshot of all flow-level metrics at a point in time.
///
/// All values are plain integers read from atomics. This struct is `Clone`,
/// `Serialize`, and safe to pass across async boundaries.
///
/// The latency figures are estimates from a fixed-bucket histogram, clamped
/// to the range of latencies actually observed. With nothing observed, every
/// latency figure is 0.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlowMetricsSnapshot {
    /// Flow identifier.
    pub flow_id: FlowId,
    /// Elements the flow's sources produced, each counted once however many
    /// stages it passed through.
    pub elements_total: u64,
    /// Elements the flow's sinks consumed: one per element per sink.
    ///
    /// Fewer than [`elements_total`](Self::elements_total) when a processor
    /// filtered elements out, a full queue [dropped](Self::elements_dropped)
    /// some, or the flow stopped with elements in flight; a multiple of it
    /// when a fan-out delivers each element to several sinks.
    /// It is also the number of samples the latency figures summarise.
    #[serde(default)]
    pub elements_delivered: u64,
    /// Total errors.
    pub errors_total: u64,
    /// Total copy operations.
    pub copies_total: u64,
    /// Total bytes copied.
    pub copy_bytes_total: u64,
    /// Latency p50 in nanoseconds.
    pub latency_p50_ns: u64,
    /// Latency p90 in nanoseconds.
    pub latency_p90_ns: u64,
    /// Latency p95 in nanoseconds.
    pub latency_p95_ns: u64,
    /// Latency p99 in nanoseconds.
    pub latency_p99_ns: u64,
    /// Latency p99.9 in nanoseconds.
    pub latency_p999_ns: u64,
    /// Minimum latency in nanoseconds.
    pub latency_min_ns: u64,
    /// Maximum latency in nanoseconds.
    pub latency_max_ns: u64,
    /// Mean latency in nanoseconds.
    pub latency_mean_ns: f64,
    /// Per-component snapshots.
    pub components: Vec<ComponentMetricsSnapshot>,
    /// Per-stream snapshots.
    pub streams: Vec<StreamMetricsSnapshot>,
    /// The end-to-end latency distribution the figures above summarise.
    ///
    /// Kept so [`delta`] can compute percentiles over a window rather than
    /// carrying the whole run's. Not serialised: a snapshot restored from JSON
    /// has an empty distribution, and its delta reports the end snapshot's
    /// latency figures as they are.
    #[serde(skip)]
    pub latency_histogram: HistogramSnapshot,
}

/// Snapshot of per-component metrics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ComponentMetricsSnapshot {
    /// Component instance identifier.
    pub component_id: ComponentId,
    /// Total invocations.
    pub invocations: u64,
    /// Total errors.
    pub errors: u64,
    /// Processing time p50 in nanoseconds.
    pub processing_time_p50_ns: u64,
    /// Processing time p95 in nanoseconds.
    pub processing_time_p95_ns: u64,
    /// Processing time p99 in nanoseconds.
    pub processing_time_p99_ns: u64,
    /// Mean processing time in nanoseconds.
    pub processing_time_mean_ns: f64,
    /// Total fuel consumed.
    pub fuel_consumed: u64,
    /// Current memory usage in bytes.
    pub memory_current: u64,
    /// Peak memory usage in bytes.
    pub memory_peak: u64,
    /// The processing-time distribution the percentiles above summarise.
    /// Not serialised; see [`FlowMetricsSnapshot::latency_histogram`].
    #[serde(skip)]
    pub processing_time_histogram: HistogramSnapshot,
}

/// Snapshot of per-stream metrics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamMetricsSnapshot {
    /// Stream connection identifier.
    pub stream_id: StreamId,
    /// Total elements queued on the stream.
    pub elements: u64,
    /// Elements the stream discarded because its queue was full, under a
    /// policy that drops. One dropped after waiting in the queue is also in
    /// [`elements`](Self::elements); one dropped on arrival is not.
    #[serde(default)]
    pub elements_dropped: u64,
    /// Current queue depth.
    pub queue_depth: u64,
    /// Peak queue depth.
    pub queue_depth_peak: u64,
    /// Total backpressure activation events.
    pub backpressure_events: u64,
    /// Cumulative backpressure duration in nanoseconds, over the episodes
    /// that had ended when the snapshot was taken.
    pub backpressure_duration_ns: u64,
}

impl FlowMetricsSnapshot {
    /// Elements the flow's streams discarded because their queues were full,
    /// over all of its streams: under a fan-out, one element dropped by two
    /// branches counts twice.
    ///
    /// # COLD PATH
    pub fn elements_dropped(&self) -> u64 {
        self.streams.iter().map(|s| s.elements_dropped).sum()
    }
}

/// Take a point-in-time snapshot from live flow metrics.
///
/// # COLD PATH — reads all atomic values and computes percentiles.
pub fn snapshot_flow(metrics: &FlowMetrics) -> FlowMetricsSnapshot {
    let components = metrics
        .components
        .iter()
        .map(|c| {
            component_snapshot(
                c.component_id,
                ComponentCounters {
                    invocations: c.invocations.read(),
                    errors: c.errors.read(),
                    fuel_consumed: c.fuel_consumed.read(),
                },
                c.memory_current.read(),
                c.memory_peak.read(),
                c.processing_time.snapshot(),
            )
        })
        .collect();

    let streams = metrics
        .streams
        .iter()
        .map(|s| StreamMetricsSnapshot {
            stream_id: s.stream_id,
            elements: s.elements.read(),
            elements_dropped: s.elements_dropped.read(),
            queue_depth: s.queue_depth.read(),
            queue_depth_peak: s.queue_depth_peak.read(),
            backpressure_events: s.backpressure_events.read(),
            backpressure_duration_ns: s.backpressure_duration_ns.read(),
        })
        .collect();

    flow_snapshot(
        metrics.flow_id,
        FlowCounters {
            elements_total: metrics.elements_total.read(),
            errors_total: metrics.errors_total.read(),
            copies_total: metrics.copies_total.read(),
            copy_bytes_total: metrics.copy_bytes_total.read(),
        },
        metrics.end_to_end_latency.snapshot(),
        components,
        streams,
    )
}

/// Compute the delta between two snapshots (end - start): what the flow did
/// in the window between them.
///
/// Counters — the flow's, each component's, and each stream's — are
/// subtracted. Latency and processing-time figures are computed from the
/// observations recorded in the window alone, so a benchmark's warmup does
/// not reach its percentiles; see [`HistogramSnapshot::since`] for how the
/// window's minimum and maximum are derived. What cannot be windowed is
/// carried from `end`: current queue depth and component memory are
/// point-in-time readings, and a stream's peak queue depth is a high-water
/// mark over the whole run.
///
/// Components and streams are matched by identifier; one absent from `start`
/// is taken in full from `end`. When `end` carries no distributions — it was
/// restored from JSON, which does not serialise them — its latency and
/// processing-time figures are reported as they are.
///
/// # COLD PATH — used by benchmark harness.
pub fn delta(start: &FlowMetricsSnapshot, end: &FlowMetricsSnapshot) -> FlowMetricsSnapshot {
    let components = end
        .components
        .iter()
        .map(|c| {
            let Some(before) = start
                .components
                .iter()
                .find(|s| s.component_id == c.component_id)
            else {
                return c.clone();
            };
            let counters = ComponentCounters {
                invocations: c.invocations.saturating_sub(before.invocations),
                errors: c.errors.saturating_sub(before.errors),
                fuel_consumed: c.fuel_consumed.saturating_sub(before.fuel_consumed),
            };
            if c.processing_time_histogram.counts.is_empty() {
                // No distribution to window: the percentiles stand as `end`
                // reported them.
                return ComponentMetricsSnapshot {
                    invocations: counters.invocations,
                    errors: counters.errors,
                    fuel_consumed: counters.fuel_consumed,
                    ..c.clone()
                };
            }
            component_snapshot(
                c.component_id,
                counters,
                c.memory_current,
                c.memory_peak,
                c.processing_time_histogram
                    .since(&before.processing_time_histogram),
            )
        })
        .collect();

    let streams = end
        .streams
        .iter()
        .map(|s| {
            let Some(before) = start.streams.iter().find(|b| b.stream_id == s.stream_id) else {
                return s.clone();
            };
            StreamMetricsSnapshot {
                stream_id: s.stream_id,
                elements: s.elements.saturating_sub(before.elements),
                elements_dropped: s.elements_dropped.saturating_sub(before.elements_dropped),
                queue_depth: s.queue_depth,
                queue_depth_peak: s.queue_depth_peak,
                backpressure_events: s
                    .backpressure_events
                    .saturating_sub(before.backpressure_events),
                backpressure_duration_ns: s
                    .backpressure_duration_ns
                    .saturating_sub(before.backpressure_duration_ns),
            }
        })
        .collect();

    let counters = FlowCounters {
        elements_total: end.elements_total.saturating_sub(start.elements_total),
        errors_total: end.errors_total.saturating_sub(start.errors_total),
        copies_total: end.copies_total.saturating_sub(start.copies_total),
        copy_bytes_total: end.copy_bytes_total.saturating_sub(start.copy_bytes_total),
    };

    if end.latency_histogram.counts.is_empty() {
        // No distribution to window: the latency figures stand as `end`
        // reported them.
        return FlowMetricsSnapshot {
            elements_total: counters.elements_total,
            elements_delivered: end
                .elements_delivered
                .saturating_sub(start.elements_delivered),
            errors_total: counters.errors_total,
            copies_total: counters.copies_total,
            copy_bytes_total: counters.copy_bytes_total,
            components,
            streams,
            ..end.clone()
        };
    }

    flow_snapshot(
        end.flow_id,
        counters,
        end.latency_histogram.since(&start.latency_histogram),
        components,
        streams,
    )
}

/// A flow's counters, gathered so [`flow_snapshot`] takes them as one.
struct FlowCounters {
    elements_total: u64,
    errors_total: u64,
    copies_total: u64,
    copy_bytes_total: u64,
}

/// A component's counters, gathered so [`component_snapshot`] takes them as
/// one.
struct ComponentCounters {
    invocations: u64,
    errors: u64,
    fuel_consumed: u64,
}

/// Summarise a flow's counters and latency distribution as a snapshot.
///
/// Deliveries are the latency samples: the reactor records one per element a
/// sink consumes, so the distribution's count is the delivery count.
fn flow_snapshot(
    flow_id: FlowId,
    counters: FlowCounters,
    latency: HistogramSnapshot,
    components: Vec<ComponentMetricsSnapshot>,
    streams: Vec<StreamMetricsSnapshot>,
) -> FlowMetricsSnapshot {
    let observed = latency.total_count > 0;
    FlowMetricsSnapshot {
        flow_id,
        elements_total: counters.elements_total,
        elements_delivered: latency.total_count,
        errors_total: counters.errors_total,
        copies_total: counters.copies_total,
        copy_bytes_total: counters.copy_bytes_total,
        latency_p50_ns: latency.percentile(50.0),
        latency_p90_ns: latency.percentile(90.0),
        latency_p95_ns: latency.percentile(95.0),
        latency_p99_ns: latency.percentile(99.0),
        latency_p999_ns: latency.percentile(99.9),
        // An empty histogram's minimum is `u64::MAX`, its "nothing yet"
        // sentinel; it is not a latency anything had.
        latency_min_ns: if observed { latency.min } else { 0 },
        latency_max_ns: if observed { latency.max } else { 0 },
        latency_mean_ns: latency.mean(),
        components,
        streams,
        latency_histogram: latency,
    }
}

/// Summarise a component's counters and processing-time distribution.
fn component_snapshot(
    component_id: ComponentId,
    counters: ComponentCounters,
    memory_current: u64,
    memory_peak: u64,
    processing_time: HistogramSnapshot,
) -> ComponentMetricsSnapshot {
    ComponentMetricsSnapshot {
        component_id,
        invocations: counters.invocations,
        errors: counters.errors,
        processing_time_p50_ns: processing_time.percentile(50.0),
        processing_time_p95_ns: processing_time.percentile(95.0),
        processing_time_p99_ns: processing_time.percentile(99.0),
        processing_time_mean_ns: processing_time.mean(),
        fuel_consumed: counters.fuel_consumed,
        memory_current,
        memory_peak,
        processing_time_histogram: processing_time,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::flow_metrics::FlowMetrics;

    #[test]
    fn test_snapshot_empty_flow() {
        let fm = FlowMetrics::new(
            FlowId::new(1),
            &[ComponentId::new(1)],
            &[StreamId::new(1)],
            0,
        );
        let snap = snapshot_flow(&fm);
        assert_eq!(snap.elements_total, 0);
        assert_eq!(snap.errors_total, 0);
        assert_eq!(snap.components.len(), 1);
        assert_eq!(snap.streams.len(), 1);
    }

    #[test]
    fn test_snapshot_with_data() {
        let fm = FlowMetrics::new(
            FlowId::new(1),
            &[ComponentId::new(1)],
            &[StreamId::new(1)],
            0,
        );
        fm.elements_total.increment(100);
        fm.errors_total.increment(3);
        fm.end_to_end_latency.record(5000);

        let snap = snapshot_flow(&fm);
        assert_eq!(snap.elements_total, 100);
        assert_eq!(snap.errors_total, 3);
        // The flow-level latency percentiles (including p90) reflect the
        // single recorded sample.
        assert!(snap.latency_p50_ns > 0);
        assert_eq!(snap.latency_p50_ns, snap.latency_p90_ns);
        assert_eq!(snap.latency_p90_ns, snap.latency_p95_ns);
    }

    #[test]
    fn test_delta_snapshot() {
        let fm = FlowMetrics::new(
            FlowId::new(1),
            &[ComponentId::new(1)],
            &[StreamId::new(1)],
            0,
        );
        fm.elements_total.increment(10);
        let start = snapshot_flow(&fm);

        fm.elements_total.increment(90);
        let end = snapshot_flow(&fm);

        let d = delta(&start, &end);
        assert_eq!(d.elements_total, 90);
    }

    fn two_stage_flow() -> FlowMetrics {
        FlowMetrics::new(
            FlowId::new(1),
            &[ComponentId::new(1), ComponentId::new(2)],
            &[StreamId::new(0)],
            0,
        )
    }

    #[test]
    fn test_snapshot_counts_deliveries_from_latency_samples() {
        let fm = two_stage_flow();
        fm.elements_total.increment(3);
        for latency in [1_000, 2_000] {
            fm.end_to_end_latency.record(latency);
        }
        let snap = snapshot_flow(&fm);
        assert_eq!(snap.elements_total, 3);
        assert_eq!(snap.elements_delivered, 2);
    }

    #[test]
    fn test_snapshot_of_a_flow_with_no_latency_reports_zero_not_a_sentinel() {
        // An empty histogram's minimum is `u64::MAX`. Exported as a latency it
        // claimed an element had taken 584 years.
        let snap = snapshot_flow(&two_stage_flow());
        assert_eq!(snap.latency_min_ns, 0);
        assert_eq!(snap.latency_max_ns, 0);
        assert_eq!(snap.latency_p999_ns, 0);
        assert_eq!(snap.latency_mean_ns, 0.0);
        assert_eq!(snap.elements_delivered, 0);
    }

    #[test]
    fn test_snapshot_percentiles_never_exceed_the_maximum() {
        let fm = two_stage_flow();
        // 101 ns sits at the bottom of the (100, 250] bucket; interpolation
        // alone reported p99.9 as 250 ns beside a maximum of 101 ns.
        for _ in 0..1_000 {
            fm.end_to_end_latency.record(101);
        }
        let snap = snapshot_flow(&fm);
        assert_eq!(snap.latency_max_ns, 101);
        assert_eq!(snap.latency_p999_ns, 101);
        assert_eq!(snap.latency_p50_ns, 101);
    }

    #[test]
    fn test_delta_windows_every_counter() {
        let fm = two_stage_flow();
        let component = fm.component(ComponentId::new(1)).unwrap();
        let stream = fm.stream(StreamId::new(0)).unwrap();

        // Warmup.
        fm.elements_total.increment(10);
        fm.errors_total.increment(1);
        fm.copies_total.increment(20);
        fm.copy_bytes_total.increment(2_000);
        fm.end_to_end_latency.record(5_000);
        component.invocations.increment(10);
        component.errors.increment(1);
        component.fuel_consumed.increment(100);
        stream.elements.increment(10);
        stream.elements_dropped.increment(7);
        stream.backpressure_activated(1_000);
        stream.backpressure_deactivated(1_500);
        let start = snapshot_flow(&fm);

        // The window.
        fm.elements_total.increment(4);
        fm.copies_total.increment(8);
        fm.copy_bytes_total.increment(800);
        for _ in 0..4 {
            fm.end_to_end_latency.record(5_000);
        }
        component.invocations.increment(4);
        component.fuel_consumed.increment(40);
        stream.elements.increment(4);
        stream.elements_dropped.increment(2);
        stream.backpressure_activated(2_000);
        stream.backpressure_deactivated(2_300);
        let end = snapshot_flow(&fm);

        let d = delta(&start, &end);
        assert_eq!(d.elements_total, 4);
        assert_eq!(d.elements_delivered, 4);
        assert_eq!(d.errors_total, 0);
        assert_eq!(d.copies_total, 8);
        assert_eq!(d.copy_bytes_total, 800);

        let c = &d.components[0];
        assert_eq!(c.component_id, ComponentId::new(1));
        assert_eq!(c.invocations, 4);
        assert_eq!(c.errors, 0);
        assert_eq!(c.fuel_consumed, 40);
        // The second component did nothing in either phase.
        assert_eq!(d.components[1].invocations, 0);

        let st = &d.streams[0];
        assert_eq!(st.elements, 4);
        assert_eq!(st.elements_dropped, 2);
        assert_eq!(st.backpressure_events, 1);
        assert_eq!(st.backpressure_duration_ns, 300);
    }

    #[test]
    fn test_delta_excludes_warmup_from_latency_percentiles() {
        let fm = two_stage_flow();
        let component = fm.component(ComponentId::new(1)).unwrap();

        // A slow warmup: a cold first pass.
        for _ in 0..1_000 {
            fm.end_to_end_latency.record(2_000_000);
            component.processing_time.record(1_000_000);
        }
        let start = snapshot_flow(&fm);

        // A fast steady state.
        for _ in 0..100 {
            fm.end_to_end_latency.record(3_000);
            component.processing_time.record(1_200);
        }
        let end = snapshot_flow(&fm);

        // Over the whole run the warmup dominates every percentile.
        assert!(end.latency_p50_ns >= 1_000_000);

        let d = delta(&start, &end);
        assert_eq!(d.elements_delivered, 100);
        for (name, value) in [
            ("p50", d.latency_p50_ns),
            ("p99", d.latency_p99_ns),
            ("p999", d.latency_p999_ns),
            ("max", d.latency_max_ns),
            ("min", d.latency_min_ns),
        ] {
            assert!(
                (2_500..=5_000).contains(&value),
                "window {name} = {value} ns, outside the window's only bucket"
            );
        }
        assert!((d.latency_mean_ns - 3_000.0).abs() < f64::EPSILON);

        let c = &d.components[0];
        assert!((1_000..=2_500).contains(&c.processing_time_p50_ns));
        assert!((1_000..=2_500).contains(&c.processing_time_p99_ns));
        assert!((c.processing_time_mean_ns - 1_200.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_delta_reports_an_exact_maximum_when_the_window_set_it() {
        let fm = two_stage_flow();
        fm.end_to_end_latency.record(1_000);
        let start = snapshot_flow(&fm);
        fm.end_to_end_latency.record(7_777);
        fm.end_to_end_latency.record(1_100);
        let d = delta(&start, &snapshot_flow(&fm));
        assert_eq!(d.latency_max_ns, 7_777);
        assert!(d.latency_p999_ns <= d.latency_max_ns);
    }

    #[test]
    fn test_delta_of_an_empty_window_reports_no_latency() {
        let fm = two_stage_flow();
        fm.elements_total.increment(5);
        fm.end_to_end_latency.record(9_000);
        let start = snapshot_flow(&fm);
        let d = delta(&start, &snapshot_flow(&fm));
        assert_eq!(d.elements_total, 0);
        assert_eq!(d.elements_delivered, 0);
        assert_eq!(d.latency_p50_ns, 0);
        assert_eq!(d.latency_max_ns, 0);
        assert_eq!(d.latency_min_ns, 0);
    }

    #[test]
    fn test_delta_carries_point_in_time_readings_from_end() {
        let fm = two_stage_flow();
        let stream = fm.stream(StreamId::new(0)).unwrap();
        stream.queue_depth_peak.update_max(40);
        let start = snapshot_flow(&fm);
        stream.queue_depth.set(3);
        stream.queue_depth_peak.update_max(12);
        let d = delta(&start, &snapshot_flow(&fm));
        // A high-water mark cannot be windowed: the run's peak is reported.
        assert_eq!(d.streams[0].queue_depth_peak, 40);
        assert_eq!(d.streams[0].queue_depth, 3);
    }

    #[test]
    fn test_delta_takes_a_component_or_stream_missing_from_start_in_full() {
        let fm = two_stage_flow();
        fm.component(ComponentId::new(2))
            .unwrap()
            .invocations
            .increment(6);
        fm.stream(StreamId::new(0)).unwrap().elements.increment(6);
        let end = snapshot_flow(&fm);
        let mut start = end.clone();
        start
            .components
            .retain(|c| c.component_id != ComponentId::new(2));
        start.streams.clear();

        let d = delta(&start, &end);
        assert_eq!(d.components[1].invocations, 6);
        assert_eq!(d.streams[0].elements, 6);
    }

    #[test]
    fn test_delta_of_snapshots_restored_from_json_keeps_end_latency() {
        // JSON does not carry the distributions, so there is nothing to
        // window: counters subtract and latency figures stand as reported.
        let fm = two_stage_flow();
        fm.elements_total.increment(2);
        fm.end_to_end_latency.record(4_000);
        fm.component(ComponentId::new(1))
            .unwrap()
            .processing_time
            .record(900);
        let start: FlowMetricsSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot_flow(&fm)).unwrap()).unwrap();
        fm.elements_total.increment(3);
        fm.end_to_end_latency.record(4_000);
        let live_end = snapshot_flow(&fm);
        let end: FlowMetricsSnapshot =
            serde_json::from_str(&serde_json::to_string(&live_end).unwrap()).unwrap();

        assert!(end.latency_histogram.counts.is_empty());
        assert_eq!(end.elements_delivered, 2);

        let d = delta(&start, &end);
        assert_eq!(d.elements_total, 3);
        assert_eq!(d.elements_delivered, 1);
        assert_eq!(d.latency_p50_ns, live_end.latency_p50_ns);
        assert_eq!(d.latency_max_ns, live_end.latency_max_ns);
        assert_eq!(
            d.components[0].processing_time_p50_ns,
            live_end.components[0].processing_time_p50_ns
        );
    }

    #[test]
    fn test_dropped_elements_are_kept_per_stream_and_totalled_for_the_flow() {
        let fm = FlowMetrics::new(
            FlowId::new(1),
            &[ComponentId::new(1)],
            &[StreamId::new(0), StreamId::new(1), StreamId::new(2)],
            0,
        );
        assert_eq!(snapshot_flow(&fm).elements_dropped(), 0);

        fm.stream(StreamId::new(0))
            .unwrap()
            .elements_dropped
            .increment(5);
        fm.stream(StreamId::new(2))
            .unwrap()
            .elements_dropped
            .increment(3);
        let snap = snapshot_flow(&fm);
        let per_stream: Vec<u64> = snap.streams.iter().map(|s| s.elements_dropped).collect();
        assert_eq!(per_stream, [5, 0, 3]);
        assert_eq!(snap.elements_dropped(), 8);
    }

    #[test]
    fn test_snapshot_exported_before_drops_were_counted_still_reads() {
        let mut json = serde_json::to_value(snapshot_flow(&two_stage_flow())).unwrap();
        assert_eq!(json["streams"][0]["elements_dropped"], 0);
        json["streams"][0]
            .as_object_mut()
            .unwrap()
            .remove("elements_dropped");
        let restored: FlowMetricsSnapshot = serde_json::from_value(json).unwrap();
        assert_eq!(restored.elements_dropped(), 0);
    }

    #[test]
    fn test_snapshot_json_omits_distributions_and_reads_without_deliveries() {
        let fm = two_stage_flow();
        fm.end_to_end_latency.record(1_000);
        let json = serde_json::to_value(snapshot_flow(&fm)).unwrap();
        assert_eq!(json["elements_delivered"], 1);
        assert!(json.get("latency_histogram").is_none());
        assert!(json["components"][0]
            .get("processing_time_histogram")
            .is_none());

        // A snapshot exported before deliveries were counted still reads.
        let mut older = json;
        older.as_object_mut().unwrap().remove("elements_delivered");
        let restored: FlowMetricsSnapshot = serde_json::from_value(older).unwrap();
        assert_eq!(restored.elements_delivered, 0);
    }
}
