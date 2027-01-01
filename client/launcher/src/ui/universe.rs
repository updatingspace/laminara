//! Behaviour of the "Сумерки" interface on top of the launcher flows.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use laminara_core::features::FeatureSelection;
use laminara_core::hostmem;
use laminara_core::identity::{Activity, DeviceResult, IdentityError, LoginIntent, SkinOrigin};
use laminara_core::launch::JoinTarget;
use laminara_core::proto::core::v1::FeatureModel;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use super::scene::replace_rows;
use super::{Account, App, Problem, RepairStep, RetryAction, block_of, latest_on_ui};
use crate::commands::{self, BuildDto, DEMO, LaunchPlan, Opened};
use crate::runtime::on_core;
use crate::service::{self, Player, Project, SkinSaved, SkinSource, Trouble};
use crate::setup::AppState;
use crate::universe::album::{self, Album};
use crate::universe::avatar::Avatar;
use crate::universe::backdrop::{self, Size};
use crate::universe::prefs::{Prefs, ProjectPrefs};
use crate::universe::rules::{self, PRESETS, TOGGLES};
use crate::universe::skin::{self, Skin};
use crate::universe::{reduced, shaders};
use crate::{
    Day, LoginStep, Page, Person, Phase, Photo, Preset, Switchable, Universe as Shown, World,
    accounts, format,
};

const ALBUM_EVERY: Duration = Duration::from_secs(60);
const FRAME: Duration = Duration::from_millis(16);
const RESIZE_PAUSE: Duration = Duration::from_millis(60);
/// From the header to the first row, and from one row to the next.
const ROW_FIRST: f32 = 50.0;
const ROW_STEP: f32 = 51.0;
const CLOSE_MS: i64 = 190;
const CHOOSE_MS: i64 = 260;
const BUNDLED_PACK: &str = "Complementary Reimagined";
const ICONS: [&str; 6] = ["sunset", "finik", "hall", "ice", "winter", "eclipse"];

/// How the system frames the next window that is created.
#[derive(Clone, Copy, PartialEq)]
pub enum Frame {
    /// The log window: the usual title bar.
    Plain,
    /// The start window: no title bar at all.
    Bare,
    /// The main window draws under a transparent title bar.
    Open,
}

thread_local! {
    static NEXT: Cell<Frame> = const { Cell::new(Frame::Plain) };
}

pub fn next_window(frame: Frame) {
    NEXT.set(frame);
}

pub fn select_backend() -> Result<(), slint::PlatformError> {
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .with_winit_window_attributes_hook(|attributes| match NEXT.replace(Frame::Plain) {
            Frame::Plain => attributes,
            Frame::Bare => attributes.with_resizable(false),
            Frame::Open => {
                #[cfg(target_os = "macos")]
                let attributes = {
                    use slint::winit_030::winit::platform::macos::WindowAttributesExtMacOS;
                    attributes
                        .with_titlebar_transparent(true)
                        .with_title_hidden(true)
                        .with_fullsize_content_view(true)
                };
                attributes
            }
        })
        .select()
}

struct Attempt {
    ticket: u64,
    device_code: String,
    page: String,
    qr: bool,
}

struct Editor {
    project: String,
    model: Option<FeatureModel>,
    selection: FeatureSelection,
    graphics: bool,
    memory: Vec<u32>,
    saved: Choice,
    now: Choice,
    packs: Vec<String>,
}

#[derive(Clone, PartialEq)]
struct Choice {
    bits: u8,
    custom_bits: Option<u8>,
    custom_active: bool,
    /// `None` follows the effects.
    memory: Option<u32>,
    pack: Option<String>,
}

impl Choice {
    fn from_project(bits: u8, prefs: ProjectPrefs) -> Self {
        let custom_active = rules::preset_of(bits).is_none()
            || (prefs.custom_active && prefs.custom_bits == Some(bits));
        Self {
            bits,
            custom_bits: if custom_active {
                Some(bits)
            } else {
                prefs
                    .custom_bits
                    .filter(|&saved| saved < 1 << TOGGLES.len())
            },
            custom_active,
            memory: prefs.memory_gib,
            pack: prefs.shader,
        }
    }

    fn prefs(&self) -> ProjectPrefs {
        ProjectPrefs {
            memory_gib: self.memory,
            shader: self.pack.clone(),
            custom_bits: self.custom_bits,
            custom_active: self.custom_active,
        }
    }

    fn use_custom(&mut self, bits: u8) {
        self.bits = bits;
        self.custom_bits = Some(bits);
        self.custom_active = true;
    }

    fn pick(&mut self, index: usize) {
        if let Some(preset) = PRESETS.get(index) {
            self.bits = preset.bits;
            self.custom_active = false;
        } else if index == PRESETS.len() {
            self.use_custom(self.custom_bits.unwrap_or(self.bits));
        }
    }

    fn flip(&mut self, index: usize) {
        if index < TOGGLES.len() {
            self.use_custom(self.bits ^ (1 << index));
        }
    }
}

enum Settings {
    Closed,
    Loading,
    Failed(String),
    Ready(Box<Editor>),
}

enum Stats {
    Waiting,
    Ready(Option<Activity>),
    Failed(String),
}

#[derive(Clone)]
struct Draft {
    skin: Skin,
    slim: bool,
    origin: SkinOrigin,
    changed: bool,
}

#[derive(Clone)]
enum Act {
    SignOut,
    Play,
    KeepPreset(String),
    ChoosePreset(String),
    OpenSettings,
    StopGame,
    ChooseAccount(String, i32),
}

struct Dialog {
    title: String,
    text: String,
    actions: Vec<(String, Act)>,
}

struct State {
    page: Page,
    /// Where to return after adding an account.
    returning: Option<Page>,
    confirming: bool,
    projects: Vec<Project>,
    trouble: Option<String>,
    signed_out: bool,
    prefs: Prefs,
    album: Album,
    photo: usize,
    album_checked: Option<Instant>,
    login: Option<Attempt>,
    login_ticket: u64,
    login_code: String,
    login_status: String,
    login_notice: String,
    restore_available: bool,
    login_qr: bool,
    qr: Image,
    accounts_open: bool,
    settings: Settings,
    settings_ticket: u64,
    choosing_for_play: bool,
    settings_status: String,
    player: Player,
    draft: Option<Draft>,
    skin_ticket: u64,
    skin_busy: bool,
    skin_status: String,
    profile_status: String,
    stats: Stats,
    stats_ticket: u64,
    dialog: Option<Dialog>,
    care: Option<String>,
    faces: HashMap<String, Image>,
    /// Worlds and amounts the player has already been warned about.
    warned: HashSet<(String, u32)>,
}

/// Rows are replaced in place: a click must not rebuild the control it came from.
#[derive(Default)]
struct Rows {
    presets: Rc<VecModel<Preset>>,
    comfort: Rc<VecModel<Switchable>>,
    looks: Rc<VecModel<Switchable>>,
    week: Rc<VecModel<Day>>,
}

pub struct Universe {
    rows: Rows,
    state: RefCell<State>,
    installed: Option<u32>,
    avatar: RefCell<Avatar>,
    avatar_timer: slint::Timer,
    avatar_seen: Cell<Option<Instant>>,
    dragged: Cell<Option<Instant>>,
    stage: Cell<(f32, f32, f32)>,
    window: Cell<(f32, f32)>,
    resize_timer: slint::Timer,
    painted: RefCell<Option<Painted>>,
    paint_ticket: Cell<u64>,
    turn: Cell<i32>,
}

#[derive(Clone, PartialEq)]
struct Painted {
    welcome: bool,
    photo: String,
    size: Size,
}

impl Universe {
    pub fn new(state: &AppState) -> Self {
        let player = Player::unknown(false);
        let avatar = Avatar::new(&player.skin, player.slim, reduced::motion());
        // Half a gigabyte is often reserved by hardware, so round.
        let installed = hostmem::total_mb().map(|total| ((total + 512) / 1024).max(1));
        #[cfg(feature = "demo")]
        let installed = std::env::var("UNIVERSE_DEMO_GIB")
            .ok()
            .and_then(|value| value.parse().ok())
            .or(installed);
        Universe {
            rows: Rows::default(),
            state: RefCell::new(State {
                page: Page::Welcome,
                returning: None,
                confirming: false,
                projects: Vec::new(),
                trouble: None,
                signed_out: true,
                prefs: Prefs::open(&state.data_dir),
                album: Album::open(&state.data_dir),
                photo: 0,
                album_checked: None,
                login: None,
                login_ticket: 0,
                login_code: String::new(),
                login_status: String::new(),
                login_notice: String::new(),
                restore_available: false,
                login_qr: false,
                qr: Image::default(),
                accounts_open: false,
                settings: Settings::Closed,
                settings_ticket: 0,
                choosing_for_play: false,
                settings_status: String::new(),
                player,
                draft: None,
                skin_ticket: 0,
                skin_busy: false,
                skin_status: String::new(),
                profile_status: String::new(),
                stats: Stats::Waiting,
                stats_ticket: 0,
                dialog: None,
                care: None,
                faces: HashMap::new(),
                warned: HashSet::new(),
            }),
            installed,
            avatar: RefCell::new(avatar),
            avatar_timer: slint::Timer::default(),
            avatar_seen: Cell::new(None),
            dragged: Cell::new(None),
            stage: Cell::new((0.0, 0.0, 0.0)),
            window: Cell::new((0.0, 0.0)),
            resize_timer: slint::Timer::default(),
            painted: RefCell::new(None),
            paint_ticket: Cell::new(0),
            turn: Cell::new(0),
        }
    }
}

/// The world remembered for this account, or the first one it can start.
fn choose_world(
    prefs: &Prefs,
    account: &str,
    projects: &[Project],
    builds: &[BuildDto],
) -> Option<String> {
    let known = |id: &str| projects.iter().any(|project| project.id == id);
    prefs
        .selected(account)
        .filter(|id| known(id))
        .map(str::to_string)
        .or_else(|| {
            builds
                .iter()
                .find(|build| block_of(build).is_none())
                .or(builds.first())
                .map(|build| build.name.clone())
        })
}

fn qr_picture(text: &str) -> Option<Image> {
    let code = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let side = code.size() as u32;
    let picture = image::RgbaImage::from_fn(side, side, |x, y| {
        let dark = code.get_module(x as i32, y as i32);
        image::Rgba(if dark { [0, 0, 0, 255] } else { [255; 4] })
    });
    Some(skin::to_image(&picture))
}

fn duration(minutes: u32) -> String {
    match (minutes / 60, minutes % 60) {
        (0, minutes) => format!("{minutes} мин"),
        (hours, 0) => format!("{hours} ч"),
        (hours, minutes) => format!("{hours} ч {minutes} мин"),
    }
}

fn spoken_online(online: Option<i64>) -> String {
    match online {
        Some(online) => format!(
            "{online} {} онлайн",
            format::plural(online, "игрок", "игрока", "игроков")
        ),
        None => "Нет данных об онлайне".into(),
    }
}

fn list<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

impl App {
    fn shown(&self) -> Shown<'_> {
        self.window.global::<Shown>()
    }

    pub(super) fn bind_universe(self: &Rc<Self>) {
        let shown = self.shown();
        let rows = &self.universe.rows;
        shown.set_presets(rows.presets.clone().into());
        shown.set_comfort(rows.comfort.clone().into());
        shown.set_looks(rows.looks.clone().into());
        shown.set_week(rows.week.clone().into());
        shown.set_demo(DEMO);
        shown.set_shadow(backdrop::shadow());
        let channel = match laminara_core::update::CHANNEL {
            "preview" => " Preview",
            _ => "",
        };
        shown.set_engine(
            format!(
                "Лаунчер {}{channel} · Laminara {}",
                crate::preload::VERSION,
                env!("LAMINARA_VERSION")
            )
            .into(),
        );
        shown.set_commit(env!("UNIVERSE_ENGINE_COMMIT").into());
        shown.set_note(
            if DEMO {
                "Демонстрация · Аккаунты, миры и числа вымышлены"
            } else {
                ""
            }
            .into(),
        );
        tracing::info!(
            commit = env!("UNIVERSE_COMMIT"),
            "Updating Universe interface"
        );
        macro_rules! on {
            ($setter:ident, |$app:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                shown.$setter(move |$($arg),*| {
                    if let Some($app) = weak.upgrade() {
                        $body;
                    }
                });
            }};
        }
        on!(on_open, |app, page| app.open_page(page));
        on!(on_resized, |app, width, height| app.resized(width, height));
        on!(on_show_photo, |app, index| app.show_photo(index as isize));
        on!(on_step_photo, |app, by| {
            let current = app.universe.state.borrow().photo as isize;
            app.show_photo(current + by as isize)
        });
        on!(on_show_origin, |app| {
            let origin = app.universe.state.borrow().album.origin().unwrap_or(0);
            app.show_photo(origin as isize)
        });

        on!(on_toggle_accounts, |app| {
            commands::record_activity(&app.state);
            app.universe.state.borrow_mut().accounts_open = true;
            app.spawn(|app| async move { app.refresh_characters().await });
            app.render()
        });
        on!(on_close_accounts, |app| app.close_accounts());
        on!(on_choose_account, |app, handle, place| app.spawn(
            move |app| async move { app.choose_account(handle.into(), place).await }
        ));
        on!(on_sign_out, |app| {
            app.close_accounts();
            app.ask(
                "Выйти из UpdSpace ID?",
                "На этом устройстве завершится вход для всех подтверждённых персонажей этого ID. Персонажи и прогресс на сервере сохранятся.",
                vec![("Выйти".into(), Act::SignOut)],
            );
        });
        on!(on_add_account, |app| app.add_account());
        on!(on_open_cabinet, |app| {
            app.close_accounts();
            app.open_site("https://universe.updspace.com/account");
        });
        on!(on_open_data_notice, |app| app.open_site("https://universe.updspace.com/#data"));

        on!(on_begin_login, |app, qr| app
            .spawn(move |app| async move { app.begin_login(qr).await }));
        on!(on_retry_restore, |app| app.spawn(|app| async move {
            if !app.universe.state.borrow().restore_available || !app.begin_account_operation() {
                return;
            }
            app.render();
            app.continue_startup().await;
            app.end_account_operation();
        }));
        on!(on_open_approval, |app| app.open_approval());
        on!(on_cancel_login, |app| app.cancel_login());

        on!(on_choose_world, |app, id| app.choose_world(id.into()));
        on!(on_about_world, |app, id| app.about_world(&id));
        on!(on_reload_worlds, |app| app
            .spawn(|app| async move { app.reload_worlds().await }));
        on!(on_stop_game, |app| app.ask(
            "Завершить игру?",
            "Игра закроется сразу, без выхода из мира. Лучше выйти через меню игры.",
            vec![("Завершить".into(), Act::StopGame)],
        ));

        on!(on_pick_preset, |app, index| app
            .edit(|choice| choice.pick(index as usize)));
        on!(on_flip, |app, index| app
            .edit(|choice| choice.flip(index as usize)));
        on!(on_set_ram, |app, amount| app
            .edit(|choice| choice.memory = Some(amount.max(1) as u32)));
        on!(on_auto_ram, |app| app.edit(|choice| choice.memory = None));
        on!(on_take_advice, |app| app.take_advice());
        on!(on_pick_shader, |app, index| app.pick_shader(index as usize));
        on!(on_add_pack, |app| app
            .spawn(|app| async move { app.add_pack().await }));
        on!(on_open_packs, |app| app.open_packs());
        on!(on_undo_settings, |app| {
            if let Settings::Ready(editor) = &mut app.universe.state.borrow_mut().settings {
                editor.now = editor.saved.clone();
            }
            app.render()
        });
        on!(on_save_settings, |app| app.save_settings(false));
        on!(on_save_and_play, |app| app.save_settings(true));
        on!(on_reload_settings, |app| app
            .spawn(|app| async move { app.load_settings().await }));

        on!(on_open_care, |app| {
            commands::record_activity(&app.state);
            app.universe.state.borrow_mut().care = Some(String::new());
            app.render()
        });
        on!(on_close_care, |app| {
            app.universe.state.borrow_mut().care = None;
            app.render();
            app.window.invoke_refocus()
        });
        on!(on_check_files, |app| app.check_files());
        on!(on_tidy, |app| app
            .spawn(|app| async move { app.tidy().await }));
        on!(on_flip_console, |app| {
            let wanted = !app.state.core.game_console();
            if let Err(message) = commands::set_game_console(&app.state, wanted) {
                app.universe.state.borrow_mut().care = Some(message);
            }
            app.render()
        });
        on!(on_pick_install_dir, |app| app
            .spawn(|app| async move { app.pick_install_dir().await }));

        on!(on_stage_size, |app, width, model, height| {
            app.universe.stage.set((width, model, height));
            app.paint_stage()
        });
        on!(on_turn, |app, degrees| {
            app.universe.avatar.borrow_mut().turn(degrees as f32);
            app.paint_avatar()
        });
        on!(on_grab, |app| {
            app.universe.avatar.borrow_mut().grab();
            app.universe.dragged.set(Some(Instant::now()))
        });
        on!(on_drag, |app, pixels| {
            let now = Instant::now();
            let passed = app
                .universe
                .dragged
                .replace(Some(now))
                .map_or(16.0, |last| now.duration_since(last).as_secs_f32() * 1000.0);
            app.universe.avatar.borrow_mut().drag(pixels, passed);
            app.paint_avatar()
        });
        on!(on_release, |app| {
            let rested = app
                .universe
                .dragged
                .take()
                .is_none_or(|last| last.elapsed() > Duration::from_millis(80));
            app.universe
                .avatar
                .borrow_mut()
                .release(rested || reduced::motion());
            app.pace_avatar()
        });
        on!(on_toggle_motion, |app| {
            {
                let mut avatar = app.universe.avatar.borrow_mut();
                avatar.paused = !avatar.paused;
            }
            app.render()
        });
        on!(on_reload_stats, |app| app
            .spawn(|app| async move { app.load_stats().await }));

        on!(on_edit_skin, |app| app.edit_skin());
        on!(on_pick_source, |app, index| {
            {
                let mut state = app.universe.state.borrow_mut();
                state.skin_ticket += 1;
                state.skin_busy = false;
                state.skin_status.clear();
            }
            app.shown().set_source(index);
            app.render()
        });
        on!(on_use_licence, |app| {
            let licensed = app.universe.state.borrow().player.licensed.clone();
            if let Some((link, slim)) = licensed {
                app.spawn(move |app| async move {
                    app.import_skin(SkinSource::Licence(link, slim)).await
                });
            }
        });
        on!(on_pick_png, |app| app
            .spawn(|app| async move { app.pick_png().await }));
        on!(on_look_up, |app, text| {
            let text = text.trim().to_string();
            let source = if app.shown().get_source() == 2 {
                SkinSource::Link(text)
            } else {
                SkinSource::Nickname(text)
            };
            app.spawn(move |app| async move { app.import_skin(source).await })
        });
        on!(on_set_slim, |app, slim| {
            if let Some(draft) = &mut app.universe.state.borrow_mut().draft
                && draft.slim != slim
            {
                draft.slim = slim;
                draft.changed = true;
            }
            app.dress_avatar();
            app.render()
        });
        on!(on_cancel_skin, |app| app.cancel_skin(""));
        on!(on_save_skin, |app| app
            .spawn(|app| async move { app.save_skin().await }));

        on!(on_dialog_act, |app| app.dialog_act(0));
        on!(on_dialog_act_second, |app| app.dialog_act(1));
        on!(on_close_dialog, |app| {
            app.universe.state.borrow_mut().dialog = None;
            app.render();
            app.window.invoke_refocus()
        });
        self.show_album();
    }

    // ---- Accounts and startup

    pub(super) async fn continue_startup(self: &Rc<Self>) {
        let epoch = self.model.borrow().epoch;
        let state = self.state.clone();
        let status = on_core(async move { commands::restore_session(&state).await }).await;
        if epoch != self.model.borrow().epoch {
            return;
        }
        match status {
            Ok(status) if status.signed_in => {
                self.universe.state.borrow_mut().restore_available = false;
                self.enter(Page::Home, None).await;
            }
            Ok(_) => self.greet("", false),
            Err(failure) => self.greet(&failure.message, failure.retry),
        }
    }

    /// The welcome screen for a launcher without an active login.
    fn greet(self: &Rc<Self>, notice: &str, retry: bool) {
        {
            let mut model = self.model.borrow_mut();
            model.epoch += 1;
            model.phase = Phase::Login;
            model.account = None;
            model.builds.clear();
            model.selected = None;
            model.players = None;
            model.error = None;
            let mut state = self.universe.state.borrow_mut();
            state.page = Page::Welcome;
            state.returning = None;
            state.projects.clear();
            state.trouble = None;
            state.accounts_open = false;
            state.faces.clear();
            state.login = None;
            state.login_notice = notice.into();
            state.restore_available = retry;
            state.player = Player::unknown(false);
            state.draft = None;
            state.dialog = None;
        }
        self.render();
        self.window.invoke_refocus();
    }

    /// Shows the account that has just become active. Everything arrives before
    /// the switch, so worlds of two accounts are never on screen together.
    async fn enter(self: &Rc<Self>, page: Page, place: Option<i32>) {
        let epoch = {
            let mut model = self.model.borrow_mut();
            model.epoch += 1;
            model.epoch
        };
        let state = self.state.clone();
        let (catalogue, player) =
            on_core(
                async move { futures::join!(service::catalogue(&state), service::player(&state)) },
            )
            .await;
        if epoch != self.model.borrow().epoch {
            return;
        }
        let status = self.state.auth.status();
        commands::record_activity(&self.state);
        let account = Account {
            uuid: status.uuid.unwrap_or_default(),
            name: status.username.unwrap_or_default(),
        };
        let same_page = self.universe.state.borrow().page == page;
        {
            let mut model = self.model.borrow_mut();
            let mut state = self.universe.state.borrow_mut();
            let (builds, projects, trouble) = match catalogue {
                Ok(found) => (found.builds, found.projects, None),
                Err(trouble) => (Vec::new(), Vec::new(), Some(trouble)),
            };
            state.signed_out = trouble == Some(Trouble::SignInAgain);
            state.trouble = trouble.map(Trouble::message);
            model.selected = choose_world(&state.prefs, &account.uuid, &projects, &builds);
            model.builds = builds;
            model.players = None;
            model.phase = Phase::Home;
            model.error = None;
            model.crash = None;
            model.crash_open = false;
            model.stale.clear();
            state.projects = projects;
            state.faces.insert(
                account.uuid.clone(),
                skin::portrait(&skin::face(&player.skin)),
            );
            state.player = player;
            state.draft = None;
            state.skin_ticket += 1;
            state.skin_busy = false;
            state.skin_status.clear();
            state.profile_status.clear();
            state.stats = Stats::Waiting;
            state.stats_ticket += 1;
            state.settings = Settings::Closed;
            state.choosing_for_play = false;
            state.settings_status.clear();
            state.page = page;
            state.returning = None;
            state.accounts_open = false;
            state.dialog = None;
            model.account = Some(account);
        }
        self.close_popups();
        self.move_identity(place.map(|place| (place, CHOOSE_MS)));
        self.dress_avatar();
        self.render();
        if !same_page || page == Page::Settings || page == Page::Profile {
            self.arrived(page);
        }
        self.spawn(|app| async move { app.refresh_players().await });
        self.spawn(|app| async move { app.refresh_album().await });
    }

    /// The face and the name slide up from the row they were in.
    fn move_identity(&self, from: Option<(i32, i64)>) {
        let shown = self.shown();
        let (place, time) = from.unwrap_or((0, 0));
        shown.set_identity_from(if time == 0 {
            0.0
        } else {
            ROW_FIRST + ROW_STEP * place as f32
        });
        shown.set_identity_time(time);
        shown.set_identity_turn(shown.get_identity_turn().wrapping_add(1));
    }

    fn close_accounts(&self) {
        if std::mem::take(&mut self.universe.state.borrow_mut().accounts_open) {
            self.move_identity(Some((0, CLOSE_MS)));
            self.render();
            self.window.invoke_refocus();
        }
    }

    fn close_popups(&self) {
        let shown = self.shown();
        shown.set_worlds_open(false);
        shown.set_notice_open(false);
    }

    async fn refresh_characters(self: &Rc<Self>) {
        let state = self.state.clone();
        let generation = state.auth.generation();
        let Some(characters) = on_core(async move { service::characters(&state).await }).await
        else {
            return;
        };
        if generation == self.state.auth.generation() && self.universe.state.borrow().accounts_open
        {
            self.universe.state.borrow_mut().player.characters = Some(characters);
            self.render();
        }
    }

    async fn choose_account(self: &Rc<Self>, uuid: String, place: i32) {
        if !self.begin_account_operation() {
            return;
        }
        self.render();
        let state = self.state.clone();
        let target = uuid.clone();
        let shared = self
            .universe
            .state
            .borrow()
            .player
            .characters
            .as_ref()
            .is_some_and(|list| !list.is_empty());
        let switched = on_core(async move {
            if shared {
                commands::switch_character(&state, &target).await
            } else {
                accounts::switch_account(&state, target).await.map(drop)
            }
        })
        .await;
        match switched {
            Ok(_) => {
                let page = self.universe.state.borrow().page;
                self.enter(page, Some(place)).await;
            }
            Err(message) => {
                self.close_accounts();
                self.ask(
                    "Профиль недоступен",
                    &message,
                    vec![("Повторить".into(), Act::ChooseAccount(uuid, place))],
                );
            }
        }
        self.end_account_operation();
    }

    async fn sign_out(self: &Rc<Self>) {
        if !self.begin_account_operation() {
            return;
        }
        self.render();
        let state = self.state.clone();
        let left = on_core(async move { service::sign_out(&state).await }).await;
        if let Err(message) = left {
            self.close_accounts();
            self.ask("Выйти не получилось", &message, vec![]);
            self.end_account_operation();
            return;
        }
        self.greet("", false);
        self.end_account_operation();
    }

    fn add_account(self: &Rc<Self>) {
        {
            let mut state = self.universe.state.borrow_mut();
            state.accounts_open = false;
            state.returning = Some(state.page);
            state.confirming = state.signed_out
                || state.player.characters.is_some()
                || accounts::needs_confirmation(&self.state);
            state.page = Page::Welcome;
            state.login_notice.clear();
            state.restore_available = false;
        }
        self.close_popups();
        self.move_identity(None);
        self.render();
        self.window.invoke_refocus();
    }

    // ---- Sign-in

    /// Drops the current attempt. The returned code should be cancelled remotely.
    fn drop_attempt(&self) -> Option<String> {
        let mut state = self.universe.state.borrow_mut();
        state.login_ticket += 1;
        state.login_code.clear();
        state.login_status.clear();
        state.qr = Image::default();
        state.login.take().map(|attempt| attempt.device_code)
    }

    fn end_login(self: &Rc<Self>, notice: &str) {
        if let Some(device_code) = self.drop_attempt()
            && !device_code.is_empty()
            && let Some(identity) = self.state.identity.clone()
        {
            crate::runtime::get().spawn(async move {
                if let Err(error) = identity.cancel(&device_code).await {
                    tracing::info!(%error, "отмена входа не дошла, запрос истечёт сам");
                }
            });
        }
        self.universe.state.borrow_mut().login_notice = notice.into();
        self.render();
    }

    fn cancel_login(self: &Rc<Self>) {
        let (waiting, returning) = {
            let mut state = self.universe.state.borrow_mut();
            (state.login.is_some(), state.returning.take())
        };
        match returning {
            Some(page) => {
                self.end_login("");
                self.universe.state.borrow_mut().page = page;
                self.render();
                self.window.invoke_refocus();
                self.arrived(page);
            }
            None if waiting => {
                self.end_login("Вход отменён.");
                self.window.invoke_refocus();
            }
            None => {}
        }
    }

    async fn begin_login(self: &Rc<Self>, qr: bool) {
        self.drop_attempt();
        let (ticket, intent) = {
            let mut state = self.universe.state.borrow_mut();
            state.login_notice.clear();
            state.restore_available = false;
            state.login_qr = qr;
            state.login_status = "Готовим запрос…".into();
            let ticket = state.login_ticket;
            state.login = Some(Attempt {
                ticket,
                device_code: String::new(),
                page: String::new(),
                qr,
            });
            let intent = if state.returning.is_some() && !state.confirming {
                LoginIntent::AddAccount
            } else {
                LoginIntent::Owner
            };
            (ticket, intent)
        };
        self.render();
        let Some(identity) = self.state.identity.clone() else {
            self.end_login("Вход через UpdSpace ID пока не подключён. Попробуй позже.");
            return;
        };
        let begun = {
            let identity = identity.clone();
            let state = self.state.clone();
            on_core(async move { commands::begin_login(&state, &identity, intent).await }).await
        };
        let current = |app: &App| {
            app.universe
                .state
                .borrow()
                .login
                .as_ref()
                .is_some_and(|attempt| attempt.ticket == ticket)
        };
        let session = match begun {
            Ok(session) => session,
            Err(IdentityError::LoginRequired) if intent == LoginIntent::AddAccount => {
                if current(self) {
                    self.universe.state.borrow_mut().confirming = true;
                    self.end_login("Подтверди вход на этом устройстве, затем добавь персонажа.");
                }
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "запрос на вход не создан");
                if current(self) {
                    self.end_login(if matches!(error, IdentityError::SlowDown) {
                        service::SLOW_DOWN
                    } else {
                        "Не удалось начать вход. Проверь соединение и повтори попытку."
                    });
                }
                return;
            }
        };
        if !current(self) {
            // Cancelled while the request was on its way.
            on_core(async move { identity.cancel(&session.device_code).await.ok() }).await;
            return;
        }
        {
            let mut state = self.universe.state.borrow_mut();
            state.login_code = session.comparison_code.clone();
            state.login_status = "Ждём подтверждения".into();
            if qr {
                state.qr = qr_picture(&session.verification_uri).unwrap_or_default();
            }
            if let Some(attempt) = &mut state.login {
                attempt.device_code = session.device_code.clone();
                attempt.page = session.verification_uri.clone();
            }
        }
        self.render();
        if !qr {
            self.open_approval();
        }

        let deadline = Instant::now() + Duration::from_secs(session.expires_in);
        let mut interval = Duration::from_secs(session.interval);
        let mut pause = interval;
        let mut retrying = false;
        loop {
            let wait = pause.min(deadline.saturating_duration_since(Instant::now()));
            on_core(async move { tokio::time::sleep(wait).await }).await;
            if !current(self) {
                return;
            }
            if Instant::now() >= deadline {
                self.end_login("Время входа истекло. Запроси новый код.");
                return;
            }
            let reply = {
                let (identity, code) = (identity.clone(), session.device_code.clone());
                on_core(async move { identity.result(&code).await }).await
            };
            if !current(self) {
                // The approval came after the cancellation: give the login back.
                if let Ok(DeviceResult::Approved { session }) = reply {
                    on_core(async move { identity.revoke(&session.launcher.access).await.ok() })
                        .await;
                }
                return;
            }
            match reply {
                Ok(DeviceResult::Pending) => {
                    if retrying {
                        retrying = false;
                        pause = interval;
                        self.universe.state.borrow_mut().login_status = "Ждём подтверждения".into();
                        self.render();
                    }
                }
                Ok(DeviceResult::Denied) => {
                    self.end_login("Вход отклонён. Можно начать заново.");
                    return;
                }
                Ok(DeviceResult::Cancelled) => {
                    self.end_login("Вход отменён.");
                    return;
                }
                Ok(DeviceResult::Expired) => {
                    self.end_login("Время входа истекло. Запроси новый код.");
                    return;
                }
                Ok(DeviceResult::Approved { session }) => {
                    self.complete_login(*session, intent).await;
                    return;
                }
                Err(IdentityError::SlowDown) => {
                    interval = (interval + Duration::from_secs(5)).min(Duration::from_secs(30));
                    pause = pause.max(interval);
                }
                Err(IdentityError::Unavailable(_)) => {
                    // Retry only this request up to its original deadline. Never
                    // create a replacement code behind the player's back.
                    pause = (pause * 2).min(Duration::from_secs(30));
                    retrying = true;
                    self.universe.state.borrow_mut().login_status =
                        "Нет ответа. Повторяем проверку…".into();
                    self.render();
                }
                Err(IdentityError::Conflict) => {
                    self.end_login("Подтверди текущий UpdSpace ID в браузере. Для смены ID сначала выйди из лаунчера.");
                    return;
                }
                Err(error) => {
                    tracing::warn!(%error, "состояние входа не получено");
                    self.end_login("Не удалось подтвердить вход. Запроси новый код.");
                    return;
                }
            }
        }
    }

    async fn complete_login(
        self: &Rc<Self>,
        session: laminara_core::identity::IssuedSession,
        intent: LoginIntent,
    ) {
        let returning = self.universe.state.borrow().returning;
        let same = self
            .model
            .borrow()
            .account
            .as_ref()
            .filter(|account| {
                intent == LoginIntent::AddAccount && account.uuid == session.account.uuid
            })
            .map(|account| account.name.clone());
        if let Some(name) = same {
            if let Some(identity) = self.state.identity.clone() {
                let access = session.launcher.access.clone();
                on_core(async move { identity.revoke(&access).await.ok() }).await;
            }
            self.drop_attempt();
            self.universe.state.borrow_mut().login_notice =
                format!("Персонаж {name} уже выбран. Выбери другого персонажа этого UpdSpace ID.");
            self.render();
            return;
        }
        if !self.begin_account_operation() {
            return;
        }
        self.universe.state.borrow_mut().login_status = "Вход подтверждён".into();
        self.render();
        let state = self.state.clone();
        let adopted = on_core(async move {
            let access = session.launcher.access.clone();
            let adopted = commands::adopt_session(&state, session, intent).await;
            if adopted.is_err()
                && let Some(identity) = &state.identity
                && let Err(error) = identity.revoke(&access).await
            {
                tracing::warn!(%error, "непринятый вход не отозван");
            }
            adopted
        })
        .await;
        self.drop_attempt();
        match adopted {
            Ok(()) => self.enter(returning.unwrap_or(Page::Home), None).await,
            Err(message) => {
                self.universe.state.borrow_mut().login_notice = message;
                self.render();
            }
        }
        self.end_account_operation();
    }

    fn open_site(self: &Rc<Self>, page: &'static str) {
        #[cfg(feature = "demo")]
        if super::script::running() {
            println!("site {page}");
            return;
        }
        self.spawn(move |app| async move {
            if on_core(commands::open_external(page.into())).await.is_err() {
                app.ask("Браузер не открылся", &format!("Открой {page} в браузере."), vec![]);
            }
        });
    }

    fn open_approval(self: &Rc<Self>) {
        let page = self
            .universe
            .state
            .borrow()
            .login
            .as_ref()
            .map(|attempt| attempt.page.clone())
            .filter(|page| !page.is_empty());
        let Some(page) = page else { return };
        #[cfg(feature = "demo")]
        if super::script::running() {
            return;
        }
        self.spawn(move |app| async move {
            if let Err(message) = on_core(commands::open_external(page)).await {
                tracing::warn!("{message}");
                app.universe.state.borrow_mut().login_notice =
                    "Браузер не открылся. Попробуй вход по QR-коду.".into();
                app.render();
            }
        });
    }

    // ---- Worlds

    fn open_page(self: &Rc<Self>, page: Page) {
        commands::record_activity(&self.state);
        {
            let mut state = self.universe.state.borrow_mut();
            if state.page == page || state.page == Page::Welcome {
                return;
            }
            state.page = page;
            state.choosing_for_play = false;
            state.draft = None;
            state.skin_ticket += 1;
            state.skin_busy = false;
            state.skin_status.clear();
            state.profile_status.clear();
        }
        self.close_popups();
        self.move_identity(None);
        self.dress_avatar();
        self.render();
        self.window.invoke_refocus();
        self.arrived(page);
    }

    fn arrived(self: &Rc<Self>, page: Page) {
        match page {
            Page::Settings => self.spawn(|app| async move { app.load_settings().await }),
            Page::Profile => self.spawn(|app| async move { app.load_stats().await }),
            Page::Home => self.spawn(|app| async move { app.refresh_album().await }),
            Page::Welcome => {}
        }
    }

    pub(super) fn focused(self: &Rc<Self>) {
        self.render();
        self.spawn(|app| async move { app.refresh_catalogue().await });
        self.spawn(|app| async move { app.refresh_players().await });
        if self.universe.state.borrow().page == Page::Home {
            self.spawn(|app| async move { app.refresh_album().await });
        }
    }

    pub(super) async fn refresh_catalogue(self: &Rc<Self>) {
        let epoch = {
            let model = self.model.borrow();
            if !matches!(model.phase, Phase::Home) || model.account.is_none() {
                return;
            }
            model.epoch
        };
        let state = self.state.clone();
        let found = on_core(async move { service::catalogue(&state).await }).await;
        let changed = {
            let mut model = self.model.borrow_mut();
            if epoch != model.epoch {
                return;
            }
            let mut state = self.universe.state.borrow_mut();
            match found {
                Ok(found) => {
                    let account = model
                        .account
                        .as_ref()
                        .map(|account| account.uuid.clone())
                        .unwrap_or_default();
                    let keep = model.selected.as_ref().is_some_and(|selected| {
                        found.projects.iter().any(|project| &project.id == selected)
                    });
                    model.builds = found.builds;
                    state.projects = found.projects;
                    state.trouble = None;
                    state.signed_out = false;
                    // The service answers again: its old complaint is over.
                    if matches!(
                        model.error,
                        Some(Problem {
                            retry: Some(RetryAction::Depart),
                            ..
                        })
                    ) {
                        model.error = None;
                    }
                    if !keep {
                        model.selected =
                            choose_world(&state.prefs, &account, &state.projects, &model.builds);
                    }
                    !keep
                }
                Err(trouble) => {
                    // A short outage keeps the list on screen. The start itself
                    // is checked again, so nothing opens without an answer.
                    state.signed_out = trouble == Trouble::SignInAgain;
                    if state.signed_out {
                        model.builds.clear();
                        model.selected = None;
                        state.projects.clear();
                    }
                    if state.projects.is_empty() {
                        state.trouble = Some(trouble.message());
                    }
                    false
                }
            }
        };
        if changed {
            self.world_changed();
        }
        self.render();
    }

    async fn reload_worlds(self: &Rc<Self>) {
        commands::record_activity(&self.state);
        if self.universe.state.borrow().signed_out {
            // The login has ended on the server: confirm it again.
            self.add_account();
            return;
        }
        if !self.begin_account_operation() {
            return;
        }
        self.render();
        self.refresh_catalogue().await;
        self.end_account_operation();
    }

    fn choose_world(self: &Rc<Self>, id: String) {
        commands::record_activity(&self.state);
        self.close_popups();
        self.window.invoke_refocus();
        {
            let mut model = self.model.borrow_mut();
            if model.selected.as_ref() == Some(&id) {
                return;
            }
            let account = model.account.as_ref().map(|account| account.uuid.clone());
            let mut state = self.universe.state.borrow_mut();
            if let Some(account) = account
                && let Err(error) = state.prefs.select(&account, &id)
            {
                tracing::warn!(%error, "выбор мира не запомнился");
            }
            model.selected = Some(id);
        }
        self.world_changed();
        self.render();
    }

    /// Nothing about the previous world may stay on screen.
    fn world_changed(self: &Rc<Self>) {
        self.close_popups();
        let page = {
            let mut state = self.universe.state.borrow_mut();
            state.stats = Stats::Waiting;
            state.stats_ticket += 1;
            state.settings = Settings::Closed;
            state.choosing_for_play = false;
            state.settings_status.clear();
            state.page
        };
        if matches!(page, Page::Settings | Page::Profile) {
            self.arrived(page);
        }
    }

    fn about_world(&self, id: &str) {
        commands::record_activity(&self.state);
        self.close_popups();
        let found = self
            .universe
            .state
            .borrow()
            .projects
            .iter()
            .find(|project| project.id == id)
            .map(|project| (project.title.clone(), project.about.clone()));
        if let Some((title, about)) = found {
            let text = if about.is_empty() {
                "Описание этого мира пока не добавлено.".into()
            } else {
                about
            };
            self.ask(&title, &text, vec![]);
        }
    }

    fn selected_project(&self) -> Option<Project> {
        let model = self.model.borrow();
        let selected = model.selected.as_ref()?;
        self.universe
            .state
            .borrow()
            .projects
            .iter()
            .find(|project| &project.id == selected)
            .cloned()
    }

    fn selected_build(&self) -> Option<BuildDto> {
        let model = self.model.borrow();
        let selected = model.selected.as_ref()?;
        model
            .builds
            .iter()
            .find(|build| &build.name == selected)
            .cloned()
    }

    /// The main button: reads the saved settings of this world, then starts it.
    pub(super) async fn depart(self: &Rc<Self>, warned: bool) {
        commands::record_activity(&self.state);
        let (Some(project), Some(build)) = (self.selected_project(), self.selected_build()) else {
            return;
        };
        let Some(installed) = self.universe.installed else {
            self.open_page(Page::Settings);
            return;
        };
        if !self.begin_account_operation() {
            return;
        }
        self.render();
        let effects = if build.has_features {
            let (state, id) = (self.state.clone(), project.id.clone());
            on_core(async move { service::features(&state, &id).await })
                .await
                .map(Some)
        } else {
            Ok(None)
        };
        self.end_account_operation();
        if self.model.borrow().selected.as_ref() != Some(&project.id) {
            return;
        }
        let effects = match effects {
            Ok(effects) => effects,
            Err(message) => {
                // An ended login needs a confirmation, not another try.
                self.refresh_catalogue().await;
                if !self.universe.state.borrow().signed_out {
                    self.model.borrow_mut().error = Some(Problem {
                        message,
                        retry: Some(RetryAction::Depart),
                    });
                }
                self.render();
                return;
            }
        };
        let bits = effects
            .as_ref()
            .map_or(0, |found| rules::read_bits(&found.model, &found.selection));
        let switches = effects
            .as_ref()
            .is_some_and(|found| rules::has_all_toggles(&found.model));
        let prefs = self.universe.state.borrow().prefs.project(&project.id);
        if switches && !self.universe.state.borrow().prefs.has_project(&project.id) {
            let current = rules::preset_of(bits).map_or("Свой набор", |i| PRESETS[i].name);
            self.ask(
                "Первый запуск на этом сервере",
                &format!(
                    "Сейчас выбран набор «{current}». Можно выбрать один из четырёх готовых наборов или собрать свой. Выбор сохранится на этом устройстве."
                ),
                vec![
                    ("Выбрать набор".into(), Act::ChoosePreset(project.id.clone())),
                    ("Оставить текущий".into(), Act::KeepPreset(project.id)),
                ],
            );
            return;
        }
        let amount = prefs
            .memory_gib
            .filter(|&amount| (1..=installed).contains(&amount))
            .unwrap_or_else(|| rules::suggested(&project.memory, bits, installed));
        let advice = rules::warning(&project.memory, bits, installed, amount);
        let mark = (project.id.clone(), amount);
        if DEMO {
            let mut text = format!(
                "Выбран сервер «{}». Для игры выделено {amount} ГБ ОЗУ. ",
                project.name
            );
            if !advice.is_empty() {
                text.push_str(advice);
                text.push(' ');
            }
            let (state, id) = (self.state.clone(), project.id.clone());
            match on_core(async move { service::authorize(&state, &id).await }).await {
                Ok(()) => text.push_str("Демонстрационная сборка не запускает игру."),
                Err(failure) => {
                    self.model.borrow_mut().error = Some(Problem {
                        message: failure.message,
                        retry: failure.retry.then_some(RetryAction::Depart),
                    });
                    self.refresh_catalogue().await;
                    self.render();
                    return;
                }
            }
            let actions = if advice.is_empty() {
                vec![]
            } else {
                vec![("Настроить память".into(), Act::OpenSettings)]
            };
            self.ask(&project.title, &text, actions);
            return;
        }
        if !advice.is_empty() && !warned && !self.universe.state.borrow().warned.contains(&mark) {
            self.ask(
                &format!("Для игры выделено {amount} ГБ"),
                advice,
                vec![
                    ("Настроить память".into(), Act::OpenSettings),
                    ("Всё равно играть".into(), Act::Play),
                ],
            );
            return;
        }
        self.universe.state.borrow_mut().warned.insert(mark);
        if let Err(message) = commands::set_build_memory(&self.state, &project.id, amount) {
            self.model.borrow_mut().error = Some(Problem::plain(message));
            self.render();
            return;
        }
        self.model.borrow_mut().plan = LaunchPlan {
            target: joins_directly(build.minecraft.as_deref()).then(|| JoinTarget {
                id: project.id.clone(),
                name: project.name.clone(),
                address: build.server_address.clone(),
            }),
            shaders: switches.then_some(bits & rules::SHADERS != 0),
            pack: prefs.shader,
        };
        self.play(project.id).await;
    }

    // ---- Project settings

    fn shader_packs(&self, project: &str) -> Vec<String> {
        shaders::list(&[
            shaders::library(&self.state.data_dir),
            self.state.core.game_dir(project).join("shaderpacks"),
        ])
        .into_iter()
        .filter(|name| !name.to_lowercase().starts_with("complementaryreimagined"))
        .collect()
    }

    async fn load_settings(self: &Rc<Self>) {
        let (Some(project), Some(build)) = (self.selected_project(), self.selected_build()) else {
            let mut state = self.universe.state.borrow_mut();
            state.settings =
                Settings::Failed("Для этого аккаунта пока нет доступных миров.".into());
            drop(state);
            self.render();
            return;
        };
        let ticket = {
            let mut state = self.universe.state.borrow_mut();
            state.settings_ticket += 1;
            state.settings = Settings::Loading;
            state.settings_status.clear();
            state.settings_ticket
        };
        self.render();
        let loaded = if build.has_features {
            let (state, id) = (self.state.clone(), project.id.clone());
            on_core(async move { service::features(&state, &id).await })
                .await
                .map(|found| (found.model, found.selection))
        } else {
            Ok((None, FeatureSelection::default()))
        };
        let packs = self.shader_packs(&project.id);
        let mut state = self.universe.state.borrow_mut();
        if state.settings_ticket != ticket {
            return;
        }
        state.settings = match loaded {
            Err(message) => Settings::Failed(message),
            Ok((model, selection)) => {
                let mut prefs = state.prefs.project(&project.id);
                let graphics = rules::has_all_toggles(&model);
                let installed = self.universe.installed.unwrap_or(1);
                prefs.memory_gib = prefs
                    .memory_gib
                    .filter(|amount| (1..=installed).contains(amount));
                prefs.shader = prefs.shader.filter(|name| packs.contains(name));
                let saved = Choice::from_project(rules::read_bits(&model, &selection), prefs);
                Settings::Ready(Box::new(Editor {
                    project: project.id,
                    model,
                    selection,
                    graphics,
                    memory: project.memory,
                    now: saved.clone(),
                    saved,
                    packs,
                }))
            }
        };
        drop(state);
        self.render();
    }

    fn edit(self: &Rc<Self>, change: impl FnOnce(&mut Choice)) {
        commands::record_activity(&self.state);
        {
            let mut state = self.universe.state.borrow_mut();
            state.settings_status.clear();
            if let Settings::Ready(editor) = &mut state.settings {
                change(&mut editor.now);
            }
        }
        self.render();
    }

    fn take_advice(self: &Rc<Self>) {
        let Some(installed) = self.universe.installed else {
            return;
        };
        let amount = match &self.universe.state.borrow().settings {
            Settings::Ready(editor) => rules::suggested(&editor.memory, editor.now.bits, installed),
            _ => return,
        };
        self.edit(|choice| choice.memory = Some(amount));
    }

    fn pick_shader(self: &Rc<Self>, index: usize) {
        let pack = match &self.universe.state.borrow().settings {
            Settings::Ready(editor) => index
                .checked_sub(1)
                .and_then(|index| editor.packs.get(index).cloned()),
            _ => return,
        };
        self.edit(|choice| choice.pack = pack);
    }

    async fn add_pack(self: &Rc<Self>) {
        let world = self.model.borrow().selected.clone();
        let chosen = rfd::AsyncFileDialog::new()
            .add_filter("ZIP", &["zip"])
            .set_parent(&self.window.window().window_handle())
            .pick_file()
            .await;
        let Some(file) = chosen else { return };
        let library = shaders::library(&self.state.data_dir);
        let path = file.path().to_path_buf();
        let added = on_core(async move {
            crate::auth::offload(move || shaders::add(&path, &library).map_err(str::to_string))
                .await
        })
        .await;
        if self.model.borrow().selected != world {
            return;
        }
        {
            let mut state = self.universe.state.borrow_mut();
            match added {
                Ok(name) => {
                    if let Settings::Ready(editor) = &mut state.settings {
                        if !editor.packs.contains(&name) {
                            editor.packs.push(name.clone());
                            editor.packs.sort();
                        }
                        editor.now.pack = Some(name);
                    }
                    state.settings_status.clear();
                }
                Err(message) => state.settings_status = message,
            }
        }
        self.render();
    }

    fn open_packs(self: &Rc<Self>) {
        let folder = shaders::library(&self.state.data_dir);
        let opened = std::fs::create_dir_all(&folder)
            .and_then(|()| commands::open_in_system(Opened::Folder(&folder)));
        if let Err(error) = opened {
            tracing::warn!(%error, "папка шейдеров не открылась");
            self.universe.state.borrow_mut().settings_status = "Не удалось открыть папку.".into();
            self.render();
        }
    }

    fn save_settings(self: &Rc<Self>, play: bool) {
        commands::record_activity(&self.state);
        let epoch = self.model.borrow().epoch;
        let saved = {
            let mut state = self.universe.state.borrow_mut();
            if state.page != Page::Settings
                || self.model.borrow().busy
                || (play && !state.choosing_for_play)
            {
                return;
            }
            let State {
                settings, prefs, ..
            } = &mut *state;
            let Settings::Ready(editor) = settings else {
                return;
            };
            if self.model.borrow().selected.as_ref() != Some(&editor.project)
                || (play && (!editor.graphics || prefs.has_project(&editor.project)))
            {
                return;
            }
            let next = editor.now.clone();
            let effects = editor.graphics && next.bits != editor.saved.bits;
            let result = (|| {
                if effects {
                    let selection = rules::write_bits(&editor.model, &editor.selection, next.bits);
                    self.state
                        .core
                        .set_feature_selection(&editor.project, selection.clone())
                        .map_err(|error| commands::player_error("save effects", error))?;
                    editor.selection = selection;
                }
                prefs
                    .save_project(&editor.project, next.prefs())
                    .map_err(|error| {
                        tracing::warn!(%error, "настройки проекта не сохранились");
                        "Не удалось сохранить настройки. Проверь свободное место.".to_string()
                    })
            })();
            result.map(|()| {
                editor.saved = next;
                (editor.project.clone(), effects)
            })
        };
        let status = match saved {
            Ok((project, effects)) => {
                if effects {
                    self.mark_outdated(&project);
                }
                if play {
                    self.open_page(Page::Home);
                    self.resume_launch(project, epoch);
                    return;
                }
                "Сохранено на этом устройстве".into()
            }
            Err(message) if play => {
                self.ask("Не удалось сохранить выбор", &message, vec![]);
                return;
            }
            Err(message) => message,
        };
        self.universe.state.borrow_mut().settings_status = status;
        self.render();
    }

    fn resume_launch(self: &Rc<Self>, project: String, epoch: u64) {
        self.spawn(move |app| async move {
            let current = {
                let model = app.model.borrow();
                model.epoch == epoch
                    && model.selected.as_ref() == Some(&project)
                    && app.universe.state.borrow().page == Page::Home
            };
            if current {
                app.depart(false).await;
            }
        });
    }

    // ---- Files and diagnostics

    fn check_files(self: &Rc<Self>) {
        let Some(name) = self.model.borrow().selected.clone() else {
            return;
        };
        self.universe.state.borrow_mut().care = None;
        self.open_page(Page::Home);
        self.render();
        self.spawn(move |app| async move { app.repair_build(name, RepairStep::CheckFiles).await });
    }

    async fn tidy(self: &Rc<Self>) {
        let state = self.state.clone();
        let done = on_core(async move { commands::collect_garbage(&state).await }).await;
        self.tell_care(match done {
            Ok(0) => "Лишних загрузок нет.".into(),
            Ok(count) => format!(
                "Удалено: {count} {}.",
                format::plural(count as i64, "файл", "файла", "файлов")
            ),
            Err(message) => message,
        });
    }

    fn tell_care(&self, message: String) {
        {
            let mut state = self.universe.state.borrow_mut();
            if state.care.is_some() {
                state.care = Some(message);
            }
        }
        self.render();
    }

    async fn pick_install_dir(self: &Rc<Self>) {
        let dialog = rfd::AsyncFileDialog::new()
            .set_title("Выбери папку для установки игр")
            .set_directory(self.state.core.install_dir())
            .set_parent(&self.window.window().window_handle());
        let Some(folder) = dialog.pick_folder().await else {
            return;
        };
        let path = folder.path().to_path_buf();
        if path == self.state.core.install_dir() {
            return;
        }
        let state = self.state.clone();
        let done = on_core(async move { commands::set_install_dir(&state, path).await }).await;
        let message = match done {
            Ok(()) => {
                let mut state = self.universe.state.borrow_mut();
                if let Settings::Ready(editor) = &mut state.settings {
                    editor.packs = self.shader_packs(&editor.project);
                    if editor.now.pack.as_ref().is_some_and(|p| !editor.packs.contains(p)) {
                        editor.now.pack = None;
                    }
                }
                "Папка сохранена. Старые файлы останутся на месте.".to_string()
            }
            Err(message) => message,
        };
        if self.universe.state.borrow().care.is_some() {
            self.tell_care(message);
        } else {
            self.universe.state.borrow_mut().settings_status = message;
            self.render();
        }
    }

    // ---- Profile

    async fn load_stats(self: &Rc<Self>) {
        let Some(project) = self.model.borrow().selected.clone() else {
            self.universe.state.borrow_mut().stats = Stats::Ready(None);
            self.render();
            return;
        };
        let ticket = {
            let mut state = self.universe.state.borrow_mut();
            state.stats_ticket += 1;
            state.stats_ticket
        };
        let state = self.state.clone();
        let found = on_core(async move { service::activity(&state, &project).await }).await;
        {
            let mut state = self.universe.state.borrow_mut();
            if state.stats_ticket != ticket {
                return;
            }
            state.stats = match found {
                Ok(found) => Stats::Ready(found),
                Err(trouble) => Stats::Failed(trouble.message()),
            };
        }
        self.render();
    }

    fn edit_skin(self: &Rc<Self>) {
        {
            let mut state = self.universe.state.borrow_mut();
            state.draft = Some(Draft {
                skin: state.player.skin.clone(),
                slim: state.player.slim,
                origin: SkinOrigin::File,
                changed: false,
            });
            state.skin_status.clear();
            state.profile_status.clear();
        }
        self.shown().set_source(1);
        self.render();
        self.window.invoke_refocus();
    }

    fn cancel_skin(self: &Rc<Self>, status: &str) {
        {
            let mut state = self.universe.state.borrow_mut();
            state.skin_ticket += 1;
            state.skin_busy = false;
            state.skin_status.clear();
            state.draft = None;
            state.profile_status = status.into();
        }
        self.dress_avatar();
        self.render();
        self.window.invoke_refocus();
    }

    async fn pick_png(self: &Rc<Self>) {
        let chosen = rfd::AsyncFileDialog::new()
            .add_filter("PNG", &["png"])
            .set_parent(&self.window.window().window_handle())
            .pick_file()
            .await;
        if let Some(file) = chosen {
            self.import_skin(SkinSource::File(file.path().to_path_buf()))
                .await;
        }
    }

    pub(super) async fn import_skin(self: &Rc<Self>, source: SkinSource) {
        let origin = source.origin();
        let ticket = {
            let mut state = self.universe.state.borrow_mut();
            if state.draft.is_none() {
                return;
            }
            state.skin_ticket += 1;
            state.skin_busy = true;
            state.skin_status = "Загружаю…".into();
            state.skin_ticket
        };
        self.render();
        let read = on_core(async move { service::read_skin(source).await }).await;
        {
            let mut state = self.universe.state.borrow_mut();
            if state.skin_ticket != ticket {
                return;
            }
            state.skin_busy = false;
            match read {
                Ok((skin, slim)) => {
                    if let Some(draft) = &mut state.draft {
                        // The old layout has no slim arms.
                        draft.slim = !skin.legacy && slim.unwrap_or(draft.slim);
                        draft.skin = skin;
                        draft.origin = origin;
                        draft.changed = true;
                    }
                    state.skin_status = "Проверь, как сидит скин".into();
                }
                Err(message) => state.skin_status = message,
            }
        }
        self.dress_avatar();
        self.render();
    }

    async fn save_skin(self: &Rc<Self>) {
        let (draft, revision, known) = {
            let state = self.universe.state.borrow();
            let Some(draft) = state.draft.clone() else {
                return;
            };
            (draft, state.player.revision, state.player.known)
        };
        if self.state.identity.is_some() && !known {
            self.universe.state.borrow_mut().skin_status =
                "Профиль ещё не загрузился. Открой его заново и повтори.".into();
            self.render();
            return;
        }
        if !self.begin_account_operation() {
            return;
        }
        {
            let mut state = self.universe.state.borrow_mut();
            state.skin_busy = true;
            state.skin_status = "Сохраняю…".into();
        }
        self.render();
        let state = self.state.clone();
        let sent = draft.clone();
        let saved = on_core(async move {
            service::save_skin(&state, &sent.skin, sent.slim, sent.origin, revision).await
        })
        .await;
        self.universe.state.borrow_mut().skin_busy = false;
        match saved {
            Ok(SkinSaved::Done { revision }) => {
                let uuid = self
                    .model
                    .borrow()
                    .account
                    .as_ref()
                    .map(|account| account.uuid.clone())
                    .unwrap_or_default();
                {
                    let mut state = self.universe.state.borrow_mut();
                    state
                        .faces
                        .insert(uuid, skin::portrait(&skin::face(&draft.skin)));
                    state.player.skin = draft.skin;
                    state.player.slim = draft.slim;
                    state.player.revision = revision;
                }
                self.cancel_skin("Скин сохранён. В игре он обновится после входа в мир.");
            }
            Ok(SkinSaved::Conflict) => {
                let state = self.state.clone();
                let player = on_core(async move { service::player(&state).await }).await;
                self.universe.state.borrow_mut().player = player;
                self.cancel_skin("Скин уже изменили на другом устройстве. Показан новый вариант.");
            }
            Err(message) => self.universe.state.borrow_mut().skin_status = message,
        }
        self.end_account_operation();
    }

    fn dress_avatar(&self) {
        {
            let state = self.universe.state.borrow();
            let (skin, slim) = match &state.draft {
                Some(draft) => (&draft.skin, draft.slim),
                None => (&state.player.skin, state.player.slim),
            };
            self.universe.avatar.borrow_mut().dress(skin, slim);
        }
        self.paint_avatar();
    }

    fn paint_stage(self: &Rc<Self>) {
        let (width, model, height) = self.universe.stage.get();
        if width < 1.0 || height < 1.0 {
            return;
        }
        let size = Size {
            width,
            height,
            scale: self.window.window().scale_factor(),
        };
        self.shown()
            .set_stage(Image::from_rgba8_premultiplied(backdrop::stage(
                size, model,
            )));
        self.paint_avatar();
        self.pace_avatar();
    }

    fn paint_avatar(&self) {
        let (width, height, _) = self.universe.stage.get();
        if width < 1.0 || height < 1.0 || self.universe.state.borrow().page != Page::Profile {
            return;
        }
        let mut avatar = self.universe.avatar.borrow_mut();
        let scale = self.window.window().scale_factor();
        let shown = self.shown();
        shown.set_figure(avatar.render(width, height, scale));
        shown.set_degrees(avatar.degrees());
    }

    /// The figure moves only while the profile is on screen.
    pub(super) fn pace_avatar(self: &Rc<Self>) {
        let wanted = self.universe.state.borrow().page == Page::Profile
            && self.model.borrow().phase != Phase::Connecting
            && self.universe.avatar.borrow().moving()
            && !self.window.window().is_minimized();
        if wanted == self.universe.avatar_timer.running() {
            return;
        }
        self.universe.avatar_seen.set(None);
        if !wanted {
            self.universe.avatar_timer.stop();
            return;
        }
        let weak = Rc::downgrade(self);
        self.universe
            .avatar_timer
            .start(slint::TimerMode::Repeated, FRAME, move || {
                let Some(app) = weak.upgrade() else { return };
                let now = Instant::now();
                let passed = app
                    .universe
                    .avatar_seen
                    .replace(Some(now))
                    .map_or(0.0, |last| now.duration_since(last).as_secs_f32() * 1000.0);
                let moving = {
                    let mut avatar = app.universe.avatar.borrow_mut();
                    avatar.advance(passed);
                    avatar.moving()
                };
                app.paint_avatar();
                if !moving {
                    app.universe.avatar_timer.stop();
                }
            });
    }

    // ---- Album

    fn resized(self: &Rc<Self>, width: f32, height: f32) {
        self.universe.window.set((width, height));
        let weak = Rc::downgrade(self);
        self.universe
            .resize_timer
            .start(slint::TimerMode::SingleShot, RESIZE_PAUSE, move || {
                if let Some(app) = weak.upgrade() {
                    app.paint_backdrop(true);
                }
            });
    }

    fn show_photo(self: &Rc<Self>, index: isize) {
        {
            let mut state = self.universe.state.borrow_mut();
            let count = state.album.photos.len() as isize;
            if count == 0 {
                return;
            }
            let next = index.rem_euclid(count) as usize;
            if state.photo == next {
                return;
            }
            state.photo = next;
        }
        self.show_album();
        self.paint_backdrop(false);
    }

    fn show_album(&self) {
        let state = self.universe.state.borrow();
        let shown = self.shown();
        let icons = state
            .album
            .photos
            .iter()
            .map(|photo| {
                ICONS
                    .iter()
                    .position(|icon| *icon == photo.entry.icon)
                    .unwrap_or(ICONS.len()) as i32
            })
            .collect::<Vec<_>>();
        if shown.get_icons().iter().ne(icons.iter().copied()) {
            shown.set_icons(list(icons));
        }
        shown.set_captions(list(
            state
                .album
                .photos
                .iter()
                .map(|photo| SharedString::from(&photo.entry.caption))
                .collect(),
        ));
        shown.set_current_photo(state.photo as i32);
        if let Some(photo) = state.album.photos.get(state.photo) {
            let (first, second) = photo.entry.title();
            let tone = photo.entry.tone();
            let sun = match tone {
                album::Tone::Rose => [0xff, 0xca, 0x9e],
                album::Tone::Clay => [0xff, 0xcd, 0x9b],
                album::Tone::Pine => [0xb0, 0xe4, 0xd8],
                album::Tone::Sky => [0xbd, 0xde, 0xff],
                album::Tone::Night => [0xff, 0xda, 0x91],
            };
            let colour = |[r, g, b]: [u8; 3]| slint::Color::from_rgb_u8(r, g, b);
            shown.set_photo(Photo {
                first: first.into(),
                second: second.into(),
                story: photo.entry.story().into(),
                date: photo.entry.date().into(),
                caption: photo.entry.caption.clone().into(),
                sun: colour(sun),
                shade: colour(backdrop::shade(tone)),
            });
        }
    }

    /// Draws the photo for the window size. A new size keeps the frame, a new
    /// photo fades in.
    fn paint_backdrop(self: &Rc<Self>, same_photo: bool) {
        let (width, height) = self.universe.window.get();
        if width < 1.0 || height < 1.0 {
            return;
        }
        let (photo, tone, wanted) = {
            let state = self.universe.state.borrow();
            let welcome = state.page == Page::Welcome;
            let index = if welcome {
                state.album.origin().unwrap_or(0)
            } else {
                state.photo
            };
            let Some(photo) = state.album.photos.get(index).cloned() else {
                return;
            };
            let wanted = Painted {
                welcome,
                photo: photo.entry.sha256.clone(),
                size: Size {
                    width,
                    height,
                    scale: self.window.window().scale_factor(),
                },
            };
            (photo.clone(), photo.entry.tone(), wanted)
        };
        if self.universe.painted.borrow().as_ref() == Some(&wanted) {
            return;
        }
        // Another screen must not flash the picture of the previous one.
        let at_once = self
            .universe
            .painted
            .borrow()
            .as_ref()
            .is_none_or(|before| before.welcome != wanted.welcome);
        *self.universe.painted.borrow_mut() = Some(wanted.clone());
        let ticket = self.universe.paint_ticket.get() + 1;
        self.universe.paint_ticket.set(ticket);
        let work = move || {
            let main = if wanted.welcome {
                backdrop::welcome(Some(&photo), wanted.size)
            } else {
                backdrop::home(Some(&photo), tone, wanted.size)
            };
            let empty = (!wanted.welcome).then(|| {
                let small = Size {
                    scale: 0.25,
                    ..wanted.size
                };
                backdrop::home(None, tone, small)
            });
            (main, empty)
        };
        let apply = move |app: &App, (main, empty): (_, Option<_>)| {
            if app.universe.paint_ticket.get() != ticket {
                return;
            }
            let shown = app.shown();
            shown.set_backdrop(Image::from_rgb8(main));
            if let Some(empty) = empty {
                shown.set_backdrop_empty(Image::from_rgb8(empty));
            }
            if !same_photo {
                app.universe
                    .turn
                    .set(app.universe.turn.get().wrapping_add(1));
                shown.set_backdrop_turn(app.universe.turn.get());
            }
        };
        if at_once {
            apply(self, work());
            return;
        }
        let done = latest_on_ui(move |app, picture| apply(app, picture));
        crate::runtime::get().spawn_blocking(move || done(work()));
    }

    async fn refresh_album(self: &Rc<Self>) {
        if self.state.album.is_none() {
            return;
        }
        let current = {
            let mut state = self.universe.state.borrow_mut();
            if state
                .album_checked
                .is_some_and(|checked| checked.elapsed() < ALBUM_EVERY)
            {
                return;
            }
            state.album_checked = Some(Instant::now());
            state.album.clone()
        };
        let state = self.state.clone();
        let found = on_core(async move {
            let Some(source) = &state.album else {
                return Ok(None);
            };
            album::refresh(source, &state.data_dir, &current, |_| {}).await
        })
        .await;
        match found {
            Ok(Some(fresh)) => {
                {
                    let mut state = self.universe.state.borrow_mut();
                    // Stay on the same photo when it is still in the album.
                    let kept = state.album.photos.get(state.photo).and_then(|photo| {
                        fresh
                            .photos
                            .iter()
                            .position(|new| new.entry.sha256 == photo.entry.sha256)
                    });
                    state.photo = kept.unwrap_or(0);
                    state.album = fresh;
                }
                self.show_album();
                self.paint_backdrop(false);
            }
            Ok(None) => {}
            Err(error) => tracing::info!(%error, "альбом не обновился, остаётся прежний"),
        }
    }

    // ---- Dialogs

    fn ask(&self, title: &str, text: &str, actions: Vec<(String, Act)>) {
        self.universe.state.borrow_mut().dialog = Some(Dialog {
            title: title.into(),
            text: text.into(),
            actions,
        });
        self.render();
    }

    fn dialog_act(self: &Rc<Self>, index: usize) {
        let act = {
            let mut state = self.universe.state.borrow_mut();
            state
                .dialog
                .take()
                .and_then(|dialog| dialog.actions.into_iter().nth(index))
                .map(|(_, act)| act)
        };
        self.render();
        self.window.invoke_refocus();
        match act {
            Some(Act::SignOut) => self.spawn(|app| async move { app.sign_out().await }),
            Some(Act::Play) => self.spawn(|app| async move { app.depart(true).await }),
            Some(Act::KeepPreset(project)) => {
                if self.model.borrow().selected.as_ref() != Some(&project) {
                    return;
                }
                let result = {
                    let mut state = self.universe.state.borrow_mut();
                    let prefs = state.prefs.project(&project);
                    state.prefs.save_project(&project, prefs)
                };
                if let Err(error) = result {
                    tracing::warn!(%error, "выбор набора не сохранился");
                    self.ask(
                        "Не удалось сохранить выбор",
                        "Проверь свободное место и повтори запуск.",
                        vec![],
                    );
                } else {
                    self.resume_launch(project, self.model.borrow().epoch);
                }
            }
            Some(Act::ChoosePreset(project)) => {
                if self.model.borrow().selected.as_ref() == Some(&project) {
                    self.open_page(Page::Settings);
                    self.universe.state.borrow_mut().choosing_for_play = true;
                    self.render();
                }
            }
            Some(Act::OpenSettings) => self.open_page(Page::Settings),
            Some(Act::StopGame) => self.spawn(|app| async move { app.stop_game().await }),
            Some(Act::ChooseAccount(uuid, place)) => {
                self.spawn(move |app| async move { app.choose_account(uuid, place).await })
            }
            None => {}
        }
    }

    // ---- Everything on screen

    pub(super) fn render_universe(&self) {
        let shown = self.shown();
        let model = self.model.borrow();
        let mut state = self.universe.state.borrow_mut();
        shown.set_page(state.page);
        shown.set_still(reduced::motion());

        // Accounts: the current one first.
        let current = model.account.as_ref().map(|account| account.uuid.clone());
        let roster = state.player.characters.as_ref();
        shown.set_owner_login(roster.is_some_and(|list| !list.is_empty()));
        shown.set_owner_upgrade(roster.is_some_and(Vec::is_empty));
        let mut characters: Vec<_> = match roster {
            Some(list) if !list.is_empty() => list
                .iter()
                .map(|person| (person.uuid.clone(), person.nickname.clone()))
                .collect(),
            _ => accounts::visible(&self.state)
                .into_iter()
                .map(|account| (account.uuid, account.name))
                .collect(),
        };
        characters.sort_by_key(|(uuid, _)| Some(uuid) != current.as_ref());
        let people: Vec<Person> = characters
            .into_iter()
            .map(|(uuid, name)| {
                let face = state.faces.entry(uuid.clone()).or_insert_with(|| {
                    let face = service::known_face(&self.state, &uuid)
                        .unwrap_or_else(|| skin::face(&skin::stand_in(false)));
                    skin::portrait(&face)
                });
                Person {
                    face: face.clone(),
                    current: Some(&uuid) == current.as_ref(),
                    handle: uuid.into(),
                    name: name.into(),
                }
            })
            .collect();
        if let Some(person) = people.first().filter(|person| person.current) {
            shown.set_device_hint(state.player.device_hint.as_deref().unwrap_or_default().into());
            shown.set_nickname(person.name.clone());
            shown.set_face(person.face.clone());
        } else {
            shown.set_device_hint("".into());
            shown.set_nickname("".into());
            shown.set_face(Image::default());
        }
        if shown.get_people().iter().ne(people.iter().cloned()) {
            shown.set_people(list(people));
        }
        shown.set_accounts_open(state.accounts_open);

        // Sign-in
        shown.set_login_step(if state.login.is_some() {
            LoginStep::Waiting
        } else {
            LoginStep::Intro
        });
        shown.set_login_adding(state.returning.is_some());
        shown.set_login_renewing(state.returning.is_some() && state.confirming);
        shown.set_login_qr(
            state
                .login
                .as_ref()
                .map_or(state.login_qr, |login| login.qr),
        );
        shown.set_login_code(state.login_code.clone().into());
        shown.set_login_status(state.login_status.clone().into());
        shown.set_login_notice(state.login_notice.clone().into());
        shown.set_restore_available(
            state.restore_available && state.page == Page::Welcome && state.login.is_none(),
        );
        shown.set_login_ready(
            state
                .login
                .as_ref()
                .is_some_and(|login| !login.page.is_empty()),
        );
        shown.set_qr(state.qr.clone());

        self.render_worlds(&shown, &state, &model);
        self.render_settings(&shown, &state, &model);
        self.render_profile(&shown, &state);

        shown.set_dialog_open(state.dialog.is_some());
        if let Some(dialog) = &state.dialog {
            let action = |index: usize| {
                dialog
                    .actions
                    .get(index)
                    .map(|(label, _)| label.clone())
                    .unwrap_or_default()
            };
            shown.set_dialog_title(dialog.title.clone().into());
            shown.set_dialog_text(dialog.text.clone().into());
            shown.set_dialog_action(action(0).into());
            shown.set_dialog_second(action(1).into());
        }
        shown.set_install_dir(
            self.state.core.install_dir().to_string_lossy().as_ref().into(),
        );
        shown.set_care_open(state.care.is_some());
        if let Some(status) = &state.care {
            shown.set_care_status(status.clone().into());
            shown.set_game_console(self.state.core.game_console());
        }
        drop(state);
        drop(model);
        super::with_app(|app| {
            app.paint_backdrop(true);
            app.pace_avatar();
        });
    }

    fn render_worlds(&self, shown: &Shown<'_>, state: &State, model: &super::ModelState) {
        let online = |project: &Project| {
            model
                .players
                .as_ref()
                .and_then(|players| players.per_build.get(&project.id))
                .map(|players| players.online)
                .or(project.online)
        };
        let world = |project: &Project| {
            let online = online(project);
            World {
                id: project.id.clone().into(),
                name: project.name.clone().into(),
                detail: project.description.clone().into(),
                title: project.title.clone().into(),
                about: project.about.clone().into(),
                online: online.map(format::count).unwrap_or_default().into(),
                known: online.is_some(),
                spoken: spoken_online(online).into(),
                current: model.selected.as_ref() == Some(&project.id),
            }
        };
        let worlds: Vec<World> = state.projects.iter().map(world).collect();
        if shown.get_worlds().iter().ne(worlds.iter().cloned()) {
            shown.set_worlds(list(worlds));
        }
        let selected = state
            .projects
            .iter()
            .find(|project| model.selected.as_ref() == Some(&project.id));
        shown.set_has_world(selected.is_some());
        shown.set_world(selected.map(world).unwrap_or_default());
        shown.set_catalogue_trouble(state.trouble.clone().unwrap_or_default().into());
        let now = chrono::Utc::now().timestamp_millis();
        let notice = selected
            .and_then(|project| project.announcement.as_ref())
            .filter(|notice| notice.show_until_unix_ms.is_none_or(|until| until > now));
        shown.set_has_notice(notice.is_some());
        if let Some(notice) = notice {
            let text = |value: &Option<String>| SharedString::from(value.as_deref().unwrap_or(""));
            shown.set_notice_title(notice.title.clone().into());
            shown.set_notice_when(text(&notice.when));
            shown.set_notice_text(notice.message.clone().into());
            shown.set_notice_note(text(&notice.note));
        } else {
            shown.set_notice_open(false);
        }
        if let Some(project) = selected {
            shown.set_play_label(format!("Отправиться в {}", project.destination).into());
            shown.set_settings_title(format!("{} · Настройки", project.name).into());
            shown.set_project_build(project.build.clone().unwrap_or_default().into());
        }
    }

    fn render_settings(&self, shown: &Shown<'_>, state: &State, model: &super::ModelState) {
        shown.set_settings_status(state.settings_status.clone().into());
        shown.set_settings_trouble(
            match &state.settings {
                Settings::Failed(message) => message.clone(),
                _ => String::new(),
            }
            .into(),
        );
        let editor = match &state.settings {
            Settings::Ready(editor) if model.selected.as_ref() == Some(&editor.project) => editor,
            _ => {
                shown.set_settings_ready(false);
                shown.set_changed(false);
                shown.set_first_choice(false);
                shown.set_choosing_for_play(false);
                shown.set_custom("".into());
                return;
            }
        };
        let known = self.universe.installed.is_some();
        let installed = self.universe.installed.unwrap_or(1);
        let budget = rules::budget(installed);
        let bits = editor.now.bits;
        let minimum = rules::minimum(&editor.memory, bits);
        let suggested = rules::suggested(&editor.memory, bits, installed);
        let amount = editor.now.memory.unwrap_or(suggested);
        shown.set_settings_ready(true);
        shown.set_graphics(editor.graphics);
        shown.set_custom(
            if known {
                ""
            } else {
                "Запуск недоступен"
            }
            .into(),
        );
        if editor.graphics {
            let chosen = if editor.now.custom_active {
                Some(PRESETS.len())
            } else {
                rules::preset_of(bits)
            };
            let custom = rules::Preset {
                name: "Свой набор",
                detail: "Свои настройки",
                bits: editor.now.custom_bits.unwrap_or(bits),
            };
            let presets = PRESETS
                .iter()
                .chain([&custom])
                .enumerate()
                .map(|(index, item)| {
                    let need = rules::minimum(&editor.memory, item.bits);
                    let enabled = need <= budget || index == 0;
                    Preset {
                        name: item.name.into(),
                        detail: item.detail.into(),
                        cost: if enabled {
                            format!("от {need} ГБ")
                        } else {
                            format!("Нужно {need} ГБ · недоступно")
                        }
                        .into(),
                        chosen: known && chosen == Some(index),
                        enabled,
                    }
                })
                .collect();
            replace_rows(&self.universe.rows.presets, presets);
            let switches = |order: &[usize]| {
                order
                    .iter()
                    .map(|&index| {
                        let on = bits & (1 << index) != 0;
                        let need = rules::minimum(&editor.memory, bits | 1 << index);
                        // What is already on can always be turned off.
                        let enabled = on || need <= budget;
                        Switchable {
                            index: index as i32,
                            title: TOGGLES[index].1.into(),
                            on,
                            enabled,
                            need: if enabled {
                                String::new()
                            } else {
                                format!("от {need} ГБ")
                            }
                            .into(),
                        }
                    })
                    .collect()
            };
            replace_rows(&self.universe.rows.comfort, switches(&rules::COMFORT));
            replace_rows(&self.universe.rows.looks, switches(&rules::GRAPHICS));
        }
        shown.set_ram_known(known);
        shown.set_ram_limit(installed as i32);
        shown.set_ram(amount as i32);
        shown.set_ram_auto(editor.now.memory.is_none());
        if known {
            shown.set_ram_value(format!("{amount} ГБ").into());
            shown.set_ram_hint(rules::hint(&editor.memory, bits, installed).into());
            shown.set_ram_warning(rules::warning(&editor.memory, bits, installed, amount).into());
        } else {
            shown.set_ram_value("—".into());
            shown.set_ram_hint("Не удалось определить объём ОЗУ. Перезапусти лаунчер.".into());
            shown.set_ram_warning("".into());
        }
        shown.set_ram_advice(
            if minimum > budget {
                String::new()
            } else {
                format!("Выделить {suggested} ГБ")
            }
            .into(),
        );
        shown.set_shaders_on(editor.graphics && bits & rules::SHADERS != 0);
        let names: Vec<SharedString> = std::iter::once(BUNDLED_PACK.into())
            .chain(editor.packs.iter().map(SharedString::from))
            .collect();
        if shown.get_shader_names().iter().ne(names.iter().cloned()) {
            shown.set_shader_names(list(names));
        }
        let position = editor
            .now
            .pack
            .as_ref()
            .and_then(|pack| editor.packs.iter().position(|name| name == pack))
            .map_or(0, |index| index + 1);
        shown.set_shader(position as i32);
        let changed = editor.now != editor.saved;
        let first = editor.graphics && !state.prefs.has_project(&editor.project);
        shown.set_changed(changed);
        shown.set_first_choice(first);
        shown.set_choosing_for_play(first && state.choosing_for_play);
        if first && state.settings_status.is_empty() {
            shown.set_settings_status("Набор сохранится на этом устройстве".into());
        } else if changed && state.settings_status.is_empty() {
            shown.set_settings_status("Для следующего запуска".into());
        }
    }

    fn render_profile(&self, shown: &Shown<'_>, state: &State) {
        shown.set_paused(self.universe.avatar.borrow().paused);
        shown.set_id_info(
            if state.player.licensed.is_some() {
                "Ник из UpdSpace ID · Minecraft привязан"
            } else {
                "Ник из UpdSpace ID"
            }
            .into(),
        );
        shown.set_licensed(state.player.licensed.is_some());
        shown.set_profile_status(state.profile_status.clone().into());
        shown.set_editing(state.draft.is_some());
        shown.set_skin_busy(state.skin_busy);
        shown.set_skin_status(state.skin_status.clone().into());
        if let Some(draft) = &state.draft {
            shown.set_slim(draft.slim);
            shown.set_skin_changed(draft.changed);
        }
        let activity = match &state.stats {
            Stats::Ready(activity) => activity.as_ref(),
            _ => None,
        };
        shown.set_stats_trouble(
            match &state.stats {
                Stats::Failed(message) => message.as_str(),
                Stats::Waiting => "Загружаем статистику…",
                Stats::Ready(_) => "",
            }
            .into(),
        );
        shown.set_has_stats(activity.is_some());
        let Some(activity) = activity else { return };
        shown.set_hours(duration(activity.minutes).into());
        shown.set_distance(format!("{} км", format::count(activity.distance_km.into())).into());
        shown.set_awards(format::count(activity.achievements.into()).into());
        let week = activity.last_seven_days_minutes;
        shown.set_week_total(
            duration(week.iter().fold(0, |sum, day| sum.saturating_add(*day))).into(),
        );
        let most = week.iter().copied().max().unwrap_or(0).max(1);
        let today = chrono::Local::now().date_naive();
        let days = week
            .iter()
            .enumerate()
            .map(|(index, &minutes)| {
                use chrono::Datelike;
                const NAMES: [&str; 7] = ["пн", "вт", "ср", "чт", "пт", "сб", "вс"];
                let day = today - chrono::Days::new(6 - index as u64);
                let label = NAMES[day.weekday().num_days_from_monday() as usize];
                Day {
                    label: label.into(),
                    spoken: format!("{label} · {}", duration(minutes)).into(),
                    height: (minutes as f32 / most as f32 * 38.0).round().max(3.0),
                }
            })
            .collect();
        replace_rows(&self.universe.rows.week, days);
    }
}

/// Quick Play into a server exists since Minecraft 1.20.
fn joins_directly(minecraft: Option<&str>) -> bool {
    let Some(version) = minecraft else {
        return false;
    };
    let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(1), Some(minor)) => minor >= 20,
        (Some(major), _) => major > 1,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flipping_a_switch_always_selects_custom_even_if_it_matches_a_preset() {
        let mut choice = Choice::from_project(PRESETS[3].bits, ProjectPrefs::default());
        assert!(!choice.custom_active);
        choice.flip(5);
        assert_eq!(choice.bits, PRESETS[2].bits);
        assert!(choice.custom_active);
        let mut restored = Choice::from_project(choice.bits, choice.prefs());
        assert!(restored.custom_active);
        restored.pick(0);
        assert!(!restored.custom_active);
        let mut reopened = Choice::from_project(restored.bits, restored.prefs());
        reopened.pick(PRESETS.len());
        assert!(reopened.custom_active);
        assert_eq!(reopened.bits, PRESETS[2].bits);
        reopened.pick(1);
        reopened.flip(6);
        assert_eq!(reopened.bits, PRESETS[1].bits | (1 << 6));
    }

    #[test]
    fn quick_play_follows_the_game_version() {
        for (version, wanted) in [
            (Some("1.21.1"), true),
            (Some("1.20"), true),
            (Some("1.19.4"), false),
            (Some("26.1"), true),
            (Some("snapshot"), false),
            (None, false),
        ] {
            assert_eq!(joins_directly(version), wanted, "{version:?}");
        }
    }

    #[test]
    fn numbers_are_read_aloud_in_russian() {
        assert_eq!(spoken_online(Some(0)), "0 игроков онлайн");
        assert_eq!(spoken_online(Some(24)), "24 игрока онлайн");
        assert_eq!(spoken_online(None), "Нет данных об онлайне");
        assert_eq!(duration(7600), "126 ч 40 мин");
        assert_eq!((duration(0), duration(120)), ("0 мин".into(), "2 ч".into()));
    }

    #[test]
    fn a_link_fits_a_qr_code() {
        let picture = qr_picture("https://portal.example.com/device/3f1c9a").unwrap();
        assert!(picture.size().width >= 21);
    }
}
