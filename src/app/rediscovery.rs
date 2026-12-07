use super::*;

pub(super) const REDISCOVERY_THROTTLE: Duration = Duration::from_secs(5);
const REDISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) enum Retry {
    Kind { input: String, ns: Option<String> },
    Query(crate::filter::ResourceQuery),
}

impl Retry {
    fn resource(&self) -> &str {
        match self {
            Retry::Kind { input, .. } => input.trim(),
            Retry::Query(query) => &query.resource,
        }
    }
}

impl App {
    pub(super) fn rediscover_on_miss(&mut self, retry: Retry) -> bool {
        if !self.cluster.connected
            || self.context_switch_target.is_some()
            || self
                .last_rediscovery
                .is_some_and(|at| at.elapsed() < REDISCOVERY_THROTTLE)
        {
            return false;
        }
        let resource = retry.resource().to_string();
        self.last_rediscovery = Some(std::time::Instant::now());
        self.rediscovery_request += 1;
        self.pending_rediscovery = Some((self.generation, retry));
        self.set_flash(format!("looking up '{resource}' in API discovery…"));
        crate::log_info!(
            "cluster.rediscover",
            context = self.cluster.context,
            resource = resource
        );
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let epoch = self.context_epoch;
        let request = self.rediscovery_request;
        tokio::spawn(async move {
            let result =
                match tokio::time::timeout(REDISCOVERY_TIMEOUT, crate::k8s::rediscover(&client))
                    .await
                {
                    Ok(Ok(discovery)) => Ok(Box::new(discovery)),
                    Ok(Err(e)) => Err(format!("{e:#}")),
                    Err(_) => Err(format!(
                        "API discovery timed out after {}s",
                        REDISCOVERY_TIMEOUT.as_secs()
                    )),
                };
            let _ = tx
                .send(Msg::Rediscovered {
                    epoch,
                    request,
                    result,
                })
                .await;
        });
        true
    }

    pub(super) fn apply_rediscovery(&mut self, result: Result<Box<crate::k8s::Discovery>, String>) {
        let pending = self.pending_rediscovery.take();
        let mut rediscovery_err = None;
        match result {
            Ok(discovery) => {
                self.cluster.apply_discovery(*discovery);
                self.cluster.add_aliases(&self.user_aliases);
                crate::log_info!(
                    "cluster.rediscovered",
                    context = self.cluster.context,
                    kinds = self.cluster.catalog.len()
                );
                self.rbac_allowed = None;
                self.refresh_rbac();
                if self.mode == Mode::Command {
                    self.update_suggestions();
                }
            }
            Err(e) => {
                crate::log_error!(
                    "cluster.rediscover.failed",
                    context = self.cluster.context,
                    error = e
                );
                rediscovery_err = Some(e);
            }
        }
        self.last_rediscovery = Some(std::time::Instant::now());
        let Some((generation, retry)) = pending else {
            return;
        };
        if generation != self.generation || self.mode != Mode::Table {
            return;
        }
        let resource = retry.resource().to_string();
        match retry {
            Retry::Kind { input, ns } => self.switch_kind_ns(&input, ns.as_deref()),
            Retry::Query(query) => self.apply_resource_query(query),
        }
        if let Some(error) = rediscovery_err {
            if self.flash.is_empty() {
                self.flash_warn(&format!("API discovery failed: {error}"));
            } else {
                self.flash_warn(&format!("{}; API discovery failed: {error}", self.flash));
            }
        } else if self.cluster.resolve(&resource).is_none()
            && let Some(warning) = self.discovery_warning()
        {
            self.flash_warn(&format!("{}; {warning}", self.flash));
        }
    }
}
