//! Pipe transport assertions against the production AppKit stdin/event loop.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use super::{PRESENCE_EVIDENCE_CAPTURABLE_ENV, PresenceCommand, PresenceEvent, PresenceSurface};
use std::io::{BufRead, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn event(events: &Receiver<String>) -> PresenceEvent {
    let line = events
        .recv_timeout(Duration::from_secs(5))
        .expect("production stdout event");
    serde_json::from_str(&line).expect("line-delimited PresenceEvent")
}

fn send(helper: &mut Helper, command: &PresenceCommand) {
    let stdin = helper.0.stdin.as_mut().unwrap();
    writeln!(stdin, "{}", serde_json::to_string(command).unwrap()).unwrap();
    stdin.flush().unwrap();
}

pub(super) fn run() {
    for capturable in [false, true] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.arg("--presence-transport-child");
        command.env_remove(PRESENCE_EVIDENCE_CAPTURABLE_ENV);
        if capturable {
            command.env(PRESENCE_EVIDENCE_CAPTURABLE_ENV, "1");
        }
        let mut helper = Helper(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = helper.0.stdout.take().unwrap();
        let (tx, events) = channel();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
            {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        assert_eq!(
            event(&events),
            PresenceEvent::Ready {
                platform: "macos".into(),
                capture_excluded: !capturable,
            }
        );
        let surface = PresenceSurface::Screen;
        send(
            &mut helper,
            &PresenceCommand::Show {
                surface,
                label: "Transport test fixture".into(),
            },
        );
        // Two distinct sequences prove flush, repeat delivery and ordering.
        // Direct Overlay::apply assertions cannot observe this stdout seam.
        for seq in [4101, 4102] {
            send(&mut helper, &PresenceCommand::Conceal { surface, seq });
            assert_eq!(
                event(&events),
                PresenceEvent::Ack { seq },
                "production loop must emit Conceal Ack (capturable={capturable})"
            );
            send(&mut helper, &PresenceCommand::Reveal { surface });
        }
        drop(helper.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = helper.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "production loop must exit on stdin EOF"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(status.success(), "production helper exit: {status}");
        reader.join().unwrap();
        assert!(events.try_recv().is_err(), "no extra Ack or Ready at EOF");
        eprintln!(
            "MACOS_TRANSPORT: PASS capturable={capturable}; Ready + two ordered Conceal Acks + EOF"
        );
    }
}
