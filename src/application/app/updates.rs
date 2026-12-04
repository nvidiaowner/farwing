//! Release checks for the personal Windows build.
use crate::i18n::t;
use anyhow::{Context, Result};
use semver::Version;
use serde::Deserialize;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
mod settings;

pub(super) const RELEASES_PAGE: &str = "https://github.com/nvidiaowner/farwing/releases";
const RELEASES_API: &str = "https://api.github.com/repos/nvidiaowner/farwing/releases";
const TAG_PREFIX: &str = "personal-v";
const RETRY_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) enum State {
    Checking,
    Current,
    Ahead,
    Available {
        version: String,
        url: String,
        notes: String,
        published: Option<String>,
        prerelease: bool,
    },
    NoRelease,
    Failed(String),
}

pub(super) struct UpdateCheck {
    pub state: State,
    pub dialog_open: bool,
    notified_version: Option<String>,
    pending: Option<Receiver<Result<State>>>,
    cancel: Option<oneshot::Sender<()>>,
    retry_at: Instant,
    settings: settings::Settings,
    pub settings_error: Option<String>,
}

impl UpdateCheck {
    pub fn start(ctx: &egui::Context) -> Self {
        let (settings, settings_error) = match settings::Settings::load() {
            Ok(settings) => (settings, None),
            Err(error) => (Default::default(), Some(format!("{error:#}"))),
        };
        let mut check = Self {
            state: State::Checking,
            dialog_open: false,
            notified_version: None,
            pending: None,
            cancel: None,
            retry_at: Instant::now(),
            settings,
            settings_error,
        };
        check.request(ctx);
        check
    }
    pub fn allow_prerelease(&self) -> bool {
        self.settings.allow_prerelease
    }
    pub fn set_allow_prerelease(&mut self, allow: bool, ctx: &egui::Context) -> Result<()> {
        if allow == self.allow_prerelease() {
            return Ok(());
        }
        let next = settings::Settings {
            allow_prerelease: allow,
        };
        if let Err(error) = next.save() {
            self.settings_error = Some(format!("{error:#}"));
            return Err(error);
        }
        self.change_channel(next);
        self.request(ctx);
        Ok(())
    }
    fn change_channel(&mut self, next: settings::Settings) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        // Drop the old mailbox before a replacement can publish its result.
        self.pending = None;
        self.settings = next;
        self.settings_error = None;
        self.dialog_open = false;
        self.notified_version = None;
        self.state = State::Checking;
        self.retry_at = Instant::now();
    }

    pub fn request(&mut self, ctx: &egui::Context) {
        if self.pending.is_some() || Instant::now() < self.retry_at {
            return;
        }
        self.retry_at = Instant::now() + RETRY_INTERVAL;
        let (tx, rx) = mpsc::channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let ctx = ctx.clone();
        let allow_prerelease = self.allow_prerelease();
        let worker = std::thread::Builder::new()
            .name("release-check".into())
            .spawn(move || {
                let result = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        let result = runtime.block_on(async {
                            tokio::select! {
                                biased;
                                _ = cancel_rx => None,
                                result = tokio::time::timeout(Duration::from_secs(25), latest(allow_prerelease)) =>
                                    Some(result.context(t().app.update_check_timeout).and_then(|r|r)),
                            }
                        });
                        runtime.shutdown_background();
                        result
                    }
                    Err(error) => Some(Err(error).context(t().app.cant_start_update_check)),
                };
                if let Some(result) = result {
                    let _ = tx.send(result);
                    ctx.request_repaint();
                }
            });
        match worker {
            Ok(_) => {
                self.pending = Some(rx);
                self.cancel = Some(cancel_tx);
                self.state = State::Checking;
            }
            Err(error) => {
                self.state =
                    State::Failed((t().app.cant_start_update_check_with)(&error.to_string()))
            }
        }
    }

    pub fn poll(&mut self) {
        let Some(rx) = &self.pending else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!(t().app.update_check_incomplete)),
        };
        self.pending = None;
        self.cancel = None;
        self.state = result.unwrap_or_else(|error| {
            tracing::warn!(error = %format!("{error:#}"), "release check failed");
            State::Failed(format!("{error:#}"))
        });
        if let State::Available { version, .. } = &self.state
            && self.notified_version.as_ref() != Some(version)
        {
            self.notified_version = Some(version.clone());
            self.dialog_open = true;
        }
    }

    pub fn retry_wait(&self) -> u64 {
        self.retry_at
            .saturating_duration_since(Instant::now())
            .as_secs_f64()
            .ceil() as u64
    }
}

impl Drop for UpdateCheck {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
    }
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    body: Option<String>,
    published_at: Option<String>,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    state: String,
}

async fn latest(allow_prerelease: bool) -> Result<State> {
    let releases = crate::transport::http_client()
        .https_only(true)
        .user_agent(concat!("Farwing-Personal/", env!("CARGO_PKG_VERSION")))
        .build()?
        .get(RELEASES_API)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2026-03-10")
        .query(&[("per_page", 100)])
        .send()
        .await
        .context("GitHub Releases")?
        .error_for_status()
        .context("GitHub Releases")?
        .json::<Vec<GitHubRelease>>()
        .await
        .context("GitHub Releases")?;
    release_state(releases, env!("CARGO_PKG_VERSION"), allow_prerelease)
}

fn release_state(
    releases: Vec<GitHubRelease>,
    current: &str,
    allow_prerelease: bool,
) -> Result<State> {
    let latest = releases
        .into_iter()
        .filter_map(|release| {
            let version = Version::parse(release.tag_name.strip_prefix(TAG_PREFIX)?).ok()?;
            let prerelease = release.prerelease || !version.pre.is_empty();
            if release.draft || (prerelease && !allow_prerelease) {
                return None;
            }
            let asset = format!("Farwing-v{version}-windows-{}.exe", std::env::consts::ARCH);
            release
                .assets
                .iter()
                .any(|file| file.name == asset && file.state == "uploaded")
                .then_some((version, release, asset, prerelease))
        })
        .max_by(|(a, ..), (b, ..)| a.cmp_precedence(b));
    let Some((version, release, asset, prerelease)) = latest else {
        return Ok(State::NoRelease);
    };
    let current = Version::parse(current).context(t().app.invalid_current_version)?;
    Ok(match version.cmp_precedence(&current) {
        std::cmp::Ordering::Equal => State::Current,
        std::cmp::Ordering::Less => State::Ahead,
        std::cmp::Ordering::Greater => State::Available {
            prerelease,
            version: version.to_string(),
            url: format!("{RELEASES_PAGE}/download/{}/{asset}", release.tag_name),
            notes: release.body.unwrap_or_default(),
            published: release
                .published_at
                .as_deref()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .map(|date| date.format("%Y-%m-%d").to_string()),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> GitHubRelease {
        GitHubRelease {
            tag_name: format!("{TAG_PREFIX}{version}"),
            draft: false,
            prerelease: false,
            published_at: Some("2026-12-04T12:00:00Z".into()),
            body: Some("Notes".into()),
            assets: vec![GitHubAsset {
                name: format!("Farwing-v{version}-windows-{}.exe", std::env::consts::ARCH),
                state: "uploaded".into(),
            }],
        }
    }

    #[test]
    fn compares_versions_and_respects_the_beta_toggle() {
        assert!(matches!(
            release_state(vec![release("1.0.0")], "1.0.0", false).unwrap(),
            State::Current
        ));
        assert!(matches!(
            release_state(vec![release("1.1.0-beta.1")], "1.0.0", false).unwrap(),
            State::NoRelease
        ));
        assert!(matches!(
            release_state(vec![release("1.1.0-beta.1"), release("1.0.0")], "1.0.0", true)
                .unwrap(),
            State::Available { prerelease: true, .. }
        ));
        assert!(matches!(
            release_state(vec![release("0.9.0")], "1.0.0", false).unwrap(),
            State::Ahead
        ));
    }

    #[test]
    fn offers_the_newest_published_personal_windows_asset() {
        let mut upstream = release("9.0.0");
        upstream.tag_name = "v9.0.0".into();
        let mut draft = release("4.0.0");
        draft.draft = true;
        let mut unfinished = release("3.0.0");
        unfinished.assets[0].state = "starter".into();
        let state = release_state(
            vec![release("1.1.0"), upstream, draft, unfinished, release("2.0.0")],
            "1.0.0",
            false,
        )
        .unwrap();
        let expected_url = format!(
            "{RELEASES_PAGE}/download/personal-v2.0.0/Farwing-v2.0.0-windows-{}.exe",
            std::env::consts::ARCH
        );
        assert!(matches!(
            state,
            State::Available { version, url, published, .. }
                if version == "2.0.0"
                    && url == expected_url
                    && published.as_deref() == Some("2026-12-04")
        ));
    }
}
