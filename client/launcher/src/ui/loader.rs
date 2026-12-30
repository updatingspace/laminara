//! The compact start window. It shows how the check goes and is the only place
//! that opens the main window, with the [`Ready`] it gets from the check.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use laminara_core::album::AlbumTrouble;
use laminara_core::update::UpdateTrouble;
use slint::{ComponentHandle, Image};

use super::RateMeter;
use crate::preload::{self, Outcome, Part, Ready, Stage, Stop, Trouble, VERSION};
use crate::runtime::on_core;
use crate::setup::AppState;
use crate::universe::{dusk, reduced};
use crate::{Loader as Shown, LoaderWindow, format};

/// A check that ends sooner shows no window at all.
const PATIENCE: Duration = Duration::from_millis(300);
const FRAME: Duration = Duration::from_millis(40);
const SCENE_EVERY: f64 = 0.05;

thread_local! {
    static LOADER: RefCell<Option<Rc<Loader>>> = const { RefCell::new(None) };
}

/// Everything the window says about one part.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lines {
    pub title: String,
    pub left: String,
    pub right: String,
    pub percent: Option<u8>,
    /// The share of the bar, or `None` for a running bar.
    pub fraction: Option<f32>,
}

fn megabytes(bytes: u64) -> String {
    let tenths = (bytes as f64 / (1 << 20) as f64 * 10.0).round() as u64;
    match tenths % 10 {
        0 => (tenths / 10).to_string(),
        rest => format!("{},{rest}", tenths / 10),
    }
}

pub fn lines(part: Part, stage: &Stage, speed: Option<f64>) -> Lines {
    let app = part == Part::App;
    let say = |title: &str, left: &str| Lines {
        title: title.into(),
        left: left.into(),
        ..Lines::default()
    };
    match stage {
        Stage::Waiting => Lines {
            fraction: Some(0.0),
            ..if app {
                say("Ищем обновления", "Готовим проверку")
            } else {
                say("Обложки на очереди", "Сначала проверяем лаунчер")
            }
        },
        Stage::Checking if app => say("Ищем обновления", "Проверяем версию и подпись"),
        Stage::Checking => say("Проверяем обложки", "Сверяем список и подпись"),
        Stage::Loading { done, total, file } => {
            let amount = match total {
                Some(total) => format!("{} из {} МБ", megabytes(*done), megabytes(*total)),
                None => format!("{} МБ", megabytes(*done)),
            };
            let speed = speed.map(format::speed);
            let (left, right) = match (file, speed) {
                (Some((file, files)), Some(speed)) => (
                    format!("{amount} · {speed}"),
                    format!("Файл {file} из {files}"),
                ),
                (Some((file, files)), None) => (amount, format!("Файл {file} из {files}")),
                (None, speed) => (amount, speed.unwrap_or_default()),
            };
            let share = total
                .filter(|&total| total > 0)
                .map(|total| (*done as f64 / total as f64).clamp(0.0, 1.0));
            Lines {
                title: if app {
                    "Скачиваем лаунчер"
                } else {
                    "Загружаем обложки"
                }
                .into(),
                left,
                right,
                percent: share.map(|share| (share * 100.0).floor() as u8),
                fraction: share.map(|share| share as f32),
            }
        }
        Stage::Verifying if app => say("Проверяем загрузку", "Сверяем контрольную сумму"),
        Stage::Verifying => say("Проверяем загрузку", "Сверяем файлы альбома"),
        Stage::Installing { version } => {
            say("Устанавливаем обновление", &format!("Версия {version}"))
        }
        Stage::Restarting => say("Перезапускаем лаунчер", "Обновление установлено"),
        Stage::Done { updated } => Lines {
            fraction: Some(1.0),
            ..match (app, updated) {
                (true, true) => say("Лаунчер обновлён", &format!("Версия {VERSION}")),
                (true, false) => say("Лаунчер актуален", &format!("Версия {VERSION}")),
                (false, true) => say("Медиа готовы", "Обновили обложки"),
                (false, false) => say("Медиа готовы", "Обложки актуальны"),
            }
        },
    }
}

/// The reason in the words of the player. The log keeps the exact error.
pub fn excuse(trouble: &Trouble) -> (String, String) {
    let say = |title: &str, text: &str| (title.to_string(), text.to_string());
    match trouble {
        Trouble::App(UpdateTrouble::Unreachable(_)) => say(
            "Нет связи с сервером",
            "Для запуска нужна проверка обновлений",
        ),
        Trouble::App(UpdateTrouble::ServerFailed(_)) => say(
            "Сервер обновлений ответил ошибкой",
            "Для запуска нужна проверка обновлений. Попробуй чуть позже",
        ),
        Trouble::App(UpdateTrouble::PreviewDenied) => say(
            "Нет доступа к Preview",
            "Закрытая версия доступна участникам тестирования. Проверь UpdSpace ID или установи Stable",
        ),
        Trouble::App(UpdateTrouble::NotPublished) => say(
            "Сервер не назвал текущую версию",
            "Без неё нельзя проверить, что лаунчер актуален",
        ),
        Trouble::App(UpdateTrouble::Untrusted) => say(
            "Подпись обновления не подошла",
            "Ничего не установлено. Попробуй ещё раз",
        ),
        Trouble::App(UpdateTrouble::WrongChannel(_)) => say(
            "Сервер прислал чужую версию",
            "Она из другого канала обновлений. Ничего не установлено",
        ),
        Trouble::App(UpdateTrouble::NoPackage { version }) => (
            format!("Нужна версия {version}"),
            "Для этой системы её пока не выпустили".into(),
        ),
        Trouble::App(UpdateTrouble::Managed { version, reason }) => (
            format!("Нужна версия {version}"),
            if reason == "app translocation" {
                "Перенеси приложение в папку «Программы» и открой его оттуда"
            } else {
                "Лаунчер стоит в системной папке. Обнови его там же, откуда ставили"
            }
            .into(),
        ),
        Trouble::App(UpdateTrouble::Installer { version }) => (
            format!("Нужна версия {version}"),
            "Она ставится отдельным установщиком. Скачай его с сайта проекта".into(),
        ),
        Trouble::App(UpdateTrouble::Interrupted(_)) => {
            say("Загрузка прервалась", "Проверь интернет и повтори")
        }
        Trouble::App(UpdateTrouble::Missing(_)) => say(
            "Сервер не отдал обновление",
            "Файл новой версии сейчас недоступен",
        ),
        Trouble::App(UpdateTrouble::Damaged) => say(
            "Обновление пришло повреждённым",
            "Контрольная сумма не совпала, ничего не установлено",
        ),
        Trouble::App(UpdateTrouble::Storage(_)) | Trouble::Media(AlbumTrouble::Storage(_)) => say(
            "Не получилось записать файлы",
            "Проверь свободное место и доступ к папке лаунчера",
        ),
        Trouble::App(UpdateTrouble::Install(_)) => say(
            "Обновление не установилось",
            "Прежняя версия на месте. Проверь доступ к папке приложения",
        ),
        Trouble::NotStarted(_) => say(
            "Новая версия не запустилась",
            "Вернули прежнюю. Попробуй обновиться ещё раз",
        ),
        Trouble::StillOld { wanted } => (
            "Версия не изменилась".into(),
            format!("Нужна {wanted}, а запустилась {VERSION}"),
        ),
        Trouble::Busy => say(
            "Обновление уже идёт",
            "Его ставит другое окно лаунчера. Подожди и повтори",
        ),
        Trouble::Media(AlbumTrouble::Unreachable(_)) => {
            say("Нет связи с сервером", "Для запуска нужны свежие обложки")
        }
        Trouble::Media(AlbumTrouble::ServerFailed(_)) => say(
            "Сервер не отдал обложки",
            "Для запуска нужны свежие обложки. Попробуй чуть позже",
        ),
        Trouble::Media(AlbumTrouble::Untrusted(_)) => say(
            "Подпись обложек не подошла",
            "Прежний альбом на месте. Попробуй ещё раз",
        ),
        Trouble::Media(AlbumTrouble::Damaged(_)) => say(
            "Обложка пришла повреждённой",
            "Контрольная сумма не совпала, прежний альбом на месте",
        ),
        Trouble::Media(AlbumTrouble::Interrupted(_)) => {
            say("Загрузка прервалась", "Проверь интернет и повтори")
        }
        Trouble::MediaAddress(_) => say(
            "Альбом настроен с ошибкой",
            "Это ошибка сборки. Сообщи о ней команде",
        ),
        Trouble::Closed => say("Запуск остановлен", ""),
    }
}

struct Progress {
    app: Stage,
    media: Stage,
}

struct Loader {
    window: LoaderWindow,
    state: Arc<AppState>,
    stop: Arc<Stop>,
    news: Arc<Mutex<Progress>>,
    failure: RefCell<Option<Trouble>>,
    running: Cell<bool>,
    tried: Cell<bool>,
    /// The tab the player chose. Until then the window follows the work.
    picked: Cell<Option<Part>>,
    meters: RefCell<[RateMeter; 2]>,
    speeds: Cell<[Option<f64>; 2]>,
    scene: dusk::Scene,
    born: Instant,
    drawn: Cell<f64>,
    still: bool,
    patience: slint::Timer,
    frames: slint::Timer,
}

/// Runs the check and then the launcher. Returns when the player leaves.
pub(crate) fn run(state: Arc<AppState>) -> Result<(), slint::PlatformError> {
    super::universe::select_backend()?;
    super::universe::next_window(super::universe::Frame::Bare);
    let window = LoaderWindow::new()?;
    let loader = Rc::new(Loader {
        window,
        state,
        stop: Arc::default(),
        news: Arc::new(Mutex::new(Progress {
            app: Stage::Waiting,
            media: Stage::Waiting,
        })),
        failure: RefCell::new(None),
        running: Cell::new(false),
        tried: Cell::new(false),
        picked: Cell::new(None),
        meters: RefCell::new([RateMeter::new(), RateMeter::new()]),
        speeds: Cell::new([None, None]),
        scene: dusk::Scene::new(),
        born: Instant::now(),
        drawn: Cell::new(f64::MIN),
        still: reduced::motion(),
        patience: slint::Timer::default(),
        frames: slint::Timer::default(),
    });
    LOADER.with(|slot| *slot.borrow_mut() = Some(loader.clone()));
    loader.bind();
    loader.paint();
    // Shows that the window system works, for the version that waits for it.
    let data_dir = loader.state.data_dir.clone();
    let _ = slint::invoke_from_event_loop(move || {
        preload::announce(&data_dir);
        if crate::diagnostics::enabled() {
            crate::runtime::get().spawn_blocking(move || {
                crate::diagnostics::started(&data_dir, crate::diagnostics::Outcome::Ok);
            });
        }
    });
    loader.start();
    let result = slint::run_event_loop_until_quit();
    let stop = loader.stop.clone();
    LOADER.with(|slot| slot.borrow_mut().take());
    super::finish();
    // From here on nothing may replace the application.
    std::mem::forget(stop.close());
    drop(loader);
    result
}

pub(super) fn update_stop() -> Option<Arc<Stop>> {
    LOADER.with(|slot| slot.borrow().as_ref().map(|loader| loader.stop.clone()))
}

fn with_loader(work: impl FnOnce(&Rc<Loader>)) {
    let loader = LOADER.with(|slot| slot.borrow().clone());
    if let Some(loader) = loader {
        work(&loader);
    }
}

impl Loader {
    fn bind(self: &Rc<Self>) {
        let shown = self.window.global::<Shown>();
        macro_rules! on {
            ($setter:ident, |$loader:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                shown.$setter(move |$($arg),*| {
                    if let Some($loader) = weak.upgrade() {
                        $body;
                    }
                });
            }};
        }
        on!(on_pick, |loader, tab| {
            loader
                .picked
                .set(Some(if tab == 0 { Part::App } else { Part::Media }));
            loader.paint();
        });
        on!(on_retry, |loader| loader.start());
        on!(on_leave, |_loader| {
            let _ = slint::quit_event_loop();
        });
        on!(on_drag, |loader| {
            use slint::winit_030::{WinitWindowAccessor, winit};
            loader
                .window
                .window()
                .with_winit_window(|window: &winit::window::Window| {
                    let _ = window.drag_window();
                });
        });
        self.window.window().on_close_requested(|| {
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
        let weak = Rc::downgrade(self);
        self.frames
            .start(slint::TimerMode::Repeated, FRAME, move || {
                if let Some(loader) = weak.upgrade() {
                    loader.move_on();
                }
            });
    }

    /// One check at a time, however often the button is pressed.
    fn start(self: &Rc<Self>) {
        if self.running.replace(true) {
            return;
        }
        self.failure.borrow_mut().take();
        *self.news() = Progress {
            app: Stage::Waiting,
            media: Stage::Waiting,
        };
        *self.meters.borrow_mut() = [RateMeter::new(), RateMeter::new()];
        self.speeds.set([None, None]);
        self.picked.set(None);
        self.paint();
        let first = !self.tried.replace(true);
        if first {
            let weak = Rc::downgrade(self);
            self.patience
                .start(slint::TimerMode::SingleShot, PATIENCE, move || {
                    if let Some(loader) = weak.upgrade() {
                        loader.show();
                    }
                });
        }
        let (state, stop, news) = (self.state.clone(), self.stop.clone(), self.news.clone());
        let pending = Arc::new(AtomicBool::new(false));
        let report = move |part: Part, stage: Stage| {
            {
                let mut news = news.lock().unwrap_or_else(PoisonError::into_inner);
                match part {
                    Part::App => news.app = stage,
                    Part::Media => news.media = stage,
                }
            }
            if !pending.swap(true, Ordering::AcqRel) {
                let pending = pending.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    pending.store(false, Ordering::Release);
                    with_loader(|loader| loader.paint());
                });
            }
        };
        let weak = Rc::downgrade(self);
        let spawned = slint::spawn_local(async move {
            let outcome =
                on_core(async move { preload::run(&state, first, &stop, report).await }).await;
            if let Some(loader) = weak.upgrade() {
                loader.finished(outcome);
            }
        });
        if let Err(error) = spawned {
            tracing::error!(%error, "проверка обновлений не запустилась");
            let _ = slint::quit_event_loop();
        }
    }

    fn finished(self: &Rc<Self>, outcome: Result<Outcome, Trouble>) {
        self.running.set(false);
        self.patience.stop();
        match outcome {
            Ok(Outcome::Ready(ready)) => self.open(ready),
            Ok(Outcome::Replaced) => {
                tracing::info!("новая версия запущена, эта закрывается");
                let _ = slint::quit_event_loop();
            }
            Err(Trouble::Closed) => {}
            Err(trouble) => {
                tracing::warn!(%trouble, "запуск остановлен");
                *self.failure.borrow_mut() = Some(trouble);
                self.paint();
                self.show();
            }
        }
    }

    fn open(&self, ready: Ready) {
        if let Err(error) = super::open(self.state.clone(), &ready) {
            tracing::error!(%error, "окно лаунчера не открылось");
            let _ = slint::quit_event_loop();
            return;
        }
        self.frames.stop();
        let _ = self.window.hide();
        preload::confirmed(&ready);
    }

    fn show(self: &Rc<Self>) {
        if self.window.window().is_visible() {
            return;
        }
        if let Err(error) = self.window.show() {
            tracing::error!(%error, "окно запуска не открылось");
            return;
        }
        let weak = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(loader) = weak.upgrade() {
                loader.cut();
            }
        });
    }

    /// Centres the window and leaves only the card and the two tabs of it.
    fn cut(&self) {
        use slint::winit_030::{WinitWindowAccessor, winit};
        let tab = |left: f32, width: f32| super::shape::Round {
            left,
            top: 406.0,
            width,
            height: 38.0,
            radius: 19.0,
        };
        let left = self.window.get_tabs_left();
        let (one, two) = (self.window.get_tab_first(), self.window.get_tab_second());
        let parts = [
            super::shape::Round {
                left: 0.0,
                top: 0.0,
                width: 392.0,
                height: 392.0,
                radius: 20.0,
            },
            tab(left, one),
            tab(left + one + 8.0, two),
        ];
        let window = self.window.window();
        super::centre(window);
        window.with_winit_window(|window: &winit::window::Window| {
            super::shape::cut(window, &parts);
            window.focus_window();
        });
        window.request_redraw();
    }

    fn news(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.news.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn paint(&self) {
        let (app, media) = {
            let news = self.news();
            (news.app.clone(), news.media.clone())
        };
        let following = if matches!(app, Stage::Done { .. }) {
            Part::Media
        } else {
            Part::App
        };
        let mut speeds = self.speeds.get();
        for (index, stage) in [&app, &media].into_iter().enumerate() {
            if let Stage::Loading { done, total, .. } = stage {
                speeds[index] = self.meters.borrow_mut()[index]
                    .sample(*done, total.unwrap_or(*done))
                    .0;
            }
        }
        self.speeds.set(speeds);
        let part = self.picked.get().unwrap_or(following);
        let (stage, speed) = match part {
            Part::App => (&app, speeds[0]),
            Part::Media => (&media, speeds[1]),
        };
        dress(
            &self.window,
            part,
            &lines(part, stage, speed),
            self.failure.borrow().as_ref(),
        );
    }

    fn move_on(&self) {
        if !self.window.window().is_visible() {
            return;
        }
        let now = self.born.elapsed().as_secs_f64();
        let shown = self.window.global::<Shown>();
        if self.still {
            if self.drawn.replace(now) == f64::MIN {
                picture(&shown, &self.scene, None, true);
            }
            return;
        }
        let scene = now - self.drawn.get() >= SCENE_EVERY;
        if scene {
            self.drawn.set(now);
        }
        picture(&shown, &self.scene, Some(now), scene);
    }
}

/// Puts one moment of the motion into the window.
pub fn picture(shown: &Shown, scene: &dusk::Scene, seconds: Option<f64>, with_scene: bool) {
    if with_scene {
        shown.set_scene(Image::from_rgb8(scene.at(seconds.unwrap_or(0.0))));
    }
    if let Ok(mark) = Image::load_from_svg_data(dusk::mark(seconds).as_bytes()) {
        shown.set_mark(mark);
    }
    shown.set_sweep(dusk::sweep(seconds));
}

/// A failure takes both tabs: neither of them leads past it.
pub fn dress(window: &LoaderWindow, part: Part, lines: &Lines, failure: Option<&Trouble>) {
    let shown = window.global::<Shown>();
    shown.set_tab(i32::from(part == Part::Media));
    shown.set_failed(failure.is_some());
    if let Some(trouble) = failure {
        let (title, text) = excuse(trouble);
        shown.set_title(title.into());
        shown.set_left(text.into());
        shown.set_right("".into());
        shown.set_percent("".into());
        return;
    }
    shown.set_title(lines.title.as_str().into());
    shown.set_left(lines.left.as_str().into());
    shown.set_right(lines.right.as_str().into());
    shown.set_percent(
        lines
            .percent
            .map(|percent| format!("{percent} %"))
            .unwrap_or_default()
            .into(),
    );
    shown.set_moving(lines.fraction.is_none());
    shown.set_fraction(lines.fraction.unwrap_or(0.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;

    #[test]
    fn one_package_shows_bytes_share_and_measured_speed() {
        let stage = Stage::Loading {
            done: 26 * MB,
            total: Some(60 * MB),
            file: None,
        };
        let shown = lines(Part::App, &stage, Some(4.0 * MB as f64));
        assert_eq!(shown.title, "Скачиваем лаунчер");
        assert_eq!(
            (shown.left.as_str(), shown.right.as_str()),
            ("26 из 60 МБ", "4 МБ/с")
        );
        assert_eq!(shown.percent, Some(43));
        // Nothing is invented before the speed has been measured.
        assert_eq!(lines(Part::App, &stage, None).right, "");
    }

    #[test]
    fn a_set_names_the_file_and_an_unknown_size_has_no_share() {
        let stage = |total| Stage::Loading {
            done: 3 * MB / 2,
            total,
            file: Some((2, 8)),
        };
        let known = lines(Part::Media, &stage(Some(24 * MB)), Some(MB as f64));
        assert_eq!(known.left, "1,5 из 24 МБ · 1 МБ/с");
        assert_eq!(known.right, "Файл 2 из 8");
        assert_eq!(known.percent, Some(6));
        let unknown = lines(Part::Media, &stage(None), None);
        assert_eq!(unknown.left, "1,5 МБ");
        assert_eq!((unknown.percent, unknown.fraction), (None, None));
    }

    #[test]
    fn stages_without_a_size_run_and_never_show_a_share() {
        for stage in [
            Stage::Checking,
            Stage::Verifying,
            Stage::Installing {
                version: "9.9.9".into(),
            },
            Stage::Restarting,
        ] {
            for part in [Part::App, Part::Media] {
                let shown = lines(part, &stage, Some(1.0));
                assert_eq!((shown.percent, shown.fraction), (None, None), "{stage:?}");
            }
        }
    }

    #[test]
    fn a_missing_package_names_the_version_it_needs() {
        let (title, _) = excuse(&Trouble::App(UpdateTrouble::NoPackage {
            version: "2.7.1".into(),
        }));
        assert_eq!(title, "Нужна версия 2.7.1");
    }
}
