use serde::Deserialize;

/// The built-in limits are made for this much memory. A smaller machine gets smaller ones.
const FULL_MB: u64 = 40 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    Light,
    Unknown,
    Medium,
    Heavy,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct When {
    pub available_below_mb: Option<u64>,
    pub swap_over_percent: Option<f64>,
    pub temp_over_c: Option<f64>,
    pub for_seconds: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StateRules {
    pub enabled: bool,
    pub when: Vec<When>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct States {
    pub hold: StateRules,
    pub pause: StateRules,
    pub stop: StateRules,
    /// How long a command waits for memory before it is refused.
    pub max_wait_minutes: u64,
    pub max_frozen_minutes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClassLimits {
    pub expected_mb: u64,
    pub cap_mb: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommandRule {
    pub pattern: String,
    pub class: Class,
    pub expected_mb: Option<u64>,
    pub cap_mb: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub profile: String,
    pub dry_run: bool,
    pub total_cap_mb: u64,
    pub states: States,
    pub medium: ClassLimits,
    pub heavy: ClassLimits,
    pub commands: Vec<CommandRule>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawConfig {
    profile: Option<String>,
    dry_run: Option<bool>,
    total_cap_gb: Option<f64>,
    wait_minutes: Option<u64>,
    stop_after_minutes: Option<u64>,
    states: RawStates,
    classes: RawClasses,
    commands: Vec<RawCommand>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawStates {
    hold: RawHold,
    pause: RawState,
    stop: RawStop,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawHold {
    enabled: Option<bool>,
    when: Vec<RawWhen>,
    max_wait_minutes: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawState {
    enabled: Option<bool>,
    when: Vec<RawWhen>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawStop {
    enabled: Option<bool>,
    when: Vec<RawWhen>,
    max_frozen_minutes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawWhen {
    available_below_gb: Option<f64>,
    swap_over_percent: Option<f64>,
    temp_over_c: Option<f64>,
    #[serde(default)]
    for_seconds: u64,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawClasses {
    medium: RawLimits,
    heavy: RawLimits,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct RawLimits {
    expected_gb: Option<f64>,
    cap_gb: Option<f64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCommand {
    #[serde(rename = "match")]
    pattern: String,
    class: Class,
    expected_gb: Option<f64>,
    cap_gb: Option<f64>,
}

fn to_mb(name: &str, gb: Option<f64>) -> Result<Option<u64>, String> {
    match gb {
        None => Ok(None),
        Some(gb) if gb > 0.0 && gb <= 1_000_000.0 => Ok(Some((gb * 1024.0).round() as u64)),
        Some(gb) => Err(format!("{name} must be above 0, got {gb}")),
    }
}

fn below(gb: f64) -> When {
    When {
        available_below_mb: Some((gb * 1024.0) as u64),
        ..When::default()
    }
}

fn swap(percent: f64, gb: f64) -> When {
    When {
        swap_over_percent: Some(percent),
        ..below(gb)
    }
}

fn hot(temp: f64) -> When {
    When {
        temp_over_c: Some(temp),
        for_seconds: 30,
        ..When::default()
    }
}

fn profile_states(name: &str, scale: f64) -> Result<States, String> {
    let below = |gb: f64| below(gb * scale);
    let swap = |percent: f64, gb: f64| swap(percent, gb * scale);
    let (hold, pause, stop_gb) = match name {
        "relaxed" => (vec![below(4.0), hot(95.0)], vec![below(2.5)], 1.0),
        "balanced" => (
            vec![below(6.0), swap(70.0, 10.0), hot(90.0)],
            vec![below(4.0)],
            2.0,
        ),
        "strict" => (
            vec![below(10.0), swap(60.0, 14.0), hot(85.0)],
            vec![below(6.0)],
            3.0,
        ),
        _ => {
            return Err(format!(
                "unknown profile \"{name}\", use relaxed, balanced or strict"
            ));
        }
    };
    let on = |when| StateRules {
        enabled: true,
        when,
    };
    Ok(States {
        hold: on(hold),
        pause: on(pause),
        stop: on(vec![When {
            for_seconds: 30,
            ..below(stop_gb)
        }]),
        max_wait_minutes: 5,
        max_frozen_minutes: 10,
    })
}

fn apply(
    rules: &mut StateRules,
    name: &str,
    enabled: Option<bool>,
    raw: Vec<RawWhen>,
) -> Result<(), String> {
    if let Some(enabled) = enabled {
        rules.enabled = enabled;
    }
    if raw.is_empty() {
        return Ok(());
    }
    rules.when.clear();
    for block in raw {
        let when = When {
            available_below_mb: to_mb("available_below_gb", block.available_below_gb)?,
            swap_over_percent: block.swap_over_percent,
            temp_over_c: block.temp_over_c,
            for_seconds: block.for_seconds,
        };
        if when.available_below_mb.is_none()
            && when.swap_over_percent.is_none()
            && when.temp_over_c.is_none()
        {
            return Err(format!("states.{name}: a when block needs a condition"));
        }
        rules.when.push(when);
    }
    Ok(())
}

fn limits(raw: RawLimits, expected_mb: u64, cap_mb: u64) -> Result<ClassLimits, String> {
    Ok(ClassLimits {
        expected_mb: to_mb("expected_gb", raw.expected_gb)?.unwrap_or(expected_mb),
        cap_mb: to_mb("cap_gb", raw.cap_gb)?.unwrap_or(cap_mb),
    })
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, String> {
        Self::parse_for(text, FULL_MB)
    }

    /// Reads a config for a machine with `memory_mb`. Values set in `text` are used as they are.
    pub fn parse_for(text: &str, memory_mb: u64) -> Result<Config, String> {
        let scale = (memory_mb as f64 / FULL_MB as f64).min(1.0);
        let scaled = |gb: u64| ((gb * 1024) as f64 * scale) as u64;
        let raw: RawConfig = toml::from_str(text).map_err(|e| e.to_string())?;
        let profile = raw.profile.unwrap_or_else(|| "balanced".into());
        let mut states = profile_states(&profile, scale)?;
        let RawStates { hold, pause, stop } = raw.states;
        apply(&mut states.hold, "hold", hold.enabled, hold.when)?;
        apply(&mut states.pause, "pause", pause.enabled, pause.when)?;
        apply(&mut states.stop, "stop", stop.enabled, stop.when)?;
        if let Some(minutes) = hold.max_wait_minutes.or(raw.wait_minutes) {
            if minutes > 60 {
                return Err(format!(
                    "wait_minutes and max_wait_minutes must be 0 to 60, got {minutes}"
                ));
            }
            states.max_wait_minutes = minutes;
        }
        if let Some(minutes) = stop.max_frozen_minutes.or(raw.stop_after_minutes) {
            states.max_frozen_minutes = minutes;
        }
        let commands = raw
            .commands
            .into_iter()
            .map(|c| {
                Ok(CommandRule {
                    pattern: c.pattern,
                    class: c.class,
                    expected_mb: to_mb("expected_gb", c.expected_gb)?,
                    cap_mb: to_mb("cap_gb", c.cap_gb)?,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(Config {
            profile,
            dry_run: raw.dry_run.unwrap_or(true),
            total_cap_mb: to_mb("total_cap_gb", raw.total_cap_gb)?.unwrap_or(scaled(20)),
            states,
            medium: limits(raw.classes.medium, scaled(2), scaled(20).min(4 * 1024))?,
            heavy: limits(raw.classes.heavy, scaled(6), scaled(20).min(10 * 1024))?,
            commands,
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Config::parse("").expect("built-in defaults are valid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_balanced_dry_run() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.profile, "balanced");
        assert!(c.dry_run);
        assert_eq!(c.total_cap_mb, 20480);
        assert_eq!((c.medium.expected_mb, c.medium.cap_mb), (2048, 4096));
        assert_eq!((c.heavy.expected_mb, c.heavy.cap_mb), (6144, 10240));
        let pause = &c.states.pause.when;
        assert_eq!(pause.len(), 1);
        assert_eq!(pause[0].available_below_mb, Some(4096));
        assert_eq!(pause[0].swap_over_percent, None);
        assert_eq!(c.states.max_frozen_minutes, 10);
        assert_eq!(c, Config::default());
    }

    #[test]
    fn small_machine_gets_smaller_defaults_but_keeps_set_values() {
        let c = Config::parse_for("", 16 * 1024).unwrap();
        assert_eq!(c.total_cap_mb, 8192);
        assert_eq!((c.medium.expected_mb, c.medium.cap_mb), (819, 4096));
        // one job may use what all jobs together may use
        assert_eq!((c.heavy.expected_mb, c.heavy.cap_mb), (2457, 8192));
        assert_eq!(c.states.hold.when[0].available_below_mb, Some(2457));
        assert_eq!(c.states.hold.when[1].swap_over_percent, Some(70.0));
        assert_eq!(c.states.pause.when[0].available_below_mb, Some(1638));
        assert_eq!(c.states.stop.when[0].available_below_mb, Some(819));

        let text = "total_cap_gb = 12\n[classes.heavy]\ncap_gb = 10\n\
                    [[states.pause.when]]\navailable_below_gb = 3";
        let c = Config::parse_for(text, 16 * 1024).unwrap();
        assert_eq!((c.total_cap_mb, c.heavy.cap_mb), (12288, 10240));
        assert_eq!(c.states.pause.when[0].available_below_mb, Some(3072));
        assert_eq!(
            Config::parse_for("", 128 * 1024).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn each_profile_has_spec_values() {
        let relaxed = Config::parse("profile = \"relaxed\"").unwrap().states;
        assert_eq!(relaxed.pause.when[0].available_below_mb, Some(2560));
        assert_eq!(relaxed.hold.when.len(), 2);
        let strict = Config::parse("profile = \"strict\"").unwrap().states;
        assert_eq!(strict.hold.when[0].available_below_mb, Some(10240));
        assert_eq!(strict.pause.when.len(), 1);
        assert_eq!(strict.pause.when[0].available_below_mb, Some(6144));
        let hot = strict.hold.when.last().unwrap();
        assert_eq!((hot.temp_over_c, hot.for_seconds), (Some(85.0), 30));
        let stop = &strict.stop.when[0];
        assert_eq!(
            (stop.available_below_mb, stop.for_seconds),
            (Some(3072), 30)
        );
    }

    #[test]
    fn when_replaces_only_that_state() {
        let c = Config::parse(
            r#"
            profile = "balanced"
            [[states.hold.when]]
            available_below_gb = 8
            [[states.hold.when]]
            temp_over_c = 85
            for_seconds = 60
            [[states.pause.when]]
            swap_over_percent = 75
            available_below_gb = 6
            [states.stop]
            enabled = false
            "#,
        )
        .unwrap();
        assert_eq!(c.states.hold.when.len(), 2);
        assert_eq!(c.states.hold.when[0].available_below_mb, Some(8192));
        assert_eq!(c.states.hold.when[1].for_seconds, 60);
        assert_eq!(c.states.pause.when.len(), 1);
        assert!(c.states.hold.enabled && c.states.pause.enabled);
        assert!(!c.states.stop.enabled);
        assert_eq!(c.states.stop.when, Config::default().states.stop.when);
    }

    #[test]
    fn wait_and_stop_times() {
        assert_eq!(Config::default().states.max_wait_minutes, 5);
        let states = Config::parse(
            "[states.hold]\nmax_wait_minutes = 0\n[states.stop]\nmax_frozen_minutes = 20",
        )
        .unwrap()
        .states;
        assert_eq!(
            (states.max_wait_minutes, states.max_frozen_minutes),
            (0, 20)
        );
        assert_eq!(states.hold.when, Config::default().states.hold.when);
        let error = Config::parse("[states.hold]\nmax_wait_minutes = 61").unwrap_err();
        assert!(error.contains("max_wait_minutes"), "{error}");
        assert!(Config::parse("[states.pause]\nmax_wait_minutes = 5").is_err());
    }

    #[test]
    fn simple_times_and_detailed_ones_win() {
        let times = |text: &str| {
            let states = Config::parse(text).unwrap().states;
            (states.max_wait_minutes, states.max_frozen_minutes)
        };
        let simple = "wait_minutes = 3\nstop_after_minutes = 20\n";
        assert_eq!(times(simple), (3, 20));
        let detailed =
            "[states.hold]\nmax_wait_minutes = 4\n[states.stop]\nmax_frozen_minutes = 30";
        assert_eq!(times(&format!("{simple}{detailed}")), (4, 30));
        let error = Config::parse("wait_minutes = 61").unwrap_err();
        assert!(error.contains("wait_minutes"), "{error}");
    }

    #[test]
    fn class_and_command_overrides() {
        let c = Config::parse(
            r#"
            [classes.heavy]
            expected_gb = 8
            cap_gb = 12
            [[commands]]
            match = "*vitest*--coverage*"
            class = "heavy"
            [[commands]]
            match = "./scripts/import-data.sh*"
            class = "heavy"
            expected_gb = 5
            "#,
        )
        .unwrap();
        assert_eq!((c.heavy.expected_mb, c.heavy.cap_mb), (8192, 12288));
        assert_eq!(c.medium, Config::default().medium);
        assert_eq!(c.commands[1].pattern, "./scripts/import-data.sh*");
        assert_eq!(c.commands[1].expected_mb, Some(5120));
        assert_eq!(c.commands[1].cap_mb, None);
    }

    #[test]
    fn rejects_bad_input() {
        for (text, needle) in [
            ("profile = \"fast\"", "fast"),
            ("dryrun = false", "dryrun"),
            ("[[states.hold.when]]\nfor_seconds = 5", "states.hold"),
            ("[[commands]]\nmatch = \"x\"\nclass = \"huge\"", "huge"),
            ("[classes.heavy]\ncap_gb = -1", "cap_gb"),
            ("[classes.heavy]\ncap_gb = nan", "cap_gb"),
            ("[broken", "line 1"),
        ] {
            let error = Config::parse(text).unwrap_err();
            assert!(error.contains(needle), "{text}: {error}");
        }
    }
}
