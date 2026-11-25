//! ST's open pin data (Pass 29): the MCU XML (`mcu/<RefName>.xml`, pin
//! position, name, type and signals; `st-open-pin-data-f072c-g0b1c-g431c`)
//! and the GPIO IP XML (`mcu/IP/GPIO-<version>_Modes.xml`, the alternate
//! function number of each pin signal; `st-open-pin-data-gpio-stm32f052-v1-0`).
//! Source: https://github.com/STMicroelectronics/STM32_open_pin_data
//! (BSD-3-Clause). The files are read from the paths the intent names;
//! nothing is bundled.
//!
//! The XML is regular (double-quoted attributes, no CDATA), so a small tag
//! scanner reads it; no XML dependency.

use std::collections::BTreeMap;

/// One package pin.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StPin {
    /// `Position`: the pad number on the package (LQFP/QFN) or ball name.
    pub position: String,
    /// `Name` as ST writes it, e.g. `PC14-OSC32_IN` or `PA11 [PA9]`.
    pub name: String,
    /// The port pin, e.g. `PC14`: the name up to the first `-`, ` ` or `[`.
    pub port_pin: String,
    /// `Type`: `I/O`, `Power`, `Reset`, `Boot`, …
    pub kind: String,
    /// Signals the pin can carry (`USART1_TX`, `GPIO`, …).
    pub signals: Vec<String>,
    /// Alternate-function number per signal, from the GPIO IP file.
    pub af: BTreeMap<String, u8>,
    /// I/O structure from the datasheet's pin table (`FT`, `FTf`, `TTa`, …).
    pub io_structure: Option<String>,
}

impl StPin {
    /// Why this pin must never take a moved net, from its type or its
    /// signals, by role and the same in every family (review Low 5):
    /// - not an I/O pin (power, reset, boot);
    /// - SWD: `SYS_SWDIO`/`SYS_SWCLK` (F0, G0), `SYS_JTMS-SWDIO`/`SYS_JTCK-SWCLK`
    ///   (F4), `DEBUG_JTMS-SWDIO`/`DEBUG_JTCK-SWCLK` (H5);
    /// - oscillator: `RCC_OSC_IN/OUT`, `RCC_OSC32_IN/OUT`;
    /// - USB data: `USB_DM`, `USB_DP`, `USB_OTG_FS_DM/DP`.
    ///
    /// JTAG-only and trace signals (JTDI, JTDO-SWO, NJTRST, TRACE*) do not
    /// protect a pin: with SWD they are GPIO, and a pin that carries them is
    /// protected by its net's name when it is used for them. A group's
    /// `allow_pads` waives this per pad, with a source.
    pub(crate) fn protected_reason(&self) -> Option<String> {
        if self.kind != "I/O" {
            return Some(format!("{} is a {} pin", self.name, self.kind));
        }
        let role = |s: &str| -> Option<&'static str> {
            let base = s;
            let swd = ["SYS_SWDIO", "SYS_SWCLK", "SYS_JTMS-SWDIO", "SYS_JTCK-SWCLK", "DEBUG_JTMS-SWDIO", "DEBUG_JTCK-SWCLK"];
            if swd.contains(&base) {
                Some("the SWD debug port")
            } else if ["RCC_OSC_IN", "RCC_OSC_OUT", "RCC_OSC32_IN", "RCC_OSC32_OUT"].contains(&base) {
                Some("an oscillator pin")
            } else if base == "USB_DM" || base == "USB_DP" || (base.starts_with("USB_OTG") && (base.ends_with("_DM") || base.ends_with("_DP"))) {
                Some("a USB data pin")
            } else {
                None
            }
        };
        self.signals.iter().find_map(|s| role(s).map(|r| format!("{} carries {s} ({r})", self.name)))
    }

    /// Whether the pin tolerates 5 V (`FT…`), when the datasheet was given.
    pub(crate) fn five_volt_tolerant(&self) -> Option<bool> {
        self.io_structure.as_deref().map(|s| s.starts_with("FT"))
    }

    pub(crate) fn has_signal(&self, signal: &str) -> bool {
        self.signals.iter().any(|s| s == signal)
    }
}

/// The pins of one MCU package.
#[derive(Debug, Clone, Default)]
pub(crate) struct PinData {
    pub ref_name: String,
    pub pins: Vec<StPin>,
    /// The GPIO IP file was given (AF numbers known).
    pub has_af: bool,
}

impl PinData {
    pub(crate) fn by_position(&self, position: &str) -> Option<&StPin> {
        self.pins.iter().find(|p| p.position == position)
    }

    /// Fill each pin's I/O structure from a datasheet's text.
    pub(crate) fn with_datasheet(mut self, text: &str) -> Result<Self, String> {
        let table = parse_io_structure(text);
        if table.is_empty() {
            return Err("no 'Pxn I/O <structure>' row found in the datasheet text".into());
        }
        for pin in &mut self.pins {
            pin.io_structure = table.get(&pin.port_pin).cloned();
        }
        Ok(self)
    }

    /// Parse the MCU XML and, when given, the GPIO IP XML.
    pub(crate) fn parse(mcu_xml: &str, gpio_xml: Option<&str>) -> Result<Self, String> {
        let mut out = PinData::default();
        let mut current: Option<StPin> = None;
        for tag in tags(mcu_xml) {
            match (tag.name, tag.end) {
                ("Mcu", false) => out.ref_name = tag.attr("RefName").unwrap_or_default().to_string(),
                ("Pin", false) => {
                    if let Some(pin) = current.take() {
                        out.pins.push(pin);
                    }
                    let name = tag.attr("Name").unwrap_or_default().to_string();
                    let pin = StPin {
                        position: tag.attr("Position").unwrap_or_default().to_string(),
                        port_pin: port_pin(&name),
                        name,
                        kind: tag.attr("Type").unwrap_or_default().to_string(),
                        signals: Vec::new(),
                        af: BTreeMap::new(),
                        io_structure: None,
                    };
                    if tag.self_closing {
                        out.pins.push(pin);
                    } else {
                        current = Some(pin);
                    }
                }
                ("Pin", true) => {
                    if let Some(pin) = current.take() {
                        out.pins.push(pin);
                    }
                }
                ("Signal", false) => {
                    if let (Some(pin), Some(signal)) = (current.as_mut(), tag.attr("Name")) {
                        pin.signals.push(signal.to_string());
                    }
                }
                ("Mcu", true) => break,
                _ => {}
            }
        }
        if let Some(pin) = current.take() {
            out.pins.push(pin);
        }
        if out.pins.is_empty() {
            return Err("no <Pin> in the MCU XML (is it ST's mcu/<RefName>.xml?)".into());
        }
        if let Some(gpio) = gpio_xml {
            let af = parse_gpio_af(gpio);
            if af.is_empty() {
                return Err("no GPIO_AF value in the GPIO IP XML (is it ST's mcu/IP/GPIO-…_Modes.xml?)".into());
            }
            for pin in &mut out.pins {
                if let Some(map) = af.get(&pin.port_pin) {
                    pin.af = map.iter().filter(|(s, _)| pin.signals.contains(s)).map(|(s, n)| (s.clone(), *n)).collect();
                }
            }
            out.has_af = true;
        }
        Ok(out)
    }
}

fn port_pin(name: &str) -> String {
    name.split(['-', ' ', '[', '/', '(']).next().unwrap_or(name).trim().to_string()
}

/// The I/O structure of each port pin from an ST datasheet's pin-definition
/// table as text (`pdftotext -layout`): rows read "… PA9 I/O FTf …". Checked
/// on DS9826 (STM32F072, `st-ds9826-stm32f072xb`: FT, FTf, TTa, TC) and
/// DS14258 (STM32H563, `st-ds14258-stm32h563`: FT_h, FT_fh, TT_a, …).
pub(crate) fn parse_io_structure(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let as_port_pin = |t: &str| -> Option<String> {
        let pin = port_pin(t);
        (pin.len() >= 3 && pin.starts_with('P') && pin.as_bytes()[1].is_ascii_uppercase() && pin[2..].chars().all(|c| c.is_ascii_digit())).then_some(pin)
    };
    for i in 1..tokens.len().saturating_sub(1) {
        if tokens[i] != "I/O" {
            continue;
        }
        let structure = tokens[i + 1].trim_end_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
        if !(["FT", "TT", "TC", "B"].iter().any(|p| structure.starts_with(p)) && structure.len() <= 8) {
            continue;
        }
        // The pin name sits just before "I/O", or (re-review Low: DS14258's
        // two-line rows, "PA13 (7)" above the pin numbers) a few tokens
        // before it, with only pin numbers, ball names and notes between.
        for j in (i.saturating_sub(24)..i).rev() {
            if tokens[j] == "I/O" {
                break;
            }
            if let Some(pin) = as_port_pin(tokens[j]) {
                out.entry(pin).or_insert_with(|| structure.to_string());
                break;
            }
        }
    }
    out
}

/// `GPIO_Pin Name` → signal → AF number, from `GPIO_AF<n>_<IP>` values.
fn parse_gpio_af(xml: &str) -> BTreeMap<String, BTreeMap<String, u8>> {
    let mut out: BTreeMap<String, BTreeMap<String, u8>> = BTreeMap::new();
    let mut pin: Option<String> = None;
    let mut signal: Option<String> = None;
    let mut in_af = false;
    for tag in tags(xml) {
        match (tag.name, tag.end) {
            ("GPIO_Pin", false) => pin = tag.attr("Name").map(port_pin),
            ("GPIO_Pin", true) => pin = None,
            ("PinSignal", false) => signal = tag.attr("Name").map(str::to_string),
            ("PinSignal", true) => signal = None,
            ("SpecificParameter", false) => in_af = tag.attr("Name") == Some("GPIO_AF"),
            ("SpecificParameter", true) => in_af = false,
            ("PossibleValue", false) if in_af => {
                let value = tag.text.trim();
                let number = value.strip_prefix("GPIO_AF").and_then(|rest| rest.split('_').next()).and_then(|n| n.parse::<u8>().ok());
                if let (Some(p), Some(s), Some(n)) = (&pin, &signal, number) {
                    out.entry(p.clone()).or_default().insert(s.clone(), n);
                }
            }
            _ => {}
        }
    }
    out
}

struct Tag<'a> {
    name: &'a str,
    end: bool,
    self_closing: bool,
    attrs: &'a str,
    /// Text after the tag up to the next `<`.
    text: &'a str,
}

impl<'a> Tag<'a> {
    fn attr(&self, key: &str) -> Option<&'a str> {
        let mut rest = self.attrs;
        while let Some(eq) = rest.find('=') {
            let name = rest[..eq].trim();
            let after = &rest[eq + 1..];
            let open = after.find('"')?;
            let value_start = &after[open + 1..];
            let close = value_start.find('"')?;
            if name == key {
                return Some(&value_start[..close]);
            }
            rest = &value_start[close + 1..];
        }
        None
    }
}

/// Tags in document order (comments, declarations and processing
/// instructions skipped).
fn tags(xml: &str) -> impl Iterator<Item = Tag<'_>> {
    let mut i = 0;
    std::iter::from_fn(move || loop {
        let start = i + xml[i..].find('<')?;
        let close = start + xml[start..].find('>')?;
        i = close + 1;
        let inner = &xml[start + 1..close];
        if inner.starts_with('?') || inner.starts_with('!') {
            continue;
        }
        let end = inner.starts_with('/');
        let body = inner.trim_start_matches('/');
        let self_closing = body.ends_with('/');
        let body = body.trim_end_matches('/');
        let (name, attrs) = body.split_once(char::is_whitespace).unwrap_or((body, ""));
        let text_end = xml[i..].find('<').map_or(xml.len(), |k| i + k);
        return Some(Tag { name, end, self_closing, attrs, text: &xml[i..text_end] });
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MCU: &str = r#"<?xml version="1.0"?>
<!-- Copyright (c) 2021 STMicroelectronics. -->
<Mcu Family="STM32F0" Package="LQFP48" RefName="STM32F072C(8-B)Tx" xmlns="http://dummy.com">
    <Pin Name="VBAT" Position="1" Type="Power"/>
    <Pin Name="PC14-OSC32_IN" Position="3" Type="I/O">
        <Signal Name="RCC_OSC32_IN"/>
        <Signal IOModes="Input,Output,Analog,EXTI" Name="GPIO"/>
    </Pin>
    <Pin Name="PA9" Position="30" Type="I/O">
        <Signal Name="TIM1_CH2"/>
        <Signal Name="USART1_TX"/>
        <Signal IOModes="Input,Output,Analog,EXTI" Name="GPIO"/>
    </Pin>
    <Pin Name="PA13" Position="34" Type="I/O">
        <Signal Name="SYS_SWDIO"/>
        <Signal Name="GPIO"/>
    </Pin>
    <Pin Name="PB6" Position="42" Type="I/O">
        <Signal Name="I2C1_SCL"/>
        <Signal Name="USART1_TX"/>
        <Signal Name="GPIO"/>
    </Pin>
</Mcu>"#;

    const GPIO: &str = r#"<IP Name="GPIO">
    <GPIO_Pin PortName="PA" Name="PA9">
        <SpecificParameter Name="GPIO_Pin"><PossibleValue>GPIO_PIN_9</PossibleValue></SpecificParameter>
        <PinSignal Name="TIM1_CH2"><SpecificParameter Name="GPIO_AF"><PossibleValue>GPIO_AF2_TIM1</PossibleValue></SpecificParameter></PinSignal>
        <PinSignal Name="USART1_TX">
            <SpecificParameter Name="GPIO_AF">
                <PossibleValue>GPIO_AF1_USART1</PossibleValue>
            </SpecificParameter>
        </PinSignal>
    </GPIO_Pin>
    <GPIO_Pin PortName="PB" Name="PB6">
        <PinSignal Name="USART1_TX"><SpecificParameter Name="GPIO_AF"><PossibleValue>GPIO_AF0_USART1</PossibleValue></SpecificParameter></PinSignal>
        <PinSignal Name="I2C1_SCL"><SpecificParameter Name="GPIO_AF"><PossibleValue>GPIO_AF1_I2C1</PossibleValue></SpecificParameter></PinSignal>
    </GPIO_Pin>
</IP>"#;

    #[test]
    fn pins_signals_and_alternate_functions_come_from_st_files() {
        let data = PinData::parse(MCU, Some(GPIO)).unwrap();
        assert_eq!(data.ref_name, "STM32F072C(8-B)Tx");
        assert_eq!(data.pins.len(), 5);
        let pa9 = data.by_position("30").unwrap();
        assert_eq!((pa9.port_pin.as_str(), pa9.af.get("USART1_TX")), ("PA9", Some(&1)));
        assert_eq!(data.by_position("42").unwrap().af.get("USART1_TX"), Some(&0));
        assert_eq!(data.by_position("3").unwrap().port_pin, "PC14");
        // Debug, oscillator and power pins never take a moved net.
        assert!(data.by_position("34").unwrap().protected_reason().unwrap().contains("SYS_SWDIO"));
        assert!(data.by_position("3").unwrap().protected_reason().is_some());
        assert!(data.by_position("1").unwrap().protected_reason().unwrap().contains("Power"));
        assert!(pa9.protected_reason().is_none());
        // Without the GPIO file: signals, no AF numbers.
        let bare = PinData::parse(MCU, None).unwrap();
        assert!(!bare.has_af && bare.by_position("30").unwrap().af.is_empty());
        assert!(PinData::parse("<IP/>", None).is_err());
        // Trace/JTAG-only signals do not protect a pin; SWD does, in every
        // family's naming.
        let h5 = r#"<Mcu RefName="H"><Pin Name="PA13(JTMS/SWDIO)" Position="72" Type="I/O"><Signal Name="DEBUG_JTMS-SWDIO"/></Pin><Pin Name="PA15(JTDI)" Position="77" Type="I/O"><Signal Name="DEBUG_JTDI"/></Pin><Pin Name="PE2" Position="1" Type="I/O"><Signal Name="DEBUG_TRACECLK"/></Pin></Mcu>"#;
        let h = PinData::parse(h5, None).unwrap();
        assert!(h.by_position("72").unwrap().protected_reason().unwrap().contains("SWD"));
        assert!(h.by_position("77").unwrap().protected_reason().is_none());
        assert_eq!(h.by_position("77").unwrap().port_pin, "PA15");
        assert!(h.by_position("1").unwrap().protected_reason().is_none());
    }

    #[test]
    fn io_structure_comes_from_the_datasheet_pin_table() {
        let text = " L2  23  G2  14  10  F6  PA0  I/O  TTa  -  COMP1_OUT\n  PA9  I/O  FTf  -  USART1_TX\n PB6 I/O FTf - I2C1_SCL\n PA4 I/O TT_a - x\n PA10 I/O FT_h - y";
        let t = parse_io_structure(text);
        assert_eq!(t.get("PA0").map(String::as_str), Some("TTa"));
        assert_eq!(t.get("PA9").map(String::as_str), Some("FTf"));
        assert_eq!(t.get("PA4").map(String::as_str), Some("TT_a"));
        assert_eq!(t.get("PA10").map(String::as_str), Some("FT_h"));
        let data = PinData::parse(MCU, None).unwrap().with_datasheet(text).unwrap();
        assert_eq!(data.by_position("30").unwrap().five_volt_tolerant(), Some(true));
        // The real datasheets in the doc DB, when present.
        for (file, pin, want) in [("st-ds9826-stm32f072xb.txt", "PB6", "FTf"), ("st-ds9826-stm32f072xb.txt", "PA2", "TTa"), ("st-ds14258-stm32h563.txt", "PA8", "FT_fh"), ("st-ds14258-stm32h563.txt", "PA13", "FT")] {
            if let Ok(t) = std::fs::read_to_string(std::path::Path::new("/home/ubuntu/Projects/kicad/docs/text").join(file)) {
                assert_eq!(parse_io_structure(&t).get(pin).map(String::as_str), Some(want), "{file} {pin}");
            }
        }
    }

    #[test]
    fn the_real_st_files_parse() {
        // The doc DB copies of ST's files for the benchmark MCU, when present.
        let root = std::path::Path::new("/home/ubuntu/Projects/kicad/docs/raw");
        let (Ok(mcu), Ok(gpio)) = (
            std::fs::read_to_string(root.join("st-open-pin-data-f072c-g0b1c-g431c.xml")),
            std::fs::read_to_string(root.join("st-open-pin-data-gpio-stm32f052-v1-0.xml")),
        ) else {
            return;
        };
        // The DB file holds three MCUs one after another; the first is the F072.
        let first = &mcu[..mcu.find("</Mcu>").unwrap() + 6];
        let data = PinData::parse(first, Some(&gpio)).unwrap();
        assert_eq!(data.ref_name, "STM32F072C(8-B)Tx");
        let tx: Vec<(String, u8)> = data.pins.iter().filter_map(|p| p.af.get("USART1_TX").map(|n| (p.port_pin.clone(), *n))).collect();
        assert_eq!(tx, vec![("PA9".to_string(), 1), ("PB6".to_string(), 0)]);
    }
}
