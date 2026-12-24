//! One plan reads each canonical line once, and every hash it reports still equals the
//! definition: join the lines of the prefix, hash the text.

use std::cell::Cell;

use super::super::super::checkpoint::{CheckpointEnvelope, CheckpointId, ARTIFACT_SCHEMA_VERSION};
use super::*;

thread_local! {
    static HASHED_LINES: Cell<usize> = const { Cell::new(0) };
}

/// Called for every canonical line a hasher consumes. Per thread, so tests that run side
/// by side do not count each other's lines.
pub(in super::super) fn count_hashed_line() {
    HASHED_LINES.with(|lines| lines.set(lines.get() + 1));
}

fn counting_hashed_lines<T>(work: impl FnOnce() -> T) -> (T, usize) {
    HASHED_LINES.with(|lines| lines.set(0));
    let value = work();
    (value, HASHED_LINES.with(Cell::get))
}

fn hash_of_joined(lines: &[String]) -> HistoryPrefixHash {
    HistoryPrefixHash(hex_lower(&Sha256::digest(lines.join("\n").as_bytes())))
}

fn surviving_lines(records: &[OperationRecord]) -> Vec<String> {
    records
        .iter()
        .enumerate()
        .filter(|(_, record)| !record.suppressed)
        .map(|(step, record)| wire_op_line(step, record))
        .collect()
}

/// The line of what the worker is actually sent, so a planned op that stopped being a
/// verbatim copy of its record could not hide behind the record's hash.
fn planned_line(op: &PlannedOp) -> String {
    let (op_type, params) = op_type_and_params(&op.operation);
    wire_line(
        &op.record_id.to_string(),
        op_type,
        op.step_index,
        &op.inputs,
        params,
        &op.determinism,
    )
}

fn assert_hashes_by_definition(plan: &RegenPlan, records: &[OperationRecord], case: &str) {
    let mut lines = surviving_lines(&records[..plan.start_step]);
    assert_eq!(plan.expected_base_hash, hash_of_joined(&lines), "{case}");
    assert_eq!(plan.prefix_hashes.len(), plan.planned_ops.len(), "{case}");
    for (op, hash) in plan.planned_ops.iter().zip(&plan.prefix_hashes) {
        lines.push(planned_line(op));
        assert_eq!(
            *hash,
            hash_of_joined(&lines),
            "{case}, op {}",
            op.step_index
        );
    }
}

fn checkpoint(step: usize, hash: HistoryPrefixHash) -> CheckpointMeta {
    let policy = PolicyVersions::default();
    CheckpointMeta {
        id: CheckpointId::new(format!("ckpt_{step}")),
        step,
        history_prefix_hash: hash.clone(),
        envelope: CheckpointEnvelope {
            artifact_schema_version: ARTIFACT_SCHEMA_VERSION,
            body: crate::ids::BodyId(Uuid::from_u128(1)),
            step,
            history_prefix_hash: hash,
            brep_content_hash: String::new(),
            occt_fingerprint: ctx().occt_fingerprint,
            descriptor_version: policy.descriptor,
            resolver_version: policy.resolver,
            quantization_version: policy.quantization,
            solver_policy_version: policy.solver_policy,
            signature_version: policy.signature,
            codec: "brep-bintools".into(),
            size: 0,
            content_hash: String::new(),
        },
    }
}

/// One checkpoint per step: current where the bit in `current` is set, stale elsewhere.
fn checkpoints(records: &[OperationRecord], current: usize) -> Vec<CheckpointMeta> {
    (0..records.len())
        .map(|step| {
            let hash = if current & (1 << step) == 0 {
                HistoryPrefixHash::new("stale")
            } else {
                hash_of_joined(&surviving_lines(&records[..=step]))
            };
            checkpoint(step, hash)
        })
        .collect()
}

/// The checkpoint rule with one full rehash per candidate.
fn choice_by_definition(
    checkpoints: &[CheckpointMeta],
    records: &[OperationRecord],
    dirty_floor: usize,
    target: usize,
) -> Option<usize> {
    checkpoints
        .iter()
        .filter(|meta| meta.step < dirty_floor && meta.step < records.len())
        .filter(|meta| {
            meta.history_prefix_hash == hash_of_joined(&surviving_lines(&records[..=meta.step]))
        })
        .filter(|meta| suffix_sketches_stay_planned(records, meta.step, target))
        .map(|meta| meta.step)
        .max()
}

/// `[sketchA, extrudeA, sketchB, extrudeB, extrude]` with the records in `mask` suppressed.
fn records_with_suppressed(mask: usize) -> Vec<OperationRecord> {
    let mut records = two_feature_records();
    records.push(extrude(0x30, 7.5));
    for (step, record) in records.iter_mut().enumerate() {
        record.suppressed = mask & (1 << step) != 0;
    }
    records
}

fn long_timeline(steps: usize) -> Timeline {
    let mut records = timeline(steps).records().to_vec();
    records[3].suppressed = true;
    Timeline::from_records(records)
}

#[test]
fn every_prefix_hash_equals_the_hash_of_its_joined_lines() {
    for mask in 0..32 {
        let records = records_with_suppressed(mask);
        for end in 0..=records.len() {
            assert_eq!(
                history_prefix_hash(&records[..end]),
                hash_of_joined(&surviving_lines(&records[..end])),
                "suppressed {mask:05b}, prefix {end}"
            );
        }
    }
}

#[test]
fn every_plan_matches_the_definition_for_all_suppressions_and_checkpoints() {
    let graph = DependencyGraph::new();
    for (suppressed, current) in (0..32).flat_map(|s| (0..32).map(move |c| (s, c))) {
        let timeline = Timeline::from_records(records_with_suppressed(suppressed));
        let records = timeline.records();
        let offered = checkpoints(records, current);
        for step in 0..records.len() {
            for (request, gate) in [
                (RegenRequest::ToEnd { from: step }, None),
                (RegenRequest::ToEnd { from: step }, Some(1)),
                (RegenRequest::ToStep(step), None),
            ] {
                let case = format!("{suppressed:05b} {current:05b} {request:?} {gate:?}");
                let plan = RegenPlanner::plan_with_ceiling(
                    &timeline,
                    &graph,
                    &offered,
                    request,
                    &ctx(),
                    gate,
                );
                assert_eq!(
                    plan.restore.as_ref().map(|restore| restore.step_index),
                    choice_by_definition(&offered, records, step, plan.target_step),
                    "{case}"
                );
                assert_hashes_by_definition(&plan, records, &case);
            }
        }
    }
}

#[test]
fn an_isolation_plan_matches_the_definition_for_every_exclusion() {
    for (suppressed, excluded) in (0..32).flat_map(|s| (0..32).map(move |e| (s, e))) {
        let timeline = Timeline::from_records(records_with_suppressed(suppressed));
        let records = timeline.records();
        let skipped: BTreeSet<RecordId> = (0..records.len())
            .filter(|step| excluded & (1 << step) != 0)
            .map(|step| records[step].record_id)
            .collect();
        for target in 0..records.len() {
            let plan = RegenPlanner::without_checkpoint_excluding(&timeline, target, &skipped);
            let case = format!("{suppressed:05b} without {excluded:05b} to {target}");
            assert!(
                plan.planned_ops
                    .iter()
                    .all(|op| !skipped.contains(&op.record_id)),
                "{case}"
            );
            assert_hashes_by_definition(&plan, records, &case);
        }
    }
}

/// Rehashing from the start for every planned op and every checkpoint made a plan
/// quadratic in the history length, under the runtime lock.
#[test]
fn a_plan_hashes_each_surviving_record_once_however_many_checkpoints_there_are() {
    const STEPS: usize = 200;
    let timeline = long_timeline(STEPS);
    let records = timeline.records();
    let graph = DependencyGraph::new();
    let hash = |step: usize| history_prefix_hash(&records[..=step]);
    let current: Vec<_> = (10..STEPS)
        .step_by(20)
        .map(|step| checkpoint(step, hash(step)))
        .collect();
    let stale: Vec<_> = (10..STEPS)
        .step_by(20)
        .map(|step| checkpoint(step, HistoryPrefixHash::new("stale")))
        .collect();
    let last = STEPS - 1;

    for (case, offered, from, start) in [
        ("replay from 0", &[][..], 0, 0),
        ("append without a checkpoint", &[], last, 0),
        ("append from the newest checkpoint", &current, last, 191),
        ("edit below most checkpoints", &current, 60, 51),
        ("every checkpoint is stale", &stale, last, 0),
    ] {
        let request = RegenRequest::ToEnd { from };
        let (plan, lines) = counting_hashed_lines(|| {
            RegenPlanner::plan(&timeline, &graph, offered, request, &ctx())
        });
        assert_eq!(plan.start_step, start, "{case}");
        assert_eq!(lines, STEPS - 1, "{case}: one record is suppressed");
    }
    let (_, lines) = counting_hashed_lines(|| RegenPlanner::without_checkpoint(&timeline, last));
    assert_eq!(lines, STEPS - 1, "the from-0 fallback");
}

/// A preview of an early step must not pay for the history behind it.
#[test]
fn a_plan_to_a_step_hashes_nothing_after_it() {
    let timeline = long_timeline(200);
    let graph = DependencyGraph::new();
    let (plan, lines) = counting_hashed_lines(|| {
        RegenPlanner::plan(&timeline, &graph, &[], RegenRequest::ToStep(9), &ctx())
    });
    assert_eq!(plan.planned_ops.len(), 9);
    assert_eq!(lines, 9, "ten steps, one suppressed");
}
