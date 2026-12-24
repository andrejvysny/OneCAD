use super::*;

#[cfg(test)]
mod budget_tests {
    use super::*;
    use onecad_scene::{SceneBody, SceneLimits};
    use std::{path::PathBuf, sync::Arc};

    #[test]
    fn preparation_counts_retained_style_pool_once_and_uploads_only_geometry() {
        let scene = crate::tests::fixture_scene(SceneIdentity {
            session: 72,
            scene: 1,
        });
        let geometry = mesh::estimate(&scene, u64::MAX).unwrap();
        let pool = crate::limits::shared_uniform_bytes();
        let budget = PreparationBudget {
            limits: RenderLimits {
                max_gpu_bytes: geometry + pool,
                max_upload_bytes: geometry,
                ..Default::default()
            },
            resident: MemoryEstimate {
                geometry_bytes: pool,
                ..Default::default()
            },
            max_buffer: u64::MAX,
        };
        let prepared = PreparedScene::new(&scene, budget).unwrap();
        assert_eq!(prepared.gpu_bytes, geometry);
        let insufficient = PreparationBudget {
            limits: RenderLimits {
                max_gpu_bytes: geometry + pool - 1,
                ..budget.limits
            },
            ..budget
        };
        assert!(matches!(
            PreparedScene::new(&scene, insufficient),
            Err(RenderError::Budget("GPU replacement overlap"))
        ));
        let insufficient_upload = PreparationBudget {
            limits: RenderLimits {
                max_upload_bytes: geometry - 1,
                ..budget.limits
            },
            ..budget
        };
        assert!(matches!(
            PreparedScene::new(&scene, insufficient_upload),
            Err(RenderError::Budget("upload staging"))
        ));
    }

    #[test]
    fn nema_preparation_fits_host_budget_without_worst_case_reservations() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/render/nema17");
        let mut paths: Vec<_> = std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "mesh1")
            })
            .collect();
        paths.sort();
        let bodies = paths
            .into_iter()
            .map(|path| {
                SceneBody::new(
                    BodyId::new(),
                    1,
                    Arc::from(std::fs::read(path).unwrap()),
                    onecad_scene::MeshLimits::default(),
                )
                .unwrap()
            })
            .collect();
        let scene = SceneSnapshot::new(
            SceneIdentity {
                session: 1,
                scene: 1,
            },
            bodies,
            SceneLimits::default(),
        )
        .unwrap();
        assert_eq!(scene.bodies().len(), 67);
        assert_eq!(
            scene
                .bodies()
                .iter()
                .map(|body| u64::from(body.mesh().unwrap().header().triangle_count))
                .sum::<u64>(),
            381_524
        );
        let prepared = PreparedScene::new(
            &scene,
            PreparationBudget {
                limits: RenderLimits {
                    max_cpu_prepared_bytes: 64 << 20,
                    ..Default::default()
                },
                resident: MemoryEstimate::default(),
                max_buffer: u64::MAX,
            },
        )
        .unwrap();
        eprintln!("NEMA preparation charge: {} bytes", prepared.cpu_bytes());
        assert!(prepared.cpu_bytes() <= 64 << 20);
        let insufficient = PreparationBudget {
            limits: RenderLimits {
                max_cpu_prepared_bytes: prepared.cpu_bytes() - 1,
                ..Default::default()
            },
            resident: MemoryEstimate::default(),
            max_buffer: u64::MAX,
        };
        assert!(matches!(
            PreparedScene::new(&scene, insufficient),
            Err(RenderError::Budget("CPU preparation"))
        ));
        for (_, body) in prepared.bodies {
            assert_eq!(
                body.silhouette_len_and_capacity().0,
                body.silhouette_len_and_capacity().1
            );
        }
    }
}

#[cfg(test)]
mod reuse_tests {
    use super::*;
    use onecad_scene::{SceneBody, SceneLimits};
    use std::sync::Arc;

    #[test]
    #[ignore = "requires a real GPU; run explicitly with --ignored --nocapture"]
    fn publication_revision_reuses_identical_geometry_buffers() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: crate::required_device_features(adapter.features()),
            ..Default::default()
        }))
        .unwrap();
        let mut renderer = Renderer::new(&device, &queue, [0, 0], RenderLimits::default()).unwrap();
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .unwrap();
        assert!(renderer.poll_idle().unwrap());
        let bytes: Arc<[u8]> = Arc::from(
            include_bytes!(
                "../../../fixtures/render/fillet-block/00000000-0000-0000-0000-00000000f101.mesh1"
            )
            .as_slice(),
        );
        let id = BodyId::new();
        for revision in [1, 2] {
            let body = SceneBody::new(
                id,
                revision,
                bytes.clone(),
                onecad_scene::MeshLimits::default(),
            )
            .unwrap();
            let scene = SceneSnapshot::new(
                SceneIdentity {
                    session: 1,
                    scene: revision,
                },
                vec![body],
                SceneLimits::default(),
            )
            .unwrap();
            let previous = renderer
                .committed
                .first()
                .map(|body| body.positions.clone());
            renderer.replace_scene(&scene).unwrap();
            assert_eq!(renderer.committed[0].mesh_revision, revision);
            if let Some(previous) = previous {
                assert_eq!(renderer.committed[0].positions, previous);
            }
        }
        let committed_uniform = renderer.committed[0].uniform.clone();
        let body = SceneBody::new(id, 3, bytes, onecad_scene::MeshLimits::default()).unwrap();
        let base = renderer.scene_identity().unwrap();
        let scene = SceneSnapshot::new(base, vec![body], SceneLimits::default()).unwrap();
        renderer
            .replace_preview(
                crate::PreviewIdentity {
                    base,
                    generation: 1,
                },
                &scene,
            )
            .unwrap();
        assert_ne!(renderer.preview[0].uniform, committed_uniform);
    }
}

#[test]
fn cache_reuses_cpu_arrays_across_publication_revisions_and_preserves_cache_on_refusal() {
    let bytes: Arc<[u8]> = Arc::from(
        include_bytes!(
            "../../../fixtures/render/fillet-block/00000000-0000-0000-0000-00000000f101.mesh1"
        )
        .as_slice(),
    );
    let id = BodyId::new();
    let budget = PreparationBudget {
        limits: RenderLimits::default(),
        resident: MemoryEstimate::default(),
        max_buffer: u64::MAX,
    };
    let mut cache = PreparationCache::default();
    let mut previous = None;
    for revision in [1, 2] {
        let body = SceneBody::new(
            id,
            revision,
            bytes.clone(),
            onecad_scene::MeshLimits::default(),
        )
        .unwrap();
        let scene = SceneSnapshot::new(
            SceneIdentity {
                session: 1,
                scene: revision,
            },
            vec![body],
            onecad_scene::SceneLimits::default(),
        )
        .unwrap();
        let prepared = PreparedScene::new_cached(&scene, budget, &mut cache).unwrap();
        assert_eq!(prepared.bodies[0].1.mesh_revision, revision);
        if let Some(previous) = previous {
            assert!(Arc::ptr_eq(&previous, &prepared.bodies[0].1.geometry));
        }
        previous = Some(prepared.bodies[0].1.geometry.clone());
        let insufficient = budget.limit_cpu_prepared_bytes(cache.cpu_bytes() - 1);
        assert!(matches!(
            PreparedScene::new_cached(&scene, insufficient, &mut cache),
            Err(RenderError::Budget("CPU preparation"))
        ));
        assert!(Arc::ptr_eq(
            previous.as_ref().unwrap(),
            &cache.geometries[0]
        ));
    }
}

#[test]
fn a_cached_scene_frees_only_its_metadata_and_the_cache_holds_the_geometry() {
    let bytes: Arc<[u8]> = Arc::from(
        include_bytes!(
            "../../../fixtures/render/fillet-block/00000000-0000-0000-0000-00000000f101.mesh1"
        )
        .as_slice(),
    );
    let body = SceneBody::new(BodyId::new(), 1, bytes, Default::default()).unwrap();
    let identity = SceneIdentity {
        session: 1,
        scene: 1,
    };
    let scene = SceneSnapshot::new(identity, vec![body], Default::default()).unwrap();
    let budget = PreparationBudget {
        limits: RenderLimits::default(),
        resident: MemoryEstimate::default(),
        max_buffer: u64::MAX,
    };
    let mut cache = PreparationCache::default();
    let prepared = PreparedScene::new_cached(&scene, budget, &mut cache).unwrap();
    let metadata = std::mem::size_of::<(BodyId, mesh::PreparedBody)>() as u64;
    let geometry = prepared.bodies[0].1.geometry.cpu_bytes();
    assert!(geometry > 0);
    assert_eq!(prepared.cpu_bytes_beyond(&cache), metadata);
    assert_eq!(
        prepared.cpu_bytes_beyond(&PreparationCache::default()),
        metadata + geometry
    );
    // The preparation charge is a peak, larger than anything dropping the scene frees.
    assert!(prepared.cpu_bytes() > metadata + geometry);
}

fn fixture_body(name: &str) -> SceneBody {
    let root = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/render/edge-policy/"
    );
    let bytes = std::fs::read(format!("{root}{name}.mesh1")).unwrap();
    SceneBody::new(BodyId::new(), 1, bytes.into(), Default::default()).unwrap()
}

fn scene_of(revision: u64, bodies: Vec<SceneBody>) -> SceneSnapshot {
    let identity = SceneIdentity {
        session: 1,
        scene: revision,
    };
    SceneSnapshot::new(identity, bodies, Default::default()).unwrap()
}

fn unlimited() -> PreparationBudget {
    PreparationBudget {
        limits: RenderLimits::default(),
        resident: MemoryEstimate::default(),
        max_buffer: u64::MAX,
    }
}

fn silhouette_passes(work: impl FnOnce()) -> usize {
    let before = crate::silhouette::passes::count();
    work();
    crate::silhouette::passes::count() - before
}

#[test]
fn a_preparation_finds_silhouettes_once_for_each_geometry_it_packs() {
    let mut cache = PreparationCache::default();
    let (sphere, cylinder) = (fixture_body("sphere"), fixture_body("cylinder"));
    let mut prepare = |bodies| {
        silhouette_passes(|| {
            let scene = scene_of(1, bodies);
            PreparedScene::new_cached(&scene, unlimited(), &mut cache).unwrap();
        })
    };
    assert_eq!(prepare(vec![sphere.clone(), cylinder.clone()]), 2);
    assert_eq!(prepare(vec![sphere.clone(), cylinder.with_revision(2)]), 0);
    assert_eq!(prepare(vec![sphere, fixture_body("cylinder")]), 1);
}

/// Every body of an edited model has new geometry; the old generation is still cached.
fn edited_generations() -> [SceneSnapshot; 2] {
    let names = ["sphere", "cylinder", "box"];
    [1, 2].map(|revision| scene_of(revision, names.map(fixture_body).into()))
}

fn cache_of(scene: &SceneSnapshot) -> (PreparationCache, u64) {
    let mut cache = PreparationCache::default();
    let prepared = PreparedScene::new_cached(scene, unlimited(), &mut cache).unwrap();
    (cache, prepared.cpu_bytes())
}

fn holds_exactly(cache: &PreparationCache, scene: &SceneSnapshot) -> bool {
    cache.geometries.len() == scene.bodies().len()
        && cache.geometries.iter().all(|cached| in_use(cached, scene))
}

#[test]
fn two_generations_that_fit_are_charged_together() {
    let [old, new] = edited_generations();
    let (mut cache, alone) = cache_of(&old);
    let both = cache.cpu_bytes() + alone;
    let budget = unlimited().limit_cpu_prepared_bytes(both);
    let prepared = PreparedScene::new_cached(&new, budget, &mut cache).unwrap();
    assert_eq!(prepared.cpu_bytes(), both);
}

#[test]
fn dropped_geometry_leaves_the_cache_when_only_one_generation_fits() {
    let [old, new] = edited_generations();
    let (mut cache, alone) = cache_of(&old);
    let one = alone + cache.metadata_bytes(); // Its emptied slots are still allocated.
    let budget = unlimited().limit_cpu_prepared_bytes(one);
    let passes = silhouette_passes(|| {
        let prepared = PreparedScene::new_cached(&new, budget, &mut cache).unwrap();
        assert_eq!(prepared.cpu_bytes(), one);
    });
    assert_eq!(
        passes,
        new.bodies().len(),
        "decided without a second attempt"
    );
    assert!(holds_exactly(&cache, &new));

    // One byte less is refused, and the cache still serves the scene it was built for.
    let kept = cache.cpu_bytes();
    let short = unlimited().limit_cpu_prepared_bytes(one - 1);
    assert!(matches!(
        PreparedScene::new_cached(&old, short, &mut cache),
        Err(RenderError::Budget("CPU preparation"))
    ));
    assert_eq!(cache.cpu_bytes(), kept);
    assert!(holds_exactly(&cache, &new));
}

#[test]
fn geometry_the_scene_still_uses_is_never_released_to_make_room() {
    let [old, new] = edited_generations();
    let mixed = scene_of(3, vec![old.bodies()[0].clone(), new.bodies()[1].clone()]);
    let together = PreparedScene::new_cached(&mixed, unlimited(), &mut cache_of(&old).0).unwrap();
    let (mut cache, _) = cache_of(&old);
    let sphere = cache.geometries[0].clone();
    let budget = unlimited().limit_cpu_prepared_bytes(together.cpu_bytes() - 1);
    let prepared = PreparedScene::new_cached(&mixed, budget, &mut cache).unwrap();
    assert!(Arc::ptr_eq(&prepared.bodies[0].1.geometry, &sphere));
    assert!(holds_exactly(&cache, &mixed));
}
