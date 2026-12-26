#pragma once

#include <BRep_Tool.hxx>
#include <TopExp_Explorer.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>

#include "kernel/validation/ShapeAudit.h"

namespace boolean_fixture {

// Pinned OCCT 8.0.1 produces one extra INTERNAL edge in the same patch
// of the Common and both Unions on Linux x86-64. Select the exact raw
// census by build target, never by what the operation happened to return.
#if defined(__linux__) && defined(__x86_64__)
constexpr int common_open = 4;
constexpr int subset_open = 6;
constexpr int union_open = 7;
constexpr int union_interferences = 0;
#else
constexpr int common_open = 3;
constexpr int subset_open = 5;
constexpr int union_open = 6;
constexpr int union_interferences = 1;
#endif

// Independently account for every open edge. A tear in the material
// boundary must fail even if the total still matches the raw census.
inline bool only_auxiliary_open(const TopoDS_Shape& raw,
                                const onecad::kernel::validation::PublicationDecision& decision,
                                int expected) {
    const auto& evidence = decision.evidence;
    if (decision.publishable() || decision.reason_code != "PUBLICATION_OPEN_MANIFOLD" ||
        !evidence.manifold_checked || !evidence.self_interference_checked ||
        evidence.solid_count != 1 || evidence.non_manifold_edge_count != 0 ||
        evidence.open_edge_count != expected) return false;

    TopTools_IndexedMapOfShape internal, boundary;
    for (TopExp_Explorer edge(raw, TopAbs_EDGE); edge.More(); edge.Next()) {
        const auto& use = edge.Current();
        if (BRep_Tool::Degenerated(TopoDS::Edge(use))) continue;
        if (use.Orientation() == TopAbs_INTERNAL) {
            if (boundary.Contains(use) || internal.Contains(use)) return false;
            internal.Add(use);
        } else {
            if (internal.Contains(use) || use.Orientation() == TopAbs_EXTERNAL) return false;
            boundary.Add(use);
        }
    }
    return internal.Extent() == expected;
}

}  // namespace boolean_fixture
