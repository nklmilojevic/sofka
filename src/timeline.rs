use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use k8s_openapi::jiff::Timestamp;
use kube::core::DynamicObject;
use serde_json::Value;

const MAX_PER_OBJECT: usize = 50;
const MAX_OBJECTS: usize = 2000;
const MAX_SEEN: usize = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Good,
    Warn,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub at: i64,
    pub level: Level,
    pub text: String,
}

struct ObjectHistory {
    entries: VecDeque<Entry>,
    last_touch: u64,
}

pub struct Timeline {
    started: i64,
    history: HashMap<Arc<str>, ObjectHistory>,
    order: BTreeMap<u64, Arc<str>>,
    touch_seq: u64,
    seen: HashSet<Arc<str>>,
    seen_order: VecDeque<Arc<str>>,
}

impl Default for Timeline {
    fn default() -> Self {
        Timeline {
            started: Self::now(),
            history: HashMap::new(),
            order: BTreeMap::new(),
            touch_seq: 0,
            seen: HashSet::new(),
            seen_order: VecDeque::new(),
        }
    }
}

impl Timeline {
    pub fn clear(&mut self) {
        self.history.clear();
        self.order.clear();
        self.touch_seq = 0;
        self.seen.clear();
        self.seen_order.clear();
    }

    pub fn observe(
        &mut self,
        plural: &str,
        rk: &str,
        prev: Option<&DynamicObject>,
        new: &DynamicObject,
    ) {
        self.observe_as(plural, plural, rk, prev, new);
    }

    pub fn observe_as(
        &mut self,
        view: &str,
        plural: &str,
        rk: &str,
        prev: Option<&DynamicObject>,
        new: &DynamicObject,
    ) {
        let now = Self::now();
        let key: Arc<str> = Arc::from(tkey(view, rk));
        let first_ever = self.mark_seen(Arc::clone(&key));
        match prev {
            None => {
                if first_ever && created_after(new, self.started) {
                    self.push(
                        key,
                        now,
                        Level::Good,
                        format!("{} created", singular(plural)),
                    );
                }
            }
            Some(prev) => {
                for (level, text) in transitions(prev, new, plural) {
                    self.push(Arc::clone(&key), now, level, text);
                }
            }
        }
    }

    pub fn observe_delete(&mut self, plural: &str, rk: &str) {
        self.observe_delete_as(plural, plural, rk);
    }

    pub fn observe_delete_as(&mut self, view: &str, plural: &str, rk: &str) {
        let now = Self::now();
        self.push(
            Arc::from(tkey(view, rk)),
            now,
            Level::Bad,
            format!("{} deleted", singular(plural)),
        );
    }

    pub fn entries(&self, plural: &str, rk: &str) -> Option<&VecDeque<Entry>> {
        self.history
            .get(tkey(plural, rk).as_str())
            .map(|h| &h.entries)
    }

    fn mark_seen(&mut self, key: Arc<str>) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        if self.seen.len() >= MAX_SEEN
            && let Some(oldest) = self.seen_order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.seen_order.push_back(Arc::clone(&key));
        self.seen.insert(key);
        true
    }

    fn push(&mut self, key: Arc<str>, at: i64, level: Level, text: String) {
        let entry = Entry { at, level, text };
        self.touch_seq = self.touch_seq.wrapping_add(1);
        let seq = self.touch_seq;
        let dq = match self.history.get_mut(&key) {
            Some(slot) => {
                self.order.remove(&slot.last_touch);
                slot.last_touch = seq;
                self.order.insert(seq, key);
                &mut slot.entries
            }
            None => {
                if self.history.len() >= MAX_OBJECTS
                    && let Some((_, evict)) = self.order.pop_first()
                {
                    self.history.remove(&evict);
                }
                self.order.insert(seq, Arc::clone(&key));
                &mut self
                    .history
                    .entry(key)
                    .or_insert_with(|| ObjectHistory {
                        entries: VecDeque::new(),
                        last_touch: seq,
                    })
                    .entries
            }
        };
        dq.push_back(entry);
        while dq.len() > MAX_PER_OBJECT {
            dq.pop_front();
        }
    }

    fn now() -> i64 {
        Timestamp::now().as_second()
    }
}

fn tkey(plural: &str, rk: &str) -> String {
    format!("{plural}/{rk}")
}

fn singular(plural: &str) -> String {
    let base = plural.strip_suffix('s').unwrap_or(plural);
    let mut c = base.chars();
    match c.next() {
        Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
        None => base.to_string(),
    }
}

fn created_after(obj: &DynamicObject, since: i64) -> bool {
    obj.metadata
        .creation_timestamp
        .as_ref()
        .map(|ts| ts.0.as_second() >= since)
        .unwrap_or(false)
}

pub fn clock(at: i64) -> String {
    match Timestamp::from_second(at) {
        Ok(ts) => {
            let s = ts.to_string();
            s.split_once('T')
                .map(|(_, t)| t.split(['.', 'Z']).next().unwrap_or(t).to_string())
                .unwrap_or(s)
        }
        Err(_) => at.to_string(),
    }
}

pub(crate) fn transitions(
    prev: &DynamicObject,
    new: &DynamicObject,
    plural: &str,
) -> Vec<(Level, String)> {
    let mut out = Vec::new();

    if let (Some(a), Some(b)) = (prev.metadata.generation, new.metadata.generation)
        && a != b
    {
        out.push((Level::Info, format!("spec changed: generation {a} → {b}")));
    }

    match plural {
        "pods" => pod_transitions(prev, new, &mut out),
        "deployments" | "statefulsets" | "daemonsets" | "replicasets" => {
            workload_transitions(prev, new, plural, &mut out)
        }
        _ => ready_transition(prev, new, &mut out),
    }
    out
}

fn pod_transitions(prev: &DynamicObject, new: &DynamicObject, out: &mut Vec<(Level, String)>) {
    let (p0, p1) = (str_at(prev, "/status/phase"), str_at(new, "/status/phase"));
    if p0 != p1 && !p1.is_empty() {
        let level = match p1.as_str() {
            "Running" | "Succeeded" => Level::Good,
            "Failed" => Level::Bad,
            _ => Level::Info,
        };
        out.push((level, format!("phase {} → {}", or_none(&p0), p1)));
    }

    let (r0, r1) = (restarts_sum(prev), restarts_sum(new));
    if r1 > r0 {
        out.push((
            Level::Warn,
            format!("container restart ({r0} → {r1} total)"),
        ));
    }

    let (w0, w1) = (waiting_reason(prev), waiting_reason(new));
    if w0 != w1 {
        match &w1 {
            Some(r) => out.push((Level::Bad, format!("container waiting: {r}"))),
            None => {
                if w0.is_some() {
                    out.push((Level::Good, "container no longer waiting".into()));
                }
            }
        }
    }

    ready_transition(prev, new, out);
}

fn workload_transitions(
    prev: &DynamicObject,
    new: &DynamicObject,
    plural: &str,
    out: &mut Vec<(Level, String)>,
) {
    let (ready_ptr, total_ptr) = if plural == "daemonsets" {
        ("/status/numberReady", "/status/desiredNumberScheduled")
    } else {
        ("/status/readyReplicas", "/status/replicas")
    };
    let (a, b) = (i_at(prev, ready_ptr), i_at(new, ready_ptr));
    if a != b {
        let total = i_at(new, total_ptr);
        let level = if b < a { Level::Warn } else { Level::Good };
        out.push((level, format!("ready replicas {a} → {b} (of {total})")));
    }

    for ty in ["Available", "Progressing"] {
        if let Some(t) = cond_transition(prev, new, ty) {
            out.push(t);
        }
    }
}

fn ready_transition(prev: &DynamicObject, new: &DynamicObject, out: &mut Vec<(Level, String)>) {
    if let Some(t) = cond_transition(prev, new, "Ready") {
        out.push(t);
    }
}

fn cond_transition(prev: &DynamicObject, new: &DynamicObject, ty: &str) -> Option<(Level, String)> {
    let (s0, _) = condition(prev, ty)?;
    let (s1, reason) = condition(new, ty)?;
    if s0 == s1 {
        return None;
    }
    let level = match s1.as_str() {
        "True" => Level::Good,
        "False" => Level::Bad,
        _ => Level::Warn,
    };
    let suffix = if reason.is_empty() {
        String::new()
    } else {
        format!(" ({reason})")
    };
    Some((level, format!("{ty}: {s0} → {s1}{suffix}")))
}

fn str_at(obj: &DynamicObject, ptr: &str) -> String {
    obj.data
        .pointer(ptr)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn i_at(obj: &DynamicObject, ptr: &str) -> i64 {
    obj.data.pointer(ptr).and_then(Value::as_i64).unwrap_or(0)
}

fn restarts_sum(obj: &DynamicObject) -> i64 {
    ["/status/containerStatuses", "/status/initContainerStatuses"]
        .into_iter()
        .filter_map(|path| obj.data.pointer(path).and_then(Value::as_array))
        .flatten()
        .filter_map(|c| c.get("restartCount").and_then(Value::as_i64))
        .sum()
}

fn waiting_reason(obj: &DynamicObject) -> Option<String> {
    let cs = obj
        .data
        .pointer("/status/containerStatuses")
        .and_then(Value::as_array)?;
    cs.iter().find_map(|c| {
        c.pointer("/state/waiting/reason")
            .and_then(Value::as_str)
            .filter(|r| *r != "ContainerCreating" && *r != "PodInitializing")
            .map(String::from)
    })
}

fn condition(obj: &DynamicObject, ty: &str) -> Option<(String, String)> {
    obj.data
        .pointer("/status/conditions")
        .and_then(Value::as_array)?
        .iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some(ty))
        .map(|c| {
            (
                c.get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                c.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            )
        })
}

fn or_none(s: &str) -> String {
    if s.is_empty() {
        "<none>".into()
    } else {
        s.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> DynamicObject {
        serde_json::from_value(v).unwrap()
    }

    fn kinds(t: &[(Level, String)]) -> Vec<&str> {
        t.iter().map(|(_, s)| s.as_str()).collect()
    }

    #[test]
    fn deployment_generation_and_ready_changes() {
        let a = obj(json!({
            "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"api","generation":17},
            "status":{"readyReplicas":3,"replicas":3}
        }));
        let b = obj(json!({
            "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"api","generation":18},
            "status":{"readyReplicas":1,"replicas":3}
        }));
        let t = transitions(&a, &b, "deployments");
        let all = kinds(&t).join("|");
        assert!(all.contains("generation 17 → 18"), "{all}");
        assert!(all.contains("ready replicas 3 → 1 (of 3)"), "{all}");
        assert!(
            t.iter()
                .any(|(l, s)| *l == Level::Warn && s.contains("ready replicas"))
        );
    }

    #[test]
    fn pod_phase_restart_and_waiting_transitions() {
        let a = obj(json!({
            "apiVersion":"v1","kind":"Pod","metadata":{"name":"p"},
            "status":{"phase":"Pending","containerStatuses":[
                {"name":"c","restartCount":2,"state":{"running":{}}}
            ]}
        }));
        let b = obj(json!({
            "apiVersion":"v1","kind":"Pod","metadata":{"name":"p"},
            "status":{"phase":"Running","containerStatuses":[
                {"name":"c","restartCount":3,"state":{"waiting":{"reason":"CrashLoopBackOff"}}}
            ]}
        }));
        let t = transitions(&a, &b, "pods");
        let all = kinds(&t).join("|");
        assert!(all.contains("phase Pending → Running"), "{all}");
        assert!(all.contains("container restart (2 → 3 total)"), "{all}");
        assert!(all.contains("container waiting: CrashLoopBackOff"), "{all}");
    }

    #[test]
    fn ready_condition_transition_records_reason() {
        let a = obj(json!({
            "apiVersion":"cert-manager.io/v1","kind":"Certificate","metadata":{"name":"tls"},
            "status":{"conditions":[{"type":"Ready","status":"True"}]}
        }));
        let b = obj(json!({
            "apiVersion":"cert-manager.io/v1","kind":"Certificate","metadata":{"name":"tls"},
            "status":{"conditions":[{"type":"Ready","status":"False","reason":"Expired"}]}
        }));
        let t = transitions(&a, &b, "certificates");
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].0, Level::Bad);
        assert!(
            t[0].1.contains("Ready: True → False (Expired)"),
            "{}",
            t[0].1
        );
    }

    #[test]
    fn no_change_yields_nothing() {
        let a = obj(json!({
            "apiVersion":"apps/v1","kind":"Deployment","metadata":{"name":"api","generation":5},
            "status":{"readyReplicas":3,"replicas":3,
                "conditions":[{"type":"Available","status":"True"}]}
        }));
        assert!(transitions(&a, &a, "deployments").is_empty());
    }

    #[test]
    fn observe_baselines_first_sight_without_created_for_old_objects() {
        let mut tl = Timeline::default();
        let old = obj(json!({
            "apiVersion":"v1","kind":"Pod",
            "metadata":{"name":"p","creationTimestamp":"1970-01-01T00:16:40Z"},
            "status":{"phase":"Running"}
        }));
        tl.observe_as("pods", "pods", "ns/p", None, &old);
        assert!(tl.entries("pods", "ns/p").is_none());
        let changed = obj(json!({
            "apiVersion":"v1","kind":"Pod",
            "metadata":{"name":"p","creationTimestamp":"1970-01-01T00:16:40Z"},
            "status":{"phase":"Failed"}
        }));
        tl.observe_as("pods", "pods", "ns/p", Some(&old), &changed);
        let e = tl.entries("pods", "ns/p").unwrap();
        assert_eq!(e.len(), 1);
        assert!(e[0].text.contains("phase Running → Failed"));
    }

    #[test]
    fn created_fires_once_for_session_born_objects_only() {
        let mut tl = Timeline::default();
        let born = obj(json!({
            "apiVersion":"v1","kind":"Pod",
            "metadata":{"name":"new","creationTimestamp":"2999-01-01T00:00:00Z"},
            "status":{"phase":"Pending"}
        }));
        tl.observe_as("pods", "pods", "ns/new", None, &born);
        let e = tl.entries("pods", "ns/new").unwrap();
        assert_eq!(e.len(), 1);
        assert!(e[0].text.contains("Pod created"));
        tl.observe_as("pods", "pods", "ns/new", None, &born);
        assert_eq!(tl.entries("pods", "ns/new").unwrap().len(), 1);
    }

    #[test]
    fn shared_view_keeps_resource_labels_and_separate_history() {
        let mut tl = Timeline::default();
        let born = obj(json!({
            "apiVersion":"apps/v1","kind":"Deployment",
            "metadata":{"name":"api","creationTimestamp":"2999-01-01T00:00:00Z"}
        }));

        tl.observe_as("workloads", "deployments", "ns/api", None, &born);
        tl.observe_delete_as("workloads", "deployments", "ns/api");
        tl.observe_as("deployments", "deployments", "ns/api", None, &born);

        let entries = tl.entries("workloads", "ns/api").unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].text, "Deployment created");
        assert_eq!(entries[0].level, Level::Good);
        assert_eq!(entries[1].text, "Deployment deleted");
        assert_eq!(entries[1].level, Level::Bad);
        let entries = tl.entries("deployments", "ns/api").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "Deployment created");
    }

    #[test]
    fn per_object_history_is_bounded() {
        let mut tl = Timeline::default();
        let mk = |n: i64| {
            obj(json!({
                "apiVersion":"apps/v1","kind":"Deployment",
                "metadata":{"name":"api","generation":n},"status":{}
            }))
        };
        let mut prev = mk(0);
        for g in 1..(MAX_PER_OBJECT as i64 + 50) {
            let cur = mk(g);
            tl.observe_as("deployments", "deployments", "ns/api", Some(&prev), &cur);
            prev = cur;
        }
        assert_eq!(
            tl.entries("deployments", "ns/api").unwrap().len(),
            MAX_PER_OBJECT
        );
    }

    #[test]
    fn clock_formats_hms() {
        assert_eq!(clock(1_752_396_312), "08:45:12");
    }

    #[test]
    fn init_restart_history_survives_initialization_completion() {
        let before = obj(
            json!({"apiVersion": "v1", "kind": "Pod", "metadata": {"name": "p"},
            "status": {"phase": "Pending", "initContainerStatuses": [
                {"name": "init", "restartCount": 2, "state": {"running": {}}}],
                "containerStatuses": [{"name": "app", "restartCount": 0}]}}),
        );
        let mut after = before.clone();
        after.data["status"]["phase"] = json!("Running");
        after.data["status"]["initContainerStatuses"][0] = json!({"name": "init", "restartCount": 3,
            "state": {"terminated": {"exitCode": 0}}});
        let changes = transitions(&before, &after, "pods");
        assert!(changes.iter().any(
            |(level, text)| *level == Level::Warn && text == "container restart (2 → 3 total)"
        ));
        let mut app_restart = after.clone();
        app_restart.data["status"]["containerStatuses"][0]["restartCount"] = json!(1);
        assert!(
            transitions(&after, &app_restart, "pods")
                .iter()
                .any(|(_, text)| text == "container restart (3 → 4 total)")
        );
        assert!(transitions(&app_restart, &app_restart, "pods").is_empty());
    }

    #[test]
    fn seen_set_is_bounded_and_evicts_oldest_keys() {
        let mut tl = Timeline::default();
        let old = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "creationTimestamp": "1970-01-01T00:16:40Z"},
            "status": {"phase": "Running"}
        }));
        for i in 0..(MAX_SEEN + 500) {
            tl.observe_as("pods", "pods", &format!("default/p-{i}"), None, &old);
        }
        assert_eq!(tl.seen.len(), MAX_SEEN);
        assert_eq!(tl.seen_order.len(), MAX_SEEN);
        assert!(!tl.seen.contains("pods/default/p-0"));
        assert!(
            tl.seen
                .contains(&*format!("pods/default/p-{}", MAX_SEEN + 499))
        );
    }

    #[test]
    fn lru_eviction_keeps_recently_touched_objects_in_order() {
        let mut tl = Timeline::default();
        let born = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "creationTimestamp": "2999-01-01T00:00:00Z"},
            "status": {"phase": "Pending"}
        }));
        let running = obj(json!({
            "apiVersion": "v1", "kind": "Pod",
            "metadata": {"name": "p", "creationTimestamp": "2999-01-01T00:00:00Z"},
            "status": {"phase": "Running"}
        }));
        for i in 0..MAX_OBJECTS {
            tl.observe_as("pods", "pods", &format!("default/p-{i}"), None, &born);
        }
        tl.observe_as("pods", "pods", "default/p-0", Some(&born), &running);
        tl.observe_as("pods", "pods", "default/p-new", None, &born);

        assert_eq!(tl.history.len(), MAX_OBJECTS);
        assert_eq!(tl.order.len(), MAX_OBJECTS);
        assert!(tl.entries("pods", "default/p-0").is_some());
        assert!(tl.entries("pods", "default/p-1").is_none());
        assert!(tl.entries("pods", "default/p-new").is_some());
    }
}
