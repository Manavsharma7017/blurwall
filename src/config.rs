//! User settings and their persistence (`blurwall.ini`).
//!
//! File format (hand-parsed, unknown keys/garbage lines ignored, missing keys → default):
//! ```ini
//! enabled=true
//! mode=any_window        ; always | focused | any_window | maximized_only
//! intensity=medium       ; super_light | light | medium | strong | extra_strong
//! animation=smooth       ; smooth | fade | off
//! dim=0                  ; percent black over the blur: 0 | 10 | 20 | 30 | 40 (other numbers snap to nearest)
//! ```
//! Location: next to the exe; if that directory is not writable, `%APPDATA%\blurwall\blurwall.ini`.
//! `load()` reads whichever exists (exe dir first). `save()` writes to the exe dir, falling back
//! to %APPDATA% (creating the folder) on failure.

use std::fs;
use std::path::PathBuf;

/// When the blur should be shown (while enabled).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlurMode {
    /// Always blurred.
    Always,
    /// Blurred while the foreground window is a real app window.
    Focused,
    /// Blurred while any real app window is visible and not minimized. (default)
    AnyWindow,
    /// Blurred while any real app window is maximized or covers its monitor.
    MaximizedOnly,
}

/// Blur strength preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intensity {
    SuperLight,
    Light,
    Medium,
    Strong,
    ExtraStrong,
}

/// Selectable dim percentages (black overlay strength on top of the blur).
pub const DIM_STEPS: [u8; 5] = [0, 10, 20, 30, 40];

/// Snap an arbitrary percentage to the nearest value in `DIM_STEPS`.
pub fn snap_dim(v: i64) -> u8 {
    DIM_STEPS
        .iter()
        .copied()
        .min_by_key(|s| (i64::from(*s) - v).abs())
        .unwrap_or(0)
}

/// How the blur appears/disappears.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Animation {
    /// Progressive "blur builds up" (default).
    Smooth,
    /// Blurred copy fades in (opacity only).
    Fade,
    /// No animation; instant.
    Off,
}

impl Animation {
    pub const ALL: [Animation; 3] = [Animation::Smooth, Animation::Fade, Animation::Off];

    /// Menu label, e.g. "Fade only".
    pub fn label(self) -> &'static str {
        match self {
            Animation::Smooth => "Smooth",
            Animation::Fade => "Fade only",
            Animation::Off => "Off",
        }
    }
    /// ini token, e.g. "fade".
    pub fn as_str(self) -> &'static str {
        match self {
            Animation::Smooth => "smooth",
            Animation::Fade => "fade",
            Animation::Off => "off",
        }
    }
    /// Parse an ini token (case-insensitive, trimmed).
    pub fn parse(s: &str) -> Option<Animation> {
        match s.trim().to_ascii_lowercase().as_str() {
            "smooth" => Some(Animation::Smooth),
            "fade" => Some(Animation::Fade),
            "off" => Some(Animation::Off),
            _ => None,
        }
    }
}

impl BlurMode {
    pub const ALL: [BlurMode; 4] = [
        BlurMode::Always,
        BlurMode::Focused,
        BlurMode::AnyWindow,
        BlurMode::MaximizedOnly,
    ];

    /// Menu label, e.g. "When any app window is open".
    pub fn label(self) -> &'static str {
        match self {
            BlurMode::Always => "Always",
            BlurMode::Focused => "When an app is focused",
            BlurMode::AnyWindow => "When any app window is open",
            BlurMode::MaximizedOnly => "Only when a window is maximized",
        }
    }
    /// ini token, e.g. "any_window".
    pub fn as_str(self) -> &'static str {
        match self {
            BlurMode::Always => "always",
            BlurMode::Focused => "focused",
            BlurMode::AnyWindow => "any_window",
            BlurMode::MaximizedOnly => "maximized_only",
        }
    }
    /// Parse an ini token (case-insensitive, trimmed).
    pub fn parse(s: &str) -> Option<BlurMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "always" => Some(BlurMode::Always),
            "focused" => Some(BlurMode::Focused),
            "any_window" => Some(BlurMode::AnyWindow),
            "maximized_only" => Some(BlurMode::MaximizedOnly),
            _ => None,
        }
    }
}

impl Intensity {
    pub const ALL: [Intensity; 5] = [
        Intensity::SuperLight,
        Intensity::Light,
        Intensity::Medium,
        Intensity::Strong,
        Intensity::ExtraStrong,
    ];

    /// Menu label, e.g. "Extra strong".
    pub fn label(self) -> &'static str {
        match self {
            Intensity::SuperLight => "Super light",
            Intensity::Light => "Light",
            Intensity::Medium => "Medium",
            Intensity::Strong => "Strong",
            Intensity::ExtraStrong => "Extra strong",
        }
    }
    /// ini token, e.g. "extra_strong".
    pub fn as_str(self) -> &'static str {
        match self {
            Intensity::SuperLight => "super_light",
            Intensity::Light => "light",
            Intensity::Medium => "medium",
            Intensity::Strong => "strong",
            Intensity::ExtraStrong => "extra_strong",
        }
    }
    /// Parse an ini token (case-insensitive, trimmed).
    pub fn parse(s: &str) -> Option<Intensity> {
        match s.trim().to_ascii_lowercase().as_str() {
            "super_light" => Some(Intensity::SuperLight),
            "light" => Some(Intensity::Light),
            "medium" => Some(Intensity::Medium),
            "strong" => Some(Intensity::Strong),
            "extra_strong" => Some(Intensity::ExtraStrong),
            _ => None,
        }
    }
    /// Gaussian sigma applied to the 8x-downscaled image: 1.0 / 2.0 / 4.0 / 7.0 / 11.0.
    pub fn sigma(self) -> f32 {
        match self {
            Intensity::SuperLight => 1.0,
            Intensity::Light => 2.0,
            Intensity::Medium => 4.0,
            Intensity::Strong => 7.0,
            Intensity::ExtraStrong => 11.0,
        }
    }
}

/// All persisted settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub mode: BlurMode,
    pub intensity: Intensity,
    pub animation: Animation,
    /// Dim percentage, one of `DIM_STEPS`.
    pub dim: u8,
}

impl Default for Config {
    /// enabled = true, mode = AnyWindow, intensity = Medium, animation = Smooth, dim = 0.
    fn default() -> Self {
        Config {
            enabled: true,
            mode: BlurMode::AnyWindow,
            intensity: Intensity::Medium,
            animation: Animation::Smooth,
            dim: 0,
        }
    }
}

impl Config {
    /// Load from disk; any error → defaults (never fails).
    pub fn load() -> Config {
        for path in candidate_paths() {
            match fs::read_to_string(&path) {
                Ok(text) => return Config::from_ini(&text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => log!("config: cannot read {}: {}", path.display(), e),
            }
        }
        Config::default()
    }

    /// Save to disk (see module docs for location). Errors are logged, not returned.
    pub fn save(&self) {
        let text = self.to_ini();
        let candidates = candidate_paths();
        let mut last_err = None;
        for path in &candidates {
            if let Some(dir) = path.parent() {
                if let Err(e) = fs::create_dir_all(dir) {
                    last_err = Some((path.clone(), e));
                    continue;
                }
            }
            match fs::write(path, &text) {
                Ok(()) => return,
                Err(e) => last_err = Some((path.clone(), e)),
            }
        }
        match last_err {
            Some((path, e)) => log!("config: cannot save to {}: {}", path.display(), e),
            None => log!("config: no writable settings location"),
        }
    }

    /// Parse ini text (pure; used by `load` and tests).
    pub fn from_ini(text: &str) -> Config {
        let mut cfg = Config::default();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            // Strip an inline "; comment" after the value.
            let line = match line.find(';') {
                Some(i) => &line[..i],
                None => line,
            };
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "enabled" => {
                    if value.eq_ignore_ascii_case("true") || value == "1" {
                        cfg.enabled = true;
                    } else if value.eq_ignore_ascii_case("false") || value == "0" {
                        cfg.enabled = false;
                    }
                }
                "mode" => {
                    if let Some(m) = BlurMode::parse(value) {
                        cfg.mode = m;
                    }
                }
                "intensity" => {
                    if let Some(i) = Intensity::parse(value) {
                        cfg.intensity = i;
                    }
                }
                "animation" => {
                    if let Some(a) = Animation::parse(value) {
                        cfg.animation = a;
                    }
                }
                "dim" => {
                    if let Ok(n) = value.parse::<i64>() {
                        cfg.dim = snap_dim(n);
                    }
                }
                _ => {}
            }
        }
        cfg
    }

    /// Serialize to ini text (pure; used by `save` and tests).
    pub fn to_ini(&self) -> String {
        format!(
            "enabled={}\nmode={}\nintensity={}\nanimation={}\ndim={}\n",
            self.enabled,
            self.mode.as_str(),
            self.intensity.as_str(),
            self.animation.as_str(),
            self.dim
        )
    }
}

/// Candidate settings paths in priority order: [exe dir, %APPDATA%\blurwall].
fn candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(2);
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.to_path_buf()))
    {
        paths.push(dir.join("blurwall.ini"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        paths.push(PathBuf::from(appdata).join("blurwall").join("blurwall.ini"));
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        let c = Config::default();
        assert!(c.enabled);
        assert_eq!(c.mode, BlurMode::AnyWindow);
        assert_eq!(c.intensity, Intensity::Medium);
        assert_eq!(c.animation, Animation::Smooth);
        assert_eq!(Config::from_ini(""), c);
    }

    #[test]
    fn labels_tokens_and_sigma() {
        assert_eq!(BlurMode::AnyWindow.label(), "When any app window is open");
        assert_eq!(Intensity::ExtraStrong.label(), "Extra strong");
        assert_eq!(Intensity::SuperLight.sigma(), 1.0);
        assert_eq!(Intensity::Light.sigma(), 2.0);
        assert_eq!(Intensity::Medium.sigma(), 4.0);
        assert_eq!(Intensity::Strong.sigma(), 7.0);
        assert_eq!(Intensity::ExtraStrong.sigma(), 11.0);
        for m in BlurMode::ALL {
            assert_eq!(BlurMode::parse(m.as_str()), Some(m));
        }
        for i in Intensity::ALL {
            assert_eq!(Intensity::parse(i.as_str()), Some(i));
        }
        assert_eq!(Animation::Smooth.label(), "Smooth");
        assert_eq!(Animation::Fade.label(), "Fade only");
        assert_eq!(Animation::Off.label(), "Off");
        for a in Animation::ALL {
            assert_eq!(Animation::parse(a.as_str()), Some(a));
        }
        assert_eq!(Animation::parse(" FADE "), Some(Animation::Fade));
        assert_eq!(Animation::parse("bogus"), None);
    }

    #[test]
    fn round_trip_all_combinations() {
        for enabled in [true, false] {
            for mode in BlurMode::ALL {
                for intensity in Intensity::ALL {
                    for animation in Animation::ALL {
                        for dim in DIM_STEPS {
                            let c = Config { enabled, mode, intensity, animation, dim };
                            assert_eq!(Config::from_ini(&c.to_ini()), c);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn garbage_falls_back_per_key() {
        let text = "enabled=maybe\nmode=bogus\nanimation=wobble\nintensity=Strong\n\x00\x01 junk\n=====\n";
        let c = Config::from_ini(text);
        assert!(c.enabled); // invalid -> default
        assert_eq!(c.animation, Animation::Smooth); // invalid -> default
        assert_eq!(c.mode, BlurMode::AnyWindow); // invalid -> default
        assert_eq!(c.intensity, Intensity::Strong); // valid, parsed
    }

    #[test]
    fn partial_input_keeps_defaults_for_missing_keys() {
        let c = Config::from_ini("enabled=false\n");
        assert!(!c.enabled);
        assert_eq!(c.mode, BlurMode::AnyWindow);
        assert_eq!(c.intensity, Intensity::Medium);
    }

    #[test]
    fn comments_are_ignored() {
        let text = "; header comment\n# another\n\n   \nmode=focused ; inline comment\n  intensity = light  ;x\nenabled=0 # not a comment, invalid\n";
        let c = Config::from_ini(text);
        assert_eq!(c.mode, BlurMode::Focused);
        assert_eq!(c.intensity, Intensity::Light);
        // "0 # not a comment" is not a valid bool, so enabled keeps its default.
        assert!(c.enabled);
    }

    #[test]
    fn keys_and_values_case_insensitive() {
        let c = Config::from_ini("ENABLED=FALSE\nMode=Maximized_Only\nIntensity=EXTRA_STRONG\nANIMATION=Off\n");
        assert!(!c.enabled);
        assert_eq!(c.mode, BlurMode::MaximizedOnly);
        assert_eq!(c.intensity, Intensity::ExtraStrong);
        assert_eq!(c.animation, Animation::Off);
    }

    #[test]
    fn enabled_accepts_numeric_and_word_forms() {
        assert!(Config::from_ini("enabled=1").enabled);
        assert!(Config::from_ini("enabled=True").enabled);
        assert!(!Config::from_ini("enabled=0").enabled);
        assert!(!Config::from_ini("enabled=FALSE").enabled);
    }

    #[test]
    fn last_valid_value_wins_and_values_with_equals_are_invalid() {
        let c = Config::from_ini("mode=always\nmode=focused\n");
        assert_eq!(c.mode, BlurMode::Focused);
        // Value containing '=' is split at the first '=' and is not a valid token.
        let c = Config::from_ini("mode=a=always");
        assert_eq!(c.mode, BlurMode::AnyWindow);
    }

    #[test]
    fn dim_snaps_and_falls_back() {
        assert_eq!(Config::from_ini("dim=17").dim, 20);
        assert_eq!(Config::from_ini("dim=100").dim, 40);
        assert_eq!(Config::from_ini("dim=-5").dim, 0);
        assert_eq!(Config::from_ini("dim=30").dim, 30);
        assert_eq!(Config::from_ini("dim=garbage").dim, 0);
        assert_eq!(Config::from_ini("").dim, 0);
    }
}
