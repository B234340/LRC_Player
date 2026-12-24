use super::*;
use eframe::egui::{pos2, vec2, Key, Modifiers, PointerButton, ViewportId};

#[test]
fn start_modes() {
    let mode = |args: &[&str]| SaverMode::from_args(args.iter().map(|s| s.to_string()));
    for a in ["/s", "/S", "-s"] {
        assert_eq!(mode(&[a]), SaverMode::Show);
    }
    assert_eq!(mode(&["/p", "1234"]), SaverMode::Preview);
    assert_eq!(mode(&["/P:1234"]), SaverMode::Preview);
    for args in [&[][..], &["/c"], &["/c:1234"], &["something"]] {
        assert_eq!(mode(args), SaverMode::Configure, "{args:?}: never full screen by accident");
    }
}

struct S {
    ctx: egui::Context,
    app: SaverApp,
    dir: tempfile::TempDir,
}

impl S {
    /// Past the time in which input is ignored.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut app = SaverApp::with_context(&ctx, dir.path().to_owned());
        app.started = Instant::now() - GRACE;
        Self { ctx, app, dir }
    }

    fn frame(&mut self, focused: Option<bool>, events: Vec<Event>) -> bool {
        let mut raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))), events, ..Default::default() };
        raw.viewports.entry(ViewportId::ROOT).or_default().focused = focused;
        let mut on = true;
        let app = &mut self.app;
        let _ = self.ctx.run_ui(raw, |ui| on = app.frame(ui));
        on
    }
}

#[test]
fn ends_when_the_user_is_back() {
    let at = |x, y| Event::PointerMoved(pos2(x, y));
    let key = Event::Key { key: Key::A, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
    let click = Event::PointerButton { pos: pos2(5.0, 5.0), button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE };
    for event in [key.clone(), click, at(300.0, 5.0)] {
        let mut s = S::new();
        assert!(s.frame(None, vec![at(5.0, 5.0)]), "where the pointer already is");
        assert!(s.frame(None, vec![at(9.0, 5.0)]), "a bump");
        assert!(!s.frame(None, vec![event.clone()]), "{event:?}");
    }
    let mut s = S::new();
    assert!(s.frame(Some(false), vec![]), "not focused yet");
    assert!(s.frame(Some(true), vec![]));
    assert!(!s.frame(Some(false), vec![]), "another window came up");

    let mut s = S::new();
    s.app.started = Instant::now();
    assert!(s.frame(None, vec![key, at(500.0, 500.0)]), "just started");
}

/// Without playback it turns black and lets the display go; playback brings it back.
#[test]
fn black_after_a_while_without_playback() {
    let mut s = S::new();
    s.app.awake = KeepAwake::new(false);
    s.app.config.ambient.saver_keeps_display_on = true;
    let minutes = |n: u64| Instant::now().checked_sub(Duration::from_secs(n * 60)).expect("computer just started");
    let drawn = |s: &mut S| {
        let raw = egui::RawInput { screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))), ..Default::default() };
        let app = &mut s.app;
        let out = s.ctx.run_ui(raw, |ui| assert!(app.frame(ui), "it goes on running"));
        let text = out.shapes.iter().any(|c| matches!(c.shape, egui::Shape::Text(_)));
        assert_eq!(text, app.awake.is_on());
        text
    };
    assert!(drawn(&mut s));
    s.app.last_playing = minutes(9);
    assert!(drawn(&mut s));
    s.app.last_playing = minutes(10);
    assert!(!drawn(&mut s));

    let now = NowPlaying { title: "a".into(), speed: 1.0, written_ms: file::unix_ms(), ..Default::default() };
    file::write(s.dir.path(), Some(&now)).unwrap();
    s.app.read_at = None;
    assert!(!drawn(&mut s), "paused");
    file::write(s.dir.path(), Some(&NowPlaying { playing: true, ..now })).unwrap();
    s.app.read_at = None;
    assert!(drawn(&mut s), "plays again");

    std::fs::remove_dir_all(s.dir.path()).unwrap();
    s.app.read_at = None;
    s.app.last_playing = minutes(20);
    s.app.config.ambient.saver_black_after_min = 0;
    assert!(drawn(&mut s), "switched off");
}

#[test]
fn follows_the_player() {
    let mut s = S::new();
    s.frame(None, vec![]);
    assert!(s.app.now.is_none(), "a clock without the player");

    let timeline = LyricsTimeline::parse("[00:01.00]灯りが揺れる\n[00:05.00]次の行\n");
    file::write_lyrics(s.dir.path(), &file::Lyrics { id: 3, timeline: timeline.clone() }).unwrap();
    let now = NowPlaying { title: "曲".into(), playing: true, speed: 1.0, written_ms: file::unix_ms(), lyrics: Some(3), ..Default::default() };
    file::write(s.dir.path(), Some(&now)).unwrap();
    s.app.read_at = None;
    s.frame(None, vec![]);
    assert_eq!(s.app.now.as_ref().map(|n| n.title.as_str()), Some("曲"));
    assert_eq!(s.app.lyrics.as_ref().unwrap().1, Some(timeline));

    // A crashed player.
    file::write(s.dir.path(), Some(&NowPlaying { written_ms: 1, ..now })).unwrap();
    s.app.read_at = None;
    s.frame(None, vec![]);
    assert!(s.app.now.is_none() && s.app.lyrics.is_none());
}

#[test]
#[ignore = "renders PNGs with wgpu; run manually"]
fn saver_screens() {
    let out = PathBuf::from(std::env::var_os("APP_SCREENS_DIR").expect("APP_SCREENS_DIR"));
    let dir = tempfile::tempdir().unwrap();
    let cover = dir.path().join("cover.png");
    image::RgbImage::from_fn(600, 600, |x, y| image::Rgb([(x / 3) as u8, (y / 3) as u8, 150])).save(&cover).unwrap();
    let timeline = LyricsTimeline::parse("[00:01.00]灯りが揺れる\n[00:05.00]静かな窓の向こうで\n[00:09.00]朝を待っている\n");
    file::write_lyrics(dir.path(), &file::Lyrics { id: 3, timeline }).unwrap();
    let now = NowPlaying { title: "窓辺の灯り".into(), artist: "架空の楽団".into(), album: "夜明け前".into(), cover: Some(cover), duration_ms: 200_000, position_ms: 6_000, speed: 1.0, lyrics: Some(3), ..Default::default() };
    // The second track: sides exchanged.
    let now = NowPlaying { track_no: 1, ..now };
    // One display; the primary one to the right of a smaller one.
    for (name, size, area) in [
        ("saver_one", vec2(1920.0, 1080.0), None),
        ("saver_two", vec2(3200.0, 1080.0), Some(Rect::from_min_size(pos2(1280.0, 0.0), vec2(1920.0, 1080.0)))),
    ] {
        for (kind, now) in [("track", Some(&now)), ("clock", None)] {
            file::write(dir.path(), now).unwrap();
            if now.is_some() {
                let timeline = LyricsTimeline::parse("[00:01.00]灯りが揺れる\n[00:05.00]静かな窓の向こうで\n[00:09.00]朝を待っている\n");
                file::write_lyrics(dir.path(), &file::Lyrics { id: 3, timeline }).unwrap();
            }
            let mut app: Option<SaverApp> = None;
            let data = dir.path().to_owned();
            let mut h = egui_kittest::Harness::builder().with_size(size).wgpu().build_ui(move |ui| {
                let app = app.get_or_insert_with(|| {
                    fonts::install_definitions(ui.ctx(), fonts::build_for_app().0);
                    let mut app = SaverApp::with_context(ui.ctx(), data.clone());
                    app.area = area;
                    app
                });
                app.frame(ui);
            });
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(50));
                h.step();
            }
            h.render().unwrap().save(out.join(format!("{name}_{kind}.png"))).unwrap();
        }
    }
}

/// The player's settings are used, a file that cannot be parsed stays where it is.
#[test]
fn reads_the_settings_without_touching_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.json");
    let mut config = Config::default();
    config.ambient.show_clock = false;
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    assert!(!SaverApp::with_context(&egui::Context::default(), dir.path().to_owned()).config.ambient.show_clock);
    std::fs::write(&path, "{ half").unwrap();
    assert!(SaverApp::with_context(&egui::Context::default(), dir.path().to_owned()).config.ambient.show_clock);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ half");
}

/// macOS starts no screen saver while something keeps the display on.
#[test]
fn a_picture_in_the_settings_does_not_keep_the_display_on() {
    let mut s = S::new();
    s.app.config.ambient.saver_keeps_display_on = true;
    s.app.set_running(false);
    assert!(s.frame(None, vec![]) && !s.app.awake.is_on());
    s.app.set_running(true);
    assert!(s.frame(None, vec![]) && s.app.awake.is_on());
    s.app.set_running(false);
    assert!(!s.app.awake.is_on(), "at once, without another frame");
}
