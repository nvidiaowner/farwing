//! Remote terminal (`TERMINAL` frames on the session channel).
//!
//! One controller opens a shell with a request (`Open`), the host confirms
//! (`Opened`), then both sides exchange pushes: `Input`/`Resize`/`Close`
//! controller → host, `Output`/`Exited` host → controller. Input and output
//! bytes are UTF-8 text; the host decides the default shell where empty.

use prost::Message;

use crate::peer::{self, FrameType, PeerError, flags};

/// Largest fragment of terminal data carried by one frame. Larger writes are
/// split by the sender.
pub const MAX_CHUNK: usize = 16 * 1024;
/// Largest accepted decoded message (open metadata or one output chunk).
pub const MAX_FRAME: usize = 64 * 1024;

#[derive(Clone, PartialEq, Message)]
pub struct TerminalMessage {
    #[prost(oneof = "Body", tags = "1, 2, 3, 4, 5, 6, 7")]
    pub body: Option<Body>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Body {
    #[prost(message, tag = "1")]
    Open(Open),
    #[prost(message, tag = "2")]
    Opened(Opened),
    #[prost(message, tag = "3")]
    Input(Input),
    #[prost(message, tag = "4")]
    Output(Output),
    #[prost(message, tag = "5")]
    Resize(Resize),
    #[prost(message, tag = "6")]
    Close(Close),
    #[prost(message, tag = "7")]
    Exited(Exited),
}

#[derive(Clone, PartialEq, Message)]
pub struct Open {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(uint32, tag = "2")]
    pub cols: u32,
    #[prost(uint32, tag = "3")]
    pub rows: u32,
    /// Empty lets the host choose its default shell.
    #[prost(string, tag = "4")]
    pub shell: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Opened {
    #[prost(uint32, tag = "1")]
    pub id: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Input {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Output {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(bytes = "vec", tag = "2")]
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Resize {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(uint32, tag = "2")]
    pub cols: u32,
    #[prost(uint32, tag = "3")]
    pub rows: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Close {
    #[prost(uint32, tag = "1")]
    pub id: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Exited {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(int32, tag = "2")]
    pub code: i32,
}

/// A classified `TERMINAL` frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Push(TerminalMessage),
    Request(u32, TerminalMessage),
    Response(u32, TerminalMessage),
    Error(u32, PeerError),
}

pub fn push(message: &TerminalMessage) -> Vec<u8> {
    peer::encode(FrameType::Terminal, 0, 0, &message.encode_to_vec())
}

pub fn request(request_id: u32, message: &TerminalMessage) -> Vec<u8> {
    peer::encode(FrameType::Terminal, 0, request_id, &message.encode_to_vec())
}

pub fn response(request_id: u32, message: &TerminalMessage) -> Vec<u8> {
    peer::encode(
        FrameType::Terminal,
        flags::RESPONSE,
        request_id,
        &message.encode_to_vec(),
    )
}

pub fn error(request_id: u32, code: &str, reason: &str) -> Vec<u8> {
    let error = PeerError {
        code: code.to_owned(),
        reason: reason.to_owned(),
    };
    peer::encode(
        FrameType::Terminal,
        flags::RESPONSE | flags::ERROR,
        request_id,
        &error.encode_to_vec(),
    )
}

/// Classifies one frame, or `None` when it is not a valid `TERMINAL` frame.
pub fn parse(bytes: &[u8]) -> Option<Frame> {
    if bytes.len() > MAX_FRAME {
        return None;
    }
    let (header, body) = peer::decode(bytes).ok()?;
    if header.frame_type() != Some(FrameType::Terminal) {
        return None;
    }
    if header.is_error() {
        return Some(Frame::Error(
            header.request_id,
            PeerError::decode(body).ok()?,
        ));
    }
    let message = TerminalMessage::decode(body).ok()?;
    if header.is_response() {
        Some(Frame::Response(header.request_id, message))
    } else if header.request_id == 0 {
        Some(Frame::Push(message))
    } else {
        Some(Frame::Request(header.request_id, message))
    }
}

pub fn open(id: u32, cols: u32, rows: u32, shell: &str) -> TerminalMessage {
    TerminalMessage {
        body: Some(Body::Open(Open {
            id,
            cols,
            rows,
            shell: shell.to_owned(),
        })),
    }
}

pub fn input(id: u32, data: &[u8]) -> TerminalMessage {
    TerminalMessage {
        body: Some(Body::Input(Input {
            id,
            data: data.to_vec(),
        })),
    }
}

pub fn output(id: u32, data: &[u8]) -> TerminalMessage {
    TerminalMessage {
        body: Some(Body::Output(Output {
            id,
            data: data.to_vec(),
        })),
    }
}

pub fn resize(id: u32, cols: u32, rows: u32) -> TerminalMessage {
    TerminalMessage {
        body: Some(Body::Resize(Resize { id, cols, rows })),
    }
}

pub fn close(id: u32) -> TerminalMessage {
    TerminalMessage {
        body: Some(Body::Close(Close { id })),
    }
}

pub fn opened(id: u32) -> TerminalMessage {
    TerminalMessage {
        body: Some(Body::Opened(Opened { id })),
    }
}

pub fn exited(id: u32, code: i32) -> TerminalMessage {
    TerminalMessage {
        body: Some(Body::Exited(Exited { id, code })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_frames_round_trip() {
        let msg = open(3, 120, 30, "cmd");
        let bytes = request(7, &msg);
        assert_eq!(parse(&bytes), Some(Frame::Request(7, msg)));
        let bytes = response(7, &opened(3));
        assert_eq!(
            parse(&bytes),
            Some(Frame::Response(7, opened(3)))
        );
        let bytes = push(&output(3, b"hello\r\n"));
        assert_eq!(parse(&bytes), Some(Frame::Push(output(3, b"hello\r\n"))));
        let bytes = push(&input(3, b"dir\r\n"));
        assert_eq!(parse(&bytes), Some(Frame::Push(input(3, b"dir\r\n"))));
        let bytes = error(7, "forbidden", "no");
        assert!(matches!(parse(&bytes), Some(Frame::Error(7, _))));
        assert!(parse(&peer::encode(FrameType::Audio, 0, 0, &[])).is_none());
    }

    #[test]
    fn terminal_rejects_oversized_frames() {
        let big = vec![0u8; MAX_FRAME + 1];
        assert!(parse(&big).is_none());
    }
}
