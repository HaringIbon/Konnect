"""KiCad 10.0.8 pcbnew: where oval drill slots are (review 2b2 L-5, R-M7).
Writes slot_board.kicad_pcb and slot_kicad.json: per pad the hole segment
ends (GetEffectiveHoleShape) and its radius."""
import pcbnew, json, sys
out_board, out_json = sys.argv[1], sys.argv[2]
board = pcbnew.BOARD()
cases = [  # (drill w, drill h, pad rot, fp rot, offset)
    (1.2, 0.6, 0, 0, (0, 0)), (0.6, 1.2, 0, 0, (0, 0)), (1.2, 0.6, 30, 0, (0, 0)),
    (0.6, 1.4, 0, 90, (0.3, 0.2)), (1.4, 0.6, 45, 30, (0, 0.5)), (0.8, 0.8, 0, 0, (0, 0)),
]
for i, (dw, dh, prot, frot, off) in enumerate(cases):
    fp = pcbnew.FOOTPRINT(board)
    fp.SetReference(f"S{i}")
    fp.SetPosition(pcbnew.VECTOR2I(pcbnew.FromMM(10 + 10 * i), pcbnew.FromMM(10)))
    board.Add(fp)
    pad = pcbnew.PAD(fp)
    pad.SetNumber("1")
    pad.SetAttribute(pcbnew.PAD_ATTRIB_PTH)
    pad.SetShape(pcbnew.F_Cu, pcbnew.PAD_SHAPE_OVAL)
    pad.SetSize(pcbnew.F_Cu, pcbnew.VECTOR2I(pcbnew.FromMM(dw + 1), pcbnew.FromMM(dh + 1)))
    pad.SetDrillShape(pcbnew.PAD_DRILL_SHAPE_OBLONG)
    pad.SetDrillSize(pcbnew.VECTOR2I(pcbnew.FromMM(dw), pcbnew.FromMM(dh)))
    pad.SetOffset(pcbnew.F_Cu, pcbnew.VECTOR2I(pcbnew.FromMM(off[0]), pcbnew.FromMM(off[1])))
    pad.SetLayerSet(pcbnew.PAD.PTHMask())
    fp.Add(pad)
    pad.SetFPRelativePosition(pcbnew.VECTOR2I(0, 0))
    fp.SetOrientationDegrees(frot)
    pad.SetOrientationDegrees(prot + frot)
pcbnew.SaveBoard(out_board, board)
rows = []
for fp in board.GetFootprints():
    for pad in fp.Pads():
        hole = pad.GetEffectiveHoleShape()
        seg = hole.GetSeg()
        rows.append({"ref": fp.GetReference(), "a": [pcbnew.ToMM(seg.A.x), pcbnew.ToMM(seg.A.y)], "b": [pcbnew.ToMM(seg.B.x), pcbnew.ToMM(seg.B.y)], "r": pcbnew.ToMM(hole.GetWidth()) / 2})
json.dump(rows, open(out_json, "w"), indent=1)
print(len(rows), "pads")
