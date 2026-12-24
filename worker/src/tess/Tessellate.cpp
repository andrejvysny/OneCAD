// Tessellate.cpp — see Tessellate.h.
#include "tess/Tessellate.h"

#include <algorithm>
#include <cmath>
#include <functional>
#include <map>

#include <BRepAdaptor_Curve.hxx>
#include <BRepBndLib.hxx>
#include <BRepBuilderAPI_Copy.hxx>
#include <Standard_Failure.hxx>
#include <BRepMesh_IncrementalMesh.hxx>
#include <BRep_Tool.hxx>
#include <Bnd_Box.hxx>
#include <GeomAdaptor_Curve.hxx>
#include <GeomAbs_CurveType.hxx>
#include <GeomAbs_Shape.hxx>
#include <Geom_OffsetCurve.hxx>
#include <IMeshData_Status.hxx>
#include <IMeshTools_Parameters.hxx>
#include <Poly_Triangle.hxx>
#include <Poly_Triangulation.hxx>
#include <TColStd_Array1OfReal.hxx>
#include <TopAbs_Orientation.hxx>
#include <TopExp.hxx>
#include <TopLoc_Location.hxx>
#include <TopTools_IndexedMapOfShape.hxx>
#include <TopoDS.hxx>
#include <TopoDS_Edge.hxx>
#include <TopoDS_Face.hxx>
#include <gp_Pnt.hxx>
#include <gp_Vec.hxx>

#include "tess/Mesh1.h"
#include "tess/EdgeMetadata.h"
#include "tess/SharedNodes.h"
#include "tess/SurfaceNormals.h"

namespace onecad::tess {

namespace km = onecad::kernel::elementmap;

namespace {

std::uint16_t lod_code(const std::string& lod) {
    if (lod == "fine") return 2;
    if (lod == "medium") return 1;
    return 0;  // coarse
}

// Display tessellation policy, in model units (mm for native documents).
//
// A relative-only deflection makes a small fillet on a large body visibly
// faceted. Keep the tier relationship, but clamp each tier to an absolute
// window. Fine is the committed display/export quality: its 5 degree angular
// cap controls round silhouettes even when the linear cap is reached.
void deflections(const std::string& lod, double diag, double& lin, double& ang) {
    double rel = 0.01;
    double min_lin = 0.01;
    double max_lin = 0.5;
    double a = 0.5;  // coarse: transient interaction quality
    if (lod == "medium") {
        rel = 0.0025;
        min_lin = 0.002;
        max_lin = 0.15;
        a = 0.21;
    } else if (lod == "fine") {
        rel = 0.0005;
        min_lin = 0.0001;
        max_lin = 0.05;
        a = 0.08726646259971647;  // 5 degrees
    }
    lin = std::clamp(diag * rel, min_lin, max_lin);
    ang = a;
}

double point_to_segment_distance(const gp_Pnt& point, const gp_Pnt& start,
                                 const gp_Pnt& end) {
    const gp_Vec segment(start, end);
    const double length_squared = segment.SquareMagnitude();
    if (length_squared <= 1e-24) return point.Distance(start);

    const gp_Vec from_start(start, point);
    const double t = std::clamp(from_start.Dot(segment) / length_squared, 0.0, 1.0);
    return point.Distance(start.Translated(segment.Multiplied(t)));
}

struct CurveSample {
    double parameter = 0.0;
    gp_Pnt point;
    gp_Vec tangent;
    bool has_tangent = false;
};

CurveSample sample_curve(const BRepAdaptor_Curve& curve, double parameter) {
    CurveSample sample;
    sample.parameter = parameter;
    try {
        curve.D1(parameter, sample.point, sample.tangent);
        sample.has_tangent = sample.tangent.SquareMagnitude() > 1e-24;
    } catch (...) {
        sample.point = curve.Value(parameter);
    }
    return sample;
}

bool exceeds_angular_deflection(const CurveSample& start, const CurveSample& end,
                                double angular_deflection) {
    if (!start.has_tangent || !end.has_tangent) return false;
    gp_Vec start_tangent = start.tangent;
    gp_Vec end_tangent = end.tangent;
    start_tangent.Normalize();
    end_tangent.Normalize();
    const double cosine = std::clamp(start_tangent.Dot(end_tangent), -1.0, 1.0);
    return std::acos(cosine) > angular_deflection;
}

// Parameters bounding the curve's natural intervals: knot spans of a spline (each
// one polynomial or rational piece), the whole range of any other curve.
std::vector<double> natural_breaks(const BRepAdaptor_Curve& curve) {
    const double first = curve.FirstParameter();
    const double last = curve.LastParameter();
    try {
        TColStd_Array1OfReal breaks(1, curve.NbIntervals(GeomAbs_CN) + 1);
        curve.Intervals(breaks, GeomAbs_CN);
        std::vector<double> out{first};
        for (int i = breaks.Lower() + 1; i < breaks.Upper(); ++i) {
            if (breaks(i) > out.back() && breaks(i) < last) out.push_back(breaks(i));
        }
        out.push_back(last);
        return out;
    } catch (const Standard_Failure&) {
        return {first, last};  // no interval query for this curve kind
    }
}

// End of a natural interval, with the tangent taken just inside it: the derivative
// AT a knot belongs to one side only, so a corner would otherwise look like a turn
// within the neighbouring interval and be halved down to the depth cap.
CurveSample sample_interval_end(const BRepAdaptor_Curve& curve, double end, double other) {
    CurveSample sample = sample_curve(curve, end);
    const CurveSample inside = sample_curve(curve, end + (other - end) * 1e-6);
    if (inside.has_tangent) {
        sample.tangent = inside.tangent;
        sample.has_tangent = true;
    }
    return sample;
}

bool has_degree(GeomAbs_CurveType type) {
    return type == GeomAbs_BSplineCurve || type == GeomAbs_BezierCurve;
}

// Degree that bounds how often one natural interval can cross a chord; 0 when the
// curve kind has none. An offset adds distance * normal to its basis: for a basis of
// degree d the normal varies, to leading order, with the squared slope, of degree
// 2(d-1). That is an estimate for steep curves, where the angular criterion splits.
int lobe_degree(const BRepAdaptor_Curve& curve) {
    if (has_degree(curve.GetType())) return curve.Degree();
    if (curve.GetType() != GeomAbs_OffsetCurve || !curve.Is3DCurve()) return 0;
    const GeomAdaptor_Curve basis(curve.Curve().OffsetCurve()->BasisCurve());
    if (!has_degree(basis.GetType())) return 0;
    return std::max(basis.Degree(), 2 * (basis.Degree() - 1));
}

// Interior probes per natural interval. A piece of degree d leaves its chord in at
// most d-1 lobes, so four probes per lobe cannot all land on crossings. Never fewer
// than seven, which is all a curve kind without a degree gets.
int interior_probes(const BRepAdaptor_Curve& curve) {
    return std::max(7, 4 * (lobe_degree(curve) - 1) - 1);
}

// Whether `sample` is too far from the chord start-end, or turned too far from
// either end of it.
bool leaves_chord(const CurveSample& sample, const CurveSample& start, const CurveSample& end,
                  double lin, double ang) {
    // A lobe peaks between probes: with four per lobe the nearest one still reads
    // cos(pi/8) = 0.92 of a sinusoidal peak, hence the margin. This is sampling, not
    // a certified enclosure.
    constexpr double kProbeMargin = 0.9;
    return point_to_segment_distance(sample.point, start.point, end.point) > kProbeMargin * lin ||
           exceeds_angular_deflection(start, sample, ang) ||
           exceeds_angular_deflection(sample, end, ang);
}

// Probes the parameter range from-to, within one natural interval, against the chord.
bool range_leaves_chord(const BRepAdaptor_Curve& curve, double from, double to,
                        const CurveSample& start, const CurveSample& end, double lin, double ang,
                        int probes) {
    for (int i = 1; i <= probes; ++i) {
        const double fraction = static_cast<double>(i) / (probes + 1);
        const CurveSample probe = sample_curve(curve, from + (to - from) * fraction);
        if (leaves_chord(probe, start, end, lin, ang)) return true;
    }
    return false;
}

bool span_needs_split(const BRepAdaptor_Curve& curve, const CurveSample& start,
                      const CurveSample& end, double lin, double ang, int probes) {
    return exceeds_angular_deflection(start, end, ang) ||
           range_leaves_chord(curve, start.parameter, end.parameter, start, end, lin, ang, probes);
}

// Whether the natural intervals breaks[lo]..breaks[hi] need more than one chord. Every
// interval gets its full probe count and both one-sided tangents at every inner knot,
// so a merged run is held to the same evidence as a single interval.
bool run_needs_split(const BRepAdaptor_Curve& curve, const std::vector<double>& breaks,
                     std::size_t lo, std::size_t hi, double lin, double ang, int probes) {
    const CurveSample start = sample_interval_end(curve, breaks[lo], breaks[lo + 1]);
    const CurveSample end = sample_interval_end(curve, breaks[hi], breaks[hi - 1]);
    if (exceeds_angular_deflection(start, end, ang)) return true;
    for (std::size_t i = lo; i < hi; ++i) {
        const double from = breaks[i], to = breaks[i + 1];
        if (leaves_chord(sample_interval_end(curve, from, to), start, end, lin, ang) ||
            leaves_chord(sample_interval_end(curve, to, from), start, end, lin, ang) ||
            range_leaves_chord(curve, from, to, start, end, lin, ang, probes)) {
            return true;
        }
    }
    return false;
}

// Sample edges to the same chordal and angular policy as BRepMesh. This avoids
// the old fixed 16-span outline, which visibly disagreed with Fine face meshes.
//
// A circular arc deviates most at its parameter midpoint, so that single probe is
// exact and arcs keep it. Any other curve can cross its chord at the midpoint with
// equal end tangents (a symmetric S), so it is probed throughout each natural interval
// (ONECAD-60). Runs of intervals are halved by knot index until one chord fits, so a
// dense spline costs points for its shape, not for its knots.
std::vector<gp_Pnt> sample_edge(const BRepAdaptor_Curve& curve, double lin,
                                double ang) {
    const bool circle = curve.GetType() == GeomAbs_Circle;
    const int probes = circle ? 0 : interior_probes(curve);
    std::vector<gp_Pnt> points;
    points.reserve(32);

    constexpr int kMaxDepth = 16;
    std::function<void(const CurveSample&, const CurveSample&, int)> subdivide;
    subdivide = [&](const CurveSample& start, const CurveSample& end, int depth) {
        const double midpoint_parameter = (start.parameter + end.parameter) * 0.5;
        const CurveSample midpoint = sample_curve(curve, midpoint_parameter);
        const bool needs_split =
            circle ? point_to_segment_distance(midpoint.point, start.point, end.point) > lin ||
                         exceeds_angular_deflection(start, end, ang)
                   : span_needs_split(curve, start, end, lin, ang, probes);
        if (needs_split && depth < kMaxDepth) {
            subdivide(start, midpoint, depth + 1);
            subdivide(midpoint, end, depth + 1);
            return;
        }
        points.push_back(end.point);
    };
    if (circle) {
        const CurveSample first = sample_curve(curve, curve.FirstParameter());
        points.push_back(first.point);
        subdivide(first, sample_curve(curve, curve.LastParameter()), 0);
        return points;
    }
    const std::vector<double> breaks = natural_breaks(curve);
    points.push_back(sample_curve(curve, breaks.front()).point);
    std::function<void(std::size_t, std::size_t)> subdivide_run;
    subdivide_run = [&](std::size_t lo, std::size_t hi) {
        if (hi - lo == 1) {
            subdivide(sample_interval_end(curve, breaks[lo], breaks[hi]),
                      sample_interval_end(curve, breaks[hi], breaks[lo]), 0);
        } else if (run_needs_split(curve, breaks, lo, hi, lin, ang, probes)) {
            const std::size_t middle = lo + (hi - lo) / 2;
            subdivide_run(lo, middle);
            subdivide_run(middle, hi);
        } else {
            points.push_back(sample_curve(curve, breaks[hi]).point);
        }
    };
    subdivide_run(0, breaks.size() - 1);
    return points;
}

bool topology_only_face(const TopoDS_Face& face) {
    TopTools_IndexedMapOfShape edges;
    TopExp::MapShapes(face, TopAbs_EDGE, edges);
    if (edges.IsEmpty()) return false;
    for (int i = 1; i <= edges.Extent(); ++i) {
        if (!BRep_Tool::Degenerated(TopoDS::Edge(edges(i)))) return false;
    }
    return true;
}

bool copied_topology_matches(const TopoDS_Shape& source, const TopoDS_Shape& copy,
                             const BRepBuilderAPI_Copy& copier) {
    for (const auto kind : {TopAbs_FACE, TopAbs_EDGE, TopAbs_VERTEX}) {
        TopTools_IndexedMapOfShape original, copied;
        TopExp::MapShapes(source, kind, original);
        TopExp::MapShapes(copy, kind, copied);
        if (original.Extent() != copied.Extent()) return false;
        for (int i = 1; i <= original.Extent(); ++i) {
            const auto mapped = copier.ModifiedShape(original(i));
            // History map values are canonical-forward; the actual copied row
            // carries the source orientation used for winding and adjacency.
            if (mapped.IsNull() || !mapped.IsSame(copied(i)) ||
                copied(i).Orientation() != original(i).Orientation()) return false;
            if (kind == TopAbs_VERTEX) {
                // OCCT bakes vertex locations into copied point coordinates.
                // Check exact world coordinates rather than location storage.
                const auto a = BRep_Tool::Pnt(TopoDS::Vertex(original(i)));
                const auto b = BRep_Tool::Pnt(TopoDS::Vertex(copied(i)));
                if (a.X() != b.X() || a.Y() != b.Y() || a.Z() != b.Z()) return false;
            } else if (!copied(i).Location().IsEqual(original(i).Location())) {
                return false;
            }
        }
    }
    return true;
}

TopoDS_Shape private_mesh_shape(const TopoDS_Shape& source) {
    if (source.IsNull()) return {};
    for (TopExp_Explorer faces(source, TopAbs_FACE); faces.More(); faces.Next()) {
        const auto face = TopoDS::Face(faces.Current());
        if (BRep_Tool::Surface(face).IsNull() && !topology_only_face(face)) return {};
    }
    try {
        // copyGeom=false shares polygonal caches even when copyMesh=false.
        // Meshing owns this complete copy; published snapshots stay untouched.
        BRepBuilderAPI_Copy copier(source, true, false);
        if (!copier.IsDone()) return {};
        const auto copy = copier.Shape();
        return copied_topology_matches(source, copy, copier) ? copy : TopoDS_Shape{};
    } catch (const Standard_Failure&) {
        return {};
    }
}

// Triangulate `shape` in place; false when the mesher did not finish. Single-threaded
// for determinism (Invariant 5).
//
// The constructor that takes a shape and a deflection already runs the mesher, so a
// `Perform()` after it meshed every body twice. Only this form runs it once.
//
// A repeat changes nothing after a clean pass. After one that reports a status it can:
// a face left bare is tried again over the edges its neighbours now have.
bool triangulate(const TopoDS_Shape& shape, double lin, double ang) {
    BRepMesh_IncrementalMesh mesher;
    mesher.SetShape(shape);
    IMeshTools_Parameters& parameters = mesher.ChangeParameters();
    parameters.Deflection = lin;
    parameters.Angle = ang;
    parameters.Relative = Standard_False;
    parameters.InParallel = Standard_False;
    mesher.Perform();
    if (mesher.GetStatusFlags() != IMeshData_NoError) mesher.Perform();
    return mesher.IsDone();
}

}  // namespace

// Empty without a partition.
std::map<std::string, std::string> minted_ids(const elementmap::ElementMapPartition* partition,
                                              const std::string& body_id) {
    std::map<std::string, std::string> out;
    if (!partition) return out;
    for (const elementmap::PartitionEntry* e : partition->entries_for_body(body_id)) {
        if (!e->topo_key.empty()) out[e->topo_key] = e->element_id;
    }
    return out;
}

BodyMesh tessellate_body(const TopoDS_Shape& source, const std::string& body_id,
                         const std::string& lod, bool include_edges,
                         const elementmap::ElementMapPartition* partition,
                         const std::vector<std::uint32_t>* face_colors) {
    BodyMesh out;
    out.body_id = body_id;
    const auto shape = private_mesh_shape(source);
    if (shape.IsNull()) return out;

    Bnd_Box box;
    BRepBndLib::Add(shape, box, false);
    double diag = 1.0;
    if (!box.IsVoid()) {
        Standard_Real xmin, ymin, zmin, xmax, ymax, zmax;
        box.Get(xmin, ymin, zmin, xmax, ymax, zmax);
        diag = gp_Pnt(xmin, ymin, zmin).Distance(gp_Pnt(xmax, ymax, zmax));
        out.body_id = body_id;
    }
    double lin = 0.1, ang = 0.5;
    deflections(lod, diag, lin, ang);

    // The ids/ordinal are threading-independent regardless (Invariant 5).
    if (!triangulate(shape, lin, ang)) return out;

    const std::map<std::string, std::string> ids = minted_ids(partition, body_id);
    auto label = [&](char prefix, int index) {
        const std::string topo = std::string(1, prefix) + ":" + std::to_string(index);
        auto it = ids.find(topo);
        if (it != ids.end()) return std::make_pair(it->second, true);
        return std::make_pair(topo, false);
    };

    Mesh1Input mi;
    mi.lod = lod_code(lod);
    mi.has_normals = true;

    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(shape, TopAbs_FACE, faces);

    SharedNodes shared_nodes(shape);
    std::uint32_t tri_cursor = 0;
    bool any_elementid = false;

    for (int fi = 1; fi <= faces.Extent(); ++fi) {
        const TopoDS_Face face = TopoDS::Face(faces(fi));
        TopLoc_Location loc;
        Handle(Poly_Triangulation) tri = BRep_Tool::Triangulation(face, loc);
        const std::uint32_t first_tri = tri_cursor;
        if (tri.IsNull() || tri->NbNodes() < 3 || tri->NbTriangles() < 1) {
            if (!topology_only_face(face)) return out;
            mi.face_ranges.emplace_back(first_tri, 0);  // face present, no triangles
            const auto lbl = label('f', fi);
            any_elementid = any_elementid || lbl.second;
            mi.face_ids.push_back(lbl.first);
            continue;
        }
        const gp_Trsf trsf = loc.Transformation();
        const bool reversed = (face.Orientation() == TopAbs_REVERSED);

        const std::uint32_t base = static_cast<std::uint32_t>(mi.positions.size() / 3);
        const int nb_nodes = tri->NbNodes();
        std::vector<gp_Pnt> pts(static_cast<std::size_t>(nb_nodes));
        for (int i = 1; i <= nb_nodes; ++i) {
            gp_Pnt p = tri->Node(i).Transformed(trsf);
            pts[static_cast<std::size_t>(i - 1)] = p;
        }
        shared_nodes.unify(face, tri, loc, pts);

        std::uint32_t face_tris = 0;
        for (int t = 1; t <= tri->NbTriangles(); ++t) {
            Standard_Integer n1, n2, n3;
            tri->Triangle(t).Get(n1, n2, n3);
            if (reversed) std::swap(n2, n3);  // outward winding
            mi.indices.push_back(base + static_cast<std::uint32_t>(n1 - 1));
            mi.indices.push_back(base + static_cast<std::uint32_t>(n2 - 1));
            mi.indices.push_back(base + static_cast<std::uint32_t>(n3 - 1));
            ++face_tris;
        }

        const std::vector<gp_Vec> normals = vertex_normals(face, tri, pts);
        for (int i = 0; i < nb_nodes; ++i) {
            mi.positions.push_back(static_cast<float>(pts[static_cast<std::size_t>(i)].X()));
            mi.positions.push_back(static_cast<float>(pts[static_cast<std::size_t>(i)].Y()));
            mi.positions.push_back(static_cast<float>(pts[static_cast<std::size_t>(i)].Z()));
            const gp_Vec& n = normals[static_cast<std::size_t>(i)];
            mi.normals.push_back(static_cast<float>(n.X()));
            mi.normals.push_back(static_cast<float>(n.Y()));
            mi.normals.push_back(static_cast<float>(n.Z()));
        }

        // Vertices are NOT shared across faces (each face owns its node set), so
        // normals belong to one face's surface and hard-split at every face boundary
        // (crease-split — mesh_format.md). Correct flat shading for planar prisms.
        mi.face_ranges.emplace_back(first_tri, face_tris);
        tri_cursor += face_tris;
        const auto lbl = label('f', fi);
        any_elementid = any_elementid || lbl.second;
        mi.face_ids.push_back(lbl.first);
    }

    // --- edges (polylines) ---
    if (include_edges) {
        mi.has_edges = true;
        TopTools_IndexedMapOfShape edges;
        TopExp::MapShapes(shape, TopAbs_EDGE, edges);
        std::vector<std::vector<TopoDS_Face>> incident_faces(edges.Extent());
        std::vector<std::vector<std::uint32_t>> incident_ordinals(edges.Extent());
        for (int fi = 1; fi <= faces.Extent(); ++fi) {
            TopTools_IndexedMapOfShape face_edges;
            TopExp::MapShapes(faces(fi), TopAbs_EDGE, face_edges);
            for (int i = 1; i <= face_edges.Extent(); ++i) {
                const int ei = edges.FindIndex(face_edges(i)) - 1;
                if (ei < 0) continue;
                incident_faces[ei].push_back(TopoDS::Face(faces(fi)));
                incident_ordinals[ei].push_back(static_cast<std::uint32_t>(fi - 1));
            }
        }
        for (int ei = 1; ei <= edges.Extent(); ++ei) {
            const TopoDS_Edge edge = TopoDS::Edge(edges(ei));
            mi.edge_classes.push_back(classify_edge(edge, incident_faces[ei - 1]));
            const auto& ordinals = incident_ordinals[ei - 1];
            mi.edge_face_ranges.emplace_back(static_cast<std::uint32_t>(mi.edge_faces.size()),
                                              static_cast<std::uint32_t>(ordinals.size()));
            mi.edge_faces.insert(mi.edge_faces.end(), ordinals.begin(), ordinals.end());
            const std::uint32_t first_point = static_cast<std::uint32_t>(mi.edge_positions.size() / 3);
            std::uint32_t point_count = 0;
            try {
                BRepAdaptor_Curve curve(edge);
                const std::vector<gp_Pnt> points =
                    (curve.GetType() == GeomAbs_Line)
                        ? std::vector<gp_Pnt>{curve.Value(curve.FirstParameter()),
                                              curve.Value(curve.LastParameter())}
                        : sample_edge(curve, lin, ang);
                for (const gp_Pnt& p : points) {
                    mi.edge_positions.push_back(static_cast<float>(p.X()));
                    mi.edge_positions.push_back(static_cast<float>(p.Y()));
                    mi.edge_positions.push_back(static_cast<float>(p.Z()));
                    ++point_count;
                }
            } catch (...) {
                // Non-samplable edge (degenerate) → zero-length polyline.
            }
            mi.edge_ranges.emplace_back(first_point, point_count);
            const auto lbl = label('e', ei);
            any_elementid = any_elementid || lbl.second;
            mi.edge_ids.push_back(lbl.first);
        }
    }

    mi.ids_have_elementids = any_elementid;

    // The face loop above pushed exactly one `face_ranges` entry per face of the
    // SAME `TopExp::MapShapes` map the caller indexed its colors by, so the two
    // vectors are index-aligned by construction. `encode_mesh1` re-checks the length
    // and drops the section on a mismatch rather than colouring the wrong faces.
    if (face_colors != nullptr && face_colors->size() == mi.face_ranges.size()) {
        mi.face_colors = *face_colors;
    }

    // bbox
    if (!box.IsVoid()) {
        Standard_Real xmin, ymin, zmin, xmax, ymax, zmax;
        box.Get(xmin, ymin, zmin, xmax, ymax, zmax);
        mi.bbox_min[0] = static_cast<float>(xmin);
        mi.bbox_min[1] = static_cast<float>(ymin);
        mi.bbox_min[2] = static_cast<float>(zmin);
        mi.bbox_max[0] = static_cast<float>(xmax);
        mi.bbox_max[1] = static_cast<float>(ymax);
        mi.bbox_max[2] = static_cast<float>(zmax);
    }

    out.triangle_count = static_cast<std::uint32_t>(mi.indices.size() / 3);
    out.blob = encode_mesh1(mi);
    out.ok = true;
    return out;
}

RawMesh tessellate_raw(const TopoDS_Shape& source, const std::string& lod) {
    RawMesh out;
    const auto shape = private_mesh_shape(source);
    if (shape.IsNull()) return out;

    Bnd_Box box;
    BRepBndLib::Add(shape, box, false);
    double diag = 1.0;
    if (!box.IsVoid()) {
        Standard_Real xmin, ymin, zmin, xmax, ymax, zmax;
        box.Get(xmin, ymin, zmin, xmax, ymax, zmax);
        diag = gp_Pnt(xmin, ymin, zmin).Distance(gp_Pnt(xmax, ymax, zmax));
    }
    double lin = 0.1, ang = 0.5;
    deflections(lod, diag, lin, ang);

    // Same params as tessellate_body, so the produced triangle set is identical.
    if (!triangulate(shape, lin, ang)) return out;

    TopTools_IndexedMapOfShape faces;
    TopExp::MapShapes(shape, TopAbs_FACE, faces);

    SharedNodes shared_nodes(shape);
    for (int fi = 1; fi <= faces.Extent(); ++fi) {
        const TopoDS_Face face = TopoDS::Face(faces(fi));
        TopLoc_Location loc;
        Handle(Poly_Triangulation) tri = BRep_Tool::Triangulation(face, loc);
        if (tri.IsNull() || tri->NbNodes() < 3 || tri->NbTriangles() < 1) {
            if (!topology_only_face(face)) return {};
            continue;
        }
        const gp_Trsf trsf = loc.Transformation();
        const bool reversed = (face.Orientation() == TopAbs_REVERSED);

        const std::uint32_t base = static_cast<std::uint32_t>(out.positions.size() / 3);
        const int nb_nodes = tri->NbNodes();
        std::vector<gp_Vec> accum(static_cast<std::size_t>(nb_nodes), gp_Vec(0, 0, 0));
        std::vector<gp_Pnt> pts(static_cast<std::size_t>(nb_nodes));
        for (int i = 1; i <= nb_nodes; ++i) pts[static_cast<std::size_t>(i - 1)] = tri->Node(i).Transformed(trsf);
        shared_nodes.unify(face, tri, loc, pts);

        for (int t = 1; t <= tri->NbTriangles(); ++t) {
            Standard_Integer n1, n2, n3;
            tri->Triangle(t).Get(n1, n2, n3);
            if (reversed) std::swap(n2, n3);  // outward winding
            const gp_Pnt& a = pts[static_cast<std::size_t>(n1 - 1)];
            const gp_Pnt& b = pts[static_cast<std::size_t>(n2 - 1)];
            const gp_Pnt& c = pts[static_cast<std::size_t>(n3 - 1)];
            gp_Vec normal = gp_Vec(a, b).Crossed(gp_Vec(a, c));  // area-weighted
            accum[static_cast<std::size_t>(n1 - 1)] += normal;
            accum[static_cast<std::size_t>(n2 - 1)] += normal;
            accum[static_cast<std::size_t>(n3 - 1)] += normal;
            out.indices.push_back(base + static_cast<std::uint32_t>(n1 - 1));
            out.indices.push_back(base + static_cast<std::uint32_t>(n2 - 1));
            out.indices.push_back(base + static_cast<std::uint32_t>(n3 - 1));
        }

        for (int i = 0; i < nb_nodes; ++i) {
            const gp_Pnt& p = pts[static_cast<std::size_t>(i)];
            out.positions.push_back(static_cast<float>(p.X()));
            out.positions.push_back(static_cast<float>(p.Y()));
            out.positions.push_back(static_cast<float>(p.Z()));
            gp_Vec n = accum[static_cast<std::size_t>(i)];
            if (n.Magnitude() > 1e-12) {
                n.Normalize();
            } else {
                n = gp_Vec(0, 0, 1);
            }
            out.normals.push_back(static_cast<float>(n.X()));
            out.normals.push_back(static_cast<float>(n.Y()));
            out.normals.push_back(static_cast<float>(n.Z()));
        }
    }

    out.triangle_count = static_cast<std::uint32_t>(out.indices.size() / 3);
    out.ok = true;
    return out;
}

}  // namespace onecad::tess
