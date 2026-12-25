//! The context bar in the footer, and the slam it plays when the model shrinks its own context.
//!
//! At rest the bar sits in the footer, filled with the accent. When the model edits its context the bar moves up to a
//! stage between the activity line and the input, sliding to the left edge with its length unchanged (`TRAVEL` frames).
//! There "The model is editing its own context" shimmers behind a breathing diamond for a while (`WAIT`), the slam
//! plays, the result line holds (`HOLD`) and the bar slides back down; the result line then stays in the scrollback
//! exactly as it was on the stage.
//!
//! The slam follows a plan in frames of a 30 fps clock (drawn at 60 fps, positions interpolated): the edge pulls back a
//! little, slams to the new level with a light trail, and on impact the number turns white, sparks fly above and below
//! and the stage shakes by a column, before a damped wobble settles it. Backgrounds stay untouched, so the effect works
//! on any terminal's colours.

use super::palette::Palette;
use super::text::{Rgb, Style};
use std::collections::HashMap;
use std::f64::consts::PI;
use std::time::Instant;

pub const FPS: f64 = 30.0;
/// The slam's keyframes.
const ARM: f64 = 16.0;
const GO: f64 = 30.0;
const HIT: f64 = 44.0;
const END: f64 = 90.0;
/// Frames to move between the footer and the stage, each way.
const TRAVEL: f64 = 10.0;
/// Frames on the stage before the slam starts, and after it ends.
const WAIT: f64 = 60.0;
const HOLD: f64 = 45.0;
pub const TOTAL: f64 = 2.0 * TRAVEL + WAIT + END + HOLD;
/// Seconds: one pulse of the working dot; the shortest light sweep; one breath of the diamond.
pub const BREATH: f64 = 2.6;
const SWEEP: f64 = 3.0;
const PULSE: f64 = 1.2;
/// Redraws a second while a slam plays.
pub const REFRESH: u64 = 60;
/// Sparks, the label, the bar, sparks.
pub const STAGE_ROWS: usize = 4;
const WHITE: Rgb = Rgb(255, 255, 255);

pub fn blend(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let mix = |u: u8, v: u8| (f64::from(u) + (f64::from(v) - f64::from(u)) * t).round_ties_even() as u8;
    Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// Lightness, chroma and hue.
fn oklch(c: Rgb) -> (f64, f64, f64) {
    let linear = |v: u8| match f64::from(v) / 255.0 {
        v if v <= 0.04045 => v / 12.92,
        v => ((v + 0.055) / 1.055).powf(2.4),
    };
    let (r, g, b) = (linear(c.0), linear(c.1), linear(c.2));
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    let light = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let b = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    (light, a.hypot(b), b.atan2(a))
}

/// `None` where sRGB cannot show it.
fn from_oklch(light: f64, chroma: f64, hue: f64) -> Option<Rgb> {
    let (a, b) = (chroma * hue.cos(), chroma * hue.sin());
    let l = (light + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m = (light - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s = (light - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    let rgb = [
        4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
        -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
        -0.0041960863 * l - 0.7034186147 * m + 1.7076147010 * s,
    ];
    if rgb.iter().any(|v| !(-1e-4..=1.0 + 1e-4).contains(v)) {
        return None;
    }
    let [r, g, b] = rgb.map(|v| {
        let v = v.clamp(0.0, 1.0);
        let v = if v <= 0.0031308 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        (255.0 * v).round_ties_even() as u8
    });
    Some(Rgb(r, g, b))
}

/// From `grey` (its lightness only) to `color` along that colour's own hue, so every step in between is the same colour,
/// only greyer, never drifting toward yellow or blue the way a plain RGB blend does.
pub fn tint(grey: Rgb, color: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let (from, (to, chroma, hue)) = (oklch(grey).0, oklch(color));
    let light = from + (to - from) * t;
    let mut chroma = chroma * t;
    while chroma > 0.0 && from_oklch(light, chroma, hue).is_none() {
        chroma -= 0.005;
    }
    from_oklch(light, chroma.max(0.0), hue).unwrap_or_else(|| blend(grey, color, t))
}

/// Colours for `n` letters with a band of light sweeping slowly along them: grey letters lit toward white on a dark
/// terminal, toward the text colour on a light one.
pub fn shimmer(n: usize, secs: f64, p: &Palette) -> Vec<Rgb> {
    let path = n as f64 + 8.0;
    let period = SWEEP.max(path / 9.0); // about nine letters a second
    let centre = secs % period / period * path - 4.0;
    let lit = |i: usize| (1.0 - (i as f64 - centre).abs() / 5.0).max(0.0).powf(1.2);
    (0..n).map(|i| blend(p.dim, hot(p), 0.9 * lit(i))).collect()
}

/// What a flash of light heads for: white on a dark terminal; on a light one white would vanish, so the text.
fn hot(p: &Palette) -> Rgb {
    if p.dark {
        WHITE
    } else {
        p.text
    }
}

fn ease(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    /// A thin line.
    Line,
    /// A longer thin line.
    #[default]
    Wide,
    /// A solid bar, to an eighth of a cell.
    Block,
}

impl Kind {
    /// As the setting `context_bar` names it.
    pub fn named(name: &str) -> Kind {
        match name {
            "line" => Kind::Line,
            "block" => Kind::Block,
            _ => Kind::Wide,
        }
    }
}

/// How many cells the bar gets in a footer this wide (0: no room for one).
pub fn bar_width(columns: usize, kind: Kind) -> usize {
    let sizes = if kind == Kind::Wide { [16, 24, 40, 48] } else { [12, 16, 24, 32] };
    match columns {
        0..72 => 0,
        72..90 => sizes[0],
        90..100 => sizes[1],
        100..140 => sizes[2],
        _ => sizes[3],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub style: Style,
}

const EMPTY: Cell = Cell { ch: ' ', style: Style::PLAIN };

fn cell(ch: char, color: Rgb) -> Cell {
    Cell { ch, style: Style::fg(color) }
}

fn bold(ch: char, color: Rgb, bold: bool) -> Cell {
    Cell { ch, style: Style { bold, ..Style::fg(color) } }
}

/// Numbers that look random and are the same every time.
struct Dice(u64);

impl Dice {
    fn roll(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }
}

struct Spark {
    columns: f64,
    rows: f64,
    life: f64,
    delay: f64,
}

/// One context edit, from the share of the window in use before it to the share after (0 to 1).
pub struct Slam {
    before: f64,
    after: f64,
    /// Follows the label once it lands: "48.2K → ≈9.6K tokens (-80%)".
    note: String,
    by_model: bool,
    start: Instant,
    sparks: Vec<Spark>,
    top_speed: f64,
}

impl Slam {
    pub fn new(before: f64, after: f64, note: &str, by_model: bool) -> Slam {
        let mut dice = Dice(44);
        let sparks = (0..24).map(|_| {
            let (angle, speed) = (dice.roll() * 2.0 * PI, 0.5 + dice.roll() * 1.2);
            let (columns, rows) = (angle.cos() * speed * 1.3, angle.sin() * speed * 0.22);
            Spark { columns, rows, life: 14.0 + dice.roll() * 16.0, delay: dice.roll() * 3.0 }
        });
        let mut slam = Slam {
            before: before.clamp(0.0, 1.0) * 100.0,
            after: after.clamp(0.0, 1.0) * 100.0,
            note: note.into(),
            by_model,
            start: Instant::now(),
            sparks: sparks.collect(),
            top_speed: 1.0,
        };
        let speeds = (GO as u32..=HIT as u32).map(|f| slam.speed(f.into()));
        slam.top_speed = speeds.fold(0.0, f64::max);
        if slam.top_speed == 0.0 {
            slam.top_speed = 1.0;
        }
        slam
    }

    /// Frames since the bar started moving up: travel, wait, slam, hold and travel back.
    pub fn clock(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * FPS
    }

    pub fn done(&self) -> bool {
        self.clock() >= TOTAL
    }

    /// The result line, cell for cell as the scrollback prints it once the stage closes.
    pub fn line(&self, p: &Palette) -> Vec<Cell> {
        let label = if self.by_model { "The model edited its own context" } else { "You edited the context" };
        let mut cells = vec![EMPTY, cell('◆', p.text), EMPTY];
        cells.extend(label.chars().map(|c| bold(c, p.text, true)));
        if !self.note.is_empty() {
            cells.extend(" · ".chars().map(|c| cell(c, p.dim)));
            cells.extend(self.note.chars().map(|c| cell(c, p.text)));
        }
        cells
    }

    /// Where the bar ends at slam frame `f`, in percent.
    fn edge(&self, f: f64) -> f64 {
        let (from, to) = (self.before, self.after);
        let pull = ((100.0 - from) / 2.0).min(2.5);
        if f < ARM {
            from
        } else if f < GO {
            from + pull * (1.0 - (1.0 - (f - ARM) / (GO - ARM)).powi(3))
        } else if f < HIT {
            from + pull + (to - from - pull) * ((f - GO) / (HIT - GO)).powi(4)
        } else {
            let t = f - HIT;
            (to + 2.6 * (-t / 5.0).exp() * (t * 0.8).sin()).max(0.0)
        }
    }

    fn speed(&self, f: f64) -> f64 {
        (self.edge(f) - self.edge(f - 1.0)).abs()
    }
}

/// The colour at `t` (0 to 1) along `stops`, which are spread evenly.
pub fn ramp(stops: &[Rgb], t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0) * (stops.len() - 1) as f64;
    let i = (t as usize).min(stops.len() - 2);
    blend(stops[i], stops[i + 1], t - i as f64)
}

/// The slam's light on a bar.
#[derive(Default)]
struct Light {
    /// Whitens the fill toward its end.
    heat: f64,
    /// Whitens the end itself.
    head: f64,
    /// Lights this many cells behind a moving edge.
    trail: f64,
    /// Lights the cells around the edge at impact.
    glint: f64,
    /// Fades in the cells between the new level and where the bar was (`freed`).
    afterglow: f64,
    freed: f64,
}

/// `n` cells filled to `percent`, in the accent, plus the slam's light. A line ends on a whole cell; a block bar ends to
/// an eighth of a cell, its edge cell split between the fill (a partial block) and the track (its background).
fn bar(percent: f64, n: usize, p: &Palette, light: &Light, kind: Kind) -> Vec<Cell> {
    let block = kind == Kind::Block;
    let mut end = percent / 100.0 * n as f64;
    if block && percent > 0.25 {
        end = end.max(1.0 / 8.0); // any use at all shows a sliver
    }
    // the last filled cell; of a line, a cell counts from its half on, and any use at all shows one
    let last = if block {
        (end.ceil() - 1.0).clamp(0.0, n as f64 - 1.0)
    } else {
        let edge = end.trunc().min(n as f64 - 1.0);
        let whole = if end.fract() >= 0.5 || end >= n as f64 { edge } else { edge - 1.0 };
        whole.max(if percent >= 0.5 { 0.0 } else { -1.0 })
    };
    let glow = |color: Rgb, k: f64| match light.glint * (1.0 - (k + 0.5 - end).abs() / 4.0).max(0.0) {
        g if g > 0.05 => blend(color, WHITE, g),
        _ => color,
    };
    let filled = |k: f64| {
        let toward = ((k + 0.5) / end.max(1.0)).min(1.0);
        let color = blend(p.accent, WHITE, light.heat * (0.2 + 0.65 * toward * toward));
        let color = if k == last && light.head > 0.02 { blend(color, WHITE, light.head) } else { color };
        glow(color, k)
    };
    let track = |k: f64| {
        let behind = k + 0.5 - end;
        if light.trail > 0.5 && behind < light.trail && (behind > 0.0 || !block) {
            let lit = blend(p.accent, WHITE, 0.55 + light.heat * 0.4);
            blend(p.rule, lit, (1.0 - behind / light.trail).powf(1.1))
        } else if light.afterglow > 0.0 && k < light.freed && (behind > 0.0 || !block) {
            let far = ((light.freed - end) * 0.7).max(2.0);
            blend(p.rule, p.accent, 0.4 * light.afterglow * (1.0 - behind / far).max(0.0))
        } else {
            p.rule
        }
    };
    let one = |k: usize| {
        let k = k as f64;
        if !block {
            return cell('━', if k <= last { filled(k) } else { glow(track(k), k) });
        }
        match ((end - k).clamp(0.0, 1.0) * 8.0).round_ties_even() as usize {
            0 => cell('█', track(k)),
            8 => cell('█', filled(k)),
            part => Cell {
                ch: [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'][part],
                style: Style::fg(filled(k)).on(track(k)),
            },
        }
    };
    (0..n).map(one).collect()
}

fn percent_text(percent: f64) -> String {
    format!("{:>3}%", percent.round_ties_even())
}

/// The footer's bar at rest, then a space and the percentage.
pub fn footer(level: f64, n: usize, p: &Palette, kind: Kind) -> Vec<Cell> {
    let mut cells = bar(level * 100.0, n, p, &Light::default(), kind);
    cells.push(EMPTY);
    cells.extend(percent_text(level * 100.0).chars().map(|c| cell(c, p.dim)));
    cells
}

/// The rows between the activity line and the input `clock` frames into a slam: sparks, the label, the bar, sparks.
/// `origin` is (column, cells) of the bar in the footer, where it travels from and back to.
pub fn stage(slam: &Slam, width: usize, p: &Palette, origin: (usize, usize), clock: f64, kind: Kind) -> Vec<Vec<Cell>> {
    let f = clock - TRAVEL - WAIT; // the slam's own frame; negative while it waits
    let mut rows = vec![vec![EMPTY; width]; STAGE_ROWS];
    let hit = f >= HIT;
    let since = f - HIT;
    let mut light = Light { freed: slam.before / 100.0 * origin.1 as f64, ..Light::default() };
    let (left, n) = (10.0, origin.1.max(4)); // slides to the left edge; its length never changes
    let travel = |u: f64, from: f64, to: f64| (from + (to - from) * ease(u)).round_ties_even();
    let (mut percent, mut x) = (slam.before, left);
    if clock < TRAVEL {
        x = travel(clock / TRAVEL, origin.0 as f64, left);
    } else if f < END + HOLD {
        percent = slam.edge(f);
        let span = (slam.before / slam.after.max(0.1) - 1.0).max(0.01);
        let armed = ((f - ARM) / (GO - ARM)).clamp(0.0, 1.0);
        let fade = if hit { (1.0 - since / (END - HIT - 6.0)).max(0.0) } else { 1.0 };
        let speed = if hit { 0.0 } else { slam.speed(f) / slam.top_speed };
        light.heat = fade
            * if hit {
                (-since / 14.0).exp()
            } else if f < GO {
                0.12 * armed
            } else {
                ((slam.before / percent.max(slam.after).max(0.1) - 1.0) / span).max(0.12)
            };
        light.head = fade * if hit { (-since / 5.0).exp() } else { 0.3 * armed + 0.7 * (speed * 1.5).min(1.0) };
        light.trail = (n as f64 * 0.5).min(speed * n as f64 * 0.6);
        light.glint = if hit && since < 9.0 { (-since / 2.2).exp() } else { 0.0 };
        light.afterglow = if !hit && f >= GO { 1.0 } else { 0.0 };
    } else {
        percent = slam.after;
        x = travel((f - END - HOLD) / TRAVEL, left, origin.0 as f64);
    }
    let x = (x.max(0.0) as usize).min(width.saturating_sub(n + 6));

    let label = if hit {
        // the result line, the diamond flashing white as it lands
        let mut label = slam.line(p);
        label[1] = bold('◆', blend(p.text, hot(p), (-since / 4.0).exp()), since < 12.0);
        label
    } else {
        // under way: a breathing diamond, the words shimmering
        let secs = clock / FPS;
        let pulse = 0.5 - 0.5 * (2.0 * PI * secs / PULSE).cos();
        let mark = ['◇', '◈', '◆'][((pulse * 3.0) as usize).min(2)];
        let words = if slam.by_model { "The model is editing its own context" } else { "Loading your edited context" };
        let mut label = vec![EMPTY, bold(mark, blend(p.dim, hot(p), 0.2 + 0.8 * pulse), pulse > 0.66), EMPTY];
        label.extend(words.chars().zip(shimmer(words.len(), secs, p)).map(|(ch, color)| cell(ch, color)));
        label
    };
    let mut put = |row: usize, from: usize, cells: &[Cell]| {
        for (place, cell) in rows[row].iter_mut().skip(from).zip(cells) {
            *place = *cell;
        }
    };
    put(1, 0, &label);
    if x >= 8 {
        put(2, x - 8, &"context".chars().map(|c| cell(c, p.dim)).collect::<Vec<_>>());
    }
    put(2, x, &bar(percent, n, p, &light, kind));
    let color = blend(p.dim, hot(p), light.heat);
    let number: Vec<Cell> = percent_text(percent).chars().map(|c| bold(c, color, light.heat > 0.3)).collect();
    put(2, x + n + 1, &number);

    if hit {
        let tip = x as f64 + slam.after / 100.0 * n as f64;
        for ((column, row), (lit, ch)) in sparks(slam, since, tip, width) {
            let words = row == 1 && column < label.len() + 1;
            if rows[row][column].ch == ' ' && !words {
                let (low, high) = (blend(p.rule, p.accent, 0.4), blend(p.accent, hot(p), lit));
                rows[row][column] = bold(ch, blend(low, high, 0.3 + 0.7 * lit), lit > 0.7);
            }
        }
        if since < 8.0 {
            shake(&mut rows, ((Dice(f as u64).roll() - 0.5) * 3.2 * (-since / 3.5).exp()).round());
        }
    }
    rows
}

/// Round font dots with a short fading tail: how bright, and which dot, by (column, row).
fn sparks(slam: &Slam, since: f64, tip: f64, width: usize) -> HashMap<(usize, usize), (f64, char)> {
    let mut lit_at: HashMap<(usize, usize), (f64, char)> = HashMap::new();
    for spark in &slam.sparks {
        let age = since - spark.delay;
        if age < 0.5 || age > spark.life {
            continue;
        }
        for (back, dim) in [(0.0, 1.0), (1.0, 0.5), (2.0, 0.22)] {
            let u = age - back;
            let flown = (1.0 - 0.86f64.powf(u)) / 0.14;
            let (x, y) = (tip + spark.columns * flown, 2.5 + spark.rows * flown + 0.006 * u * u);
            let inside = x >= 0.0 && x < width as f64 && y >= 0.0 && y < STAGE_ROWS as f64;
            if u < 0.0 || !inside {
                continue;
            }
            let lit = (1.0 - age / spark.life) * dim;
            let ch = match y.fract() {
                low if low < 0.36 => '˙',
                low if low < 0.64 => '·',
                _ => '.',
            };
            let place = lit_at.entry((x as usize, y as usize)).or_insert((0.0, ch));
            if lit > place.0 {
                *place = (lit, ch);
            }
        }
    }
    lit_at
}

fn shake(rows: &mut [Vec<Cell>], by: f64) {
    for row in rows.iter_mut().filter(|row| !row.is_empty()) {
        if by > 0.0 {
            row.pop();
            row.insert(0, EMPTY);
        } else if by < 0.0 {
            row.remove(0);
            row.push(EMPTY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::palette::{DARK, LIGHT};
    use super::*;

    fn text(cells: &[Cell]) -> String {
        cells.iter().map(|c| c.ch).collect()
    }

    #[test]
    fn the_bar_is_one_calm_colour() {
        for p in [&DARK, &LIGHT] {
            let fg = |cells: &[Cell], color: Rgb| cells.iter().all(|c| c.style.fg == Some(color));
            assert!(fg(&footer(1.0, 24, p, Kind::Line)[..24], p.accent));
            let half = footer(0.5, 24, p, Kind::Line);
            assert!(fg(&half[..12], p.accent) && fg(&half[12..24], p.rule));
            assert_eq!(text(&half[24..]), "  50%");
        }
        let stops = &DARK.spectrum;
        assert_eq!(ramp(stops, 0.5), blend(stops[3], stops[4], 0.5));
        assert_eq!((ramp(stops, -1.0), ramp(stops, 2.0)), (stops[0], stops[7]));
    }

    #[test]
    fn any_use_shows_and_a_block_bar_ends_within_a_cell() {
        let accent = |cells: Vec<Cell>| cells.iter().filter(|c| c.style.fg == Some(DARK.accent)).count();
        assert_eq!(accent(footer(0.006, 24, &DARK, Kind::Line)), 1);
        assert_eq!(accent(footer(0.0, 24, &DARK, Kind::Line)), 0);
        assert_eq!(text(&footer(0.53, 10, &DARK, Kind::Block)), "█████▎████  53%");
    }

    #[test]
    fn a_tint_keeps_the_hue_and_ends_on_the_colour() {
        assert_eq!(tint(DARK.dim, DARK.accent, 1.0), DARK.accent);
        let (_, _, hue) = oklch(DARK.accent);
        let (_, chroma, half) = oklch(tint(DARK.dim, DARK.accent, 0.5));
        assert!((hue - half).abs() < 0.05 && chroma > 0.02);
    }

    #[test]
    fn the_stage_ends_on_the_line_the_scrollback_keeps() {
        let slam = Slam::new(0.8, 0.2, "48.2K → ≈9.6K tokens (-80%)", true);
        let at = |clock: f64, width: usize| stage(&slam, width, &DARK, (40, 24), clock, Kind::Wide);
        for width in [5, 20, 60, 120] {
            for clock in 0..=TOTAL as u32 {
                let rows = at(f64::from(clock) + 0.3, width);
                assert!(rows.len() == STAGE_ROWS && rows.iter().all(|row| row.len() == width), "{clock} {width}");
            }
        }
        let waiting = at(TRAVEL + 30.0, 100);
        assert!(
            text(&waiting[1]).contains("The model is editing its own context") && text(&waiting[2]).contains(" 80%")
        );
        let held = at(TRAVEL + WAIT + END + 10.0, 100);
        assert_eq!(text(&held[1]).trim_end(), text(&slam.line(&DARK)));
        assert!(text(&held[2]).starts_with("  context ━") && text(&held[2]).contains(" 20%"));
        assert!(!slam.done());
    }
}
