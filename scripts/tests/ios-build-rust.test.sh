#!/usr/bin/env bash
# Runs the real Xcode build phase with real Cargo on a small library that has
# onecad-ios's crate types and the workspace release profile. No kernel, Xcode,
# iOS target or network.
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "${HERE}/../.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
ROOT="${TMP}/repo"
REAL_CARGO="$(command -v cargo)"
HOST="$(rustc -vV | sed -n 's/^host: //p')"
mkdir -p "${ROOT}/scripts" "${ROOT}/platforms/ios/scripts" "${ROOT}/lib/src" "${TMP}/cargo-home/bin"
cp "${REPO}/platforms/ios/scripts/build-rust.sh" "${ROOT}/platforms/ios/scripts/"
cp "${REPO}/rust-toolchain.toml" "${ROOT}/"

{
    printf '[workspace]\nresolver = "2"\nmembers = ["lib"]\n'
    awk '/^\[/ { keep = ($0 == "[profile.release]") } keep' "${REPO}/Cargo.toml"
} >"${ROOT}/Cargo.toml"
{
    printf '[package]\nname = "onecad-ios"\nversion = "0.1.0"\nedition = "2021"\n[features]\ntest-hooks = []\n[lib]\n'
    grep '^crate-type' "${REPO}/crates/onecad-ios/Cargo.toml"
} >"${ROOT}/lib/Cargo.toml"
cat >"${ROOT}/lib/src/lib.rs" <<'LIB'
#[no_mangle]
pub extern "C" fn onecad_ios_abi_version() -> u32 { 1 }
#[cfg(feature = "test-hooks")]
#[no_mangle]
pub extern "C" fn onecad_ios_test_command() -> u32 { 2 }
LIB
(cd "$ROOT" && "$REAL_CARGO" generate-lockfile --offline --quiet)

cat >"${ROOT}/scripts/build-ios-worker.sh" <<'WORKER'
#!/usr/bin/env bash
while [[ $# -gt 0 ]]; do
    if [[ "$1" == --out ]]; then mkdir -p "$2"; echo worker >"$2/libonecad_worker_bundle.a"; fi
    shift
done
WORKER
# Records the phase's own arguments, then runs them for the host target, which
# every machine has. build-rust.sh puts this directory first in PATH.
cat >"${TMP}/cargo-home/bin/cargo" <<'CARGO'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >"${FIXTURE}/cargo-args"
args=()
for arg in "$@"; do
    case "$arg" in
        aarch64-apple-ios*) triple="$arg"; args+=("$FIXTURE_HOST") ;;
        *) args+=("$arg") ;;
    esac
done
[[ "${LEAK_HOOKS:-0}" != 1 ]] || args+=(--features onecad-ios/test-hooks)
CARGO_HOME="$FIXTURE_CARGO_HOME" "$FIXTURE_CARGO" "${args[@]}" -v --offline 2>"${FIXTURE}/cargo-log" \
    || { cat "${FIXTURE}/cargo-log" >&2; exit 1; }
rm -rf "${CARGO_TARGET_DIR:?}/${triple}"
cp -R "${CARGO_TARGET_DIR}/${FIXTURE_HOST}" "${CARGO_TARGET_DIR}/${triple}"
CARGO
# Mach-O names carry a leading underscore; host ELF names do not.
cat >"${TMP}/cargo-home/bin/xcrun" <<'XCRUN'
#!/usr/bin/env bash
nm -g "${!#}" 2>/dev/null | awk 'NF == 3 && $2 != "U" { print $3 }' | sed 's/^[^_]/_&/'
XCRUN
chmod +x "${ROOT}/scripts/build-ios-worker.sh" "${TMP}/cargo-home/bin/cargo" "${TMP}/cargo-home/bin/xcrun"

export FIXTURE="$TMP" FIXTURE_HOST="$HOST" FIXTURE_CARGO="$REAL_CARGO"
export FIXTURE_CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" CARGO_HOME="${TMP}/cargo-home"
export PLATFORM_NAME=iphoneos ARCHS=arm64 SRCROOT="${ROOT}/platforms/ios" ONECAD_RUST_LIB_DIR="${TMP}/staged"
unset CARGO_TARGET_DIR CARGO_BUILD_TARGET RUSTFLAGS CARGO_ENCODED_RUSTFLAGS

fail() { echo "FAIL: $*" >&2; cat "${TMP}/log" "${TMP}/cargo-log" >&2; exit 1; }
run_phase() {
    rm -rf "${TMP}/staged"
    CONFIGURATION="$1" "${ROOT}/platforms/ios/scripts/build-rust.sh" >"${TMP}/log" 2>&1
}
rustc_line() { grep -- '--crate-name onecad_ios ' "${TMP}/cargo-log" | head -1; }
expect_args() { [[ "$(cat "${TMP}/cargo-args")" == "$1" ]] || fail "cargo ran with: $(cat "${TMP}/cargo-args")"; }

for configuration in Debug Acceptance; do
    run_phase "$configuration" || fail "$configuration phase"
    features=""
    [[ "$configuration" == Acceptance ]] && features=" --features onecad-ios/test-hooks"
    expect_args "build --locked -p onecad-ios --target aarch64-apple-ios${features}"
    [[ "$(rustc_line)" != *' -C lto'* ]] || fail "$configuration builds with LTO"
    [[ -f "${TMP}/staged/libonecad_ios.a" && -f "${TMP}/staged/libonecad_worker_bundle.a" ]] || fail "$configuration staging"
    echo "ok: $configuration keeps its command and archive names"
done

run_phase Release || fail 'Release phase'
line="$(rustc_line)"
[[ "$line" == *'--crate-type staticlib'* && "$line" != *'--crate-type rlib'* ]] || fail 'Release does not build the static library alone'
[[ "$line" == *' -C lto'* ]] || fail 'Cargo dropped the release LTO'
[[ "$line" == *' -C codegen-units=1'* ]] || fail 'Release splits crates into several codegen units'
[[ "$line" != *'panic=abort'* ]] || fail 'Release cannot unwind to the C ABI guards'
[[ -f "${TMP}/staged/libonecad_ios.a" && -f "${TMP}/staged/libonecad_worker_bundle.a" ]] || fail 'Release staging'
echo 'ok: Release applies the profile LTO to the staged archive'

xcrun() { "${TMP}/cargo-home/bin/xcrun" "$@"; }
xcrun nm "${TMP}/staged/libonecad_ios.a" >"${TMP}/symbols"
grep -q '^_onecad_ios_abi_version$' "${TMP}/symbols" || fail 'Release archive lists no C ABI symbol'
if LEAK_HOOKS=1 run_phase Release; then fail 'Release archive with test hooks accepted'; fi
grep -q 'exports 1 onecad_ios_test_ symbols in Release' "${TMP}/log" || fail 'missing test-hook diagnosis'
[[ ! -e "${TMP}/staged" ]] || fail 'refused archive was staged'
echo 'ok: the symbol check still sees a test hook after LTO'
echo 'iPad Rust build phase tests passed (host target, no Xcode).'
