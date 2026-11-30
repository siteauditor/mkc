//! The sender and receiver against a mock EIS server built from reis's server side, on a socket
//! pair: no compositor needed.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use mkc_core::input::{InputEvent, PointerButton};
use mkc_proto::HidUsage;
use reis::PendingRequestResult;
use reis::eis::{self, device::DeviceType};
use reis::handshake::EisHandshaker;
use reis::request::{Connection, Device, DeviceCapability, EisRequest, EisRequestConverter};

use super::{EiReceiver, EiSender, Received};

/// Serves one client until it hangs up: answers the handshake, offers a seat, and passes every
/// later request to `on_request`. Returns the log `on_request` wrote.
fn serve(
    socket: UnixStream,
    mut on_request: impl FnMut(&Connection, EisRequest, &mut Vec<String>),
) -> Vec<String> {
    let context = eis::Context::new(socket).unwrap();
    let mut handshaker = EisHandshaker::new(&context, 1);
    let mut converter: Option<EisRequestConverter> = None;
    // Kept only so the seat outlives the session.
    let mut _seat = None;
    let mut log = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        match context.read() {
            Err(_) => break, // the client hung up
            Ok(0) => thread::sleep(Duration::from_millis(1)),
            Ok(_) => {}
        }
        while let Some(pending) = context.pending_request() {
            let PendingRequestResult::Request(request) = pending else {
                panic!("malformed request from the client");
            };
            match &mut converter {
                None => {
                    if let Some(response) = handshaker.handle_request(request).unwrap() {
                        let connected = EisRequestConverter::new(&context, response, 1);
                        _seat = Some(connected.handle().add_seat(
                            Some("seat0"),
                            DeviceCapability::Pointer
                                | DeviceCapability::Button
                                | DeviceCapability::Scroll
                                | DeviceCapability::Keyboard,
                        ));
                        converter = Some(connected);
                    }
                }
                Some(converter) => {
                    converter.handle_request(request).unwrap();
                    while let Some(request) = converter.next_request() {
                        on_request(converter.handle(), request, &mut log);
                    }
                }
            }
        }
        let _ = context.flush();
    }
    log
}

fn add_devices(request: &EisRequest, devices: &mut Vec<Device>) {
    let EisRequest::Bind(bind) = request else {
        return;
    };
    let pointer = bind.seat.add_device(
        Some("pointer"),
        DeviceType::Virtual,
        DeviceCapability::Pointer | DeviceCapability::Button | DeviceCapability::Scroll,
        |_| {},
    );
    let keyboard = bind.seat.add_device(
        Some("keyboard"),
        DeviceType::Virtual,
        DeviceCapability::Keyboard.into(),
        |_| {},
    );
    pointer.resumed();
    keyboard.resumed();
    devices.extend([pointer, keyboard]);
}

fn device_name(device: &Device) -> &str {
    device.name().unwrap_or("?")
}

fn socket_pair() -> (UnixStream, OwnedFd) {
    let (server, client) = UnixStream::pair().unwrap();
    (server, client.into())
}

#[tokio::test]
async fn sender_emulates_on_the_devices_the_server_offers() {
    let (server_socket, client_socket) = socket_pair();
    let server = thread::spawn(move || {
        let mut devices = Vec::new();
        serve(server_socket, |_, request, log| {
            add_devices(&request, &mut devices);
            let line = match request {
                EisRequest::DeviceStartEmulating(start) => {
                    format!("start {}", device_name(&start.device))
                }
                EisRequest::DeviceStopEmulating(stop) => {
                    format!("stop {}", device_name(&stop.device))
                }
                EisRequest::Frame(frame) => format!("frame {}", device_name(&frame.device)),
                EisRequest::PointerMotion(motion) => format!("motion {} {}", motion.dx, motion.dy),
                EisRequest::Button(button) => {
                    format!("button {:#x} {:?}", button.button, button.state)
                }
                EisRequest::ScrollDiscrete(scroll) => {
                    format!("scroll {} {}", scroll.discrete_dx, scroll.discrete_dy)
                }
                EisRequest::KeyboardKey(key) => format!("key {} {:?}", key.key, key.state),
                _ => return,
            };
            log.push(line);
        })
    });

    let mut sender = EiSender::connect(client_socket, "mkc-test").await.unwrap();
    sender
        .wait_until_ready(
            &[DeviceCapability::Pointer, DeviceCapability::Keyboard],
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    for event in [
        InputEvent::PointerMotion { dx: 10.0, dy: -5.0 },
        InputEvent::Button {
            button: PointerButton::Left,
            pressed: true,
        },
        InputEvent::ScrollDiscrete { x120: 0, y120: 120 },
        InputEvent::Key {
            key: HidUsage::KEY_A,
            pressed: true,
        },
    ] {
        sender.send(event).unwrap();
    }
    sender.stop().unwrap();
    drop(sender);

    let log = server.join().unwrap();
    assert_eq!(
        log,
        [
            "start pointer",
            "motion 10 -5",
            "frame pointer",
            "button 0x110 Press",
            "frame pointer",
            "scroll 0 120",
            "frame pointer",
            "start keyboard",
            "key 30 Press",
            "frame keyboard",
            "stop pointer",
            "stop keyboard",
        ]
    );
}

#[tokio::test]
async fn receiver_translates_captured_input() {
    let (server_socket, client_socket) = socket_pair();
    let server = thread::spawn(move || {
        let mut devices = Vec::new();
        serve(server_socket, |_, request, _| {
            if !matches!(request, EisRequest::Bind(_)) {
                return;
            }
            add_devices(&request, &mut devices);
            let [pointer, keyboard] = &devices[..] else {
                unreachable!("add_devices adds two devices");
            };
            pointer.start_emulating(1);
            let motion = pointer.interface::<eis::Pointer>().unwrap();
            motion.motion_relative(3.0, -4.0);
            pointer.frame(1_000);
            let buttons = pointer.interface::<eis::Button>().unwrap();
            buttons.button(0x113, eis::button::ButtonState::Press);
            pointer.frame(2_000);
            pointer.stop_emulating();

            keyboard.start_emulating(2);
            let keys = keyboard.interface::<eis::Keyboard>().unwrap();
            keys.key(30, eis::keyboard::KeyState::Press);
            keys.key(0x2ff, eis::keyboard::KeyState::Press);
            keyboard.frame(3_000);
            keyboard.stop_emulating();
        })
    });

    let mut receiver = EiReceiver::connect(client_socket, "mkc-test")
        .await
        .unwrap();
    let (mut received, mut lifecycle) = (Vec::new(), Vec::new());
    while received.len() < 11 {
        let next = tokio::time::timeout(Duration::from_secs(5), receiver.next())
            .await
            .expect("the mock server stopped sending")
            .unwrap();
        match next.expect("the mock server disconnected") {
            Received::Lifecycle(note) => lifecycle.push(note),
            item => received.push(item),
        }
    }
    drop(receiver);
    server.join().unwrap();

    assert_eq!(lifecycle[0], "seat seat0 bound");
    assert!(lifecycle.contains(&"device pointer added (Pointer, Button, Scroll)".to_owned()));
    assert!(lifecycle.contains(&"device keyboard resumed (Keyboard)".to_owned()));
    assert_eq!(
        received,
        [
            Received::Started,
            Received::Input(InputEvent::PointerMotion { dx: 3.0, dy: -4.0 }),
            Received::Frame,
            Received::Input(InputEvent::Button {
                button: PointerButton::Back,
                pressed: true
            }),
            Received::Frame,
            Received::Stopped,
            Received::Started,
            Received::Input(InputEvent::Key {
                key: HidUsage::KEY_A,
                pressed: true
            }),
            Received::Ignored("evdev key 767".into()),
            Received::Frame,
            Received::Stopped,
        ]
    );
}
