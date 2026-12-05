//! Review chunk E: assign_lcsc_parts counterexamples.
use super::*;

fn seed(dir: &Path) -> PathBuf {
    let db = dir.join("jlc.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE components (LCSC TEXT, MFR_Part TEXT, Package TEXT, Manufacturer TEXT, Library_Type TEXT, Description TEXT, Datasheet TEXT, Price REAL, Stock INTEGER, Category TEXT);
         INSERT INTO components VALUES
          ('C14663','CC0603KRX7R9BB104','0603','YAGEO','Basic','100nF 50V X7R ±10%','',0.001,34000000,''),
          ('C1591','CL10B104KO8NNNC','0603','SAMSUNG','Basic','100nF 16V X7R ±10%','',0.0008,9000000,''),
          ('C165948','TYPE-C-31-M-12','SMD','HRO','Extended','USB-C 16P','',0.2,200000,'');",
    )
    .unwrap();
    db
}

/// E-M3: two explicit choices for two references of one BOM line: the first
/// found is applied to the whole line, the second is dropped without a word.
#[test]
fn review_e_explicit_choices_for_two_refs_of_one_line() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings { db: seed(dir.path()), boards: 1, prefer_basic: true, overwrite: false };
    let line = Line { references: vec!["C1".into(), "C2".into()], value: "100n".into(), footprint: "Capacitor_SMD:C_0603_1608Metric".into(), mpn: None, lcsc: None, confirmed: None };
    let mut o = BTreeMap::new();
    o.insert("C1".to_string(), "C14663".to_string());
    o.insert("C2".to_string(), "C1591".to_string());
    let d = decide(&line, &o, &settings).unwrap();
    eprintln!("{d:#}");
    assert!(d["status"] != "assign" || d["lcsc"] != "C14663" || d["references"].as_array().unwrap().len() != 2, "C2 gets C14663 although the caller chose C1591 for it");
}

/// E-L: a footprint with no known LCSC package: the package is not checked,
/// and the line says nothing about it.
#[test]
fn review_e_unknown_footprint_package_check_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    let settings = Settings { db: seed(dir.path()), boards: 1, prefer_basic: true, overwrite: false };
    // A 0603 capacitor number given for a USB-C connector line.
    let line = Line { references: vec!["J1".into()], value: "USB_C".into(), footprint: "Connector_USB:USB_C_Receptacle_HRO_TYPE-C-31-M-12".into(), mpn: None, lcsc: None, confirmed: None };
    let mut o = BTreeMap::new();
    o.insert("J1".to_string(), "C14663".to_string());
    let d = decide(&line, &o, &settings).unwrap();
    eprintln!("{d:#}");
    assert_ne!(d["status"], "assign", "a 100nF capacitor accepted for a USB-C connector");
}
