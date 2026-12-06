use chrono::Utc;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

struct Registry {
    jobs: HashMap<String, Value>,
    running: HashSet<String>,
}

static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();

fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| {
        Mutex::new(Registry {
            jobs: HashMap::new(),
            running: HashSet::new(),
        })
    })
}

fn envelope(job: &str, running: bool) -> Value {
    json!({
        "running": running,
        "current": 0,
        "total": 0,
        "current_file": Value::Null,
        "error": Value::Null,
        "started_at": if running { json!(Utc::now().to_rfc3339()) } else { Value::Null },
        "finished_at": Value::Null,
        "result": Value::Null,
        "job": job,
    })
}

/// A lightweight, cloneable reference to a registered running job. Maintenance
/// functions use it to publish progress from inside a spawned task.
#[derive(Clone)]
pub struct JobHandle {
    job: String,
}

impl JobHandle {
    pub fn job(&self) -> &str {
        &self.job
    }

    pub fn progress(&self, current: i64, total: i64, current_file: Option<&str>, stats: Value) {
        progress(&self.job, current, total, current_file, stats);
    }
}

/// Reserve a job slot. Returns `None` when this job — or one of the jobs it is
/// mutually exclusive with — is already running.
pub fn try_start(job: &str, exclusive_with: &[&str]) -> Option<JobHandle> {
    let mut guard = registry().lock().ok()?;
    if guard.running.contains(job)
        || exclusive_with
            .iter()
            .any(|other| guard.running.contains(*other))
    {
        return None;
    }
    guard.running.insert(job.to_owned());
    guard.jobs.insert(job.to_owned(), envelope(job, true));
    Some(JobHandle {
        job: job.to_owned(),
    })
}

#[allow(dead_code)]
pub fn is_running(job: &str) -> bool {
    registry()
        .lock()
        .map(|guard| guard.running.contains(job))
        .unwrap_or(false)
}

/// Publish a checkpoint. Arbitrary counters (`generated`, `hashed`, ...) are
/// merged at the top level of the status envelope so the admin UI can render
/// live progress without a second endpoint.
pub fn progress(job: &str, current: i64, total: i64, current_file: Option<&str>, stats: Value) {
    let Ok(mut guard) = registry().lock() else {
        return;
    };
    let status = guard
        .jobs
        .entry(job.to_owned())
        .or_insert_with(|| envelope(job, true));
    if let Some(object) = status.as_object_mut() {
        object.insert("running".into(), json!(true));
        object.insert("current".into(), json!(current));
        object.insert("total".into(), json!(total));
        object.insert(
            "current_file".into(),
            current_file.map(|file| json!(file)).unwrap_or(Value::Null),
        );
        if let Some(extra) = stats.as_object() {
            for (key, value) in extra {
                object.insert(key.clone(), value.clone());
            }
        }
    }
}

pub fn finish(job: &str, result: Value) {
    let Ok(mut guard) = registry().lock() else {
        return;
    };
    guard.running.remove(job);
    let status = guard
        .jobs
        .entry(job.to_owned())
        .or_insert_with(|| envelope(job, false));
    if let Some(object) = status.as_object_mut() {
        object.insert("running".into(), json!(false));
        object.insert("result".into(), result);
        object.insert("finished_at".into(), json!(Utc::now().to_rfc3339()));
        object.insert("current_file".into(), Value::Null);
    }
}

pub fn fail(job: &str, error: &str) {
    let Ok(mut guard) = registry().lock() else {
        return;
    };
    guard.running.remove(job);
    let status = guard
        .jobs
        .entry(job.to_owned())
        .or_insert_with(|| envelope(job, false));
    if let Some(object) = status.as_object_mut() {
        object.insert("running".into(), json!(false));
        object.insert("error".into(), json!(error));
        object.insert("finished_at".into(), json!(Utc::now().to_rfc3339()));
        object.insert("current_file".into(), Value::Null);
    }
}

/// Legacy helper used by synchronous jobs and tests.
#[allow(dead_code)]
pub fn set(job: &str, result: Value) {
    if let Ok(mut guard) = registry().lock() {
        guard.running.remove(job);
        guard.jobs.insert(
            job.to_owned(),
            json!({ "running": false, "result": result }),
        );
    }
}

pub fn get(job: &str) -> Option<Value> {
    registry()
        .lock()
        .ok()
        .and_then(|guard| guard.jobs.get(job).cloned())
}

pub fn all() -> Value {
    let map = registry().lock().ok();
    let mut jobs = serde_json::Map::new();
    if let Some(guard) = map {
        for (name, status) in &guard.jobs {
            let mut summary = status.clone();
            summary
                .as_object_mut()
                .and_then(|object| object.remove("result"));
            jobs.insert(name.clone(), summary);
        }
    }
    json!(jobs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_lifecycle_tracks_running_progress_and_result() {
        let job = format!("lifecycle_{}", uuid::Uuid::new_v4());
        assert!(try_start(&job, &[]).is_some());
        assert!(is_running(&job));
        assert!(try_start(&job, &[]).is_none());

        progress(&job, 2, 5, Some("a.png"), json!({ "generated": 2 }));
        let status = get(&job).unwrap();
        assert_eq!(status["running"], true);
        assert_eq!(status["current"], 2);
        assert_eq!(status["total"], 5);
        assert_eq!(status["current_file"], "a.png");
        assert_eq!(status["generated"], 2);

        finish(&job, json!({ "generated": 5 }));
        let status = get(&job).unwrap();
        assert_eq!(status["running"], false);
        assert_eq!(status["result"]["generated"], 5);
        assert!(status["finished_at"].is_string());
        assert!(!is_running(&job));
    }

    #[test]
    fn exclusive_jobs_cannot_overlap() {
        let first = format!("first_{}", uuid::Uuid::new_v4());
        let second = format!("second_{}", uuid::Uuid::new_v4());
        let handle = try_start(&first, &[]).unwrap();
        assert!(try_start(&second, &[handle.job()]).is_none());
        finish(handle.job(), json!({}));
        assert!(try_start(&second, &[handle.job()]).is_some());
    }
}
