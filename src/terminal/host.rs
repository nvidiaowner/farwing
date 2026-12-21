//! Host side of the remote terminal for one peer connection.
//!
//! Each `Open` request starts a real Windows pseudo console (ConPTY) running
//! PowerShell by default (or `cmd` when selected), with input/output pipes
//! bridged to the session channel. Access is checked against the session's
//! `control` grant on every request.
use crate::features::host::{Lease, lock};
use crate::protocol::peer::{self, FrameType};
use anyhow::{Result, anyhow};
use bytes::Bytes;
use farwing_net::channel::{Channel, WeakChannel};
use farwing_protocol::caps;
use farwing_protocol::peer::error_code;
use farwing_protocol::terminal::{self, Body, Frame};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Console::{
    ClosePseudoConsole, COORD, CreatePseudoConsole, HPCON, ResizePseudoConsole,
};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, STARTF_USESTDHANDLES,
};
use windows::core::{PCWSTR, PWSTR};

const SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Wrapper making raw Windows handles sendable to the worker task.
#[derive(Clone, Copy)]
struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}
#[derive(Clone, Copy)]
struct SendPcon(HPCON);
unsafe impl Send for SendPcon {}

struct LocalTerminal {
    input: SendHandle,
    pcon: SendPcon,
    process: SendHandle,
    output_closed: Arc<AtomicBool>,
    exited: bool,
    exited_at: Option<std::time::Instant>,
    exit_code: i32,
}

impl Drop for LocalTerminal {
    fn drop(&mut self) {
        unsafe {
            if !self.exited {
                let _ = TerminateProcess(self.process.0, 1);
            }
            // Closing the pseudo console closes conhost and its pipe ends.
            ClosePseudoConsole(self.pcon.0);
            let _ = CloseHandle(self.input.0);
            let _ = CloseHandle(self.process.0);
        }
    }
}

enum Event {
    Frame(Frame),
    Output { id: u32, data: Vec<u8> },
}

struct Shared {
    lease: Lease,
    connected: Arc<AtomicBool>,
    stop: CancellationToken,
    session: Mutex<WeakChannel>,
    events: mpsc::UnboundedSender<Event>,
}

#[derive(Clone)]
pub(crate) struct Host(Arc<Shared>);

impl Host {
    /// Starts serving terminal requests for one peer session until `stop`.
    pub(crate) fn start(
        lease: Lease,
        connected: Arc<AtomicBool>,
        stop: CancellationToken,
    ) -> Self {
        let (events, receiver) = mpsc::unbounded_channel();
        let host = Self(Arc::new(Shared {
            lease,
            connected,
            stop,
            session: Mutex::new(WeakChannel::default()),
            events,
        }));
        let worker = host.clone();
        tokio::spawn(async move {
            worker.run(receiver).await;
        });
        host
    }

    /// Binds the session channel used both for receiving and pushing frames.
    pub(crate) fn attach(&self, channel: &Channel) {
        if channel.label() == peer::channel::SESSION {
            *lock(&self.0.session) = channel.downgrade();
        }
    }

    /// Accepts a `TERMINAL` frame; `false` for other frames.
    pub(crate) fn receive(&self, bytes: &[u8]) -> Result<bool> {
        let Some(frame) = terminal::parse(bytes) else {
            return Ok(false);
        };
        self.0
            .events
            .send(Event::Frame(frame))
            .map_err(|_| anyhow!("terminal worker stopped"))?;
        Ok(true)
    }

    fn allowed(&self) -> bool {
        self.0.lease.granted(caps::CONTROL) && self.0.connected.load(Ordering::Acquire)
    }

    async fn send(&self, frame: Vec<u8>) -> Result<()> {
        let channel = lock(&self.0.session)
            .upgrade()
            .filter(Channel::is_open)
            .ok_or_else(|| anyhow!("terminal session channel closed"))?;
        tokio::time::timeout(
            SEND_TIMEOUT,
            crate::transport::outbox::send(&channel, Bytes::from(frame)),
        )
        .await
        .map_err(|_| anyhow!("terminal frame send timed out"))??;
        Ok(())
    }

    async fn refuse(&self, request_id: u32, code: &str, reason: &str) {
        let _ = self
            .send(peer::error_response(
                FrameType::Terminal,
                request_id,
                code,
                reason,
            ))
            .await;
    }

    async fn run(self, mut events: mpsc::UnboundedReceiver<Event>) {
        let mut terminals: HashMap<u32, LocalTerminal> = HashMap::new();
        let mut tick = tokio::time::interval(Duration::from_millis(120));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = self.0.stop.cancelled() => break,
                _ = tick.tick() => {
                    let mut finished = Vec::new();
                    for (&id, terminal) in &mut terminals {
                        if terminal.exited {
                            let flushed = terminal.output_closed.load(Ordering::Acquire);
                            let overdue = terminal
                                .exited_at
                                .is_some_and(|at| at.elapsed() > Duration::from_millis(150));
                            if flushed || overdue {
                                finished.push((id, terminal.exit_code));
                            }
                            continue;
                        }
                        let mut code = 0u32;
                        let exited = unsafe {
                            WaitForSingleObject(terminal.process.0, 0) == WAIT_OBJECT_0
                                && GetExitCodeProcess(terminal.process.0, &mut code).is_ok()
                        };
                        if exited {
                            terminal.exited = true;
                            terminal.exit_code = code as i32;
                            terminal.exited_at = Some(std::time::Instant::now());
                        }
                    }
                    for (id, code) in finished {
                        if let Some(terminal) = terminals.remove(&id) {
                            drop(terminal);
                        }
                        let frame = terminal::push(&terminal::exited(id, code));
                        if self.send(frame).await.is_err() {
                            break;
                        }
                    }
                }
                event = events.recv() => {
                    let Some(event) = event else { break };
                    match event {
                        Event::Output { id, data } => {
                            for chunk in data.chunks(terminal::MAX_CHUNK) {
                                let frame = terminal::push(&terminal::output(id, chunk));
                                if self.send(frame).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Event::Frame(frame) => match frame {
                            Frame::Request(request_id, message) => match message.body {
                                Some(Body::Open(open)) => {
                                    if !self.allowed() {
                                        self.refuse(request_id, error_code::FORBIDDEN, "control").await;
                                        continue;
                                    }
                                    if open.id == 0 {
                                        self.refuse(request_id, error_code::BAD_REQUEST, "id").await;
                                        continue;
                                    }
                                    if terminals.contains_key(&open.id) {
                                        self.refuse(request_id, error_code::BUSY, "open").await;
                                        continue;
                                    }
                                    let shell = open.shell.trim();
                                    match spawn_terminal(open.id, shell, open.cols, open.rows, &self.0.events) {
                                        Ok(local) => {
                                            terminals.insert(open.id, local);
                                            let frame = terminal::response(
                                                request_id,
                                                &terminal::opened(open.id),
                                            );
                                            if self.send(frame).await.is_err() {
                                                break;
                                            }
                                        }
                                        Err(error) => {
                                            tracing::warn!(%error, "failed to start remote terminal");
                                            let reason = if error.to_string().contains("shell") {
                                                "shell"
                                            } else {
                                                "spawn"
                                            };
                                            self.refuse(request_id, error_code::BAD_REQUEST, reason).await;
                                        }
                                    }
                                }
                                _ => {
                                    self.refuse(request_id, error_code::BAD_REQUEST, "terminal").await;
                                }
                            },
                            Frame::Push(message) => {
                                let Some(body) = message.body else { continue };
                                match body {
                                    Body::Input(input) => {
                                        if !self.allowed() {
                                            continue;
                                        }
                                        if let Some(terminal) = terminals.get(&input.id) {
                                            let mut written = 0u32;
                                            for chunk in input.data.chunks(4096) {
                                                if unsafe {
                                                    WriteFile(
                                                        terminal.input.0,
                                                        Some(chunk),
                                                        Some(&mut written),
                                                        None,
                                                    )
                                                }
                                                .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    Body::Resize(resize) => {
                                        if let Some(terminal) = terminals.get(&resize.id) {
                                            let cols = resize.cols.clamp(1, 500) as i16;
                                            let rows = resize.rows.clamp(1, 300) as i16;
                                            let _ = unsafe {
                                                ResizePseudoConsole(terminal.pcon.0, COORD { X: cols, Y: rows })
                                            };
                                        }
                                    }
                                    Body::Close(close) => {
                                        terminals.remove(&close.id);
                                    }
                                    _ => {}
                                }
                            }
                            Frame::Response(_, _) | Frame::Error(_, _) => {}
                        },
                    }
                }
            }
        }
        // Drop closes every pseudo console and terminates its shell.
        drop(terminals);
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn spawn_terminal(
    id: u32,
    shell: &str,
    cols: u32,
    rows: u32,
    events: &mpsc::UnboundedSender<Event>,
) -> Result<LocalTerminal> {
    let command_line = match shell.to_ascii_lowercase().as_str() {
        "" | "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" => {
            "powershell.exe -NoLogo -NoExit"
        }
        "cmd" | "cmd.exe" => "cmd.exe /Q /K chcp 65001>nul",
        _ => anyhow::bail!("unsupported shell"),
    };
    unsafe {
        // ConPTY input pipe: host writes -> pseudo console reads.
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let mut pty_in = HANDLE::default();
        let mut host_write = HANDLE::default();
        CreatePipe(&mut pty_in, &mut host_write, Some(&sa), 0)?;
        // ConPTY output pipe: pseudo console writes -> host reads.
        let mut host_read = HANDLE::default();
        let mut pty_out = HANDLE::default();
        if let Err(error) = CreatePipe(&mut host_read, &mut pty_out, Some(&sa), 0) {
            let _ = CloseHandle(pty_in);
            let _ = CloseHandle(host_write);
            return Err(error.into());
        }
        let cols = cols.clamp(1, 500) as i16;
        let rows = rows.clamp(1, 300) as i16;
        let pcon = match CreatePseudoConsole(COORD { X: cols, Y: rows }, pty_in, pty_out, 0) {
            Ok(pcon) => pcon,
            Err(error) => {
                let _ = CloseHandle(pty_in);
                let _ = CloseHandle(host_write);
                let _ = CloseHandle(host_read);
                let _ = CloseHandle(pty_out);
                return Err(error.into());
            }
        };
        let mut attr_size = 0usize;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut attr_size);
        let mut attr_buf = vec![0u64; attr_size.div_ceil(8).max(1)];
        let attr = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr() as *mut c_void);
        if let Err(error) = InitializeProcThreadAttributeList(Some(attr), 1, None, &mut attr_size) {
            let _ = CloseHandle(pty_in);
            let _ = CloseHandle(pty_out);
            ClosePseudoConsole(pcon);
            let _ = CloseHandle(host_write);
            let _ = CloseHandle(host_read);
            return Err(error.into());
        }
        let hpc_value = pcon.0 as *const c_void;
        if let Err(error) = UpdateProcThreadAttribute(
            attr,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(hpc_value),
            std::mem::size_of::<HPCON>(),
            None,
            None,
        ) {
            DeleteProcThreadAttributeList(attr);
            let _ = CloseHandle(pty_in);
            let _ = CloseHandle(pty_out);
            ClosePseudoConsole(pcon);
            let _ = CloseHandle(host_write);
            let _ = CloseHandle(host_read);
            return Err(error.into());
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        // Prevent the child from inheriting the host's redirected console or
        // file handles instead of attaching to the pseudoconsole.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        startup.lpAttributeList = attr;
        let mut process = PROCESS_INFORMATION::default();
        let mut line = wide(command_line);
        let created = CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            None,
            PCWSTR::null(),
            &startup.StartupInfo,
            &mut process,
        );
        DeleteProcThreadAttributeList(attr);
        if let Err(error) = created {
            let _ = CloseHandle(pty_in);
            let _ = CloseHandle(pty_out);
            ClosePseudoConsole(pcon);
            let _ = CloseHandle(host_write);
            let _ = CloseHandle(host_read);
            return Err(error.into());
        }
        let _ = CloseHandle(process.hThread);
        // The pseudo console keeps its own references to these pipe ends.
        let _ = CloseHandle(pty_in);
        let _ = CloseHandle(pty_out);

        // Read pseudo console output on a dedicated thread.
        let output = SendHandle(host_read);
        let events = events.clone();
        let output_closed = Arc::new(AtomicBool::new(false));
        let closed_flag = output_closed.clone();
        std::thread::Builder::new()
            .name("farwing-terminal-reader".into())
            .spawn(move || {
                let output = output;
                let mut buffer = [0u8; 8192];
                loop {
                    let mut read = 0u32;
                    let result =
                        ReadFile(output.0, Some(&mut buffer), Some(&mut read), None);
                    if result.is_err() || read == 0 {
                        break;
                    }
                    if events
                        .send(Event::Output {
                            id,
                            data: buffer[..read as usize].to_vec(),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                closed_flag.store(true, Ordering::Release);
                let _ = CloseHandle(output.0);
            })?;

        Ok(LocalTerminal {
            input: SendHandle(host_write),
            pcon: SendPcon(pcon),
            process: SendHandle(process.hProcess),
            output_closed,
            exited: false,
            exited_at: None,
            exit_code: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conpty_spawns_shell_and_streams_io() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let terminal = spawn_terminal(1, "", 100, 30, &tx).expect("spawn ConPTY shell");
        let chain = |rx: &mut mpsc::UnboundedReceiver<Event>, output: &mut String, needle: &str, wait: Duration| {
            let deadline = std::time::Instant::now() + wait;
            while std::time::Instant::now() < deadline {
                if let Ok(Event::Output { id: 1, data }) = rx.try_recv() {
                    output.push_str(&String::from_utf8_lossy(&data));
                    if output.contains(needle) {
                        return true;
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
            false
        };
        let mut output = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while output.is_empty() && std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(Event::Output { id: 1, data }) => {
                    output.push_str(&String::from_utf8_lossy(&data));
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(30)),
            }
        }
        assert!(!output.is_empty(), "ConPTY produced no initial output");
        let input = b"Write-Output ('FARWING_' + 'CONPTY_OK')\r";
        let mut written = 0u32;
        unsafe {
            WriteFile(terminal.input.0, Some(input), Some(&mut written), None)
                .expect("write terminal input");
            ResizePseudoConsole(terminal.pcon.0, COORD { X: 120, Y: 40 })
                .expect("resize pseudo console");
        }
        assert_eq!(written as usize, input.len());
        let ok = chain(&mut rx, &mut output, "FARWING_CONPTY_OK", Duration::from_secs(12));
        assert!(ok, "ConPTY output missing computed marker: {output:?}");
        drop(terminal);
    }

    #[test]
    fn conpty_reports_shell_exit() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let terminal = spawn_terminal(1, "cmd", 80, 24, &tx).expect("spawn cmd shell");
        let input = b"exit 7\r";
        let mut written = 0u32;
        unsafe {
            WriteFile(terminal.input.0, Some(input), Some(&mut written), None)
                .expect("write exit command");
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut code = 0u32;
        let mut exited = false;
        while std::time::Instant::now() < deadline {
            unsafe {
                if WaitForSingleObject(terminal.process.0, 0) == WAIT_OBJECT_0
                    && GetExitCodeProcess(terminal.process.0, &mut code).is_ok()
                {
                    exited = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(exited, "cmd did not exit");
        assert_eq!(code, 7);
        drop(terminal);
    }
}
