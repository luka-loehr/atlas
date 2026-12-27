use crate::{
    Shared,
    model::{self, Job},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    fs::OpenOptions,
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::mpsc,
    time::{Instant, timeout},
};

#[derive(Serialize, Clone, Debug)]
pub struct Gpu {
    pub total: u64,
    pub used: u64,
    pub utilization: u64,
    pub power_w: f64,
    pub temperature: u64,
    pub encoder_pct: u64,
}

pub async fn gpu() -> Result<Gpu> {
    let r=timeout(Duration::from_secs(5),Command::new("nvidia-smi").args(["-i","0","--query-gpu=memory.total,memory.used,utilization.gpu,power.draw,temperature.gpu,utilization.encoder","--format=csv,noheader,nounits"]).kill_on_drop(true).output()).await??;
    ensure!(r.status.success(), "nvidia-smi failed");
    let raw = String::from_utf8(r.stdout)?;
    let fields = raw.trim().split(',').map(str::trim).collect::<Vec<_>>();
    ensure!(fields.len() == 6, "incomplete device metrics");
    Ok(Gpu {
        total: fields[0].parse()?,
        used: fields[1].parse()?,
        utilization: fields[2].parse()?,
        power_w: fields[3].parse().unwrap_or_default(),
        temperature: fields[4].parse()?,
        encoder_pct: fields[5].parse().unwrap_or_default(),
    })
}

pub async fn systemctl(verb: &str) -> Result<()> {
    let status = timeout(
        Duration::from_secs(110),
        Command::new("systemctl")
            .args(["--no-ask-password", verb, "atlas-ml.service"])
            .kill_on_drop(true)
            .status(),
    )
    .await??;
    ensure!(status.success(), "atlas-ml {verb} failed");
    Ok(())
}
pub async fn ml_state() -> Result<String> {
    let output = timeout(
        Duration::from_secs(5),
        Command::new("systemctl")
            .args([
                "show",
                "--property=ActiveState",
                "--value",
                "atlas-ml.service",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(output.status.success(), "cannot read ML state");
    Ok(String::from_utf8(output.stdout)?.trim().into())
}
pub async fn lease(s: &Shared) -> Result<()> {
    if !s.config.manage_ml {
        return Ok(());
    }
    match ml_state().await?.as_str() {
        "active" => {
            let marker = s.config.root.join("ml.lease");
            std::fs::write(&marker, b"restore\n")?;
            std::fs::File::open(&marker)?.sync_all()?;
            systemctl("stop").await?;
            ensure!(ml_state().await? == "inactive", "ML did not yield GPU");
            eprintln!("atlas-ml yielded the GPU");
        }
        "inactive" => {}
        _ => bail!("ML is changing state or failed"),
    }
    Ok(())
}
pub async fn restore(s: &Shared) -> Result<()> {
    let marker = s.config.root.join("ml.lease");
    if marker.exists() {
        systemctl("start").await?;
        ensure!(ml_state().await? == "active", "ML failed to restart");
        std::fs::remove_file(marker)?;
        eprintln!("atlas-ml resumed");
    }
    Ok(())
}
fn mount(cmd: &mut Command, src: &Path, dst: &str, ro: bool) {
    cmd.arg("--mount").arg(format!(
        "type=bind,src={},dst={dst}{}",
        src.display(),
        if ro { ",readonly" } else { "" }
    ));
}
fn command(s: &Shared, j: &Job) -> Result<Command> {
    let cfg = &s.config;
    let dir = j.dir(&cfg.root);
    let mut cmd = Command::new("docker");
    cmd.args([
        "run",
        "--rm",
        "--pull=never",
        "--init",
        "--label=atlas.render.managed=1",
        "--network=none",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--pids-limit=512",
        "--cgroup-parent=renders.slice",
        "--gpus=device=0",
        "-e",
        "NVIDIA_DRIVER_CAPABILITIES=compute,utility,video,graphics,display",
        "--tmpfs",
        "/tmp:rw,nosuid,nodev,exec,size=1024m",
        "--shm-size=512m",
        "--log-driver=none",
        "--ulimit",
        "core=0",
    ]);
    let client = cfg.client(&j.owner).context("client no longer enabled")?;
    ensure!(j.uid == client.uid, "worker identity changed");
    for (name, path) in &client.libraries {
        mount(&mut cmd, path, &format!("/library/{name}"), true);
    }
    cmd.arg(format!("--user={}:65532", j.uid))
        .arg(format!("--name=atlas-job-{}", j.id))
        .arg(format!("--cpus={}", cfg.cpus))
        .arg(format!("--memory={}m", cfg.memory_mib))
        .arg(format!("--memory-swap={}m", cfg.memory_mib))
        .arg("-e")
        .arg(format!("ATLAS_WORKERS={}", j.workers));
    mount(&mut cmd, &dir.join("input"), "/input", true);
    mount(&mut cmd, &dir.join("work"), "/work", false);
    mount(&mut cmd, &cfg.blender, "/opt/blender", true);
    if let Some(cuda) = &cfg.cuda {
        mount(&mut cmd, cuda, "/usr/local/cuda", true);
    }
    if let Some(prior) = &j.resume_from {
        mount(
            &mut cmd,
            &cfg.root.join(prior).join("work/output"),
            "/previous",
            true,
        );
    }
    cmd.arg(&cfg.image)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok(cmd)
}
async fn pump(mut input: impl AsyncRead + Unpin, sender: mpsc::Sender<Vec<u8>>) {
    let mut buf = [0u8; 16384];
    while let Ok(n) = input.read(&mut buf).await {
        if n == 0 || sender.send(buf[..n].to_vec()).await.is_err() {
            break;
        }
    }
}
pub async fn reap(id: &str) -> Result<()> {
    for _ in 0..2 {
        if try_reap(id).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    try_reap(id).await
}
async fn try_reap(id: &str) -> Result<()> {
    ensure!(model::valid_id(id), "invalid container id");
    let name = format!("atlas-job-{id}");
    let r = timeout(
        Duration::from_secs(20),
        Command::new("docker")
            .args(["rm", "-f", &name])
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if !r.status.success() {
        let ls = timeout(
            Duration::from_secs(12),
            Command::new("docker")
                .args(["ps", "-aq", "--filter", &format!("name=^/{name}$")])
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(
            ls.status.success() && ls.stdout.is_empty(),
            "container still present"
        );
    }
    Ok(())
}
async fn execute(s: &Shared, j: &Job) -> Result<()> {
    let dir = j.dir(&s.config.root);
    let mut log = OpenOptions::new()
        .append(true)
        .open(dir.join("log"))
        .await?;
    let mut child = command(s, j)?.spawn()?;
    let (tx, mut rx) = mpsc::channel(24);
    tokio::spawn(pump(child.stdout.take().unwrap(), tx.clone()));
    tokio::spawn(pump(child.stderr.take().unwrap(), tx));
    let mut logged = 0;
    let started = Instant::now();
    let mut check = tokio::time::interval(Duration::from_millis(400));
    let mut status = None;
    let mut tail = String::new();
    let mut ended = false;
    while !ended || status.is_none() {
        tokio::select! {
         r=child.wait(),if status.is_none()=>status=Some(r?),
         part=rx.recv(),if !ended=>{
          if let Some(buf)=part{
           if logged<8*1024*1024{
            log.write_all(&buf).await?;logged+=buf.len();
            if logged>=8*1024*1024{log.write_all(b"\n[log limit reached]\n").await?;}
           }
           tail.push_str(&String::from_utf8_lossy(&buf));
           if let Some((head,rest))=tail.rsplit_once('\n'){
            if let Some(p)=head.lines().rev().find_map(|l|l.strip_prefix("ATLAS_PROGRESS "))
            && let Some(q)=s.queue.lock().await.get_mut(&j.id){
             q.progress=Some(p.chars().take(80).collect());
            }
            tail=rest.chars().take(256).collect();
           }
           if tail.len()>1024{tail.clear();}
          }else{ended=true;}
         }
         _=check.tick()=>{
          let reason=if s.queue.lock().await.get(&j.id).is_none_or(|v|v.status=="cancelling"){Some("cancelled")}
           else if started.elapsed().as_secs()>=j.timeout_secs{Some("deadline exceeded")}
           else if model::free_space(&s.config.root)?<model::GIB{Some("spool nearly full")}else{None};
          if let Some(why)=reason{
           let _=child.kill().await;
           bail!("{why}");
          }
         }
        }
    }
    log.flush().await?;
    let status = status.context("missing runtime result")?;
    ensure!(
        status.success(),
        "runtime exited with {status}, see job logs"
    );
    Ok(())
}

pub async fn run(s: Shared, j: Job) -> Result<()> {
    let dir = j.dir(&s.config.root);
    let result = execute(&s, &j).await;
    // Never enumerate a tree that a running container could still change.
    if result.is_err() {
        while let Err(e) = reap(&j.id).await {
            eprintln!("retaining job {} until worker has stopped: {e}", j.id);
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }
    let output = dir.join("work/output");
    let artifacts = tokio::task::spawn_blocking(move || {
        if output.symlink_metadata().is_err() {
            Ok(vec![])
        } else {
            model::outputs(&output)
        }
    })
    .await?;
    let mut queue = s.queue.lock().await;
    let stored = queue.get_mut(&j.id).context("lost running job")?;
    let mut failure = result.err().map(|e| e.to_string());
    match artifacts {
        Ok(v) => stored.outputs = v,
        Err(e) => failure = Some(format!("invalid output: {e}")),
    }
    if stored.status == "cancelling" {
        stored.status = "cancelled".into();
        stored.error = None;
    } else if failure.is_some() || stored.outputs.is_empty() {
        stored.status = "failed".into();
        stored.error = Some(failure.unwrap_or_else(|| "no artifacts produced".into()));
    } else {
        stored.status = "succeeded".into()
    }
    stored.finished_at = Some(model::now());
    stored.save(&s.config.root)?;
    eprintln!(
        "job {} {} {} files",
        stored.id,
        stored.status,
        stored.outputs.len()
    );
    s.wake.notify_one();
    Ok(())
}

// The daemon cannot traverse a cache created with mode 0700 by a worker.
// On explicit deletion, let the same unprivileged user remove its own files.
// The quarantined work tree is the helper's only writable mount.
pub async fn discard(s: &Shared, dir: &Path) -> Result<()> {
    ensure!(
        dir.parent() == Some(s.config.root.as_path()) && dir.symlink_metadata()?.is_dir(),
        "invalid staging directory"
    );
    let name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid purge directory")?;
    if let Some(id) = name.strip_prefix(".upload-") {
        ensure!(model::valid_id(id), "invalid upload");
        tokio::fs::remove_dir_all(dir).await?;
        return Ok(());
    }
    let value = name.strip_prefix(".purge-").context("not a purge")?;
    let (id, uid) = match value.split_once('-') {
        Some((id, v)) => (id, v.parse::<u32>()?),
        None => (value, model::worker_uid()),
    };
    ensure!(
        model::valid_id(id) && (1000..u32::MAX).contains(&uid),
        "invalid purge"
    );
    if tokio::fs::remove_dir_all(dir).await.is_ok() {
        return Ok(());
    }
    let work = dir.join("work");
    ensure!(
        work.symlink_metadata()?.is_dir(),
        "missing worker directory"
    );
    let mut cmd = Command::new("docker");
    cmd.args([
        "run",
        "--rm",
        "--pull=never",
        "--network=none",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--read-only",
        "--pids-limit=64",
        "--memory=128m",
        "--entrypoint=/usr/bin/find",
        "--log-driver=none",
    ])
    .arg(format!("--user={uid}:65532"));
    mount(&mut cmd, &work, "/cleanup", false);
    cmd.arg(&s.config.image)
        .args(["/cleanup", "-mindepth", "1", "-delete"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    ensure!(
        timeout(Duration::from_secs(120), cmd.status())
            .await??
            .success(),
        "unable to clean worker files"
    );
    tokio::fs::remove_dir_all(dir).await?;
    Ok(())
}
