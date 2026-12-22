//! Dark or light: as the setting `theme` says, else as the terminal's background is, also when it changes.

use super::keys::Report;
use super::palette::{Palette, DARK, LIGHT};

pub const THEMES: [&str; 3] = ["auto", "dark", "light"];

pub fn named(name: &str) -> Option<&'static Palette> {
    match name {
        "dark" => Some(&DARK),
        "light" => Some(&LIGHT),
        _ => None,
    }
}

/// The palette for a background as a terminal reports it: `rgb:ffff/ffff/ffff`, with one to four digits a colour.
pub fn for_background(color: &str) -> Option<&'static Palette> {
    let mut parts = color.strip_prefix("rgb:")?.split('/').map(|part| {
        let hex = (1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_hexdigit());
        let value = u32::from_str_radix(part, 16).ok().filter(|_| hex)?;
        Some(f64::from(value) / f64::from((1u32 << (4 * part.len())) - 1))
    });
    let (r, g, b) = (parts.next()??, parts.next()??, parts.next()??);
    let light = 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5;
    parts.next().is_none().then_some(if light { &LIGHT } else { &DARK })
}

/// Where a terminal does not say its background: `$COLORFGBG`, which some set to "text;background".
pub fn from_environment() -> &'static Palette {
    let set = std::env::var("COLORFGBG").unwrap_or_default();
    match set.rsplit(';').next().and_then(|n| n.trim().parse::<u32>().ok()) {
        Some(7 | 15) => &LIGHT,
        _ => &DARK,
    }
}

/// Follows the terminal's appearance. A terminal that tells of changes by itself (mode 2031) is asked to; any may
/// answer when it is asked for its background.
#[derive(Default)]
pub struct Follow {
    auto: bool,
    /// How the terminal had mode 2031 at first: 1 on, 2 off, 3 always on; 0 and 4 not to be had.
    mode: Option<u32>,
    /// It was turned on here, and is turned off again.
    ours: bool,
}

const ASK_BACKGROUND: &str = "\x1b]11;?\x1b\\";

impl Follow {
    /// Start or stop following. Returns what to write to the terminal, as the others do.
    pub fn set(&mut self, on: bool) -> String {
        if self.auto == on {
            return String::new();
        }
        self.auto = on;
        match (on, self.mode) {
            (true, None) => "\x1b[?2031$p".into(),
            (true, Some(_)) => self.subscribe(),
            (false, _) if std::mem::take(&mut self.ours) => "\x1b[?2031l".into(),
            (false, _) => String::new(),
        }
    }

    fn subscribe(&mut self) -> String {
        if !self.auto || !matches!(self.mode, Some(1..=3)) {
            return String::new();
        }
        let on = self.mode == Some(2) && !std::mem::replace(&mut self.ours, true);
        format!("{}\x1b[?996n", if on { "\x1b[?2031h" } else { "" })
    }

    pub fn ask(&self) -> &'static str {
        ASK_BACKGROUND
    }

    /// The palette a report calls for, if any, and what to write back.
    pub fn report(&mut self, report: &Report) -> (Option<&'static Palette>, String) {
        let palette = match report {
            Report::Mode(mode) => {
                if self.mode.is_some() {
                    return (None, String::new()); // of our own doing: the first answer is how it was
                }
                self.mode = Some(*mode);
                return (None, self.subscribe());
            }
            Report::Scheme(1) => Some(&DARK),
            Report::Scheme(2) => Some(&LIGHT),
            Report::Scheme(_) => None,
            Report::Background(color) => for_background(color),
        };
        (palette.filter(|_| self.auto), String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_background_is_dark_or_light() {
        for color in ["rgb:0/0/0", "rgb:00/00/00", "rgb:0000/0000/0000", "rgb:1e1e/1e1e/2e2e"] {
            assert!(for_background(color).unwrap().dark, "{color}");
        }
        for color in ["rgb:f/f/f", "rgb:ff/ff/ff", "rgb:FFFF/FFFF/FFFF"] {
            assert!(!for_background(color).unwrap().dark, "{color}");
        }
        for color in
            ["rgb:/0/0", "rgb:gg/ff/ff", "rgb:fffff/0/0", "not a color", "rgb:f/f", "rgb:f/f/f/f", "rgb:+f/f/f"]
        {
            assert!(for_background(color).is_none(), "{color}");
        }
    }

    #[test]
    fn changes_are_followed_and_the_terminal_is_left_as_it_was() {
        let light = Report::Background("rgb:f/f/f".into());
        for (mode, subscribes, ours) in
            [(0, false, false), (1, true, false), (2, true, true), (3, true, false), (4, false, false)]
        {
            let mut follow = Follow::default();
            assert_eq!(follow.set(true), "\x1b[?2031$p");
            let (_, said) = follow.report(&Report::Mode(mode));
            assert_eq!((said.contains("\x1b[?996n"), said.contains("\x1b[?2031h")), (subscribes, ours));
            assert_eq!(follow.report(&Report::Mode(1)).1, "");
            assert!(follow.report(&light).0.is_some_and(|p| !p.dark));
            assert!(follow.report(&Report::Scheme(1)).0.is_some_and(|p| p.dark));
            assert!(follow.report(&Report::Scheme(8)).0.is_none());
            assert_eq!(follow.set(false), if ours { "\x1b[?2031l" } else { "" });
            assert!(follow.report(&light).0.is_none());
            assert_eq!(follow.set(true).contains("\x1b[?2031h"), ours);
        }
        let mut late = Follow::default();
        late.set(true);
        late.set(false);
        assert_eq!(late.report(&Report::Mode(2)), (None, String::new()));
    }
}
