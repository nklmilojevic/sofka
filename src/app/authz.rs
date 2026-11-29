use super::*;

use k8s_openapi::api::authorization::v1::{
    ResourceAttributes, SelfSubjectAccessReview, SelfSubjectAccessReviewSpec,
    SelfSubjectRulesReview, SelfSubjectRulesReviewSpec,
};

/// Ceiling on one `SelfSubjectRulesReview` or `SelfSubjectAccessReview` call.
const AUTHZ_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
struct CanIArgs {
    verb: String,
    resource: String,
    subresource: Option<String>,
    namespace: Option<String>,
}

fn parse_can_i_args(args: &str) -> Result<CanIArgs, String> {
    const USAGE: &str =
        "usage: :can-i <verb> <resource[/subresource]> [namespace | -n <namespace>]";
    let mut positional: Vec<&str> = Vec::new();
    let mut flag_ns: Option<String> = None;
    let mut iter = args.split_whitespace();
    while let Some(tok) = iter.next() {
        if let Some(val) = tok
            .strip_prefix("--namespace=")
            .or_else(|| tok.strip_prefix("-n="))
        {
            if val.is_empty() {
                return Err(format!("missing namespace value — {USAGE}"));
            }
            if flag_ns.is_some() {
                return Err(format!("namespace specified more than once — {USAGE}"));
            }
            flag_ns = Some(normalize_ns(val));
        } else if tok == "-n" || tok == "--namespace" {
            let Some(val) = iter.next().filter(|v| !v.starts_with('-')) else {
                return Err(format!("missing namespace after {tok} — {USAGE}"));
            };
            if flag_ns.is_some() {
                return Err(format!("namespace specified more than once — {USAGE}"));
            }
            flag_ns = Some(normalize_ns(val));
        } else if tok == "-A" || tok == "--all-namespaces" {
            if flag_ns.is_some() {
                return Err(format!("namespace specified more than once — {USAGE}"));
            }
            flag_ns = Some(String::new());
        } else if tok.starts_with('-') {
            return Err(format!("unknown flag '{tok}' — {USAGE}"));
        } else {
            positional.push(tok);
        }
    }
    if positional.len() < 2 || positional.len() > 3 {
        return Err(USAGE.into());
    }
    if positional.len() == 3 && flag_ns.is_some() {
        return Err(format!("namespace specified more than once — {USAGE}"));
    }
    let verb = positional[0].to_string();
    let raw_resource = positional[1];
    let (resource, subresource) = match raw_resource.split_once('/') {
        Some((res, sub)) if !res.is_empty() && !sub.is_empty() && !sub.contains('/') => {
            (res.to_string(), Some(sub.to_lowercase()))
        }
        Some(_) => {
            return Err(format!(
                "invalid resource/subresource '{raw_resource}' — {USAGE}"
            ));
        }
        None => (raw_resource.to_string(), None),
    };
    let namespace = flag_ns.or_else(|| positional.get(2).map(|ns| normalize_ns(ns)));
    Ok(CanIArgs {
        verb,
        resource,
        subresource,
        namespace,
    })
}

async fn run_authz_request<T, F>(timeout: Duration, fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, kube::Error>>,
{
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
    }
}

impl App {
    /// `:can-i` — an overview of what the current identity may do in the active
    /// namespace, from a `SelfSubjectRulesReview`. Rendered as a scrollable
    /// document (arrives as [`Msg::Detail`]).
    pub(super) fn open_can_i(&mut self) {
        if self.namespace_is_pattern() {
            self.flash_warn("select one namespace to review its permissions");
            return;
        }
        self.set_return_mode();
        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let ns = if self.namespace.is_empty() {
            "default".to_string()
        } else {
            self.namespace.clone()
        };
        let user = self.cluster.context.clone();
        let claim = self.claim_status(format!("can-i: reviewing rules in {ns}…"));
        tokio::spawn(async move {
            let review = SelfSubjectRulesReview {
                spec: SelfSubjectRulesReviewSpec {
                    namespace: Some(ns.clone()),
                },
                ..Default::default()
            };
            let api: Api<SelfSubjectRulesReview> = Api::all(client);
            let msg = match run_authz_request(
                AUTHZ_TIMEOUT,
                api.create(&kube::api::PostParams::default(), &review),
            )
            .await
            {
                Ok(resp) => Msg::Detail {
                    generation: genr,
                    claim,
                    title: format!("can-i · {user} · namespace {ns}"),
                    lines: format_rules(resp.status, &ns),
                    warn: None,
                },
                Err(e) => Msg::Detail {
                    generation: genr,
                    claim,
                    title: format!("can-i · namespace {ns}"),
                    lines: vec![format!("access review failed: {e}")],
                    warn: Some("could not review permissions".into()),
                },
            };
            let _ = tx.send(msg).await;
        });
    }

    /// `:can-i <verb> <resource[/subresource]> [namespace | -n <namespace>]` —
    /// a single access check via `SelfSubjectAccessReview`, answered in the
    /// status line.
    pub(super) fn check_can_i(&mut self, args: &str) {
        let parsed = match parse_can_i_args(args) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.flash_warn(&err);
                return;
            }
        };
        let verb = parsed.verb;
        let subresource = parsed.subresource;
        // Resolve the resource so aliases (`deploy`) and group are correct;
        // fall back to `resource.group` or raw text when it isn't a known kind.
        let (group, res) = match self.cluster.resolve(&parsed.resource) {
            Some(k) => (k.ar.group.clone(), k.ar.plural.to_lowercase()),
            None => match parsed.resource.split_once('.') {
                Some((r, g)) if !r.is_empty() && !g.is_empty() => {
                    (g.to_lowercase(), r.to_lowercase())
                }
                _ => (String::new(), parsed.resource.to_lowercase()),
            },
        };
        let ns = parsed.namespace.unwrap_or_else(|| self.namespace.clone());
        if namespace_patterns::is_pattern(&ns) {
            self.flash_warn("select one namespace or pass an exact namespace to review access");
            return;
        }
        let scope = if ns.is_empty() {
            "cluster-wide".to_string()
        } else {
            format!("in {ns}")
        };
        let resource_label = match &subresource {
            Some(sub) => format!("{res}/{sub}"),
            None => res.clone(),
        };
        let subject = format!("{verb} {resource_label} {scope}");

        let client = self.cluster.client.clone();
        let tx = self.tx.clone();
        let genr = self.generation;
        let claim = self.claim_status(format!("can-i {subject}…"));
        tokio::spawn(async move {
            let review = SelfSubjectAccessReview {
                spec: SelfSubjectAccessReviewSpec {
                    resource_attributes: Some(ResourceAttributes {
                        verb: Some(verb),
                        resource: Some(res),
                        subresource,
                        group: (!group.is_empty()).then_some(group),
                        namespace: (!ns.is_empty()).then_some(ns),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            };
            let api: Api<SelfSubjectAccessReview> = Api::all(client);
            let msg = match run_authz_request(
                AUTHZ_TIMEOUT,
                api.create(&kube::api::PostParams::default(), &review),
            )
            .await
            {
                Ok(resp) => {
                    let status = resp.status.unwrap_or_default();
                    let reason = status.reason.filter(|r| !r.is_empty());
                    // `denied` overrides `allowed` (an explicit deny wins).
                    if status.denied.unwrap_or(false) {
                        deny_msg(genr, claim, &subject, reason)
                    } else if status.allowed {
                        Msg::Flash {
                            generation: genr,
                            claim,
                            message: format!("✓ yes — can {subject}"),
                            err: false,
                        }
                    } else {
                        deny_msg(genr, claim, &subject, reason)
                    }
                }
                Err(e) => Msg::Flash {
                    generation: genr,
                    claim,
                    message: format!("can-i {subject}: review failed: {e}"),
                    err: true,
                },
            };
            let _ = tx.send(msg).await;
        });
    }
}

fn deny_msg(generation: u64, claim: StatusClaim, subject: &str, reason: Option<String>) -> Msg {
    let tail = reason.map(|r| format!(" ({r})")).unwrap_or_default();
    Msg::Flash {
        generation,
        claim,
        message: format!("✗ no — cannot {subject}{tail}"),
        err: true,
    }
}

/// Format a `SelfSubjectRulesReview` status into the overview document.
fn format_rules(
    status: Option<k8s_openapi::api::authorization::v1::SubjectRulesReviewStatus>,
    ns: &str,
) -> Vec<String> {
    let Some(status) = status else {
        return vec!["no rules returned".into()];
    };
    let mut lines = Vec::new();
    if status.incomplete {
        lines.push("⚠ incomplete: the rule list below may be partial.".into());
    }
    if let Some(error) = status
        .evaluation_error
        .filter(|error| !error.trim().is_empty())
    {
        lines.push(format!("⚠ evaluation error: {error}"));
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }

    lines.push(format!("Resource permissions in namespace {ns}"));
    if status.resource_rules.is_empty() {
        lines.push("  (none)".into());
    }
    // One line per rule: "VERBS  group/resources[  (resourceNames)]".
    let mut rules: Vec<String> = status
        .resource_rules
        .iter()
        .map(|r| {
            let verbs = join_or_star(&r.verbs);
            let groups = r.api_groups.clone().unwrap_or_default();
            let resources = r.resources.clone().unwrap_or_default();
            let res = resources
                .iter()
                .map(|res| qualify(&groups, res))
                .collect::<Vec<_>>()
                .join(", ");
            let names = r.resource_names.clone().unwrap_or_default();
            let names = if names.is_empty() {
                String::new()
            } else {
                format!("  [names: {}]", names.join(", "))
            };
            format!("  {verbs:<28} {res}{names}")
        })
        .collect();
    rules.sort();
    lines.extend(rules);

    if !status.non_resource_rules.is_empty() {
        lines.push(String::new());
        lines.push("Non-resource URLs".into());
        let mut nr: Vec<String> = status
            .non_resource_rules
            .iter()
            .map(|r| {
                let verbs = join_or_star(&r.verbs);
                let urls = r.non_resource_urls.clone().unwrap_or_default().join(", ");
                format!("  {verbs:<28} {urls}")
            })
            .collect();
        nr.sort();
        lines.extend(nr);
    }

    lines.push(String::new());
    lines.push("Check a specific action with:  :can-i <verb> <resource> [namespace]".into());
    lines
}

/// Join verbs, collapsing a lone `*` to a readable "all".
fn join_or_star(verbs: &[String]) -> String {
    if verbs.iter().any(|v| v == "*") {
        "all".into()
    } else {
        verbs.join(",")
    }
}

/// Qualify a resource with all of its api groups for display (`apps:deployments`).
fn qualify(groups: &[String], resource: &str) -> String {
    if groups.is_empty() || groups.iter().any(|g| g == "*") {
        return resource.to_string();
    }
    let mut seen = Vec::new();
    for g in groups {
        if !seen.contains(&g.as_str()) {
            seen.push(g.as_str());
        }
    }
    seen.into_iter()
        .map(|g| {
            if g.is_empty() {
                resource.to_string()
            } else {
                format!("{g}:{resource}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::authorization::v1::{
        NonResourceRule, ResourceRule, SubjectRulesReviewStatus,
    };

    #[test]
    fn formats_resource_and_nonresource_rules() {
        let status = SubjectRulesReviewStatus {
            incomplete: false,
            evaluation_error: None,
            resource_rules: vec![
                ResourceRule {
                    verbs: vec!["get".into(), "list".into(), "watch".into()],
                    api_groups: Some(vec!["apps".into()]),
                    resources: Some(vec!["deployments".into()]),
                    ..Default::default()
                },
                ResourceRule {
                    verbs: vec!["*".into()],
                    api_groups: Some(vec!["".into()]),
                    resources: Some(vec!["pods".into()]),
                    resource_names: Some(vec!["api".into()]),
                },
            ],
            non_resource_rules: vec![NonResourceRule {
                verbs: vec!["get".into()],
                non_resource_urls: Some(vec!["/healthz".into()]),
            }],
        };
        let out = format_rules(Some(status), "prod").join("\n");
        assert!(out.contains("namespace prod"), "{out}");
        assert!(
            out.contains("get,list,watch") && out.contains("apps:deployments"),
            "{out}"
        );
        assert!(
            out.contains("all") && out.contains("pods") && out.contains("[names: api]"),
            "{out}"
        );
        assert!(
            out.contains("Non-resource URLs") && out.contains("/healthz"),
            "{out}"
        );
    }

    #[test]
    fn incomplete_review_is_flagged() {
        let status = SubjectRulesReviewStatus {
            incomplete: true,
            evaluation_error: None,
            resource_rules: vec![],
            non_resource_rules: vec![],
        };
        let out = format_rules(Some(status), "default").join("\n");
        assert!(out.contains("incomplete"), "{out}");
    }

    #[test]
    fn qualify_preserves_every_api_group() {
        assert_eq!(qualify(&["".into()], "pods"), "pods");
        assert_eq!(qualify(&["apps".into()], "deployments"), "apps:deployments");
        assert_eq!(
            qualify(&["apps".into(), "extensions".into()], "deployments"),
            "apps:deployments, extensions:deployments"
        );
        assert_eq!(
            qualify(&["".into(), "apps".into(), "apps".into()], "pods"),
            "pods, apps:pods"
        );
        assert_eq!(qualify(&["*".into(), "apps".into()], "pods"), "pods");
    }

    #[test]
    fn parse_can_i_handles_subresources_and_namespace_flags() {
        assert_eq!(
            parse_can_i_args("create pods/exec").unwrap(),
            CanIArgs {
                verb: "create".into(),
                resource: "pods".into(),
                subresource: Some("exec".into()),
                namespace: None,
            }
        );
        assert_eq!(
            parse_can_i_args("get pods -n kube-system").unwrap(),
            CanIArgs {
                verb: "get".into(),
                resource: "pods".into(),
                subresource: None,
                namespace: Some("kube-system".into()),
            }
        );
        assert_eq!(
            parse_can_i_args("--namespace=prod update deploy/scale").unwrap(),
            CanIArgs {
                verb: "update".into(),
                resource: "deploy".into(),
                subresource: Some("scale".into()),
                namespace: Some("prod".into()),
            }
        );
        assert_eq!(
            parse_can_i_args("list secrets -A").unwrap().namespace,
            Some(String::new())
        );
        assert!(parse_can_i_args("get pods -n").is_err());
        assert!(parse_can_i_args("get pods -n prod staging").is_err());
        assert!(parse_can_i_args("get pods --bogus").is_err());
        assert!(parse_can_i_args("get pods/").is_err());
        assert!(parse_can_i_args("get pods/a/b").is_err());
    }

    #[tokio::test]
    async fn authz_request_times_out() {
        let err = run_authz_request(
            Duration::from_millis(10),
            std::future::pending::<Result<(), kube::Error>>(),
        )
        .await
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }
}
