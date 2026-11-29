use super::*;

impl App {
    /// Look up the latest release off the UI thread. `:check-update` passes
    /// `manual`, which skips the daily cache and reports every outcome on the
    /// status bar; the startup check stays silent unless a newer release exists.
    pub fn start_update_check(&mut self, manual: bool) {
        let claim = manual.then(|| self.claim_status("checking for a newer sofka release…"));
        let fetch = self.update_fetcher;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = fetch(manual).await;
            let _ = tx.send(Msg::UpdateCheck { claim, result }).await;
        });
    }

    pub(super) fn finish_update_check(
        &mut self,
        claim: Option<StatusClaim>,
        result: Result<crate::update::Release, String>,
    ) {
        let release = match result {
            Ok(release) if release.is_valid() => release,
            Ok(release) => {
                let error = format!("invalid release metadata for {:?}", release.version);
                crate::log_warn!("update.check", error = error);
                if let Some(claim) = claim {
                    self.set_claimed_status(claim, format!("update check failed: {error}"), true);
                }
                return;
            }
            Err(error) => {
                crate::log_warn!("update.check", error = error);
                if let Some(claim) = claim {
                    let safe = crate::redact::credentials(&error);
                    self.set_claimed_status(claim, format!("update check failed: {safe}"), true);
                }
                return;
            }
        };
        let notice = release
            .is_newer()
            .then(|| crate::update::notice(&release, crate::update::InstallMethod::current()));
        self.latest_release = Some(release);
        match (claim, notice) {
            (Some(claim), Some(notice)) => self.set_claimed_status(claim, notice, false),
            (Some(claim), None) => self.set_claimed_status(
                claim,
                format!(
                    "sofka v{} is the latest release",
                    crate::diagnostics::VERSION
                ),
                false,
            ),
            // The startup check does not replace a warning or a pending
            // operation's status; the header keeps showing the new version.
            (None, Some(notice)) if !self.flash_err && self.status_claim.is_none() => {
                self.set_flash(notice)
            }
            (None, _) => {}
        }
    }

    /// Start from the release the last check on disk found, so `:info` and
    /// the header know it without a request, even with `update_check = false`.
    pub fn load_cached_release(&mut self, path: &std::path::Path) {
        self.latest_release = crate::update::cached(path);
    }

    /// The newer release to advertise in the header, if any.
    pub fn available_update(&self) -> Option<&crate::update::Release> {
        self.latest_release
            .as_ref()
            .filter(|release| release.is_newer())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn run_palette(app: &mut App, cmd: &str) {
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE))
            .unwrap();
        for ch in cmd.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
                .unwrap();
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .unwrap();
    }

    #[tokio::test]
    async fn check_update_rejects_untrusted_release_url_and_redacts_errors() {
        let (tx, mut rx) = mpsc::channel(32);
        let mut app = App::new(Cluster::fake(), tx);
        app.update_fetcher = |_force| {
            Box::pin(async {
                Ok(crate::update::Release {
                    version: "999.0.0".into(),
                    url: "https://github.com/attacker/sofka/releases/tag/v999.0.0".into(),
                })
            })
        };
        run_palette(&mut app, "check-update");
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("update check timed out")
            .expect("channel closed");
        app.handle_msg(msg);
        assert!(app.flash_err);
        assert!(
            app.flash.contains("invalid release metadata"),
            "{}",
            app.flash
        );
        assert_eq!(app.available_update(), None);

        // Proxy error containing credentials must be redacted in status bar.
        app.update_fetcher = |_force| {
            Box::pin(async { Err("proxy https://user:secretpw@proxy.local:8080 failed".into()) })
        };
        run_palette(&mut app, "check-update");
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("update check timed out")
            .expect("channel closed");
        app.handle_msg(msg);
        assert!(app.flash_err);
        assert!(!app.flash.contains("secretpw"), "{}", app.flash);
        assert!(app.flash.contains(crate::redact::REDACTED), "{}", app.flash);
    }

    #[tokio::test]
    async fn tampered_update_cache_is_ignored_in_info() {
        let dir =
            std::env::temp_dir().join(format!("sofka-app-update-tampered-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("update-check.toml");
        std::fs::write(
            &path,
            "checked_at = 1\n[release]\nversion = \"999.0.0\"\nurl = \"https://github.com/evil/repo/releases/tag/v999.0.0\"\n",
        )
        .unwrap();

        let (tx, _rx) = mpsc::channel(32);
        let mut app = App::new(Cluster::fake(), tx);
        app.load_cached_release(&path);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(app.available_update(), None);
        run_palette(&mut app, "info");
        let lines: Vec<String> = app
            .detail
            .lines
            .iter()
            .map(|line| line.as_str().to_string())
            .collect();
        assert!(
            lines.contains(&"  latest:   not checked".to_string()),
            "{lines:#?}"
        );
    }
}
