//! Host-independent application services over OneCAD's single-writer runtime.

// Worker backends (docs/ios/ARCHITECTURE.md): iOS cannot spawn the sidecar and
// has no other kernel. Elsewhere a build with neither feature compiles (a
// backend-agnostic consumer such as onecad-interaction on its own, under
// feature unification) and never starts a kernel (`WorkerBackend::Unavailable`).
#[cfg(all(target_os = "ios", feature = "sidecar"))]
compile_error!(
    "onecad-app: the `sidecar` backend cannot target iOS (no child processes); build with \
     --no-default-features --features embedded-kernel"
);
#[cfg(all(target_os = "ios", not(feature = "embedded-kernel")))]
compile_error!("onecad-app: iOS requires the `embedded-kernel` feature");

pub mod api;
mod assembly_export;
pub mod assembly_projection;
pub mod autosave;
pub mod document_runtime;
pub mod dto;
pub mod error;
pub mod events;
pub mod export;
mod export_publish;
pub mod export_threemf;
pub mod extension_handoff;
pub mod host;
mod host_claims;
mod host_tasks;
pub mod imports;
pub mod joint_execution;
pub mod library;
mod library_archive;
pub mod library_ingest;
pub mod library_instances;
pub mod library_seed;
pub mod library_seed_templates;
pub mod lifecycle;
pub mod logging;
pub mod mesh_cache;
pub mod process;
pub mod read;
pub mod recents;
pub mod regen_driver;
pub mod reservations;
pub mod resource_admission;
pub mod sketch_candidate;
pub mod sketch_projection;
pub mod state;
pub mod worker;

pub use regen_driver::*;
