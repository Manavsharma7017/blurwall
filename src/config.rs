//! User settings and their persistence (`blurwall.ini`).
//!
//! File format (hand-parsed, unknown keys/garbage lines ignored, missing keys → default):
//! ```ini
//! enabled=true
//! mode=any_window        ; always | focused | any_window | maximized_only
//! animation=smooth       ; smooth | fade | off
//! blur=30                ; blur strength percent, 0..=100 (0 = no blur)
//! dim=0                  ; percent black over the blur, 0..=100
//! ignore=a.exe;b.exe     ; exe names whose windows never trigger blur
//! pause_fullscreen=true  ; freeze blur while a fullscreen app is in front
//! ```
//! A legacy `intensity=` token (super_light | light | medium | strong | extra_strong) is mapped
//! to a `blur` percentage when no `blur=` key is present.
//! ```text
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

/// Default blur strength in percent.
pub const BLUR_DEFAULT: u8 = 30;

/// Gaussian sigma at 1/8 scale for a blur percentage: 14.0 * blur/100 (0 -> 0.0 = no blur).
pub fn blur_sigma(blur: u8) -> f32 {
    14.0 * f32::from(blur.min(100)) / 100.0
}

/// Map a legacy `intensity=` token to a blur percentage.
fn legacy_intensity_blur(s: &str) -> Option<u8> {
    match s.trim().to_ascii_lowercase().as_str() {
        "super_light" => Some(7),
        "light" => Some(14),
        "medium" => Some(29),
        "strong" => Some(50),
        "extra_strong" => Some(79),
        _ => None,
    }
}

/// Parse a percentage: integers clamp to 0..=100 (negatives -> 0); garbage -> None.
fn parse_percent(s: &str) -> Option<u8> {
    s.trim().parse::<i64>().ok().map(|n| n.clamp(0, 100) as u8)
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

/// All persisted settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub enabled: bool,
    pub mode: BlurMode,
    pub animation: Animation,
    /// Blur strength percent, 0..=100.
    pub blur: u8,
    /// Dim (black overlay) percent, 0..=100.
    pub dim: u8,
    /// Exe file names (e.g. "rainmeter.exe"), stored lowercase, deduplicated, sorted. Windows of
    /// these apps never trigger blur.
    pub ignore: Vec<String>,
    /// Freeze blur state/animation/rebuilds while a fullscreen app is in front. Default true.
    pub pause_fullscreen: bool,
}

/// Split a `;`-separated exe list: trim, lowercase, drop empties, dedup, sort.
pub fn normalize_ignore(s: &str) -> Vec<String> {
    let mut v: Vec<String> = s
        .split(';')
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    v.sort();
    v.dedup();
    v
}

impl Default for Config {
    /// enabled = true, mode = AnyWindow, animation = Smooth, blur = 30, dim = 0.
    fn default() -> Self {
        Config {
            enabled: true,
            mode: BlurMode::AnyWindow,
            animation: Animation::Smooth,
            blur: BLUR_DEFAULT,
            dim: 0,
            ignore: Vec::new(),
            pause_fullscreen: true,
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
        let mut have_blur = false;
        let mut legacy_blur = None;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            // `ignore` uses ';' as its list separator, so it takes the raw value; every other
            // key strips an inline "; comment" after the value.
            let value = if key == "ignore" {
                value.trim()
            } else {
                value.split(';').next().unwrap_or("").trim()
            };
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
                    if let Some(b) = legacy_intensity_blur(value) {
                        legacy_blur = Some(b);
                    }
                }
                "blur" => {
                    if let Some(b) = parse_percent(value) {
                        cfg.blur = b;
                        have_blur = true;
                    }
                }
                "animation" => {
                    if let Some(a) = Animation::parse(value) {
                        cfg.animation = a;
                    }
                }
                "dim" => {
                    if let Some(d) = parse_percent(value) {
                        cfg.dim = d;
                    }
                }
                "ignore" => cfg.ignore = normalize_ignore(value),
                "pause_fullscreen" => {
                    if value.eq_ignore_ascii_case("true") || value == "1" {
                        cfg.pause_fullscreen = true;
                    } else if value.eq_ignore_ascii_case("false") || value == "0" {
                        cfg.pause_fullscreen = false;
                    }
                }
                _ => {}
            }
        }
        if !have_blur {
            if let Some(b) = legacy_blur {
                cfg.blur = b;
            }
        }
        cfg
    }

    /// Serialize to ini text (pure; used by `save` and tests).
    pub fn to_ini(&self) -> String {
        format!(
            "enabled={}\nmode={}\nanimation={}\nblur={}\ndim={}\nignore={}\npause_fullscreen={}\n",
            self.enabled,
            self.mode.as_str(),
            self.animation.as_str(),
            self.blur,
            self.dim,
            self.ignore.join(";"),
            self.pause_fullscreen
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
        assert_eq!(c.animation, Animation::Smooth);
        assert_eq!(c.blur, 30);
        assert_eq!(c.blur, BLUR_DEFAULT);
        assert_eq!(c.dim, 0);
        assert_eq!(Config::from_ini(""), c);
    }

    #[test]
    fn labels_tokens_and_sigma() {
        assert_eq!(BlurMode::AnyWindow.label(), "When any app window is open");
        assert_eq!(blur_sigma(0), 0.0);
        assert!((blur_sigma(100) - 14.0).abs() < 1e-6);
        assert!((blur_sigma(50) - 7.0).abs() < 1e-6);
        assert!((blur_sigma(30) - 4.2).abs() < 1e-5);
        for m in BlurMode::ALL {
            assert_eq!(BlurMode::parse(m.as_str()), Some(m));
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
                for animation in Animation::ALL {
                    for blur in [0u8, 1, 30, 57, 99, 100] {
                        for dim in [0u8, 10, 33, 100] {
                            let c = Config {
                                enabled,
                                mode,
                                animation,
                                blur,
                                dim,
                                ..Config::default()
                            };
                            assert_eq!(Config::from_ini(&c.to_ini()), c);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn garbage_falls_back_per_key() {
        let text =
            "enabled=maybe\nmode=bogus\nanimation=wobble\nblur=lots\ndim=x\n\x00\x01 junk\n=====\n";
        let c = Config::from_ini(text);
        assert_eq!(c, Config::default());
    }

    #[test]
    fn partial_input_keeps_defaults_for_missing_keys() {
        let c = Config::from_ini("enabled=false\n");
        assert!(!c.enabled);
        assert_eq!(c.mode, BlurMode::AnyWindow);
        assert_eq!(c.blur, 30);
    }

    #[test]
    fn comments_are_ignored() {
        let text = "; header comment\n# another\n\n   \nmode=focused ; inline comment\n  blur = 55  ;x\nenabled=0 # not a comment, invalid\n";
        let c = Config::from_ini(text);
        assert_eq!(c.mode, BlurMode::Focused);
        assert_eq!(c.blur, 55);
        // "0 # not a comment" is not a valid bool, so enabled keeps its default.
        assert!(c.enabled);
    }

    #[test]
    fn keys_and_values_case_insensitive() {
        let c = Config::from_ini("ENABLED=FALSE\nMode=Maximized_Only\nBLUR=80\nANIMATION=Off\n");
        assert!(!c.enabled);
        assert_eq!(c.mode, BlurMode::MaximizedOnly);
        assert_eq!(c.blur, 80);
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
    fn percent_clamps_and_falls_back() {
        assert_eq!(Config::from_ini("blur=150").blur, 100);
        assert_eq!(Config::from_ini("blur=-5").blur, 0);
        assert_eq!(Config::from_ini("blur=0").blur, 0);
        assert_eq!(Config::from_ini("blur=garbage").blur, 30);
        assert_eq!(Config::from_ini("dim=150").dim, 100);
        assert_eq!(Config::from_ini("dim=-5").dim, 0);
        assert_eq!(Config::from_ini("dim=17").dim, 17);
        assert_eq!(Config::from_ini("dim=garbage").dim, 0);
        assert_eq!(Config::from_ini("").dim, 0);
    }

    #[test]
    fn legacy_intensity_migrates() {
        for (tok, pct) in [
            ("super_light", 7),
            ("light", 14),
            ("medium", 29),
            ("strong", 50),
            ("EXTRA_STRONG", 79),
        ] {
            assert_eq!(Config::from_ini(&format!("intensity={tok}\n")).blur, pct);
        }
        // Old dim values stay valid percentages.
        assert_eq!(Config::from_ini("intensity=strong\ndim=40\n").dim, 40);
        // blur= wins regardless of order; bogus intensity ignored.
        assert_eq!(Config::from_ini("blur=12\nintensity=strong\n").blur, 12);
        assert_eq!(Config::from_ini("intensity=strong\nblur=12\n").blur, 12);
        assert_eq!(Config::from_ini("intensity=bogus\n").blur, 30);
        // Saved output no longer contains the legacy key.
        assert!(!Config::default().to_ini().contains("intensity"));
    }

    #[test]
    fn ignore_and_pause_fullscreen() {
        let c = Config {
            ignore: vec!["rainmeter.exe".into(), "yasb.exe".into()],
            pause_fullscreen: false,
            ..Config::default()
        };
        let text = c.to_ini();
        assert!(text.contains(
            "ignore=rainmeter.exe;yasb.exe
"
        ));
        assert_eq!(Config::from_ini(&text), c);
        // Normalization: trim, lowercase, drop empties, dedup, sort.
        let c = Config::from_ini(
            "ignore= YASB.exe ;;rainmeter.EXE; yasb.exe ;
",
        );
        assert_eq!(
            c.ignore,
            vec!["rainmeter.exe".to_string(), "yasb.exe".to_string()]
        );
        // Empty.
        let c = Config::from_ini(
            "ignore=
",
        );
        assert!(c.ignore.is_empty());
        assert_eq!(
            Config::from_ini(&Config::default().to_ini()),
            Config::default()
        );
        // pause_fullscreen forms and default.
        assert!(Config::default().pause_fullscreen);
        assert!(!Config::from_ini("pause_fullscreen=0").pause_fullscreen);
        assert!(!Config::from_ini("pause_fullscreen=FALSE").pause_fullscreen);
        assert!(Config::from_ini("pause_fullscreen=1").pause_fullscreen);
        assert!(Config::from_ini("pause_fullscreen=maybe").pause_fullscreen);
    }
}
