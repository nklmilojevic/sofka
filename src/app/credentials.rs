use std::time::{Duration, Instant};

use super::{App, ConfirmAction, Mode, Msg, WatchFailure};
use crate::k8s::ExecClient;

use k8s_openapi::jiff::{SignedDuration, Timestamp};

const RENEW_BEFORE: SignedDuration = SignedDuration::from_secs(60);
const RETRY_AFTER: Duration = Duration::from_secs(30);
const RENEW_TIMEOUT: Duration = Duration::from_secs(30);
const EXPIRED: &str =
    "The client certificate has expired. Log in with your credential provider, then retry.";

impl App {
    pub fn renew_credentials(&mut self) {
        self.renew_credentials_with(Timestamp::now(), Instant::now());
    }

    #[cfg(test)]
    pub(super) fn renew_credentials_at(&mut self, now: Timestamp) {
        self.renew_credentials_with(now, Instant::now());
    }

    pub(super) fn renew_credentials_with(&mut self, now: Timestamp, mono: Instant) {
        self.renew_credentials_with_timeout(now, mono, RENEW_TIMEOUT);
    }

    pub(super) fn renew_credentials_with_timeout(
        &mut self,
        now: Timestamp,
        mono: Instant,
        timeout: Duration,
    ) {
        self.restart_pending_watch();
        if self.credential_attempt.is_some()
            || self.context_switch_target.is_some()
            || !self.cluster.connected
            || self.credential_retry_at.is_some_and(|at| mono < at)
        {
            return;
        }
        let expiring = self
            .cluster
            .credential_expiry()
            .is_some_and(|expiry| now.duration_until(expiry) <= RENEW_BEFORE);
        if !expiring && !self.credential_rejected {
            return;
        }
        let Some(renew) = self.cluster.credential_renewal() else {
            return;
        };
        self.credential_attempt_for_expiry = expiring;
        self.credential_attempts += 1;
        let attempt = self.credential_attempts;
        self.credential_attempt = Some(attempt);
        self.credential_retry_at = Some(mono + RETRY_AFTER);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = match tokio::time::timeout(timeout, renew).await {
                Ok(Ok(client)) => Ok(Box::new(client)),
                Ok(Err(error)) => Err(format!("{error:#}")),
                Err(_) => Err(format!(
                    "credential renewal timed out after {}s",
                    timeout.as_secs()
                )),
            };
            let _ = tx.send(Msg::CredentialsRenewed { attempt, result }).await;
        });
    }

    pub(super) fn apply_renewed_credentials(
        &mut self,
        attempt: u64,
        result: Result<Box<ExecClient>, String>,
    ) {
        self.apply_renewed_credentials_at(attempt, result, Timestamp::now(), Instant::now());
    }

    pub(super) fn apply_renewed_credentials_at(
        &mut self,
        attempt: u64,
        result: Result<Box<ExecClient>, String>,
        now: Timestamp,
        mono: Instant,
    ) {
        if self.credential_attempt != Some(attempt) {
            return;
        }
        self.credential_attempt = None;
        let context = self.cluster.context.clone();
        let renewed = match result {
            Ok(renewed) => renewed,
            Err(error) => {
                crate::log_warn!(
                    "cluster.credentials.failed",
                    context = context,
                    error = error
                );
                self.flash_warn(&format!("credential renewal failed: {error}"));
                self.credential_error = Some(error);
                self.credential_retry_at = Some(mono + RETRY_AFTER);
                return;
            }
        };
        let expires = *renewed.client.valid_until();
        if expires.is_some_and(|expires| expires <= now) {
            crate::log_warn!(
                "cluster.credentials.expired",
                context = context,
                expires = expires.map(|t| t.to_string()).unwrap_or_default()
            );
            self.credential_error
                .get_or_insert_with(|| EXPIRED.to_string());
            self.credential_retry_at = Some(mono + RETRY_AFTER);
            return;
        }
        if self.cluster.has_certificate_of(&renewed) {
            self.credential_retry_at = Some(mono + RETRY_AFTER);
            return;
        }
        crate::log_info!(
            "cluster.credentials.renewed",
            context = context,
            expires = expires.map(|t| t.to_string()).unwrap_or_default()
        );
        self.cluster.install_exec_client(*renewed);
        self.pf_client.send_replace(self.cluster.client.clone());
        self.resume_port_forwards();
        self.credential_rejected = false;
        self.credential_error = None;
        let still_expiring =
            expires.is_some_and(|expiry| now.duration_until(expiry) <= RENEW_BEFORE);
        self.credential_retry_at = still_expiring.then_some(mono + RETRY_AFTER);
        self.resume_pending = Some("renewed cluster credentials");
        self.restart_pending_watch();
    }

    pub(super) fn note_watch_failure(&mut self, failure: WatchFailure) {
        if failure == WatchFailure::CredentialsRefused && self.cluster.renews_credentials() {
            self.credential_rejected = true;
        }
    }

    pub(super) fn note_watch_recovered(&mut self) {
        self.credential_rejected = false;
        self.credential_error = None;
        if !self.credential_attempt_for_expiry {
            self.credential_attempt = None;
        }
    }

    pub(super) fn credential_error_for(
        &self,
        error: &str,
        failure: WatchFailure,
    ) -> Option<String> {
        let expired = self
            .cluster
            .credential_expiry()
            .is_some_and(|expiry| Timestamp::now() >= expiry);
        let explains = match failure {
            WatchFailure::CredentialsRefused => true,
            WatchFailure::NoResponse => expired,
            WatchFailure::Response | WatchFailure::NeedsInput => false,
        };
        if !explains {
            return None;
        }
        let hint = self.credential_error.as_ref()?;
        Some(format!("{error}; credential renewal failed: {hint}"))
    }

    pub(super) fn offer_authentication(&mut self, context: String, switch: bool) -> bool {
        if self.auth_offered == Some(self.generation)
            || !matches!(self.mode, Mode::Table | Mode::Contexts)
            || self.ctx_filtering
        {
            return false;
        }
        self.auth_offered = Some(self.generation);
        self.confirm_label = format!(
            "'{context}' needs terminal input to authenticate, such as an MFA code. Run its auth plugin now?"
        );
        self.arm_confirm(ConfirmAction::Authenticate { context, switch });
        self.confirm_return = self.mode;
        self.mode = Mode::Confirm;
        true
    }

    pub fn authenticated(&mut self, context: String, switch: bool, result: Result<(), String>) {
        if let Err(error) = result {
            crate::log_warn!(
                "cluster.credentials.authenticate_failed",
                context = context,
                error = error
            );
            self.abandon_switch_destination();
            self.flash_warn(&format!("authentication failed: {error}"));
            if !self.cluster.connected {
                self.open_contexts();
            }
            return;
        }
        crate::log_info!("cluster.credentials.authenticated", context = context);
        if !switch && self.cluster.connected && context == self.cluster.context {
            if self.cluster.renews_credentials() {
                self.credential_rejected = true;
            }
            self.set_flash("authenticated");
            self.resume_pending = Some("authenticated");
            self.restart_pending_watch();
            return;
        }
        let pending = self.pending_switch.take();
        self.switch_context_inner(context, true);
        self.pending_switch = pending;
    }

    pub(super) fn reset_credential_renewal(&mut self) {
        self.credential_rejected = false;
        self.credential_attempt = None;
        self.credential_retry_at = None;
        self.credential_error = None;
    }
}
