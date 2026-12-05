//! Review chunk E (rust-full-review): counterexamples for the pin-swap tools.
use super::*;
use crate::tools::design_intent::{PinDataFiles, SwapGroup};

fn intent_with(groups: Vec<SwapGroup>) -> crate::tools::design_intent::DesignIntent {
    crate::tools::design_intent::DesignIntent { schema: 1, swap_groups: groups, ..Default::default() }
}

fn model_of(text: &str, intent: &crate::tools::design_intent::DesignIntent) -> BoardModel {
    BoardModel::read_with_intent(&konnect_sexp::parse_sexp(text).unwrap(), intent)
}

/// One part U9 with `n` pads in a row, pad i carries net /S<i>.
fn row_board(n: usize) -> String {
    let pads: String = (1..=n).map(|i| format!("(pad \"{i}\" smd rect (at {} 0) (size 0.4 1) (layers \"F.Cu\") (net \"/S{i}\") (uuid \"p{i}\"))", i as f64 * 0.8)).collect();
    format!("(kicad_pcb (version 20260206) (generator \"pcbnew\") (layers (0 \"F.Cu\" signal) (2 \"B.Cu\" signal) (25 \"Edge.Cuts\" user)) (gr_rect (start -5 -5) (end 30 5) (layer \"Edge.Cuts\")) (footprint \"Row\" (layer \"F.Cu\") (at 0 0) (property \"Reference\" \"U9\") {pads}))")
}

/// E-M1: a gpio group and a peripheral group on the same MCU overlap (the
/// real stm32_nrf_module intent does: stm_gpio and stm_uart share pads
/// 10-13, 21, 22, 30, 31, 38). A net the peripheral group binds to
/// USART1_TX is movable by the gpio group to a pin without USART1_TX, and
/// validate() accepts it.
#[test]
fn review_e_gpio_group_moves_a_peripheral_net_off_its_function() {
    let dir = tempfile::tempdir().unwrap();
    // Pad 1 = PA9 (USART1_TX), pad 2 = PC13 (GPIO only), pad 3 = PB6 (USART1_TX), pad 4 = PB7.
    std::fs::write(
        dir.path().join("mcu.xml"),
        r#"<Mcu RefName="T"><Pin Name="PA9" Position="1" Type="I/O"><Signal Name="USART1_TX"/><Signal Name="GPIO"/></Pin><Pin Name="PC13" Position="2" Type="I/O"><Signal Name="GPIO"/></Pin><Pin Name="PB6" Position="3" Type="I/O"><Signal Name="USART1_TX"/><Signal Name="GPIO"/></Pin><Pin Name="PB7" Position="4" Type="I/O"><Signal Name="GPIO"/></Pin></Mcu>"#,
    )
    .unwrap();
    let text = row_board(4);
    let files = PinDataFiles { mcu: "mcu.xml".into(), gpio: None, datasheet: None };
    let uart = SwapGroup {
        id: "uart".into(),
        kind: "peripheral".into(),
        part: "U9".into(),
        signals: [("/S1".to_string(), "USART1_TX".to_string())].into(),
        pin_data: Some(files.clone()),
        pads: vec!["1".into(), "3".into()],
        source: "review".into(),
        ..Default::default()
    };
    let gpio = SwapGroup { id: "gpio".into(), kind: "gpio".into(), part: "U9".into(), pads: vec!["1".into(), "2".into(), "4".into()], pin_data: Some(files), source: "review".into(), ..Default::default() };
    let intent = intent_with(vec![uart, gpio]);
    let model = model_of(&text, &intent);
    let p = prepare(&intent, &model, dir.path(), None);
    let g = p.domains.iter().find(|d| d.group.id == "gpio").unwrap();
    assert!(g.error.is_none(), "{:?}", g.error);
    let args = json!({"assignments": [{"pad": "U9.1", "net": "/S2", "group": "gpio"}, {"pad": "U9.2", "net": "/S1", "group": "gpio"}]});
    let r = validate(&args, &p.domains);
    assert!(r.is_err(), "/S1 (USART1_TX by the uart group) moved to PC13, which has no USART1_TX: accepted {:?}", r.map(|x| x.0));
}
