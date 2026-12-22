//! Loudness-matched A/B comparison of two EQ settings, optionally blind.
//!
//! | method | effect |
//! |---|---|
//! | [`GuiApp::start_eq_compare`] | preset, the current EQ or EQ off, for A and for B |
//! | [`GuiApp::play_eq_compare`] | listen to A / B |
//! | [`GuiApp::vote_eq_compare`], [`GuiApp::reveal_eq_compare`] | blind rounds and their outcome |
//! | [`GuiApp::end_eq_compare`], [`GuiApp::adopt_eq_compare`] | back to the EQ from before / keep one |
//! | [`GuiApp::eq_compare_status`], [`GuiApp::eq_compare_audible`] | for drawing |
//!
//! Only the engine gets the candidates. `GuiApp::{eq, peq}`, the config and the presets keep
//! the user's EQ, so whatever is saved meanwhile (or left after a crash) is right; everything
//! that would change them asks [`GuiApp::refuse_during_eq_compare`] first.
//!
//! Blind: each round assigns the candidates to A and B at random. Until the user asks for the
//! outcome, nothing the UI gets tells which is which: [`EqCompareStatus::candidates`],
//! [`GuiApp::signal_path`] and [`GuiApp::spectrum_tap`] are `None`.

use lrc_player_application::dto::{volume_to_linear, EqSetup};
use lrc_player_application::infrastructure::audio::engine::{
    eq_loudness_at_volume, match_eq_loudness, EqSettings, LowVolumeBoost, LowVolumeCompensation, ParametricEq,
};
use lrc_player_application::usecases::eq_presets::EqPresetError;

use super::eq_presets::engine_eqs;
use super::GuiApp;
use crate::presentation::ui::actions::{
    EqCompareCandidate, EqCompareResults, EqCompareSlot, EqCompareSource, EqCompareStatus, EqCompareVote,
};

struct Candidate {
    source: EqCompareSource,
    /// Name of a preset.
    name: Option<String>,
    eq: EqSettings,
    peq: ParametricEq,
    trim_db: f32,
}

pub(crate) struct EqCompare {
    /// In the order chosen by the user.
    candidates: [Candidate; 2],
    playing: EqCompareSlot,
    /// A is the second candidate (blind rounds only).
    swapped: bool,
    /// A blind round is running.
    blind: bool,
    /// Answers so far, per candidate; shown once `blind` is over.
    results: EqCompareResults,
    /// What the trims are for.
    matched_for: MatchedFor,
}

/// What the loudness of a candidate depends on besides its EQs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct MatchedFor {
    rate: u32,
    auto_headroom: bool,
    /// The low-volume compensation: the same for both sides, but it changes how much their
    /// bass and treble count.
    boost: Option<LowVolumeBoost>,
}

impl EqCompare {
    /// Index of the candidate behind `slot`.
    fn index(&self, slot: EqCompareSlot) -> usize {
        usize::from((slot == EqCompareSlot::B) != self.swapped)
    }

    fn audible(&self) -> &Candidate {
        &self.candidates[self.index(self.playing)]
    }

    /// `volume` (linear) is where `low_volume` has the boost of `matched_for`.
    fn match_loudness(&mut self, matched_for: MatchedFor, low_volume: &LowVolumeCompensation, volume: f32) {
        let MatchedFor { rate, auto_headroom, .. } = matched_for;
        let [a, b] = &mut self.candidates;
        let loudness = |c: &Candidate| eq_loudness_at_volume(&c.eq, &c.peq, auto_headroom, rate, low_volume, volume);
        (a.trim_db, b.trim_db) = match_eq_loudness(loudness(a), loudness(b));
        self.matched_for = matched_for;
    }

    fn next_round(&mut self) {
        self.swapped = rand::random();
        self.playing = EqCompareSlot::A;
    }
}

impl GuiApp {
    // ---- for drawing ----

    /// The running comparison, without what a blind round must not reveal.
    pub fn eq_compare_status(&self) -> Option<EqCompareStatus> {
        let c = self.eq_compare.as_ref()?;
        let candidates = c.candidates.each_ref().map(|c| EqCompareCandidate {
            source: c.source.clone(),
            name: c.name.clone(),
            trim_db: c.trim_db,
        });
        Some(EqCompareStatus {
            playing: c.playing,
            candidates: (!c.blind).then_some(candidates),
            rounds: c.results.rounds(),
            results: (!c.blind && c.results.rounds() > 0).then_some(c.results),
        })
    }

    /// The EQ that is heard during an open comparison, for the response graph; `None` without
    /// one and during a blind round.
    pub fn eq_compare_audible(&self) -> Option<(&EqSettings, &ParametricEq)> {
        let c = self.eq_compare.as_ref().filter(|c| !c.blind)?.audible();
        Some((&c.eq, &c.peq))
    }

    /// A blind round is running.
    pub(crate) fn eq_compare_blind(&self) -> bool {
        self.eq_compare.as_ref().is_some_and(|c| c.blind)
    }

    /// For everything that changes the EQ or the presets: true (with a toast) while a
    /// comparison runs.
    pub(crate) fn refuse_during_eq_compare(&mut self) -> bool {
        let running = self.eq_compare.is_some();
        if running {
            self.toast_warning(self.tr().t("toast.eq_compare_locked").to_owned());
        }
        running
    }

    // ---- the session ----

    fn eq_candidate(&self, source: EqCompareSource) -> Result<(Candidate, EqSetup), EqPresetError> {
        let live = self.live_eq();
        let (name, setup) = match &source {
            EqCompareSource::Current => (None, live),
            EqCompareSource::Off => (None, live.switched_off()),
            EqCompareSource::Preset(id) => {
                let preset = self.eq_presets.library.preset(id).ok_or(EqPresetError::NotFound)?;
                (Some(preset.name.clone()), preset.setup.clone())
            }
        };
        let (eq, peq) = engine_eqs(&setup);
        Ok((Candidate { source, name, eq, peq, trim_db: 0.0 }, setup))
    }

    /// Starts comparing `a` with `b` (instead of the pair compared so far, if any). Playback
    /// starts with A.
    pub fn start_eq_compare(&mut self, a: EqCompareSource, b: EqCompareSource, blind: bool) {
        let tr = self.tr();
        if self.auto_eq_running() {
            // Its result would have to replace the EQ in the middle of the comparison.
            self.toast_warning(tr.t("toast.eq_compare_busy").to_owned());
            return;
        }
        let ((a, setup_a), (b, setup_b)) = match (self.eq_candidate(a), self.eq_candidate(b)) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(err), _) | (_, Err(err)) => return self.toast_eq_preset_error(err),
        };
        if setup_a.same_as(&setup_b) || (setup_a.is_off() && setup_b.is_off()) {
            self.toast_warning(tr.t("toast.eq_compare_same").to_owned());
            return;
        }
        let mut session = EqCompare {
            candidates: [a, b],
            playing: EqCompareSlot::A,
            swapped: false,
            blind,
            results: Default::default(),
            matched_for: Default::default(),
        };
        let (low_volume, volume) = self.low_volume_and_volume();
        let matched_for = MatchedFor { rate: self.graph_sample_rate(), auto_headroom: self.config.auto_headroom, boost: low_volume.boost(volume) };
        session.match_loudness(matched_for, &low_volume, volume);
        if blind {
            session.next_round();
            // Whatever the strip shows from before would stand still otherwise.
            self.spectrum.reset();
        }
        self.eq_compare = Some(session);
        self.send_eq_candidate();
    }

    fn send_eq_candidate(&self) {
        if let (Some(engine), Some(session)) = (&self.engine, &self.eq_compare) {
            let c = session.audible();
            engine.set_eq_chain_and_headroom(c.eq, c.peq.clone(), c.trim_db, session.matched_for.auto_headroom);
        }
    }

    /// The low-volume compensation and the (linear) volume it works at, muted or not.
    fn low_volume_and_volume(&self) -> (LowVolumeCompensation, f32) {
        (super::sound_tools::low_volume_from_config(&self.config), volume_to_linear(self.volume))
    }

    /// Follows a change of the device's sample rate, of the auto headroom setting or of the
    /// low-volume compensation (in its 1 dB steps, not with every volume change): they change
    /// how loud the candidates are.
    pub(crate) fn rematch_eq_compare(&mut self) {
        let (low_volume, volume) = self.low_volume_and_volume();
        let Some(session) = &mut self.eq_compare else { return };
        // While no device is open the last rate stays.
        let device = self.engine_snapshot.as_ref().and_then(|s| s.device.as_ref());
        let rate = device.map(|d| d.sample_rate).filter(|r| *r >= 8_000).unwrap_or(session.matched_for.rate);
        let matched_for = MatchedFor { rate, auto_headroom: self.config.auto_headroom, boost: low_volume.boost(volume) };
        if session.matched_for != matched_for {
            session.match_loudness(matched_for, &low_volume, volume);
            self.send_eq_candidate();
        }
    }

    pub fn play_eq_compare(&mut self, slot: EqCompareSlot) {
        let Some(session) = self.eq_compare.as_mut().filter(|c| c.playing != slot) else { return };
        session.playing = slot;
        self.send_eq_candidate();
    }

    /// Answers the blind round and starts the next one.
    pub fn vote_eq_compare(&mut self, vote: EqCompareVote) {
        let Some(session) = self.eq_compare.as_mut().filter(|c| c.blind) else { return };
        match vote {
            EqCompareVote::Prefer(slot) => session.results.votes[session.index(slot)] += 1,
            EqCompareVote::NoDifference => session.results.ties += 1,
        }
        session.next_round();
        self.send_eq_candidate();
    }

    /// Ends the blind rounds: A and B are the candidates in the order they were chosen from now
    /// on. What is heard stays.
    pub fn reveal_eq_compare(&mut self) {
        let Some(session) = self.eq_compare.as_mut().filter(|c| c.blind) else { return };
        session.playing = [EqCompareSlot::A, EqCompareSlot::B][session.index(session.playing)];
        session.swapped = false;
        session.blind = false;
    }

    /// Back to the EQ from before the comparison.
    pub fn end_eq_compare(&mut self) {
        self.stop_eq_compare("toast.eq_compare_ended");
    }

    /// Ends a running comparison, restores the EQ and says so with `toast`.
    pub(crate) fn stop_eq_compare(&mut self, toast: &'static str) {
        if self.eq_compare.take().is_none() {
            return;
        }
        if let Some(engine) = &self.engine {
            engine.set_eq_chain(self.eq, self.peq.clone(), 0.0);
        }
        self.toast_info(self.tr().t(toast).to_owned());
    }

    /// Ends the comparison and makes the candidate behind `slot` the EQ in use. A preset
    /// becomes the active one; "EQ off" switches both EQs off like the user would.
    pub fn adopt_eq_compare(&mut self, slot: EqCompareSlot) {
        let Some(session) = self.eq_compare.take() else { return };
        let tr = self.tr();
        let index = session.index(slot);
        let [a, b] = session.candidates;
        let chosen = if index == 0 { a } else { b };
        let (setup, name) = match &chosen.source {
            EqCompareSource::Current => (self.live_eq(), tr.t("eq_compare.current").to_owned()),
            EqCompareSource::Off => (self.live_eq().switched_off(), tr.t("eq_compare.off").to_owned()),
            EqCompareSource::Preset(id) => {
                // (cannot be gone: presets are locked during a comparison)
                let setup = self.eq_presets.library.apply(id).unwrap_or_else(|_| self.live_eq());
                (setup, chosen.name.unwrap_or_default())
            }
        };
        if chosen.source == EqCompareSource::Current {
            if let Some(engine) = &self.engine {
                engine.set_eq_chain(self.eq, self.peq.clone(), 0.0);
            }
        } else {
            self.replace_eq(&setup);
        }
        self.save_eq_presets(Some(tr.f("toast.eq_compare_adopted", &[&name])));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presentation::app::tests::test_app;
    use crate::presentation::ui::UiAction;
    use eframe::egui;
    use lrc_player_application::dto::DeviceEqAssignment;
    use lrc_player_application::infrastructure::audio::engine::{
        AudioEngine, DeviceInfo, EngineConfig, EngineEvent, EngineSnapshot, EngineState, FilterKind, OutputMode,
        PeqChannelMode, PeqFilter, PeqSide, SignalPath,
    };
    use std::path::Path;
    use std::time::{Duration, Instant};
    use EqCompareSlot::{A, B};
    use EqCompareSource::{Current, Off, Preset};

    fn peq(gain_db: f32) -> ParametricEq {
        ParametricEq {
            enabled: true,
            filters: vec![PeqFilter { kind: FilterKind::Peak, freq_hz: 1000.0, gain_db, q: 1.0 }],
            ..Default::default()
        }
    }

    /// App with an unsaved EQ in use (+3 dB, graphic EQ on) and the presets "Cut" and "Boost";
    /// returns their ids.
    fn app_with_presets(ctx: &egui::Context, dir: &Path) -> (GuiApp, String, String) {
        let mut app = test_app(ctx, dir, false);
        app.set_parametric_eq(peq(-9.0));
        app.save_eq_preset("Cut");
        app.set_parametric_eq(peq(9.0));
        app.save_eq_preset("Boost");
        app.set_parametric_eq(peq(3.0));
        let mut eq = EqSettings { enabled: true, ..Default::default() };
        eq.bands_db[8] = 2.0;
        app.set_eq(eq);
        let [cut, boost] = [0, 1].map(|i| app.eq_preset_library().presets[i].id.clone());
        (app, cut, boost)
    }

    fn device(name: &str, sample_rate: u32) -> DeviceInfo {
        DeviceInfo { name: name.into(), sample_rate, channels: 2, ..Default::default() }
    }

    /// What `poll_engine` would find while `path` plays on `device`.
    fn playing_on(device: DeviceInfo, signal: Option<SignalPath>) -> EngineSnapshot {
        EngineSnapshot {
            state: EngineState::Playing,
            path: None,
            position_ms: 0,
            duration_ms: None,
            device: Some(device),
            underruns: 0,
            volume: 1.0,
            muted: false,
            signal,
        }
    }

    /// Signal path with the PEQ (and its headroom) on, or untouched.
    fn eq_signal(on: bool) -> SignalPath {
        SignalPath {
            codec: "flac".into(),
            source_rate: 48_000,
            source_bits: Some(16),
            source_channels: 2,
            resampled: false,
            resampler: None,
            channels_mapped: false,
            output: device("DAC", 48_000),
            eq: false,
            parametric_eq: on,
            crossfeed: None,
            low_volume: None,
            channel_tools: None,
            normalization_db: 0.0,
            normalization_source: Default::default(),
            headroom_db: if on { -9.0 } else { 0.0 },
            volume: 1.0,
            volume_active: false,
            limiter_engaged: false,
            bit_perfect: !on,
        }
    }

    fn trims(app: &GuiApp) -> [f32; 2] {
        app.eq_compare_status().unwrap().candidates.unwrap().map(|c| c.trim_db)
    }

    fn last_toast(app: &GuiApp) -> String {
        app.ui.last_toast.as_ref().map(|t| t.0.clone()).unwrap_or_default()
    }

    /// Every way to change the EQ or the presets is refused; what would be saved is the user's.
    #[test]
    fn nothing_of_the_user_changes_during_a_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (mut app, cut, boost) = app_with_presets(&ctx, dir.path());
        app.auto_eq.undo = Some(peq(1.0));
        app.set_auto_eq_target_flat(true);
        app.dispatch(&ctx, UiAction::StartEqCompare { a: Preset(cut.clone()), b: Current, blind: false });
        let before = (app.eq, app.peq.clone(), serde_json::to_value(&app.config).unwrap(), app.eq_preset_library().clone(), app.build_state_dto().eq);
        let actions = [
            UiAction::SetEq(EqSettings::default()),
            UiAction::SetParametricEq(ParametricEq::default()),
            UiAction::ImportAutoEqText("Preamp: -1 dB\nFilter 1: ON PK Fc 100 Hz Gain 1 dB Q 1\n".into()),
            UiAction::ImportAutoEqFile,
            UiAction::SetPeqChannelMode(PeqChannelMode::Separate),
            UiAction::RunAutoEq,
            UiAction::UndoAutoEq,
            UiAction::SaveEqPreset("New".into()),
            UiAction::OverwriteEqPreset,
            UiAction::RenameEqPreset { id: cut.clone(), name: "Other".into() },
            UiAction::DuplicateEqPreset(cut.clone()),
            UiAction::DeleteEqPreset(cut.clone()),
            UiAction::ApplyEqPreset(cut.clone()),
            UiAction::RevertEqPreset,
            UiAction::SetDeviceEq { device: "DAC".into(), assignment: DeviceEqAssignment::Off },
        ];
        for action in actions {
            app.ui.last_toast = None;
            app.dispatch(&ctx, action.clone());
            assert!(last_toast(&app).contains("比較中"), "{action:?}: {}", last_toast(&app));
        }
        app.apply_auto_eq(Vec::new());
        app.dispatch(&ctx, UiAction::PlayEqCompare(B));
        app.dispatch(&ctx, UiAction::PlayEqCompare(A));
        let after = (app.eq, app.peq.clone(), serde_json::to_value(&app.config).unwrap(), app.eq_preset_library().clone(), app.build_state_dto().eq);
        assert_eq!(after, before);
        assert!(app.ui.autoeq_picker.is_none() && !app.auto_eq_running() && app.auto_eq.undo.is_some());
        assert_eq!(app.eq_compare_audible().unwrap().1.filters[0].gain_db, -9.0);

        app.dispatch(&ctx, UiAction::EndEqCompare);
        assert!(app.eq_compare_status().is_none());
        assert_eq!((app.eq, &app.peq), (before.0, &before.1));
        app.dispatch(&ctx, UiAction::UndoAutoEq);
        assert_eq!(app.peq, peq(1.0), "available again");

        // Adopting a preset takes all of it and makes it the active one.
        app.dispatch(&ctx, UiAction::StartEqCompare { a: Current, b: Preset(cut.clone()), blind: false });
        app.dispatch(&ctx, UiAction::AdoptEqCompare(B));
        assert!(app.eq_compare.is_none() && last_toast(&app).contains("「Cut」"), "{}", last_toast(&app));
        assert_eq!((app.peq.clone(), app.eq.enabled), (peq(-9.0), false));
        assert_eq!(app.eq_preset_library().active_id(), Some(cut.as_str()));
        assert!(!app.eq_preset_edited());
        // "Off" keeps the values; "current" changes nothing.
        app.dispatch(&ctx, UiAction::StartEqCompare { a: Off, b: Current, blind: false });
        app.dispatch(&ctx, UiAction::AdoptEqCompare(B));
        assert_eq!(app.peq, peq(-9.0));
        app.dispatch(&ctx, UiAction::StartEqCompare { a: Off, b: Preset(boost), blind: false });
        app.dispatch(&ctx, UiAction::AdoptEqCompare(A));
        assert_eq!(app.peq, ParametricEq { enabled: false, ..peq(-9.0) });
    }

    #[test]
    fn pairs_that_cannot_be_compared_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (mut app, cut, _) = app_with_presets(&ctx, dir.path());
        for (a, b, toast) in [
            (Current, Current, "同じ設定"),
            (Preset(cut.clone()), Preset(cut.clone()), "同じ設定"),
            (Current, Preset("gone".into()), "見つかりません"),
        ] {
            app.start_eq_compare(a, b, false);
            assert!(app.eq_compare.is_none() && last_toast(&app).contains(toast), "{}", last_toast(&app));
        }
        let (_tx, rx) = crossbeam_channel::bounded(1);
        app.auto_eq.job = Some(rx);
        app.start_eq_compare(Current, Off, false);
        assert!(app.eq_compare.is_none() && last_toast(&app).contains("自動作成"), "{}", last_toast(&app));
        app.auto_eq.job = None;
        // Both off, with different values: nothing to hear.
        app.apply_eq_preset(&cut);
        app.set_parametric_eq(ParametricEq { enabled: false, ..peq(-9.0) });
        app.start_eq_compare(Current, Off, false);
        assert!(app.eq_compare.is_none());
    }

    /// Blind rounds: the votes count for the right candidate whatever the assignment, and
    /// nothing the UI reads tells the candidates apart before the outcome is asked for.
    #[test]
    fn blind_rounds_hide_the_assignment_and_count_per_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (mut app, cut, boost) = app_with_presets(&ctx, dir.path());
        let signal = eq_signal(true);
        app.engine_snapshot = Some(playing_on(device("DAC", 48_000), Some(signal)));
        assert!(app.signal_path().is_some());
        app.start_eq_compare(Preset(cut), Preset(boost), true);

        let mut seen = [false; 2];
        let mut status = app.eq_compare_status().unwrap();
        for round in 0..64 {
            assert!(status.blind() && status.results.is_none());
            assert_eq!((status.playing, status.rounds), (A, round));
            assert!(app.signal_path().is_none() && app.spectrum_tap().is_none() && app.eq_compare_audible().is_none());
            let session = app.eq_compare.as_ref().unwrap();
            seen[usize::from(session.swapped)] = true;
            // The listener always prefers "Boost", wherever it is.
            let heard = |slot| session.candidates[session.index(slot)].peq.filters[0].gain_db;
            assert_eq!(heard(A), -heard(B));
            let boost_at = if heard(A) > 0.0 { A } else { B };
            app.dispatch(&ctx, UiAction::PlayEqCompare(B));
            assert_eq!(app.eq_compare_status().unwrap(), EqCompareStatus { playing: B, ..status });
            let vote = if round % 8 == 7 { EqCompareVote::NoDifference } else { EqCompareVote::Prefer(boost_at) };
            app.dispatch(&ctx, UiAction::VoteEqCompare(vote));
            status = app.eq_compare_status().unwrap();
        }
        assert_eq!(seen, [true; 2], "both assignments occur in 64 rounds");

        app.play_eq_compare(B);
        let audible = app.eq_compare.as_ref().unwrap().audible().peq.clone();
        app.dispatch(&ctx, UiAction::RevealEqCompare);
        let status = app.eq_compare_status().unwrap();
        assert_eq!(status.results, Some(EqCompareResults { votes: [0, 56], ties: 8 }));
        let names = status.candidates.unwrap().map(|c| c.name.unwrap());
        assert_eq!(names, ["Cut", "Boost"], "in the chosen order, like the votes");
        assert_eq!(app.eq_compare_audible().unwrap().1, &audible, "revealing changes nothing audible");
        assert!(app.signal_path().is_some());
        // The rounds are over.
        app.dispatch(&ctx, UiAction::VoteEqCompare(EqCompareVote::Prefer(A)));
        assert_eq!(app.eq_compare_status().unwrap().results.unwrap().rounds(), 64);
    }

    /// Another device ends the comparison before its own EQ applies; the same one reopened at
    /// another rate does not, but the loudness is matched anew.
    #[test]
    fn device_changes_during_a_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (mut app, cut, boost) = app_with_presets(&ctx, dir.path());
        let changed = |device| EngineEvent::DeviceChanged { device };
        app.handle_engine_event(changed(Some(device("DAC", 48_000))));
        app.set_device_eq("Speakers", DeviceEqAssignment::Preset(cut.clone()));
        let user = app.live_eq();
        app.start_eq_compare(Current, Preset(boost), false);
        let at_48k = trims(&app);

        app.handle_engine_event(changed(None));
        app.handle_engine_event(changed(Some(device("DAC", 8_000))));
        app.engine_snapshot = Some(playing_on(device("DAC", 8_000), None));
        app.rematch_eq_compare();
        let auto = trims(&app);
        assert_ne!(auto, at_48k, "matched for 8 kHz");
        app.set_auto_headroom(false);
        assert_ne!(trims(&app), auto, "matched without auto headroom");

        app.play_eq_compare(B);
        app.handle_engine_event(changed(Some(device("Speakers", 48_000))));
        assert!(app.eq_compare.is_none());
        assert_eq!(app.peq, peq(-9.0), "the EQ of the new device");
        app.handle_engine_event(changed(Some(device("DAC", 48_000))));
        assert_eq!(app.live_eq(), user, "the user's EQ was remembered, not the candidate");
    }

    /// The low-volume compensation makes bass count more, so the trims follow it; nothing else
    /// about the volume matters, and none of these settings is restored at the end.
    #[test]
    fn the_loudness_match_follows_the_low_volume_compensation() {
        use lrc_player_application::config::{ChannelToolsSetting, VolumeCompensationSetting};
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (mut app, ..) = app_with_presets(&ctx, dir.path());
        let mut bass = peq(9.0);
        bass.filters[0].freq_hz = 60.0;
        app.set_parametric_eq(bass);
        app.set_volume(1.0);
        app.start_eq_compare(Current, Off, false);
        let flat = trims(&app);
        app.set_volume(0.3);
        app.rematch_eq_compare();
        assert_eq!(trims(&app), flat, "off: the volume does not matter");

        let on = VolumeCompensationSetting { enabled: true, strength: 1.0, ..Default::default() };
        app.set_volume_compensation(on);
        let low = trims(&app);
        assert!((low[1] - low[0]) - (flat[1] - flat[0]) > 0.1, "the bass boost counts more, so EQ off is lowered less: {flat:?} {low:?}");
        app.set_muted(true);
        app.rematch_eq_compare();
        assert_eq!(trims(&app), low, "mute is not a volume");
        app.set_volume(1.0);
        app.rematch_eq_compare();
        assert_eq!(trims(&app), flat, "nothing is boosted at the reference");

        let tools = ChannelToolsSetting { invert_left: true, ..Default::default() };
        app.set_channel_tools(tools);
        app.end_eq_compare();
        assert_eq!((app.config.channel_tools, app.config.volume_compensation), (tools, on));
    }

    fn write_silence(path: &Path) {
        let data = vec![0u8; 48_000 * 4 * 10];
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        std::fs::write(path, out).unwrap();
    }

    /// The engine plays the candidates with their trims, and the user's EQ without one at the
    /// end.
    #[test]
    fn the_engine_follows_the_comparison() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (mut app, cut, _) = app_with_presets(&ctx, dir.path());
        app.engine = Some(
            AudioEngine::new(EngineConfig {
                output: OutputMode::Manual { sample_rate: 48_000, channels: 2 },
                ..Default::default()
            })
            .unwrap(),
        );
        let wav = dir.path().join("a.wav");
        write_silence(&wav);
        app.engine.as_ref().unwrap().load(wav, 0, true);
        // Waits for the signal path to show these EQs and this attenuation.
        let expect = |app: &GuiApp, eq: bool, peq: bool, headroom_db: f32| {
            let engine = app.engine.as_ref().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                engine.render_manual(&mut [0.0; 480]);
                let signal = engine.snapshot().signal;
                if signal.as_ref().is_some_and(|s| {
                    s.eq == eq && s.parametric_eq == peq && (s.headroom_db - headroom_db).abs() < 0.01 && !s.bit_perfect
                }) {
                    return;
                }
                assert!(Instant::now() < deadline, "want {eq} {peq} {headroom_db}, got {signal:?}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        app.start_eq_compare(Off, Preset(cut), false);
        let [off, cut] = trims(&app);
        assert!(off < -1.0 && cut == 0.0, "the EQ that only cuts is the quieter one: {off} {cut}");
        expect(&app, false, false, off);
        app.play_eq_compare(B);
        expect(&app, false, true, 0.0);
        app.play_eq_compare(A);
        expect(&app, false, false, off);
        app.end_eq_compare();
        let headroom = |app: &GuiApp| {
            -lrc_player_application::infrastructure::audio::engine::combined_response_db(&app.eq, &app.peq, PeqSide::Left, 48_000, &[1000.0])[0]
        };
        expect(&app, true, true, headroom(&app));
        // Auto headroom switched off while comparing: with the candidate's new trim at once,
        // and still off afterwards.
        app.start_eq_compare(Current, Off, false);
        app.set_auto_headroom(false);
        expect(&app, true, true, trims(&app)[0]);
        app.end_eq_compare();
        expect(&app, true, true, 0.0);
    }

    /// Every pixel is the same whichever side is A: popover, transport, signal popover and
    /// Settings are drawn for both assignments of a blind round and compared.
    #[test]
    fn a_blind_round_looks_the_same_for_both_assignments() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let (mut app, cut, _) = app_with_presets(&ctx, dir.path());
        app.active_output_device = Some("DAC".into());
        app.switch_eq_for_device();
        app.dispatch(&ctx, UiAction::StartEqCompare { a: Preset(cut), b: Off, blind: true });
        let mut time = 0.0;
        let mut draw = |app: &mut GuiApp, swapped: bool, playing| {
            let session = app.eq_compare.as_mut().unwrap();
            (session.swapped, session.playing) = (swapped, playing);
            // What the engine would report for the side that is heard.
            let on = session.index(playing) == 0;
            let signal = eq_signal(on);
            app.engine_snapshot = Some(playing_on(device("DAC", 48_000), Some(signal)));
            app.ui.toasts = Default::default();
            let mut shapes = String::new();
            for _ in 0..6 {
                time += 1.0;
                let screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 3000.0)));
                let out = ctx.run_ui(egui::RawInput { screen_rect, time: Some(time), ..Default::default() }, |ui| app.draw_shell(ui));
                shapes = format!("{:?}", out.shapes);
            }
            shapes
        };
        for (eq_open, page) in [(true, crate::presentation::ui::Page::Library), (false, crate::presentation::ui::Page::Settings)] {
            app.navigate(page);
            app.ui.eq_open = eq_open;
            app.ui.signal_open = !eq_open;
            let mut looks = Vec::new();
            for playing in [A, B] {
                let look = draw(&mut app, false, playing);
                assert!(look == draw(&mut app, true, playing), "{page:?} {playing:?} differs");
                looks.push(look);
            }
            assert_eq!(looks[0] == looks[1], !eq_open, "the popover shows whether A or B is heard");
        }
        // The check can fail: an open comparison does show which is which.
        app.dispatch(&ctx, UiAction::RevealEqCompare);
        app.navigate(crate::presentation::ui::Page::Library);
        app.ui.eq_open = true;
        app.ui.signal_open = false;
        assert!(draw(&mut app, false, A) != draw(&mut app, true, A));
    }
}
