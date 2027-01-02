mod console;
pub mod loader;
mod palette;
pub mod scene;
#[cfg(feature = "demo")]
mod script;
mod shape;
mod universe;

use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use laminara_core::gamelog::GameLine;
use laminara_core::sync::{SyncProgress, SyncStage};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::commands::{self, BuildDto, Failure, InstallState, LaunchPlan, PlayerCounts, SyncEvent};
use crate::console::GameExit;
use crate::preload::Ready;
use crate::runtime::on_core;
use crate::setup::{AppState, embedded_branding};
use crate::{
    ConsoleStore, LogPick, LogRow, MainWindow, Media, Phase, Report, Store, Theme, format,
};

use self::console::{ConsoleView, level_index};
use self::scene::{MODAL_FROST, replace_rows};

const PLAYERS_EVERY: Duration = Duration::from_secs(30);
const BUILDS_EVERY: Duration = Duration::from_secs(20);
const RATE_WINDOW: f64 = 0.35;

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

fn with_app(work: impl FnOnce(&Rc<App>)) {
    let app = APP.with(|slot| slot.borrow().clone());
    if let Some(app) = app {
        work(&app);
    }
}

fn on_ui(work: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || with_app(work));
}

fn latest_on_ui<T: Send + 'static>(
    apply: impl Fn(&Rc<App>, T) + Send + Sync + 'static,
) -> impl Fn(T) + Send + Sync + 'static {
    let latest: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
    let pending = Arc::new(AtomicBool::new(false));
    let apply = Arc::new(apply);
    move |value: T| {
        *latest.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
        if !pending.swap(true, Ordering::AcqRel) {
            let latest = latest.clone();
            let pending = pending.clone();
            let apply = apply.clone();
            on_ui(move |app| {
                pending.store(false, Ordering::Release);
                let value = latest.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some(value) = value {
                    apply(app, value);
                }
            });
        }
    }
}

pub fn game_started(_session: u64, _build: String) {
    on_ui(|app| {
        if let Some(view) = app.console.borrow().as_ref() {
            view.restarted();
        }
    });
}

pub fn game_log_grew() {
    on_ui(|app| {
        if let Some(view) = app.console.borrow().as_ref() {
            view.grew();
        }
    });
}

pub fn game_exited(exit: GameExit) {
    on_ui(move |app| {
        if let Some(view) = app.console.borrow().as_ref() {
            view.grew();
        }
        app.game_exited(exit);
    });
}

pub fn open_game_console() {
    on_ui(|app| app.open_console());
}

#[derive(Clone)]
enum RetryAction {
    /// The whole start, with settings read again.
    Depart,
    Play(String),
    ResumeRepair(String),
}

#[derive(Clone, Copy)]
enum RepairStep {
    CheckFiles,
    SyncFiles,
}

#[derive(Clone)]
struct Problem {
    message: String,
    retry: Option<RetryAction>,
}

impl Problem {
    fn plain(message: impl Into<String>) -> Self {
        Problem {
            message: message.into(),
            retry: None,
        }
    }

    fn from_failure(failure: Failure, action: RetryAction) -> Self {
        Problem {
            message: failure.message,
            retry: failure.retry.then_some(action),
        }
    }
}

enum LogReport {
    Idle,
    Sending,
    Sent(String),
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SyncShown {
    Planning,
    Downloading,
    Updating,
    Done,
    Launching,
}

struct SyncView {
    stage: SyncShown,
    files_done: u64,
    files_total: u64,
    bytes_done: u64,
    bytes_total: u64,
    current_path: Option<String>,
    bytes_per_second: Option<f64>,
    seconds_left: Option<f64>,
}

struct RateMeter {
    last_bytes: Option<u64>,
    last_at: Instant,
    speed: f64,
}

impl RateMeter {
    fn new() -> Self {
        RateMeter {
            last_bytes: None,
            last_at: Instant::now(),
            speed: 0.0,
        }
    }

    fn sample(&mut self, bytes_done: u64, bytes_total: u64) -> (Option<f64>, Option<f64>) {
        let now = Instant::now();
        if self.last_bytes.is_none_or(|last| bytes_done < last) {
            self.last_bytes = Some(bytes_done);
            self.last_at = now;
            self.speed = 0.0;
        }
        let seconds = now.duration_since(self.last_at).as_secs_f64();
        let gained = bytes_done.saturating_sub(self.last_bytes.unwrap_or(bytes_done)) as f64;
        if seconds >= RATE_WINDOW {
            let sample = gained / seconds;
            self.speed = if self.speed == 0.0 {
                sample
            } else {
                self.speed * 0.7 + sample * 0.3
            };
            self.last_bytes = Some(bytes_done);
            self.last_at = now;
        }
        if self.speed <= 0.0 {
            return (None, None);
        }
        let left = bytes_total.saturating_sub(bytes_done) as f64;
        (Some(self.speed), Some(left / self.speed))
    }
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    #[test]
    fn checking_speed_is_not_reused_when_downloading_starts() {
        let mut meter = RateMeter {
            last_bytes: Some(1024),
            last_at: Instant::now(),
            speed: 4096.0,
        };
        assert_eq!(meter.sample(0, 2048), (None, None));
    }
}

struct Crash {
    session: u64,
    code: i32,
    log: Vec<GameLine>,
    build: String,
    loader: String,
    version: String,
}

impl Crash {
    // The preview, copy and optional submission must share the same snapshot.
    fn text(&self) -> String {
        self.log
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Clone)]
struct Account {
    uuid: String,
    name: String,
}

struct ModelState {
    phase: Phase,
    /// Grows whenever the account changes, so a late answer finds itself stale.
    epoch: u64,
    busy: bool,
    account: Option<Account>,
    builds: Vec<BuildDto>,
    selected: Option<String>,
    sync: Option<SyncView>,
    players: Option<PlayerCounts>,
    error: Option<Problem>,
    report: LogReport,
    crash: Option<Crash>,
    crash_open: bool,
    crash_sending: bool,
    crash_sent: Option<String>,
    crash_error: Option<String>,
    cancel_requested: bool,
    sync_run: u64,
    running_session: Option<u64>,
    last_exit: Option<GameExit>,
    stale: Vec<String>,
    plan: LaunchPlan,
    meter: RateMeter,
}

impl Default for ModelState {
    fn default() -> Self {
        ModelState {
            phase: Phase::Connecting,
            epoch: 0,
            busy: false,
            account: None,
            builds: Vec::new(),
            selected: None,
            sync: None,
            players: None,
            error: None,
            report: LogReport::Idle,
            crash: None,
            crash_open: false,
            crash_sending: false,
            crash_sent: None,
            crash_error: None,
            cancel_requested: false,
            sync_run: 0,
            running_session: None,
            last_exit: None,
            stale: Vec::new(),
            plan: LaunchPlan::default(),
            meter: RateMeter::new(),
        }
    }
}

struct Lists {
    crash_log: Rc<VecModel<LogRow>>,
}

impl Lists {
    fn new() -> Self {
        Lists {
            crash_log: Rc::new(VecModel::default()),
        }
    }
}

pub struct App {
    window: MainWindow,
    state: Arc<AppState>,
    model: RefCell<ModelState>,
    lists: Lists,
    console: RefCell<Option<Rc<ConsoleView>>>,
    clipboard: RefCell<Option<arboard::Clipboard>>,
    timers: [slint::Timer; 2],
    universe: universe::Universe,
}

/// Builds the main window. Only a finished check has the [`Ready`] for it.
fn open(state: Arc<AppState>, _: &Ready) -> Result<(), slint::PlatformError> {
    universe::next_window(universe::Frame::Open);
    let window = MainWindow::new()?;
    let app = Rc::new(App {
        universe: universe::Universe::new(&state),
        window,
        state,
        model: RefCell::new(ModelState::default()),
        lists: Lists::new(),
        console: RefCell::new(None),
        clipboard: RefCell::new(None),
        timers: [slint::Timer::default(), slint::Timer::default()],
    });
    APP.with(|slot| *slot.borrow_mut() = Some(app.clone()));
    app.wear_branding();
    app.attach_lists();
    app.bind();
    app.bind_universe();
    app.watch_focus();
    app.render();
    app.window.show()?;
    #[cfg(feature = "demo")]
    script::start(&app);
    app.spawn(|app| async move { app.init().await });
    Ok(())
}

/// Closes what is still open after the event loop has ended.
fn finish() {
    let Some(app) = APP.with(|slot| slot.borrow_mut().take()) else {
        return;
    };
    if let Some(view) = app.console.borrow_mut().take() {
        view.close();
    }
    let _ = app.window.hide();
}

fn centre(window: &slint::Window) -> bool {
    use slint::winit_030::{WinitWindowAccessor, winit};
    let settled = window.with_winit_window(|window: &winit::window::Window| {
        let Some(monitor) = window
            .current_monitor()
            .or_else(|| window.primary_monitor())
        else {
            return;
        };
        let (area, origin, outer) = (monitor.size(), monitor.position(), window.outer_size());
        let centred =
            |start: i32, room: u32, size: u32| start + (room.saturating_sub(size) / 2) as i32;
        window.set_outer_position(winit::dpi::PhysicalPosition::new(
            centred(origin.x, area.width, outer.width),
            centred(origin.y, area.height, outer.height),
        ));
    });
    settled.is_some()
}

impl App {
    fn spawn<F, Fut>(self: &Rc<Self>, task: F)
    where
        F: FnOnce(Rc<App>) -> Fut,
        Fut: Future<Output = ()> + 'static,
    {
        let future = task(self.clone());
        if let Err(error) = slint::spawn_local(future) {
            tracing::error!(%error, "задача интерфейса не запустилась");
        }
    }

    fn store(&self) -> Store<'_> {
        self.window.global::<Store>()
    }

    fn wear_branding(&self) {
        // The stock console and crash dialog follow the same palette.
        let theme = self.window.global::<Theme>();
        theme.set_bg(slint::Color::from_rgb_u8(0x11, 0x14, 0x1b));
        theme.set_primary(slint::Color::from_rgb_u8(0xff, 0xda, 0x91));
        theme.set_primary_strong(slint::Color::from_rgb_u8(0xff, 0xe5, 0xaf));
        theme.set_primary_ink(slint::Color::from_rgb_u8(0x21, 0x1a, 0x19));
        let branding = embedded_branding();
        let media = self.window.global::<Media>();
        let title = branding.window_title.trim();
        media.set_title(
            if title.is_empty() {
                "Updating Universe"
            } else {
                title
            }
            .into(),
        );
        media.set_name("Updating Universe".into());
    }

    fn dress_console(&self, view: &ConsoleView) {
        let main_theme = self.window.global::<Theme>();
        let theme = view.window().global::<Theme>();
        theme.set_bg(main_theme.get_bg());
        theme.set_primary(main_theme.get_primary());
        theme.set_primary_strong(main_theme.get_primary_strong());
        theme.set_primary_ink(main_theme.get_primary_ink());
        let main_media = self.window.global::<Media>();
        let media = view.window().global::<Media>();
        media.set_title(main_media.get_title());
        media.set_has_logo(main_media.get_has_logo());
        media.set_logo(main_media.get_logo());
    }

    fn attach_lists(&self) {
        let store = self.store();
        store.set_crash_log(ModelRc::from(self.lists.crash_log.clone()));
        store.set_version(env!("LAMINARA_VERSION").into());
    }

    fn watch_focus(self: &Rc<Self>) {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
        let weak = Rc::downgrade(self);
        let settled = std::cell::Cell::new(false);
        self.window.window().on_winit_window_event(move |_, event| {
            if !settled.get()
                && let Some(app) = weak.upgrade()
            {
                settled.set(centre(app.window.window()));
            }
            if matches!(
                event,
                winit::event::WindowEvent::Resized(_) | winit::event::WindowEvent::Occluded(_)
            ) && let Some(app) = weak.upgrade()
            {
                app.pace_avatar();
            }
            if let winit::event::WindowEvent::Focused(true) = event
                && let Some(app) = weak.upgrade()
                && app.is_home()
                && !app.window.window().is_minimized()
            {
                app.focused();
            }
            EventResult::Propagate
        });
        let weak = Rc::downgrade(self);
        self.window.window().on_close_requested(move || {
            if weak.upgrade().is_some() {
                let _ = slint::quit_event_loop();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    fn is_home(&self) -> bool {
        !matches!(self.model.borrow().phase, Phase::Connecting | Phase::Login)
    }

    fn bind(self: &Rc<Self>) {
        scene::bind_formatters(&self.window);
        let store = self.store();
        macro_rules! on {
            ($setter:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                store.$setter(move |$($arg),*| {
                    if let Some($app) = weak.upgrade() {
                        $body;
                    }
                });
            }};
        }
        on!(on_play, |app| app
            .spawn(|app| async move { app.depart(false).await }));
        on!(on_cancel_sync, |app| app
            .spawn(|app| async move { app.cancel_sync().await }));
        on!(on_stop_game, |app| app
            .spawn(|app| async move { app.stop_game().await }));
        on!(on_open_console, |app| app.open_console());
        on!(on_send_launcher_log, |app| app
            .spawn(|app| async move { app.send_launcher_log().await }));
        on!(on_open_launcher_logs, |app| app
            .spawn(|app| async move { app.open_launcher_logs().await }));
        on!(on_dismiss_error, |app| app.dismiss_error());
        on!(on_retry, |app| {
            let action = app
                .model
                .borrow()
                .error
                .as_ref()
                .and_then(|error| error.retry.clone());
            if let Some(action) = action {
                app.dismiss_error();
                app.spawn(move |app| async move {
                    match action {
                        RetryAction::Depart => app.depart(false).await,
                        RetryAction::Play(name) => app.play(name).await,
                        RetryAction::ResumeRepair(name) => {
                            app.repair_build(name, RepairStep::SyncFiles).await
                        }
                    }
                });
            }
        });
        on!(on_dismiss_crash, |app| app.dismiss_crash());
        on!(on_send_crash, |app| app
            .spawn(|app| async move { app.send_crash().await }));
        on!(on_copy_crash, |app| app.copy_crash());
        let weak = Rc::downgrade(self);
        self.window.global::<LogPick>().on_copy(move || {
            if let Some(app) = weak.upgrade() {
                app.copy_crash_picked();
            }
        });
        on!(on_quit, |_app| {
            let _ = slint::quit_event_loop();
        });
    }

    fn start_timers(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.timers[0].start(slint::TimerMode::Repeated, PLAYERS_EVERY, move || {
            if let Some(app) = weak.upgrade()
                && app.is_home()
                && !app.window.window().is_minimized()
            {
                app.spawn(|app| async move { app.refresh_players().await });
            }
        });
        let weak = Rc::downgrade(self);
        self.timers[1].start(slint::TimerMode::Repeated, BUILDS_EVERY, move || {
            if let Some(app) = weak.upgrade()
                && app.is_home()
                && !app.window.window().is_minimized()
            {
                app.spawn(|app| async move { app.refresh_catalogue().await });
            }
        });
    }

    async fn init(self: Rc<Self>) {
        let state = self.state.clone();
        let _ = on_core(async move { commands::current_endpoint(&state).await }).await;
        self.start_timers();
        self.continue_startup().await;
    }

    fn begin_account_operation(&self) -> bool {
        let mut model = self.model.borrow_mut();
        if model.busy {
            return false;
        }
        model.busy = true;
        model.error = None;
        true
    }

    fn end_account_operation(&self) {
        self.model.borrow_mut().busy = false;
        self.render();
    }

    fn dismiss_error(&self) {
        {
            let mut model = self.model.borrow_mut();
            model.error = None;
            model.report = LogReport::Idle;
        }
        self.render();
    }

    fn mark_outdated(&self, name: &str) {
        let mut model = self.model.borrow_mut();
        if !model.stale.iter().any(|stale| stale == name) {
            model.stale.push(name.to_string());
        }
        for build in model.builds.iter_mut() {
            if build.name == name && build.install == InstallState::Installed {
                build.install = InstallState::Outdated;
            }
        }
    }

    async fn refresh_players(self: &Rc<Self>) {
        let epoch = self.model.borrow().epoch;
        let state = self.state.clone();
        if let Ok(players) = on_core(async move { commands::player_counts(&state).await }).await {
            let mut model = self.model.borrow_mut();
            if epoch == model.epoch {
                model.players = players;
                drop(model);
                self.render();
            }
        }
    }

    async fn play(self: &Rc<Self>, name: String) {
        let run = {
            let mut model = self.model.borrow_mut();
            if model.phase != Phase::Home || model.busy {
                return;
            }
            if let Some(block) = model
                .builds
                .iter()
                .find(|build| build.name == name)
                .and_then(block_of)
            {
                model.error = Some(Problem::plain(block.reason));
                drop(model);
                self.render();
                return;
            }
            model.selected = Some(name.clone());
            model.error = None;
            model.sync_run += 1;
            model.meter = RateMeter::new();
            model.phase = Phase::Syncing;
            model.sync = None;
            model.crash = None;
            model.crash_open = false;
            model.crash_sent = None;
            model.crash_error = None;
            model.cancel_requested = false;
            model.sync_run
        };
        self.render();
        let current = |app: &App| app.model.borrow().sync_run == run;
        let synced = self.sync(name.clone(), run, SyncShown::Updating).await;
        if !current(self) {
            return;
        }
        if let Err(failure) = synced {
            self.sync_failed(Problem::from_failure(failure, RetryAction::Play(name)));
            return;
        }
        self.model.borrow_mut().stale.retain(|stale| stale != &name);
        if self.model.borrow().cancel_requested {
            self.back_home();
            return;
        }
        let Some(stop) = loader::update_stop() else {
            return;
        };
        let state = self.state.clone();
        let progress = latest_on_ui(move |app, stage| {
            let mut model = app.model.borrow_mut();
            if model.sync_run != run {
                return;
            }
            let Some(sync) = model.sync.as_mut() else {
                return;
            };
            if sync.stage != SyncShown::Updating {
                return;
            }
            let label = loader::lines(crate::preload::Part::App, &stage, None);
            sync.current_path = Some(label.title);
            sync.files_total = 0;
            sync.bytes_per_second = None;
            sync.seconds_left = None;
            (sync.bytes_done, sync.bytes_total) = match stage {
                crate::preload::Stage::Loading { done, total, .. } => (done, total.unwrap_or(0)),
                _ => (0, 0),
            };
            drop(model);
            app.render();
        });
        let update =
            on_core(async move { crate::preload::before_play(&state, &stop, progress).await })
                .await;
        if matches!(update, Ok(true)) {
            let _ = slint::quit_event_loop();
            return;
        }
        if !current(self) {
            return;
        }
        if self.model.borrow().cancel_requested {
            self.back_home();
            return;
        }
        if let Err(trouble) = update {
            let (title, help) = loader::excuse(&trouble);
            self.sync_failed(Problem {
                message: format!("{title}. {help}"),
                retry: Some(RetryAction::Play(name)),
            });
            return;
        }
        if let Some(sync) = self.model.borrow_mut().sync.as_mut() {
            sync.stage = SyncShown::Launching;
            sync.current_path = None;
        }
        self.render();
        let state = self.state.clone();
        let target = name.clone();
        let plan = self.model.borrow().plan.clone();
        let launched = on_core(async move { commands::launch(&state, target, plan).await }).await;
        if !current(self) {
            return;
        }
        match launched {
            Ok(session) => {
                let early = self
                    .model
                    .borrow()
                    .last_exit
                    .as_ref()
                    .filter(|exit| exit.session == session)
                    .cloned();
                if let Some(exit) = early {
                    self.back_home();
                    self.settle_exit(exit).await;
                    return;
                }
                {
                    let mut model = self.model.borrow_mut();
                    model.phase = Phase::Running;
                    model.running_session = Some(session);
                }
                self.render();
                // The launcher steps aside and returns after the game.
                self.window.window().set_minimized(true);
            }
            Err(failure) => {
                // The refusal may mean the access has changed.
                self.spawn(|app| async move { app.refresh_catalogue().await });
                self.sync_failed(Problem::from_failure(failure, RetryAction::Play(name)));
            }
        }
    }

    fn back_home(&self) {
        let mut model = self.model.borrow_mut();
        model.phase = Phase::Home;
        model.sync = None;
        drop(model);
        self.render();
    }

    fn sync_failed(&self, problem: Problem) {
        let mut model = self.model.borrow_mut();
        model.phase = Phase::Home;
        model.sync = None;
        if !model.cancel_requested {
            model.error = Some(problem);
        }
        drop(model);
        self.render();
    }

    async fn sync(
        self: &Rc<Self>,
        name: String,
        run: u64,
        final_stage: SyncShown,
    ) -> Result<(), Failure> {
        let on_event = latest_on_ui(move |app, event: SyncEvent| {
            app.apply_sync_event(event, run, final_stage)
        });
        let state = self.state.clone();
        on_core(async move { commands::sync_profile(&state, name, on_event).await }).await
    }

    fn apply_sync_event(&self, event: SyncEvent, run: u64, final_stage: SyncShown) {
        let mut model = self.model.borrow_mut();
        if model.sync_run != run {
            return;
        }
        match event {
            SyncEvent::Started => {
                model.meter = RateMeter::new();
                model.sync = Some(SyncView {
                    stage: SyncShown::Planning,
                    files_done: 0,
                    files_total: 0,
                    bytes_done: 0,
                    bytes_total: 0,
                    current_path: None,
                    bytes_per_second: None,
                    seconds_left: None,
                });
            }
            SyncEvent::Progress(progress) => {
                let SyncProgress {
                    stage,
                    files_done,
                    files_total,
                    bytes_done,
                    bytes_total,
                    current_path,
                } = progress;
                let (bytes_per_second, seconds_left) = if stage == SyncStage::Downloading {
                    model.meter.sample(bytes_done, bytes_total)
                } else {
                    (None, None)
                };
                model.sync = Some(SyncView {
                    stage: match stage {
                        SyncStage::Planning => SyncShown::Planning,
                        SyncStage::Downloading => SyncShown::Downloading,
                        SyncStage::Done => SyncShown::Done,
                    },
                    files_done,
                    files_total,
                    bytes_done,
                    bytes_total,
                    current_path,
                    bytes_per_second,
                    seconds_left,
                });
            }
            SyncEvent::Finished => {
                if let Some(sync) = model.sync.as_mut() {
                    sync.stage = final_stage;
                    sync.files_total = 0;
                    sync.bytes_total = 0;
                    sync.current_path = None;
                    sync.bytes_per_second = None;
                    sync.seconds_left = None;
                }
            }
        }
        drop(model);
        self.render();
    }

    async fn repair_build(self: &Rc<Self>, name: String, step: RepairStep) {
        let run = {
            let mut model = self.model.borrow_mut();
            if model.phase != Phase::Home || model.busy {
                return;
            }
            model.selected = Some(name.clone());
            model.error = None;
            model.sync_run += 1;
            model.meter = RateMeter::new();
            model.phase = Phase::Syncing;
            model.sync = None;
            model.cancel_requested = false;
            model.sync_run
        };
        self.render();
        let current = |app: &App| app.model.borrow().sync_run == run;
        if let RepairStep::CheckFiles = step {
            let state = self.state.clone();
            let target = name.clone();
            let discarded =
                on_core(async move { commands::repair_build(&state, target).await }).await;
            if !current(self) {
                return;
            }
            if let Err(message) = discarded {
                self.sync_failed(Problem::plain(message));
                return;
            }
        }
        if self.model.borrow().cancel_requested {
            self.back_home();
            return;
        }
        let synced = self.sync(name.clone(), run, SyncShown::Done).await;
        if !current(self) {
            return;
        }
        if let Err(failure) = synced {
            self.sync_failed(Problem::from_failure(
                failure,
                RetryAction::ResumeRepair(name),
            ));
            return;
        }
        self.model.borrow_mut().stale.retain(|stale| stale != &name);
        self.back_home();
        self.spawn(|app| async move { app.refresh_catalogue().await });
    }

    async fn cancel_sync(self: &Rc<Self>) {
        {
            let mut model = self.model.borrow_mut();
            if model.cancel_requested {
                return;
            }
            model.cancel_requested = true;
        }
        self.render();
        commands::cancel_sync(&self.state);
    }

    async fn stop_game(self: &Rc<Self>) {
        let state = self.state.clone();
        if let Err(message) = on_core(async move { commands::stop(&state).await }).await {
            self.model.borrow_mut().error = Some(Problem::plain(message));
            self.render();
        }
    }

    fn open_console(self: &Rc<Self>) {
        if let Some(view) = self.console.borrow().as_ref() {
            view.raise();
            return;
        }
        let accent = palette::hex(self.window.global::<Theme>().get_primary());
        let view = match ConsoleView::new(self.state.game_log.clone(), accent) {
            Ok(view) => view,
            Err(error) => {
                tracing::error!(%error, "окно консоли не открылось");
                self.model.borrow_mut().error =
                    Some(Problem::plain("Не удалось открыть консоль игры"));
                self.render();
                return;
            }
        };
        self.dress_console(&view);
        self.bind_console(&view);
        if let Err(error) = view.show() {
            tracing::error!(%error, "окно консоли не показалось");
            return;
        }
        *self.console.borrow_mut() = Some(view);
    }

    fn bind_console(self: &Rc<Self>, view: &Rc<ConsoleView>) {
        let store = view.window().global::<ConsoleStore>();
        let weak = Rc::downgrade(self);
        store.on_close(move || {
            if let Some(app) = weak.upgrade()
                && let Some(view) = app.console.borrow_mut().take()
            {
                view.close();
            }
        });
        let weak = Rc::downgrade(self);
        store.on_copy(move || {
            if let Some(app) = weak.upgrade() {
                let text = app
                    .console
                    .borrow()
                    .as_ref()
                    .map(|view| view.visible_text());
                if let Some(text) = text
                    && app.copy_text(text)
                    && let Some(view) = app.console.borrow().as_ref()
                {
                    view.mark_copied();
                }
            }
        });
        let weak = Rc::downgrade(self);
        view.window().global::<LogPick>().on_copy(move || {
            if let Some(app) = weak.upgrade() {
                let text = app.console.borrow().as_ref().map(|view| view.picked_text());
                if let Some(text) = text {
                    app.copy_text(text);
                }
            }
        });
        let weak = Rc::downgrade(self);
        store.on_open_logs(move || {
            if let Some(app) = weak.upgrade() {
                app.spawn(|app| async move {
                    let state = app.state.clone();
                    let result =
                        on_core(async move { commands::open_game_logs(&state).await }).await;
                    app.console_outcome(result);
                });
            }
        });
        let weak = Rc::downgrade(self);
        store.on_stop(move || {
            if let Some(app) = weak.upgrade() {
                app.spawn(|app| async move {
                    let state = app.state.clone();
                    let result = on_core(async move { commands::stop(&state).await }).await;
                    app.console_outcome(result);
                });
            }
        });
        let weak = Rc::downgrade(view);
        view.window().window().on_close_requested(move || {
            if weak.upgrade().is_some() {
                with_app(|app| {
                    app.console.borrow_mut().take();
                });
            }
            slint::CloseRequestResponse::HideWindow
        });
    }

    fn console_outcome(&self, result: Result<(), String>) {
        if let Some(view) = self.console.borrow().as_ref() {
            match result {
                Ok(()) => view.clear_trouble(),
                Err(message) => view.trouble(message),
            }
        }
    }

    fn copy_text(&self, text: String) -> bool {
        let mut clipboard = self.clipboard.borrow_mut();
        if clipboard.is_none() {
            match arboard::Clipboard::new() {
                Ok(opened) => *clipboard = Some(opened),
                Err(error) => {
                    tracing::warn!(%error, "буфер обмена недоступен");
                    return false;
                }
            }
        }
        let Some(clipboard) = clipboard.as_mut() else {
            return false;
        };
        match clipboard.set_text(text) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(%error, "текст не попал в буфер обмена");
                false
            }
        }
    }

    async fn send_launcher_log(self: &Rc<Self>) {
        {
            let mut model = self.model.borrow_mut();
            if matches!(model.report, LogReport::Sending) {
                return;
            }
            model.report = LogReport::Sending;
        }
        self.render();
        let state = self.state.clone();
        let result = on_core(async move { commands::send_launcher_log(&state).await }).await;
        self.model.borrow_mut().report = match result {
            Ok(message) => LogReport::Sent(message),
            Err(message) => LogReport::Failed(message),
        };
        self.render();
    }

    async fn open_launcher_logs(self: &Rc<Self>) {
        let state = self.state.clone();
        if let Err(message) =
            on_core(async move { commands::open_launcher_logs(&state).await }).await
        {
            self.model.borrow_mut().error = Some(Problem::plain(message));
            self.render();
        }
    }

    fn game_exited(self: &Rc<Self>, exit: GameExit) {
        let running = self.model.borrow().running_session;
        self.model.borrow_mut().last_exit = Some(exit.clone());
        if running == Some(exit.session) {
            self.spawn(move |app| async move { app.settle_exit(exit).await });
        }
    }

    async fn settle_exit(self: &Rc<Self>, exit: GameExit) {
        self.window.window().set_minimized(false);
        {
            let mut model = self.model.borrow_mut();
            model.running_session = None;
            if model.phase == Phase::Running {
                model.phase = Phase::Home;
            }
        }
        self.render();
        if exit.code == 0 || exit.stopped {
            return;
        }
        let Some(tail) = commands::crash_preview(&self.state, exit.session) else {
            return;
        };
        if self.model.borrow().phase != Phase::Home || self.model.borrow().busy {
            return;
        }
        scene::freeze_backdrop(&self.window, MODAL_FROST);
        let mut model = self.model.borrow_mut();
        let build = model.builds.iter().find(|build| build.name == exit.build);
        self.window.global::<LogPick>().invoke_clear();
        model.crash = Some(Crash {
            session: exit.session,
            code: exit.code,
            log: tail,
            loader: build
                .and_then(|build| build.loader.clone())
                .unwrap_or_default(),
            version: build
                .and_then(|build| build.minecraft.clone())
                .unwrap_or_default(),
            build: exit.build,
        });
        model.crash_open = true;
        model.crash_sent = None;
        model.crash_error = None;
        drop(model);
        self.render();
    }

    fn dismiss_crash(&self) {
        {
            let mut model = self.model.borrow_mut();
            model.crash_open = false;
            model.crash = None;
            model.crash_error = None;
            model.crash_sent = None;
        }
        self.render();
        self.window.invoke_refocus();
    }

    async fn send_crash(self: &Rc<Self>) {
        let report = {
            let mut model = self.model.borrow_mut();
            if !model.crash_open || model.crash_sending || model.crash_sent.is_some() {
                return;
            }
            let Some(crash) = model.crash.as_ref() else {
                return;
            };
            let report = (
                crash.build.clone(),
                crash.version.clone(),
                crash.loader.clone(),
                crash.code,
                crash.session,
                crash.text(),
            );
            model.crash_sending = true;
            report
        };
        self.render();
        let state = self.state.clone();
        let (build, version, loader, code, session, preview) = report;
        let result = on_core(async move {
            commands::report_crash(&state, build, version, loader, code, session, preview).await
        })
        .await;
        {
            let mut model = self.model.borrow_mut();
            model.crash_sending = false;
            if model.crash.as_ref().map(|crash| crash.session) != Some(session) {
                drop(model);
                self.render();
                return;
            }
            match result {
                Ok(message) => {
                    model.crash_sent = Some(message);
                    model.crash_error = None;
                }
                Err(message) => model.crash_error = Some(message),
            }
        }
        self.render();
    }

    fn copy_crash_picked(&self) {
        let pick = self.window.global::<LogPick>();
        let text = self.model.borrow().crash.as_ref().map(|crash| {
            console::picked_rows(pick.get_anchor(), pick.get_focus())
                .filter_map(|row| crash.log.get(row))
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });
        if let Some(text) = text {
            self.copy_text(text);
        }
    }

    fn copy_crash(&self) {
        let text = self.model.borrow().crash.as_ref().map(Crash::text);
        if let Some(text) = text {
            self.copy_text(text);
        }
    }

    fn render(&self) {
        let model = self.model.borrow();
        let store = self.store();
        store.set_phase(model.phase);
        store.set_busy(model.busy);

        render_sync(&store, &model);

        store.set_error_shown(model.error.is_some());
        if let Some(error) = &model.error {
            store.set_error_message(error.message.clone().into());
            store.set_error_retry(error.retry.is_some());
        }
        let (report, report_message) = match &model.report {
            LogReport::Idle => (Report::Idle, String::new()),
            LogReport::Sending => (Report::Sending, String::new()),
            LogReport::Sent(message) => (Report::Sent, message.clone()),
            LogReport::Failed(message) => (Report::Failed, message.clone()),
        };
        store.set_report(report);
        store.set_report_message(report_message.into());
        store.set_crash_open(model.crash_open);
        if let Some(crash) = &model.crash {
            store.set_crash_code(crash.code.to_string().into());
            replace_rows(
                &self.lists.crash_log,
                crash
                    .log
                    .iter()
                    .map(|line| LogRow {
                        text: line.text.clone().into(),
                        level: level_index(line.level),
                    })
                    .collect(),
            );
        } else {
            replace_rows(&self.lists.crash_log, Vec::new());
            store.set_crash_code("".into());
        }
        store.set_crash_sending(model.crash_sending);
        store.set_crash_sent(model.crash_sent.clone().unwrap_or_default().into());
        store.set_crash_trouble(model.crash_error.clone().unwrap_or_default().into());
        drop(model);
        self.render_universe();
    }
}

fn render_sync(store: &Store<'_>, model: &ModelState) {
    let sync = model.sync.as_ref();
    let stage = sync.map(|sync| sync.stage).unwrap_or(SyncShown::Planning);
    store.set_sync_stage(
        match stage {
            SyncShown::Planning => "Проверяем файлы на диске",
            SyncShown::Downloading => "Скачиваем файлы",
            SyncShown::Updating => sync
                .and_then(|view| view.current_path.as_deref())
                .unwrap_or("Проверяем версию лаунчера"),
            SyncShown::Done => "Установлено",
            SyncShown::Launching => "Проверяю файлы и запускаю игру",
        }
        .into(),
    );
    store.set_cancelling(model.cancel_requested);
    store.set_sync_cancellable(!matches!(stage, SyncShown::Updating | SyncShown::Launching));
    store.set_sync_build(model.selected.clone().unwrap_or_default().into());
    let fraction = sync
        .filter(|sync| sync.bytes_total > 0)
        .map(|sync| sync.bytes_done as f32 / sync.bytes_total as f32)
        .unwrap_or(0.0);
    store.set_sync_fraction(fraction);
    let amount = match sync {
        Some(sync) if sync.stage == SyncShown::Planning && sync.files_total > 0 => {
            format!(
                "Проверено файлов: {} из {}",
                sync.files_done, sync.files_total
            )
        }
        Some(sync) if sync.stage != SyncShown::Launching && sync.bytes_total > 0 => {
            format!(
                "{} / {}",
                format::bytes(sync.bytes_done),
                format::bytes(sync.bytes_total)
            )
        }
        Some(sync) if sync.stage == SyncShown::Downloading => "Всё уже скачано".into(),
        _ => "Подготовка…".into(),
    };
    store.set_sync_amount(amount.into());
    store.set_sync_files(
        sync.filter(|sync| sync.stage == SyncShown::Downloading && sync.files_total > 0)
            .map(|sync| {
                format!(
                    "{} / {} {}",
                    sync.files_done,
                    sync.files_total,
                    format::plural(sync.files_total as i64, "файл", "файла", "файлов")
                )
            })
            .unwrap_or_default()
            .into(),
    );
    store.set_sync_speed(
        sync.and_then(|sync| sync.bytes_per_second)
            .filter(|speed| *speed > 0.0)
            .map(format::speed)
            .unwrap_or_default()
            .into(),
    );
    store.set_sync_left(
        sync.and_then(|sync| sync.seconds_left)
            .filter(|left| *left > 0.0)
            .map(format::time_left)
            .unwrap_or_default()
            .into(),
    );
    store.set_sync_path(
        sync.and_then(|sync| sync.current_path.clone())
            .unwrap_or_default()
            .into(),
    );
}

struct Block {
    reason: String,
}

const LOCKED_FALLBACK: &str = "Доступ к этой сборке выдаётся вручную";

fn block_of(build: &BuildDto) -> Option<Block> {
    if build.locked {
        let reason = build
            .lock_reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .unwrap_or(LOCKED_FALLBACK);
        return Some(Block {
            reason: reason.to_string(),
        });
    }
    if !build.available {
        return Some(Block {
            reason: "Эта сборка не собрана для твоей системы".into(),
        });
    }
    None
}
