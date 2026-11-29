use super::*;

use crate::gitops::{self, FluxRef, Node};

/// Flux kinds resolved up front so the off-thread gather can map a
/// `sourceRef.kind` / `dependsOn` to an API resource without the cluster
/// registry (which isn't available in the spawned task).
type FluxKinds = HashMap<String, (ApiResource, bool, String)>;

impl App {
    /// Open the GitOps view for the selection: its Flux owner, source, the
    /// dependsOn chain, and reconciliation state. Gathered off-thread; the
    /// findings arrive as [`Msg::Gitops`].
    pub(super) fn open_gitops(&mut self) {
        if self.kind.is_none() {
            self.flash_warn("select a resource first");
            return;
        }
        if matches!(self.kind_plural.as_str(), "helm" | "helmhistory") {
            self.flash_warn("GitOps view is not available for Helm releases");
            return;
        }
        let Some(obj) = self.selected() else {
            self.flash_warn("no selection for GitOps view");
            return;
        };
        self.set_return_mode();
        let name = obj.metadata.name.clone().unwrap_or_default();
        self.gitops_title = format!("{name} — GitOps");
        self.gitops_items.clear();
        self.gitops_state.select(None);
        self.cancel_explain_request();
        self.gitops_source = Some(obj);
        self.gitops_source_kind = self.kind.clone();
        self.mode = Mode::Gitops;
        self.spawn_gitops();
    }

    /// `r` in the GitOps view — re-gather for the same object.
    pub(super) fn refresh_gitops(&mut self) {
        if self.gitops_source.is_some() {
            self.spawn_gitops();
        }
    }

    fn spawn_gitops(&mut self) {
        let Some(obj) = self.gitops_source.clone() else {
            return;
        };
        let Some(kind) = self
            .gitops_source_kind
            .clone()
            .or_else(|| self.kind.clone())
        else {
            return;
        };
        let plural = kind.ar.plural.to_lowercase();
        let is_resourceset = plural == "resourcesets" && kind.ar.group == FLUX_OPERATOR_GROUP;
        let is_terraform = gitops::is_terraform(&kind.ar.group, &kind.ar.plural);
        let group = kind.ar.group.clone();
        let name = obj.metadata.name.clone().unwrap_or_default();
        let ns = obj.metadata.namespace.clone().unwrap_or_default();
        let subject = format!("{}/{name}", kind.ar.kind);
        let title = self.gitops_title.clone();

        let flux = self.flux_kind_map();
        let inventory_kinds: HashMap<_, _> = self
            .cluster
            .kind_plurals()
            .into_iter()
            .filter_map(|((kind, group), plural)| {
                let key = if group.is_empty() {
                    plural
                } else {
                    format!("{plural}.{group}")
                };
                let target = self.cluster.resolve(&key)?;
                (target.ar.group.eq_ignore_ascii_case(&group)
                    && target.ar.kind.eq_ignore_ascii_case(&kind))
                .then_some(((kind, group), (key, target.namespaced)))
            })
            .collect();
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let claim = self.claim_status(format!("GitOps: {}…", subject));

        self.gitops_claim = Some(claim);
        self.gitops_request = self.gitops_request.wrapping_add(1);
        let request = self.gitops_request;
        tokio::spawn(async move {
            let gathered: Result<_, String> = async {
                let obj = report_source(&client, &kind.ar, kind.namespaced, &obj).await?;
                // Use the label reference first. Flux resources can have an owner too.
                let selection_ref = FluxRef {
                    kind: kind.ar.kind.clone(),
                    name,
                    namespace: ns,
                };
                let owner_ref = gitops::owner_ref(&obj).or_else(|| {
                    gitops::is_owner_plural(&group, &plural).then(|| selection_ref.clone())
                });
                let self_is_owner = owner_ref.as_ref() == Some(&selection_ref);
                // A Terraform reconciles from its own source and dependencies
                // even when a Kustomization applied it.
                let reconciler = (is_terraform && !self_is_owner).then(|| Node {
                    reference: selection_ref.clone(),
                    plural: plural.clone(),
                    obj: Some(obj.clone()),
                });

                let mut warn = None;
                // Owner: the selection itself, or fetched from its label
                // reference. Its API resource also resolves its dependencies,
                // which are objects of the same kind.
                let owner_kind = owner_ref.as_ref().and_then(|r| {
                    if self_is_owner {
                        Some((kind.ar.clone(), kind.namespaced, plural.clone()))
                    } else {
                        flux.get(&r.kind.to_lowercase()).cloned()
                    }
                });
                let owner = match owner_ref {
                    None => None,
                    Some(r) => {
                        let (plural, obj) = match &owner_kind {
                            Some((_, _, plural)) if self_is_owner => {
                                (plural.clone(), Some(obj.clone()))
                            }
                            Some(resolved) => {
                                fetch_resolved(&client, resolved, &r, &mut warn).await
                            }
                            None => (String::new(), None),
                        };
                        Some(Node {
                            reference: r,
                            plural,
                            obj,
                        })
                    }
                };

                // Source + dependencies, read from the reconciling object.
                let mut source = None;
                let mut deps = Vec::new();
                if let Some(owner_obj) = reconciler
                    .as_ref()
                    .or(owner.as_ref())
                    .and_then(|n| n.obj.as_ref())
                {
                    if let Some(sr) = gitops::source_ref(owner_obj) {
                        let (plural, obj) = fetch_flux(&client, &flux, &sr, &mut warn).await;
                        source = Some(Node {
                            reference: sr,
                            plural,
                            obj,
                        });
                    }
                    // Dependencies share the kind of the object declaring them.
                    let deps_kind = if reconciler.is_some() {
                        let qualified = format!("{}.{}", kind.ar.plural, kind.ar.group);
                        Some((kind.ar.clone(), kind.namespaced, qualified))
                    } else {
                        owner_kind
                    };
                    if let Some(resolved) = &deps_kind {
                        for dr in gitops::depends_on(owner_obj) {
                            let (plural, obj) =
                                fetch_resolved(&client, resolved, &dr, &mut warn).await;
                            deps.push(Node {
                                reference: dr,
                                plural,
                                obj,
                            });
                        }
                    }
                }

                let ev = gitops::Evidence {
                    subject,
                    self_is_owner,
                    owner,
                    source,
                    deps,
                    reconciler,
                };
                // The providers of the selected ResourceSet, or of the
                // ResourceSet that applied the selection.
                let providers = if is_resourceset {
                    Some(&obj)
                } else {
                    ev.owner
                        .as_ref()
                        .filter(|o| o.reference.kind == "ResourceSet")
                        .and_then(|o| o.obj.as_ref())
                }
                .map(gitops::input_provider_findings)
                .unwrap_or_default();
                let mut findings = gitops::describe(&ev);
                findings.extend(providers);
                if !is_terraform {
                    findings.extend(gitops::inventory_findings(&obj, &inventory_kinds));
                }
                prepend_warn_finding(&mut findings, warn);
                Ok((obj, findings))
            }
            .await;
            let (source, findings) = report_result(gathered);
            let _ = tx
                .send(Msg::Gitops {
                    generation: genr,
                    request,
                    claim,
                    title,
                    source,
                    findings,
                })
                .await;
        });
    }

    /// Resolve the Flux kinds the chain can reference (owner, sources,
    /// dependencies) into API resources, keyed by both lowercased kind and
    /// plural so a `sourceRef.kind` or plural both look up.
    fn flux_kind_map(&self) -> FluxKinds {
        let mut m = FluxKinds::new();
        for k in [
            "kustomizations",
            "helmreleases",
            "gitrepositories",
            "ocirepositories",
            "buckets",
            "helmrepositories",
            "helmcharts",
        ] {
            if let Some(kind) = self.cluster.resolve(k) {
                let plural = kind.ar.plural.to_lowercase();
                let entry = (kind.ar.clone(), kind.namespaced, plural.clone());
                m.insert(kind.ar.kind.to_lowercase(), entry.clone());
                m.insert(plural, entry);
            }
        }
        // flux-operator and tofu-controller plurals are generic enough that
        // another group may hold the bare key, so resolve them in their group
        // and jump by the group-qualified plural.
        for (k, group) in [
            ("ResourceSet", FLUX_OPERATOR_GROUP),
            ("FluxInstance", FLUX_OPERATOR_GROUP),
            ("Terraform", TOFU_CONTROLLER_GROUP),
        ] {
            if let Some(kind) = self.cluster.resolve_in_group(k, group) {
                let plural = format!("{}.{}", kind.ar.plural.to_lowercase(), kind.ar.group);
                m.insert(
                    kind.ar.kind.to_lowercase(),
                    (kind.ar.clone(), kind.namespaced, plural),
                );
            }
        }
        m
    }

    pub(super) fn cancel_gitops_request(&mut self) {
        self.gitops_request = self.gitops_request.wrapping_add(1);
        if let Some(claim) = self.gitops_claim.take() {
            self.clear_claimed_status(claim);
        }
    }

    pub(super) fn key_gitops(&mut self, key: KeyInput) {
        let len = self.gitops_items.len();
        match (key.action, key.code) {
            (Some(Action::Back), _) | (Some(Action::Close), _) => {
                self.mode = self.return_mode;
                if self.return_mode == Mode::Table {
                    self.restore_selection();
                }
            }
            (Some(Action::Down), _) => findings_step(
                &mut self.gitops_state,
                &self.gitops_items,
                &mut self.findings_scroll,
                true,
            ),
            (Some(Action::Up), _) => findings_step(
                &mut self.gitops_state,
                &self.gitops_items,
                &mut self.findings_scroll,
                false,
            ),
            (Some(Action::First), _) if len > 0 => self.gitops_state.select(Some(0)),
            (Some(Action::Last), _) if len > 0 => self.gitops_state.select(Some(len - 1)),
            (Some(Action::Refresh), _) => self.refresh_gitops(),
            (Some(Action::Wrap), _) => self.toggle_findings_wrap(),
            // Jump to the resource behind the selected chain node.
            (Some(Action::Accept), _) => {
                let target = self
                    .gitops_state
                    .selected()
                    .and_then(|i| self.gitops_items.get(i))
                    .and_then(|f| f.target.clone());
                match target {
                    Some(t) => self.navigate_to_target(&t),
                    None => self.flash_warn("no resource to jump to on this line"),
                }
            }
            _ => {}
        }
        if self.mode != Mode::Gitops {
            self.cancel_gitops_request();
        }
    }
}

/// Fetch one Flux object by reference, returning its resolved plural (empty if
/// the kind is unknown to the cluster) and the object (`None` if not found).
/// A read *failure* (a 403, a timeout) is recorded in `warn` — folding it into
/// `None` would make the chain view assert the object doesn't exist.
async fn fetch_flux(
    client: &Client,
    flux: &FluxKinds,
    r: &FluxRef,
    warn: &mut Option<String>,
) -> (String, Option<DynamicObject>) {
    let Some(resolved) = flux.get(&r.kind.to_lowercase()) else {
        return (String::new(), None);
    };
    fetch_resolved(client, resolved, r, warn).await
}

/// Fetch one Flux object by reference through an already resolved API
/// resource, as [`fetch_flux`] does.
async fn fetch_resolved(
    client: &Client,
    (ar, namespaced, plural): &(ApiResource, bool, String),
    r: &FluxRef,
    warn: &mut Option<String>,
) -> (String, Option<DynamicObject>) {
    let api = crate::k8s::dynamic_api(client.clone(), ar, *namespaced, &r.namespace);
    let obj = match api.get(&r.name).await {
        Ok(o) => Some(o),
        Err(kube::Error::Api(ae)) if ae.code == 404 => None,
        Err(e) => {
            warn.get_or_insert(format!("reading {}/{}: {e}", plural, r.name));
            None
        }
    };
    (plural.clone(), obj)
}
