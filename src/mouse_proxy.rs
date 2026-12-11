//! Middle-click interception.
//!
//! Reading a mouse through evdev only *observes* it: the compositor still sees
//! the middle click, so the focused application pastes the primary selection
//! at the same moment the pie menu opens. To swallow the click, each mouse is
//! grabbed exclusively and mirrored by a virtual mouse (uinput) that receives
//! every event except the middle button. The compositor then only sees the
//! virtual mouse.
//!
//! The grab belongs to this process: if the applet exits or crashes, the
//! kernel releases it and the real mouse works as before.

use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{Device, InputEvent, InputEventKind, Key};
use std::collections::HashSet;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::applet::GestureMessage;

/// Name prefix of every virtual device this program creates, so that device
/// scans can skip them.
pub const VIRTUAL_DEVICE_PREFIX: &str = "cosmic-pie-menu";

/// Running interception; dropping it releases all mice.
pub struct MouseProxy {
    stop: Arc<AtomicBool>,
}

impl Drop for MouseProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl MouseProxy {
    /// Starts intercepting every mouse `find_mice` returns, now and as mice
    /// are plugged in later. A middle click sends `ShowPieMenu` on `tx`.
    pub fn start(
        tx: Sender<GestureMessage>,
        find_mice: impl Fn() -> Vec<PathBuf> + Send + 'static,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let active: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));

        let manager_stop = stop.clone();
        std::thread::spawn(move || {
            while !manager_stop.load(Ordering::Relaxed) {
                for path in find_mice() {
                    let newly_added = active.lock().map(|mut a| a.insert(path.clone())).unwrap_or(false);
                    if !newly_added {
                        continue;
                    }
                    let (tx, stop, active) = (tx.clone(), manager_stop.clone(), active.clone());
                    std::thread::spawn(move || {
                        if let Err(e) = proxy_mouse(&path, &tx, &stop) {
                            eprintln!("Middle-click interception ended for {}: {e}", path.display());
                        }
                        if let Ok(mut active) = active.lock() {
                            active.remove(&path);
                        }
                    });
                }

                // Look for newly plugged-in mice every few seconds, but
                // notice a stop request quickly.
                for _ in 0..15 {
                    if manager_stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        });

        Self { stop }
    }
}

/// Builds a virtual mouse with the same buttons and axes as `device`.
fn mirror(device: &Device) -> std::io::Result<VirtualDevice> {
    let name = format!(
        "{VIRTUAL_DEVICE_PREFIX}: {}",
        device.name().unwrap_or("mouse")
    );
    let mut builder = VirtualDeviceBuilder::new()?
        .name(&name)
        // Same vendor/product, so per-device settings still match.
        .input_id(device.input_id());
    if let Some(keys) = device.supported_keys() {
        builder = builder.with_keys(keys)?;
    }
    if let Some(axes) = device.supported_relative_axes() {
        builder = builder.with_relative_axes(axes)?;
    }
    builder.build()
}

/// Waits until the device has events to read; `false` on timeout.
fn wait_readable(device: &Device, timeout_ms: i32) -> bool {
    let mut fds = libc::pollfd {
        fd: device.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `fds` is a valid pollfd for the duration of the call.
    unsafe { libc::poll(&mut fds, 1, timeout_ms) > 0 }
}

fn proxy_mouse(
    path: &PathBuf,
    tx: &Sender<GestureMessage>,
    stop: &AtomicBool,
) -> std::io::Result<()> {
    let mut device = Device::open(path)?;
    let mut virtual_mouse = mirror(&device)?;

    // Non-blocking reads, paced by poll(), so a stop request is noticed even
    // while the mouse is idle.
    let fd = device.as_raw_fd();
    // SAFETY: plain fcntl calls on a file descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
    }

    // Grabbing while a button is held would leave the compositor waiting for
    // a release it never sees, so wait for all buttons to be up.
    while device.get_key_state().map(|keys| keys.iter().next().is_some()).unwrap_or(false) {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    device.grab()?;
    println!(
        "Intercepting middle click on {} ({})",
        device.name().unwrap_or("mouse"),
        path.display()
    );

    // Events are forwarded one SYN_REPORT-delimited packet at a time.
    let mut packet: Vec<InputEvent> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        if !wait_readable(&device, 200) {
            continue;
        }

        let fetched: std::io::Result<Vec<InputEvent>> =
            device.fetch_events().map(|events| events.collect());
        let events = match fetched {
            Ok(events) => events,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => {
                let _ = device.ungrab();
                return Err(e);
            }
        };

        for event in events {
            match event.kind() {
                InputEventKind::Key(Key::BTN_MIDDLE) => {
                    // Swallowed. Open the menu on press.
                    if event.value() == 1 && tx.send(GestureMessage::ShowPieMenu).is_err() {
                        let _ = device.ungrab();
                        return Ok(());
                    }
                }
                InputEventKind::Synchronization(_) => {
                    if !packet.is_empty() {
                        // emit() appends the SYN_REPORT itself.
                        virtual_mouse.emit(&packet)?;
                        packet.clear();
                    }
                }
                InputEventKind::Key(_) | InputEventKind::RelAxis(_) => packet.push(event),
                // Scan codes and anything else the virtual mouse does not declare.
                _ => {}
            }
        }
    }

    let _ = device.ungrab();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::{AttributeSet, EventType, RelativeAxisType};

    fn find_by_name(name: &str) -> Option<Device> {
        std::fs::read_dir("/dev/input").ok()?.flatten().find_map(|entry| {
            let path = entry.path();
            if !path.to_string_lossy().contains("event") {
                return None;
            }
            let device = Device::open(&path).ok()?;
            (device.name() == Some(name)).then_some(device)
        })
    }

    /// End-to-end check with a fake mouse: movement is mirrored, the middle
    /// click is swallowed and opens the menu. Needs /dev/uinput, and briefly
    /// moves the real pointer a few pixels right and back.
    /// Run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn middle_click_is_swallowed() {
        let mut keys = AttributeSet::<Key>::new();
        keys.insert(Key::BTN_LEFT);
        keys.insert(Key::BTN_MIDDLE);
        let mut axes = AttributeSet::<RelativeAxisType>::new();
        axes.insert(RelativeAxisType::REL_X);
        axes.insert(RelativeAxisType::REL_Y);

        let mut fake = VirtualDeviceBuilder::new()
            .unwrap()
            .name("pie-test-mouse")
            .with_keys(&keys)
            .unwrap()
            .with_relative_axes(&axes)
            .unwrap()
            .build()
            .unwrap();
        let fake_path = fake.enumerate_dev_nodes_blocking().unwrap().next().unwrap().unwrap();
        // Give udev a moment to set the permissions of the new node.
        std::thread::sleep(Duration::from_millis(500));

        let (tx, rx) = std::sync::mpsc::channel();
        let proxy = MouseProxy::start(tx, move || vec![fake_path.clone()]);

        // Wait for the mirror device to appear.
        let mirror_name = format!("{VIRTUAL_DEVICE_PREFIX}: pie-test-mouse");
        let mut mirror = None;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            mirror = find_by_name(&mirror_name);
            if mirror.is_some() {
                break;
            }
        }
        let mut mirror = mirror.expect("mirror device was not created");
        std::thread::sleep(Duration::from_millis(500)); // let the grab happen

        let rel = |v| InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_X.0, v);
        let middle = |v| InputEvent::new(EventType::KEY, Key::BTN_MIDDLE.code(), v);
        fake.emit(&[rel(3)]).unwrap();
        fake.emit(&[middle(1)]).unwrap();
        fake.emit(&[middle(0)]).unwrap();
        fake.emit(&[rel(-3)]).unwrap();
        std::thread::sleep(Duration::from_millis(300));

        assert!(wait_readable(&mirror, 500), "nothing was forwarded");
        let forwarded: Vec<InputEvent> = mirror.fetch_events().unwrap().collect();
        let moves: Vec<i32> = forwarded
            .iter()
            .filter(|e| matches!(e.kind(), InputEventKind::RelAxis(RelativeAxisType::REL_X)))
            .map(|e| e.value())
            .collect();
        assert_eq!(moves, [3, -3], "movement should be mirrored unchanged");
        assert!(
            !forwarded.iter().any(|e| matches!(e.kind(), InputEventKind::Key(_))),
            "the middle click must not be forwarded"
        );

        assert!(matches!(rx.try_recv(), Ok(GestureMessage::ShowPieMenu)));
        assert!(rx.try_recv().is_err(), "one click opens the menu once");

        drop(proxy);
    }
}
