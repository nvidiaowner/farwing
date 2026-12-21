//! Controller side of the remote terminal: sends OPEN/INPUT/RESIZE/CLOSE on
//! the session channel and keeps the latest output of the active terminal.
use crate::features::stream_control::OutgoingControlMessage;
use anyhow::{Context, Result, anyhow};
use farwing_protocol::terminal::{self, Body};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::mpsc;

const OUTPUT_LIMIT: usize = 512 * 1024;

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub id: Option<u32>,
    pub opened: bool,
    pub exited: Option<i32>,
    pub error: Option<String>,
    pub output: String,
}

struct Session {
    id: u32,
    opened: bool,
    exited: Option<i32>,
    error: Option<String>,
    output: String,
}

#[derive(Default)]
struct State {
    outgoing: Option<mpsc::UnboundedSender<OutgoingControlMessage>>,
    next_id: u32,
    session: Option<Session>,
}

#[derive(Clone, Default)]
pub struct Controller {
    state: Arc<Mutex<State>>,
}

impl Controller {
    /// The session channel's outbox, installed by `StreamControlHandle::new`.
    pub(crate) fn attach_sender(&self, outgoing: mpsc::UnboundedSender<OutgoingControlMessage>) {
        lock(&self.state).outgoing = Some(outgoing);
    }

    /// Opens a terminal with a fresh id. `shell` empty lets the host choose.
    pub fn open(&self, shell: &str, cols: u32, rows: u32) -> Result<u32> {
        let mut state = lock(&self.state);
        let outgoing = state
            .outgoing
            .clone()
            .context("远程终端通道尚未就绪")?;
        state.next_id = state.next_id.wrapping_add(1).max(1);
        let id = state.next_id;
        state.session = Some(Session {
            id,
            opened: false,
            exited: None,
            error: None,
            output: String::new(),
        });
        let frame = terminal::request(id, &terminal::open(id, cols.max(1), rows.max(1), shell));
        outgoing
            .send(OutgoingControlMessage {
                annotation_generation: None,
                sequence: 0,
                payload: frame,
                completion: None,
            })
            .map_err(|_| anyhow!("远程终端通道已关闭"))?;
        Ok(id)
    }

    /// Sends raw bytes (usually a line ending in `\r\n`) to the active shell.
    pub fn input(&self, data: &[u8]) -> Result<()> {
        let state = lock(&self.state);
        let Some(session) = &state.session else {
            return Err(anyhow!("远程终端尚未打开"));
        };
        let outgoing = state
            .outgoing
            .clone()
            .context("远程终端通道尚未就绪")?;
        for chunk in data.chunks(terminal::MAX_CHUNK) {
            let frame = terminal::push(&terminal::input(session.id, chunk));
            outgoing
                .send(OutgoingControlMessage {
                    annotation_generation: None,
                    sequence: 0,
                    payload: frame,
                    completion: None,
                })
                .map_err(|_| anyhow!("远程终端通道已关闭"))?;
        }
        Ok(())
    }

    pub fn input_line(&self, line: &str) -> Result<()> {
        let mut bytes = line.as_bytes().to_vec();
        // Interactive line editors (PSReadLine, bash/zsh) take a lone CR as
        // Enter; a following LF is read as a separate newline/continuation.
        bytes.push(b'\r');
        self.input(&bytes)
    }

    pub fn send_raw(&self, data: &[u8]) -> Result<()> {
        self.input(data)
    }

    pub fn resize(&self, cols: u32, rows: u32) -> Result<()> {
        let state = lock(&self.state);
        let Some(session) = &state.session else {
            return Ok(());
        };
        let Some(outgoing) = &state.outgoing else {
            return Ok(());
        };
        let frame = terminal::push(&terminal::resize(session.id, cols.max(1), rows.max(1)));
        let _ = outgoing.send(OutgoingControlMessage {
            annotation_generation: None,
            sequence: 0,
            payload: frame,
            completion: None,
        });
        Ok(())
    }

    pub fn close(&self) {
        let mut state = lock(&self.state);
        let Some(session) = state.session.take() else {
            return;
        };
        if let Some(outgoing) = &state.outgoing {
            let frame = terminal::push(&terminal::close(session.id));
            let _ = outgoing.send(OutgoingControlMessage {
                annotation_generation: None,
                sequence: 0,
                payload: frame,
                completion: None,
            });
        }
    }

    pub fn clear_error(&self) {
        if let Some(session) = &mut lock(&self.state).session {
            session.error = None;
        }
    }

    pub fn is_active(&self) -> bool {
        lock(&self.state)
            .session
            .as_ref()
            .is_some_and(|s| s.exited.is_none())
    }

    pub fn snapshot(&self) -> Snapshot {
        match &lock(&self.state).session {
            Some(session) => Snapshot {
                id: Some(session.id),
                opened: session.opened,
                exited: session.exited,
                error: session.error.clone(),
                output: session.output.clone(),
            },
            None => Snapshot::default(),
        }
    }

    /// Handles one TERMINAL frame; `false` for frames not owned here.
    pub fn receive(&self, bytes: &[u8]) -> Result<bool> {
        let Some(frame) = terminal::parse(bytes) else {
            return Ok(false);
        };
        let mut state = lock(&self.state);
        match frame {
            terminal::Frame::Push(message) => {
                let Some(session) = &mut state.session else {
                    return Ok(true);
                };
                match message.body {
                    Some(Body::Output(output)) if output.id == session.id => {
                        if session.output.len() < OUTPUT_LIMIT {
                            session
                                .output
                                .push_str(&String::from_utf8_lossy(&output.data));
                        }
                        if session.output.len() > OUTPUT_LIMIT {
                            let cut = session
                                .output
                                .len()
                                .saturating_sub(OUTPUT_LIMIT);
                            let mut boundary = cut;
                            while boundary < session.output.len()
                                && !session.output.is_char_boundary(boundary)
                            {
                                boundary += 1;
                            }
                            session.output.drain(..boundary);
                        }
                    }
                    Some(Body::Exited(exited)) if exited.id == session.id => {
                        session.exited = Some(exited.code);
                    }
                    _ => {}
                }
            }
            terminal::Frame::Response(request_id, message) => {
                if let Some(session) = &mut state.session
                    && request_id == session.id
                    && let Some(Body::Opened(opened)) = message.body
                    && opened.id == session.id
                {
                    session.opened = true;
                    session.error = None;
                }
            }
            terminal::Frame::Error(request_id, error) => {
                if let Some(session) = &mut state.session
                    && request_id == session.id
                {
                    let reason = if error.reason.trim().is_empty() {
                        error.code.clone()
                    } else {
                        format!("{} ({})", error.reason.trim(), error.code)
                    };
                    session.error = Some(reason);
                }
            }
            terminal::Frame::Request(_, _) => {}
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_tracks_open_output_and_exit() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let controller = Controller::default();
        controller.attach_sender(tx);
        let id = controller.open("", 80, 24).unwrap();
        assert!(rx.try_recv().is_ok());
        assert!(!controller.snapshot().opened);
        let opened = terminal::response(id, &terminal::opened(id));
        assert_eq!(controller.receive(&opened).unwrap(), true);
        assert!(controller.snapshot().opened);
        controller.input_line("echo hi").unwrap();
        let input = rx.try_recv().unwrap();
        assert_eq!(
            terminal::parse(&input.payload),
            Some(terminal::Frame::Push(terminal::input(id, b"echo hi\r")))
        );
        let output = terminal::push(&terminal::output(id, b"hi\r\n"));
        controller.receive(&output).unwrap();
        assert_eq!(controller.snapshot().output, "hi\r\n");
        let exit = terminal::push(&terminal::exited(id, 0));
        controller.receive(&exit).unwrap();
        assert_eq!(controller.snapshot().exited, Some(0));
    }
}
