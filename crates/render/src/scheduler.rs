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
    worker::restore(s).await?;
    Ok(())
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
            if waiting {
                retry_at = Instant::now() + Duration::from_secs(30);
            }
            worker::restore(&s).await?;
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
            }
            Ok(mut gpu) => {
                if waiting
                    && !leased
                    && Instant::now() >= retry_at
                    && memory_ready()
                    && gpu.temperature < 84
                    && model::free_space(&s.config.root)? >= 2 * model::GIB
                {
                    worker::lease(&s).await?;
                    leased = true;
                    refresh = Instant::now();
                    idle = Instant::now();
                    gpu = worker::gpu().await?;
                }
                *s.metrics.lock().await = serde_json::to_value(&gpu)?;
                let mut q = s.queue.lock().await;
                for j in q.values_mut().filter(|j| active(j)) {
                    j.max_gpu_pct = j.max_gpu_pct.max(gpu.utilization);
                    j.max_gpu_memory_mib = j.max_gpu_memory_mib.max(gpu.used);
                }
                if waiting
                    && leased
                    && memory_ready()
                    && gpu.temperature < 84
                    && model::free_space(&s.config.root)? >= 2 * model::GIB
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
    fn scheduling() {
        let q = queue();
        assert!(choose(&q, "a", 1, 7500, 0, 10).is_none());
        assert!(choose(&q, "a", 3, 7500, 6200, 10).is_none());
        assert_eq!(choose(&q, "a", 3, 7500, 2000, 10).unwrap().owner, "b");
        assert!(choose(&q, "a", 3, 7500, 4000, 90).is_none());
        assert_eq!(choose(&q, "a", 3, 7500, 2000, 90).unwrap().owner, "a");
    }
}
