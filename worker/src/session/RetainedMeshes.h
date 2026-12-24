// RetainedMeshes.h — meshes a plan built but could not put in its reply.
//
// ExecutePlan meshes every body, then omits each blob over the transport limits
// (SCHEMA §5.2/§7.2). Rust fetches those with `Tessellate` right after the accept,
// which used to run the whole mesher again — the slowest and most memory-hungry step
// for exactly the largest bodies. The omitted mesh waits here for that one fetch.
//
// Lives on the `ScratchJob`, moves to the `Session` when the job is accepted, and is
// emptied by a hit, a discard, the next plan, and open/close/reset.
#pragma once

#include <cstddef>
#include <cstdint>
#include <map>
#include <optional>
#include <string>
#include <vector>

#include <TopoDS_Shape.hxx>

#include "kernel/validation/ShapeState.h"
#include "session/BodyStore.h"
#include "tess/Tessellate.h"

namespace onecad::session {

// Everything a MESH1 blob is a function of. Minted ids and face colors are written
// INTO the blob, so a bind between the plan and the fetch makes another mesh.
struct MeshKey {
    TopoDS_Shape shape;
    std::string body_id;
    std::string lod;
    bool include_edges = true;
    std::map<std::string, std::string> minted_ids;  // topoKey → elementId
    std::vector<std::uint32_t> face_colors;
};

MeshKey mesh_key(const BodyRecord& body, const std::string& lod, bool include_edges,
                 const elementmap::ElementMapPartition& partition);

class RetainedMeshes {
public:
    // Room for a few very dense bodies. The embedded worker shares the app's memory
    // on iPad, so it holds less and meshes the rest again.
#ifdef ONECAD_WORKER_LIBRARY
    static constexpr std::size_t kMaxBytes = 16u << 20;
#else
    static constexpr std::size_t kMaxBytes = 64u << 20;
#endif

    RetainedMeshes() = default;
    explicit RetainedMeshes(std::size_t max_bytes) : max_bytes_(max_bytes) {}

    // Hold a complete mesh. False ⇒ it did not fit, and the fetch meshes the body.
    bool keep(MeshKey key, tess::BodyMesh mesh);

    // Hand out, and forget, the mesh `key` asks for. A held mesh of the same body and
    // tier that no longer matches can never match again, so it is dropped too.
    std::optional<tess::BodyMesh> take(const MeshKey& key);

    void clear();

    bool empty() const { return meshes_.empty(); }
    std::size_t size() const { return meshes_.size(); }
    std::size_t bytes() const { return bytes_; }

private:
    struct Held {
        MeshKey key;
        kernel::validation::ShapeState state;  // meshing reads tolerances through the bbox
        tess::BodyMesh mesh;
    };

    std::size_t max_bytes_ = kMaxBytes;
    std::size_t bytes_ = 0;  // MESH1 bytes held
    std::vector<Held> meshes_;
};

}  // namespace onecad::session
