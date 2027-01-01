use std::{
    collections::HashSet,
    os::unix::io::{AsRawFd, RawFd},
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HotplugEventAction {
    #[default]
    Add,
    Remove,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UdevHotplugEvent {
    MtpDevice {
        syspath: String,
        name: String,
        uri: String,
        vid: Option<String>,
        pid: Option<String>,
    },
    CameraDevice {
        syspath: String,
        name: String,
        uri: String,
        vid: Option<String>,
        pid: Option<String>,
    },
    UsbGamepad {
        usb_syspath: String,
        name: String,
        vid: Option<String>,
        pid: Option<String>,
    },
    UsbDeviceChanged {
        action: HotplugEventAction,
        syspath: String,
        name: String,
        vid: Option<String>,
        pid: Option<String>,
    },
    BacklightChanged,
}

/// Pure property snapshot decoupled from `udev::Device` for unit testing.
#[derive(Clone, Debug, Default)]
pub struct RawUdevEvent {
    pub action: HotplugEventAction,
    pub subsystem: String,
    pub devtype: Option<String>,
    pub syspath: String,
    pub usb_parent_syspath: Option<String>,
    pub is_bluetooth_parent: bool,
    pub busnum: Option<String>,
    pub devnum: Option<String>,
    pub id_mtp_device: bool,
    pub id_gphoto2: bool,
    pub id_input_joystick: bool,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub model_name: Option<String>,
}

/// Non-blocking `udev` netlink monitor for `usb`, `input`, and `backlight` events.
pub struct UdevHotplugMonitor {
    socket: udev::MonitorSocket,
    seen_usb_gamepads: HashSet<String>,
}

impl UdevHotplugMonitor {
    /// Start listening to `udev` netlink events for the `usb`, `input`, and `backlight` subsystems.
    pub fn start() -> std::io::Result<Self> {
        let socket = udev::MonitorBuilder::new()?
            .match_subsystem("usb")?
            .match_subsystem("input")?
            .match_subsystem("backlight")?
            .listen()?;
        Ok(Self { socket, seen_usb_gamepads: HashSet::new() })
    }

    /// Return the underlying netlink socket file descriptor for `poll()`.
    pub fn as_raw_fd(&self) -> RawFd {
        self.socket.as_raw_fd()
    }

    /// Drain all pending `Add`, `Remove`, and backlight `Change` events from the non-blocking socket.
    pub fn drain_events(&mut self) -> Vec<UdevHotplugEvent> {
        let mut events = Vec::new();
        for event in self.socket.iter() {
            let action = match event.event_type() {
                udev::EventType::Add => HotplugEventAction::Add,
                udev::EventType::Remove => HotplugEventAction::Remove,
                udev::EventType::Change => {
                    let device = event.device();
                    let subsystem = device.subsystem().and_then(|s| s.to_str());
                    if let Some(ev) = classify_udev_change_event(subsystem) {
                        events.push(ev);
                    }
                    continue;
                }
                _ => continue,
            };
            let raw = extract_raw_udev_event(&event.device(), action);
            events.extend(classify_raw_udev_event(&raw, &mut self.seen_usb_gamepads));
        }
        events
    }
}

fn classify_udev_change_event(subsystem: Option<&str>) -> Option<UdevHotplugEvent> {
    match subsystem {
        Some("backlight") => Some(UdevHotplugEvent::BacklightChanged),
        _ => None,
    }
}

fn prop_str(device: &udev::Device, key: &str) -> Option<String> {
    device
        .property_value(key)
        .and_then(|v| v.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_raw_udev_event(device: &udev::Device, action: HotplugEventAction) -> RawUdevEvent {
    let subsystem = device
        .subsystem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let devtype = device
        .devtype()
        .and_then(|s| s.to_str())
        .map(str::to_string);
    let syspath = device.syspath().to_string_lossy().into_owned();
    let usb_parent = device
        .parent_with_subsystem_devtype("usb", "usb_device")
        .ok()
        .flatten();
    let usb_parent_syspath = usb_parent
        .as_ref()
        .map(|p| p.syspath().to_string_lossy().into_owned());
    let is_bluetooth_parent = device
        .parent_with_subsystem("bluetooth")
        .ok()
        .flatten()
        .is_some()
        || prop_str(device, "ID_BUS").as_deref() == Some("bluetooth");

    let busnum = prop_str(device, "BUSNUM")
        .or_else(|| usb_parent.as_ref().and_then(|p| prop_str(p, "BUSNUM")));
    let devnum = prop_str(device, "DEVNUM")
        .or_else(|| usb_parent.as_ref().and_then(|p| prop_str(p, "DEVNUM")));
    let id_mtp_device = prop_str(device, "ID_MTP_DEVICE").as_deref() == Some("1");
    let id_gphoto2 = prop_str(device, "ID_GPHOTO2").as_deref() == Some("1");
    let id_input_joystick = prop_str(device, "ID_INPUT_JOYSTICK").as_deref() == Some("1");
    let vendor_id = prop_str(device, "ID_VENDOR_ID").or_else(|| {
        usb_parent
            .as_ref()
            .and_then(|p| prop_str(p, "ID_VENDOR_ID"))
    });
    let product_id = prop_str(device, "ID_MODEL_ID")
        .or_else(|| usb_parent.as_ref().and_then(|p| prop_str(p, "ID_MODEL_ID")));
    let model_name = prop_str(device, "ID_MODEL_FROM_DATABASE")
        .or_else(|| prop_str(device, "ID_MODEL"))
        .or_else(|| prop_str(device, "NAME"))
        .or_else(|| {
            usb_parent.as_ref().and_then(|p| {
                prop_str(p, "ID_MODEL_FROM_DATABASE")
                    .or_else(|| prop_str(p, "ID_MODEL"))
                    .or_else(|| prop_str(p, "NAME"))
            })
        });

    RawUdevEvent {
        action,
        subsystem,
        devtype,
        syspath,
        usb_parent_syspath,
        is_bluetooth_parent,
        busnum,
        devnum,
        id_mtp_device,
        id_gphoto2,
        id_input_joystick,
        vendor_id,
        product_id,
        model_name,
    }
}

/// Build a zero-padded GVfs USB URI (`"<scheme>://[usb:BBB,DDD]/"`) when `busnum` and `devnum`
/// are valid `1..=999` integers.
pub fn build_gvfs_usb_uri(scheme: &str, busnum: &str, devnum: &str) -> Option<String> {
    let scheme = scheme.trim();
    if scheme.is_empty() {
        return None;
    }
    let bus: u32 = busnum.trim().parse().ok()?;
    let dev: u32 = devnum.trim().parse().ok()?;
    if !(1..=999).contains(&bus) || !(1..=999).contains(&dev) {
        return None;
    }
    Some(format!("{scheme}://[usb:{bus:03},{dev:03}]/"))
}

fn device_display_name(raw: &RawUdevEvent, fallback: &str) -> String {
    raw.model_name
        .as_deref()
        .map(|s| s.trim().trim_matches('"').trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

/// Classify a raw `udev` event into high-level hotplug events while deduplicating USB gamepads
/// across sibling `input` device nodes under the same `usb_device` parent.
pub fn classify_raw_udev_event(
    raw: &RawUdevEvent,
    seen_usb_gamepads: &mut HashSet<String>,
) -> Vec<UdevHotplugEvent> {
    let mut events = Vec::new();

    if raw.subsystem == "usb" && raw.devtype.as_deref() == Some("usb_device") {
        events.push(UdevHotplugEvent::UsbDeviceChanged {
            action: raw.action,
            syspath: raw.syspath.clone(),
            name: device_display_name(raw, "USB Device"),
            vid: raw.vendor_id.clone(),
            pid: raw.product_id.clone(),
        });

        match raw.action {
            HotplugEventAction::Remove => {
                seen_usb_gamepads.remove(&raw.syspath);
            }
            HotplugEventAction::Add => {
                if raw.id_mtp_device {
                    if let (Some(bus), Some(dev)) = (raw.busnum.as_deref(), raw.devnum.as_deref()) {
                        if let Some(uri) = build_gvfs_usb_uri("mtp", bus, dev) {
                            events.push(UdevHotplugEvent::MtpDevice {
                                syspath: raw.syspath.clone(),
                                name: device_display_name(raw, "Phone"),
                                uri,
                                vid: raw.vendor_id.clone(),
                                pid: raw.product_id.clone(),
                            });
                        }
                    }
                } else if raw.id_gphoto2 {
                    if let (Some(bus), Some(dev)) = (raw.busnum.as_deref(), raw.devnum.as_deref()) {
                        if let Some(uri) = build_gvfs_usb_uri("gphoto2", bus, dev) {
                            events.push(UdevHotplugEvent::CameraDevice {
                                syspath: raw.syspath.clone(),
                                name: device_display_name(raw, "Camera"),
                                uri,
                                vid: raw.vendor_id.clone(),
                                pid: raw.product_id.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    if raw.subsystem == "input"
        && raw.action == HotplugEventAction::Add
        && raw.id_input_joystick
        && !raw.is_bluetooth_parent
    {
        if let Some(usb_syspath) = raw.usb_parent_syspath.as_ref().filter(|s| !s.is_empty()) {
            if seen_usb_gamepads.insert(usb_syspath.clone()) {
                events.push(UdevHotplugEvent::UsbGamepad {
                    usb_syspath: usb_syspath.clone(),
                    name: device_display_name(raw, "Controller"),
                    vid: raw.vendor_id.clone(),
                    pid: raw.product_id.clone(),
                });
            }
        }
    }

    events
}

/// Return whether `gio mount` stderr indicates the GVfs location is already mounted.
pub fn is_gio_already_mounted_error(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("already mounted")
}

/// Spawn a detached `"tema-gio-open"` thread that runs `gio mount <uri>` (treating already-mounted
/// as success) and then launches `file_manager` (or `"xdg-open"`) on `<uri>`. On failure, invokes
/// `on_error` with a human-readable message.
pub fn spawn_gio_mount_and_open(
    uri: String,
    file_manager: Option<String>,
    on_error: impl FnOnce(String) + Send + 'static,
) {
    let program = file_manager
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "xdg-open".to_string());

    if let Err(err) = std::thread::Builder::new()
        .name("tema-gio-open".into())
        .spawn(move || {
            match Command::new("gio")
                .args(["mount", &uri])
                .stdin(Stdio::null())
                .output()
            {
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if !output.status.success() && !is_gio_already_mounted_error(&stderr) {
                        let detail = stderr.trim();
                        let msg = if detail.is_empty() {
                            format!("Failed to mount {uri}")
                        } else {
                            detail.to_string()
                        };
                        on_error(msg);
                        return;
                    }
                }
                Err(err) => {
                    on_error(format!("Failed to run gio mount: {err}"));
                    return;
                }
            }

            let mut cmd = Command::new(&program);
            cmd.arg(&uri)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::mem_hygiene::scrub_child_env(&mut cmd);
            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(err) => {
                    on_error(format!("Failed to launch {program}: {err}"));
                    return;
                }
            };

            if let Err(err) = child.wait() {
                log::debug!("failed to wait on file manager {program}: {err}");
            }
        })
    {
        log::warn!("failed to spawn tema-gio-open thread: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_gvfs_usb_uri_zero_pads_bus_and_dev() {
        assert_eq!(build_gvfs_usb_uri("mtp", "1", "7").as_deref(), Some("mtp://[usb:001,007]/"));
        assert_eq!(
            build_gvfs_usb_uri("gphoto2", "012", "345").as_deref(),
            Some("gphoto2://[usb:012,345]/")
        );
        assert_eq!(build_gvfs_usb_uri("mtp", "0", "1"), None);
        assert_eq!(build_gvfs_usb_uri("mtp", "1", "0"), None);
        assert_eq!(build_gvfs_usb_uri("mtp", "1000", "1"), None);
        assert_eq!(build_gvfs_usb_uri("mtp", "abc", "1"), None);
        assert_eq!(build_gvfs_usb_uri("", "1", "7"), None);
    }

    #[test]
    fn classify_mtp_camera_and_usb_gamepad_deduplicates_and_ignores_bluetooth() {
        let mut seen = HashSet::new();

        let mtp = RawUdevEvent {
            action: HotplugEventAction::Add,
            subsystem: "usb".into(),
            devtype: Some("usb_device".into()),
            syspath: "/sys/devices/pci0000:00/usb1/1-2".into(),
            busnum: Some("1".into()),
            devnum: Some("7".into()),
            id_mtp_device: true,
            vendor_id: Some("18d1".into()),
            product_id: Some("4ee1".into()),
            model_name: Some("  \"Pixel 8\" ".into()),
            ..Default::default()
        };
        assert_eq!(
            classify_raw_udev_event(&mtp, &mut seen),
            vec![
                UdevHotplugEvent::UsbDeviceChanged {
                    action: HotplugEventAction::Add,
                    syspath: "/sys/devices/pci0000:00/usb1/1-2".into(),
                    name: "Pixel 8".into(),
                    vid: Some("18d1".into()),
                    pid: Some("4ee1".into()),
                },
                UdevHotplugEvent::MtpDevice {
                    syspath: "/sys/devices/pci0000:00/usb1/1-2".into(),
                    name: "Pixel 8".into(),
                    uri: "mtp://[usb:001,007]/".into(),
                    vid: Some("18d1".into()),
                    pid: Some("4ee1".into()),
                },
            ]
        );

        let camera = RawUdevEvent {
            action: HotplugEventAction::Add,
            subsystem: "usb".into(),
            devtype: Some("usb_device".into()),
            syspath: "/sys/devices/pci0000:00/usb1/1-3".into(),
            busnum: Some("2".into()),
            devnum: Some("14".into()),
            id_gphoto2: true,
            ..Default::default()
        };
        assert_eq!(
            classify_raw_udev_event(&camera, &mut seen),
            vec![
                UdevHotplugEvent::UsbDeviceChanged {
                    action: HotplugEventAction::Add,
                    syspath: "/sys/devices/pci0000:00/usb1/1-3".into(),
                    name: "USB Device".into(),
                    vid: None,
                    pid: None,
                },
                UdevHotplugEvent::CameraDevice {
                    syspath: "/sys/devices/pci0000:00/usb1/1-3".into(),
                    name: "Camera".into(),
                    uri: "gphoto2://[usb:002,014]/".into(),
                    vid: None,
                    pid: None,
                },
            ]
        );

        let usb_pad_parent = "/sys/devices/pci0000:00/usb1/1-4";
        let pad_js0 = RawUdevEvent {
            action: HotplugEventAction::Add,
            subsystem: "input".into(),
            syspath: "/sys/devices/pci0000:00/usb1/1-4/input/input10/js0".into(),
            usb_parent_syspath: Some(usb_pad_parent.into()),
            id_input_joystick: true,
            vendor_id: Some("054c".into()),
            product_id: Some("0ce6".into()),
            model_name: Some("DualSense Wireless Controller".into()),
            ..Default::default()
        };
        let pad_event0 = RawUdevEvent {
            syspath: "/sys/devices/pci0000:00/usb1/1-4/input/input10/event10".into(),
            ..pad_js0.clone()
        };

        assert_eq!(
            classify_raw_udev_event(&pad_js0, &mut seen),
            vec![UdevHotplugEvent::UsbGamepad {
                usb_syspath: usb_pad_parent.into(),
                name: "DualSense Wireless Controller".into(),
                vid: Some("054c".into()),
                pid: Some("0ce6".into()),
            }]
        );
        // Sibling input node under the same USB parent is deduplicated.
        assert!(classify_raw_udev_event(&pad_event0, &mut seen).is_empty());

        // Bluetooth-parented joystick must be ignored even if a syspath is present.
        let bt_pad = RawUdevEvent {
            is_bluetooth_parent: true,
            usb_parent_syspath: Some("/sys/devices/pci0000:00/usb1/1-9".into()),
            ..pad_js0.clone()
        };
        assert!(classify_raw_udev_event(&bt_pad, &mut seen).is_empty());

        // Removing the USB device clears deduplication so re-plugging emits again.
        let usb_remove = RawUdevEvent {
            action: HotplugEventAction::Remove,
            subsystem: "usb".into(),
            devtype: Some("usb_device".into()),
            syspath: usb_pad_parent.into(),
            vendor_id: Some("054c".into()),
            product_id: Some("0ce6".into()),
            model_name: Some("DualSense Wireless Controller".into()),
            ..Default::default()
        };
        assert_eq!(
            classify_raw_udev_event(&usb_remove, &mut seen),
            vec![UdevHotplugEvent::UsbDeviceChanged {
                action: HotplugEventAction::Remove,
                syspath: usb_pad_parent.into(),
                name: "DualSense Wireless Controller".into(),
                vid: Some("054c".into()),
                pid: Some("0ce6".into()),
            }]
        );
        assert_eq!(
            classify_raw_udev_event(&pad_js0, &mut seen),
            vec![UdevHotplugEvent::UsbGamepad {
                usb_syspath: usb_pad_parent.into(),
                name: "DualSense Wireless Controller".into(),
                vid: Some("054c".into()),
                pid: Some("0ce6".into()),
            }]
        );
    }

    #[test]
    fn is_gio_already_mounted_error_matches_gvfs_message() {
        assert!(is_gio_already_mounted_error(
            "gio: mtp://[usb:001,007]/: Location is already mounted"
        ));
        assert!(is_gio_already_mounted_error("ALREADY MOUNTED"));
        assert!(!is_gio_already_mounted_error("gio: Unable to open MTP device"));
    }

    #[test]
    fn classify_udev_change_event_matches_backlight_only() {
        assert_eq!(
            classify_udev_change_event(Some("backlight")),
            Some(UdevHotplugEvent::BacklightChanged)
        );
        assert_eq!(classify_udev_change_event(Some("usb")), None);
        assert_eq!(classify_udev_change_event(Some("input")), None);
        assert_eq!(classify_udev_change_event(None), None);
    }
}
