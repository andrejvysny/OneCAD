//! ONECAD-537: `ResolveRefs.editContext` is sent only to a worker that announced
//! `resolveRefs.editContext`; without it nothing reaches the wire.
use super::poison_tests::{read_mock_request, send_mock_frame, shared};
use super::*;
use onecad_core::regen::{is_resolve_edit_context_refusal, ResolveRequest};

async fn ready(capabilities: Value) -> (WorkerManager, tokio::io::DuplexStream) {
    let shared = shared(1);
    let (io, mut server) = tokio::io::duplex(4096);
    send_mock_frame(&mut server, json!({"v":1,"t":"hello","seq":0,"result":{
        "protocolVersion":1,"workerVersion":"test","occt":{"version":"test","fingerprint":"0000000000000000"},
        "quantizationVersion":1,"solverPolicyVersion":5,"capabilities":capabilities}})).await;
    let (reader, writer) = tokio::io::split(io);
    let client = Arc::new(ProtocolClient::connect(reader, writer).await.unwrap());
    assert!(shared.publish_ready(client));
    (WorkerManager { shared }, server)
}

fn request() -> ResolveRequest {
    ResolveRequest {
        snapshot_id: SnapshotId(4),
        refs: Vec::new(),
    }
}

#[tokio::test]
async fn post_edit_resolve_is_refused_locally_without_the_capability() {
    let (manager, mut server) = ready(json!([])).await;
    let refused = manager.resolve_refs_post_edit(request()).await.unwrap_err();
    assert!(is_resolve_edit_context_refusal(&refused), "{refused:?}");
    // Nothing was framed: the next request the server sees is the plain one.
    let plain = tokio::spawn(async move { manager.resolve_refs(request()).await });
    let sent = read_mock_request(&mut server).await;
    assert_eq!(sent["verb"], "ResolveRefs");
    assert!(sent["args"].get("editContext").is_none(), "{sent}");
    plain.abort();
}

#[tokio::test]
async fn post_edit_resolve_carries_the_context_to_a_capable_worker() {
    let (manager, mut server) =
        ready(json!([crate::worker::RESOLVE_EDIT_CONTEXT_CAPABILITY])).await;
    let call = tokio::spawn(async move { manager.resolve_refs_post_edit(request()).await });
    let sent = read_mock_request(&mut server).await;
    assert_eq!(sent["verb"], "ResolveRefs");
    assert_eq!(
        sent["args"]["editContext"],
        json!({"postUpstreamEdit": true})
    );
    call.abort();
}
