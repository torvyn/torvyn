//! Scheduling policies for intra-flow stage ordering.
//!
//! Per Doc 04 §3: the scheduler determines which component runs next
//! within a flow. The default [`DemandDrivenPolicy`] is consumer-first.
//!
//! # Multi-branch topologies
//! A flow is a DAG, so a stage may feed several streams (fan-out) or read
//! from several (fan-in):
//!
//! - **Fan-out.** A stage's output is delivered to every stream it feeds, so
//!   it may run only when none of those streams holds it back. This is Doc 04
//!   §4.3's `MinAcrossAll` demand: the producer runs at the pace of its
//!   slowest branch, and no branch's queue is ever overrun. Only a stream that
//!   blocks its producer can hold it back; one whose policy is to drop, or to
//!   fail the flow, deals with a full queue when an element arrives.
//! - **Fan-in.** A stage reading several streams takes from them in rotation,
//!   and sources competing for the same scheduling slot are pulled in
//!   rotation too. Without rotation the first ready input would always win,
//!   and an input whose producer never runs dry would starve the others
//!   indefinitely.

use torvyn_types::{ComponentId, ComponentRole, StreamId};

use crate::stream::StreamState;
use crate::topology::FlowTopology;

// ---------------------------------------------------------------------------
// StageExecution
// ---------------------------------------------------------------------------

/// What the scheduler tells the flow driver to do.
///
/// # HOT PATH — returned per scheduling decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageExecution {
    /// The component to invoke.
    pub component_id: ComponentId,
    /// The stage index in the topology.
    pub stage_index: usize,
    /// What action to perform.
    pub action: StageAction,
}

/// The specific action the flow driver should take.
///
/// # HOT PATH
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageAction {
    /// Call the source's `pull()` function.
    PullFromSource,
    /// Call the processor's `process()` with the element from the given input stream.
    ProcessElement {
        /// The stream to read input from.
        input_stream: StreamId,
    },
    /// Call the sink's `push()` with the element from the given input stream.
    PushToSink {
        /// The stream to read input from.
        input_stream: StreamId,
    },
}

// ---------------------------------------------------------------------------
// SchedulingPolicy trait
// ---------------------------------------------------------------------------

/// Trait for intra-flow scheduling policies.
///
/// Given the current stream states and topology, select the next stage
/// to execute or return `None` if no stage is ready.
///
/// Selection takes `&mut self` because a fair policy remembers what it chose
/// last: rotating among a stage's inputs, or among competing sources, needs
/// a cursor that advances with each decision. The policy is owned by the
/// single task driving its flow, so this costs no synchronisation.
///
/// # HOT PATH — called per scheduling cycle.
pub trait SchedulingPolicy: Send + Sync {
    /// Select the next stage to execute.
    ///
    /// Returns `None` if no stage is currently ready (all queues empty
    /// and/or all stages are backpressured).
    fn next_ready_stage(
        &mut self,
        topology: &FlowTopology,
        streams: &[StreamState],
        stream_index: &StreamIndex,
    ) -> Option<StageExecution>;
}

/// Index mapping stages to their input/output streams for O(1) lookup.
///
/// Built once during flow setup. Used by scheduling policies.
///
/// # COLD PATH to build, HOT PATH to query.
#[derive(Clone, Debug)]
pub struct StreamIndex {
    /// For each stage index, the list of input stream indices in `streams`.
    pub inputs: Vec<Vec<usize>>,
    /// For each stage index, the list of output stream indices in `streams`.
    pub outputs: Vec<Vec<usize>>,
    /// For each stream index, the stage that produces into it.
    ///
    /// The inverse of `outputs`. A backpressure transition is a fact about a
    /// stream, and the component that needs to hear about it is the one
    /// feeding that stream — so the driver has to get from a stream back to
    /// its producer, which `inputs` and `outputs` alone cannot do.
    pub producers: Vec<usize>,
}

impl StreamIndex {
    /// Build a stream index from the topology and stream list.
    ///
    /// # COLD PATH — called once during flow setup.
    pub fn build(topology: &FlowTopology, _streams: &[StreamState]) -> Self {
        let n = topology.stages.len();
        let mut inputs = vec![Vec::new(); n];
        let mut outputs = vec![Vec::new(); n];
        let mut producers = vec![0usize; topology.connections.len()];

        for (stream_idx, conn) in topology.connections.iter().enumerate() {
            outputs[conn.from_stage].push(stream_idx);
            inputs[conn.to_stage].push(stream_idx);
            producers[stream_idx] = conn.from_stage;
        }

        Self {
            inputs,
            outputs,
            producers,
        }
    }
}

// ---------------------------------------------------------------------------
// DemandDrivenPolicy
// ---------------------------------------------------------------------------

/// Default consumer-first scheduling policy.
///
/// Per Doc 04 §3.2: walks from sinks upstream. Executes the deepest
/// consumer that has input, or a source whose output has room.
/// This naturally drains queues and prevents unnecessary buffering.
///
/// # Readiness
/// - A **sink** is ready when any of its input streams holds an element.
/// - A **processor** (and a filter or router, which the driver executes the
///   same way) is ready when any input holds an element *and every* output
///   stream can accept one — its output is delivered to all of them.
/// - A **source** is ready when every output stream can accept an element.
///
/// A stage that feeds no stream is never ready: there would be nowhere to
/// put what it produced. Topology validation rejects such stages, so this is
/// a guard, not a code path.
///
/// A stage the driver has [paused](Self::pause) is never ready either, until
/// it is [resumed](Self::resume). The flow driver pauses a sink that answered
/// a push with `pause`; elements bound for it wait in its input queue, and
/// once that queue fills, the usual backpressure holds back its producer.
///
/// # Fairness
/// A stage with several ready inputs takes them in rotation, and when more
/// than one source is ready they are pulled in rotation, so no branch of a
/// fan-in waits on another for longer than one element per competitor.
///
/// # Cost
/// The consumer-first stage order is computed once, by [`Self::new`]. The
/// per-decision walk allocates nothing.
#[derive(Clone, Debug)]
pub struct DemandDrivenPolicy {
    /// Every non-source stage, deepest first (reverse topological order).
    consumers: Vec<usize>,
    /// Every source stage, in topological order.
    sources: Vec<usize>,
    /// For each stage, the position in its input list at which the next scan
    /// starts. Advanced past whichever input the stage last consumed.
    next_input: Vec<usize>,
    /// The position in `sources` at which the next scan starts.
    next_source: usize,
    /// For each stage, whether it is paused and so not to be scheduled.
    paused: Vec<bool>,
}

impl DemandDrivenPolicy {
    /// Build the policy for `topology`.
    ///
    /// # Preconditions
    /// `topology` has passed [`FlowTopology::validate`], and every later call
    /// to [`SchedulingPolicy::next_ready_stage`] passes this same topology.
    ///
    /// # COLD PATH — called once per flow.
    pub fn new(topology: &FlowTopology) -> Self {
        let order = topology.topological_order();
        let is_source = |&stage: &usize| topology.stages[stage].role == ComponentRole::Source;

        Self {
            consumers: order
                .iter()
                .rev()
                .copied()
                .filter(|s| !is_source(s))
                .collect(),
            sources: order.iter().copied().filter(is_source).collect(),
            next_input: vec![0; topology.stages.len()],
            next_source: 0,
            paused: vec![false; topology.stages.len()],
        }
    }

    /// Stop scheduling the stage at index `stage` until it is resumed.
    ///
    /// Pausing a paused stage changes nothing.
    ///
    /// # Panics
    /// If `stage` is not a stage of the topology the policy was built for.
    ///
    /// # WARM PATH — called once per pause.
    pub fn pause(&mut self, stage: usize) {
        self.paused[stage] = true;
    }

    /// Schedule the stage at index `stage` again once it is ready.
    ///
    /// Resuming a stage that is not paused changes nothing.
    ///
    /// # Panics
    /// If `stage` is not a stage of the topology the policy was built for.
    ///
    /// # WARM PATH — called once per pause.
    pub fn resume(&mut self, stage: usize) {
        self.paused[stage] = false;
    }

    /// Whether the stage at index `stage` is paused.
    ///
    /// # Panics
    /// If `stage` is not a stage of the topology the policy was built for.
    pub fn is_paused(&self, stage: usize) -> bool {
        self.paused[stage]
    }

    /// Whether a stage feeding `outputs` may emit an element now: whether it
    /// has any, and none of them holds it back.
    ///
    /// # HOT PATH
    #[inline]
    fn outputs_can_accept(outputs: &[usize], streams: &[StreamState]) -> bool {
        !outputs.is_empty() && outputs.iter().all(|&si| streams[si].producer_can_produce())
    }

    /// The input `stage` should consume next, if any holds an element.
    ///
    /// Scans `inputs` starting where the previous choice left off, and moves
    /// the cursor past whatever it returns.
    ///
    /// # HOT PATH
    #[inline]
    fn take_input(
        &mut self,
        stage: usize,
        inputs: &[usize],
        streams: &[StreamState],
    ) -> Option<usize> {
        let count = inputs.len();
        let start = self.next_input[stage];
        (0..count)
            .map(|offset| (start + offset) % count)
            .find(|&position| streams[inputs[position]].consumer_has_input())
            .map(|position| {
                self.next_input[stage] = (position + 1) % count;
                inputs[position]
            })
    }
}

impl SchedulingPolicy for DemandDrivenPolicy {
    /// # HOT PATH — called per scheduling decision.
    ///
    /// Algorithm:
    /// 1. Walk the non-source stages deepest first, and return the first
    ///    that is not paused, has input and, if it emits, room in every
    ///    output.
    /// 2. Otherwise, starting after the source chosen last, return the
    ///    first source that is not paused and has room in every output.
    fn next_ready_stage(
        &mut self,
        topology: &FlowTopology,
        streams: &[StreamState],
        stream_index: &StreamIndex,
    ) -> Option<StageExecution> {
        debug_assert_eq!(
            self.next_input.len(),
            topology.stages.len(),
            "DemandDrivenPolicy was built for a different topology"
        );

        // 1. Consumers, deepest first.
        for position in 0..self.consumers.len() {
            let stage_idx = self.consumers[position];
            if self.paused[stage_idx] {
                continue;
            }
            let stage = &topology.stages[stage_idx];
            let emits = stage.role != ComponentRole::Sink;

            if emits && !Self::outputs_can_accept(&stream_index.outputs[stage_idx], streams) {
                continue;
            }

            if let Some(si) = self.take_input(stage_idx, &stream_index.inputs[stage_idx], streams) {
                let input_stream = streams[si].id;
                return Some(StageExecution {
                    component_id: stage.component_id,
                    stage_index: stage_idx,
                    action: if emits {
                        StageAction::ProcessElement { input_stream }
                    } else {
                        StageAction::PushToSink { input_stream }
                    },
                });
            }
        }

        // 2. Sources, in rotation.
        let count = self.sources.len();
        for offset in 0..count {
            let position = (self.next_source + offset) % count;
            let stage_idx = self.sources[position];
            if !self.paused[stage_idx]
                && Self::outputs_can_accept(&stream_index.outputs[stage_idx], streams)
            {
                self.next_source = (position + 1) % count;
                return Some(StageExecution {
                    component_id: topology.stages[stage_idx].component_id,
                    stage_index: stage_idx,
                    action: StageAction::PullFromSource,
                });
            }
        }

        None // No stage is ready
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StreamConfig;
    use crate::topology::{StageDefinition, StreamConnection};
    use torvyn_types::{BackpressurePolicy, ComponentRole};

    fn source(id: u64) -> StageDefinition {
        StageDefinition {
            component_id: ComponentId::new(id),
            role: ComponentRole::Source,
            fuel_budget: None,
            config: String::new(),
        }
    }

    fn processor(id: u64) -> StageDefinition {
        StageDefinition {
            component_id: ComponentId::new(id),
            role: ComponentRole::Processor,
            fuel_budget: None,
            config: String::new(),
        }
    }

    fn sink(id: u64) -> StageDefinition {
        StageDefinition {
            component_id: ComponentId::new(id),
            role: ComponentRole::Sink,
            fuel_budget: None,
            config: String::new(),
        }
    }

    fn make_streams_for_linear(topology: &FlowTopology) -> Vec<StreamState> {
        topology
            .connections
            .iter()
            .enumerate()
            .map(|(idx, conn)| {
                StreamState::new(
                    StreamId::new(idx as u64),
                    torvyn_types::FlowId::new(1),
                    topology.stages[conn.from_stage].component_id,
                    topology.stages[conn.to_stage].component_id,
                    64,
                    BackpressurePolicy::BlockProducer,
                    0.5,
                )
            })
            .collect()
    }

    #[test]
    fn test_demand_driven_selects_source_when_queues_empty() {
        let topo = FlowTopology {
            stages: vec![source(1), sink(2)],
            connections: vec![StreamConnection {
                from_stage: 0,
                to_stage: 1,
                config: StreamConfig::default(),
            }],
        };
        let streams = make_streams_for_linear(&topo);
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        let result = policy.next_ready_stage(&topo, &streams, &index);
        assert!(result.is_some());
        let exec = result.unwrap();
        assert_eq!(exec.component_id, ComponentId::new(1));
        assert!(matches!(exec.action, StageAction::PullFromSource));
    }

    #[test]
    fn test_demand_driven_prefers_consumer_over_source() {
        let topo = FlowTopology {
            stages: vec![source(1), sink(2)],
            connections: vec![StreamConnection {
                from_stage: 0,
                to_stage: 1,
                config: StreamConfig::default(),
            }],
        };
        let mut streams = make_streams_for_linear(&topo);
        // Put an element in the queue so the sink can consume.
        let elem = crate::stream::StreamElementRef {
            sequence: 0,
            origin_sequence: 0,
            buffer_handle: torvyn_types::BufferHandle::new(torvyn_types::ResourceId::new(0, 0)),
            meta: torvyn_types::ElementMeta::new(0, 0, String::new()),
            enqueued_at: std::time::Instant::now(),
        };
        streams[0].queue.push(elem);

        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        let result = policy.next_ready_stage(&topo, &streams, &index);
        assert!(result.is_some());
        let exec = result.unwrap();
        // Should prefer the sink (consumer) over the source.
        assert_eq!(exec.component_id, ComponentId::new(2));
        assert!(matches!(exec.action, StageAction::PushToSink { .. }));
    }

    #[test]
    fn test_demand_driven_returns_none_when_backpressured() {
        let topo = FlowTopology {
            stages: vec![source(1), sink(2)],
            connections: vec![StreamConnection {
                from_stage: 0,
                to_stage: 1,
                config: StreamConfig::default(),
            }],
        };
        let mut streams = make_streams_for_linear(&topo);
        // Fill the queue completely and activate backpressure.
        for i in 0..64 {
            let elem = crate::stream::StreamElementRef {
                sequence: i,
                origin_sequence: i,
                buffer_handle: torvyn_types::BufferHandle::new(torvyn_types::ResourceId::new(
                    i as u32, 0,
                )),
                meta: torvyn_types::ElementMeta::new(i, 0, String::new()),
                enqueued_at: std::time::Instant::now(),
            };
            streams[0].queue.push(elem);
        }
        streams[0].demand = 0; // No more demand

        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        // Sink has input, so it should be selected.
        let result = policy.next_ready_stage(&topo, &streams, &index);
        assert!(result.is_some());
        assert!(matches!(
            result.unwrap().action,
            StageAction::PushToSink { .. }
        ));
    }

    #[test]
    fn test_fifo_round_robin_three_stage() {
        let topo = FlowTopology {
            stages: vec![source(1), processor(2), sink(3)],
            connections: vec![
                StreamConnection {
                    from_stage: 0,
                    to_stage: 1,
                    config: StreamConfig::default(),
                },
                StreamConnection {
                    from_stage: 1,
                    to_stage: 2,
                    config: StreamConfig::default(),
                },
            ],
        };
        let streams = make_streams_for_linear(&topo);
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        // With empty queues, only the source should be ready.
        let result = policy.next_ready_stage(&topo, &streams, &index);
        assert!(result.is_some());
        let exec = result.unwrap();
        assert_eq!(exec.component_id, ComponentId::new(1));
        assert!(matches!(exec.action, StageAction::PullFromSource));
    }

    // --- Multi-branch topologies ---

    fn stage(id: u64, role: ComponentRole) -> StageDefinition {
        StageDefinition {
            component_id: ComponentId::new(id),
            role,
            fuel_budget: None,
            config: String::new(),
        }
    }

    fn connect(from_stage: usize, to_stage: usize) -> StreamConnection {
        StreamConnection {
            from_stage,
            to_stage,
            config: StreamConfig::default(),
        }
    }

    fn element(sequence: u64) -> crate::stream::StreamElementRef {
        crate::stream::StreamElementRef {
            sequence,
            origin_sequence: sequence,
            buffer_handle: torvyn_types::BufferHandle::new(torvyn_types::ResourceId::new(
                sequence as u32,
                0,
            )),
            meta: torvyn_types::ElementMeta::new(sequence, 0, String::new()),
            enqueued_at: std::time::Instant::now(),
        }
    }

    /// Fill a stream to capacity, so its producer may not emit into it.
    fn fill(stream: &mut StreamState) {
        let mut sequence = 0;
        while !stream.queue.is_full() {
            let _ = stream.queue.push(element(sequence));
            sequence += 1;
        }
    }

    #[test]
    fn a_fanned_out_source_waits_for_its_slowest_branch() {
        // A source is delivered to every stream it feeds, so a branch with no
        // demand left holds it back. It used to be scheduled when *any*
        // branch had room, and then emitted into the first branch whatever
        // that branch's state.
        let topo = FlowTopology {
            stages: vec![source(1), sink(2), sink(3)],
            connections: vec![connect(0, 1), connect(0, 2)],
        };
        let mut streams = make_streams_for_linear(&topo);
        // Neither sink has input. The second branch has room; the first has
        // spent its demand.
        streams[0].demand = 0;
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        assert_eq!(
            policy.next_ready_stage(&topo, &streams, &index),
            None,
            "a source with a branch out of demand must not be pulled"
        );

        // The same holds for a branch under backpressure.
        streams[0].demand = 64;
        assert!(streams[1].backpressure.try_activate());
        assert_eq!(policy.next_ready_stage(&topo, &streams, &index), None);
    }

    /// A branch that does not block its producer never holds it back, however
    /// full its queue. One that does still does, whatever the others are.
    #[test]
    fn only_a_branch_that_blocks_holds_a_fanned_out_source_back() {
        use torvyn_types::BackpressurePolicy;

        let topo = FlowTopology {
            stages: vec![source(1), sink(2), sink(3)],
            connections: vec![connect(0, 1), connect(0, 2)],
        };
        for policy_of_full in BackpressurePolicy::ALL {
            let mut streams = make_streams_for_linear(&topo);
            streams[0].backpressure_policy = policy_of_full;
            fill(&mut streams[0]);
            streams[0].demand = 0;
            let index = StreamIndex::build(&topo, &streams);
            let mut policy = DemandDrivenPolicy::new(&topo);
            // The sink that has fallen behind is paused, so it cannot run.
            policy.pause(1);

            let chosen = policy
                .next_ready_stage(&topo, &streams, &index)
                .map(|exec| exec.stage_index);
            let expected = (policy_of_full != BackpressurePolicy::BlockProducer).then_some(0);
            assert_eq!(chosen, expected, "{policy_of_full:?}");

            // Let the other branch block, and it is held back again.
            streams[1].demand = 0;
            assert_eq!(
                policy.next_ready_stage(&topo, &streams, &index),
                None,
                "{policy_of_full:?}"
            );
        }
    }

    #[test]
    fn a_source_runs_once_every_branch_has_room() {
        let topo = FlowTopology {
            stages: vec![source(1), sink(2), sink(3)],
            connections: vec![connect(0, 1), connect(0, 2)],
        };
        let streams = make_streams_for_linear(&topo);
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        let exec = policy.next_ready_stage(&topo, &streams, &index).unwrap();
        assert_eq!(exec.component_id, ComponentId::new(1));
        assert_eq!(exec.action, StageAction::PullFromSource);
    }

    #[test]
    fn a_processor_with_a_full_output_is_not_scheduled() {
        let topo = FlowTopology {
            stages: vec![source(1), processor(2), sink(3), sink(4)],
            connections: vec![connect(0, 1), connect(1, 2), connect(1, 3)],
        };
        let mut streams = make_streams_for_linear(&topo);
        // The processor has input, and its first output has room, but its
        // second is full. The source has no room either, so nothing may run.
        let _ = streams[0].queue.push(element(0));
        streams[0].demand = 0;
        fill(&mut streams[2]);
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        // Sink 4 is the one stage with work to do.
        let exec = policy.next_ready_stage(&topo, &streams, &index).unwrap();
        assert_eq!(exec.component_id, ComponentId::new(4));

        // Without it, nothing is ready: the processor must wait.
        streams[2].queue.drain_all();
        streams[2].demand = 0;
        assert_eq!(policy.next_ready_stage(&topo, &streams, &index), None);
    }

    #[test]
    fn a_filter_needs_room_in_its_output_like_any_stage_that_emits() {
        // A filter may emit, so it was wrong to schedule it into a full
        // output on the grounds that it might not: if it did emit, the
        // element had nowhere to go.
        let topo = FlowTopology {
            stages: vec![source(1), stage(2, ComponentRole::Filter), sink(3)],
            connections: vec![connect(0, 1), connect(1, 2)],
        };
        let mut streams = make_streams_for_linear(&topo);
        // The filter has input; its output has no demand; the source has no
        // room. Nothing may run.
        let _ = streams[0].queue.push(element(0));
        streams[0].demand = 0;
        streams[1].demand = 0;
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        assert_eq!(policy.next_ready_stage(&topo, &streams, &index), None);
    }

    #[test]
    fn a_stage_that_feeds_nothing_is_never_scheduled() {
        // Validation rejects such a stage. Should one reach the scheduler,
        // "every output has room" is vacuously true of no outputs, and the
        // source would be pulled forever with nowhere to put its elements.
        let topo = FlowTopology {
            stages: vec![source(1), sink(2), source(3)],
            connections: vec![connect(0, 1)],
        };
        let mut streams = make_streams_for_linear(&topo);
        streams[0].demand = 0;
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        assert_eq!(policy.next_ready_stage(&topo, &streams, &index), None);
    }

    #[test]
    fn a_sink_reading_two_streams_takes_them_in_turn() {
        let topo = FlowTopology {
            stages: vec![source(1), source(2), sink(3)],
            connections: vec![connect(0, 2), connect(1, 2)],
        };
        let mut streams = make_streams_for_linear(&topo);
        for sequence in 0..4 {
            let _ = streams[0].queue.push(element(sequence));
            let _ = streams[1].queue.push(element(sequence));
        }
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        let mut taken = Vec::new();
        for _ in 0..4 {
            let exec = policy.next_ready_stage(&topo, &streams, &index).unwrap();
            let StageAction::PushToSink { input_stream } = exec.action else {
                panic!("expected the sink, got {exec:?}");
            };
            let si = input_stream.as_u64() as usize;
            let _ = streams[si].queue.pop();
            taken.push(si);
        }
        // Both inputs always hold an element, so a policy that preferred the
        // first would take [0, 0, 0, 0].
        assert_eq!(taken, vec![0, 1, 0, 1]);
    }

    #[test]
    fn a_rotation_skips_an_input_with_nothing_to_take() {
        let topo = FlowTopology {
            stages: vec![source(1), source(2), source(3), sink(4)],
            connections: vec![connect(0, 3), connect(1, 3), connect(2, 3)],
        };
        let mut streams = make_streams_for_linear(&topo);
        let _ = streams[0].queue.push(element(0));
        let _ = streams[2].queue.push(element(1));
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        let mut taken = Vec::new();
        while let Some(exec) = policy.next_ready_stage(&topo, &streams, &index) {
            match exec.action {
                StageAction::PushToSink { input_stream } => {
                    let si = input_stream.as_u64() as usize;
                    let _ = streams[si].queue.pop();
                    taken.push(si);
                }
                // Once the inputs are drained the sources become ready.
                StageAction::PullFromSource => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(taken, vec![0, 2]);
    }

    #[test]
    fn competing_sources_are_pulled_in_rotation() {
        let topo = FlowTopology {
            stages: vec![source(1), source(2), source(3), sink(4)],
            connections: vec![connect(0, 3), connect(1, 3), connect(2, 3)],
        };
        let streams = make_streams_for_linear(&topo);
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        // Queues are never filled here, so every source is ready every time;
        // a policy that preferred one would pull it six times running.
        let pulled: Vec<u64> = (0..6)
            .map(|_| {
                policy
                    .next_ready_stage(&topo, &streams, &index)
                    .unwrap()
                    .component_id
                    .as_u64()
            })
            .collect();
        assert_eq!(pulled, vec![1, 2, 3, 1, 2, 3]);
    }

    // --- Paused stages ---

    #[test]
    fn a_paused_sink_is_passed_over_until_it_is_resumed() {
        let topo = FlowTopology {
            stages: vec![source(1), sink(2)],
            connections: vec![connect(0, 1)],
        };
        let mut streams = make_streams_for_linear(&topo);
        let _ = streams[0].queue.push(element(0));
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);
        assert!(!policy.is_paused(1));

        // The sink has input, but is paused: the source, which still has
        // room, runs instead, so the queue fills behind the paused sink.
        policy.pause(1);
        assert!(policy.is_paused(1));
        let exec = policy.next_ready_stage(&topo, &streams, &index).unwrap();
        assert_eq!(exec.action, StageAction::PullFromSource);

        // With the queue full the source may not run either.
        fill(&mut streams[0]);
        assert_eq!(policy.next_ready_stage(&topo, &streams, &index), None);

        policy.resume(1);
        assert!(!policy.is_paused(1));
        let exec = policy.next_ready_stage(&topo, &streams, &index).unwrap();
        assert_eq!(exec.component_id, ComponentId::new(2));
        assert!(matches!(exec.action, StageAction::PushToSink { .. }));
    }

    #[test]
    fn pausing_one_branch_of_a_fan_out_leaves_the_other_running() {
        let topo = FlowTopology {
            stages: vec![source(1), sink(2), sink(3)],
            connections: vec![connect(0, 1), connect(0, 2)],
        };
        let mut streams = make_streams_for_linear(&topo);
        let _ = streams[0].queue.push(element(0));
        let _ = streams[1].queue.push(element(0));
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        // Both sinks have input; whichever is paused, the other is chosen.
        policy.pause(2);
        let exec = policy.next_ready_stage(&topo, &streams, &index).unwrap();
        assert_eq!(exec.component_id, ComponentId::new(2));

        policy.resume(2);
        policy.pause(1);
        let exec = policy.next_ready_stage(&topo, &streams, &index).unwrap();
        assert_eq!(exec.component_id, ComponentId::new(3));
    }

    #[test]
    fn pausing_and_resuming_twice_is_the_same_as_once() {
        let topo = FlowTopology {
            stages: vec![source(1), sink(2)],
            connections: vec![connect(0, 1)],
        };
        let mut streams = make_streams_for_linear(&topo);
        let _ = streams[0].queue.push(element(0));
        streams[0].demand = 0;
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        policy.pause(1);
        policy.pause(1);
        assert_eq!(policy.next_ready_stage(&topo, &streams, &index), None);
        policy.resume(1);
        policy.resume(1);
        assert!(policy.next_ready_stage(&topo, &streams, &index).is_some());
    }

    #[test]
    fn a_paused_source_is_not_pulled() {
        let topo = FlowTopology {
            stages: vec![source(1), source(2), sink(3)],
            connections: vec![connect(0, 2), connect(1, 2)],
        };
        let streams = make_streams_for_linear(&topo);
        let index = StreamIndex::build(&topo, &streams);
        let mut policy = DemandDrivenPolicy::new(&topo);

        policy.pause(0);
        let pulled: Vec<u64> = (0..3)
            .map(|_| {
                policy
                    .next_ready_stage(&topo, &streams, &index)
                    .unwrap()
                    .component_id
                    .as_u64()
            })
            .collect();
        assert_eq!(pulled, vec![2, 2, 2]);
    }
}
