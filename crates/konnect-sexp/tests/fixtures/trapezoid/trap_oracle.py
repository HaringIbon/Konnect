"""KiCad 10.0.8 pcbnew: effective copper polygons of trapezoid and custom pads
(reviewer's oracle for item 2). Writes trap_board.kicad_pcb and trap_kicad.json."""
import pcbnew, json, sys
out_board, out_json = sys.argv[1], sys.argv[2]
board = pcbnew.BOARD()
def fp_with(ref, x, y, rot):
    fp = pcbnew.FOOTPRINT(board)
    fp.SetReference(ref)
    fp.SetPosition(pcbnew.VECTOR2I(pcbnew.FromMM(x), pcbnew.FromMM(y)))
    board.Add(fp)
    return fp
cases = []
# Trapezoids: delta along y, delta along x, rotated, with an offset
for i, (dx, dy, prot, frot, off) in enumerate([(0, 0.4, 0, 0, (0, 0)), (0.4, 0, 0, 0, (0, 0)), (0, 0.4, 30, 0, (0, 0)), (0, 0.4, 0, 90, (0.3, 0.2)), (0.3, 0, 45, 30, (0, 0.5))]):
    fp = fp_with(f"T{i}", 10 + 10 * i, 10, 0)
    pad = pcbnew.PAD(fp)
    pad.SetNumber("1")
    pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
    pad.SetShape(pcbnew.F_Cu, pcbnew.PAD_SHAPE_TRAPEZOID)
    pad.SetSize(pcbnew.F_Cu, pcbnew.VECTOR2I(pcbnew.FromMM(2), pcbnew.FromMM(1)))
    pad.SetDelta(pcbnew.F_Cu, pcbnew.VECTOR2I(pcbnew.FromMM(dx), pcbnew.FromMM(dy)))
    pad.SetOffset(pcbnew.F_Cu, pcbnew.VECTOR2I(pcbnew.FromMM(off[0]), pcbnew.FromMM(off[1])))
    ls = pcbnew.LSET(); ls.AddLayer(pcbnew.F_Cu)
    pad.SetLayerSet(ls)
    fp.Add(pad)
    pad.SetFPRelativePosition(pcbnew.VECTOR2I(0, 0))
    fp.SetOrientationDegrees(frot)
    pad.SetOrientationDegrees(prot + frot)
# A custom pad: rect anchor + an L-shaped polygon primitive
fp = fp_with("C1", 10, 40, 0)
pad = pcbnew.PAD(fp)
pad.SetNumber("1")
pad.SetAttribute(pcbnew.PAD_ATTRIB_SMD)
pad.SetShape(pcbnew.F_Cu, pcbnew.PAD_SHAPE_CUSTOM)
pad.SetAnchorPadShape(pcbnew.F_Cu, pcbnew.PAD_SHAPE_RECTANGLE)
pad.SetSize(pcbnew.F_Cu, pcbnew.VECTOR2I(pcbnew.FromMM(0.5), pcbnew.FromMM(0.5)))
ls = pcbnew.LSET(); ls.AddLayer(pcbnew.F_Cu)
pad.SetLayerSet(ls)
pts = [(0, 0), (3, 0), (3, 0.6), (0.6, 0.6), (0.6, 3), (0, 3)]
v = pcbnew.VECTOR_VECTOR2I()
for (a, b) in pts:
    v.append(pcbnew.VECTOR2I(pcbnew.FromMM(a), pcbnew.FromMM(b)))
pad.AddPrimitivePoly(pcbnew.F_Cu, v, 0, True)
fp.Add(pad)
pcbnew.SaveBoard(out_board, board)
rows = []
for fp in board.GetFootprints():
    for pad in fp.Pads():
        poly = pad.GetEffectivePolygon(pcbnew.F_Cu, pcbnew.ERROR_INSIDE)
        outline = poly.Outline(0)
        pts = [(pcbnew.ToMM(outline.CPoint(i).x), pcbnew.ToMM(outline.CPoint(i).y)) for i in range(outline.PointCount())]
        bb = poly.BBox()
        rows.append({"ref": fp.GetReference(), "shape_pos": [pcbnew.ToMM(pad.ShapePos(pcbnew.F_Cu).x), pcbnew.ToMM(pad.ShapePos(pcbnew.F_Cu).y)],
                     "orient": pad.GetOrientationDegrees(), "poly": pts, "area_mm2": poly.Area() / 1e12,
                     "bbox": [pcbnew.ToMM(bb.GetLeft()), pcbnew.ToMM(bb.GetTop()), pcbnew.ToMM(bb.GetRight()), pcbnew.ToMM(bb.GetBottom())]})
json.dump(rows, open(out_json, "w"), indent=1)
print(len(rows), "pads")
