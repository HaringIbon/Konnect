"""Two boards for the package check (review G-M2), saved by KiCad 10.0.8's
pcbnew Python: a GND pour on F.Cu and a SIG track through it.
current.kicad_pcb: the track exists when the zone is filled (the fill clears it).
stale.kicad_pcb: the zone is filled first, the track added after (no refill),
as a saved-file track move leaves it."""
import pcbnew, sys

def board(track_before_fill):
    b = pcbnew.BOARD()
    for net in ("GND", "SIG"):
        b.Add(pcbnew.NETINFO_ITEM(b, net))
    nets = b.GetNetsByName()
    rect = pcbnew.PCB_SHAPE(b)
    rect.SetShape(pcbnew.SHAPE_T_RECT)
    rect.SetStart(pcbnew.VECTOR2I(0, 0))
    rect.SetEnd(pcbnew.VECTOR2I(pcbnew.FromMM(30), pcbnew.FromMM(30)))
    rect.SetLayer(pcbnew.Edge_Cuts)
    b.Add(rect)
    zone = pcbnew.ZONE(b)
    zone.SetLayer(pcbnew.F_Cu)
    zone.SetNet(nets["GND"])
    outline = zone.Outline()
    outline.NewOutline()
    for x, y in ((2, 2), (28, 2), (28, 28), (2, 28)):
        outline.Append(pcbnew.FromMM(x), pcbnew.FromMM(y))
    b.Add(zone)
    def track():
        t = pcbnew.PCB_TRACK(b)
        t.SetStart(pcbnew.VECTOR2I(pcbnew.FromMM(5), pcbnew.FromMM(15)))
        t.SetEnd(pcbnew.VECTOR2I(pcbnew.FromMM(25), pcbnew.FromMM(15)))
        t.SetWidth(pcbnew.FromMM(0.25))
        t.SetLayer(pcbnew.F_Cu)
        t.SetNet(nets["SIG"])
        b.Add(t)
    if track_before_fill:
        track()
    pcbnew.ZONE_FILLER(b).Fill(b.Zones())
    if not track_before_fill:
        track()
    return b

out = sys.argv[1]
pcbnew.SaveBoard(f"{out}/current.kicad_pcb", board(True))
pcbnew.SaveBoard(f"{out}/stale.kicad_pcb", board(False))
