use crate::{
    Shared,
    model::{self, Job, Queue},
    worker,
};
use anyhow::{Context, Result};
use tokio::{
    task::JoinSet,
    time::{Duration, Instant},
};

fn active(j: &Job) -> bool {
    matches!(j.status.as_str(), "running" | "cancelling")
}

// Rotate owners between starts. After a minute, let the oldest request
// drain the queue instead of continually admitting smaller jobs ahead of it.
fn choose(q: &Queue, last: &str, slots: usize, capacity: u64, used: u64, now: u64) -> Option<Job> {
    if q.values().filter(|j| active(j)).count() >= slots {
        return None;
    }
    let booked: u64 = q.values().filter(|j| active(j)).map(|j| j.vram_mib).sum();
    let room = capacity.saturating_sub(used.max(booked));
    let mut waiting = q
        .values()
        .filter(|j| j.status == "queued")
        .collect::<Vec<_>>();
    waiting.sort_by_key(|j| (j.created_at, &j.id));
    if let Some(first) = waiting.first()
        && now.saturating_sub(first.created_at) > 60
    {
        return (first.vram_mib <= room).then(|| (*first).clone());
    }
    waiting
        .into_iter()
        .filter(|j| j.vram_mib <= room)
        .min_by_key(|j| (j.owner == last, j.created_at, &j.id))
        .cloned()
}
// Observed scheduler state, never persisted in a job manifest.
#[derive(Default)]
pub struct Admission {
    last: String,
    gate: Option<&'static str>,
    observed: bool,
    used: u64,
}
pub struct QueueState<'a> {
    positions: std::collections::HashMap<&'a str, usize>,
    gate: Option<&'static str>,
    room: u64,
    oldest: Option<&'a str>,
    selected: Option<String>,
}
impl Admission {
    pub fn snapshot<'a>(&self, q: &'a Queue, slots: usize, capacity: u64) -> QueueState<'a> {
        use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
        let now = model::now();
        let mut waiting: Vec<_> = q.values().filter(|j| j.status == "queued").collect();
        waiting.sort_by_key(|j| (j.created_at, &j.id));
        let oldest = waiting
            .first()
            .filter(|j| now.saturating_sub(j.created_at) > 60)
            .map(|j| j.id.as_str());
        let mut owners: BTreeMap<&str, VecDeque<&Job>> = BTreeMap::new();
        for j in waiting {
            owners.entry(&j.owner).or_default().push_back(j);
        }
        let mut heads: BTreeSet<_> = owners
            .iter()
            .map(|(owner, jobs)| (jobs[0].created_at, jobs[0].id.as_str(), *owner))
            .collect();
        let mut positions = HashMap::new();
        let mut last = self.last.as_str();
        while let Some(&first) = heads.first() {
            // Exactly the owner rotation / oldest drain ordering used by choose,
            // assuming active jobs finish and each queued job has the full budget.
            let next = if now.saturating_sub(first.0) > 60 {
                first
            } else {
                heads
                    .iter()
                    .find(|head| head.2 != last)
                    .copied()
                    .unwrap_or(first)
            };
            heads.remove(&next);
            let jobs = owners.get_mut(next.2).unwrap();
            let job = jobs.pop_front().unwrap();
            if job.vram_mib > capacity {
                break;
            }
            positions.insert(job.id.as_str(), positions.len() + 1);
            last = next.2;
            if let Some(job) = jobs.front() {
                heads.insert((job.created_at, job.id.as_str(), next.2));
            }
        }
        let booked: u64 = q.values().filter(|j| active(j)).map(|j| j.vram_mib).sum();
        QueueState {
            positions,
            gate: if !self.observed {
                Some("scheduler_starting")
            } else {
                self.gate.or_else(|| {
                    (q.values().filter(|j| active(j)).count() >= slots).then_some("parallel_limit")
                })
            },
            room: capacity.saturating_sub(self.used.max(booked)),
            oldest,
            selected: choose(q, &self.last, slots, capacity, self.used, now).map(|j| j.id),
        }
    }
}
impl QueueState<'_> {
    pub fn annotate(&self, j: &Job, mut value: serde_json::Value) -> serde_json::Value {
        value["queue_position"] = serde_json::Value::Null;
        value["admission_wait_reason"] = serde_json::Value::Null;
        if j.status == "queued" {
            value["queue_position"] = self.positions.get(j.id.as_str()).copied().into();
            value["admission_wait_reason"] = self
                .gate
                .unwrap_or_else(|| {
                    if self.oldest.is_some_and(|id| id != j.id) {
                        "oldest_job_priority"
                    } else if j.vram_mib > self.room {
                        "gpu_memory"
                    } else if self.selected.as_deref() == Some(j.id.as_str()) {
                        "awaiting_scheduler"
                    } else {
                        "queue_priority"
                    }
                })
                .into();
        }
        value
    }
}
pub async fn recover(s: &Shared) -> Result<()> {
    for entry in std::fs::read_dir(&s.config.root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(".upload-") || name.starts_with(".purge-"))
            && let Err(e) = worker::discard(s, &entry.path()).await
        {
            eprintln!("staging cleanup: {e}");
        }
    }
    let mut q = s.queue.lock().await;
    for j in q.values_mut().filter(|j| active(j)) {
        worker::reap(&j.id).await?;
        let output = j.dir(&s.config.root).join("work/output");
        if output.exists() {
            match model::outputs(&output) {
                Ok(v) => j.outputs = v,
                Err(e) => eprintln!("cannot recover files: {e}"),
            }
        }
        j.status = if j.status == "cancelling" {
            "cancelled"
        } else {
            "failed"
        }
        .into();
        j.error = Some("worker interrupted, inspect partial files before resubmitting".into());
        j.finished_at = Some(model::now());
        j.save(&s.config.root)?;
    }
    drop(q);
    Ok(())
}

const LEASE_RETRY: Duration = Duration::from_secs(30);

async fn mark_retry(admission: &tokio::sync::Mutex<Admission>) {
    let mut state = admission.lock().await;
    state.observed = true;
    state.gate = Some("lease_retry");
}

// Only called with no running workers. Never admit work while the state of a
// previous pause is uncertain. The HTTP server can still answer and cancel jobs.
async fn restore_ml(
    admission: &tokio::sync::Mutex<Admission>,
    mut restore: impl AsyncFnMut() -> Result<()>,
    delay: Duration,
) {
    while let Err(error) = restore().await {
        eprintln!("ML restore failed, retrying: {error:#}");
        mark_retry(admission).await;
        tokio::time::sleep(delay).await;
    }
}

fn memory_ready() -> bool {
    std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|v| {
            v.lines()
                .find(|l| l.starts_with("MemAvailable:"))?
                .split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()
        })
        .is_some_and(|kb| kb >= 1536 * 1024)
}
// A few MiB of idle driver usage already fit inside the configured headroom.
fn usage(used: u64, reserve: u64) -> u64 {
    used.saturating_sub(reserve.min(64))
}

// systemd owns the runtime directory. The health checker only needs one
// signal, never access to manifests, customer files or the recovery marker.
fn heartbeat(file: &std::path::Path, paused: bool) -> std::io::Result<()> {
    if paused {
        std::fs::write(file, [])
    } else {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

pub async fn run(s: Shared) -> Result<()> {
    // Recover an interrupted pause with the API already serving requests.
    restore_ml(&s.admission, || worker::restore(&s), LEASE_RETRY).await;
    let signal = std::env::var_os("RUNTIME_DIRECTORY")
        .map(|dir| std::path::PathBuf::from(dir).join("ml.lease"));
    let mut refresh = Instant::now();
    let mut tasks = JoinSet::new();
    let mut last = String::new();
    let mut idle = Instant::now();
    let mut leased = false;
    let mut retry_at = Instant::now();
    loop {
        let (waiting, has_active) = {
            let q = s.queue.lock().await;
            (
                q.values().any(|j| j.status == "queued"),
                q.values().any(active),
            )
        };
        if has_active {
            idle = Instant::now()
        }
        // Do not hold ML offline indefinitely when an external process or
        // resource limit prevents any work from starting.
        if leased
            && !has_active
            && idle.elapsed() >= Duration::from_secs(if waiting { 120 } else { 8 })
        {
            restore_ml(&s.admission, || worker::restore(&s), LEASE_RETRY).await;
            if waiting {
                retry_at = Instant::now() + LEASE_RETRY;
            }
            leased = false;
            if let Some(file) = &signal {
                heartbeat(file, false)?;
            }
        }
        if leased && Instant::now() >= refresh {
            if let Some(file) = &signal {
                heartbeat(file, s.config.root.join("ml.lease").try_exists()?)?;
            }
            refresh = Instant::now() + Duration::from_secs(10);
        }
        match worker::gpu().await {
            Err(e) => {
                eprintln!("GPU telemetry unavailable: {e}");
                *s.metrics.lock().await = serde_json::json!({"error":"GPU telemetry unavailable"});
                let mut admission = s.admission.lock().await;
                admission.observed = true;
                admission.gate = Some("gpu_telemetry_unavailable");
            }
            Ok(gpu) => {
                if waiting
                    && !leased
                    && Instant::now() >= retry_at
                    && memory_ready()
                    && gpu.temperature < 84
                    && model::free_space(&s.config.root)? >= 2 * model::GIB
                {
                    if let Err(error) = worker::lease(&s).await {
                        eprintln!("GPU handoff failed, keeping jobs queued: {error:#}");
                        mark_retry(&s.admission).await;
                        // A failed stop may still have written the recovery marker.
                        // Restore only a worker this daemon attempted to pause.
                        restore_ml(&s.admission, || worker::restore(&s), LEASE_RETRY).await;
                        retry_at = Instant::now() + LEASE_RETRY;
                        continue;
                    }
                    leased = true;
                    refresh = Instant::now();
                    idle = Instant::now();
                    // Refresh telemetry and queue state after the blocking handoff.
                    continue;
                }
                *s.metrics.lock().await = serde_json::to_value(&gpu)?;
                let mut q = s.queue.lock().await;
                for j in q.values_mut().filter(|j| active(j)) {
                    j.max_gpu_pct = j.max_gpu_pct.max(gpu.utilization);
                    j.max_gpu_memory_mib = j.max_gpu_memory_mib.max(gpu.used);
                }
                let memory_ok = memory_ready();
                let disk_ok = if waiting && leased && memory_ok && gpu.temperature < 84 {
                    model::free_space(&s.config.root)? >= 2 * model::GIB
                } else {
                    model::free_space(&s.config.root).is_ok_and(|bytes| bytes >= 2 * model::GIB)
                };
                let mut admission = s.admission.lock().await;
                admission.observed = true;
                admission.used = usage(gpu.used, s.config.reserve_mib);
                admission.gate = if !memory_ok {
                    Some("host_memory")
                } else if gpu.temperature >= 84 {
                    Some("gpu_temperature")
                } else if !disk_ok {
                    Some("disk_space")
                } else if !leased && Instant::now() < retry_at {
                    Some("lease_retry")
                } else if !leased {
                    Some("awaiting_lease")
                } else {
                    None
                };
                if waiting
                    && leased
                    && memory_ok
                    && gpu.temperature < 84
                    && disk_ok
                    && let Some(mut j) = choose(
                        &q,
                        &last,
                        s.config.parallel,
                        s.capacity,
                        usage(gpu.used, s.config.reserve_mib),
                        model::now(),
                    )
                {
                    j.started_at = Some(model::now());
                    j.status = "running".into();
                    j.save(&s.config.root)?;
                    last = j.owner.clone();
                    admission.last = last.clone();
                    q.insert(j.id.clone(), j.clone());
                    eprintln!(
                        "starting {} {} with {} workers, reserving {} MiB",
                        j.id, j.kind, j.workers, j.vram_mib
                    );
                    tasks.spawn(worker::run(s.clone(), j));
                    idle = Instant::now();
                    continue;
                }
            }
        }
        let interval = if has_active || waiting || leased {
            800
        } else {
            8000
        };
        tokio::select! {
         _=s.wake.notified()=>{},
         Some(r)=tasks.join_next(),if !tasks.is_empty()=>r.context("worker task panicked")??,
         _=tokio::time::sleep(Duration::from_millis(interval))=>{},
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn restore_failure_keeps_queue_status_readable_until_retry() {
        let admission = tokio::sync::Mutex::new(Admission::default());
        let mut jobs = queue();
        jobs.retain(|_, j| j.status == "queued");
        let mut attempts = 0;
        restore_ml(
            &admission,
            async || {
                attempts += 1;
                if attempts == 1 {
                    anyhow::bail!("temporary systemd failure");
                }
                let state = admission.try_lock().expect("restore held admission lock");
                let snapshot = state.snapshot(&jobs, 3, 7500);
                for job in jobs.values() {
                    let result = snapshot.annotate(job, serde_json::json!({}));
                    assert_eq!(result["admission_wait_reason"], "lease_retry");
                    assert!(result["queue_position"].is_number());
                }
                Ok(())
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(attempts, 2);
    }

    #[test]
    fn only_a_managed_pause_has_a_heartbeat() {
        let path =
            std::env::temp_dir().join(format!("atlas-signal-{:032x}", rand::random::<u128>()));
        heartbeat(&path, false).unwrap();
        assert!(!path.exists());
        heartbeat(&path, true).unwrap();
        heartbeat(&path, true).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        heartbeat(&path, false).unwrap();
        assert!(!path.exists());
    }
    fn queue() -> Queue {
        let mut q = Queue::new();
        for (id, owner, cost, state) in [
            (1, "a", 2000, "running"),
            (2, "a", 4000, "queued"),
            (3, "b", 2000, "queued"),
        ] {
            let mut j = Job::create(
                format!("{id:032x}"),
                owner.into(),
                &serde_json::json!({"kind":"ffmpeg","vram_mib":cost}),
                None,
                7500,
            )
            .unwrap();
            j.created_at = id;
            j.status = state.into();
            q.insert(j.id.clone(), j);
        }
        q
    }
    #[test]
    fn idle_device_accepts_a_full_budget() {
        let mut q = queue();
        q.retain(|_, j| j.owner == "b");
        q.values_mut().next().unwrap().vram_mib = 7500;
        assert!(choose(&q, "a", 1, 7500, usage(2, 512), 10).is_some());
        assert!(choose(&q, "a", 1, 7500, usage(400, 512), 10).is_none());
        assert_eq!(usage(2, 0), 2);
    }
    #[test]
    fn owner_queue_state_tracks_admission_without_identities() {
        let mut q = queue();
        let mut admission = Admission {
            last: "a".into(),
            observed: true,
            used: 0,
            gate: None,
        };
        // Use fresh timestamps so owner rotation applies rather than drain mode.
        for j in q.values_mut() {
            j.created_at = model::now();
        }
        let a = q
            .values()
            .find(|j| j.status == "queued" && j.owner == "a")
            .unwrap();
        let b = q.values().find(|j| j.owner == "b").unwrap();
        let state = |admission: &Admission, j: &Job, slots| {
            admission
                .snapshot(&q, slots, 7500)
                .annotate(j, serde_json::json!({}))
        };
        assert_eq!(state(&admission, b, 3)["queue_position"], 1);
        assert_eq!(state(&admission, a, 3)["queue_position"], 2);
        assert_eq!(
            state(&admission, b, 1)["admission_wait_reason"],
            "parallel_limit"
        );
        assert_eq!(
            state(&admission, b, 3)["admission_wait_reason"],
            "awaiting_scheduler"
        );
        assert_eq!(
            state(&admission, a, 3)["admission_wait_reason"],
            "queue_priority"
        );
        admission.used = 6200;
        assert_eq!(
            state(&admission, b, 3)["admission_wait_reason"],
            "gpu_memory"
        );
        admission.gate = Some("gpu_temperature");
        let value = state(&admission, b, 3);
        assert_eq!(value["admission_wait_reason"], "gpu_temperature");
        assert_eq!(value.as_object().unwrap().len(), 2);
        let running = q.values().find(|j| active(j)).unwrap();
        assert!(state(&admission, running, 3)["queue_position"].is_null());
        assert!(state(&admission, running, 3)["admission_wait_reason"].is_null());
    }

    #[test]
    fn positions_match_scheduler_and_scale_to_large_queues() {
        let mut q = queue();
        q.retain(|_, j| j.status == "queued");
        for now in [10, 90] {
            let admission = Admission {
                last: "a".into(),
                observed: true,
                ..Default::default()
            };
            // Shift timestamps relative to the real clock for snapshot's aging rule.
            for j in q.values_mut() {
                j.created_at = model::now().saturating_sub(now - j.id.parse::<u64>().unwrap_or(1));
            }
            let state = admission.snapshot(&q, 3, 7500);
            let mut pending = q.clone();
            let mut last = "a".to_string();
            let mut position = 1;
            while let Some(j) = choose(&pending, &last, 3, 7500, 0, model::now()) {
                assert_eq!(state.positions[j.id.as_str()], position);
                pending.remove(&j.id);
                last = j.owner;
                position += 1;
            }
        }
        let template = q.values().next().unwrap().clone();
        q.clear();
        for n in 0..20_000 {
            let mut j = template.clone();
            j.id = format!("{n:032x}");
            j.owner = format!("owner-{}", n % 100);
            j.created_at = model::now();
            q.insert(j.id.clone(), j);
        }
        let state = Admission::default().snapshot(&q, 3, 7500);
        assert_eq!(state.positions.len(), 20_000);
        let unique: std::collections::BTreeSet<_> = state.positions.values().copied().collect();
        assert_eq!(
            unique.into_iter().collect::<Vec<_>>(),
            (1..=20_000).collect::<Vec<_>>()
        );
    }

    #[test]
    fn scheduling() {
        let q = queue();
        assert!(choose(&q, "a", 1, 7500, 0, 10).is_none());
        assert!(choose(&q, "a", 3, 7500, 6200, 10).is_none());
        assert_eq!(choose(&q, "a", 3, 7500, 2000, 10).unwrap().owner, "b");
        assert!(choose(&q, "a", 3, 7500, 4000, 90).is_none());
        assert_eq!(choose(&q, "a", 3, 7500, 2000, 90).unwrap().owner, "a");
    }
}
