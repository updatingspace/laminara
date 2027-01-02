//! Drives the real window of the demonstration build from a text file named in
//! `UNIVERSE_SCRIPT`. One command per line; see `checks/`. Not compiled for players.

use std::rc::Rc;
use std::time::Duration;

use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, SharedString};

use super::App;
use crate::Universe as Shown;
use crate::runtime::on_core;
use crate::service::SkinSource;

pub fn running() -> bool {
    std::env::var_os("UNIVERSE_SCRIPT").is_some()
}

pub fn start(app: &Rc<App>) {
    let Some(path) = std::env::var_os("UNIVERSE_SCRIPT") else {
        return;
    };
    let text = std::fs::read_to_string(&path).expect("the script file");
    app.spawn(move |app| async move {
        for line in text.lines().map(str::trim) {
            if !line.is_empty() && !line.starts_with('#') {
                app.act(line).await;
            }
        }
        let _ = slint::quit_event_loop();
    });
}

async fn wait(milliseconds: u64) {
    on_core(async move { tokio::time::sleep(Duration::from_millis(milliseconds)).await }).await;
}

fn key(name: &str) -> SharedString {
    match name {
        "Tab" => Key::Tab.into(),
        "BackTab" => Key::Backtab.into(),
        "Enter" => Key::Return.into(),
        "Space" => Key::Space.into(),
        "Escape" => Key::Escape.into(),
        "Left" => Key::LeftArrow.into(),
        "Right" => Key::RightArrow.into(),
        "Up" => Key::UpArrow.into(),
        "Down" => Key::DownArrow.into(),
        "Home" => Key::Home.into(),
        "End" => Key::End.into(),
        other => other.into(),
    }
}

impl App {
    async fn act(self: &Rc<Self>, line: &str) {
        let window = self.window.window();
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        let numbers: Vec<f32> = rest
            .split_whitespace()
            .filter_map(|part| part.parse().ok())
            .collect();
        let at = |x: f32, y: f32| LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        match (command, numbers.as_slice()) {
            ("wait", [time]) => wait(*time as u64).await,
            ("size", [width, height]) => {
                window.set_size(slint::LogicalSize::new(*width, *height));
                wait(400).await;
            }
            ("move", [x, y]) => window.dispatch_event(WindowEvent::PointerMoved {
                position: at(*x, *y),
            }),
            ("press", [x, y]) => {
                let position = at(*x, *y);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                window.dispatch_event(WindowEvent::PointerPressed { position, button });
            }
            ("release", [x, y]) => {
                let position = at(*x, *y);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                window.dispatch_event(WindowEvent::PointerReleased { position, button });
            }
            ("click", [x, y]) => {
                let position = at(*x, *y);
                window.dispatch_event(WindowEvent::PointerMoved { position });
                window.dispatch_event(WindowEvent::PointerPressed { position, button });
                wait(30).await;
                window.dispatch_event(WindowEvent::PointerReleased { position, button });
                window.dispatch_event(WindowEvent::PointerMoved {
                    position: at(2.0, 2.0),
                });
                wait(60).await;
            }
            ("key", _) => {
                let text = key(rest);
                window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                window.dispatch_event(WindowEvent::KeyReleased { text });
                wait(40).await;
            }
            ("text", _) => {
                for letter in rest.chars() {
                    let text = SharedString::from(letter);
                    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                    window.dispatch_event(WindowEvent::KeyReleased { text });
                }
                wait(40).await;
            }
            ("approve", _) => assert!(self.state.demo.decide(rest.parse().ok()), "no request"),
            ("notice", _) => self.state.demo.show_notice(rest == "on"),
            ("down", _) => self.state.demo.go_down(rest == "on"),
            ("catalogue-down", _) => self.state.demo.catalogue_down(rest == "on"),
            ("revoke-logins", _) => self.state.demo.revoke_logins(),
            ("revoke", _) => {
                if let Some((person, project)) = rest.split_once(' ') {
                    self.state
                        .demo
                        .revoke_project(person.parse().unwrap_or(0), project);
                }
            }
            ("refresh", _) => self.refresh_catalogue().await,
            ("skin", _) => self.import_skin(SkinSource::File(rest.into())).await,
            ("shot", _) => {
                let shot = window.take_snapshot().expect("a snapshot");
                image::save_buffer(
                    rest,
                    shot.as_bytes(),
                    shot.width(),
                    shot.height(),
                    image::ColorType::Rgba8,
                )
                .expect("a writable picture");
            }
            ("state", _) => self.report(rest),
            _ => panic!("unknown command: {line}"),
        }
    }

    /// Prints what the interface shows, for comparison with the expectation.
    fn report(&self, label: &str) {
        use slint::Model;
        let shown = self.window.global::<Shown>();
        let store = self.store();
        let people: Vec<String> = shown
            .get_people()
            .iter()
            .map(|person| person.name.to_string())
            .collect();
        let worlds: Vec<String> = shown
            .get_worlds()
            .iter()
            .map(|world| {
                let online = if world.known {
                    world.online.to_string()
                } else {
                    "—".into()
                };
                format!("{}:{online}", world.name)
            })
            .collect();
        let value = serde_json::json!({
            "label": label,
            "page": format!("{:?}", shown.get_page()),
            "step": format!("{:?}", shown.get_login_step()),
            "login": shown.get_login_notice().as_str(),
            "login_status": shown.get_login_status().as_str(),
            "nick": shown.get_nickname().as_str(),
            "people": people,
            "menu": shown.get_accounts_open(),
            "worlds": worlds,
            "world": shown.get_world().name.as_str(),
            "list": shown.get_worlds_open(),
            "notice": if shown.get_has_notice() { shown.get_notice_title().to_string() } else { String::new() },
            "notice_open": shown.get_notice_open(),
            "photo": shown.get_current_photo(),
            "trouble": shown.get_catalogue_trouble().as_str(),
            "login_required": shown.get_catalogue_login_required(),
            "error": if store.get_error_shown() { store.get_error_message().to_string() } else { String::new() },
            "settings": shown.get_settings_title().as_str(),
            "graphics": shown.get_graphics(),
            "on": shown.get_comfort().iter().chain(shown.get_looks().iter())
                .filter(|row| row.on).map(|row| row.title.to_string()).collect::<Vec<_>>(),
            "ram": shown.get_ram(), "auto": shown.get_ram_auto(),
            "warning": shown.get_ram_warning().as_str(),
            "custom": shown.get_custom().as_str(),
            "changed": shown.get_changed(),
            "choosing_for_play": shown.get_choosing_for_play(),
            "status": shown.get_settings_status().as_str(),
            "stats": shown.get_has_stats(), "hours": shown.get_hours().as_str(),
            "editing": shown.get_editing(), "slim": shown.get_slim(),
            "licensed": shown.get_licensed(),
            "skin": shown.get_skin_status().as_str(),
            "profile": shown.get_profile_status().as_str(),
            "degrees": shown.get_degrees(), "paused": shown.get_paused(),
            "dialog": if shown.get_dialog_open() {
                format!("{} | {}", shown.get_dialog_title(), shown.get_dialog_text())
            } else { String::new() },
        });
        println!("{value}");
    }
}
