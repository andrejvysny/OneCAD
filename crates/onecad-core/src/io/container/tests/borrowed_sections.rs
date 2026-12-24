//! The writer hashes and compresses blobs in place: a second copy of a 256 MiB import on
//! every autosave is memory the iPad does not have.

use super::*;
use crate::document::record::{ImportSourceCodec, ImportStepParams, OperationRecord};
use crate::io::imports::{import_blob_path, ImportBlob, OwnedSource};
use std::borrow::Cow;

struct Carriers {
    document: Document,
    caches: ContainerCaches,
    imports: ImportBlobs,
    archives: crate::io::library::LibraryArchives,
}

/// Every blob-carrying section family at once, each past the deflate threshold.
fn carriers() -> Carriers {
    let blob = |tag: &str| format!("{tag};").repeat(STORE_THRESHOLD).into_bytes();
    let source = blob("#1=CARTESIAN_POINT('',(0.,0.,0.))");
    let sha = sha256_hex(&source);
    let archive = blob("library");
    let mut document = doc(7, 10.0);
    document.timeline.insert_at_cursor(OperationRecord::new(
        RecordId(Uuid::from_u128(0x99)),
        0,
        "Import",
        Operation::Known(KnownOperation::ImportStep(ImportStepParams {
            source_sha256: sha.clone(),
            source_codec: ImportSourceCodec::Step,
            source_name: "bracket.step".into(),
            heal_policy: "v1".into(),
            unit_scale: Scalar::new(1.0),
            brep_format: None,
            provenance_sha256: None,
            extra: Default::default(),
        })),
    ));
    let body = BodyId(Uuid::from_u128(0xB0));
    Carriers {
        document,
        caches: ContainerCaches {
            geometry: BTreeMap::from([(body, blob("brep"))]),
            meshes: vec![MeshCache {
                body,
                lod: "fine".into(),
                bytes: Arc::new(blob("mesh")),
            }],
            checkpoints: vec![CheckpointCache {
                step: 1,
                json: blob("envelope"),
                bin: Some(blob("payload")),
            }],
            preview_png: Some(blob("png")),
        },
        imports: ImportBlobs::from([(
            sha,
            ImportBlob {
                codec: ImportSourceCodec::Step,
                bytes: Arc::new(OwnedSource::untracked(source)),
            },
        )]),
        archives: crate::io::library::LibraryArchives::from([(
            sha256_hex(&archive),
            Arc::new(crate::io::library::ArchiveBytes::untracked(archive)),
        )]),
    }
}

impl Carriers {
    fn sections(&self) -> Vec<Section<'_>> {
        build_sections(&self.document, &self.caches, &self.imports, &self.archives).unwrap()
    }

    /// The bytes each blob section must point at.
    fn blobs(&self) -> Vec<(String, &[u8])> {
        let (body, brep) = self.caches.geometry.first_key_value().unwrap();
        let (sha, import) = self.imports.first_key_value().unwrap();
        let (archive_sha, archive) = self.archives.first_key_value().unwrap();
        let mesh = &self.caches.meshes[0];
        let checkpoint = &self.caches.checkpoints[0];
        vec![
            (import_blob_path(sha, import.codec), import.bytes.as_slice()),
            (crate::io::library::path(archive_sha), archive.as_slice()),
            (format!("{GEOMETRY_DIR}{body}.brep"), brep),
            (mesh_cache_path(mesh.body, &mesh.lod), mesh.bytes.as_slice()),
            (format!("{CHECKPOINTS_DIR}1.json"), &checkpoint.json),
            (
                format!("{CHECKPOINTS_DIR}1.bin"),
                checkpoint.bin.as_deref().unwrap(),
            ),
            (
                PREVIEW_PATH.to_string(),
                self.caches.preview_png.as_deref().unwrap(),
            ),
        ]
    }
}

#[test]
fn every_blob_section_borrows_its_carrier() {
    let carriers = carriers();
    let sections = carriers.sections();
    let blobs = carriers.blobs();
    let copied: Vec<_> = blobs
        .iter()
        .filter(|(path, bytes)| {
            let section = sections
                .iter()
                .find(|section| section.path == *path)
                .unwrap_or_else(|| panic!("missing {path}"));
            assert_eq!(section.bytes.len(), bytes.len(), "{path}");
            section.bytes.as_ptr() != bytes.as_ptr()
        })
        .map(|(path, _)| path.as_str())
        .collect();
    assert!(copied.is_empty(), "copied before writing: {copied:?}");
    assert_eq!(
        sections.len(),
        blobs.len() + 2,
        "besides the blobs: the document and the ops projection"
    );
}

#[test]
fn borrowed_sections_write_the_archive_that_owned_copies_write() {
    let area = tempfile::tempdir().unwrap();
    let carriers = carriers();
    let write = |name: &str, sections: &[Section]| {
        let path = area.path().join(name);
        let manifest = build_manifest(&carriers.document, &meta(), sections);
        let manifest = serde_json::to_vec_pretty(&manifest).unwrap();
        write_archive(std::fs::File::create(&path).unwrap(), &manifest, sections).unwrap();
        std::fs::read(path).unwrap()
    };
    let borrowed = carriers.sections();
    let owned: Vec<Section> = carriers
        .sections()
        .into_iter()
        .map(|section| Section {
            path: section.path,
            bytes: Cow::Owned(section.bytes.into_owned()),
        })
        .collect();
    assert_eq!(write("borrowed", &borrowed), write("owned", &owned));
}
