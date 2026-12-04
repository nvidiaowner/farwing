//! Get Windows consent without interrupting hosting. The elevated worker
//! receives the commit only after the original process drains the old image.
use super::{Kind, Operation};
use crate::i18n::t;
use crate::platform::windows::host_service::{
    pipe::{Handle, Pipe},
    process, vault,
};
use anyhow::{Context, Result, ensure};
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::Win32::{
    Foundation::{ERROR_CANCELLED, WAIT_TIMEOUT},
    System::Threading::*,
};

const HANDOFF_TIMEOUT: Duration = Duration::from_secs(10);
// The old GUI may take 45 seconds to close, and the host drains separately.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(120);

fn pipe_name(ticket: Uuid) -> String {
    crate::product::pipe_name(&format!("ApplyUpdate.{}", ticket.simple()))
}

pub(crate) enum Authorized {
    InProcess { owner: String },
    Worker { pipe: Pipe, process: Handle },
}

impl Authorized {
    pub(crate) fn acquire() -> Result<Self> {
        ensure!(
            crate::product::is_default_profile(),
            "非默认 profile 不能更新已安装的 Farwing",
        );
        let owner = vault::sid(std::process::id())?;
        check_owner(&owner)?;
        if super::elevated()? {
            return Ok(Self::InProcess { owner });
        }

        let ticket = Uuid::new_v4();
        // Do not grant access to other users. Administrators include the
        // account that may have supplied credentials to Windows consent.
        let sddl = format!("D:P(A;;GA;;;BA)(A;;GA;;;{owner})");
        let pipe = Pipe::listener_with(&pipe_name(ticket), &sddl, 1, true)?;
        let process = super::launch_elevated(&format!("apply-update {}", ticket.simple()))
            .map_err(|error| match error.downcast_ref::<windows::core::Error>() {
                Some(e) if e.code() == ERROR_CANCELLED.to_hresult() => {
                    anyhow::anyhow!(t().app.update_consent_cancelled)
                }
                _ => error,
            })?;
        let deadline = Instant::now() + HANDOFF_TIMEOUT;
        let waiting = || {
            Instant::now() < deadline && unsafe { WaitForSingleObject(process.0, 0) } == WAIT_TIMEOUT
        };
        pipe.accept(waiting)?;
        ensure!(
            pipe.peer_pid(true)? == unsafe { GetProcessId(process.0) },
            t().app.update_worker_mismatch,
        );
        pipe.receive_timeout::<()>(HANDOFF_TIMEOUT, waiting)?;
        Ok(Self::Worker { pipe, process })
    }

    pub(crate) fn install(self, resume: bool) -> Result<bool> {
        let reboot = match self {
            Self::InProcess { owner } => install_suite(&owner)?,
            Self::Worker { pipe, process } => {
                pipe.send(&(), || true)?;
                super::wait_elevated(process, Kind::Suite)?
            }
        };
        // Stay under the original Windows user for credentials and shortcuts.
        super::suite::finish_install(resume)?;
        Ok(reboot)
    }
}

fn check_owner(owner: &str) -> Result<()> {
    ensure!(
        vault::owner()?.as_deref().is_none_or(|installed| installed == owner),
        t().app.update_install_owner_only,
    );
    Ok(())
}

fn install_suite(owner: &str) -> Result<bool> {
    super::execute(
        Kind::Suite,
        Operation::Install,
        false,
        Some(owner),
        Default::default(),
    )
}

pub(crate) fn worker(ticket: Uuid) -> Result<bool> {
    ensure!(
        super::elevated()? && crate::product::is_default_profile(),
        t().app.update_worker_mismatch,
    );
    let pipe = Pipe::client(&pipe_name(ticket))?.context(t().app.update_worker_mismatch)?;
    let parent = pipe.peer_pid(false)?;
    ensure!(
        dunce::canonicalize(process::image(parent)?)?
            == dunce::canonicalize(std::env::current_exe()?)?
            && pipe.peer_session(false)? == process::session(std::process::id())?,
        t().app.update_worker_mismatch,
    );
    let owner = vault::sid(parent)?;
    check_owner(&owner)?;
    pipe.send(&(), || true)?;
    // If draining fails or the updater exits, no commit arrives and nothing
    // is installed. The original process owns rollback and local UI recovery.
    wait_for_commit(&pipe)?;
    install_suite(&owner)
}

fn wait_for_commit(pipe: &Pipe) -> Result<()> {
    pipe.receive_timeout(DRAIN_TIMEOUT, || true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_worker_needs_commit_after_ready() {
        let owner = vault::sid(std::process::id()).unwrap();
        for commit in [false, true] {
            let name = pipe_name(Uuid::new_v4());
            let listener =
                Pipe::listener_with(&name, &format!("D:P(A;;GA;;;{owner})"), 1, true).unwrap();
            let worker = std::thread::spawn(move || {
                let pipe = Pipe::client(&name).unwrap().unwrap();
                pipe.send(&(), || true).unwrap();
                wait_for_commit(&pipe).is_ok()
            });
            let deadline = Instant::now() + HANDOFF_TIMEOUT;
            listener.accept(|| Instant::now() < deadline).unwrap();
            listener.receive_timeout::<()>(HANDOFF_TIMEOUT, || true).unwrap();
            assert!(!worker.is_finished(), "ready is not permission to install");
            if commit {
                listener.send(&(), || true).unwrap();
                assert!(worker.join().unwrap());
            } else {
                drop(listener);
                assert!(!worker.join().unwrap());
            }
        }
    }
}
