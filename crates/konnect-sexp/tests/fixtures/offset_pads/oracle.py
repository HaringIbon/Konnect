"""Place stock offset-pad footprints on a board with pcbnew (KiCad 10.0.8),
save it, and print KiCad's own ShapePos / hole / effective polygon bbox per pad."""
import pcbnew, json, sys
out_board, out_json = sys.argv[1], sys.argv[2]
board = pcbnew.BOARD()
places = [("Package_TO_SOT_THT", "TO-92_HandSolder", "Q1", 20.0, 20.0, 0.0),
          ("Package_TO_SOT_THT", "TO-92_HandSolder", "Q2", 40.0, 20.0, 90.0),
          ("Package_TO_SOT_THT", "TO-92_HandSolder", "Q3", 60.0, 20.0, 30.0),
          ("Module", "RaspberryPi_Pico_SMD", "U1", 50.0, 60.0, 0.0),
          ("Module", "RaspberryPi_Pico_SMD", "U2", 120.0, 60.0, -90.0)]
for lib, name, ref, x, y, rot in places:
    fp = pcbnew.FootprintLoad(f"/usr/share/kicad/footprints/{lib}.pretty", name)
    fp.SetReference(ref)
    fp.SetPosition(pcbnew.VECTOR2I(pcbnew.FromMM(x), pcbnew.FromMM(y)))
    fp.SetOrientationDegrees(rot)
    board.Add(fp)
pcbnew.SaveBoard(out_board, board)
rows = []
for fp in board.GetFootprints():
    for pad in fp.Pads():
        if not any(pad.IsOnLayer(l) for l in (pcbnew.F_Cu, pcbnew.B_Cu)):
            continue
        sp = pad.ShapePos(pcbnew.F_Cu if pad.IsOnLayer(pcbnew.F_Cu) else pcbnew.B_Cu)
        pos = pad.GetPosition()
        layer = pcbnew.F_Cu if pad.IsOnLayer(pcbnew.F_Cu) else pcbnew.B_Cu
        poly = pad.GetEffectivePolygon(layer, pcbnew.ERROR_INSIDE)
        bb = poly.BBox()
        hole = None
        if pad.GetDrillSize().x > 0:
            h = pad.GetEffectiveHoleShape()
            seg = h.GetSeg()
            hole = [pcbnew.ToMM(seg.A.x), pcbnew.ToMM(seg.A.y), pcbnew.ToMM(seg.B.x), pcbnew.ToMM(seg.B.y), pcbnew.ToMM(h.GetWidth()) / 2]
        rows.append({"ref": fp.GetReference(), "pad": pad.GetNumber(), "pos": [pcbnew.ToMM(pos.x), pcbnew.ToMM(pos.y)],
                     "shape_pos": [pcbnew.ToMM(sp.x), pcbnew.ToMM(sp.y)],
                     "bbox": [pcbnew.ToMM(bb.GetLeft()), pcbnew.ToMM(bb.GetTop()), pcbnew.ToMM(bb.GetRight()), pcbnew.ToMM(bb.GetBottom())],
                     "hole": hole})
json.dump(rows, open(out_json, "w"), indent=0)
print(len(rows), "pads")
