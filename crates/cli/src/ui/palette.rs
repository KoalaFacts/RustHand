//! The colours of the terminal, one set for a dark background and one for a light one.
//!
//! The roles follow the logo, sparingly: what a person acts on, the context bar and the working dot are violet; the
//! shell's `$` and `!` are pink; green, red and amber mean ok, error and warning and nothing else. The rest is ink on
//! paper, in greys.

use super::text::{Rgb, Style};

#[derive(Debug, PartialEq, Eq)]
pub struct Palette {
    pub dark: bool,
    pub accent: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub rule: Rgb,
    pub ok: Rgb,
    pub err: Rgb,
    pub warn: Rgb,
    pub code: Rgb,
    pub shell: Rgb,
    pub string: Rgb,
    pub number: Rgb,
    pub add_bg: Rgb,
    pub del_bg: Rgb,
    pub add: Rgb,
    pub del: Rgb,
    pub band: Rgb,
    /// The logo's ribbon, from its left tip to its right one.
    pub spectrum: [Rgb; 8],
}

pub static DARK: Palette = Palette {
    dark: true,
    accent: Rgb::hex(0xA48BFF),
    text: Rgb::hex(0xF5F5F2),
    dim: Rgb::hex(0x9C9CA1),
    rule: Rgb::hex(0x55555C),
    ok: Rgb::hex(0x5CC98B),
    err: Rgb::hex(0xFF6B6B),
    warn: Rgb::hex(0xF2B84B),
    code: Rgb::hex(0x8FB6FF),
    shell: Rgb::hex(0xFF4D8D),
    string: Rgb::hex(0x9AD9AE),
    number: Rgb::hex(0xEDC27A),
    add_bg: Rgb::hex(0x14361F),
    del_bg: Rgb::hex(0x451A20),
    add: Rgb::hex(0x7EE2A8),
    del: Rgb::hex(0xFFA8B4),
    band: Rgb::hex(0x26262B),
    spectrum: [
        Rgb::hex(0xFFC42E),
        Rgb::hex(0xFF8A2A),
        Rgb::hex(0xFF4A4A),
        Rgb::hex(0xFF4D8D),
        Rgb::hex(0xD43DD0),
        Rgb::hex(0x7A4DFF),
        Rgb::hex(0x3A78FF),
        Rgb::hex(0x22C3F3),
    ],
};

// on paper the stops are a little deeper, so that a thin stroke in the lightest of them does not vanish
pub static LIGHT: Palette = Palette {
    dark: false,
    accent: Rgb::hex(0x6B3FF2),
    text: Rgb::hex(0x0B0B0C),
    dim: Rgb::hex(0x66666B),
    rule: Rgb::hex(0xB4B4AE),
    ok: Rgb::hex(0x1A7F37),
    err: Rgb::hex(0xCF222E),
    warn: Rgb::hex(0x8F5F00),
    code: Rgb::hex(0x2A5FD1),
    shell: Rgb::hex(0xD92A5E),
    string: Rgb::hex(0x22723F),
    number: Rgb::hex(0x8A5300),
    add_bg: Rgb::hex(0xDCF3E0),
    del_bg: Rgb::hex(0xFBE2E0),
    add: Rgb::hex(0x1A7F37),
    del: Rgb::hex(0xCF222E),
    band: Rgb::hex(0xE9E9E4),
    spectrum: [
        Rgb::hex(0xD49400),
        Rgb::hex(0xE86A0C),
        Rgb::hex(0xEC3B3B),
        Rgb::hex(0xEC3A7C),
        Rgb::hex(0xC232BE),
        Rgb::hex(0x6B3FF2),
        Rgb::hex(0x2F6BF0),
        Rgb::hex(0x0FA3D6),
    ],
};

impl Palette {
    pub const fn dim(&self) -> Style {
        Style::fg(self.dim)
    }

    pub const fn accent(&self) -> Style {
        Style::fg(self.accent)
    }

    pub const fn rule(&self) -> Style {
        Style::fg(self.rule)
    }

    pub const fn shell(&self) -> Style {
        Style::fg(self.shell)
    }

    pub const fn warn(&self) -> Style {
        Style::fg(self.warn)
    }

    pub const fn err(&self) -> Style {
        Style::fg(self.err)
    }

    pub const fn ok(&self) -> Style {
        Style::fg(self.ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(c: Rgb) -> f64 {
        let part = |v: u8| match f64::from(v) / 255.0 {
            x if x <= 0.04045 => x / 12.92,
            x => ((x + 0.055) / 1.055).powf(2.4),
        };
        0.2126 * part(c.0) + 0.7152 * part(c.1) + 0.0722 * part(c.2)
    }

    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_colour_can_be_read_on_its_background() {
        for (p, ground) in [(&DARK, Rgb::hex(0x0B0B0C)), (&LIGHT, Rgb::hex(0xF5F5F2))] {
            for c in [p.text, p.dim, p.accent, p.ok, p.err, p.warn, p.code, p.shell, p.string, p.number] {
                assert!(contrast(c, ground) >= 4.0 && contrast(c, p.band) >= 3.5, "{c:?}");
            }
            assert!(contrast(p.add, p.add_bg) >= 4.0 && contrast(p.del, p.del_bg) >= 4.0);
            assert!(contrast(p.text, p.add_bg) >= 7.0 && contrast(p.text, p.del_bg) >= 7.0);
            assert!(contrast(p.rule, ground) >= 1.5 && contrast(p.rule, ground) < contrast(p.dim, ground));
            assert!(p.spectrum.iter().all(|c| contrast(*c, ground) >= 2.0));
        }
    }
}
