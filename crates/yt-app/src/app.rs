//! The application: its services, its extension registries and navigation.
//!
//! There is one [`App`] per process, reachable from anywhere on the main
//! thread with [`app()`]. Startup order matters for moddability: the
//! built-in components, commands and keys are registered first, then the
//! plugins run (and can replace any of them), and only then is the window
//! built from the registries.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use adw::prelude::*;
use gtk::glib;
use serde_json::{Value, json};
use yt_core::auth::{OAuth, Session};
use yt_core::innertube::InnerTube;
use yt_core::streams::{Resolver, ResolverOptions};

use crate::channels::ChannelDirectory;
use crate::ext::Extensions;
use crate::images::Images;
use crate::player::Player;
use crate::plugins::PluginHost;
use crate::search::SearchHistory;
use crate::settings::SettingsStore;
use crate::tracker::WatchTracker;
use crate::{commands, runtime, search, social, ui};

pub const APP_ID: &str = "dev.ytrs.YtRs";
/// Pages remembered for going back.
const MAX_HISTORY: usize = 100;

thread_local! {
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
    static SHUTTING_DOWN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The running app. Panics if called before [`App::start`] or off the main
/// thread.
#[yt_export::export(skip = "the app itself (its functions are exported)")]
pub fn app() -> Rc<App> {
    try_app().expect("the app has not started")
}

/// The running app, or `None` before it starts or while it is torn down.
#[yt_export::export(skip = "the app itself (its functions are exported)")]
pub fn try_app() -> Option<Rc<App>> {
    APP.try_with(|a| a.borrow().clone()).ok().flatten()
}

pub struct App {
    pub gtk: adw::Application,
    pub ext: Extensions,
    pub http: reqwest::Client,
    pub session: Arc<Session>,
    pub youtube: Arc<InnerTube>,
    pub streams: Arc<Resolver>,
    pub images: Rc<Images>,
    pub player: Rc<Player>,
    pub tracker: Rc<WatchTracker>,
    pub channels: Rc<ChannelDirectory>,
    pub settings: Rc<SettingsStore>,
    pub search_history: Rc<SearchHistory>,
    window: OnceCell<adw::ApplicationWindow>,
    toasts: crate::ui::toast::Toaster,
    page_host: gtk::Stack,
    nav: RefCell<NavState>,
    plugins: OnceCell<PluginHost>,
}

#[derive(Default)]
struct NavState {
    /// The page shown and its arguments.
    current: Option<(String, Value)>,
    /// Where Back goes, most recent last.
    history: Vec<(String, Value)>,
    /// Where Forward goes after going back, most recent last.
    forward: Vec<(String, Value)>,
    kept: HashMap<String, gtk::Widget>,
    /// Every page made, weakly, by name: one still alive after leaving the
    /// window has leaked (see `pages_alive`).
    built: Vec<(String, glib::WeakRef<gtk::Widget>)>,
}

/// Where the exported services' instances are, for calls from plugins
/// (see `yt-export`).
fn provide_services() {
    yt_export::provide_rc::<App>(try_app);
    yt_export::provide_arc::<InnerTube>(|| try_app().map(|a| a.youtube.clone()));
    yt_export::provide_arc::<Resolver>(|| try_app().map(|a| a.streams.clone()));
    yt_export::provide_arc::<Session>(|| try_app().map(|a| a.session.clone()));
    yt_export::provide_arc::<OAuth>(|| try_app().map(|a| Arc::new(a.session.oauth().clone())));
    yt_export::provide_rc::<Player>(|| try_app().map(|a| a.player.clone()));
    yt_export::provide_arc::<crate::player::mpv::Mpv>(|| try_app().map(|a| a.player.mpv().clone()));
    yt_export::provide_rc::<WatchTracker>(|| try_app().map(|a| a.tracker.clone()));
    yt_export::provide_rc::<ChannelDirectory>(|| try_app().map(|a| a.channels.clone()));
    yt_export::provide_rc::<SettingsStore>(|| try_app().map(|a| a.settings.clone()));
    yt_export::provide_rc::<SearchHistory>(|| try_app().map(|a| a.search_history.clone()));
    yt_export::provide_rc::<Images>(|| try_app().map(|a| a.images.clone()));
}

#[yt_export::export("app")]
impl App {
    #[export(skip = "starts the app")]
    pub fn start(gtk_app: &adw::Application) -> anyhow::Result<()> {
        let t = std::time::Instant::now();
        let step = |name: &str| tracing::debug!(target: "startup", "{name}: {:?}", t.elapsed());
        let http = yt_core::http_client();
        let session = Arc::new(Session::load(
            OAuth::new(http.clone()),
            yt_core::paths::token_file(),
        ));
        let youtube = Arc::new(InnerTube::new(http.clone(), session.clone()));
        // YT_RS_DRY_RUN=1: nothing that would change the account is sent.
        if std::env::var_os("YT_RS_DRY_RUN").is_some_and(|v| v != "0") {
            tracing::warn!("dry run: changes to the account are not sent");
            youtube.set_dry_run(true);
        }
        let streams = Arc::new(Resolver::new(
            youtube.clone(),
            ResolverOptions::default(),
            runtime::handle(),
        ));
        let images = Images::new(http.clone(), yt_core::paths::cache_dir().join("images"));
        crate::ui::feed::prefetch_home(youtube.clone());
        step("services");
        let player = Player::new(http.clone(), streams.clone())
            .map_err(|e| anyhow::anyhow!("could not start mpv: {e}"))?;
        step("mpv");
        let tracker = WatchTracker::new(youtube.clone(), http.clone());

        let page_host = gtk::Stack::new();
        page_host.set_transition_type(gtk::StackTransitionType::Crossfade);
        page_host.set_transition_duration(120);
        page_host.set_widget_name("page-host");
        page_host.set_vexpand(true);
        page_host.set_hexpand(true);

        let app = Rc::new(App {
            gtk: gtk_app.clone(),
            ext: Extensions::default(),
            http,
            session,
            youtube,
            streams,
            images,
            player,
            tracker,
            channels: ChannelDirectory::load(),
            settings: SettingsStore::load(),
            search_history: SearchHistory::load(),
            window: OnceCell::new(),
            toasts: crate::ui::toast::Toaster::new(),
            page_host,
            nav: RefCell::default(),
            plugins: OnceCell::new(),
        });
        APP.with(|a| {
            let mut slot = a.borrow_mut();
            anyhow::ensure!(slot.is_none(), "the app was started twice");
            *slot = Some(app.clone());
            Ok(())
        })?;
        provide_services();

        step("app");
        adw::StyleManager::default().set_color_scheme(adw::ColorScheme::ForceDark);
        app.ext.theme.add_css(include_str!("ui/style.css"));
        if let Some(display) = gtk::gdk::Display::default() {
            ui::icons::install(&display);
        }
        ui::cursor::install();
        commands::register(&app);
        social::register(&app);
        crate::playlists::register(&app);
        crate::downloads::register(&app);
        search::register(&app);
        ui::register(&app);
        step("theme, commands, components");
        app.tracker.attach(&app.player);
        crate::playback::init();
        ui::player_dock::init();
        crate::media_controls::init();
        app.forward_player_events();

        // Plugins run before the window exists, so they can replace any
        // built-in component, command or key binding.
        let _ = app.plugins.set(PluginHost::start(&app));
        step("plugins");

        app.build_window();
        step("window");
        app.ext.events.emit("app.ready", &Value::Null);

        // Home either way, as youtube.com: signed out, YouTube's own
        // picks, and "Sign in" at the top.
        app.ext
            .events
            .on("auth.signed_in", |_| crate::app::app().load_signed_in());
        app.navigate("home", Value::Null, false);
        let _ = app.ext.commands.run("auth.restore", Value::Null);
        step("first page");
        // Browsing on Windows should keep its memory available until playback
        // actually needs the resolver.
        #[cfg(not(windows))]
        // Warm the stream resolver while browsing. A watch page or an active
        // player already requests what it needs through the playback path.
        glib::timeout_add_local_once(std::time::Duration::from_millis(1500), || {
            if let Some(app) = try_app()
                && app.current_page().as_deref() != Some("watch")
                && app.player.state().video_id.is_none()
            {
                app.streams.warm_up();
            }
        });
        Ok(())
    }

    fn build_window(self: &Rc<Self>) {
        let t = std::time::Instant::now();
        let step =
            |name: &str| tracing::debug!(target: "startup", "  window, {name}: {:?}", t.elapsed());
        let geometry = gtk::gdk::Display::default()
            .and_then(|d| d.monitors().item(0))
            .and_downcast::<gtk::gdk::Monitor>()
            .map(|m| m.geometry());
        let (default_width, default_height) = geometry
            .map(|g| {
                (
                    (g.width() * 90 / 100).clamp(960, 1440),
                    (g.height() * 88 / 100).clamp(640, 900),
                )
            })
            .unwrap_or((1280, 780));
        let window = adw::ApplicationWindow::builder()
            .application(&self.gtk)
            .title("yt-rs")
            .default_width(default_width)
            .default_height(default_height)
            .build();
        window.add_css_class("yt-window");
        window.set_widget_name("main-window");
        step("made");
        self.toasts
            .set_child(&self.ext.components.build("shell", &Value::Null));
        step("shell built");
        window.set_content(Some(self.toasts.widget()));
        window.add_controller(crate::commands::key_controller());
        window.add_controller(crate::commands::mouse_controller());
        let unfocus_click = gtk::GestureClick::new();
        unfocus_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        unfocus_click.set_button(0);
        unfocus_click.connect_pressed(|gesture, _, x, y| {
            let Some(window) = gesture.widget().and_downcast::<gtk::Window>() else {
                return;
            };
            let Some(focus) = GtkWindowExt::focus(&window) else {
                return;
            };
            let is_text =
                focus.is::<gtk::Text>() || focus.is::<gtk::Entry>() || focus.is::<gtk::TextView>();
            if !is_text {
                return;
            }
            let keep_focus = window.pick(x, y, gtk::PickFlags::DEFAULT).is_some_and(|w| {
                if w == focus || w.is_ancestor(&focus) || focus.is_ancestor(&w) {
                    return true;
                }
                let mut cur = Some(w);
                while let Some(node) = cur {
                    if node.has_css_class("search-box")
                        || node.is::<gtk::Popover>()
                        || node.is::<gtk::Entry>()
                        || node.is::<gtk::TextView>()
                    {
                        return true;
                    }
                    cur = node.parent();
                }
                false
            });
            if !keep_focus {
                GtkWindowExt::set_focus(&window, None::<&gtk::Widget>);
            }
        });
        window.add_controller(unfocus_click);
        window.connect_fullscreened_notify(|w| {
            if let Some(app) = try_app() {
                app.ext.events.emit(
                    "window.fullscreen",
                    &json!({ "fullscreen": w.is_fullscreen() }),
                );
            }
        });
        window.connect_close_request(|_| {
            prepare_shutdown();
            glib::Propagation::Proceed
        });
        let _ = self.window.set(window.clone());
        window.present();
        // On Windows, DirectComposition + Vulkan can present the first frame
        // with a stale pre-DPI clip rect; queue a resize once idle and shortly
        // after realize so the swapchain matches the realized client area.
        #[cfg(windows)]
        {
            let weak = window.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(w) = weak.upgrade() {
                    w.queue_resize();
                }
            });
            let weak = window.downgrade();
            glib::timeout_add_local_once(std::time::Duration::from_millis(60), move || {
                if let Some(w) = weak.upgrade() {
                    w.queue_resize();
                }
            });
        }
        step("presented");
    }

    /// What the app shows for the signed-in user: their account (name and
    /// picture) and their subscriptions (for channel avatars).
    fn load_signed_in(self: &Rc<Self>) {
        social::load_account();
        self.channels.refresh();
    }

    #[export(skip = "a widget (plugins have app.window())")]
    pub fn window(&self) -> Option<adw::ApplicationWindow> {
        self.window.get().cloned()
    }

    #[export(skip = "a reference into the app (plugins are listed by app.plugins)")]
    pub fn plugins(&self) -> Option<&PluginHost> {
        self.plugins.get()
    }

    /// The container pages are shown in. A replacement `shell` component
    /// must put this somewhere in its layout.
    #[export(skip = "a widget (plugins have app.page_host())")]
    pub fn page_host(&self) -> gtk::Stack {
        self.page_host.clone()
    }

    /// Shows a message in a toast.
    pub fn toast(&self, message: &str) {
        self.toasts.show(&serde_json::json!({ "message": message }));
    }

    /// Shows a toast with the `toast` component's properties: a message,
    /// and maybe an action (`{ label, command, args }`) and how long.
    pub fn toast_with(&self, props: &Value) {
        self.toasts.show(props);
    }

    pub fn dismiss_toast(&self) {
        self.toasts.dismiss();
    }

    pub fn current_page(&self) -> Option<String> {
        self.nav.borrow().current.as_ref().map(|(p, _)| p.clone())
    }

    /// The arguments the current page was shown with.
    pub fn current_args(&self) -> Option<Value> {
        self.nav.borrow().current.as_ref().map(|(_, a)| a.clone())
    }

    /// Shows a page. `remember` puts the current page on the back stack
    /// (unless it is this page with these arguments), which also ends any
    /// way forward. Going back to a page shows it with the arguments it had,
    /// so the channel page shows that channel again and the watch page plays
    /// that video again.
    pub fn navigate(&self, page: &str, args: Value, remember: bool) {
        let Some(info) = self.ext.pages.get(page) else {
            self.toast(&format!("Unknown page: {page}"));
            return;
        };
        let args = if args.is_null() {
            info.args.clone()
        } else {
            args
        };
        let component = info.component();

        let widget = {
            let mut nav = self.nav.borrow_mut();
            let entry = (page.to_owned(), args.clone());
            if remember
                && let Some(current) = nav.current.take()
                && current != entry
            {
                nav.history.push(current);
                if nav.history.len() > MAX_HISTORY {
                    nav.history.remove(0);
                }
                nav.forward.clear();
            }
            nav.current = Some(entry);
            nav.kept.get(page).cloned()
        };
        let widget = match widget {
            Some(w) if self.ext.components.update(component, &w, &args) => w,
            existing => {
                if let Some(old) = existing {
                    self.page_host.remove(&old);
                }
                let w = self.ext.components.build(component, &args);
                self.page_host.add_named(&w, Some(page));
                {
                    let mut nav = self.nav.borrow_mut();
                    nav.built.retain(|(_, weak)| weak.upgrade().is_some());
                    nav.built.push((page.to_owned(), w.downgrade()));
                }
                if info.keep {
                    self.nav
                        .borrow_mut()
                        .kept
                        .insert(page.to_owned(), w.clone());
                }
                w
            }
        };
        self.page_host.set_visible_child(&widget);
        // Pages that aren't kept are dropped once they're out of view.
        self.drop_hidden_pages(&widget);
        runtime::release_memory_soon();
        let (back, forward) = (self.can_go_back(), self.can_go_forward());
        self.ext.events.emit(
            "page.changed",
            &json!({ "page": page, "args": args, "back": back, "forward": forward }),
        );
    }

    fn drop_hidden_pages(&self, visible: &gtk::Widget) {
        // After the crossfade, which shows the page being left fading out:
        // without it, the new page fades in from nothing.
        if self.page_host.is_transition_running() {
            let handler: Rc<RefCell<Option<glib::SignalHandlerId>>> = Rc::default();
            let slot = handler.clone();
            let id = self
                .page_host
                .connect_transition_running_notify(move |host| {
                    if host.is_transition_running() {
                        return;
                    }
                    if let Some(id) = slot.borrow_mut().take() {
                        host.disconnect(id);
                    }
                    if let Some(current) = host.visible_child()
                        && let Some(app) = try_app()
                    {
                        app.drop_hidden_pages(&current);
                    }
                });
            *handler.borrow_mut() = Some(id);
            return;
        }
        let kept: Vec<gtk::Widget> = self.nav.borrow().kept.values().cloned().collect();
        let mut child = self.page_host.first_child();
        while let Some(w) = child {
            child = w.next_sibling();
            if &w != visible && !kept.contains(&w) {
                self.page_host.remove(&w);
            }
        }
    }

    /// The pages still alive, by name, though the window no longer holds
    /// them: leaked (something holds them strongly).
    pub fn pages_alive(&self) -> Vec<String> {
        let held: Vec<gtk::Widget> = {
            let mut held = Vec::new();
            let mut child = self.page_host.first_child();
            while let Some(page) = child {
                child = page.next_sibling();
                held.push(page);
            }
            held
        };
        self.nav
            .borrow()
            .built
            .iter()
            .filter_map(|(name, weak)| {
                weak.upgrade()
                    .filter(|w| !held.contains(w))
                    .map(|_| name.clone())
            })
            .collect()
    }

    /// The pages the window holds (the one on screen, kept ones, and one
    /// fading out).
    pub fn pages_held(&self) -> usize {
        let mut count = 0;
        let mut child = self.page_host.first_child();
        while let Some(page) = child {
            count += 1;
            child = page.next_sibling();
        }
        count
    }

    pub fn back(&self) -> bool {
        self.step(false)
    }

    pub fn forward(&self) -> bool {
        self.step(true)
    }

    pub fn can_go_back(&self) -> bool {
        !self.nav.borrow().history.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.nav.borrow().forward.is_empty()
    }

    /// Goes one page back, or forward again.
    fn step(&self, forward: bool) -> bool {
        let target = {
            let mut nav = self.nav.borrow_mut();
            let target = if forward {
                nav.forward.pop()
            } else {
                nav.history.pop()
            };
            let Some(target) = target else {
                return false;
            };
            if let Some(current) = nav.current.clone() {
                if forward {
                    nav.history.push(current);
                } else {
                    nav.forward.push(current);
                }
            }
            target
        };
        self.navigate(&target.0, target.1, false);
        true
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        if let Some(window) = self.window() {
            window.set_fullscreened(fullscreen);
        }
    }

    /// Re-emits player changes on the event bus as `player.*` events, for
    /// plugins. Position updates are limited to four per second.
    fn forward_player_events(&self) {
        use crate::player::PlayerEvent as E;
        let last_position = std::cell::Cell::new(0.0f64);
        self.player.connect(move |event, state| {
            let Some(app) = try_app() else { return };
            let events = &app.ext.events;
            let (name, payload) = match event {
                E::Loading { video_id } => ("player.loading", json!({ "video_id": video_id })),
                E::Loaded => (
                    "player.loaded",
                    json!({ "video_id": state.video_id, "live": app.player.is_live() }),
                ),
                E::Position(p) => {
                    if (p - last_position.get()).abs() < 0.25
                        || !events.has_handlers("player.position")
                    {
                        return;
                    }
                    last_position.set(*p);
                    (
                        "player.position",
                        json!({ "position": p, "duration": state.duration }),
                    )
                }
                E::Duration(d) => ("player.duration", json!({ "duration": d })),
                E::Paused(p) => ("player.paused", json!({ "paused": p })),
                E::Buffering(b) => ("player.buffering", json!({ "buffering": b })),
                E::Buffered => return,
                E::Volume { volume, muted } => {
                    ("player.volume", json!({ "volume": volume, "muted": muted }))
                }
                E::Seeking { from, to } => ("player.seeking", json!({ "from": from, "to": to })),
                E::Seeked { position } => ("player.seeked", json!({ "position": position })),
                E::AudioFailed => ("player.audio_failed", json!({ "video_id": state.video_id })),
                E::Ended => ("player.ended", json!({ "video_id": state.video_id })),
                E::Error(message) => ("player.error", json!({ "message": message })),
                E::Stopped => ("player.stopped", Value::Null),
                E::Speed(speed) => ("player.speed", json!({ "speed": speed })),
                E::Settings => (
                    "player.settings",
                    json!({
                        "quality": state.quality,
                        "auto_quality": state.auto_quality,
                        "captions": state.captions,
                        "looping": state.looping,
                        "stable_volume": state.stable_volume,
                    }),
                ),
            };
            events.emit(name, &payload);
        });
    }
}

/// Runs while the GTK main loop, window, and GDK GL display are still alive
/// when the window begins closing.
pub fn prepare_shutdown() {
    if let Some(app) = try_app() {
        app.player.stop();
        crate::ui::player_dock::shut_down();
    }
}

/// Runs when the app quits: sends the last watch-time report, waiting for
/// it briefly since the main loop has stopped, and releases mpv, GL, image
/// cache, protocol, and Tokio worker resources cleanly. Strictly idempotent.
#[yt_export::export(skip = "the app's last step at exit (plugins quit with app.quit)")]
pub fn shutdown() {
    let already = SHUTTING_DOWN.with(|s| s.replace(true));
    if already {
        return;
    }
    let app = APP.with(|a| a.borrow_mut().take());
    if let Some(app) = app {
        let position = app.player.state().position;
        app.tracker
            .finish_blocking_at(position, std::time::Duration::from_secs(2));
        app.settings.flush();
        app.player.stop();
        // Free the render context before dropping the app's mpv handle.
        crate::ui::player_dock::shut_down();
        app.images.clear_memory();
        crate::player::protocol::clear();
        for window in app.gtk.windows() {
            window.destroy();
        }
        // Drop app services explicitly so Mpv::drop runs on the main thread
        // before Tokio worker threads and process DLLs tear down.
        drop(app);
    }
    crate::runtime::shutdown();
}
