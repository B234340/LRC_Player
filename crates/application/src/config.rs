use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

/// UI language. Japanese is the default (the primary users are Japanese).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    En,
    #[default]
    Ja,
    Zh,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtistViewMode {
    #[default]
    Artist,
    AlbumArtist,
    Composer,
}

impl ArtistViewMode {
    pub fn label(self) -> &'static str {
        match self {
            ArtistViewMode::Artist => "Artist",
            ArtistViewMode::AlbumArtist => "Album Artist",
            ArtistViewMode::Composer => "Composer",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            ArtistViewMode::Artist => "artist",
            ArtistViewMode::AlbumArtist => "album_artist",
            ArtistViewMode::Composer => "composer",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    #[default]
    Info,
    Error,
    Warn,
    Debug,
    Trace,
}

impl LogLevel {
    /// Filter directive understood by `tracing_subscriber::EnvFilter` / `LevelFilter`.
    pub fn as_filter_str(self) -> &'static str {
        match self {
            LogLevel::Error => "error",
            LogLevel::Warn => "warn",
            LogLevel::Info => "info",
            LogLevel::Debug => "debug",
            LogLevel::Trace => "trace",
        }
    }
}

/// Resampler used by the audio engine when the file rate differs from the device rate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ResamplerSetting {
    /// Synchronous FFT resampler (best quality / CPU for fixed rate pairs).
    #[default]
    Fft,
    /// Windowed-sinc resampler whose filter length is the "resampler taps" setting.
    Sinc,
}

/// Loudness normalization source (ReplayGain tags, or EBU R128 measurements for untagged
/// files).
///
/// Default `Track`: in a shuffled or mixed queue every track plays at the same loudness, which
/// is what ReplayGain-aware players (foobar2000, Plexamp, Spotify-style "normalize volume")
/// default to. `Album` keeps the level differences inside an album and needs album data
/// (tags, or every track of the album measured); it falls back to the track gain otherwise.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum NormalizationModeSetting {
    Off,
    #[default]
    Track,
    Album,
}

/// Headphone crossfeed strength, named by audible strength (`"weak"` | `"medium"` |
/// `"strong"`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum CrossfeedLevelSetting {
    Weak,
    #[default]
    Medium,
    Strong,
}

/// Swapping of the left and right channel (`"off"` | `"after_eq"` | `"before_eq"`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ChannelSwapSetting {
    #[default]
    Off,
    /// After the EQs: for a reversed cable or wiring, so that each driver keeps its correction.
    /// The one to offer first when swapping is turned on.
    AfterEq,
    /// Before the EQs: for a reversed recording or way of wearing.
    BeforeEq,
}

/// Channel tools: swap, balance and polarity of the two front channels. Neutral by default.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ChannelToolsSetting {
    pub swap: ChannelSwapSetting,
    /// -1 (left only) ..= 1 (right only); 0 = centre. Only lowers the opposite side.
    pub balance: f32,
    pub invert_left: bool,
    pub invert_right: bool,
}

impl ChannelToolsSetting {
    /// Values from a hand-edited file brought into range.
    pub fn sanitized(self) -> Self {
        let balance = if self.balance.is_finite() { self.balance.clamp(-1.0, 1.0) } else { 0.0 };
        Self { balance, ..self }
    }
}

/// Range of [`VolumeCompensationSetting::reference_volume`]. Not down to 0: there is no
/// distance to silence.
pub const COMPENSATION_REFERENCE_RANGE: std::ops::RangeInclusive<f32> = 0.1..=1.0;

/// Low-volume compensation: a bass and a treble boost that grows with how far the volume is
/// below `reference_volume`. Off by default.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VolumeCompensationSetting {
    pub enabled: bool,
    /// Volume at and above which nothing is added: a slider position like `StateDto::volume`
    /// (1 = 100 %), not a linear gain (see `volume_to_linear`).
    pub reference_volume: f32,
    /// 0 (nothing) ..= 1 (full).
    pub strength: f32,
}

impl Default for VolumeCompensationSetting {
    fn default() -> Self {
        Self { enabled: false, reference_volume: 1.0, strength: 0.5 }
    }
}

impl VolumeCompensationSetting {
    /// Values from a hand-edited file brought into range.
    pub fn sanitized(self) -> Self {
        let d = Self::default();
        let reference = if self.reference_volume.is_finite() { self.reference_volume } else { d.reference_volume };
        let strength = if self.strength.is_finite() { self.strength } else { d.strength };
        Self {
            reference_volume: reference.clamp(*COMPENSATION_REFERENCE_RANGE.start(), *COMPENSATION_REFERENCE_RANGE.end()),
            strength: strength.clamp(0.0, 1.0),
            ..self
        }
    }
}

/// Dither policy for integer output (`"auto"` | `"off"`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum DitherSetting {
    /// TPDF dither, only while the sound is processed, on 16/24-bit integer output, or on
    /// macOS on a float stream whose device physical format is 16 bit or less (pre-dither).
    #[default]
    Auto,
    Off,
}

/// Parametric-EQ filter type (`"peak"` | `"low_shelf"` | `"high_shelf"` | `"low_pass"` |
/// `"high_pass"`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PeqFilterKindSetting {
    #[default]
    Peak,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

/// One parametric-EQ filter (`gain_db` is ignored by the pass filters).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct PeqFilterSetting {
    #[serde(default)]
    pub kind: PeqFilterKindSetting,
    #[serde(default = "default_peq_freq")]
    pub freq_hz: f32,
    #[serde(default)]
    pub gain_db: f32,
    #[serde(default = "default_peq_q")]
    pub q: f32,
}

impl Default for PeqFilterSetting {
    fn default() -> Self {
        Self {
            kind: PeqFilterKindSetting::Peak,
            freq_hz: default_peq_freq(),
            gain_db: 0.0,
            q: default_peq_q(),
        }
    }
}

fn default_peq_freq() -> f32 {
    1000.0
}

fn default_peq_q() -> f32 {
    std::f32::consts::FRAC_1_SQRT_2
}

/// How the parametric EQ maps onto the channels (`"linked"` | `"separate"`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PeqChannelModeSetting {
    /// One filter set for both channels.
    #[default]
    Linked,
    /// `preamp_db`/`filters` for the left channel, `right` for the right channel.
    Separate,
}

/// Filter set and preamp of one channel.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct PeqChannelSetting {
    #[serde(default)]
    pub preamp_db: f32,
    #[serde(default)]
    pub filters: Vec<PeqFilterSetting>,
}

/// Parametric EQ (in series after the 10-band EQ). Off and empty by default. In
/// `channel_mode: "separate"` `preamp_db`/`filters` are the left channel's and `right` the
/// right channel's; configs written before the setting existed load as linked.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ParametricEqSetting {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub preamp_db: f32,
    #[serde(default)]
    pub filters: Vec<PeqFilterSetting>,
    #[serde(default)]
    pub channel_mode: PeqChannelModeSetting,
    #[serde(default)]
    pub right: PeqChannelSetting,
}

/// Automatic PEQ creation (fit a measured response to a target): the imported curve files
/// and the fitting options. Paths are reloaded at start when the files still exist.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AutoEqSetting {
    /// Target curve file (`None` = none chosen, unless `target_flat`).
    pub target_path: Option<String>,
    /// Use a flat (0 dB) target instead of a file.
    pub target_flat: bool,
    /// Measured response: of both earpieces when `same_source`, else of the left one.
    pub source_path: Option<String>,
    /// Measured response of the right earpiece (used when `same_source` is off).
    pub source_r_path: Option<String>,
    /// One measurement for both channels.
    pub same_source: bool,
    pub max_filters: usize,
    pub max_gain_db: f32,
    pub min_q: f32,
    pub max_q: f32,
    pub freq_min_hz: f32,
    pub freq_max_hz: f32,
    /// Largest boost above ~8 kHz (dB).
    pub treble_boost_limit_db: f32,
    pub use_shelves: bool,
}

impl Default for AutoEqSetting {
    fn default() -> Self {
        Self {
            target_path: None,
            target_flat: false,
            source_path: None,
            source_r_path: None,
            same_source: true,
            max_filters: 10,
            max_gain_db: 12.0,
            min_q: 0.5,
            max_q: 6.0,
            freq_min_hz: 20.0,
            freq_max_hz: 16_000.0,
            treble_boost_limit_db: 3.0,
            use_shelves: true,
        }
    }
}

/// Default Sinc resampler length (taps). 32 cut the treble audibly (about -17 dB at 15 kHz);
/// 256 is flat to 20 kHz. Stored smaller values are not rewritten here: the converter applies
/// its own floor.
pub const DEFAULT_RESAMPLER_TAPS: usize = 256;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DeviceSettings {
    pub resampler_taps: usize,
}

impl Default for DeviceSettings {
    fn default() -> Self {
        Self { resampler_taps: DEFAULT_RESAMPLER_TAPS }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Config {
    pub resampler_taps: usize,
    pub preferred_output_device: Option<String>,
    #[serde(default)]
    pub device_settings: HashMap<String, DeviceSettings>,
    #[serde(default)]
    pub language: Language,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default)]
    pub log_level: LogLevel,
    /// Engine resampler (applied when the engine starts).
    #[serde(default)]
    pub resampler: ResamplerSetting,
    /// UI accent color key (`teal`, `blue`, `violet`, `rose`, `amber`, `green`).
    #[serde(default = "default_accent")]
    pub accent: String,
    /// Point size of the active lyric line.
    #[serde(default = "default_lyric_font_size")]
    pub lyric_font_size: f32,
    /// Karaoke (left-to-right) fill for lyrics with word/char timings.
    #[serde(default = "default_true")]
    pub karaoke: bool,
    /// Estimate a karaoke fill for line-based lyrics (spread over the line, weighted by
    /// syllables). Display only; never written to the `.lrc`.
    #[serde(default = "default_true")]
    pub estimate_karaoke: bool,
    /// Slim live spectrum strip on the Now Playing page.
    #[serde(default)]
    pub show_spectrum: bool,
    /// Keep the library in step with its folders without manual rescans: scan at startup
    /// and whenever files change in a watched folder.
    #[serde(default = "default_true")]
    pub auto_sync_library: bool,
    /// External command that adds per-character timing to an `.lrc` (e.g. `lrc-align`); the
    /// audio and `.lrc` paths are appended. Empty = feature off.
    #[serde(default)]
    pub align_command: String,
    /// Look up lyrics on LRCLIB (lrclib.net) for tracks without any (sends title, artist,
    /// album and duration). Off by default.
    #[serde(default)]
    pub fetch_lyrics_online: bool,
    /// When the playing track's album art is small, look up a larger cover online (iTunes
    /// Search API, MusicBrainz + Cover Art Archive; sends album title and artist). The cover
    /// is cached in the data folder; audio files are never changed. Off by default.
    #[serde(default)]
    pub fetch_artwork_online: bool,
    /// Playback speed (1 = normal). Done by resampling: the pitch follows the speed.
    #[serde(default = "default_speed")]
    pub playback_speed: f32,
    /// Crossfade between consecutive tracks (ms); 0 = gapless (default).
    #[serde(default)]
    pub crossfade_ms: u32,
    /// No crossfade between consecutive tracks of the same album (live albums, DJ mixes).
    #[serde(default = "default_true")]
    pub crossfade_skip_same_album: bool,
    /// Loudness normalization (`"off"` | `"track"` | `"album"`).
    #[serde(default)]
    pub normalization_mode: NormalizationModeSetting,
    /// Gain added on top of the normalization gain (dB). 0 = the ReplayGain 2.0 reference
    /// (-18 LUFS).
    #[serde(default)]
    pub normalization_preamp_db: f32,
    /// Limit the normalization gain so that the track (or album) peak stays at or below
    /// full scale.
    #[serde(default = "default_true")]
    pub prevent_clipping: bool,
    /// Headphone crossfeed on/off (stereo output only).
    #[serde(default)]
    pub crossfeed_enabled: bool,
    #[serde(default)]
    pub crossfeed_level: CrossfeedLevelSetting,
    /// Swap, balance and polarity of the channels (stereo output only).
    #[serde(default)]
    pub channel_tools: ChannelToolsSetting,
    /// Bass and treble boost at low volume.
    #[serde(default)]
    pub volume_compensation: VolumeCompensationSetting,
    /// Lower the level by the EQs' largest boost so boosts do not clip.
    #[serde(default = "default_true")]
    pub auto_headroom: bool,
    #[serde(default)]
    pub dither: DitherSetting,
    /// WASAPI exclusive output (Windows only; ignored elsewhere).
    #[serde(default)]
    pub exclusive_mode: bool,
    /// macOS: switch the output device's sample rate (Audio MIDI Setup) to the track's rate.
    /// Changes the rate for every app on the device. Off by default; ignored elsewhere.
    #[serde(default)]
    pub match_device_rate: bool,
    /// macOS: raise the output device's physical bit depth (Audio MIDI Setup "Format") when
    /// it is shallower than available. Off by default; ignored elsewhere.
    #[serde(default)]
    pub raise_device_bit_depth: bool,
    /// Windows shared mode: open the output as a WASAPI Raw stream so the system/OEM audio
    /// enhancements (Equalizer APO, Dolby, Nahimic, Loudness Equalization) are bypassed for
    /// this player. Off by default; ignored elsewhere.
    #[serde(default)]
    pub bypass_system_effects: bool,
    #[serde(default)]
    pub parametric_eq: ParametricEqSetting,
    /// Automatic PEQ creation (curve files + options).
    #[serde(default)]
    pub auto_eq: AutoEqSetting,
    /// Desktop lyrics: a small always-on-top window with the current line.
    #[serde(default)]
    pub desktop_lyrics: DesktopLyricsSetting,
    /// Always-on display.
    #[serde(default)]
    pub ambient: AmbientSetting,
}

/// Always-on display (clock, lyrics and track in full screen).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AmbientSetting {
    pub show_clock: bool,
    pub show_lyrics: bool,
    /// The blurred cover behind everything (off: black).
    pub show_backdrop: bool,
    /// Size of the lyrics, 1 = made for the screen. Apart from the size in the window.
    pub lyrics_scale: f32,
    /// How bright everything is drawn, `0..=1` (darker: less burn-in).
    pub brightness: f32,
    /// The display does not turn off meanwhile.
    pub keep_display_on: bool,
    /// The same for the screen saver (off: the display turns off as the system is set).
    pub saver_keeps_display_on: bool,
    /// The screen saver turns black after this many minutes without playback (0: never).
    pub saver_black_after_min: u32,
}

/// Range of [`AmbientSetting::lyrics_scale`].
pub const AMBIENT_LYRICS_RANGE: std::ops::RangeInclusive<f32> = 0.6..=2.0;
/// Range of [`AmbientSetting::brightness`].
pub const AMBIENT_BRIGHTNESS_RANGE: std::ops::RangeInclusive<f32> = 0.2..=1.0;

impl Default for AmbientSetting {
    fn default() -> Self {
        Self { show_clock: true, show_lyrics: true, show_backdrop: true, lyrics_scale: 1.0, brightness: 0.7, keep_display_on: true, saver_keeps_display_on: false, saver_black_after_min: 10 }
    }
}

impl AmbientSetting {
    /// Values from a hand-edited file brought into range.
    pub fn sanitized(self) -> Self {
        let brightness = if self.brightness.is_finite() { self.brightness } else { Self::default().brightness };
        let scale = if self.lyrics_scale.is_finite() { self.lyrics_scale } else { Self::default().lyrics_scale };
        Self {
            brightness: brightness.clamp(*AMBIENT_BRIGHTNESS_RANGE.start(), *AMBIENT_BRIGHTNESS_RANGE.end()),
            lyrics_scale: scale.clamp(*AMBIENT_LYRICS_RANGE.start(), *AMBIENT_LYRICS_RANGE.end()),
            ..self
        }
    }
}

/// Desktop lyrics window settings (geometry lives in `state.json`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DesktopLyricsSetting {
    /// The window is shown.
    pub enabled: bool,
    /// Point size of the current line (the next line is smaller).
    pub font_size: f32,
    /// Background opacity `0..=1` (the text stays opaque).
    pub opacity: f32,
    pub show_next_line: bool,
    pub show_title: bool,
    /// Click-through: the window ignores the mouse (unlock from the main window).
    pub locked: bool,
    /// The current track's album art left of the text (hidden in a narrow window).
    pub show_artwork: bool,
}

/// Range of [`DesktopLyricsSetting::font_size`].
pub const DESKTOP_LYRICS_FONT_RANGE: std::ops::RangeInclusive<f32> = 16.0..=72.0;

impl Default for DesktopLyricsSetting {
    fn default() -> Self {
        Self { enabled: false, font_size: 32.0, opacity: 0.7, show_next_line: true, show_title: false, locked: false, show_artwork: true }
    }
}

impl DesktopLyricsSetting {
    /// Values from a hand-edited file brought into range.
    pub fn sanitized(self) -> Self {
        let font_size = if self.font_size.is_finite() { self.font_size } else { Self::default().font_size };
        let opacity = if self.opacity.is_finite() { self.opacity } else { Self::default().opacity };
        Self {
            font_size: font_size.clamp(*DESKTOP_LYRICS_FONT_RANGE.start(), *DESKTOP_LYRICS_FONT_RANGE.end()),
            opacity: opacity.clamp(0.0, 1.0),
            ..self
        }
    }
}

fn default_accent() -> String {
    "teal".to_string()
}

/// Default size of the active lyric line (points).
pub const DEFAULT_LYRIC_FONT_SIZE: f32 = 30.0;

fn default_lyric_font_size() -> f32 {
    DEFAULT_LYRIC_FONT_SIZE
}

fn default_speed() -> f32 {
    1.0
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            resampler_taps: DEFAULT_RESAMPLER_TAPS,
            preferred_output_device: None,
            device_settings: HashMap::new(),
            language: Language::default(),
            theme: Theme::default(),
            log_level: LogLevel::default(),
            resampler: ResamplerSetting::default(),
            accent: default_accent(),
            lyric_font_size: DEFAULT_LYRIC_FONT_SIZE,
            karaoke: true,
            estimate_karaoke: true,
            show_spectrum: false,
            auto_sync_library: true,
            align_command: String::new(),
            fetch_lyrics_online: false,
            fetch_artwork_online: false,
            playback_speed: 1.0,
            crossfade_ms: 0,
            crossfade_skip_same_album: true,
            normalization_mode: NormalizationModeSetting::default(),
            normalization_preamp_db: 0.0,
            prevent_clipping: true,
            crossfeed_enabled: false,
            crossfeed_level: CrossfeedLevelSetting::default(),
            channel_tools: ChannelToolsSetting::default(),
            volume_compensation: VolumeCompensationSetting::default(),
            auto_headroom: true,
            dither: DitherSetting::default(),
            exclusive_mode: false,
            match_device_rate: false,
            raise_device_bit_depth: false,
            bypass_system_effects: false,
            parametric_eq: ParametricEqSetting::default(),
            auto_eq: AutoEqSetting::default(),
            desktop_lyrics: DesktopLyricsSetting::default(),
            ambient: AmbientSetting::default(),
        }
    }
}

impl Config {
    pub fn taps_for_device(&self, device: Option<&String>) -> usize {
        if let Some(device_name) = device {
            if let Some(settings) = self.device_settings.get(device_name) {
                return settings.resampler_taps;
            }
        }
        self.resampler_taps
    }

    pub fn set_taps_for_device(&mut self, device: String, taps: usize) {
        self.device_settings
            .entry(device)
            .or_default()
            .resampler_taps = taps;
    }

    fn path() -> Option<PathBuf> {
        let exe_path = std::env::current_exe().ok()?;
        let exe_dir = exe_path.parent()?;
        let data_dir = exe_dir.join("data");
        std::fs::create_dir_all(&data_dir).ok()?;
        Some(data_dir.join("config.json"))
    }

    pub fn load() -> Self {
        match Self::path() {
            Some(path) => Self::load_from(&path),
            None => Default::default(),
        }
    }

    /// Settings from `path`; defaults when it is missing. A file that cannot be parsed is
    /// moved aside (see `lrc_player_shared::recovery`) rather than left to be overwritten.
    pub(crate) fn load_from(path: &std::path::Path) -> Self {
        let Ok(s) = fs::read_to_string(path) else { return Default::default() };
        match serde_json::from_str::<Self>(&s) {
            Ok(mut cfg) => {
                cfg.channel_tools = cfg.channel_tools.sanitized();
                cfg.volume_compensation = cfg.volume_compensation.sanitized();
                cfg
            }
            Err(err) => {
                lrc_player_shared::recovery::quarantine(path, &err.to_string());
                Default::default()
            }
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        if let Some(path) = Self::path() {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let tmp = path.with_extension("tmp");
            let mut f = fs::File::create(&tmp)?;
            let s = serde_json::to_string_pretty(self)?;
            f.write_all(s.as_bytes())?;
            f.sync_all()?;
            fs::rename(tmp, &path)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_config_is_kept_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("lrc_cfg_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");

        // Missing file: plain defaults, nothing created.
        assert_eq!(Config::load_from(&path).accent, "teal");
        assert!(!path.exists());

        // A value this version does not know (e.g. written by a newer build).
        let text = r#"{"theme": "solarized-from-the-future", "accent": "pink"}"#;
        std::fs::write(&path, text).unwrap();
        assert_eq!(Config::load_from(&path).accent, "teal", "falls back to defaults");
        assert!(!path.exists(), "the unreadable file was moved aside");
        let kept: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_config_json_gets_ui_defaults() {
        let cfg: Config = serde_json::from_str(r#"{"resampler_taps": 64, "preferred_output_device": null}"#).unwrap();
        assert_eq!(cfg.language, Language::Ja);
        assert_eq!(cfg.accent, "teal");
        assert_eq!(cfg.lyric_font_size, DEFAULT_LYRIC_FONT_SIZE);
        assert!(cfg.karaoke);
        assert!(cfg.estimate_karaoke);
        assert!(!cfg.fetch_lyrics_online, "online lookups are opt-in");
        assert!(!cfg.fetch_artwork_online, "online cover lookups are opt-in");
        assert_eq!(cfg.crossfade_ms, 0, "gapless by default");
        assert_eq!(cfg.playback_speed, 1.0);
        assert!(cfg.crossfade_skip_same_album);
        assert!(!cfg.show_spectrum);
        assert_eq!(cfg.normalization_mode, NormalizationModeSetting::Track);
        assert_eq!(cfg.normalization_preamp_db, 0.0);
        assert!(cfg.prevent_clipping);
        assert!(!cfg.crossfeed_enabled);
        assert_eq!(cfg.crossfeed_level, CrossfeedLevelSetting::Medium);
        assert!(cfg.auto_headroom);
        assert_eq!(cfg.dither, DitherSetting::Auto);
        assert!(!cfg.exclusive_mode);
        assert_eq!(cfg.parametric_eq, ParametricEqSetting::default());
        assert!(!cfg.parametric_eq.enabled && cfg.parametric_eq.filters.is_empty());
        let back: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.resampler_taps, 64);
    }

    #[test]
    fn ambient_defaults_and_partial_objects() {
        let old: Config = serde_json::from_str(r#"{"resampler_taps": 32, "preferred_output_device": null}"#).unwrap();
        assert_eq!(old.ambient, AmbientSetting::default());
        let partial: Config =
            serde_json::from_str(r#"{"resampler_taps": 32, "preferred_output_device": null, "ambient": {"show_clock": false, "brightness": 9.0}}"#).unwrap();
        assert!(!partial.ambient.show_clock && partial.ambient.show_lyrics && partial.ambient.keep_display_on);
        assert_eq!(partial.ambient.sanitized().brightness, 1.0);
        assert_eq!(AmbientSetting { brightness: f32::NAN, ..Default::default() }.sanitized(), AmbientSetting::default());
    }

    #[test]
    fn desktop_lyrics_defaults_and_partial_objects() {
        let old: Config = serde_json::from_str(r#"{"resampler_taps": 32, "preferred_output_device": null}"#).unwrap();
        let d = old.desktop_lyrics;
        assert_eq!(d, DesktopLyricsSetting::default());
        assert!(!d.enabled && !d.locked, "off and unlocked by default");
        assert!(d.show_next_line && !d.show_title);
        assert!(d.show_artwork, "album art on by default");
        assert!(DESKTOP_LYRICS_FONT_RANGE.contains(&d.font_size));
        assert!((0.0..=1.0).contains(&d.opacity));
        let partial: Config = serde_json::from_str(
            r#"{"resampler_taps": 32, "preferred_output_device": null, "desktop_lyrics": {"enabled": true, "opacity": 3.0, "font_size": 4}}"#,
        )
        .unwrap();
        assert!(partial.desktop_lyrics.enabled);
        assert!(partial.desktop_lyrics.show_next_line, "missing fields take their defaults");
        assert!(partial.desktop_lyrics.show_artwork, "configs written before the setting existed show the art");
        let s = partial.desktop_lyrics.sanitized();
        assert_eq!((s.opacity, s.font_size), (1.0, 16.0));
        let back: Config = serde_json::from_str(&serde_json::to_string(&partial).unwrap()).unwrap();
        assert_eq!(back.desktop_lyrics, partial.desktop_lyrics);
    }

    #[test]
    fn normalization_settings_round_trip() {
        let cfg: Config = serde_json::from_str(
            r#"{"resampler_taps": 32, "preferred_output_device": null,
                "normalization_mode": "album", "normalization_preamp_db": -3.5, "prevent_clipping": false}"#,
        )
        .unwrap();
        assert_eq!(cfg.normalization_mode, NormalizationModeSetting::Album);
        assert_eq!(cfg.normalization_preamp_db, -3.5);
        assert!(!cfg.prevent_clipping);
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["normalization_mode"], "album");
        let back: Config = serde_json::from_value(json).unwrap();
        assert_eq!(back.normalization_mode, NormalizationModeSetting::Album);
        assert_eq!(back.normalization_preamp_db, -3.5);
        for (text, mode) in [("off", NormalizationModeSetting::Off), ("track", NormalizationModeSetting::Track)] {
            let v: NormalizationModeSetting = serde_json::from_str(&format!("\"{text}\"")).unwrap();
            assert_eq!(v, mode);
        }
        assert_eq!(Config::default().normalization_mode, NormalizationModeSetting::Track);
    }

    #[test]
    fn sound_quality_defaults_match_old_configs() {
        let d = Config::default();
        let old: Config = serde_json::from_str(r#"{"resampler_taps": 32, "preferred_output_device": null}"#).unwrap();
        assert_eq!(old.crossfeed_enabled, d.crossfeed_enabled);
        assert_eq!(old.crossfeed_level, d.crossfeed_level);
        assert_eq!(old.auto_headroom, d.auto_headroom);
        assert_eq!(old.dither, d.dither);
        assert_eq!(old.exclusive_mode, d.exclusive_mode);
        assert_eq!(old.parametric_eq, d.parametric_eq);
        // A partial parametric EQ object (e.g. hand-edited) fills in the rest.
        let partial: Config = serde_json::from_str(
            r#"{"resampler_taps": 32, "preferred_output_device": null,
                "parametric_eq": {"enabled": true, "filters": [{"kind": "low_shelf", "gain_db": 3.0}, {}]}}"#,
        )
        .unwrap();
        assert!(partial.parametric_eq.enabled);
        assert_eq!(partial.parametric_eq.preamp_db, 0.0);
        let f = partial.parametric_eq.filters[0];
        assert_eq!(f.kind, PeqFilterKindSetting::LowShelf);
        assert_eq!((f.freq_hz, f.gain_db), (1000.0, 3.0));
        assert!((f.q - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
        assert_eq!(partial.parametric_eq.filters[1], PeqFilterSetting::default());
    }

    #[test]
    fn sound_quality_settings_round_trip() {
        let cfg = Config {
            crossfeed_enabled: true,
            crossfeed_level: CrossfeedLevelSetting::Strong,
            auto_headroom: false,
            dither: DitherSetting::Off,
            exclusive_mode: true,
            parametric_eq: ParametricEqSetting {
                enabled: true,
                preamp_db: -6.2,
                filters: vec![
                    PeqFilterSetting { kind: PeqFilterKindSetting::Peak, freq_hz: 105.0, gain_db: 4.2, q: 0.7 },
                    PeqFilterSetting { kind: PeqFilterKindSetting::HighShelf, freq_hz: 10_000.0, gain_db: -3.0, q: 0.71 },
                    PeqFilterSetting { kind: PeqFilterKindSetting::HighPass, freq_hz: 20.0, gain_db: 0.0, q: 0.5 },
                ],
                ..Default::default()
            },
            ..Config::default()
        };
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["crossfeed_level"], "strong");
        assert_eq!(json["dither"], "off");
        assert_eq!(json["parametric_eq"]["filters"][1]["kind"], "high_shelf");
        let back: Config = serde_json::from_value(json).unwrap();
        assert!(back.crossfeed_enabled);
        assert_eq!(back.crossfeed_level, CrossfeedLevelSetting::Strong);
        assert!(!back.auto_headroom);
        assert_eq!(back.dither, DitherSetting::Off);
        assert!(back.exclusive_mode);
        assert_eq!(back.parametric_eq, cfg.parametric_eq);
        for (text, level) in [("weak", CrossfeedLevelSetting::Weak), ("medium", CrossfeedLevelSetting::Medium)] {
            let v: CrossfeedLevelSetting = serde_json::from_str(&format!("\"{text}\"")).unwrap();
            assert_eq!(v, level);
        }
    }

    #[test]
    fn channel_tools_and_compensation_default_to_neutral_and_round_trip() {
        let old: Config = serde_json::from_str(r#"{"resampler_taps": 32, "preferred_output_device": null}"#).unwrap();
        assert_eq!(old.channel_tools, ChannelToolsSetting { swap: ChannelSwapSetting::Off, balance: 0.0, invert_left: false, invert_right: false });
        assert!(!old.volume_compensation.enabled, "opt-in");
        assert_eq!(old.volume_compensation.reference_volume, 1.0);
        let cfg = Config {
            channel_tools: ChannelToolsSetting { swap: ChannelSwapSetting::AfterEq, balance: -0.25, invert_left: true, invert_right: false },
            volume_compensation: VolumeCompensationSetting { enabled: true, reference_volume: 0.8, strength: 0.75 },
            ..Config::default()
        };
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["channel_tools"]["swap"], "after_eq");
        let back: Config = serde_json::from_value(json).unwrap();
        assert_eq!(back.channel_tools, cfg.channel_tools);
        assert_eq!(back.volume_compensation, cfg.volume_compensation);
        // Values in range pass unchanged.
        assert_eq!(cfg.channel_tools.sanitized(), cfg.channel_tools);
        assert_eq!(cfg.volume_compensation.sanitized(), cfg.volume_compensation);
        let swap: ChannelSwapSetting = serde_json::from_str("\"before_eq\"").unwrap();
        assert_eq!(swap, ChannelSwapSetting::BeforeEq);
    }

    #[test]
    fn hand_edited_channel_and_compensation_values_are_brought_into_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let load = |tools: &str, comp: &str| {
            let text = format!(
                r#"{{"resampler_taps": 32, "preferred_output_device": null, "channel_tools": {tools}, "volume_compensation": {comp}}}"#
            );
            std::fs::write(&path, text).unwrap();
            let cfg = Config::load_from(&path);
            assert!(path.exists(), "still a readable file");
            (cfg.channel_tools, cfg.volume_compensation)
        };
        // Missing fields take their defaults.
        let (tools, comp) = load(r#"{"balance": 7}"#, r#"{"enabled": true, "reference_volume": 0, "strength": -3}"#);
        assert_eq!(tools, ChannelToolsSetting { balance: 1.0, ..Default::default() });
        assert_eq!(comp, VolumeCompensationSetting { enabled: true, reference_volume: 0.1, strength: 0.0 });
        // Too large for f32: infinite.
        let (tools, comp) = load(r#"{"balance": -1e300, "invert_right": true}"#, r#"{"reference_volume": 1e300, "strength": 50}"#);
        assert_eq!(tools, ChannelToolsSetting { balance: 0.0, invert_right: true, ..Default::default() });
        assert_eq!(comp, VolumeCompensationSetting { enabled: false, reference_volume: 1.0, strength: 1.0 });
        let nan = VolumeCompensationSetting { enabled: true, reference_volume: f32::NAN, strength: f32::NAN }.sanitized();
        assert_eq!(nan, VolumeCompensationSetting { enabled: true, ..Default::default() });
    }

    #[test]
    fn macos_device_options_default_off_and_round_trip() {
        let old: Config = serde_json::from_str(r#"{"resampler_taps": 32, "preferred_output_device": null}"#).unwrap();
        assert!(!old.match_device_rate && !old.raise_device_bit_depth, "system-wide changes are opt-in");
        assert_eq!(old.resampler_taps, 32, "stored values load unchanged (no migration)");
        let d = Config::default();
        assert!(!d.match_device_rate && !d.raise_device_bit_depth);
        assert_eq!(d.resampler_taps, 256);
        assert_eq!(DeviceSettings::default().resampler_taps, 256);
        let cfg = Config { match_device_rate: true, raise_device_bit_depth: true, ..Config::default() };
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["match_device_rate"], true);
        let back: Config = serde_json::from_value(json).unwrap();
        assert!(back.match_device_rate && back.raise_device_bit_depth);
    }

    #[test]
    fn bypass_system_effects_defaults_off_and_round_trips() {
        let old: Config = serde_json::from_str(r#"{"resampler_taps": 32, "preferred_output_device": null}"#).unwrap();
        assert!(!old.bypass_system_effects, "overriding the user's system effects is opt-in");
        assert!(!Config::default().bypass_system_effects);
        let cfg = Config { bypass_system_effects: true, ..Config::default() };
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["bypass_system_effects"], true);
        let back: Config = serde_json::from_value(json).unwrap();
        assert!(back.bypass_system_effects);
    }

    #[test]
    fn peq_channels_and_auto_eq_defaults_and_round_trip() {
        // Old configs (with a PEQ but without the new fields) load as linked, auto-EQ default.
        let old: Config = serde_json::from_str(
            r#"{"resampler_taps": 32, "preferred_output_device": null,
                "parametric_eq": {"enabled": true, "preamp_db": -3.0, "filters": [{"kind": "peak", "freq_hz": 200.0, "gain_db": 2.0}]}}"#,
        )
        .unwrap();
        assert_eq!(old.parametric_eq.channel_mode, PeqChannelModeSetting::Linked);
        assert_eq!(old.parametric_eq.right, PeqChannelSetting::default());
        assert_eq!(old.parametric_eq.filters.len(), 1);
        assert_eq!(old.auto_eq, AutoEqSetting::default());
        assert!(old.auto_eq.same_source && old.auto_eq.use_shelves);
        assert_eq!(old.auto_eq.max_filters, 10);
        // Partial auto-EQ object.
        let partial: Config = serde_json::from_str(
            r#"{"resampler_taps": 32, "preferred_output_device": null, "auto_eq": {"target_flat": true, "max_filters": 6}}"#,
        )
        .unwrap();
        assert!(partial.auto_eq.target_flat);
        assert_eq!(partial.auto_eq.max_filters, 6);
        assert_eq!(partial.auto_eq.max_gain_db, 12.0);
        // Round trip of everything new.
        let cfg = Config {
            parametric_eq: ParametricEqSetting {
                enabled: true,
                channel_mode: PeqChannelModeSetting::Separate,
                right: PeqChannelSetting {
                    preamp_db: -1.5,
                    filters: vec![PeqFilterSetting { kind: PeqFilterKindSetting::LowShelf, freq_hz: 105.0, gain_db: 3.0, q: 0.7 }],
                },
                ..Default::default()
            },
            auto_eq: AutoEqSetting {
                target_path: Some("/x/target.csv".into()),
                source_path: Some("/x/left.txt".into()),
                source_r_path: Some("/x/right.txt".into()),
                same_source: false,
                treble_boost_limit_db: 1.0,
                ..Default::default()
            },
            ..Config::default()
        };
        let json = serde_json::to_value(&cfg).unwrap();
        assert_eq!(json["parametric_eq"]["channel_mode"], "separate");
        let back: Config = serde_json::from_value(json).unwrap();
        assert_eq!(back.parametric_eq, cfg.parametric_eq);
        assert_eq!(back.auto_eq, cfg.auto_eq);
    }
}
