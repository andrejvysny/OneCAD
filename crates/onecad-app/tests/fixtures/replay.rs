use std::path::Path;
use std::process::Stdio;

use std::collections::VecDeque;

use onecad_protocol::client::{ProtocolClient, WorkerEvent};
use serde_json::Value;

/// Mirrors `json_subset` in worker/tools/harness/main.cpp: a lowercase-hex
/// string of 16 (64-bit) or 64 (SHA-256) chars.
fn is_hex_hash(value: &str) -> bool {
    matches!(value.len(), 16 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Per-`expect` float tolerance (protocol/fixtures/README.md); zero means exact.
#[derive(Clone, Copy)]
struct Tolerance {
    abs: f64,
    rel: f64,
}

impl Tolerance {
    fn of(expect: &Value) -> Result<Self, String> {
        let Some(spec) = expect.get("tolerance") else {
            return Ok(Self { abs: 0.0, rel: 0.0 });
        };
        let spec = spec.as_object().ok_or("'tolerance' must be an object")?;
        let read = |key: &str| match spec.get(key) {
            None => Ok(0.0),
            Some(value) => value
                .as_f64()
                .ok_or(format!("tolerance.{key} is no number")),
        };
        Ok(Self {
            abs: read("abs")?,
            rel: read("rel")?,
        })
    }

    fn accepts(self, expected: &Value, actual: &Value) -> bool {
        let (Some(want), Some(got)) = (expected.as_f64(), actual.as_f64()) else {
            return false;
        };
        let allowed = self.abs.max(self.rel * want.abs());
        // Exact integers stay exact beyond the range an f64 can tell apart.
        let integers = !expected.is_f64() && !actual.is_f64();
        if allowed == 0.0 && integers {
            return expected == actual;
        }
        (want - got).abs() <= allowed
    }
}

/// Subset match on object KEYS, exact match on array LENGTH (a minimum when the last
/// expected element is `"$rest"`) — the same rule as
/// `json_subset` in worker/tools/harness/main.cpp. The error starts with the path.
fn matches(expected: &Value, actual: &Value, tolerance: Tolerance) -> Result<(), String> {
    let differs = || Err(format!(": expected {expected}, got {actual}"));
    match expected {
        Value::String(token) if token == "$any" || token == "$present" => Ok(()),
        Value::String(token) if token == "$hex64" => {
            if actual.as_str().is_some_and(is_hex_hash) {
                Ok(())
            } else {
                differs()
            }
        }
        Value::Object(fields) => {
            let Some(found) = actual.as_object() else {
                return differs();
            };
            for (key, value) in fields {
                let found = found.get(key).ok_or(format!(".{key}: missing key"))?;
                matches(value, found, tolerance).map_err(|e| format!(".{key}{e}"))?;
            }
            Ok(())
        }
        Value::Array(values) => {
            let Some(found) = actual.as_array() else {
                return differs();
            };
            let (listed, open) = match values.split_last() {
                Some((last, listed)) if last == "$rest" => (listed, true),
                _ => (values.as_slice(), false),
            };
            if found.len() < listed.len() || (!open && found.len() > listed.len()) {
                return Err(format!(
                    ": array length: expected {}{}, got {} in {actual}",
                    if open { "at least " } else { "" },
                    listed.len(),
                    found.len()
                ));
            }
            for (index, (value, found)) in listed.iter().zip(found).enumerate() {
                matches(value, found, tolerance).map_err(|e| format!("[{index}]{e}"))?;
            }
            Ok(())
        }
        Value::Number(_) if tolerance.accepts(expected, actual) => Ok(()),
        Value::Number(_) => differs(),
        _ if expected == actual => Ok(()),
        _ => differs(),
    }
}

fn match_frame(expect: &Value, frame: &Value) -> Result<(), String> {
    let tolerance = Tolerance::of(expect)?;
    let mut expect = expect.clone();
    // A matcher directive, not a field of the frame. Only at the top: a nested
    // `tolerance` is payload and must match.
    if let Some(fields) = expect.as_object_mut() {
        fields.remove("tolerance");
    }
    matches(&expect, frame, tolerance)
}

async fn connect(worker: &Path) -> (tokio::process::Child, ProtocolClient) {
    let mut child = tokio::process::Command::new(worker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let client = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        ProtocolClient::connect(child.stdout.take().unwrap(), child.stdin.take().unwrap()),
    )
    .await
    .unwrap()
    .unwrap();
    (child, client)
}

fn check_truth(sketch: &str, last: &Value) {
    let parsed =
        onecad_app::worker::wire::parse_sketch_upsert_truth_checked(sketch, &last["result"])
            .unwrap();
    assert_eq!(
        serde_json::to_value(parsed.truth.reasons).unwrap(),
        last["result"]["reasons"]
    );
    assert_eq!(
        parsed.truth.violations.len(),
        last["result"]["violations"].as_array().unwrap().len()
    );
    if let Some(positions) = last["result"].get("positions") {
        assert_eq!(
            serde_json::to_value(parsed.solved_positions).unwrap(),
            *positions
        );
    }
    if let Some(curves) = last["result"].get("curves") {
        assert_eq!(serde_json::to_value(parsed.solved_curves).unwrap(), *curves);
    }
}

pub async fn replay(worker: &Path, fixture: &Path) {
    let (mut child, client) = connect(worker).await;
    let source = std::fs::read_to_string(fixture).unwrap();
    let mut sketch = String::new();
    // Frames not yet matched: the hello, then per request a streaming verb's
    // `event`s and its `resp`. One `expect` consumes one frame, as in the C++
    // harness, so an `expect` with no frame left, a `send` over an unmatched one and
    // one left at the end are all fixture errors here.
    let mut frames: VecDeque<Value> = VecDeque::new();
    frames.push_back(serde_json::json!({"v":1,"t":"hello","seq":0,"result":client.hello()}));
    for (index, line) in source.lines().enumerate() {
        let at = format!("{}:{}", fixture.display(), index + 1);
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let round: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{at}: {e}"));
        if let Some(send) = round.get("send") {
            let verb = send["verb"].as_str().unwrap();
            if let Some(id) = send["args"]["sketchId"].as_str() {
                sketch = id.to_string();
            }
            let mut events = client.subscribe();
            let response = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                client.request(verb, send["args"].clone()),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                frames.is_empty(),
                "{at}: unmatched before this send: {frames:?}"
            );
            while let Ok(event) = events.try_recv() {
                if let WorkerEvent::Event(frame) = event {
                    if frame.id == response.id {
                        let mut value = serde_json::to_value(frame).unwrap();
                        value["t"] = serde_json::json!("event");
                        frames.push_back(value);
                    }
                }
            }
            let mut last = serde_json::to_value(response).unwrap();
            last["v"] = serde_json::json!(1);
            last["t"] = serde_json::json!("resp");
            frames.push_back(last.clone());
            if last["ok"] == true && verb == "BeginGesture" {
                let parsed = onecad_app::worker::wire::parse_begin_gesture(
                    send["args"]["gestureId"].as_u64().unwrap(),
                    &last["result"],
                );
                assert_eq!(
                    serde_json::to_value(parsed.point_offset).unwrap(),
                    last["result"]
                        .get("pointOffset")
                        .cloned()
                        .unwrap_or(Value::Null)
                );
            }
            if last["ok"] == true && verb == "SolveDrag" {
                let parsed = onecad_app::worker::wire::parse_solve_drag(&last["result"]);
                if last["result"].get("diagnostics").is_some() {
                    assert_eq!(
                        parsed.diagnostics.as_ref().unwrap()[0]
                            .reason_code
                            .as_deref(),
                        last["result"]["diagnostics"][0]["reasonCode"].as_str()
                    );
                }
            }
            if last["ok"] == true
                && matches!(verb, "SketchUpsert" | "EndGesture")
                && last["result"]["cancelled"] != true
            {
                check_truth(&sketch, &last);
            }
        } else if let Some(expect) = round.get("expect") {
            let frame = frames
                .pop_front()
                .unwrap_or_else(|| panic!("{at}: no worker frame left to match"));
            match_frame(expect, &frame).unwrap_or_else(|e| panic!("{at}: MISMATCH at {e}"));
        } else {
            panic!("{at}: unknown directive {round}, expected 'send' or 'expect'");
        }
    }
    assert!(
        frames.is_empty(),
        "{}: unmatched after the last directive: {frames:?}",
        fixture.display()
    );
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}
