//! Mouse clicks on X11, through the RECORD extension. Only button presses are asked for;
//! keyboard input is never recorded. RECORD reports each press with its place on the
//! screen, which an XInput raw event does not.

use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::record::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{BUTTON_PRESS_EVENT, ButtonPressEvent};
use x11rb::rust_connection::RustConnection;
use x11rb::x11_utils::TryParse;

use super::Press;
use crate::time;

/// The `category` of a reply that holds events from the server.
const FROM_SERVER: u8 = 0;
/// The `category` of the reply that says recording has begun.
const START_OF_DATA: u8 = 4;

pub struct ClickRecord {
    /// Ends the recording: the other connection is busy waiting for presses.
    control: RustConnection,
    context: record::Context,
    presses: Receiver<Press>,
    thread: Option<JoinHandle<()>>,
}

impl ClickRecord {
    /// None, after a line on stderr, when the server does not let presses be recorded;
    /// the recording then runs without clicks.
    pub fn start() -> Option<Self> {
        Self::try_start()
            .inspect_err(|e| eprintln!("clicks are not recorded: {e}"))
            .ok()
    }

    fn try_start() -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let control = super::x11::connect()?;
        let data = super::x11::connect()?;
        for conn in [&control, &data] {
            if conn
                .extension_information(record::X11_EXTENSION_NAME)?
                .is_none()
            {
                return Err("the X server has no RECORD extension".into());
            }
            conn.record_query_version(1, 13)?.reply()?;
        }
        let context = control.generate_id()?;
        let none = record::Range8 { first: 0, last: 0 };
        let range = record::Range {
            device_events: record::Range8 {
                first: BUTTON_PRESS_EVENT,
                last: BUTTON_PRESS_EVENT,
            },
            core_requests: none,
            core_replies: none,
            errors: none,
            ..Default::default()
        };
        control
            .record_create_context(context, 0, &[record::CS::ALL_CLIENTS.into()], &[range])?
            .check()?;
        let (sender, presses) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            // The replies end when the context is disabled or the server goes away.
            let Ok(replies) = data.record_enable_context(context) else {
                return;
            };
            for reply in replies {
                let Ok(reply) = reply else { return };
                if reply.category == START_OF_DATA {
                    let _ = ready_tx.send(());
                } else if reply.category == FROM_SERVER && !reply.client_swapped {
                    for (x, y, button) in presses_in(&reply.data) {
                        let press = (time::now_unix_ms(), x, y, button);
                        if sender.send(press).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        // A context disabled before it was enabled would leave the thread waiting.
        if ready.recv().is_err() {
            let _ = thread.join();
            return Err("the X server did not start recording".into());
        }
        Ok(Self {
            control,
            context,
            presses,
            thread: Some(thread),
        })
    }

    /// The next press seen, without waiting.
    pub fn try_next(&self) -> Option<Press> {
        self.presses.try_recv().ok()
    }
}

impl Drop for ClickRecord {
    fn drop(&mut self) {
        let disabled = self
            .control
            .record_disable_context(self.context)
            .is_ok_and(|cookie| cookie.check().is_ok());
        // Without a working connection there is no end to wait for; the thread ends with
        // its own connection or with the process.
        if disabled && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The presses of the three buttons in a reply's events. Buttons 4 and up are the wheel
/// and the side buttons.
fn presses_in(data: &[u8]) -> Vec<(f64, f64, &'static str)> {
    let (events, _) = data.as_chunks::<32>();
    events
        .iter()
        .filter_map(|bytes| {
            let (event, _) = ButtonPressEvent::try_parse(bytes).ok()?;
            if event.response_type & 0x7f != BUTTON_PRESS_EVENT {
                return None;
            }
            let button = match event.detail {
                1 => "left",
                2 => "middle",
                3 => "right",
                _ => return None,
            };
            Some((event.root_x.into(), event.root_y.into(), button))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::x11_utils::Serialize;

    #[test]
    fn only_presses_of_the_three_buttons_count() {
        let event = |response_type, detail, root_x| {
            ButtonPressEvent {
                response_type,
                detail,
                sequence: 0,
                time: 0,
                root: 0,
                event: 0,
                child: 0,
                root_x,
                root_y: 7,
                event_x: 0,
                event_y: 0,
                state: Default::default(),
                same_screen: true,
            }
            .serialize()
        };
        let press = BUTTON_PRESS_EVENT;
        let data = [
            event(press, 1, 10),
            event(press, 4, 11),
            event(press + 1, 1, 12),
            event(press, 3, -5),
            event(press, 2, 13),
        ]
        .concat();
        assert_eq!(
            presses_in(&data),
            [
                (10.0, 7.0, "left"),
                (-5.0, 7.0, "right"),
                (13.0, 7.0, "middle")
            ]
        );
        assert!(presses_in(&data[..31]).is_empty());
    }
}
