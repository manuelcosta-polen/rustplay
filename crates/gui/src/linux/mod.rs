// The Linux interface: a GTK 4 + libadwaita window with the same three areas as on Windows
// (receive, send, settings). It drives the shared `Backend` and keeps `Settings` in the same
// plist file (under ~/.local/share/rustplay).

use std::cell::RefCell;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use gtk4 as gtk;
use gtk4::glib;
use libadwaita as adw;
use rustplay_core::mdns::DiscoveredDevice;
use rustplay_rx::{
    AccessConfig, AccessPolicy, CaptureOptions, MirrorTexts, PinConfig, ReceiverConfig, RxEvent,
    Scaling, VideoTexts, WindowOptions,
};
use rustplay_tx::MirrorOptions;

use crate::backend::{Backend, Command, Event, device_key};
use crate::i18n::{t, tf};
use crate::settings::{
    DeviceState, LATENCY_MS, QUALITY_KEYS, RECV_SIZES, RESOLUTION_CAPS, RESOLUTION_KEYS, Settings,
};

const APP_ID: &str = "io.github.alvarilloo.RustPlay";
const RECEIVER_PORT: u16 = 7000;
const POLL: Duration = Duration::from_millis(50);
const AUTO_DISCOVER: Duration = Duration::from_secs(30);

pub fn main() -> ExitCode {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let settings = Settings::load();
    crate::i18n::apply(settings.language);
    let app = adw::Application::builder().application_id(APP_ID).build();
    let state: Rc<RefCell<Option<Rc<App>>>> = Rc::default();
    let keep = Rc::clone(&state);
    app.connect_activate(move |app| {
        if let Some(existing) = keep.borrow().as_ref() {
            existing.window.present();
            return;
        }
        // The mirror, video and photo windows are created on this (the GTK) thread.
        rustplay_core::media::ui::adopt_current_thread();
        match App::new(app, Settings::load()) {
            Ok(created) => *keep.borrow_mut() = Some(created),
            Err(e) => {
                tracing::error!("no se pudo iniciar: {e}");
                app.quit();
            }
        }
    });
    let code = app.run_with_args::<&str>(&[]);
    if let Some(app) = state.borrow_mut().take() {
        app.shutdown();
    }
    if code == glib::ExitCode::SUCCESS {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Mirror {
    Idle,
    Connecting(String),
    Active(String),
    Stopping(String),
}

struct Ui {
    toasts: adw::ToastOverlay,
    recv_status: adw::ActionRow,
    recv_switch: adw::SwitchRow,
    send_status: adw::ActionRow,
    devices: adw::PreferencesGroup,
    device_rows: Vec<gtk::Widget>,
    pin_dialog: Option<adw::MessageDialog>,
}

struct State {
    settings: Settings,
    receiver_on: bool,
    running_name: String,
    devices: Vec<DiscoveredDevice>,
    // This PC's own receiver, which shows up in its own search and is hidden from the list.
    own_id: String,
    mirror: Mirror,
    connected: Vec<String>,
    activity: Option<String>,
}

pub struct App {
    window: adw::ApplicationWindow,
    backend: RefCell<Option<Backend>>,
    state: RefCell<State>,
    ui: RefCell<Ui>,
}

impl App {
    fn new(app: &adw::Application, settings: Settings) -> std::io::Result<Rc<Self>> {
        let wake: crate::backend::Wake = Arc::new(|| glib::MainContext::default().wakeup());
        let backend = Backend::start_with(wake)?;

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("RustPlay")
            .default_width(760)
            .default_height(720)
            .build();
        let stack = adw::ViewStack::new();
        let switcher = adw::ViewSwitcher::builder()
            .stack(&stack)
            .policy(adw::ViewSwitcherPolicy::Wide)
            .build();
        let header = adw::HeaderBar::new();
        header.set_title_widget(Some(&switcher));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&stack));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&toasts));
        window.set_content(Some(&toolbar));

        let recv_status = adw::ActionRow::builder()
            .title(t("receive.hero.off"))
            .subtitle(t("receive.subtitle"))
            .build();
        let recv_switch = adw::SwitchRow::builder()
            .title(t("tray.receive"))
            .active(settings.receiver_enabled)
            .build();
        let send_status = adw::ActionRow::builder()
            .title(t("send.hero.searching"))
            .subtitle(t("send.subtitle"))
            .build();
        let devices = adw::PreferencesGroup::builder()
            .title(t("send.devices.title"))
            .build();

        let this = Rc::new(Self {
            window: window.clone(),
            backend: RefCell::new(Some(backend)),
            state: RefCell::new(State {
                settings,
                receiver_on: false,
                running_name: String::new(),
                devices: Vec::new(),
                own_id: rustplay_core::identity::Identity::load_or_create()
                    .map(|i| hex_id(&i.device_id_string()))
                    .unwrap_or_default(),
                mirror: Mirror::Idle,
                connected: Vec::new(),
                activity: None,
            }),
            ui: RefCell::new(Ui {
                toasts,
                recv_status: recv_status.clone(),
                recv_switch: recv_switch.clone(),
                send_status: send_status.clone(),
                devices: devices.clone(),
                device_rows: Vec::new(),
                pin_dialog: None,
            }),
        });

        let receive = this.build_receive_page(&recv_status, &recv_switch);
        stack.add_titled_with_icon(
            &receive,
            Some("receive"),
            t("nav.receive"),
            "computer-symbolic",
        );
        let send = this.build_send_page(&send_status, &devices);
        stack.add_titled_with_icon(&send, Some("send"), t("nav.send"), "video-display-symbolic");
        let settings_page = this.build_settings_page();
        stack.add_titled_with_icon(
            &settings_page,
            Some("settings"),
            t("nav.settings"),
            "emblem-system-symbolic",
        );

        {
            let weak = Rc::downgrade(&this);
            glib::timeout_add_local(POLL, move || {
                let Some(app) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                app.pump();
                glib::ControlFlow::Continue
            });
        }
        {
            let weak = Rc::downgrade(&this);
            glib::timeout_add_local(AUTO_DISCOVER, move || {
                let Some(app) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                if app.state.borrow().settings.auto_discover
                    && app.state.borrow().mirror == Mirror::Idle
                {
                    app.send(Command::Discover);
                }
                glib::ControlFlow::Continue
            });
        }
        this.send(Command::Discover);
        if this.state.borrow().settings.receiver_enabled {
            this.start_receiver();
        }
        window.present();
        Ok(this)
    }

    fn send(&self, command: Command) {
        if let Some(b) = self.backend.borrow().as_ref() {
            b.send(command);
        }
    }

    fn shutdown(&self) {
        if let Some(b) = self.backend.borrow_mut().take() {
            b.shutdown();
        }
    }

    fn toast(&self, text: &str) {
        self.ui.borrow().toasts.add_toast(adw::Toast::new(text));
    }

    fn save(&self) {
        self.state.borrow().settings.save();
    }

    // ------------------------------------------------------------------------------ receive

    fn build_receive_page(
        self: &Rc<Self>,
        status: &adw::ActionRow,
        enabled: &adw::SwitchRow,
    ) -> adw::PreferencesPage {
        let page = adw::PreferencesPage::new();
        let s = self.state.borrow().settings.clone();

        let top = adw::PreferencesGroup::new();
        status.add_prefix(&gtk::Image::from_icon_name("network-wireless-symbolic"));
        top.add(status);
        top.add(enabled);
        let name = adw::EntryRow::builder()
            .title(t("receive.settings.name"))
            .show_apply_button(true)
            .build();
        name.set_text(&s.receiver_name);
        top.add(&name);
        page.add(&top);
        {
            let app = Rc::clone(self);
            enabled.connect_active_notify(move |row| {
                app.state.borrow_mut().settings.receiver_enabled = row.is_active();
                app.save();
                if row.is_active() {
                    app.start_receiver()
                } else {
                    app.stop_receiver()
                }
            });
            let app = Rc::clone(self);
            name.connect_apply(move |row| {
                let text = row.text().trim().to_string();
                if text.is_empty() {
                    app.toast(t("error.missing_name_body"));
                    return;
                }
                app.state.borrow_mut().settings.receiver_name = text;
                app.save();
                app.restart_receiver();
            });
        }

        let window = adw::PreferencesGroup::builder()
            .title(t("receive.settings.window"))
            .description(t("receive.settings.window_desc"))
            .build();
        let quality = adw::PreferencesGroup::builder()
            .title(t("receive.settings.quality"))
            .description(t("receive.settings.quality_desc"))
            .build();
        let sound = adw::PreferencesGroup::builder()
            .title(t("receive.settings.sound"))
            .description(t("receive.settings.sound_desc"))
            .build();
        let access = adw::PreferencesGroup::builder()
            .title(t("receive.access.who"))
            .description(t("receive.access.who_desc"))
            .build();
        let capture = adw::PreferencesGroup::builder()
            .title(t("receive.capture.settings"))
            .build();

        let sizes: Vec<String> = RECV_SIZES
            .iter()
            .map(|(w, h)| format!("{w} × {h}"))
            .collect();
        self.combo(
            &quality,
            t("receive.settings.resolution"),
            t("receive.settings.resolution_desc"),
            &sizes,
            s.receiver_size,
            |s, i| s.receiver_size = i,
            false,
        );
        let fps = ["30 fps".to_string(), "60 fps".to_string()];
        self.combo(
            &quality,
            t("send.settings.fps"),
            t("receive.settings.fps_desc"),
            &fps,
            usize::from(s.receiver_fps >= 60),
            |s, i| s.receiver_fps = if i == 1 { 60 } else { 30 },
            false,
        );

        self.switch(
            &window,
            t("receive.settings.fullscreen"),
            "",
            s.receiver_fullscreen,
            |s, v| s.receiver_fullscreen = v,
            false,
        );
        let scaling = [
            t("receive.settings.scaling.fit"),
            t("receive.settings.scaling.fill"),
            t("receive.settings.scaling.stretch"),
        ]
        .map(String::from);
        self.combo(
            &window,
            t("receive.settings.scaling"),
            t("receive.settings.scaling_desc"),
            &scaling,
            s.receiver_scaling,
            |s, i| s.receiver_scaling = i,
            false,
        );
        self.switch(
            &window,
            t("receive.settings.controls"),
            t("receive.settings.controls_desc"),
            s.receiver_controls,
            |s, v| s.receiver_controls = v,
            false,
        );
        self.switch(
            &window,
            t("receive.settings.stats"),
            t("receive.settings.stats_desc"),
            s.receiver_stats,
            |s, v| s.receiver_stats = v,
            false,
        );
        self.switch(
            &window,
            t("receive.settings.borderless"),
            "",
            s.receiver_borderless,
            |s, v| s.receiver_borderless = v,
            false,
        );
        self.switch(
            &window,
            t("receive.settings.backdrop"),
            t("receive.settings.backdrop_desc"),
            s.receiver_backdrop,
            |s, v| s.receiver_backdrop = v,
            false,
        );
        self.switch(
            &window,
            t("receive.settings.multi"),
            "",
            s.receiver_multi,
            |s, v| s.receiver_multi = v,
            false,
        );
        let keep = [
            t("receive.settings.keep.off"),
            t("receive.settings.keep.1min"),
            t("receive.settings.keep.5min"),
            t("receive.settings.keep.always"),
        ]
        .map(String::from);
        self.combo(
            &window,
            t("receive.settings.keep"),
            "",
            &keep,
            s.receiver_keep,
            |s, i| s.receiver_keep = i,
            false,
        );
        self.switch(
            &window,
            t("receive.settings.app_videos"),
            "",
            s.receiver_app_videos,
            |s, v| s.receiver_app_videos = v,
            false,
        );
        self.switch(
            &window,
            t("receive.settings.app_photos"),
            "",
            s.receiver_app_photos,
            |s, v| s.receiver_app_photos = v,
            false,
        );

        self.switch(
            &sound,
            t("receive.settings.audio"),
            t("receive.settings.audio_desc"),
            s.receiver_audio,
            |s, v| s.receiver_audio = v,
            false,
        );
        let outputs = rustplay_core::media::audio::render_devices().unwrap_or_default();
        let mut names = vec![t("receive.settings.output.default").to_string()];
        names.extend(outputs.iter().map(|d| d.name.clone()));
        let current = outputs
            .iter()
            .position(|d| d.id == s.receiver_output)
            .map_or(0, |i| i + 1);
        let ids: Vec<String> = outputs.iter().map(|d| d.id.clone()).collect();
        self.combo(
            &sound,
            t("receive.settings.output"),
            t("receive.settings.output_desc"),
            &names,
            current,
            move |s, i| {
                s.receiver_output = i
                    .checked_sub(1)
                    .and_then(|i| ids.get(i).cloned())
                    .unwrap_or_default();
            },
            false,
        );

        let policies = [
            t("receive.access.everyone"),
            t("receive.access.allowed_only"),
            t("receive.access.ask"),
        ]
        .map(String::from);
        self.combo(
            &access,
            t("receive.access.who"),
            "",
            &policies,
            s.access_policy,
            |s, i| s.access_policy = i,
            false,
        );
        // The PIN is announced over mDNS: changing it restarts the receiver.
        self.switch(
            &access,
            t("receive.access.pin"),
            "",
            s.receiver_pin,
            |s, v| s.receiver_pin = v,
            true,
        );

        self.switch(
            &capture,
            t("receive.capture.audio"),
            t("receive.capture.audio_desc"),
            s.record_audio,
            |s, v| s.record_audio = v,
            false,
        );
        for (title, path) in [
            (t("receive.capture.videos_folder"), s.recordings_path()),
            (t("receive.capture.shots_folder"), s.screenshots_path()),
        ] {
            let row = adw::ActionRow::builder()
                .title(title)
                .subtitle(path.display().to_string())
                .build();
            let open = gtk::Button::builder()
                .icon_name("folder-open-symbolic")
                .valign(gtk::Align::Center)
                .tooltip_text(t("receive.capture.open_folder"))
                .build();
            open.add_css_class("flat");
            open.connect_clicked(move |_| {
                let _ = std::fs::create_dir_all(&path);
                let uri = glib::filename_to_uri(&path, None)
                    .map(|u| u.to_string())
                    .unwrap_or_default();
                let _ = gtk::gio::AppInfo::launch_default_for_uri(
                    &uri,
                    gtk::gio::AppLaunchContext::NONE,
                );
            });
            row.add_suffix(&open);
            capture.add(&row);
        }

        for g in [&window, &quality, &sound, &access, &capture] {
            page.add(g);
        }
        page
    }

    fn switch(
        self: &Rc<Self>,
        group: &adw::PreferencesGroup,
        title: &str,
        subtitle: &str,
        value: bool,
        set: fn(&mut Settings, bool),
        restart: bool,
    ) {
        let row = adw::SwitchRow::builder().title(title).active(value).build();
        if !subtitle.is_empty() {
            row.set_subtitle(subtitle);
        }
        let app = Rc::clone(self);
        row.connect_active_notify(move |row| {
            set(&mut app.state.borrow_mut().settings, row.is_active());
            app.settings_changed(restart);
        });
        group.add(&row);
    }

    #[allow(clippy::too_many_arguments)]
    fn combo(
        self: &Rc<Self>,
        group: &adw::PreferencesGroup,
        title: &str,
        subtitle: &str,
        items: &[String],
        selected: usize,
        set: impl Fn(&mut Settings, usize) + 'static,
        restart: bool,
    ) {
        let model = gtk::StringList::new(&items.iter().map(String::as_str).collect::<Vec<_>>());
        let row = adw::ComboRow::builder()
            .title(title)
            .model(&model)
            .selected(selected.min(items.len().saturating_sub(1)) as u32)
            .build();
        if !subtitle.is_empty() {
            row.set_subtitle(subtitle);
        }
        let app = Rc::clone(self);
        row.connect_selected_notify(move |row| {
            set(
                &mut app.state.borrow_mut().settings,
                row.selected() as usize,
            );
            app.settings_changed(restart);
        });
        group.add(&row);
    }

    fn settings_changed(&self, restart: bool) {
        self.save();
        if !self.state.borrow().receiver_on {
            return;
        }
        if restart {
            self.restart_receiver();
        } else {
            let config = self.receiver_config();
            self.send(Command::UpdateReceiver(config));
        }
    }

    fn receiver_config(&self) -> ReceiverConfig {
        let state = self.state.borrow();
        let s = &state.settings;
        ReceiverConfig {
            name: state.running_name.clone(),
            port: RECEIVER_PORT,
            audio: s.receiver_audio,
            video: true,
            display_width: RECV_SIZES[s.receiver_size.min(RECV_SIZES.len() - 1)].0,
            display_height: RECV_SIZES[s.receiver_size.min(RECV_SIZES.len() - 1)].1,
            max_fps: s.receiver_fps,
            window: WindowOptions {
                fullscreen: s.receiver_fullscreen,
                always_on_top: s.receiver_on_top,
                lock_screen_backdrop: s.receiver_backdrop,
                scaling: match s.receiver_scaling {
                    1 => Scaling::Fill,
                    2 => Scaling::Stretch,
                    _ => Scaling::Fit,
                },
                vsync: s.receiver_vsync,
                high_quality_scaling: s.receiver_hq_scaling,
                controls: s.receiver_controls,
                open_app_button: true,
                stats: s.receiver_stats,
                borderless: s.receiver_borderless,
                blur_background: s.receiver_blur,
                lock_position: s.receiver_lock,
            },
            texts: mirror_texts(),
            audio_output: Some(s.receiver_output.clone()).filter(|id| !id.is_empty()),
            audio_delay_ms: s.receiver_audio_delay,
            keep_window: crate::settings::keep_window(s.receiver_keep),
            multiple_devices: s.receiver_multi,
            capture: CaptureOptions {
                recordings_dir: s.recordings_path(),
                screenshots_dir: s.screenshots_path(),
                record_audio: s.record_audio,
            },
            app_videos: s.receiver_app_videos,
            app_photos: s.receiver_app_photos,
            video_texts: video_texts(),
            video_languages: vec![crate::i18n::code().to_owned()],
            loopback_only: false,
            pin: PinConfig {
                required: s.receiver_pin,
                fixed: None,
            },
            access: AccessConfig {
                policy: match s.access_policy {
                    1 => AccessPolicy::AllowedOnly,
                    2 => AccessPolicy::Ask,
                    _ => AccessPolicy::Everyone,
                },
                allowed: s.devices_in(DeviceState::Allowed),
                blocked: s.devices_in(DeviceState::Blocked),
            },
        }
    }

    fn start_receiver(&self) {
        let name = {
            let state = self.state.borrow();
            let name = state.settings.receiver_name.trim().to_string();
            if name.is_empty() {
                rustplay_core::mdns::local_host_name()
            } else {
                name
            }
        };
        {
            let mut state = self.state.borrow_mut();
            state.running_name = name;
            state.receiver_on = true;
            state.connected.clear();
        }
        let config = self.receiver_config();
        self.send(Command::StartReceiver(config));
        self.refresh_receive_status();
    }

    fn stop_receiver(&self) {
        self.state.borrow_mut().receiver_on = false;
        self.send(Command::StopReceiver);
        self.refresh_receive_status();
    }

    fn restart_receiver(&self) {
        if self.state.borrow().receiver_on {
            self.send(Command::StopReceiver);
            self.start_receiver();
        }
    }

    fn refresh_receive_status(&self) {
        let state = self.state.borrow();
        let ui = self.ui.borrow();
        let (title, subtitle) = if !state.receiver_on {
            (
                t("receive.hero.off").to_string(),
                t("receive.subtitle").to_string(),
            )
        } else if let Some(name) = state.connected.last() {
            (
                tf("receive.hero.connected", &[("name", name)]),
                state
                    .activity
                    .clone()
                    .unwrap_or_else(|| t("receive.hero.waiting_share").to_string()),
            )
        } else {
            (
                tf("status.visible", &[("name", &state.running_name)]),
                t("receive.hero.starting_body").to_string(),
            )
        };
        ui.recv_status.set_title(&title);
        ui.recv_status.set_subtitle(&subtitle);
        if ui.recv_switch.is_active() != state.receiver_on {
            ui.recv_switch.set_active(state.receiver_on);
        }
    }

    // --------------------------------------------------------------------------------- send

    fn build_send_page(
        self: &Rc<Self>,
        status: &adw::ActionRow,
        devices: &adw::PreferencesGroup,
    ) -> adw::PreferencesPage {
        let page = adw::PreferencesPage::new();
        let s = self.state.borrow().settings.clone();
        let top = adw::PreferencesGroup::new();
        status.add_prefix(&gtk::Image::from_icon_name("video-display-symbolic"));
        top.add(status);
        page.add(&top);

        let refresh = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text(t("send.devices.refresh"))
            .valign(gtk::Align::Center)
            .build();
        refresh.add_css_class("flat");
        let app = Rc::clone(self);
        refresh.connect_clicked(move |_| app.send(Command::Discover));
        devices.set_header_suffix(Some(&refresh));
        page.add(devices);

        let options = adw::PreferencesGroup::builder()
            .title(t("send.settings.title"))
            .description(t("send.settings.quality_desc"))
            .build();
        let quality: Vec<String> = QUALITY_KEYS.iter().map(|k| t(k).to_string()).collect();
        self.combo(
            &options,
            t("send.settings.quality"),
            "",
            &quality,
            s.quality,
            |s, i| s.quality = i,
            false,
        );
        let resolutions: Vec<String> = RESOLUTION_KEYS.iter().map(|k| t(k).to_string()).collect();
        self.combo(
            &options,
            t("send.settings.resolution"),
            t("send.settings.resolution_desc"),
            &resolutions,
            s.resolution,
            |s, i| s.resolution = i,
            false,
        );
        let fps = ["30 fps".to_string(), "60 fps".to_string()];
        self.combo(
            &options,
            t("send.settings.fps"),
            t("send.settings.fps_desc"),
            &fps,
            usize::from(s.fps >= 60),
            |s, i| s.fps = if i == 1 { 60 } else { 30 },
            false,
        );
        self.switch(
            &options,
            t("send.settings.pointer"),
            t("send.settings.pointer_desc"),
            s.cursor,
            |s, v| s.cursor = v,
            false,
        );
        self.switch(
            &options,
            t("send.settings.audio"),
            t("send.settings.audio_desc"),
            s.audio,
            |s, v| s.audio = v,
            false,
        );
        self.switch(
            &options,
            t("send.source.window"),
            t("send.source_desc"),
            s.share_window,
            |s, v| s.share_window = v,
            false,
        );
        page.add(&options);
        page
    }

    fn rebuild_devices(self: &Rc<Self>) {
        let mut ui = self.ui.borrow_mut();
        let devices = ui.devices.clone();
        for row in ui.device_rows.drain(..) {
            devices.remove(&row);
        }
        let state = self.state.borrow();
        if state.devices.is_empty() {
            let row = adw::ActionRow::builder()
                .title(t("send.devices.none"))
                .build();
            ui.devices.add(&row);
            ui.device_rows.push(row.upcast());
            return;
        }
        for device in &state.devices {
            let key = device_key(device);
            let name = state
                .settings
                .alias(&key)
                .map_or_else(|| device.display_name().to_string(), str::to_string);
            let model = device.txt.get("model").cloned().unwrap_or_default();
            let address = device
                .addrs
                .iter()
                .find(|a| a.is_ipv4())
                .or_else(|| device.addrs.first())
                .map(ToString::to_string)
                .unwrap_or_default();
            let subtitle = if crate::privacy::hide_ips() {
                model
            } else {
                format!("{model}  ·  {address}")
            };
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&name).as_str())
                .subtitle(&subtitle)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("video-display-symbolic"));
            let busy = matches!(
                &state.mirror,
                Mirror::Active(k) | Mirror::Connecting(k) if *k == key
            );
            let button = gtk::Button::builder()
                .label(if busy {
                    t("common.stop")
                } else {
                    t("send.devices.mirror")
                })
                .valign(gtk::Align::Center)
                .build();
            button.add_css_class(if busy {
                "destructive-action"
            } else {
                "suggested-action"
            });
            let app = Rc::clone(self);
            let device = device.clone();
            button.connect_clicked(move |_| app.toggle_mirror(&device));
            row.add_suffix(&button);
            ui.devices.add(&row);
            ui.device_rows.push(row.upcast());
        }
    }

    fn toggle_mirror(self: &Rc<Self>, device: &DiscoveredDevice) {
        let key = device_key(device);
        let current = self.state.borrow().mirror.clone();
        match current {
            Mirror::Idle => {
                let options = {
                    let s = &self.state.borrow().settings;
                    MirrorOptions {
                        monitor: s.monitor,
                        // The desktop portal asks which window; any value selects "a window".
                        window: s.share_window.then_some(1),
                        fps: s.fps,
                        bitrate: s.bitrate(),
                        audio: s.audio,
                        volume_db: None,
                        max_height: RESOLUTION_CAPS[s.resolution.min(RESOLUTION_CAPS.len() - 1)],
                        cursor: s.cursor,
                        audio_latency_ms: LATENCY_MS[s.audio_latency.min(LATENCY_MS.len() - 1)],
                    }
                };
                let reconnect = self.state.borrow().settings.auto_reconnect;
                self.state.borrow_mut().mirror = Mirror::Connecting(key);
                self.send(Command::Mirror {
                    device: Box::new(device.clone()),
                    options,
                    reconnect,
                });
            }
            Mirror::Active(k) | Mirror::Connecting(k) if k == key => {
                self.state.borrow_mut().mirror = Mirror::Stopping(k);
                self.send(Command::StopMirror);
            }
            _ => {}
        }
        self.refresh_send_status();
        self.rebuild_devices();
    }

    fn device_name(&self, key: &str) -> String {
        let state = self.state.borrow();
        state
            .settings
            .alias(key)
            .map(str::to_string)
            .or_else(|| {
                state
                    .devices
                    .iter()
                    .find(|d| device_key(d) == key)
                    .map(|d| d.display_name().to_string())
            })
            .unwrap_or_else(|| t("common.the_tv").to_string())
    }

    fn refresh_send_status(&self) {
        let mirror = self.state.borrow().mirror.clone();
        let (title, subtitle) = match &mirror {
            Mirror::Idle => (
                t("send.hero.ready").to_string(),
                t("send.hero.ready_body").to_string(),
            ),
            Mirror::Connecting(k) => (
                tf("send.hero.connecting", &[("name", &self.device_name(k))]),
                String::new(),
            ),
            Mirror::Active(k) => (
                tf("send.hero.mirroring", &[("name", &self.device_name(k))]),
                String::new(),
            ),
            Mirror::Stopping(_) => (
                t("common.stopping").to_string(),
                t("send.hero.stopping_body").to_string(),
            ),
        };
        let ui = self.ui.borrow();
        ui.send_status.set_title(&glib::markup_escape_text(&title));
        ui.send_status.set_subtitle(&subtitle);
    }

    // ----------------------------------------------------------------------------- settings

    fn build_settings_page(self: &Rc<Self>) -> adw::PreferencesPage {
        let page = adw::PreferencesPage::new();
        let s = self.state.borrow().settings.clone();
        let general = adw::PreferencesGroup::builder()
            .title(t("settings.appearance"))
            .build();
        let languages = [t("settings.language.system"), "Español", "English"].map(String::from);
        self.combo(
            &general,
            t("settings.language"),
            "",
            &languages,
            s.language,
            |s, i| s.language = i,
            false,
        );
        page.add(&general);
        let connection = adw::PreferencesGroup::builder()
            .title(t("settings.connection"))
            .build();
        self.switch(
            &connection,
            t("settings.auto_discover"),
            t("settings.auto_discover_desc"),
            s.auto_discover,
            |s, v| s.auto_discover = v,
            false,
        );
        self.switch(
            &connection,
            t("settings.auto_reconnect"),
            "",
            s.auto_reconnect,
            |s, v| s.auto_reconnect = v,
            false,
        );
        page.add(&connection);
        let privacy = adw::PreferencesGroup::builder()
            .title(t("settings.privacy"))
            .build();
        self.switch(
            &privacy,
            t("settings.hide_ips"),
            t("settings.hide_ips_desc"),
            s.hide_ips,
            |s, v| s.hide_ips = v,
            false,
        );
        page.add(&privacy);
        crate::privacy::set_hide_ips(s.hide_ips);
        page
    }

    // ------------------------------------------------------------------------------- events

    fn pump(self: &Rc<Self>) {
        loop {
            let event = match self.backend.borrow().as_ref().and_then(Backend::poll) {
                Some(e) => e,
                None => break,
            };
            self.handle(event);
        }
    }

    fn handle(self: &Rc<Self>, event: Event) {
        match event {
            Event::Discovering => {
                if self.state.borrow().mirror == Mirror::Idle
                    && self.state.borrow().devices.is_empty()
                {
                    let ui = self.ui.borrow();
                    ui.send_status.set_title(t("send.hero.searching"));
                    ui.send_status.set_subtitle(t("send.hero.searching_body"));
                }
            }
            Event::Devices(list) => {
                let mut state = self.state.borrow_mut();
                let own = state.own_id.clone();
                state.devices = list
                    .into_iter()
                    .filter(|d| own.is_empty() || hex_id(&device_key(d)) != own)
                    .collect();
                drop(state);
                self.rebuild_devices();
                self.refresh_send_status();
            }
            Event::DiscoveryFailed(e) => self.toast(&format!("{}: {e}", t("error.discovery"))),
            Event::Connecting { key } | Event::Reconnecting { key, .. } => {
                self.state.borrow_mut().mirror = Mirror::Connecting(key);
                self.refresh_send_status();
            }
            Event::PinRequired { name } => self.ask_pin(&name),
            Event::Mirroring {
                key,
                width,
                height,
                encoder,
            } => {
                self.state.borrow_mut().mirror = Mirror::Active(key);
                self.refresh_send_status();
                self.ui.borrow().send_status.set_subtitle(&format!(
                    "{width} × {height}  ·  {}",
                    encoder.unwrap_or_default()
                ));
                self.rebuild_devices();
            }
            Event::MirrorEnded { key, error } => {
                self.state.borrow_mut().mirror = Mirror::Idle;
                if let Some(error) = error {
                    let name = self.device_name(&key);
                    self.toast(&format!(
                        "{} {error}",
                        tf("error.mirror", &[("name", &name)])
                    ));
                }
                self.refresh_send_status();
                self.rebuild_devices();
            }
            Event::Receiver(event) => self.handle_receiver(event),
            Event::ReceiverStopped { error } => {
                if let Some(error) = error {
                    self.toast(&format!("{}: {error}", t("error.receiver_stopped")));
                    self.state.borrow_mut().receiver_on = false;
                }
                self.refresh_receive_status();
            }
        }
    }

    fn handle_receiver(self: &Rc<Self>, event: RxEvent) {
        match event {
            RxEvent::Connected { name, .. } | RxEvent::DeviceSeen { name, .. } => {
                let name = name.unwrap_or_else(|| t("access.unknown_device").to_string());
                let mut state = self.state.borrow_mut();
                if !state.connected.contains(&name) {
                    state.connected.push(name);
                }
            }
            RxEvent::ClientName { name, .. } => {
                let mut state = self.state.borrow_mut();
                if let Some(last) = state.connected.last_mut() {
                    *last = name;
                } else {
                    state.connected.push(name);
                }
            }
            RxEvent::MirrorStarted { width, height, .. } => {
                self.state.borrow_mut().activity = Some(tf(
                    "receive.status.mirroring_size",
                    &[("width", &width), ("height", &height)],
                ));
            }
            RxEvent::MirrorSuspended { .. } => {
                self.state.borrow_mut().activity = Some(t("receive.status.locked").into())
            }
            RxEvent::AudioStarted { .. } => {
                self.state.borrow_mut().activity = Some(t("receive.status.audio").into())
            }
            RxEvent::VideoStarted { .. } => {
                self.state.borrow_mut().activity = Some(t("receive.status.video").into())
            }
            RxEvent::PhotosStarted { .. } => {
                self.state.borrow_mut().activity = Some(t("receive.status.photos").into())
            }
            RxEvent::MirrorStopped { .. }
            | RxEvent::VideoStopped
            | RxEvent::PhotosStopped
            | RxEvent::StreamStopped { .. } => {
                self.state.borrow_mut().activity = None;
            }
            RxEvent::Disconnected { .. } => {
                let mut state = self.state.borrow_mut();
                state.connected.pop();
                state.activity = None;
            }
            RxEvent::OpenApp => self.window.present(),
            RxEvent::PinShown { pin, .. } => self.show_pin(&pin),
            RxEvent::PinFinished { .. } => {
                if let Some(dialog) = self.ui.borrow_mut().pin_dialog.take() {
                    dialog.close();
                }
            }
            RxEvent::AccessRequest { id, peer, name, .. } => {
                self.ask_access(id, &peer.ip().to_string(), name)
            }
            RxEvent::RecordingSaved { path } => self.toast(&format!(
                "{} · {}",
                t("receive.capture.saved_video"),
                path.display()
            )),
            RxEvent::ScreenshotSaved { path } => self.toast(&format!(
                "{} · {}",
                t("receive.capture.saved_shot"),
                path.display()
            )),
            RxEvent::RecordingFailed { message } | RxEvent::ScreenshotFailed { message } => {
                self.toast(&format!("{}: {message}", t("receive.capture.failed")));
            }
            _ => {}
        }
        self.refresh_receive_status();
    }

    // The sender side: the TV shows a code that has to be typed here.
    fn ask_pin(self: &Rc<Self>, name: &str) {
        let dialog = adw::MessageDialog::new(
            Some(&self.window),
            Some(t("pin.title")),
            Some(&tf("pin.message", &[("digits", &4), ("name", &name)])),
        );
        let entry = gtk::Entry::builder()
            .input_purpose(gtk::InputPurpose::Digits)
            .max_length(8)
            .activates_default(true)
            .build();
        dialog.set_extra_child(Some(&entry));
        dialog.add_responses(&[("cancel", t("common.cancel")), ("pair", t("pin.pair"))]);
        dialog.set_response_appearance("pair", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("pair"));
        let app = Rc::clone(self);
        dialog.connect_response(None, move |_, response| {
            let code = entry.text().trim().to_string();
            app.send(Command::Pin(
                (response == "pair" && !code.is_empty()).then_some(code),
            ));
        });
        dialog.present();
    }

    // The receiver side: the code to type on the iPhone.
    fn show_pin(self: &Rc<Self>, pin: &str) {
        if let Some(old) = self.ui.borrow_mut().pin_dialog.take() {
            old.close();
        }
        let dialog = adw::MessageDialog::new(
            Some(&self.window),
            Some(t("access.pin.title")),
            Some(t("access.pin.body")),
        );
        let label = gtk::Label::new(Some(pin));
        label.add_css_class("title-1");
        label.set_selectable(true);
        dialog.set_extra_child(Some(&label));
        dialog.add_response("close", t("common.cancel"));
        dialog.present();
        self.window.present();
        self.ui.borrow_mut().pin_dialog = Some(dialog);
    }

    fn ask_access(self: &Rc<Self>, id: u64, address: &str, name: Option<String>) {
        let name = name.unwrap_or_else(|| t("access.unknown_device").to_string());
        let address = if crate::privacy::hide_ips() {
            "—".to_string()
        } else {
            address.to_string()
        };
        let dialog = adw::MessageDialog::new(
            Some(&self.window),
            Some(&tf("access.ask.title", &[("name", &name)])),
            Some(&tf("access.ask.body", &[("address", &address)])),
        );
        dialog.add_responses(&[
            ("deny", t("access.ask.deny")),
            ("allow", t("access.ask.allow")),
        ]);
        dialog.set_response_appearance("allow", adw::ResponseAppearance::Suggested);
        let app = Rc::clone(self);
        dialog.connect_response(None, move |_, response| {
            app.send(Command::AnswerAccess {
                id,
                allow: response == "allow",
            });
        });
        self.window.present();
        dialog.present();
    }
}

fn mirror_texts() -> MirrorTexts {
    MirrorTexts {
        lock_title: t("mirror.lock_title").to_owned(),
        lock_message: t("mirror.lock_message").to_owned(),
        unknown_device: t("mirror.unknown_device").to_owned(),
        fullscreen: t("mirror.controls.fullscreen").to_owned(),
        exit_fullscreen: t("mirror.controls.exit_fullscreen").to_owned(),
        open_app: t("mirror.controls.open_app").to_owned(),
        stop: t("mirror.controls.stop").to_owned(),
        record: t("mirror.controls.record").to_owned(),
        stop_recording: t("mirror.controls.stop_recording").to_owned(),
        screenshot: t("mirror.controls.screenshot").to_owned(),
        toast_fullscreen: t("mirror.toast.fullscreen").to_owned(),
        toast_recording: t("mirror.toast.recording").to_owned(),
        toast_screenshot: t("mirror.toast.screenshot").to_owned(),
        toast_mute: t("mirror.toast.mute").to_owned(),
        toast_blur: t("mirror.toast.blur").to_owned(),
        toast_cinema: t("mirror.toast.cinema").to_owned(),
        toast_lock: t("mirror.toast.lock").to_owned(),
        toast_stats: t("mirror.toast.stats").to_owned(),
        toast_topmost: t("mirror.toast.topmost").to_owned(),
        toast_on: t("mirror.toast.on").to_owned(),
        toast_off: t("mirror.toast.off").to_owned(),
        stats: t("mirror.stats").to_owned(),
        decoder_hardware: t("mirror.stats.hardware").to_owned(),
        decoder_software: t("mirror.stats.software").to_owned(),
        paused_title: t("mirror.paused_title").to_owned(),
        paused_message: t("mirror.paused_message").to_owned(),
    }
}

fn video_texts() -> VideoTexts {
    VideoTexts {
        play: t("video.controls.play").to_owned(),
        pause: t("video.controls.pause").to_owned(),
        fullscreen: t("mirror.controls.fullscreen").to_owned(),
        exit_fullscreen: t("mirror.controls.exit_fullscreen").to_owned(),
        stop: t("video.controls.stop").to_owned(),
        volume: t("video.controls.volume").to_owned(),
        mute: t("video.controls.mute").to_owned(),
        unmute: t("video.controls.unmute").to_owned(),
        speed: t("video.controls.speed").to_owned(),
        quality: t("video.controls.quality").to_owned(),
        quality_auto: t("video.controls.quality_auto").to_owned(),
        subtitles: t("video.controls.subtitles").to_owned(),
        subtitles_off: t("video.controls.subtitles_off").to_owned(),
        live: t("video.controls.live").to_owned(),
    }
}

// Device IDs compared as bare upper-case hex ("aa:bb:..." and "AABB..." match).
fn hex_id(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_hexdigit)
        .collect::<String>()
        .to_ascii_uppercase()
}
