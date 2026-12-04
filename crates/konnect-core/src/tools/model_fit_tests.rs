use super::*;

#[test]
#[ignore]
fn debug_dump_contacts() {
    let p = std::env::var("DUMP_STEP").unwrap();
    let shape = step::read_shape(&std::fs::read_to_string(&p).unwrap()).unwrap();
    let (cs, seat) = fit::contacts(&shape, Side::Front);
    eprintln!("seat {seat:?} faces {} edges {}", shape.faces.len(), shape.edges.len());
    for c in cs {
        eprintln!("{:?} {:.3},{:.3} .. {:.3},{:.3}", c.kind, c.bbox.x0, c.bbox.y0, c.bbox.x1, c.bbox.y1);
    }
}
