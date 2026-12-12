//! What each run did, sent where the fleet's numbers already go: one trace
//! per run (a `TkRun` span with a span per job) and a handful of gauges,
//! over OTLP/HTTP JSON to the machine's collector, which passes traces on
//! to Tempo and metrics to Prometheus. Each run is also kept as JSON under
//! the state directory, so nothing is lost while the collector is down.
//!
//! Best effort throughout: a run never fails, or waits more than a couple
//! of seconds, for its telemetry.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::run::{Report, TraceEntry};

/// What the caller knows about the run beyond its report.
pub struct Run<'a> {
    /// `build` or `stream`.
    pub cmd: &'a str,
    /// Why it ran, from `TRISKAIDEKAPHILE_PURPOSE` (`deploy` from nixconf's
    /// `just deploy`), else `adhoc`. A label, so a few values only.
    pub purpose: String,
    /// When the process started: a stream run's evaluation is in its wall
    /// time, a batch run's planning too.
    pub started: SystemTime,
    pub ended: SystemTime,
    /// The executors, and whether each answered at the start.
    pub executors: Vec<(String, bool)>,
    /// Derivations planned, all kinds.
    pub planned: usize,
    pub history: Option<&'a crate::record::HistoryRead>,
}

impl Run<'_> {
    pub fn purpose_from_env() -> String {
        std::env::var("TRISKAIDEKAPHILE_PURPOSE")
            .ok()
            .filter(|p| !p.is_empty() && p.len() <= 32)
            .unwrap_or_else(|| "adhoc".into())
    }
}

/// Where OTLP goes: `OTEL_EXPORTER_OTLP_ENDPOINT`, else the collector every
/// fleet machine runs on 127.0.0.1:4318. None when `OTEL_SDK_DISABLED`.
fn endpoint() -> Option<String> {
    if std::env::var("OTEL_SDK_DISABLED").is_ok_and(|v| v.eq_ignore_ascii_case("true")) {
        return None;
    }
    let e = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|e| !e.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:4318".into());
    Some(e.trim_end_matches('/').to_string())
}

/// Sends the run's trace and metrics, and keeps it on disk. Says what
/// failed on stderr and carries on.
pub fn export(run: &Run, report: &Report) {
    let ids = Ids::new(run.started);
    if let Some(dir) = runs_dir()
        && let Err(e) = keep(&dir, run, report, &ids)
    {
        eprintln!(
            "triskaidekaphile: keeping the run in {}: {e}",
            dir.display()
        );
    }
    let Some(base) = endpoint() else { return };
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(1))
        .timeout(Duration::from_secs(3))
        .build();
    for (path, body) in [
        ("v1/traces", traces(run, report, &ids)),
        ("v1/metrics", metrics(run, report)),
    ] {
        let url = format!("{base}/{path}");
        if let Err(e) = agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
        {
            eprintln!("triskaidekaphile: sending telemetry to {url}: {e}");
        }
    }
}

/// `$XDG_STATE_HOME/triskaidekaphile/runs`.
fn runs_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("triskaidekaphile/runs"))
}

/// How many runs are kept on disk; the oldest go first.
const KEEP_RUNS: usize = 500;

fn keep(dir: &std::path::Path, run: &Run, report: &Report, ids: &Ids) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let name = format!("{}-{}.json", unix_s(run.started), run.cmd);
    let mut doc = serde_json::to_value(report.record(run.history)).expect("plain data");
    doc["trace_id"] = json!(ids.trace);
    doc["summary"] = summary(run, report);
    if let Some(h) = run.history {
        keep_history(&dir.join("history"), h)?;
    }
    std::fs::write(
        dir.join(name),
        serde_json::to_vec(&doc).expect("plain data"),
    )?;
    let mut old: Vec<_> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    if old.len() > KEEP_RUNS {
        old.sort();
        for p in &old[..old.len() - KEEP_RUNS] {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

/// How many history files read by runs are kept; the least recently read
/// go first.
const KEEP_HISTORIES: usize = 50;

/// The history a run read, under its digest, which the run's record names.
fn keep_history(dir: &std::path::Path, h: &crate::record::HistoryRead) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let p = dir.join(format!("{}.json", h.sha256));
    if p.exists() {
        // read again: it is as recent as this run
        std::fs::File::options()
            .append(true)
            .open(&p)?
            .set_modified(SystemTime::now())?;
    } else {
        let tmp = p.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, &h.bytes)?;
        std::fs::rename(tmp, &p)?;
    }
    let mut old: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    if old.len() > KEEP_HISTORIES {
        old.sort();
        for (_, p) in &old[..old.len() - KEEP_HISTORIES] {
            let _ = std::fs::remove_file(p);
        }
    }
    Ok(())
}

fn unix_s(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn unix_ns(t: SystemTime) -> String {
    t.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string()
}

/// The run's trace id and its spans' ids: unique enough without a random
/// number source, from the start time and the pid.
struct Ids {
    trace: String,
    seed: u64,
}

impl Ids {
    fn new(started: SystemTime) -> Ids {
        let ns = started
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let seed = mix(ns ^ (u64::from(std::process::id()) << 32));
        Ids {
            trace: format!("{:016x}{:016x}", seed, mix(seed)),
            seed,
        }
    }

    /// Span `i`'s id; 0 is the run's own span.
    fn span(&self, i: usize) -> String {
        format!("{:016x}", mix(self.seed ^ (i as u64 + 1)))
    }
}

/// splitmix64's finaliser.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn kv(key: &str, v: Value) -> Value {
    let value = match v {
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Number(n) if n.is_f64() => json!({ "doubleValue": n }),
        Value::Number(n) => json!({ "intValue": n.to_string() }),
        Value::String(s) => json!({ "stringValue": s }),
        other => json!({ "stringValue": other.to_string() }),
    };
    json!({ "key": key, "value": value })
}

fn resource() -> Value {
    json!({ "attributes": [kv("service.name", json!("triskaidekaphile"))] })
}

/// Span names: CamelCase, as nixconf's Tempo keeps span metrics only for
/// bounded names of that shape.
fn span_name(class: &str) -> &'static str {
    match class {
        "build" => "TkBuild",
        "fetch" => "TkFetch",
        "substitute" => "TkSubstitute",
        "import" => "TkImport",
        "prefetch" => "TkPrefetch",
        _ => "TkJob",
    }
}

fn traces(run: &Run, report: &Report, ids: &Ids) -> Value {
    // job times are seconds since the driver's start, which is the end
    // less its wall time
    let t0 = run.ended.checked_sub(report.wall).unwrap_or(run.started);
    let at = |s: f64| t0 + Duration::from_secs_f64(s.max(0.0));
    let root = ids.span(0);
    let mut spans = vec![json!({
        "traceId": ids.trace,
        "spanId": root,
        "name": "TkRun",
        "kind": 1,
        "startTimeUnixNano": unix_ns(run.started),
        "endTimeUnixNano": unix_ns(run.ended),
        "attributes": summary_attributes(run, report),
        "status": { "code": if report.failed.is_empty() { 1 } else { 2 } },
    })];
    for (i, j) in report.trace.iter().enumerate() {
        spans.push(json!({
            "traceId": ids.trace,
            "spanId": ids.span(i + 1),
            "parentSpanId": root,
            "name": span_name(j.class),
            "kind": 1,
            "startTimeUnixNano": unix_ns(at(j.start_s)),
            "endTimeUnixNano": unix_ns(at(j.end_s)),
            "attributes": job_attributes(j),
            "status": { "code": if j.ok { 1 } else { 2 } },
        }));
    }
    json!({ "resourceSpans": [{
        "resource": resource(),
        "scopeSpans": [{ "scope": { "name": "triskaidekaphile" }, "spans": spans }],
    }]})
}

fn job_attributes(j: &TraceEntry) -> Vec<Value> {
    let mut a = vec![
        kv("tk.drv", json!(j.name)),
        kv("tk.pname", json!(j.pname)),
        kv("tk.class", json!(j.class)),
        kv("tk.executor", json!(j.executor)),
        kv("tk.expected_s", json!(j.expected_s)),
        kv("tk.stage_s", json!(j.stage_s)),
        kv("tk.staged_paths", json!(j.staged_paths)),
        kv("tk.charge_cpu_milli", json!(j.charge_cpu_milli)),
        kv("tk.raced", json!(j.raced)),
        kv("tk.cancelled", json!(j.cancelled)),
    ];
    for (k, v) in [
        ("tk.cpu_s", j.cpu_s),
        ("tk.peak_mem_mb", j.peak_mem_mb),
        ("tk.io_mb", j.io_mb),
    ] {
        if let Some(v) = v {
            a.push(kv(k, json!(v)));
        }
    }
    a
}

fn summary_attributes(run: &Run, report: &Report) -> Vec<Value> {
    let s = summary(run, report);
    s.as_object()
        .expect("an object")
        .iter()
        .filter(|(_, v)| !v.is_object() && !v.is_array())
        .map(|(k, v)| kv(&format!("tk.{k}"), v.clone()))
        .collect()
}

/// The run in numbers, for the kept file and the root span.
fn summary(run: &Run, report: &Report) -> Value {
    let total = run.ended.duration_since(run.started).unwrap_or_default();
    let first_start = report
        .trace
        .iter()
        .map(|j| j.start_s)
        .fold(f64::INFINITY, f64::min);
    json!({
        "cmd": run.cmd,
        "purpose": run.purpose,
        "ok": report.failed.is_empty(),
        "total_s": total.as_secs_f64(),
        "wall_s": report.wall.as_secs_f64(),
        "before_jobs_s": (total.as_secs_f64() - report.wall.as_secs_f64()).max(0.0),
        "first_job_s": if first_start.is_finite() { first_start } else { 0.0 },
        "planned": run.planned,
        "jobs": report.trace.len(),
        "failed": report.failed.len(),
        "skipped": report.skipped,
        "unwanted": report.unwanted,
        "requeued": report.requeued,
        "races": report.races,
        "races_won": report.races_won,
        "withdrawn": report.withdrawn,
        "return_home_paths": report.return_home.copied,
        "return_home_s": report.return_home.took.as_secs_f64(),
        "executors": run.executors.iter().map(|(n, r)| json!({ "name": n, "reached": r })).collect::<Vec<_>>(),
        "lost": report.lost,
        "joined": report.joined,
        "failures": report.failed.iter().map(|(w, why)| json!({ "what": w, "why": why.lines().next().unwrap_or("") })).collect::<Vec<_>>(),
    })
}

/// Per kind and executor: jobs, their seconds, and what they were expected
/// to take.
#[derive(Default)]
struct Sums {
    jobs: u64,
    seconds: f64,
    expected: f64,
    stage: f64,
    cpu: f64,
}

fn metrics(run: &Run, report: &Report) -> Value {
    let now = unix_ns(run.ended);
    let start = unix_ns(run.started);
    let base = [
        kv("cmd", json!(run.cmd)),
        kv("purpose", json!(run.purpose)),
        kv(
            "ok",
            json!(if report.failed.is_empty() {
                "true"
            } else {
                "false"
            }),
        ),
    ];
    let gauge = |name: &str, unit: &str, desc: &str, points: Vec<(Vec<Value>, f64)>| {
        json!({
            "name": name,
            "unit": unit,
            "description": desc,
            "gauge": { "dataPoints": points.into_iter().map(|(attrs, v)| json!({
                "attributes": base.iter().cloned().chain(attrs).collect::<Vec<_>>(),
                "startTimeUnixNano": start,
                "timeUnixNano": now,
                "asDouble": v,
            })).collect::<Vec<_>>() },
        })
    };
    let s = summary(run, report);
    let num = |k: &str| s[k].as_f64().unwrap_or(0.0);
    let mut by: BTreeMap<(&str, &str), Sums> = BTreeMap::new();
    for j in &report.trace {
        let e = by.entry((j.class, j.executor.as_str())).or_default();
        e.jobs += 1;
        e.seconds += j.end_s - j.start_s;
        e.expected += j.expected_s;
        e.stage += j.stage_s;
        e.cpu += j.cpu_s.unwrap_or(0.0);
    }
    let per = |f: fn(&Sums) -> f64| {
        by.iter()
            .map(|((class, exec), s)| {
                (
                    vec![kv("class", json!(class)), kv("executor", json!(exec))],
                    f(s),
                )
            })
            .collect::<Vec<_>>()
    };
    let metrics = vec![
        gauge(
            "tk.run.duration",
            "s",
            "The whole run, from the process's start: evaluation (stream) and planning included",
            vec![(vec![], num("total_s"))],
        ),
        gauge(
            "tk.run.jobs.duration",
            "s",
            "From the first job's start to the last one's end and the outputs home",
            vec![(vec![], num("wall_s"))],
        ),
        gauge(
            "tk.run.before_jobs",
            "s",
            "From the process's start to the driver's: describing machines, planning, the evaluation's head start",
            vec![(vec![], num("before_jobs_s"))],
        ),
        gauge(
            "tk.run.first_job",
            "s",
            "From the driver's start to its first job's",
            vec![(vec![], num("first_job_s"))],
        ),
        gauge(
            "tk.run.planned",
            "{derivation}",
            "Derivations planned",
            vec![(vec![], num("planned"))],
        ),
        gauge(
            "tk.run.failed",
            "{job}",
            "Jobs that failed",
            vec![(vec![], num("failed"))],
        ),
        gauge(
            "tk.run.requeued",
            "{job}",
            "Jobs placed again after their connection broke",
            vec![(vec![], num("requeued"))],
        ),
        gauge(
            "tk.run.executors",
            "{executor}",
            "Executors by what happened to them",
            vec![
                (
                    vec![kv("state", json!("reached"))],
                    run.executors.iter().filter(|(_, r)| *r).count() as f64,
                ),
                (
                    vec![kv("state", json!("away"))],
                    run.executors.iter().filter(|(_, r)| !*r).count() as f64,
                ),
                (
                    vec![kv("state", json!("joined"))],
                    report.joined.len() as f64,
                ),
                (vec![kv("state", json!("lost"))], report.lost.len() as f64),
            ],
        ),
        gauge(
            "tk.run.class.jobs",
            "{job}",
            "Jobs per kind and executor",
            per(|s| s.jobs as f64),
        ),
        gauge(
            "tk.run.class.duration",
            "s",
            "Summed job time per kind and executor",
            per(|s| s.seconds),
        ),
        gauge(
            "tk.run.class.expected",
            "s",
            "Summed expected job time per kind and executor: against the actual, how far off the estimates were",
            per(|s| s.expected),
        ),
        gauge(
            "tk.run.class.stage",
            "s",
            "Summed time getting inputs onto the executor, per kind and executor",
            per(|s| s.stage),
        ),
        gauge(
            "tk.run.class.cpu",
            "s",
            "Summed cpu time per kind and executor, where the daemon reported it",
            per(|s| s.cpu),
        ),
    ];
    json!({ "resourceMetrics": [{
        "resource": resource(),
        "scopeMetrics": [{ "scope": { "name": "triskaidekaphile" }, "metrics": metrics }],
    }]})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(class: &'static str, start: f64, end: f64) -> TraceEntry {
        TraceEntry {
            node: 0,
            ticket: 0,
            name: "hello-2.12".into(),
            pname: "hello".into(),
            class,
            executor: "daemon".into(),
            on: 0,
            start_s: start,
            end_s: end,
            stage_s: 0.5,
            staged_paths: 3,
            copied_bytes: 0,
            cpu_s: Some(4.0),
            peak_mem_mb: None,
            io_mb: None,
            io_ops: None,
            measured_by: Some("daemon"),
            charge_cpu_milli: 1000,
            charge_mem_mb: 100,
            expected_s: 2.0,
            lane: "cpu",
            source: "prior",
            crowd_start: 1.0,
            crowd_end: 1.0,
            ok: true,
            raced: false,
            cancelled: false,
        }
    }

    fn sample() -> (Run<'static>, Report) {
        let started = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let report = Report {
            trace: vec![job("build", 1.0, 4.0), job("substitute", 0.0, 1.0)],
            wall: Duration::from_secs(5),
            ..Report::default()
        };
        let run = Run {
            cmd: "stream",
            purpose: "deploy".into(),
            started,
            ended: started + Duration::from_secs(12),
            executors: vec![("daemon".into(), true), ("ssh-ng://mars".into(), false)],
            planned: 40,
            history: None,
        };
        (run, report)
    }

    #[test]
    fn a_run_keeps_the_history_it_read_under_its_digest() {
        let dir = std::env::temp_dir().join(format!("tk-keep-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let h = crate::record::HistoryRead::of(b"{\"version\": 2}".to_vec());
        keep_history(&dir, &h).unwrap();
        keep_history(&dir, &h).unwrap();
        let kept: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(kept, [format!("{}.json", h.sha256)]);
        assert_eq!(
            std::fs::read(dir.join(&kept[0])).unwrap(),
            b"{\"version\": 2}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_span_per_job_under_the_run() {
        let (run, report) = sample();
        let ids = Ids::new(run.started);
        let t = traces(&run, &report, &ids);
        let spans = t["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap();
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0]["name"], "TkRun");
        assert_eq!(spans[1]["name"], "TkBuild");
        assert_eq!(spans[1]["parentSpanId"], spans[0]["spanId"]);
        assert_eq!(spans[0]["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(spans[1]["spanId"].as_str().unwrap().len(), 16);
        assert_ne!(spans[1]["spanId"], spans[2]["spanId"]);
        // the driver started 5 s before the end, the build 1 s after that
        let start: u128 = spans[1]["startTimeUnixNano"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(start, (1_800_000_000u128 + 7 + 1) * 1_000_000_000);
    }

    #[test]
    fn gauges_for_the_run_and_per_kind() {
        let (run, report) = sample();
        let m = metrics(&run, &report);
        let ms = m["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
            .as_array()
            .unwrap();
        let get = |n: &str| ms.iter().find(|x| x["name"] == n).unwrap();
        assert_eq!(
            get("tk.run.duration")["gauge"]["dataPoints"][0]["asDouble"],
            12.0
        );
        assert_eq!(
            get("tk.run.before_jobs")["gauge"]["dataPoints"][0]["asDouble"],
            7.0
        );
        let per = get("tk.run.class.duration")["gauge"]["dataPoints"]
            .as_array()
            .unwrap();
        assert_eq!(per.len(), 2);
        let away = &get("tk.run.executors")["gauge"]["dataPoints"][1];
        assert_eq!(away["asDouble"], 1.0);
    }
}
