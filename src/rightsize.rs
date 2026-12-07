use serde_json::{Value, json};

pub fn scalar_from_query(body: &str) -> Option<f64> {
    let v: Value = serde_json::from_str(body).ok()?;
    if v.get("status").and_then(Value::as_str) != Some("success") {
        return None;
    }
    let result = v.pointer("/data/result")?.as_array()?;
    let value = result.first()?.get("value")?.as_array()?.get(1)?.as_str()?;
    value.parse::<f64>().ok()
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Quantiles {
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    NoData,
    Unset,
    Over,
    Ok,
    Under,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::NoData => "no data",
            Verdict::Unset => "no request set",
            Verdict::Over => "over-provisioned",
            Verdict::Ok => "sized about right",
            Verdict::Under => "under-provisioned",
        }
    }
}

pub fn suggest(p95: f64, headroom_pct: u32) -> f64 {
    p95 * (1.0 + headroom_pct as f64 / 100.0)
}

pub fn verdict(current_request: Option<f64>, p95: Option<f64>) -> Verdict {
    let Some(p95) = p95 else {
        return Verdict::NoData;
    };
    match current_request {
        None => Verdict::Unset,
        Some(req) if req <= 0.0 => Verdict::Unset,
        Some(req) if p95 > req => Verdict::Under,
        Some(req) if req > p95 * 1.5 => Verdict::Over,
        Some(_) => Verdict::Ok,
    }
}

#[derive(Clone, Debug)]
pub struct ContainerRec {
    pub container: String,
    pub cpu: Quantiles,
    pub mem: Quantiles,
    pub cpu_request: Option<f64>,
    pub mem_request: Option<f64>,
    pub oom: Option<f64>,
    pub throttle: Option<f64>,
    pub suggested_cpu: Option<f64>,
    pub suggested_mem: Option<f64>,
}

impl ContainerRec {
    pub fn cpu_verdict(&self) -> Verdict {
        verdict(self.cpu_request, self.cpu.p95)
    }
    pub fn mem_verdict(&self) -> Verdict {
        if self.oom.unwrap_or(0.0) > 0.0 {
            return Verdict::Under;
        }
        verdict(self.mem_request, self.mem.p95)
    }
}

pub fn cpu_quantity(millicores: f64) -> String {
    format!("{}m", millicores.ceil().max(1.0) as i64)
}

pub fn mem_quantity(bytes: f64) -> String {
    let mi = (bytes / (1024.0 * 1024.0)).ceil().max(1.0) as i64;
    format!("{mi}Mi")
}

#[derive(Clone, Copy)]
pub enum PatchTarget {
    Pod,
    Workload,
}

impl PatchTarget {
    pub fn containers_path(self) -> &'static str {
        match self {
            Self::Pod => "/spec/containers",
            Self::Workload => "/spec/template/spec/containers",
        }
    }
}

pub fn patch_preview(recs: &[ContainerRec], target: PatchTarget) -> Option<String> {
    let containers: Vec<Value> = recs
        .iter()
        .filter(|r| r.suggested_cpu.is_some() || r.suggested_mem.is_some())
        .map(|r| {
            let mut requests = serde_json::Map::new();
            if let Some(cpu) = r.suggested_cpu {
                requests.insert("cpu".into(), json!(cpu_quantity(cpu)));
            }
            if let Some(mem) = r.suggested_mem {
                requests.insert("memory".into(), json!(mem_quantity(mem)));
            }
            json!({ "name": r.container, "resources": { "requests": requests } })
        })
        .collect();
    if containers.is_empty() {
        return None;
    }
    let patch = match target {
        PatchTarget::Pod => json!({"spec": {"containers": containers}}),
        PatchTarget::Workload => json!({
            "spec": { "template": { "spec": { "containers": containers } } }
        }),
    };
    serde_json::to_string_pretty(&patch).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_prometheus_vector_sample() {
        let body = r#"{"status":"success","data":{"resultType":"vector",
            "result":[{"metric":{},"value":[1700000000,"117743616"]}]}}"#;
        assert_eq!(scalar_from_query(body), Some(117743616.0));
    }

    #[test]
    fn empty_or_failed_query_is_none() {
        let empty = r#"{"status":"success","data":{"resultType":"vector","result":[]}}"#;
        assert_eq!(scalar_from_query(empty), None);
        let failed = r#"{"status":"error","error":"boom"}"#;
        assert_eq!(scalar_from_query(failed), None);
        assert_eq!(scalar_from_query("not json"), None);
    }

    #[test]
    fn suggest_applies_headroom_over_p95() {
        assert!((suggest(100.0, 15) - 115.0).abs() < 1e-6);
        assert_eq!(suggest(200.0, 0), 200.0);
    }

    #[test]
    fn verdict_classifies_against_p95() {
        assert_eq!(verdict(None, Some(100.0)), Verdict::Unset);
        assert_eq!(verdict(Some(0.0), Some(100.0)), Verdict::Unset);
        assert_eq!(verdict(Some(50.0), Some(100.0)), Verdict::Under);
        assert_eq!(verdict(Some(120.0), Some(100.0)), Verdict::Ok);
        assert_eq!(verdict(Some(500.0), Some(100.0)), Verdict::Over);
        assert_eq!(verdict(Some(500.0), None), Verdict::NoData);
    }

    #[test]
    fn oom_forces_memory_under_provisioned() {
        let rec = ContainerRec {
            container: "app".into(),
            cpu: Quantiles::default(),
            mem: Quantiles {
                p50: Some(10.0),
                p95: Some(20.0),
                p99: Some(25.0),
            },
            cpu_request: Some(100.0),
            mem_request: Some(1_000_000.0),
            oom: Some(3.0),
            throttle: Some(0.0),
            suggested_cpu: None,
            suggested_mem: Some(30.0),
        };
        assert_eq!(rec.mem_verdict(), Verdict::Under);
    }

    #[test]
    fn quantities_round_up_to_k8s_units() {
        assert_eq!(cpu_quantity(4.5), "5m");
        assert_eq!(cpu_quantity(0.1), "1m");
        assert_eq!(mem_quantity(117_743_616.0), "113Mi");
        assert_eq!(mem_quantity(1.0), "1Mi");
    }

    #[test]
    fn patch_preview_covers_containers_with_a_suggestion() {
        let recs = vec![
            ContainerRec {
                container: "app".into(),
                cpu: Quantiles::default(),
                mem: Quantiles::default(),
                cpu_request: None,
                mem_request: None,
                oom: Some(0.0),
                throttle: Some(0.0),
                suggested_cpu: Some(120.0),
                suggested_mem: Some(134_217_728.0),
            },
            ContainerRec {
                container: "sidecar".into(),
                cpu: Quantiles::default(),
                mem: Quantiles::default(),
                cpu_request: None,
                mem_request: None,
                oom: Some(0.0),
                throttle: Some(0.0),
                suggested_cpu: None,
                suggested_mem: None,
            },
        ];
        let patch = patch_preview(&recs, PatchTarget::Workload).unwrap();
        assert!(patch.contains("\"name\": \"app\""));
        assert!(patch.contains("\"cpu\": \"120m\""));
        assert!(patch.contains("\"memory\": \"128Mi\""));
        assert!(!patch.contains("sidecar"), "no-data container omitted");
        assert!(patch_preview(&[], PatchTarget::Workload).is_none());
        assert!(patch_preview(&[], PatchTarget::Pod).is_none());
    }
}
