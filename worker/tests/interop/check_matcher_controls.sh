#!/usr/bin/env bash
# check_matcher_controls.sh — the harness must FAIL a deliberately wrong fixture.
#
# Every canonical fixture passing says nothing about a matcher that accepts
# anything. Each control below changes ONE expectation of a canonical fixture and
# requires the harness to stop at that place. The Rust replay lane applies the same
# mutations (crates/onecad-app/tests/protocol_fixture_replay.rs).
#
# Usage: check_matcher_controls.sh <harness> <worker> <protocol_fixtures_dir>
set -euo pipefail

HARNESS="${1:?harness binary path required}"
WORKER="${2:?worker binary path required}"
FIXDIR="${3:?protocol/fixtures dir required}"

tmp="$(mktemp -d)"
trap 'rm -rf "${tmp}"' EXIT
rc=0

# control <name> <fixture> <from> <to> <text the failure must carry>
control() {
    local name="$1" fixture="$2" from="$3" to="$4" wanted="$5"
    local source mutated log="${tmp}/log"
    source="$(cat "${FIXDIR}/${fixture}")"
    # No outer quotes: inside them bash 3.2 (macOS) keeps the inner ones as text.
    mutated=${source/"${from}"/"${to}"}
    if [ "${mutated}" = "${source}" ]; then
        echo "control: ${name}: STALE, the mutation changed nothing"
        rc=1
        return
    fi
    printf '%s\n' "${mutated}" >"${tmp}/fixture.ndjson"
    if "${HARNESS}" --worker "${WORKER}" --fixture "${tmp}/fixture.ndjson" 2>"${log}"; then
        echo "control: ${name}: NOT CAUGHT"
        rc=1
    elif ! grep "^harness: line" "${log}" | grep -qF -- "${wanted}"; then
        echo "control: ${name}: failed for another reason:"
        grep "^harness:" "${log}" || true
        rc=1
    else
        echo "control: ${name}: caught"
    fi
}

CHECKPOINT=restore_checkpoint_base.ndjson
RESIDUAL=sketch_solve_residual.ndjson

control "wrong checkpoint envelope field" "${CHECKPOINT}" \
    '"descriptorVersion":1' '"descriptorVersion":2' 'descriptorVersion'
control "missing checkpoint envelope field" "${CHECKPOINT}" \
    '"descriptorVersion":1' '"descriptorEdition":1' 'descriptorEdition'
control "one mesh more than expected" "${CHECKPOINT}" \
    ',{"bodyId":"body_opC1","format":"MESH1","snapshotId":3}' '' 'array length'
control "one mesh fewer than expected" "${CHECKPOINT}" \
    '{"bodyId":"body_opC1","format":"MESH1","snapshotId":3}' \
    '{"bodyId":"body_opC1","format":"MESH1","snapshotId":3},"$any"' 'array length'
control "wrong residual" "${RESIDUAL}" \
    '"conflicting":[],"maxResidual":0.0' '"conflicting":[],"maxResidual":0.5' 'maxResidual'
control "one conflict more than expected" "${RESIDUAL}" \
    '"conflicting":["$any","$any"]' '"conflicting":["$any"]' 'array length'
control "conflicts where none are expected" "${RESIDUAL}" \
    '"conflicting":["$any","$any"]' '"conflicting":[]' 'array length'
control "an open list still has its minimum" "${RESIDUAL}" \
    '"conflicting":[],"maxResidual":0.0' \
    '"conflicting":["$any","$rest"],"maxResidual":0.0' 'array length'
control "unknown directive" "${RESIDUAL}" \
    '{"expect":{"v":1,"t":"resp","id":2' '{"exepct":{"v":1,"t":"resp","id":2' 'directive'
control "a response nobody expects" "${RESIDUAL}" \
    '{"expect":{"v":1,"t":"resp","id":7' '# {"expect":{"v":1,"t":"resp","id":7' 'unmatched'

exit "${rc}"
