//! Numbers, written the way btop does.

use crate::settings::Scale;

const UNITS: [&str; 7] = ["Byte", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
const DECIMAL_UNITS: [&str; 7] = ["Byte", "kB", "MB", "GB", "TB", "PB", "EB"];
const BITS: [&str; 7] = ["bit", "Kib", "Mib", "Gib", "Tib", "Pib", "Eib"];
const DECIMAL_BITS: [&str; 7] = ["bit", "kb", "Mb", "Gb", "Tb", "Pb", "Eb"];

/// Whether a thousand or 1024 of one unit are the next.
#[derive(Clone, Copy, Default)]
pub struct Sizes {
    pub decimal: bool,
    pub decimal_bits: bool,
}

/// Three digits, or four where the next unit begins at 1024. Cut off and not rounded.
/// Also says which unit that is.
fn digits(n: u64, decimal: bool) -> (String, usize) {
    let (step, next) = if decimal {
        (1000, 100_000)
    } else {
        (1024, 102_400)
    };
    let (mut hundredths, mut unit) = (u128::from(n) * 100, 0);
    while hundredths >= next && unit + 1 < UNITS.len() {
        hundredths /= step;
        unit += 1;
    }
    let (whole, part) = (hundredths / 100, hundredths % 100);
    let text = match whole {
        _ if unit == 0 => whole.to_string(),
        0..10 => format!("{whole}.{part:02}"),
        10..100 if !decimal => format!("{whole}.{}", part / 10),
        _ => whole.to_string(),
    };
    (text, unit)
}

impl Sizes {
    /// `62.4 GiB`
    pub fn whole(self, bytes: u64) -> String {
        let (n, unit) = digits(bytes, self.decimal);
        let units = if self.decimal { DECIMAL_UNITS } else { UNITS };
        format!("{n} {}", units[unit])
    }

    /// `62G`, in four columns at most.
    pub fn short(self, bytes: u64) -> String {
        let (n, mut unit) = digits(bytes, self.decimal);
        let value: f64 = n.parse().unwrap_or(0.0);
        let text = match value {
            v if v >= 1000.0 => {
                unit += 1;
                "1.0".into()
            }
            v if n.contains('.') && v < 9.95 => format!("{v:.1}"),
            v => format!("{v:.0}"),
        };
        let letter = UNITS.get(unit).map_or("", |u| &u[..1]);
        format!("{text}{letter}")
    }

    /// `78.5 MiB/s`
    pub fn rate(self, bytes: u64) -> String {
        format!("{}/s", self.whole(bytes))
    }

    /// `628 Mibps`
    pub fn bits(self, bytes: u64) -> String {
        let (n, unit) = digits(bytes.saturating_mul(8), self.decimal_bits);
        let units = if self.decimal_bits {
            DECIMAL_BITS
        } else {
            BITS
        };
        format!("{n} {}ps", units[unit])
    }
}

/// `01:44:16`, or `2d 03:10` from a day on.
pub fn elapsed(seconds: u64) -> String {
    let (d, h) = (seconds / 86400, seconds / 3600 % 24);
    let (m, s) = (seconds / 60 % 60, seconds % 60);
    if d > 0 {
        format!("{d}d {h:02}:{m:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

/// With three digits if it has that many: `0.52`, `24.5`, `108`.
pub fn three_digits(n: f64) -> String {
    match n {
        n if n < 9.995 => format!("{n:.2}"),
        n if n < 99.95 => format!("{n:.1}"),
        n => format!("{n:.0}"),
    }
}

/// How much of the processor a process uses, in four columns. It is cut off: 99.96 is
/// not yet 100.
pub fn share(percent: f64) -> String {
    let tenths = (percent.max(0.0) * 10.0 + 1e-6).floor();
    let part = |tenths: f64| format!("{:.1}", tenths / 10.0);
    match percent {
        p if p < 100.0 => part(tenths),
        p if p < 10_000.0 => format!("{}", (tenths / 10.0).floor()),
        _ => format!("{}k", part((tenths / 1000.0).floor())),
    }
}

/// Of all the memory there is, in five columns.
pub fn memory_share(bytes: u64, total: u64) -> String {
    let percent = (bytes as f64 * 100.0 / total.max(1) as f64).min(100.0);
    match percent {
        p if p < 0.01 => "0%".into(),
        p if p < 9.95 => format!("{p:.1}%"),
        p => format!("{p:.0}%"),
    }
}

/// The number and its unit, which is two columns wide.
pub fn temperature(celsius: f64, scale: Scale) -> (String, &'static str) {
    let (degrees, unit) = match scale {
        Scale::Celsius => (celsius, "°C"),
        Scale::Fahrenheit => (celsius * 1.8 + 32.0, "°F"),
        Scale::Kelvin => (celsius + 273.15, "K "),
        Scale::Rankine => (celsius * 1.8 + 491.67, "°R"),
    };
    (format!("{degrees:.0}"), unit)
}

/// The name of a processor without what all of them have in it.
pub fn short_name(chip: &str) -> String {
    let words: Vec<&str> = chip.split_whitespace().collect();
    let after = |word: &str| {
        let at = words.iter().position(|w| *w == word)?;
        words.get(at + 1).copied()
    };
    if let Some(at) = words.iter().position(|w| *w == "Ryzen") {
        // `Ryzen 9 5900X`, `Ryzen AI 9 HX 370`
        let mut numbers = 0;
        let end = words[at + 1..].iter().position(|w| {
            let filler = ["AI", "PRO", "H", "HX"].contains(w);
            numbers += usize::from(!filler);
            numbers > 2
        });
        let end = end.map_or(words.len(), |e| at + 1 + e);
        return words[at..end].join(" ");
    }
    let old = chip.contains("Xeon") || chip.contains("Intel") || words.contains(&"Duo");
    match after("CPU").filter(|w| old && !w.ends_with(')') && *w != "@") {
        Some(model) => model.into(),
        None => {
            let named = words.iter().take_while(|w| **w != "@");
            let mut name = named.copied().collect::<Vec<_>>().join(" ");
            for noise in [
                "Processor",
                "CPU",
                "(R)",
                "(TM)",
                "Intel",
                "AMD",
                "Apple",
                "Core",
            ] {
                name = name.replace(noise, "");
            }
            name.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: Sizes = Sizes {
        decimal: false,
        decimal_bits: false,
    };
    const KB: Sizes = Sizes {
        decimal: true,
        decimal_bits: true,
    };

    #[test]
    fn sizes_are_written_like_btop_writes_them() {
        for (n, whole, short) in [
            (0, "0 Byte", "0B"),
            (1000, "1000 Byte", "1.0K"),
            (1023, "1023 Byte", "1.0K"),
            (1024, "1.00 KiB", "1.0K"),
            (11_953_766, "11.3 MiB", "11M"),
            (181 << 20, "181 MiB", "181M"),
            (1020 << 20, "1020 MiB", "1.0G"),
            (9_513_402_368, "8.86 GiB", "8.9G"),
            (67_000_000_000, "62.3 GiB", "62G"),
            (1_704_243_232_768, "1.55 TiB", "1.6T"),
            ((10 << 30) - 1, "9.99 GiB", "10G"),
            (u64::MAX, "15.9 EiB", "16E"),
        ] {
            assert_eq!((&*KIB.whole(n), &*KIB.short(n)), (whole, short), "{n}");
        }
        for (n, whole, short) in [
            (999, "999 Byte", "999B"),
            (1000, "1.00 kB", "1.0K"),
            (12_345, "12 kB", "12K"),
            (999_999_999, "999 MB", "999M"),
        ] {
            assert_eq!((&*KB.whole(n), &*KB.short(n)), (whole, short), "{n}");
        }
        for n in (0..64).flat_map(|b| [1u64 << b, (1 << b) - 1, (1 << b) / 10 * 9]) {
            for sizes in [KIB, KB] {
                assert!(sizes.short(n).len() <= 4, "{n}");
                assert!(sizes.whole(n).len() <= 9, "{n}");
            }
        }
    }

    #[test]
    fn rates_come_in_bytes_and_in_bits() {
        assert_eq!(KIB.rate(82_313_216), "78.5 MiB/s");
        assert_eq!(KIB.bits(82_313_216), "628 Mibps");
        assert_eq!(KB.bits(12_500_000), "100 Mbps");
        assert_eq!(KIB.bits(u64::MAX), "15.9 Eibps");
    }

    #[test]
    fn figures_fit_their_columns() {
        for (p, text) in [
            (0.0, "0.0"),
            (6.84, "6.8"),
            (0.3, "0.3"),
            (99.96, "99.9"),
            (100.0, "100"),
            (3199.9, "3199"),
            (12_345.0, "12.3k"),
        ] {
            assert_eq!(share(p), text, "{p}");
        }
        assert_eq!(three_digits(0.0), "0.00");
        assert_eq!(three_digits(24.53), "24.5");
        assert_eq!(three_digits(107.8), "108");
        let all = 1000;
        let of = [0, 12, 99, 100, 1000, 2000].map(|n| memory_share(n, all));
        assert_eq!(of, ["0%", "1.2%", "9.9%", "10%", "100%", "100%"]);
        let scales = [
            Scale::Celsius,
            Scale::Fahrenheit,
            Scale::Kelvin,
            Scale::Rankine,
        ];
        let boiling = scales.map(|s| temperature(100.0, s).0);
        assert_eq!(boiling, ["100", "212", "373", "672"]);
        assert_eq!(elapsed(6256), "01:44:16");
        assert_eq!(elapsed(2 * 86400 + 3 * 3600 + 650), "2d 03:10");
    }

    #[test]
    fn a_processor_goes_by_what_sets_it_apart() {
        for (chip, name) in [
            ("Intel(R) Core(TM) i9-14900K", "i9-14900K"),
            ("Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz", "i7-8700K"),
            ("Intel(R) Xeon(R) CPU E5-2680 v4 @ 2.40GHz", "E5-2680"),
            ("AMD Ryzen 9 5900X 12-Core Processor", "Ryzen 9 5900X"),
            ("AMD Ryzen AI 9 HX 370 w/ Radeon 890M", "Ryzen AI 9 HX 370"),
            ("AMD EPYC 7763 64-Core Processor", "EPYC 7763 64-"),
            ("Apple M5 Pro", "M5 Pro"),
            (
                "Raspberry Pi 5 Model B Rev 1.0",
                "Raspberry Pi 5 Model B Rev 1.0",
            ),
            ("", ""),
        ] {
            assert_eq!(short_name(chip), name);
        }
    }
}
