use std::cmp::Reverse;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::APIResourceList;
use kube::Client;
use kube::core::Version;
use kube::core::discovery::v2::{ACCEPT_AGGREGATED_DISCOVERY_V2, APIGroupDiscoveryList};

use super::{ApiResource, Kind};

/// Maximum number of per-group legacy discovery requests in flight at once.
const LEGACY_DISCOVERY_CONCURRENCY: usize = 8;
/// Per-group timeout for legacy discovery probes so a dead or 503-stalled
/// aggregated API server cannot stall startup for minutes.
const LEGACY_GROUP_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Resource {
    pub kind: Kind,
    pub short_names: Vec<String>,
    pub listable: bool,
}

pub(super) struct Discovered {
    pub resources: Vec<Resource>,
    pub child_kinds: Vec<Kind>,
    pub skipped: Vec<String>,
    pub fallback: Option<String>,
}

enum AggregatedOutcome {
    Resources(Vec<Resource>),
    /// Server does not support aggregated discovery (HTTP 406 or legacy kind).
    Unsupported,
    /// Server returned an aggregated discovery document that failed schema
    /// parsing or validation; fall back to legacy discovery and record why.
    SchemaMismatch(String),
}

// Keep short names from the wire documents. kube's Discovery conversion drops them.
pub(super) async fn discover(client: &Client) -> Result<Discovered> {
    let mut skipped = Vec::new();
    let mut fallback = None;
    let resources = match aggregated(client).await? {
        AggregatedOutcome::Resources(resources) => resources,
        AggregatedOutcome::Unsupported => {
            legacy_with_timeout(client, &mut skipped, LEGACY_GROUP_TIMEOUT).await?
        }
        AggregatedOutcome::SchemaMismatch(reason) => {
            fallback = Some(format!(
                "Aggregated API discovery failed: {reason}. Sofka read each API group separately."
            ));
            legacy_with_timeout(client, &mut skipped, LEGACY_GROUP_TIMEOUT).await?
        }
    };
    Ok(select(resources, skipped, fallback))
}

fn dedup_key(r: &Resource) -> (&str, bool, &str) {
    if r.kind.ar.kind.is_empty() {
        (&r.kind.ar.group, true, &r.kind.ar.plural)
    } else {
        (&r.kind.ar.group, false, &r.kind.ar.kind)
    }
}

// Keep one resource per kind in each group, because the registry resolves a kind
// in a group to a single resource. A group can serve one kind under two names:
// OpenShift's template.openshift.io serves Template as create-only
// `processedtemplates` and as listable `templates`. A resource that can be listed
// wins, then the most stable served version, including kinds absent from the
// group's preferred version. Resources missing `responseKind` (empty `kind`) are
// deduplicated by `(group, plural)` so distinct resources are not collapsed.
pub(super) fn select(
    mut resources: Vec<Resource>,
    skipped: Vec<String>,
    fallback: Option<String>,
) -> Discovered {
    resources.sort_by_cached_key(|r| {
        let missing_kind = r.kind.ar.kind.is_empty();
        let identity = if missing_kind {
            r.kind.ar.plural.clone()
        } else {
            r.kind.ar.kind.clone()
        };
        (
            r.kind.ar.group.clone(),
            missing_kind,
            identity,
            Reverse(r.listable),
            Reverse(Version::parse(&r.kind.ar.version).priority()),
        )
    });
    let child_kinds = child_candidates(&resources);
    resources.dedup_by(|a, b| dedup_key(a) == dedup_key(b));
    Discovered {
        resources,
        child_kinds,
        skipped,
        fallback,
    }
}

enum EndpointOutcome {
    List(APIGroupDiscoveryList),
    Unsupported,
    SchemaMismatch(String),
}

async fn aggregated(client: &Client) -> Result<AggregatedOutcome> {
    let groups = match aggregated_endpoint(client, "/apis", "APIGroupList").await? {
        EndpointOutcome::List(list) => list,
        EndpointOutcome::Unsupported => return Ok(AggregatedOutcome::Unsupported),
        EndpointOutcome::SchemaMismatch(reason) => {
            return Ok(AggregatedOutcome::SchemaMismatch(reason));
        }
    };
    let core = match aggregated_endpoint(client, "/api", "APIVersions").await? {
        EndpointOutcome::List(list) => list,
        EndpointOutcome::Unsupported => return Ok(AggregatedOutcome::Unsupported),
        EndpointOutcome::SchemaMismatch(reason) => {
            return Ok(AggregatedOutcome::SchemaMismatch(reason));
        }
    };
    let mut resources = Vec::new();
    if let Err(err) = append_aggregated(&mut resources, groups)
        .and_then(|()| append_aggregated(&mut resources, core))
    {
        return Ok(AggregatedOutcome::SchemaMismatch(err.to_string()));
    }
    Ok(AggregatedOutcome::Resources(resources))
}

async fn aggregated_endpoint(
    client: &Client,
    path: &str,
    legacy_kind: &str,
) -> Result<EndpointOutcome> {
    let req = http::Request::get(path)
        .header(http::header::ACCEPT, ACCEPT_AGGREGATED_DISCOVERY_V2)
        .body(Vec::new())
        .context("running API discovery")?;
    let document: serde_json::Value = match client.request(req).await {
        Ok(document) => document,
        Err(kube::Error::Api(status)) if status.code == 406 => {
            return Ok(EndpointOutcome::Unsupported);
        }
        Err(kube::Error::SerdeError(err)) => {
            return Ok(EndpointOutcome::SchemaMismatch(err.to_string()));
        }
        Err(err) => return Err(err).context("running API discovery"),
    };
    // The typed list discards the response kind and defaults missing items to [].
    // Check the format first so a valid empty list does not trigger legacy discovery.
    if document["kind"].as_str() == Some(legacy_kind) {
        return Ok(EndpointOutcome::Unsupported);
    }
    if document["kind"].as_str() != Some("APIGroupDiscoveryList") {
        return Ok(EndpointOutcome::SchemaMismatch(format!(
            "unexpected discovery response kind at {path}: {}",
            document["kind"]
        )));
    }
    match parse_aggregated(document) {
        Ok(list) => Ok(EndpointOutcome::List(list)),
        Err(err) => Ok(EndpointOutcome::SchemaMismatch(err.to_string())),
    }
}

// Some aggregated APIs (KubeVirt's subresources.kubevirt.io) send `"verbs": null`.
// kube's types default a missing list but reject null, so drop only null verbs and
// let any other malformed field fail the parse.
fn parse_aggregated(mut document: serde_json::Value) -> Result<APIGroupDiscoveryList> {
    fn drop_null_verbs(object: &mut serde_json::Value) {
        if let Some(map) = object.as_object_mut()
            && map.get("verbs").is_some_and(serde_json::Value::is_null)
        {
            map.remove("verbs");
        }
    }
    let resources = document
        .get_mut("items")
        .and_then(serde_json::Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(|group| group.get_mut("versions")?.as_array_mut())
        .flatten()
        .filter_map(|version| version.get_mut("resources")?.as_array_mut())
        .flatten();
    for resource in resources {
        drop_null_verbs(resource);
        if let Some(subresources) = resource
            .get_mut("subresources")
            .and_then(serde_json::Value::as_array_mut)
        {
            subresources.iter_mut().for_each(drop_null_verbs);
        }
    }
    Ok(serde_json::from_value(document)?)
}

fn append_aggregated(out: &mut Vec<Resource>, list: APIGroupDiscoveryList) -> Result<()> {
    for group in list.items {
        let name = group.metadata.and_then(|m| m.name).unwrap_or_default();
        ensure!(!group.versions.is_empty(), "empty API group: {name}");
        for version in group.versions {
            let version_name = version.version.unwrap_or_default();
            for resource in version.resources {
                let plural = resource.resource.unwrap_or_default();
                // A group that only serves subresources (subresources.kubevirt.io) lists
                // the parent with no verbs. Legacy discovery has no such entry, and it
                // must not claim the bare name from the group that serves the resource.
                if plural.contains('/') || resource.verbs.is_empty() {
                    continue;
                }
                out.push(Resource {
                    kind: Kind {
                        ar: ApiResource {
                            group: name.clone(),
                            version: version_name.clone(),
                            api_version: api_version(&name, &version_name),
                            kind: resource
                                .response_kind
                                .and_then(|k| k.kind)
                                .unwrap_or_default(),
                            plural,
                        },
                        scalable: resource.subresources.iter().any(|s| {
                            s.subresource.as_deref() == Some("scale")
                                && s.verbs.iter().any(|v| v == "patch")
                        }),
                        namespaced: resource.scope.as_deref() == Some("Namespaced"),
                    },
                    listable: resource.verbs.iter().any(|v| v == "list"),
                    short_names: resource.short_names,
                });
            }
        }
    }
    Ok(())
}

async fn legacy_with_timeout(
    client: &Client,
    skipped: &mut Vec<String>,
    group_timeout: Duration,
) -> Result<Vec<Resource>> {
    let mut resources = Vec::new();
    let mut group_versions = Vec::new();
    for group in client
        .list_api_groups()
        .await
        .context("running API discovery")?
        .groups
    {
        if group.versions.is_empty() {
            skipped.push(format!(
                "API discovery could not read {}: the group has no versions",
                group.name
            ));
            continue;
        }
        for version in group.versions {
            group_versions.push(version.group_version);
        }
    }

    let mut fetches = futures_util::stream::iter(group_versions)
        .map(|gv| async move {
            let result = fetch_legacy_group(client, &gv, group_timeout).await;
            (gv, result)
        })
        .buffered(LEGACY_DISCOVERY_CONCURRENCY);

    while let Some((gv, result)) = fetches.next().await {
        let result = result.and_then(|list| append_legacy(&mut resources, list));
        if let Err(e) = result {
            skipped.push(format!("API discovery could not read {gv}: {e}"));
        }
    }

    let core = client
        .list_core_api_versions()
        .await
        .context("running API discovery")?;
    ensure!(!core.versions.is_empty(), "empty core API group");
    for version in core.versions {
        let list = client
            .list_core_api_resources(&version)
            .await
            .with_context(|| format!("running API discovery: reading core API group {version}"))?;
        append_legacy(&mut resources, list)
            .with_context(|| format!("running API discovery: reading core API group {version}"))?;
    }
    Ok(resources)
}

/// Fetch one legacy `/apis/{group}/{version}` resource list bypassing kube's
/// default 503 retry policy and bounded by `timeout`.
async fn fetch_legacy_group(
    client: &Client,
    gv: &str,
    timeout: Duration,
) -> Result<APIResourceList> {
    let req = http::Request::get(format!("/apis/{gv}"))
        .extension(crate::legacy_tls::NoRetry)
        .body(kube::client::Body::empty())?;
    let fetch = async {
        let resp = client.send(req).await?;
        let status = resp.status();
        let bytes = resp.into_body().collect().await?.to_bytes();
        if !status.is_success() {
            if let Ok(err) = serde_json::from_slice::<kube::core::Status>(&bytes) {
                return Err(kube::Error::Api(Box::new(err)).into());
            }
            anyhow::bail!("HTTP {status}");
        }
        Ok(serde_json::from_slice(&bytes)?)
    };
    tokio::time::timeout(timeout, fetch)
        .await
        .map_err(|_| anyhow::anyhow!("timed out after {}s", timeout.as_secs()))?
}

fn append_legacy(out: &mut Vec<Resource>, list: APIResourceList) -> Result<()> {
    let gv: kube::core::GroupVersion = list.group_version.parse()?;
    let scalable: std::collections::HashSet<_> = list
        .resources
        .iter()
        .filter(|r| r.verbs.iter().any(|v| v == "patch"))
        .filter_map(|r| r.name.strip_suffix("/scale").map(str::to_owned))
        .collect();
    for resource in list.resources {
        if resource.name.contains('/') {
            continue;
        }
        let group = resource
            .group
            .filter(|g| !g.is_empty())
            .unwrap_or_else(|| gv.group.clone());
        let version = resource
            .version
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| gv.version.clone());
        let api_version = api_version(&group, &version);
        out.push(Resource {
            kind: Kind {
                ar: ApiResource {
                    group,
                    version,
                    api_version,
                    kind: resource.kind,
                    plural: resource.name.clone(),
                },
                namespaced: resource.namespaced,
                scalable: scalable.contains(&resource.name),
            },
            listable: resource.verbs.iter().any(|v| v == "list"),
            short_names: resource.short_names.unwrap_or_default(),
        });
    }
    Ok(())
}

#[cfg(test)]
impl super::Discovery {
    /// The discovery of a cluster that serves these legacy `APIResourceList`s.
    pub fn from_legacy(lists: Vec<serde_json::Value>) -> Self {
        let mut resources = Vec::new();
        for list in lists {
            append_legacy(&mut resources, serde_json::from_value(list).unwrap()).unwrap();
        }
        Self(select(resources, Vec::new(), None))
    }

    /// The discovery of a cluster that serves this aggregated
    /// `APIGroupDiscoveryList`.
    pub fn from_aggregated(document: serde_json::Value) -> Self {
        let mut resources = Vec::new();
        append_aggregated(&mut resources, parse_aggregated(document).unwrap()).unwrap();
        Self(select(resources, Vec::new(), None))
    }
}

fn api_version(group: &str, version: &str) -> String {
    if group.is_empty() {
        version.to_string()
    } else {
        format!("{group}/{version}")
    }
}

fn child_candidates(resources: &[Resource]) -> Vec<Kind> {
    let mut kinds: Vec<_> = resources
        .iter()
        .filter(|r| r.listable && r.kind.namespaced && !r.kind.ar.plural.contains('/'))
        .map(|r| r.kind.clone())
        .collect();
    kinds.sort_by_cached_key(|k| {
        (
            k.ar.group.clone(),
            k.ar.plural.clone(),
            Reverse(Version::parse(&k.ar.version).priority()),
        )
    });
    kinds.dedup_by(|a, b| a.ar.group == b.ar.group && a.ar.plural == b.ar.plural);
    kinds
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn scale_capability_requires_patch_in_each_discovery_version() {
        for aggregated in [false, true] {
            let mut resources = Vec::new();
            for (version, verbs, expected) in [
                ("v1", vec!["get", "patch"], true),
                ("v2", vec!["get", "update"], false),
            ] {
                if aggregated {
                    append_aggregated(&mut resources, serde_json::from_value(json!({
                        "items":[{"metadata":{"name":"example.com"},"versions":[{
                            "version":version,"resources":[
                                {"resource":"todoapps","responseKind":{"kind":"TodoApp"},"scope":"Namespaced","verbs":["list"],
                                 "subresources":[{"subresource":"scale","verbs":verbs}]},
                                {"resource":"others","responseKind":{"kind":"Other"},"scope":"Cluster","verbs":["list","patch"]}
                            ]
                        }]}]
                    })).unwrap()).unwrap();
                } else {
                    append_legacy(&mut resources, serde_json::from_value(json!({
                        "groupVersion":format!("example.com/{version}"),"resources":[
                            {"name":"todoapps/scale","kind":"Scale","namespaced":true,"verbs":verbs},
                            {"name":"todoapps","kind":"TodoApp","namespaced":true,"verbs":["list"]},
                            {"name":"others","kind":"Other","namespaced":false,"verbs":["list","patch"]}
                        ]
                    })).unwrap()).unwrap();
                }
                let kind = &resources[resources.len() - 2].kind;
                assert_eq!(kind.ar.version, version);
                assert_eq!(kind.scalable, expected);
                assert!(!resources.last().unwrap().kind.scalable);
            }
            assert_eq!(resources.len(), 4);
        }
    }

    #[test]
    fn children_use_listable_namespaced_resources_and_one_version() {
        let mut resources = Vec::new();
        for version in ["v1beta1", "v1"] {
            append_legacy(&mut resources, serde_json::from_value(json!({
                "groupVersion": format!("example.io/{version}"),
                "resources": [
                    {"name":"widgets", "kind":"Widget", "namespaced":true, "verbs":["list"]},
                    {"name":"widgets/status", "kind":"Widget", "namespaced":true, "verbs":["list"]},
                    {"name":"global", "kind":"Global", "namespaced":false, "verbs":["list"]},
                    {"name":"writeonly", "kind":"WriteOnly", "namespaced":true, "verbs":["create"]}
                ]
            })).unwrap()).unwrap();
        }
        let kinds = child_candidates(&resources);
        assert_eq!(kinds.len(), 1);
        assert_eq!(kinds[0].ar.plural, "widgets");
        assert_eq!(kinds[0].ar.version, "v1");
    }

    #[test]
    fn aggregated_children_require_the_list_verb() {
        let mut resources = Vec::new();
        append_aggregated(&mut resources, serde_json::from_value(json!({
            "items": [{"metadata":{"name":"example.io"}, "versions":[{
                "version":"v1", "resources":[
                    {"resource":"widgets", "responseKind":{"kind":"Widget"}, "scope":"Namespaced", "verbs":["get","list"]},
                    {"resource":"writeonly", "responseKind":{"kind":"WriteOnly"}, "scope":"Namespaced", "verbs":["create"]},
                    {"resource":"globals", "responseKind":{"kind":"Global"}, "scope":"Cluster", "verbs":["list"]}
                ]
            }]}]
        })).unwrap()).unwrap();
        let kinds = child_candidates(&resources);
        assert_eq!(kinds.len(), 1);
        assert_eq!(kinds[0].ar.plural, "widgets");
    }

    #[test]
    fn a_listable_resource_represents_a_kind_served_under_two_names() {
        let processed = json!({"name":"processedtemplates", "kind":"Template", "namespaced":true, "verbs":["create"]});
        let templates = json!({"name":"templates", "kind":"Template", "namespaced":true, "verbs":["get","list","watch"]});
        for order in [
            [processed.clone(), templates.clone()],
            [templates.clone(), processed.clone()],
        ] {
            let mut resources = Vec::new();
            append_legacy(
                &mut resources,
                serde_json::from_value(json!({
                    "groupVersion": "template.openshift.io/v1", "resources": order
                }))
                .unwrap(),
            )
            .unwrap();
            let selected = select(resources, Vec::new(), None).resources;
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].kind.ar.plural, "templates");
        }
    }

    #[test]
    fn a_listable_resource_wins_over_a_more_stable_version() {
        let mut resources = Vec::new();
        for (version, name, verbs) in [
            ("v1", "processedwidgets", json!(["create"])),
            ("v1beta1", "widgets", json!(["list"])),
        ] {
            append_legacy(
                &mut resources,
                serde_json::from_value(json!({
                    "groupVersion": format!("example.io/{version}"),
                    "resources": [{"name":name, "kind":"Widget", "namespaced":true, "verbs":verbs}]
                }))
                .unwrap(),
            )
            .unwrap();
        }
        let selected = select(resources, Vec::new(), None).resources;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].kind.ar.plural, "widgets");
        assert_eq!(selected[0].kind.ar.version, "v1beta1");
    }

    #[test]
    fn aggregated_discovery_skips_resources_with_null_verbs() {
        let mut resources = Vec::new();
        append_aggregated(&mut resources, parse_aggregated(json!({
            "kind": "APIGroupDiscoveryList",
            "items": [{"metadata":{"name":"subresources.kubevirt.io"}, "versions":[{
                "version":"v1", "resources":[
                    {"resource":"virtualmachineinstances", "responseKind":{"kind":"VirtualMachineInstance"}, "scope":"Namespaced", "verbs":null,
                     "subresources":[{"subresource":"console", "verbs":null}]},
                    {"resource":"expand-vm-spec", "responseKind":{"kind":"VirtualMachine"}, "scope":"Namespaced", "verbs":null},
                    {"resource":"guestfs", "responseKind":{"kind":"Guestfs"}, "scope":"Namespaced", "verbs":["get"]}
                ]
            }]}]
        })).unwrap()).unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].kind.ar.plural, "guestfs");
    }

    #[test]
    fn aggregated_discovery_rejects_other_null_lists() {
        for document in [
            json!({"kind": "APIGroupDiscoveryList", "items": null}),
            json!({"kind": "APIGroupDiscoveryList", "items": [
                {"metadata": {"name": "example.io"}, "versions": [{"version": "v1", "resources": null}]}
            ]}),
        ] {
            assert!(parse_aggregated(document).is_err());
        }
    }

    #[test]
    fn legacy_discovery_inherits_group_and_version_when_fields_are_empty_strings() {
        let mut resources = Vec::new();
        append_legacy(
            &mut resources,
            serde_json::from_value(json!({
                "groupVersion": "apps/v1",
                "resources": [{
                    "name": "deployments",
                    "group": "",
                    "version": "",
                    "kind": "Deployment",
                    "namespaced": true,
                    "verbs": ["list"]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].kind.ar.group, "apps");
        assert_eq!(resources[0].kind.ar.version, "v1");
        assert_eq!(resources[0].kind.ar.api_version, "apps/v1");
    }

    #[test]
    fn resources_missing_response_kind_are_not_collapsed_together() {
        let mut resources = Vec::new();
        append_aggregated(
            &mut resources,
            parse_aggregated(json!({
                "kind": "APIGroupDiscoveryList",
                "items": [{
                    "metadata": {"name": "custom.io"},
                    "versions": [{
                        "version": "v1",
                        "resources": [
                            {"resource": "alphas", "scope": "Namespaced", "verbs": ["list"]},
                            {"resource": "betas", "scope": "Namespaced", "verbs": ["list"]}
                        ]
                    }]
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        let selected = select(resources, Vec::new(), None).resources;
        let plurals: Vec<&str> = selected.iter().map(|r| r.kind.ar.plural.as_str()).collect();
        assert_eq!(plurals, vec!["alphas", "betas"]);
    }

    #[tokio::test]
    async fn discovery_only_falls_back_on_406_and_never_on_401_403_or_transport() {
        for status_code in [401u16, 403, 500] {
            let calls = Arc::new(AtomicUsize::new(0));
            let calls_svc = calls.clone();
            let service = tower::service_fn(move |_req: http::Request<kube::client::Body>| {
                let calls = calls_svc.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let body = json!({
                        "kind": "Status",
                        "status": "Failure",
                        "reason": "Error",
                        "message": "denied",
                        "code": status_code
                    })
                    .to_string();
                    Ok::<_, std::convert::Infallible>(
                        http::Response::builder()
                            .status(status_code)
                            .header("content-type", "application/json")
                            .body(kube::client::Body::from(body.into_bytes()))
                            .unwrap(),
                    )
                }
            });
            let client = Client::new(service, "default");
            let err = discover(&client)
                .await
                .err()
                .expect("non-406 error must not fall back");
            assert!(
                format!("{err:#}").contains("running API discovery"),
                "{err:#}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "status {status_code} must not trigger legacy fallback"
            );
        }

        // HTTP 406 cleanly falls back to legacy discovery without fallback warning.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_svc = calls.clone();
        let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let calls = calls_svc.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let accept = req
                    .headers()
                    .get(http::header::ACCEPT)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                let (status, body) = if accept.contains("APIGroupDiscoveryList") {
                    (
                        406,
                        json!({"kind":"Status","status":"Failure","code":406}).to_string(),
                    )
                } else {
                    match req.uri().path() {
                        "/apis" => (
                            200,
                            json!({"kind":"APIGroupList","apiVersion":"v1","groups":[]}).to_string(),
                        ),
                        "/api" => (
                            200,
                            json!({"kind":"APIVersions","versions":["v1"]}).to_string(),
                        ),
                        "/api/v1" => (
                            200,
                            json!({
                                "kind":"APIResourceList",
                                "groupVersion":"v1",
                                "resources":[{"name":"pods","kind":"Pod","namespaced":true,"verbs":["list"]}]
                            })
                            .to_string(),
                        ),
                        other => (404, format!("unexpected path {other}")),
                    }
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(body.into_bytes()))
                        .unwrap(),
                )
            }
        });
        let client = Client::new(service, "default");
        let discovered = discover(&client).await.unwrap();
        assert!(discovered.fallback.is_none());
        assert_eq!(discovered.resources.len(), 1);
        assert_eq!(discovered.resources[0].kind.ar.plural, "pods");
        assert!(calls.load(Ordering::SeqCst) >= 4);
    }

    #[tokio::test]
    async fn legacy_group_discovery_runs_concurrently_with_per_group_timeout() {
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_svc = in_flight.clone();
        let max_svc = max_in_flight.clone();

        let service = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let in_flight = in_flight_svc.clone();
            let max_in_flight = max_svc.clone();
            async move {
                let path = req.uri().path().to_string();
                let (status, body) = match path.as_str() {
                    "/apis" => (
                        200,
                        json!({
                            "kind": "APIGroupList",
                            "apiVersion": "v1",
                            "groups": [
                                {"name": "a.example", "versions": [{"groupVersion": "a.example/v1", "version": "v1"}]},
                                {"name": "b.example", "versions": [{"groupVersion": "b.example/v1", "version": "v1"}]},
                                {"name": "slow.example", "versions": [{"groupVersion": "slow.example/v1", "version": "v1"}]}
                            ]
                        })
                        .to_string(),
                    ),
                    "/apis/slow.example/v1" => {
                        assert!(req.extensions().get::<crate::legacy_tls::NoRetry>().is_some());
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                    p if p.starts_with("/apis/") => {
                        assert!(req.extensions().get::<crate::legacy_tls::NoRetry>().is_some());
                        let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight.fetch_max(cur, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        let gv = p.trim_start_matches("/apis/");
                        let plural = if gv.starts_with("a.") { "as" } else { "bs" };
                        (
                            200,
                            json!({
                                "kind": "APIResourceList",
                                "groupVersion": gv,
                                "resources": [{"name": plural, "kind": "Item", "namespaced": true, "verbs": ["list"]}]
                            })
                            .to_string(),
                        )
                    }
                    "/api" => (
                        200,
                        json!({"kind": "APIVersions", "versions": ["v1"]}).to_string(),
                    ),
                    "/api/v1" => (
                        200,
                        json!({
                            "kind": "APIResourceList",
                            "groupVersion": "v1",
                            "resources": [{"name": "pods", "kind": "Pod", "namespaced": true, "verbs": ["list"]}]
                        })
                        .to_string(),
                    ),
                    other => (404, format!("unexpected {other}")),
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(body.into_bytes()))
                        .unwrap(),
                )
            }
        });
        let client = Client::new(service, "default");
        let mut skipped = Vec::new();
        let resources = legacy_with_timeout(&client, &mut skipped, Duration::from_millis(150))
            .await
            .unwrap();
        assert!(
            max_in_flight.load(Ordering::SeqCst) >= 2,
            "must probe concurrently"
        );
        assert_eq!(skipped.len(), 1);
        assert!(
            skipped[0].contains("slow.example/v1") && skipped[0].contains("timed out"),
            "{skipped:?}"
        );
        assert_eq!(resources.len(), 3);
    }
}
