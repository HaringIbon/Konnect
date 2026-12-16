//! Review fixes 3, item 9: tests for the cheap Lows of parts A-F fixed in
//! this round, one per Low.

use crate::tools::pass32_tests::{handler, raw};
use serde_json::json;

/// C-L7: the netclass pattern matcher is linear, not exponential in `*`.
#[test]
fn c_l7_a_star_heavy_netclass_pattern_matches_at_once() {
    use crate::tools::pcb_routing::glob_matches;
    let pattern = "*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b";
    let name = "a".repeat(40);
    let started = std::time::Instant::now();
    assert!(!glob_matches(pattern, &name));
    assert!(started.elapsed() < std::time::Duration::from_millis(200), "{:?}", started.elapsed());
    assert!(glob_matches("HV_*", "HV_IN") && glob_matches("/P?R/*", "/PWR/VBUS") && !glob_matches("GND", "GNDA"));
}

/// C-L0: delete_zones with an empty filter list deletes nothing and says
/// why; it never selects every zone.
#[tokio::test]
async fn c_l0_an_empty_zone_filter_is_refused() {
    let h = handler().await;
    for key in ["nets", "layers", "names"] {
        let r = raw(&h, 1, "delete_zones", json!({"board": "/nonexistent/x.kicad_pcb", key: [], "dry_run": false})).await;
        assert_eq!(r["isError"], true, "{key}: {r}");
        assert!(r.to_string().contains("empty") || r.to_string().contains("less than 1 item"), "{key}: {r}");
    }
}
