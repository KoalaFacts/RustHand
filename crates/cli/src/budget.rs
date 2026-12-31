//! What one `-p` run may cost and how long it may take: `--max-cost` and `--max-time`, or their defaults in config.json.
//! Not in upstream.

use crate::agentcli::{self, Kind};
use crate::settings::Config;
use crate::ui::text::duration;
use rusthand_runtime::brand::COMMAND;
use rusthand_runtime::control::Control;
use rusthand_runtime::pricing;
use rusthand_runtime::util::py_str;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// The exit code of a run that a limit ended.
pub const EXIT_CODE: i32 = 3;

/// One limit as a person writes it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Max<T> {
    Off,
    At(T),
}

impl<T> Max<T> {
    fn set(self) -> Option<T> {
        match self {
            Max::Off => None,
            Max::At(limit) => Some(limit),
        }
    }
}

/// US dollars: "5", "0.50", or "off".
pub fn cost(text: &str) -> Result<Max<f64>, String> {
    if text == "off" {
        return Ok(Max::Off);
    }
    let amount = text.parse().ok().filter(|n: &f64| n.is_finite() && *n > 0.0);
    amount.map(Max::At).ok_or_else(|| format!("'{text}' is not an amount above zero in US dollars, like 5 or 0.50"))
}

/// "90s", "30m", "1h30m", or "off".
pub fn time(text: &str) -> Result<Max<Duration>, String> {
    if text == "off" {
        return Ok(Max::Off);
    }
    let seconds = || {
        let (mut rest, mut total) = (text.trim(), 0.0);
        while !rest.is_empty() {
            let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
            let unit = match rest.as_bytes()[end] {
                b's' => 1.0,
                b'm' => 60.0,
                b'h' => 3600.0,
                _ => return None,
            };
            total += rest[..end].parse::<f64>().ok()? * unit;
            rest = rest[end + 1..].trim_start();
        }
        Duration::try_from_secs_f64(total).ok().filter(|t| t.as_secs() >= 1)
    };
    seconds().map(Max::At).ok_or_else(|| format!("'{text}' is not a time of a second or more, like 90s, 30m or 1h30m"))
}

/// The limits in the settings; the error names the setting.
pub fn defaults(settings: &Config) -> Result<(Max<f64>, Max<Duration>), String> {
    let set = |key: &str| settings.get(key).filter(|v| !v.is_null()).map_or("off".into(), py_str);
    let wrong = |key: &str, why| format!("{key}: {why}");
    Ok((
        cost(&set("max_cost")).map_err(|why| wrong("max_cost", why))?,
        time(&set("max_time")).map_err(|why| wrong("max_time", why))?,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Limit {
    Cost,
    Time,
}

/// The limits of a run that has begun.
pub struct Limits {
    pub cost: Option<f64>,
    time: Option<Duration>,
    start: Instant,
}

impl Limits {
    /// Those `given` for the run, else the defaults. A cost limit that cannot hold for a session with this `config` is
    /// an error when it was given; a default is left out, which is said.
    pub fn new(
        given: (Option<Max<f64>>, Option<Max<Duration>>),
        settings: &Config,
        config: &Config,
    ) -> Result<Limits, String> {
        let (default_cost, default_time) = defaults(settings)?;
        let mut cost = given.0.unwrap_or(default_cost).set();
        if let Some((limit, why)) = cost.and_then(|limit| Some((limit, unmeasured(config)?))) {
            if given.0.is_some() {
                return Err(format!("--max-cost cannot hold for this run: {why}. --max-time can."));
            }
            eprintln!("The default cost limit of ${limit} (max_cost) is not applied: {why}.");
            cost = None;
        }
        Ok(Limits { cost, time: given.1.unwrap_or(default_time).set(), start: Instant::now() })
    }

    /// Stop the run when its time is up.
    pub fn watch(&self, control: &Control) {
        let Some(time) = self.time else { return };
        let (left, control) = (time.saturating_sub(self.start.elapsed()), control.clone());
        std::thread::spawn(move || {
            std::thread::sleep(left);
            control.time_out();
        });
    }

    /// What the person is told when `limit` ended the run in the session `id`. `cost`: what is known of the run's.
    pub fn reached(&self, limit: Limit, cost: Option<f64>, id: &str) -> String {
        let took = duration(self.start.elapsed().as_secs_f64());
        let spent = cost.map(|c| format!("≈${c:.*} at API prices", if c < 0.1 { 4 } else { 2 }));
        let why = match limit {
            Limit::Time => {
                let time = duration(self.time.unwrap_or_default().as_secs_f64());
                let spent = spent.map_or("not known".into(), |spent| {
                    format!("{spent}, and what the unfinished part cost, which is not known")
                });
                format!("the time limit of {time} (max time) is reached. Cost: {spent}.")
            }
            Limit::Cost => format!(
                "the cost limit of ${} (max cost) is reached. Cost: {}. The limit is checked after each model call, so \
                 the last one can pass it.",
                self.cost.unwrap_or_default(),
                spent.unwrap_or("not known".into())
            ),
        };
        format!(
            "Stopped after {took}: {why}\nThe session is kept. To go on with it: {COMMAND} --resume {id} -p \"...\""
        )
    }

    /// For the `result` event: dollars or seconds.
    pub fn event(&self, limit: Limit) -> Value {
        match limit {
            Limit::Cost => json!({"name": "max_cost", "value": self.cost}),
            Limit::Time => json!({"name": "max_time", "value": self.time.map(|t| t.as_secs_f64())}),
        }
    }
}

/// Why nobody knows what a run with this configuration costs while it lasts; `None` when it is known.
fn unmeasured(config: &Config) -> Option<String> {
    match agentcli::of(config) {
        Some(cli) if cli.kind == Kind::ClaudeCode => None,
        Some(cli) => Some(format!("{} does not report what a run costs", cli.label)),
        None => {
            let config = Value::Object(config.clone());
            let unknown = || format!("no price is known for the model {}", py_str(&config["model"]));
            pricing::of(&config).is_none().then(unknown)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_an_amount_or_a_time_and_nonsense_is_refused() {
        assert_eq!((cost("5"), cost("0.50"), cost("off")), (Ok(Max::At(5.0)), Ok(Max::At(0.5)), Ok(Max::Off)));
        for wrong in ["0", "-1", "nan", "inf", "1e999", "", "five"] {
            assert!(cost(wrong).is_err(), "{wrong}");
        }
        for (text, seconds) in [("90s", 90), ("30m", 1800), ("1.5h", 5400), ("1h 30m", 5400), ("1h30m5s", 5405)] {
            assert_eq!(time(text), Ok(Max::At(Duration::from_secs(seconds))));
        }
        assert_eq!(time("off"), Ok(Max::Off));
        for wrong in ["0s", "0.5s", "-5m", "30", "nan", "inf", "", "m", "5é", "1.2.3s", "5d", &"9".repeat(400)] {
            assert!(time(wrong).is_err(), "{wrong}");
        }
        assert!(time(&format!("{}h", "9".repeat(400))).is_err());
    }

    #[test]
    fn defaults_come_from_the_settings() {
        let read = |settings: Value| defaults(settings.as_object().unwrap());
        assert_eq!(read(json!({})), Ok((Max::Off, Max::Off)));
        assert_eq!(
            read(json!({"max_cost": 2.5, "max_time": "2h"})),
            Ok((Max::At(2.5), Max::At(Duration::from_secs(7200))))
        );
        assert_eq!(read(json!({"max_cost": "off", "max_time": null})), Ok((Max::Off, Max::Off)));
        for (key, wrong) in [("max_cost", json!(0)), ("max_cost", json!(true)), ("max_time", json!(30))] {
            let mut settings = Config::new();
            settings.insert(key.into(), wrong);
            assert!(defaults(&settings).unwrap_err().starts_with(&format!("{key}: ")));
        }
    }
}
