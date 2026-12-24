// RetainedMeshes.cpp — see RetainedMeshes.h.
#include "session/RetainedMeshes.h"

#include <algorithm>
#include <utility>

namespace onecad::session {

namespace {

bool same_request(const MeshKey& a, const MeshKey& b) {
    return a.body_id == b.body_id && a.lod == b.lod && a.include_edges == b.include_edges;
}

bool same_content(const MeshKey& a, const MeshKey& b) {
    return a.shape.IsEqual(b.shape) && a.minted_ids == b.minted_ids &&
           a.face_colors == b.face_colors;
}

}  // namespace

MeshKey mesh_key(const BodyRecord& body, const std::string& lod, bool include_edges,
                 const elementmap::ElementMapPartition& partition) {
    return MeshKey{body.geom,     body.id,
                   lod,           include_edges,
                   tess::minted_ids(&partition, body.id), body.face_colors};
}

bool RetainedMeshes::keep(MeshKey key, tess::BodyMesh mesh) {
    if (!mesh.ok || mesh.blob.size() > max_bytes_ - bytes_) return false;
    bytes_ += mesh.blob.size();
    kernel::validation::ShapeState state(key.shape);
    meshes_.push_back(Held{std::move(key), std::move(state), std::move(mesh)});
    return true;
}

std::optional<tess::BodyMesh> RetainedMeshes::take(const MeshKey& key) {
    const auto held = std::find_if(meshes_.begin(), meshes_.end(), [&](const Held& candidate) {
        return same_request(candidate.key, key);
    });
    if (held == meshes_.end()) return std::nullopt;
    std::optional<tess::BodyMesh> mesh;
    bytes_ -= held->mesh.blob.size();
    if (same_content(held->key, key) && held->state.holds_for(key.shape)) {
        mesh = std::move(held->mesh);
    }
    meshes_.erase(held);
    return mesh;
}

void RetainedMeshes::clear() {
    meshes_.clear();
    bytes_ = 0;
}

}  // namespace onecad::session
