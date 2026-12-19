use crate::components::osd_indicator::Params;
use crate::components::{osd_indicator, polkit_dialog};
use crate::cosmic_session::CosmicSessionProxy;
use crate::fl;
use crate::session_manager::SessionManagerProxy;
use crate::subscriptions::{dbus, keyboard_layout, polkit_agent};
use clap::Parser;
use cosmic::app::{CosmicFlags, Task};
use cosmic::cctk::sctk::shell::wlr_layer;
use cosmic::cctk::wayland_client::{self, Proxy};
use cosmic::core::AppType;
use cosmic::dbus_activation::Details;
use cosmic::iced::event::wayland::{self, LayerEvent, OutputEvent, OverlapNotifyEvent};
use cosmic::iced::event::{self, listen_with};
use cosmic::iced::keyboard::Key;
use cosmic::iced::keyboard::key::Named;
use cosmic::iced::platform_specific::shell::commands::activation::request_token;
use cosmic::iced::platform_specific::shell::commands::corner_radius::corner_radius;
use cosmic::iced::platform_specific::shell::commands::layer_surface::{
    Anchor, KeyboardInteractivity, destroy_layer_surface, set_margin,
};
use cosmic::iced::platform_specific::shell::commands::overlap_notify::overlap_notify;
use cosmic::iced::runtime::platform_specific::wayland::CornerRadius;
use cosmic::iced::runtime::platform_specific::wayland::layer_surface::{
    IcedMargin, IcedOutput, SctkLayerSurfaceSettings,
};
use cosmic::iced::runtime::{Action, platform_specific, task};
use cosmic::iced::widget::operation::focus;
use cosmic::iced::window::{self, Id as SurfaceId};
use cosmic::iced::{self, Alignment, Length, Limits, Point, Rectangle, Size, Subscription, time};
use cosmic::surface::action::{LiveSettings, simple_layer_shell};
use cosmic::widget::{self, autosize, button, container, icon, text};
use cosmic::{Apply, Element, theme};
use cosmic_comp_config::{CosmicCompConfig, XkbConfig, input::TouchpadOverride};
use cosmic_login1_zbus::manager::ManagerProxy;
use cosmic_settings_airplane_mode_subscription as airplane_mode;
use cosmic_settings_audio_client::{self as audio_client, CosmicAudioProxy};
use cosmic_settings_daemon_subscription as settings_daemon;
use cosmic_settings_upower_subscription::kbdbacklight::{
    KeyboardBacklightUpdate, kbd_backlight_subscription,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Display;
use std::process::Stdio;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};
use xkb_data::KeyboardLayout;
use zbus::Connection;

// Type alias for Wayland output. Matches what's used in SctkLayerSurfaceSettings
type WlOutput = cosmic::cctk::sctk::reexports::client::protocol::wl_output::WlOutput;

const COUNTDOWN_LENGTH: u8 = 60;
static CONFIRM_ID: LazyLock<iced::id::Id> = LazyLock::new(|| iced::id::Id::new("confirm-id"));
static CANCEL_ID: LazyLock<iced::id::Id> = LazyLock::new(|| iced::id::Id::new("cancel-id"));
static AUTOSIZE_DIALOG_ID: LazyLock<iced::id::Id> =
    LazyLock::new(|| iced::id::Id::new("autosize-id"));

#[derive(Parser, Debug, Serialize, Deserialize, Clone)]
#[command(author, version, about, long_about = None)]
#[command(propagate_version = true)]
pub struct Args {
    #[clap(subcommand)]
    pub subcommand: Option<OsdTask>,
}

#[derive(Debug, Serialize, Deserialize, Clone, clap::Subcommand)]
pub enum OsdTask {
    #[clap(about = "Display external display toggle indicator")]
    Display,
    #[clap(about = "Show numbers on all displays for identification")]
    IdentifyDisplays,
    #[clap(about = "Dismiss display identification numbers")]
    DismissDisplayIdentifiers,
    #[clap(about = "Toggle the on screen display and start the log out timer")]
    LogOut,
    #[clap(about = "Toggle the on screen display and start the restart timer")]
    Restart,
    #[clap(about = "Toggle the on screen display and start the shutdown timer")]
    Shutdown,
    #[clap(about = "Display touchpad toggle indicator")]
    Touchpad,
    #[clap(about = "Toggle the on screen display and start the restart to bios timer")]
    EnterBios,
    ConfirmHeadphones {
        #[arg(long)]
        device: u32,
        #[clap(skip)]
        selected_headset: bool,
    },
}

impl OsdTask {
    fn perform(self) -> Task<Msg> {
        let msg = |m| cosmic::action::app(Msg::Zbus(m));
        match self {
            OsdTask::EnterBios => cosmic::task::future(restart(true)).map(msg),
            OsdTask::LogOut => cosmic::task::future(log_out()).map(msg),
            OsdTask::Restart => cosmic::task::future(restart(false)).map(msg),
            OsdTask::Shutdown => cosmic::task::future(shutdown()).map(msg),
            OsdTask::ConfirmHeadphones {
                device,
                selected_headset,
            } => {
                tokio::spawn(async move {
                    if let Ok(mut client) = audio_client::connect().await {
                        if selected_headset {
                            _ = client.conn.select_headset_profile(device).await;
                        } else {
                            _ = client.conn.select_headphone_profile(device).await;
                        }
                    }
                });
                Task::none()
            }
            OsdTask::Touchpad => Task::none(),
            OsdTask::Display => Task::none(),
            OsdTask::IdentifyDisplays => Task::none(),
            OsdTask::DismissDisplayIdentifiers => Task::none(),
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ActiveLayout {
    layout: String,
    description: String,
    variant: String,
}

async fn restart(reboot_to_firmware_setup: bool) -> zbus::Result<()> {
    let connection = Connection::system().await?;
    let manager_proxy = ManagerProxy::new(&connection).await?;
    _ = manager_proxy
        .set_reboot_to_firmware_setup(reboot_to_firmware_setup)
        .await;
    manager_proxy.reboot(true).await
}

async fn shutdown() -> zbus::Result<()> {
    let connection = Connection::system().await?;
    let manager_proxy = ManagerProxy::new(&connection).await?;
    manager_proxy.power_off(true).await
}

async fn log_out() -> zbus::Result<()> {
    let session_type = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let connection = Connection::session().await?;
    match session_type.as_ref().map(|s| s.trim()) {
        Some("pop:GNOME") => {
            let manager_proxy = SessionManagerProxy::new(&connection).await?;
            manager_proxy.logout(0).await?;
        }
        // By default assume COSMIC
        _ => {
            let cosmic_session = CosmicSessionProxy::new(&connection).await?;
            cosmic_session.exit().await?;
        }
    }
    Ok(())
}

impl Display for OsdTask {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", serde_json::ser::to_string(self).unwrap())
    }
}

impl FromStr for OsdTask {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        serde_json::de::from_str(s)
    }
}

impl CosmicFlags for Args {
    type SubCommand = OsdTask;
    type Args = Vec<String>;

    fn action(&self) -> Option<&OsdTask> {
        self.subcommand.as_ref()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum DisplayMode {
    All,
    External,
}

#[derive(Clone, Debug)]
pub enum Msg {
    Action(OsdTask),
    AudioClient(super::audio::Message),
    Confirm,
    Cancel,
    Closed(SurfaceId),
    Countdown,
    DBus(dbus::Event),
    Display(Option<DisplayMode>),
    Focused,
    Headphones(bool),
    PolkitAgent(polkit_agent::Event),
    PolkitDialog((SurfaceId, polkit_dialog::Msg)),
    SettingsDaemon(settings_daemon::Event),
    OsdIndicator(osd_indicator::Msg),
    AirplaneMode(bool),
    KeyboardBacklight(KeyboardBacklightUpdate),
    Overlap(OverlapNotifyEvent),
    Size(window::Id, Size),
    Zbus(Result<(), zbus::Error>),
    SoundSettings,
    TouchpadEnabled(Option<TouchpadOverride>),
    ActivationToken(Option<String>),
    DisplayIdentifierSurface((SurfaceId, osd_indicator::Msg)),
    ResetDisplayIdentifierTimer(SurfaceId),
    CreateDisplayIdentifiers(Vec<(String, u32)>),
    DismissDisplayIdentifiers,
    OutputInfo(WlOutput, String),
    OutputRemoved(WlOutput),
    CompConfig(Box<CosmicCompConfig>),
    KeyboardLayout(keyboard_layout::Event),
}

enum Surface {
    PolkitDialog(polkit_dialog::State),
    OsdIndicator(osd_indicator::State),
}

pub(crate) struct App {
    core: cosmic::app::Core,
    connection: Option<zbus::Connection>,
    system_connection: Option<zbus::Connection>,
    surfaces: HashMap<SurfaceId, Surface>,
    indicator: Option<(SurfaceId, osd_indicator::State)>,
    max_display_brightness: Option<i32>,
    display_brightness: Option<i32>,
    max_keyboard_brightness: Option<i32>,
    keyboard_brightness: Option<i32>,
    audio: super::audio::model::Model,
    audio_client: Option<Rc<RefCell<audio_client::Client>>>,
    sink_last_playback: Instant,
    airplane_mode: Option<bool>,
    overlap: HashMap<String, Rectangle>,
    size: Option<Size>,
    action_to_confirm: Option<(SurfaceId, OsdTask, u8)>,
    wayland_outputs: HashMap<String, (WlOutput, String)>,
    display_identifier_displays: HashMap<SurfaceId, String>,
    identifiers_dismissed: bool,
    dummy_id: Option<window::Id>,
    margin: IcedMargin,
    layouts: Vec<KeyboardLayout>,
    active_layouts: Vec<ActiveLayout>,
    wayland_connection: Option<wayland_client::Connection>,
    keyboard_layout_group: Option<usize>,
    have_sink_volume: bool,
    have_source_volume: bool,
}

impl App {
    fn create_dummy_layer_surface(&mut self) -> Task<Msg> {
        let id = window::Id::unique();
        self.dummy_id = Some(id);
        Task::batch(vec![
            cosmic::surface::surface_task(simple_layer_shell::<Msg>(
                || LiveSettings {
                    padding: Some(IcedMargin::default()),
                    corners: Some(CornerRadius::default()),
                    blur: Some(false),
                },
                move || {
                    SctkLayerSurfaceSettings {
                        id,
                        layer: wlr_layer::Layer::Bottom,
                        keyboard_interactivity: wlr_layer::KeyboardInteractivity::None,
                        input_zone: Some(Vec::new()),
                        anchor: wlr_layer::Anchor::BOTTOM,
                        output:
                            cosmic::iced::runtime::platform_specific::wayland::layer_surface::IcedOutput::Active,
                        namespace: "cosmic_launcher_dummy".into(),
                        margin: IcedMargin::default(),
                        size: Some((Some(600), Some(200))),
                        exclusive_zone: -1,
                        size_limits: Limits::NONE,
                    }
                },
                None::<fn() -> Element<'static, cosmic::Action<Msg>>>,
            )),
            self.handle_overlap(),
        ])
    }

    fn create_indicator(&mut self, params: osd_indicator::Params) -> cosmic::app::Task<Msg> {
        if let Some((_id, state)) = &mut self.indicator {
            state
                .replace_params(params)
                .map(|x| cosmic::Action::App(Msg::OsdIndicator(x)))
        } else {
            let mut cmds = Vec::new();
            let id = SurfaceId::unique();
            let (state, cmd) = osd_indicator::State::new(id, params, self.margin);

            if let Some(old) = self.indicator.replace((id, state)) {
                cmds.push(destroy_layer_surface(old.0).map(cosmic::Action::App));
            }
            cmds.push(cmd);

            iced::Task::batch(cmds)
        }
    }

    fn handle_overlap(&mut self) -> Task<Msg> {
        let Some((id, state)) = self.indicator.as_mut() else {
            return Task::none();
        };
        if self.size.is_none_or(|s| s.height < 2. || s.width < 2.) {
            self.margin = IcedMargin::default();
            return corner_radius(
                *id,
                Some(CornerRadius {
                    top_left: 0,
                    top_right: 0,
                    bottom_left: 0,
                    bottom_right: 0,
                }),
            )
            .discard();
        }

        let is_display_number = matches!(state.params(), &Params::DisplayNumber(_));

        if let Some((bl, br, tl, tr)) = self.size.as_ref().map(|s| {
            let mut s = *s;
            s.width = 600.;
            s.height += 48.;
            let offset = if is_display_number {
                0.
            } else {
                (200.0 - s.height).max(0.)
            };
            (
                Rectangle::new(
                    Point::new(0., offset + s.height / 2.),
                    Size::new(s.width / 2., offset + s.height / 2.),
                ),
                Rectangle::new(
                    Point::new(s.width / 2., offset + s.height / 2.),
                    Size::new(s.width / 2., s.height / 2.),
                ),
                Rectangle::new(
                    Point::new(0., offset),
                    Size::new(s.width / 2., s.height / 2.),
                ),
                Rectangle::new(
                    Point::new(s.width / 2., offset),
                    Size::new(s.width / 2., s.height / 2.),
                ),
            )
        }) {
            let (mut top, mut left, mut bottom, mut right) = if is_display_number {
                (0, 0, 48, 0) // Top margin for display numbers
            } else {
                (0, 0, 48, 0) // Bottom margin for other OSDs
            };
            for overlap in self.overlap.values() {
                let tl = tl.intersects(overlap);
                let tr = tr.intersects(overlap);
                let bl = bl.intersects(overlap);
                let br = br.intersects(overlap);

                if bl && br {
                    bottom += overlap.height as i32;
                    continue;
                }
                if tl && tr {
                    top += overlap.height as i32;
                    continue;
                }
                if tl && bl {
                    left += overlap.width as i32;
                    continue;
                }
                if tr && br {
                    right += overlap.width as i32;
                    continue;
                }
            }

            state.margin = (top, right, bottom, left);
        }
        let mut cmds = Vec::with_capacity(2);

        // TODO what to do about rounded corners...
        let margin = IcedMargin {
            #[allow(clippy::cast_possible_truncation)]
            top: state.margin.0,
            right: state.margin.1,
            bottom: state.margin.2,
            left: state.margin.3,
        };

        cmds.push(
            if self.core.system_theme().cosmic().frosted_system_interface {
                task::effect(Action::PlatformSpecific(
                    platform_specific::Action::Wayland(
                        cosmic::iced::runtime::platform_specific::wayland::Action::BlurSurface(
                            *id,
                            Some(vec![Rectangle {
                                x: 0.,
                                y: 0.,
                                width: f32::MAX,
                                height: f32::MAX,
                            }]),
                        ),
                    ),
                ))
            } else {
                task::effect(Action::PlatformSpecific(
                    platform_specific::Action::Wayland(
                        cosmic::iced::runtime::platform_specific::wayland::Action::BlurSurface(
                            *id, None,
                        ),
                    ),
                ))
            },
        );
        cmds.push(
            set_margin::<()>(*id, margin.top, margin.right, margin.bottom, margin.left).discard(),
        );
        self.margin = margin;
        let mut radius: Vec<_> = self
            .core
            .system_theme()
            .cosmic()
            .radius_l()
            .into_iter()
            .map(|r| {
                let size = self.size.unwrap_or_default();
                (r).min((size.height).max(0.) / 2.) as u32
            })
            .collect();
        if state.params().value().is_none() {
            radius = self
                .core
                .system_theme()
                .cosmic()
                .radius_m()
                .into_iter()
                .map(|r| {
                    let size = self.size.unwrap_or_default();
                    (r).min((size.height).max(0.) / 2.) as u32
                })
                .collect()
        }

        cmds.push(
            corner_radius(
                *id,
                Some(CornerRadius {
                    top_left: radius[0],
                    top_right: radius[1],
                    bottom_left: radius[2],
                    bottom_right: radius[3],
                }),
            )
            .discard(),
        );

        Task::batch(cmds)
    }

    fn trigger_identify_displays(&self) -> cosmic::app::Task<Msg> {
        cosmic::task::future(async move {
            // Add a small delay to allow cosmic-randr to sync with display changes
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

            let Ok(output_lists) = cosmic_randr_shell::list().await else {
                log::error!("Failed to list displays with cosmic-randr");
                return Msg::CreateDisplayIdentifiers(Vec::new());
            };

            // Get all enabled outputs and number them the same way cosmic-settings does:
            // Sort alphabetically by output name, then assign numbers 1, 2, 3...
            use std::collections::BTreeMap;

            let sorted_outputs: BTreeMap<&str, _> = output_lists
                .outputs
                .iter()
                .filter(|(_, o)| o.enabled)
                .map(|(key, output)| (output.name.as_str(), (key, output)))
                .collect();

            let displays: Vec<(String, u32)> = sorted_outputs
                .into_iter()
                .enumerate()
                .map(|(index, (name, _))| (name.to_string(), (index + 1) as u32))
                .collect();

            log::debug!(
                "Identified {} enabled displays: {:?}",
                displays.len(),
                displays
            );

            // Only show identifiers if there are 2 or more displays
            if displays.len() < 2 {
                log::info!(
                    "Skipping display identifiers: only {} enabled display(s)",
                    displays.len()
                );
                return Msg::CreateDisplayIdentifiers(Vec::new());
            }

            Msg::CreateDisplayIdentifiers(displays)
        })
        .map(cosmic::Action::App)
    }

    fn update_xkb(&self, xkb: &XkbConfig) -> Vec<ActiveLayout> {
        let mut active_layouts = Vec::new();

        let layouts = xkb.layout.split_terminator(',');

        let variants = xkb
            .variant
            .split_terminator(',')
            .chain(std::iter::repeat(""));

        'outer: for (layout, variant) in layouts.zip(variants) {
            for xkb_layout in &self.layouts {
                if layout != xkb_layout.name() {
                    continue;
                }

                if variant.is_empty() {
                    let active_layout = ActiveLayout {
                        description: xkb_layout.description().to_owned(),
                        layout: layout.to_owned(),
                        variant: variant.to_owned(),
                    };

                    active_layouts.push(active_layout);
                    continue 'outer;
                }

                let Some(xkb_variants) = xkb_layout.variants() else {
                    continue;
                };

                for xkb_variant in xkb_variants {
                    if variant != xkb_variant.name() {
                        continue;
                    }

                    let active_layout = ActiveLayout {
                        description: xkb_variant.description().to_owned(),
                        layout: layout.to_owned(),
                        variant: variant.to_owned(),
                    };

                    active_layouts.push(active_layout);
                    continue 'outer;
                }
            }
        }

        active_layouts
    }
}

impl cosmic::Application for App {
    type Message = Msg;
    type Executor = iced::executor::Default;
    type Flags = Args;
    const APP_ID: &'static str = "com.system76.CosmicOnScreenDisplay";

    fn init(mut core: cosmic::app::Core, _flags: Args) -> (Self, cosmic::app::Task<Msg>) {
        core.set_app_type(AppType::System);
        let layouts = match xkb_data::all_keyboard_layouts() {
            Ok(layouts) => layouts.layout_list.layout,
            Err(why) => {
                log::error!("could not get keyboard layouts data: {:?}", why);
                Vec::new()
            }
        };
        let mut app = Self {
            core,
            connection: None,
            system_connection: None,
            surfaces: HashMap::new(),
            indicator: None,
            display_brightness: None,
            max_display_brightness: None,
            keyboard_brightness: None,
            max_keyboard_brightness: None,
            audio_client: None,
            audio: super::audio::model::Model::default(),
            sink_last_playback: Instant::now(),
            airplane_mode: None,
            overlap: HashMap::new(),
            size: None,
            action_to_confirm: None,
            wayland_outputs: HashMap::new(),
            display_identifier_displays: HashMap::new(),
            identifiers_dismissed: false,
            dummy_id: None,
            margin: IcedMargin::default(),
            layouts,
            active_layouts: Vec::new(),
            wayland_connection: None,
            keyboard_layout_group: None,
            have_sink_volume: false,
            have_source_volume: false,
        };
        let t = app.create_dummy_layer_surface();
        (app, t)
    }

    fn core(&self) -> &cosmic::app::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::app::Core {
        &mut self.core
    }

    fn update(&mut self, message: Msg) -> Task<Msg> {
        match message {
            Msg::Action(action) => {
                // Some actions don't require confirmation and execute immediately
                if matches!(action, OsdTask::IdentifyDisplays) {
                    // Clear dismissed flag to allow showing identifiers
                    self.identifiers_dismissed = false;
                    self.trigger_identify_displays()
                } else if matches!(action, OsdTask::DismissDisplayIdentifiers) {
                    Task::done(cosmic::Action::App(Msg::DismissDisplayIdentifiers))
                } else if matches!(action, OsdTask::Restart)
                    && matches!(self.action_to_confirm, Some((_, OsdTask::Shutdown, _)))
                {
                    action.perform()
                } else {
                    let id = SurfaceId::unique();
                    self.action_to_confirm = Some((id, action, COUNTDOWN_LENGTH));
                    cosmic::surface::surface_task(simple_layer_shell(
                        || LiveSettings::default(),
                        move || SctkLayerSurfaceSettings {
                            id,
                            keyboard_interactivity: KeyboardInteractivity::Exclusive,
                            anchor: Anchor::empty(),
                            namespace: "dialog".into(),
                            size: None,
                            size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
                            ..Default::default()
                        },
                        None::<fn() -> Element<'static, cosmic::Action<Msg>>>,
                    ))
                }
            }
            Msg::Confirm => {
                if let Some((id, a, _)) = self.action_to_confirm.take() {
                    Task::batch(vec![destroy_layer_surface(id), a.perform()])
                } else {
                    Task::none()
                }
            }
            Msg::Cancel => {
                if let Some((id, _, _)) = self.action_to_confirm.take() {
                    return destroy_layer_surface(id);
                }
                Task::none()
            }
            Msg::Closed(id) => {
                if matches!(self.action_to_confirm, Some((c_id, _, _)) if c_id == id) {
                    self.action_to_confirm = None;
                }
                Task::none()
            }
            Msg::Countdown => {
                if let Some((surface_id, a, countdown)) = self.action_to_confirm.as_mut() {
                    *countdown -= 1;
                    if *countdown == 0 {
                        let id = *surface_id;
                        let a = a.clone();

                        self.action_to_confirm = None;
                        return Task::batch(vec![destroy_layer_surface(id), a.perform()]);
                    }
                }
                Task::none()
            }
            Msg::DBus(event) => {
                match event {
                    dbus::Event::Connection(connection) => self.connection = Some(connection),
                    dbus::Event::SystemConnection(connection) => {
                        self.system_connection = Some(connection)
                    }
                    dbus::Event::Error(context, err) => {
                        log::error!("Failed to {}: {}", context, err);
                    }
                }
                iced::Task::none()
            }
            Msg::PolkitAgent(event) => match event {
                polkit_agent::Event::CreateDialog(params) => {
                    log::trace!("create polkit dialog: {}", params.cookie);
                    let id = SurfaceId::unique();
                    let (state, cmd) = polkit_dialog::State::new(id, params);
                    self.surfaces.insert(id, Surface::PolkitDialog(state));
                    cmd
                }
                polkit_agent::Event::CancelDialog { cookie } => {
                    log::trace!("cancel polkit dialog: {}", cookie);
                    if let Some((id, _)) = self.surfaces.iter().find(|(_id, surface)| {
                        if let Surface::PolkitDialog(state) = surface {
                            state.params.cookie == cookie
                        } else {
                            false
                        }
                    }) {
                        let id = *id;
                        if let Surface::PolkitDialog(state) = self.surfaces.remove(&id).unwrap() {
                            state.cancel()
                        } else {
                            unreachable!()
                        }
                    } else {
                        Task::none()
                    }
                }
            },
            Msg::PolkitDialog((id, msg)) => {
                if let Some(Surface::PolkitDialog(state)) = self.surfaces.remove(&id) {
                    let (state, cmd) = state.update(msg);
                    if let Some(state) = state {
                        self.surfaces.insert(id, Surface::PolkitDialog(state));
                    }
                    return cmd.map(move |msg| cosmic::action::app(Msg::PolkitDialog((id, msg))));
                }
                Task::none()
            }
            Msg::DisplayIdentifierSurface((id, msg)) => {
                if let Some(Surface::OsdIndicator(state)) = self.surfaces.remove(&id) {
                    let (state, cmd) = state.update(msg);
                    if let Some(state) = state {
                        self.surfaces.insert(id, Surface::OsdIndicator(state));
                    } else {
                        self.display_identifier_displays.remove(&id);
                        log::debug!("Display identifier surface {:?} closed", id);
                    }
                    return cmd.map(move |msg| {
                        cosmic::action::app(Msg::DisplayIdentifierSurface((id, msg)))
                    });
                }
                Task::none()
            }
            Msg::OsdIndicator(msg) => {
                if let Some((id, state)) = self.indicator.take() {
                    let (state, cmd) = state.update(msg);
                    if let Some(state) = state {
                        self.indicator = Some((id, state));
                    }
                    cmd.map(|x| cosmic::action::app(Msg::OsdIndicator(x)))
                } else {
                    Task::none()
                }
            }
            Msg::SettingsDaemon(settings_daemon::Event::Sender(_)) => Task::none(),
            Msg::SettingsDaemon(settings_daemon::Event::MaxDisplayBrightness(max_brightness)) => {
                self.max_display_brightness = Some(max_brightness);
                Task::none()
            }
            Msg::SettingsDaemon(settings_daemon::Event::DisplayBrightness(brightness)) => {
                if self.display_brightness.is_none() {
                    self.display_brightness = Some(brightness);
                    Task::none()
                } else if self.display_brightness != Some(brightness) {
                    self.display_brightness = Some(brightness);
                    if let Some(max) = self.max_display_brightness {
                        if max <= 20 {
                            // Coarse displays: rung_ratio=(raw+1)/20
                            let rung_ratio = ((brightness + 1) as f64) / 20.0;
                            self.create_indicator(osd_indicator::Params::DisplayBrightness(
                                rung_ratio,
                            ))
                        } else {
                            // Fine displays: exact integer percent from raw/max
                            let ratio = (brightness as f64) / (max as f64);
                            self.create_indicator(osd_indicator::Params::DisplayBrightnessExact(
                                ratio,
                            ))
                        }
                    } else {
                        Task::none()
                    }
                } else {
                    Task::none()
                }
            }
            Msg::AudioClient(super::audio::Message::Client(client)) => {
                if let Some(client) = Arc::into_inner(client) {
                    self.audio_client = Some(Rc::new(RefCell::new(client)));
                    self.audio = super::audio::Model::default();
                }
                Task::none()
            }
            Msg::AudioClient(super::audio::Message::Subscription(message)) => {
                match self.audio.update(message) {
                    None => Task::none(),
                    Some(super::audio::Response::SinkVolume(value)) => {
                        // Don't notify the first time we receive volume
                        if self.have_sink_volume {
                            let now = Instant::now();
                            if now.duration_since(self.sink_last_playback)
                                > Duration::from_millis(125)
                            {
                                self.sink_last_playback = now;
                                pipewire::play_audio_volume_change();
                            }
                            return self.create_indicator(osd_indicator::Params::SinkVolume(value));
                        }
                        self.have_sink_volume = true;
                        Task::none()
                    }
                    Some(super::audio::Response::SourceVolume(value)) => {
                        if self.have_source_volume {
                            return self
                                .create_indicator(osd_indicator::Params::SourceVolume(value));
                        }
                        self.have_source_volume = true;
                        Task::none()
                    }
                }
            }
            Msg::AirplaneMode(state) => {
                if self.airplane_mode.is_none() {
                    self.airplane_mode = Some(state);
                } else if self.airplane_mode != Some(state) {
                    self.airplane_mode = Some(state);
                    return self.create_indicator(osd_indicator::Params::AirplaneMode(state));
                }
                Task::none()
            }
            Msg::KeyboardBacklight(update) => match update {
                KeyboardBacklightUpdate::Sender(_) => Task::none(),
                KeyboardBacklightUpdate::MaxBrightness(max_brightness) => {
                    self.max_keyboard_brightness = Some(max_brightness);
                    Task::none()
                }
                KeyboardBacklightUpdate::Brightness(brightness) => {
                    if self.keyboard_brightness.is_none() {
                        self.keyboard_brightness = Some(brightness);
                        Task::none()
                    } else if self.keyboard_brightness != Some(brightness) {
                        self.keyboard_brightness = Some(brightness);
                        if let Some(max_brightness) = self.max_keyboard_brightness {
                            self.create_indicator(osd_indicator::Params::KeyboardBrightness(
                                brightness as f64 / max_brightness as f64,
                            ))
                        } else {
                            Task::none()
                        }
                    } else {
                        Task::none()
                    }
                }
            },
            Msg::Overlap(overlap_notify_event) => {
                match overlap_notify_event {
                    OverlapNotifyEvent::OverlapLayerAdd {
                        identifier,
                        namespace,
                        logical_rect,
                        exclusive,
                        ..
                    } if (namespace == "Dock" || namespace == "Panel" || exclusive > 0) => {
                        self.overlap.insert(identifier, logical_rect);
                        return self.handle_overlap();
                    }
                    OverlapNotifyEvent::OverlapLayerRemove { identifier }
                        if self.overlap.remove(&identifier).is_some() =>
                    {
                        return self.handle_overlap();
                    }
                    _ => {}
                }
                Task::none()
            }
            Msg::Size(id, size) => {
                if self.dummy_id.is_none_or(|dummy| id == dummy) {}
                if self.dummy_id.is_some_and(|d| d != id) {
                    self.size = Some(size);
                    let mut tasks = Vec::with_capacity(3);
                    tasks.push(self.handle_overlap());

                    Task::batch(tasks)
                } else {
                    overlap_notify(id, true)
                }
            }
            Msg::Zbus(result) => {
                if let Err(e) = result {
                    log::error!("D-Bus error: {}", e);
                }
                Task::none()
            }

            Msg::ActivationToken(token) => {
                let mut envs = Vec::new();
                if let Some(token) = token {
                    envs.push(("XDG_ACTIVATION_TOKEN".to_string(), token.clone()));
                    envs.push(("DESKTOP_STARTUP_ID".to_string(), token));
                }
                let Some(conn) = self.connection.clone() else {
                    return Task::none();
                };
                Task::perform(
                    async move {
                        let executable = cosmic_launch::CustomExecutable::new(
                            String::from("com.system76.CosmicSettings"),
                            String::from("cosmic-settings sound"),
                        );

                        if let Err(why) = cosmic_launch::spawn(
                            &conn,
                            &executable,
                            None,
                            &[],
                            None,
                            envs,
                            &[] as &[String],
                        )
                        .await
                        {
                            log::error!("failed to launch cosmic-settings: {why}");
                        }
                    },
                    |()| cosmic::action::app(Msg::Cancel),
                )
            }
            Msg::SoundSettings => {
                if let Some(id) = self.action_to_confirm.as_ref().map(|a| a.0) {
                    request_token(Some(String::from(Self::APP_ID)), Some(id))
                        .map(move |token| cosmic::Action::App(Msg::ActivationToken(token)))
                } else {
                    log::error!("Failed ot spawn cosmic-settings.");
                    Task::none()
                }
            }
            Msg::Headphones(value) => {
                if let Some((
                    _,
                    OsdTask::ConfirmHeadphones {
                        selected_headset, ..
                    },
                    _,
                )) = self.action_to_confirm.as_mut()
                {
                    *selected_headset = value;
                }
                Task::none()
            }
            Msg::TouchpadEnabled(enabled) => {
                let Some(enabled) = enabled else {
                    log::warn!("TouchpadEnabled event received with None value");
                    return Task::none();
                };

                self.create_indicator(osd_indicator::Params::TouchpadEnabled(enabled))
            }
            Msg::Display(enabled) => {
                let mut cmds = Vec::new();

                let Some(enabled) = enabled else {
                    log::warn!("Display event received with None value");
                    return Task::none();
                };
                let id = SurfaceId::unique();
                let (state, cmd) = osd_indicator::State::new(
                    id,
                    osd_indicator::Params::DisplayToggle(enabled),
                    self.margin,
                );
                if let Some(old) = self.indicator.replace((id, state)) {
                    cmds.push(destroy_layer_surface(old.0));
                }
                cmds.push(cmd);
                iced::Task::batch(cmds)
            }
            Msg::OutputInfo(output, name) => {
                if self.wayland_connection.is_none() {
                    if let Some(backend) = output.backend().upgrade() {
                        self.wayland_connection =
                            Some(wayland_client::Connection::from_backend(backend));
                    }
                }

                let is_new = !self.wayland_outputs.contains_key(&name);
                self.wayland_outputs
                    .insert(name.clone(), (output, name.clone()));

                if is_new {
                    log::debug!("Display '{}' added to wayland outputs tracking", name);
                }
                if self.dummy_id.is_none() {
                    return self.create_dummy_layer_surface();
                } else {
                    return Task::none();
                }
            }
            Msg::OutputRemoved(output) => {
                // Find and remove the output from our tracking map
                let mut removed_name = None;
                self.wayland_outputs.retain(|name, (out, _)| {
                    if out == &output {
                        removed_name = Some(name.clone());
                        false
                    } else {
                        true
                    }
                });

                if let Some(name) = removed_name {
                    log::info!(
                        "Display '{}' disconnected, updating display identifiers",
                        name
                    );
                    // Trigger display identifier OSD to show the updated numbering
                    Task::done(cosmic::Action::App(Msg::Action(OsdTask::IdentifyDisplays)))
                } else {
                    log::warn!(
                        "OutputRemoved event received but display not found in wayland_outputs"
                    );
                    Task::none()
                }
            }
            Msg::CreateDisplayIdentifiers(displays) => {
                if displays.is_empty() {
                    log::warn!("CreateDisplayIdentifiers called with empty display list");
                    return Task::none();
                }

                if self.identifiers_dismissed {
                    log::debug!(
                        "Ignoring CreateDisplayIdentifiers: identifiers were explicitly dismissed"
                    );
                    return Task::none();
                }

                log::info!(
                    "Creating display identifiers for {} displays: {:?}",
                    displays.len(),
                    displays
                );
                log::debug!(
                    "Current wayland_outputs: {:?}",
                    self.wayland_outputs.keys().collect::<Vec<_>>()
                );

                self.identifiers_dismissed = false;

                let mut tasks = Vec::new();

                let requested_displays: HashMap<String, u32> = displays.iter().cloned().collect();

                let mut existing_identifiers: HashMap<String, (SurfaceId, u32)> = HashMap::new();
                for (id, display_name) in &self.display_identifier_displays {
                    if let Some(Surface::OsdIndicator(state)) = self.surfaces.get(id)
                        && let osd_indicator::Params::DisplayNumber(num) = state.params()
                    {
                        existing_identifiers.insert(display_name.clone(), (*id, *num));
                    }
                }

                log::debug!("Found {} existing identifiers", existing_identifiers.len());

                let mut kept_ids = std::collections::HashSet::new();

                // Process each requested display
                for (display_name, display_number) in &displays {
                    if let Some((existing_id, existing_number)) =
                        existing_identifiers.get(display_name)
                    {
                        // We have an existing identifier for this display
                        if existing_number == display_number {
                            log::debug!(
                                "Display '{}' already has correct identifier (number {}), resetting timer",
                                display_name,
                                display_number
                            );
                            kept_ids.insert(*existing_id);
                            tasks.push(Task::done(cosmic::Action::App(
                                Msg::ResetDisplayIdentifierTimer(*existing_id),
                            )));
                        } else {
                            log::debug!(
                                "Display '{}' has wrong number (has {}, needs {}), recreating",
                                display_name,
                                existing_number,
                                display_number
                            );
                            self.surfaces.remove(existing_id);
                            self.display_identifier_displays.remove(existing_id);
                            tasks.push(destroy_layer_surface(*existing_id));

                            let id = SurfaceId::unique();
                            log::debug!(
                                "Creating identifier surface for display '{}' (number {})",
                                display_name,
                                display_number
                            );

                            let iced_output =
                                if let Some((output, _)) = self.wayland_outputs.get(display_name) {
                                    IcedOutput::Output(output.clone())
                                } else {
                                    log::warn!(
                                        "Display '{}' not found in wayland_outputs",
                                        display_name
                                    );
                                    IcedOutput::Active
                                };

                            let (state, cmd) = osd_indicator::State::new_with_output(
                                id,
                                osd_indicator::Params::DisplayNumber(*display_number),
                                iced_output,
                                self.margin,
                            );

                            self.surfaces.insert(id, Surface::OsdIndicator(state));
                            self.display_identifier_displays
                                .insert(id, display_name.clone());
                            tasks.push(cmd);
                        }
                    } else {
                        // No existing identifier for this display, create new one
                        let id = SurfaceId::unique();
                        log::debug!(
                            "Creating identifier surface for display '{}' (number {})",
                            display_name,
                            display_number
                        );

                        let iced_output = if let Some((output, _)) =
                            self.wayland_outputs.get(display_name)
                        {
                            IcedOutput::Output(output.clone())
                        } else {
                            log::warn!("Display '{}' not found in wayland_outputs", display_name);
                            IcedOutput::Active
                        };

                        let (state, cmd) = osd_indicator::State::new_with_output(
                            id,
                            osd_indicator::Params::DisplayNumber(*display_number),
                            iced_output,
                            self.margin,
                        );

                        self.surfaces.insert(id, Surface::OsdIndicator(state));
                        self.display_identifier_displays
                            .insert(id, display_name.clone());
                        tasks.push(cmd);
                    }
                }

                // Remove any identifiers that weren't in the requested list
                let ids_to_remove: Vec<SurfaceId> = existing_identifiers
                    .iter()
                    .filter_map(|(name, (id, _))| {
                        if !requested_displays.contains_key(name) && !kept_ids.contains(id) {
                            Some(*id)
                        } else {
                            None
                        }
                    })
                    .collect();

                if !ids_to_remove.is_empty() {
                    log::debug!("Removing {} obsolete identifiers", ids_to_remove.len());
                    for id in ids_to_remove {
                        self.surfaces.remove(&id);
                        self.display_identifier_displays.remove(&id);
                        tasks.push(destroy_layer_surface(id));
                    }
                }

                Task::batch(tasks)
            }
            Msg::ResetDisplayIdentifierTimer(id) => {
                if let Some(Surface::OsdIndicator(state)) = self.surfaces.get_mut(&id) {
                    return state.reset_display_identifier_timer().map(move |msg| {
                        cosmic::action::app(Msg::DisplayIdentifierSurface((id, msg)))
                    });
                }
                Task::none()
            }
            Msg::DismissDisplayIdentifiers => {
                let ids_to_remove: Vec<SurfaceId> = self
                    .surfaces
                    .iter()
                    .filter_map(|(id, surface)| {
                        if let Surface::OsdIndicator(state) = surface {
                            if matches!(state.params(), osd_indicator::Params::DisplayNumber(_)) {
                                Some(*id)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .collect();

                log::info!(
                    "Dismissing {} display identifier surfaces",
                    ids_to_remove.len()
                );

                // Mark as explicitly dismissed to prevent race conditions
                self.identifiers_dismissed = true;

                let mut tasks = Vec::new();
                for id in ids_to_remove {
                    self.surfaces.remove(&id);
                    self.display_identifier_displays.remove(&id);
                    tasks.push(destroy_layer_surface(id));
                }

                Task::batch(tasks)
            }
            Msg::Focused => {
                if self.action_to_confirm.is_some() {
                    focus::<()>(CANCEL_ID.clone()).discard()
                } else if let Some(state) = self.surfaces.values().find_map(|surface| {
                    if let Surface::PolkitDialog(state) = surface {
                        Some(state)
                    } else {
                        None
                    }
                }) {
                    focus::<()>(state.text_input_id.clone()).discard()
                } else {
                    Task::none()
                }
            }
            Msg::CompConfig(config) => {
                self.active_layouts = self.update_xkb(&config.xkb_config);
                Task::none()
            }
            Msg::KeyboardLayout(keyboard_layout::Event::Group(group)) => {
                let task = if self.keyboard_layout_group.is_some_and(|g| g != group)
                    && let Some(layout) = self.active_layouts.get(group)
                {
                    self.create_indicator(osd_indicator::Params::KeyboardLayout(
                        layout.description.clone(),
                    ))
                } else {
                    Task::none()
                };
                self.keyboard_layout_group = Some(group);
                task
            }
        }
    }

    fn subscription(&self) -> Subscription<Msg> {
        let mut subscriptions = Vec::new();

        subscriptions.push(dbus::subscription().map(Msg::DBus));

        if let Some(connection) = self.system_connection.clone() {
            subscriptions.push(polkit_agent::subscription(connection).map(Msg::PolkitAgent));
        }

        if let Some(connection) = self.connection.clone() {
            subscriptions.push(settings_daemon::subscription(connection).map(Msg::SettingsDaemon));
        }

        subscriptions.push(iced::Subscription::run(|| {
            iced::stream::channel(
                1,
                move |emitter: futures::channel::mpsc::Sender<Msg>| async move {
                    super::audio::subscribe(emitter, Msg::AudioClient).await
                },
            )
        }));

        subscriptions.push(airplane_mode::subscription().map(Msg::AirplaneMode));

        subscriptions.push(kbd_backlight_subscription("kbd-backlight").map(Msg::KeyboardBacklight));

        subscriptions.push(
            self.core
                .watch_config("com.system76.CosmicComp")
                .map(|update| {
                    if !update.errors.is_empty() {
                        log::error!(
                            "errors loading config {:?}: {:?}",
                            update.keys,
                            update.errors
                        );
                    }
                    Msg::CompConfig(Box::new(update.config))
                }),
        );

        if let Some(connection) = self.wayland_connection.clone() {
            subscriptions.push(keyboard_layout::subscription(connection).map(Msg::KeyboardLayout));
        }

        subscriptions.push(listen_with(|event, _, id| match event {
            event::Event::Window(iced::window::Event::Opened { position: _, size }) => {
                Some(Msg::Size(id, size))
            }
            event::Event::Window(iced::window::Event::Resized(s)) => Some(Msg::Size(id, s)),
            event::Event::PlatformSpecific(event::PlatformSpecific::Wayland(wayland_event)) => {
                match wayland_event {
                    wayland::Event::OverlapNotify(event, ..) => Some(Msg::Overlap(event)),
                    wayland::Event::Layer(LayerEvent::Unfocused, ..) => Some(Msg::Cancel),
                    wayland::Event::Layer(LayerEvent::Focused, ..) => Some(Msg::Focused),
                    wayland::Event::Layer(LayerEvent::Done, _, id) => Some(Msg::Closed(id)),
                    wayland::Event::Output(output_event, output) => {
                        match output_event {
                            OutputEvent::Created(Some(info)) => {
                                // Track this output for creating per-display surfaces
                                if let Some(name) = info.name.clone() {
                                    log::debug!("Output Created: {}", name);
                                    Some(Msg::OutputInfo(output.clone(), name))
                                } else {
                                    None
                                }
                            }
                            OutputEvent::InfoUpdate(info) => {
                                // Update existing output info
                                if let Some(name) = info.name.clone() {
                                    log::debug!("Output InfoUpdate: {}", name);
                                    Some(Msg::OutputInfo(output.clone(), name))
                                } else {
                                    None
                                }
                            }
                            OutputEvent::Removed => {
                                log::debug!("Output Removed");
                                Some(Msg::OutputRemoved(output.clone()))
                            }
                            OutputEvent::Created(None) => None,
                        }
                    }
                    _ => None,
                }
            }
            cosmic::iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
                key: Key::Named(Named::Escape),
                text: _,
                modifiers: _,
                ..
            }) => Some(Msg::Cancel),
            _ => None,
        }));

        subscriptions.extend(
            self.surfaces
                .iter()
                .filter_map(|(id, surface)| match surface {
                    Surface::PolkitDialog(state) => {
                        Some(state.subscription().with(*id).map(Msg::PolkitDialog))
                    }
                    Surface::OsdIndicator(_) => None, // OSD indicators don't have subscriptions
                }),
        );
        if self.action_to_confirm.is_some() {
            subscriptions.push(time::every(Duration::from_millis(1000)).map(|_| Msg::Countdown));
        }

        iced::Subscription::batch(subscriptions)
    }

    fn view(&self) -> cosmic::prelude::Element<'_, Self::Message> {
        unreachable!()
    }

    fn view_window(&self, id: SurfaceId) -> cosmic::Element<'_, Msg> {
        if let Some(surface) = self.surfaces.get(&id) {
            return match surface {
                Surface::PolkitDialog(state) => {
                    state.view().map(move |msg| Msg::PolkitDialog((id, msg)))
                }
                Surface::OsdIndicator(state) => state
                    .view()
                    .map(move |msg| Msg::DisplayIdentifierSurface((id, msg))),
            };
        } else if let Some((indicator_id, state)) = &self.indicator
            && *indicator_id == id
        {
            return state.view().map(Msg::OsdIndicator);
        } else if matches!(self.action_to_confirm, Some((c_id, _, _)) if c_id == id) {
            let cosmic_theme = self.core.system_theme().cosmic();
            let (_, cur_action, countdown) = self.action_to_confirm.as_ref().unwrap();
            let action = match *cur_action {
                OsdTask::EnterBios => "enter-bios",
                OsdTask::LogOut => "log-out",
                OsdTask::Restart => "restart",
                OsdTask::Shutdown => "shutdown",
                OsdTask::ConfirmHeadphones { .. } => "confirm-device-type",
                OsdTask::Touchpad => "touchpad",
                OsdTask::Display => "external-display",
                OsdTask::IdentifyDisplays => "identify-displays",
                OsdTask::DismissDisplayIdentifiers => "dismiss-display-identifiers",
            };

            let title = fl!(
                "confirm-title",
                HashMap::from_iter(vec![("action", action)])
            );
            let countdown = &countdown.to_string();
            let mut dialog = widget::dialog().title(title);

            dialog = dialog
                .primary_action(
                    button::custom(min_width_and_height(
                        text::body(fl!("confirm", HashMap::from_iter(vec![("action", action)])))
                            .into(),
                        142.0,
                        32.0,
                    ))
                    .padding([0, cosmic_theme.space_s()])
                    .id(CONFIRM_ID.clone())
                    .class(theme::Button::Suggested)
                    .on_press(Msg::Confirm),
                )
                .secondary_action(
                    button::custom(min_width_and_height(
                        text::body(fl!("cancel")).into(),
                        142.0,
                        32.0,
                    ))
                    .padding([0, cosmic_theme.space_s()])
                    .class(theme::Button::Standard)
                    .id(CANCEL_ID.clone())
                    .on_press(Msg::Cancel),
                );
            let t = self.core.system_theme().cosmic();
            dialog = if matches!(cur_action, OsdTask::ConfirmHeadphones { .. }) {
                dialog
                    .tertiary_action(
                        button::text(fl!("sound-settings")).on_press(Msg::SoundSettings),
                    )
                    .control(
                        widget::row::with_children([
                            widget::column::with_children([
                                button::custom_image_button(
                                    container(
                                        icon::from_name("audio-headphones-symbolic")
                                            .size(64)
                                            .icon(),
                                    )
                                    .padding(t.space_m()),
                                    None,
                                )
                                .class(cosmic::theme::style::Button::Image)
                                .selected(matches!(
                                    self.action_to_confirm,
                                    Some((_, OsdTask::ConfirmHeadphones {
                                        selected_headset,
                                        ..
                                    },_)) if !selected_headset
                                ))
                                .on_press(Msg::Headphones(false))
                                .into(),
                                text::body(fl!("headphones")).into(),
                            ])
                            .align_x(Alignment::Center)
                            .spacing(t.space_xxxs())
                            .into(),
                            widget::column::with_children([
                                button::custom_image_button(
                                    container(
                                        icon::from_name("audio-headset-symbolic").size(64).icon(),
                                    )
                                    .padding(t.space_m()),
                                    None,
                                )
                                .class(cosmic::theme::style::Button::Image)
                                .selected(matches!(
                                    self.action_to_confirm,
                                    Some((_, OsdTask::ConfirmHeadphones {
                                        selected_headset,
                                        ..
                                    },_)) if selected_headset
                                ))
                                .on_press(Msg::Headphones(true))
                                .into(),
                                text::body(fl!("headset")).into(),
                            ])
                            .align_x(Alignment::Center)
                            .spacing(t.space_xxxs())
                            .into(),
                        ])
                        .spacing(t.space_l())
                        .apply(container)
                        .center_x(Length::Fixed(522.)),
                    )
            } else {
                dialog
                    .icon(text_icon(
                        match cur_action {
                            OsdTask::LogOut => "system-log-out-symbolic",
                            OsdTask::Restart | OsdTask::EnterBios => "system-restart-symbolic",
                            OsdTask::Shutdown => "system-shutdown-symbolic",
                            _ => unreachable!(),
                        },
                        60,
                    ))
                    .body(fl!(
                        "confirm-body",
                        HashMap::from_iter(vec![("action", action), ("countdown", countdown)])
                    ))
            };

            if matches!(cur_action, OsdTask::Shutdown) {
                dialog = dialog.tertiary_action(
                    button::text(fl!("restart")).on_press(Msg::Action(OsdTask::Restart)),
                );
            }

            return Element::from(
                autosize::autosize(container(dialog), AUTOSIZE_DIALOG_ID.clone()).limits(
                    Limits::NONE
                        .min_width(1.)
                        .min_height(1.)
                        .max_width(900.)
                        .max_height(900.),
                ),
            );
        }
        iced::widget::text("").into() // XXX
    }

    fn dbus_activation(&mut self, msg: cosmic::dbus_activation::Message) -> Task<Msg> {
        match msg.msg {
            Details::Activate => {}
            Details::ActivateAction { action, .. } => {
                let Ok(cmd) = OsdTask::from_str(&action) else {
                    return Task::none();
                };
                if let OsdTask::Touchpad = cmd {
                    return cosmic::task::future(async move {
                        use cosmic_config::{ConfigGet, ConfigSet};

                        let (tx, rx) = tokio::sync::oneshot::channel();

                        std::thread::spawn({
                            move || {
                                if let Ok(helper) =
                                    cosmic_config::Config::new("com.system76.CosmicComp", 1)
                                {
                                    let mut enabled = helper
                                        .get::<TouchpadOverride>("input_touchpad_override")
                                        .unwrap_or_default();
                                    if matches!(enabled, TouchpadOverride::None) {
                                        // If it's on auto, we consider it enabled
                                        enabled = TouchpadOverride::ForceDisable;
                                    } else {
                                        enabled = TouchpadOverride::None;
                                    }
                                    if let Err(err) = helper.set("input_touchpad_override", enabled)
                                    {
                                        log::error!("Failed to set touchpad override: {}", err);
                                        return;
                                    }
                                    let _ = tx.send(enabled);
                                } else {
                                    log::error!("Failed to load CosmicComp config for touchpad");
                                }
                            }
                        });
                        Msg::TouchpadEnabled(rx.await.ok())
                    })
                    .map(cosmic::Action::App);
                } else if let OsdTask::Display = cmd {
                    return cosmic::task::future(async move {
                        let enabled;

                        let Ok(mut output_lists) = cosmic_randr_shell::list().await else {
                            log::error!("Failed to list displays with cosmic-randr");
                            return Msg::Display(None);
                        };

                        let mut enabled_positions = output_lists
                            .outputs
                            .values()
                            .filter(|o| o.enabled)
                            .filter_map(|o| {
                                o.current.and_then(|c_mode| {
                                    output_lists.modes.get(c_mode).map(|m| (o.position, m.size))
                                })
                            })
                            .collect::<Vec<_>>();
                        enabled_positions.sort_by_key(|p| p.0.0);

                        let other_enabled = output_lists.outputs.values().any(|o| {
                            !(o.name.starts_with("eDP-")
                                || o.name.starts_with("LVDS-")
                                || o.name.starts_with("DSI-"))
                                && o.enabled
                        });

                        let mut internal = output_lists
                            .outputs
                            .values_mut()
                            .filter(|o| {
                                o.name.starts_with("eDP-")
                                    || o.name.starts_with("LVDS-")
                                    || o.name.starts_with("DSI-")
                            })
                            .collect::<Vec<_>>();
                        if internal.is_empty() {
                            log::error!("No internal display found");
                            return Msg::Display(None);
                        }
                        let all_internal_enabled = internal.iter().all(|o| o.enabled);

                        if all_internal_enabled {
                            if other_enabled {
                                enabled = Some(DisplayMode::External);
                            } else {
                                log::info!("Not disabling the only enabled display");
                                return Msg::Display(None);
                            }
                            for o in internal.iter_mut() {
                                o.enabled = false;
                            }
                        } else {
                            enabled = Some(DisplayMode::All);
                            for o in internal.iter_mut() {
                                o.enabled = true;
                                let Some(mut mode) = o.modes.first().copied() else {
                                    continue;
                                };
                                for m in &o.modes {
                                    let Some(v) = output_lists.modes.get(*m) else {
                                        continue;
                                    };
                                    if v.preferred {
                                        mode = *m;
                                        break;
                                    }
                                }
                                o.current = Some(mode);
                                // try to place position to the right of the leftmost enabled display, and iterate to the right
                                // must check if position/size overlaps with any other enabled display

                                for p in enabled_positions.iter() {
                                    let position = (p.0.0 + p.1.0 as i32, p.0.1);
                                    let Some(v) = output_lists.modes.get(mode) else {
                                        continue;
                                    };
                                    let size = v.size;
                                    let overlaps = enabled_positions.iter().any(|p2| {
                                        !(position.0 >= p2.0.0 + p2.1.0 as i32
                                            || position.0 + size.0 as i32 <= p2.0.0
                                            || position.1 >= p2.0.1 + p2.1.1 as i32
                                            || position.1 + size.1 as i32 <= p2.0.1)
                                    });

                                    if !overlaps {
                                        o.position = position;
                                        enabled_positions.push((position, size));
                                        enabled_positions.sort_by_key(|p| p.0.0);
                                        break;
                                    }
                                }
                            }
                        }

                        let mut task = tokio::process::Command::new("cosmic-randr");
                        task.arg("kdl");

                        task.stdin(Stdio::piped());
                        let Ok(mut p) = task.spawn() else {
                            return Msg::Display(None);
                        };

                        let kdl_doc = kdl::KdlDocument::from(output_lists).to_string();
                        use tokio::io::AsyncWriteExt;

                        if let Some(mut stdin) = p.stdin.take() {
                            if let Err(err) = stdin.write_all(kdl_doc.as_bytes()).await {
                                log::error!("Failed to write KDL to stdin: {err:?}");
                            }
                            if let Err(err) = stdin.flush().await {
                                log::error!("Failed to flush stdin: {err:?}");
                            }
                        }

                        log::debug!("executing {task:?}");
                        let status = p.wait().await;
                        if let Err(err) = status {
                            log::error!("Randr error: {err:?}");
                        };

                        Msg::Display(enabled)
                    });
                } else if let OsdTask::IdentifyDisplays = cmd {
                    // Clear dismissed flag to allow showing identifiers
                    self.identifiers_dismissed = false;
                    return self.trigger_identify_displays();
                } else if let OsdTask::DismissDisplayIdentifiers = cmd {
                    return Task::done(cosmic::Action::App(Msg::DismissDisplayIdentifiers));
                }

                if let Some(prev) = self.action_to_confirm.take() {
                    self.action_to_confirm = Some((prev.0, cmd, COUNTDOWN_LENGTH));
                } else {
                    let id = SurfaceId::unique();
                    self.action_to_confirm = Some((id, cmd, COUNTDOWN_LENGTH));
                    return cosmic::surface::surface_task(simple_layer_shell(
                        || LiveSettings::default(),
                        move || SctkLayerSurfaceSettings {
                            id,
                            keyboard_interactivity: KeyboardInteractivity::Exclusive,
                            anchor: Anchor::empty(),
                            namespace: "dialog".into(),
                            size: None,
                            size_limits: Limits::NONE.min_width(1.0).min_height(1.0),
                            ..Default::default()
                        },
                        None::<fn() -> Element<'static, cosmic::Action<Msg>>>,
                    ));
                }
            }
            Details::Open { .. } => {}
        }
        Task::none()
    }
}

pub fn main() -> iced::Result {
    let args = Args::parse();

    cosmic::app::run_single_instance::<App>(
        cosmic::app::Settings::default()
            .no_main_window(true)
            .exit_on_close(false),
        args,
    )
}

mod pipewire {
    // Copyright 2023 System76 <info@system76.com>
    // SPDX-License-Identifier: MPL-2.0

    use std::path::Path;
    use std::process::Stdio;

    /// Plays an audio file.
    pub fn play(path: &Path) {
        let _result = tokio::process::Command::new("pw-play")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .arg("--media-role")
            .arg("Notification")
            .arg(path)
            .spawn();
    }

    pub fn play_audio_volume_change() {
        let sounds_dirs = xdg::BaseDirectories::with_prefix("sounds");
        if let Some(path) = sounds_dirs.find_data_file("freedesktop/stereo/audio-volume-change.oga")
        {
            play(&path);
            return;
        }
        log::error!("Sound file not found in XDG data directories");
    }
}

fn min_width_and_height(
    e: Element<Msg>,
    width: impl Into<Length>,
    height: impl Into<Length>,
) -> widget::Column<Msg, cosmic::Theme> {
    use cosmic::widget::{column, row, space};
    column![
        row![e, space::vertical().height(height)].align_y(Alignment::Center),
        space::horizontal().width(width)
    ]
    .align_x(Alignment::Center)
}

fn text_icon(name: &str, size: u16) -> widget::Icon {
    icon::from_name(name).size(size).symbolic(true).icon()
}
