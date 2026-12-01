//! `mkc probe` on Linux: the session, the portals, the compositor's Wayland protocols and uinput.

use std::collections::HashMap;
use std::ffi::{CStr, c_char};
use std::future::Future;
use std::io::ErrorKind;
use std::time::Duration;

use mkc_core::probe::{Report, Section, Status};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection as WaylandConnection, Dispatch, QueueHandle};
use zbus::Connection;
use zbus::OwnedVariant;
use zbus::fdo::PropertiesProxy;
use zbus::names::InterfaceName;

const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

/// How long any single D-Bus call may take. The first portal call can start the portal
/// service through D-Bus activation, which takes a moment on a cold session.
const DBUS_TIMEOUT: Duration = Duration::from_secs(10);

/// Device-type bits shared by RemoteDesktop's `AvailableDeviceTypes` and InputCapture's
/// `SupportedCapabilities`.
const DEVICE_TYPES: [(u32, &str); 3] = [(1, "keyboard"), (2, "pointer"), (4, "touchscreen")];

/// Wayland globals that decide which mkc backend can work on a compositor without portals.
const WAYLAND_PROTOCOLS: [(&str, &str); 8] = [
    (
        "zwlr_virtual_pointer_manager_v1",
        "pointer injection on wlroots",
    ),
    (
        "zwp_virtual_keyboard_manager_v1",
        "keyboard injection on wlroots",
    ),
    ("ext_data_control_manager_v1", "clipboard without focus"),
    (
        "zwlr_data_control_manager_v1",
        "clipboard without focus, older wlroots",
    ),
    (
        "zwlr_layer_shell_v1",
        "edge surfaces for capture on wlroots",
    ),
    (
        "zwp_pointer_constraints_v1",
        "pointer lock for capture on wlroots",
    ),
    (
        "zwp_relative_pointer_manager_v1",
        "raw motion for capture on wlroots",
    ),
    (
        "zwp_keyboard_shortcuts_inhibit_manager_v1",
        "shortcuts reach the remote machine",
    ),
];

/// Runs the probe on a private single-threaded runtime, for callers that have none.
pub fn probe() -> std::io::Result<Report> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(runtime.block_on(probe_async()))
}

/// Gathers the report. Every check records its own failure in the report instead of failing the
/// probe, so one missing service never hides the rest.
pub async fn probe_async() -> Report {
    let mut report = Report::default();
    system(report.section("System"));

    let bus = with_timeout(Connection::session()).await;
    session(report.section("Session"), bus.as_ref().ok()).await;

    let portals = report.section(format!("Portals ({PORTAL_SERVICE})"));
    match &bus {
        Ok(bus) => probe_portals(portals, bus).await,
        Err(err) => {
            portals.entry(Status::Missing, "session bus", err.to_string());
        }
    }

    wayland(report.section("Wayland"));
    x11(report.section("X11"));
    backend(report.section("Backend"));
    devices(report.section("Devices"));
    report
}

fn system(section: &mut Section) {
    let os = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let value = line.strip_prefix("PRETTY_NAME=")?;
                Some(value.trim_matches('"').to_owned())
            })
        })
        .unwrap_or_else(|| "unknown".to_owned());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|release| release.trim().to_owned())
        .unwrap_or_else(|_| "unknown".to_owned());
    section
        .entry(Status::Info, "os", os)
        .entry(Status::Info, "kernel", kernel)
        .entry(Status::Info, "arch", std::env::consts::ARCH)
        .entry(Status::Info, "glibc", glibc_version());
}

fn glibc_version() -> String {
    unsafe extern "C" {
        fn gnu_get_libc_version() -> *const c_char;
    }
    // SAFETY: glibc documents gnu_get_libc_version as taking no arguments and returning a
    // pointer to a static, NUL-terminated string that lives as long as the process.
    let version = unsafe { CStr::from_ptr(gnu_get_libc_version()) };
    version.to_string_lossy().into_owned()
}

async fn session(section: &mut Section, bus: Option<&Connection>) {
    let mut desktop = String::new();
    for var in [
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "WAYLAND_DISPLAY",
        "DISPLAY",
    ] {
        let value = std::env::var(var).unwrap_or_default();
        if var == "XDG_CURRENT_DESKTOP" {
            desktop.clone_from(&value);
        }
        let shown = if value.is_empty() { "(unset)" } else { &value };
        section.entry(Status::Info, var, shown);
    }

    let is_gnome = desktop.split(':').any(|name| name == "GNOME");
    if let (true, Some(bus)) = (is_gnome, bus) {
        let version = get_property(
            bus,
            "org.gnome.Shell",
            "/org/gnome/Shell",
            "org.gnome.Shell",
            "ShellVersion",
        )
        .await
        .and_then(|value| {
            <&str>::try_from(&value)
                .map(str::to_owned)
                .map_err(|err| err.to_string())
        });
        match version {
            Ok(version) => section.entry(Status::Info, "GNOME Shell", version),
            Err(err) => section.entry(Status::Warn, "GNOME Shell", err),
        };
    }
}

async fn probe_portals(section: &mut Section, bus: &Connection) {
    match get_all(bus, PORTAL_SERVICE, "org.freedesktop.portal.RemoteDesktop").await {
        Ok(props) => {
            let version = version(&props);
            let devices = device_types(&props, "AvailableDeviceTypes");
            let (status, note) = if version >= 2 {
                (Status::Ok, "restore tokens and ConnectToEIS for libei")
            } else {
                (Status::Warn, "no ConnectToEIS: injection needs version 2")
            };
            section.entry(
                status,
                "RemoteDesktop",
                format!("v{version}  devices: {devices}  ({note})"),
            );
        }
        Err(err) => missing(section, "RemoteDesktop", &err),
    }

    match get_all(bus, PORTAL_SERVICE, "org.freedesktop.portal.InputCapture").await {
        Ok(props) => {
            let version = version(&props);
            let capabilities = device_types(&props, "SupportedCapabilities");
            let (status, note) = if version >= 2 {
                (Status::Ok, "persistent sessions")
            } else {
                (
                    Status::Warn,
                    "v1 only: a consent dialog every capture session",
                )
            };
            section.entry(
                status,
                "InputCapture",
                format!("v{version}  capabilities: {capabilities}  ({note})"),
            );
        }
        Err(err) => missing(section, "InputCapture", &err),
    }

    match get_all(bus, PORTAL_SERVICE, "org.freedesktop.portal.Clipboard").await {
        Ok(props) => {
            let version = version(&props);
            section.entry(
                Status::Ok,
                "Clipboard",
                format!("v{version}  (shares a RemoteDesktop session)"),
            );
        }
        Err(err) => missing(section, "Clipboard", &err),
    }

    match get_all(bus, PORTAL_SERVICE, "org.freedesktop.host.portal.Registry").await {
        Ok(props) => {
            let version = version(&props);
            section.entry(
                Status::Ok,
                "Registry",
                format!("v{version}  (a stable app ID, so grants persist outside Flatpak)"),
            );
        }
        Err(err) => missing(section, "Registry", &err),
    }

    match get_all(
        bus,
        PORTAL_SERVICE,
        "org.freedesktop.portal.GlobalShortcuts",
    )
    .await
    {
        Ok(props) => {
            let version = version(&props);
            section.entry(
                Status::Info,
                "GlobalShortcuts",
                format!("v{version}  (switch hotkeys)"),
            );
        }
        Err(err) => missing(section, "GlobalShortcuts", &err),
    }
}

fn missing(section: &mut Section, name: &str, err: &str) {
    section.entry(Status::Missing, name, format!("not offered ({err})"));
}

fn version(props: &HashMap<String, OwnedVariant>) -> u32 {
    props
        .get("version")
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
}

fn device_types(props: &HashMap<String, OwnedVariant>, property: &str) -> String {
    let Some(bits) = props
        .get(property)
        .and_then(|value| u32::try_from(value).ok())
    else {
        return "unknown".to_owned();
    };
    let names: Vec<&str> = DEVICE_TYPES
        .iter()
        .filter(|(bit, _)| bits & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

async fn properties_proxy<'a>(
    bus: &'a Connection,
    service: &'a str,
    path: &'a str,
) -> Result<PropertiesProxy<'a>, String> {
    with_timeout(
        PropertiesProxy::builder(bus)
            .destination(service)
            .path(path)
            .build(),
    )
    .await
}

async fn get_all(
    bus: &Connection,
    service: &str,
    interface: &str,
) -> Result<HashMap<String, OwnedVariant>, String> {
    let interface = InterfaceName::try_from(interface).map_err(|err| err.to_string())?;
    let proxy = properties_proxy(bus, service, PORTAL_PATH).await?;
    with_timeout(proxy.get_all(interface)).await
}

async fn get_property(
    bus: &Connection,
    service: &str,
    path: &str,
    interface: &str,
    property: &str,
) -> Result<OwnedVariant, String> {
    let interface = InterfaceName::try_from(interface).map_err(|err| err.to_string())?;
    let proxy = properties_proxy(bus, service, path).await?;
    with_timeout(proxy.get(interface, property)).await
}

/// Bounds a D-Bus call, flattening its error and a timeout into one message.
async fn with_timeout<T, E: std::fmt::Display>(
    call: impl Future<Output = Result<T, E>>,
) -> Result<T, String> {
    match tokio::time::timeout(DBUS_TIMEOUT, call).await {
        Ok(result) => result.map_err(|err| err.to_string()),
        Err(_) => Err(format!("no answer within {}s", DBUS_TIMEOUT.as_secs())),
    }
}

/// Which of the session's display servers mkc runs on, as the agent picks.
fn session_kind() -> &'static str {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    match std::env::var("XDG_SESSION_TYPE").ok().as_deref() {
        Some("x11") => "x11",
        Some("wayland") => "wayland",
        _ if !set("WAYLAND_DISPLAY") && set("DISPLAY") => "x11",
        _ => "wayland",
    }
}

fn backend(section: &mut Section) {
    let chosen = match session_kind() {
        "x11" => "X11: XTest, XInput 2 and the CLIPBOARD selection",
        _ if crate::wlr::Wlr::available() => {
            "wlroots: virtual pointer and keyboard, layer-shell edges and data-control"
        }
        _ => "portals: RemoteDesktop with libei, InputCapture and Clipboard",
    };
    section.entry(Status::Info, "desktop", chosen);
}

fn x11(section: &mut Section) {
    if session_kind() != "x11" {
        section.entry(Status::Info, "server", "not an X11 session");
        return;
    }
    match crate::x11::X11::connect() {
        Ok(x) => {
            let monitors = x.monitors().map(|monitors| monitors.len()).unwrap_or(0);
            section.entry(
                Status::Ok,
                "server",
                format!("XTest, XInput 2.2 and XKB; {monitors} monitor(s)"),
            );
        }
        Err(err) => {
            section.entry(Status::Missing, "server", format!("{err:#}"));
        }
    }
}

fn wayland(section: &mut Section) {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        section.entry(Status::Info, "compositor", "not a Wayland session");
        return;
    }
    let globals = match wayland_globals() {
        Ok(globals) => globals,
        Err(err) => {
            section.entry(Status::Warn, "compositor", format!("cannot connect: {err}"));
            return;
        }
    };
    section.entry(
        Status::Info,
        "globals",
        format!("{} advertised", globals.len()),
    );
    for (interface, purpose) in WAYLAND_PROTOCOLS {
        match globals.get(interface) {
            Some(version) => section.entry(Status::Ok, interface, format!("v{version}  {purpose}")),
            None => section.entry(Status::Missing, interface, purpose),
        };
    }
}

/// The interface names and versions of every global the compositor advertises.
#[derive(Default)]
struct Globals(HashMap<String, u32>);

impl Dispatch<WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        _registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &WaylandConnection,
        _queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            interface, version, ..
        } = event
        {
            let entry = state.0.entry(interface).or_default();
            *entry = (*entry).max(version);
        }
    }
}

fn wayland_globals() -> Result<HashMap<String, u32>, Box<dyn std::error::Error>> {
    let conn = WaylandConnection::connect_to_env()?;
    let mut queue = conn.new_event_queue();
    let _registry = conn.display().get_registry(&queue.handle(), ());
    let mut globals = Globals::default();
    queue.roundtrip(&mut globals)?;
    Ok(globals.0)
}

fn devices(section: &mut Section) {
    // Opening /dev/uinput creates nothing; a device appears only after UI_DEV_CREATE.
    let (status, value) = match std::fs::OpenOptions::new().write(true).open("/dev/uinput") {
        Ok(_) => (
            Status::Ok,
            "writable: system mode works without setup".to_owned(),
        ),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => (
            Status::Info,
            "not writable: system mode needs its udev rule".to_owned(),
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => (
            Status::Missing,
            "absent: the uinput module is not loaded".to_owned(),
        ),
        Err(err) => (Status::Warn, err.to_string()),
    };
    section.entry(status, "/dev/uinput", value);
}
