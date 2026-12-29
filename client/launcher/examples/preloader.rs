//! Pictures of the start window for a comparison with the approved sketch.
//! usage: cargo run --example preloader -- <folder>

use std::path::{Path, PathBuf};

use laminara::loader::{dress, lines, picture};
use laminara::preload::{Part, Stage, Trouble};
use laminara::universe::dusk::{RHYTHM, Scene};
use laminara::{Loader, LoaderWindow};
use laminara_core::update::UpdateTrouble;
use slint::ComponentHandle;

const MB: u64 = 1 << 20;

fn main() {
    let out = PathBuf::from(std::env::args().nth(1).expect("a folder for the pictures"));
    std::fs::create_dir_all(&out).unwrap();
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .unwrap();
    let window = LoaderWindow::new().unwrap();
    window.show().unwrap();
    // The window gets its size once the event loop is running.
    slint::Timer::single_shot(std::time::Duration::from_millis(200), move || {
        draw(&window, &out);
        slint::quit_event_loop().unwrap();
    });
    slint::run_event_loop().unwrap();
}

fn draw(window: &LoaderWindow, out: &Path) {
    let scene = Scene::new();
    let save = |name: &str, seconds: f64| {
        picture(&window.global::<Loader>(), &scene, Some(seconds), true);
        let shot = window.window().take_snapshot().unwrap();
        image::save_buffer(
            out.join(name),
            shot.as_bytes(),
            shot.width(),
            shot.height(),
            image::ColorType::Rgba8,
        )
        .unwrap();
    };
    let app = Stage::Loading {
        done: 248 * MB / 10,
        total: Some(60 * MB),
        file: None,
    };
    let media = Stage::Loading {
        done: 9 * MB,
        total: Some(24 * MB),
        file: Some((3, 8)),
    };
    let speed = Some(4.0 * MB as f64);
    dress(window, Part::App, &lines(Part::App, &app, speed), None);
    save("launcher.png", 0.0);
    dress(
        window,
        Part::Media,
        &lines(Part::Media, &media, speed),
        None,
    );
    save("media.png", 1.9);
    dress(
        window,
        Part::App,
        &lines(Part::App, &Stage::Checking, None),
        None,
    );
    save("checking.png", 0.8);
    for (name, trouble) in [
        ("offline.png", UpdateTrouble::Unreachable(String::new())),
        ("damaged.png", UpdateTrouble::Damaged),
    ] {
        let failed = Trouble::App(trouble);
        dress(
            &window,
            Part::App,
            &lines(Part::App, &app, None),
            Some(&failed),
        );
        save(name, 1.0);
    }
    // One round of the mark. The download in it is an example, not a measure.
    let frames = 57;
    for frame in 0..frames {
        let share = f64::from(frame) / f64::from(frames);
        let stage = Stage::Loading {
            done: ((0.3 + 0.3 * share) * 60.0 * MB as f64) as u64,
            total: Some(60 * MB),
            file: None,
        };
        dress(window, Part::App, &lines(Part::App, &stage, speed), None);
        save(&format!("frame-{frame:02}.png"), share * RHYTHM);
    }
}
