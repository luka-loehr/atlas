//! Private render queue client. Rendering has its own URL and credentials.
mod archive;
mod client;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};

use self::client::Render;
use super::{argv_with_name, print_json, run_async};
use crate::sanitize::{sanitize_for_tty, sanitize_multiline};

#[derive(Parser)]
#[command(
    name = "atlas render",
    about = "Run a project on the Atlas GPU queue",
    after_help = "Set ATLAS_RENDER_URL and ATLAS_RENDER_TOKEN or use ~/.config/atlas/render.json (mode 0600). Optional userspace Tailscale proxy: ATLAS_RENDER_PROXY."
)]
struct Cli {
    /// Emit machine-readable JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect capabilities and queue state
    Info,
    /// Stream a project to the queue and print its ID
    Submit(Box<Submit>),
    /// List jobs visible to this client
    #[command(alias = "ls")]
    List,
    /// Show job details and output checksums
    Status { id: String },
    /// Wait for a terminal state, returning nonzero on failure or cancellation
    Wait { id: String },
    /// Show the job log
    Logs { id: String },
    /// Request cancellation
    Cancel { id: String },
    /// Permanently remove a terminal job and its stored files
    Purge { id: String },
    /// Download verified output, refusing to overwrite files
    Fetch {
        id: String,
        /// Relative output path. Optional for jobs with a single file
        file: Option<String>,
        /// Download all files into a new directory
        #[arg(long, conflicts_with = "file")]
        all: bool,
        /// Allow verified partial files from a failed or cancelled job
        #[arg(long)]
        partial: bool,
        /// Destination file or, with --all, a new directory
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
}

#[derive(Args)]
#[command(
    after_help = "Example: atlas render submit ./scene --kind blender --entry scene.blend --start 1 --end 24 --wait\nUse a dedicated project folder. Use --dry-run to review included files. Prebuilt archives are sent unchanged."
)]
struct Submit {
    /// Project directory or existing .tar, .tar.gz or .tgz archive
    project: PathBuf,
    /// JSON job description. Command-line options override matching fields
    #[arg(long)]
    manifest: Option<PathBuf>,
    #[command(flatten)]
    options: Options,
    /// Reuse this key when retrying the same submission
    #[arg(long)]
    idempotency_key: Option<String>,
    /// Show the manifest and files without connecting to Atlas
    #[arg(long)]
    dry_run: bool,
    /// Wait until the job finishes
    #[arg(long)]
    wait: bool,
    /// Literal arguments after --. Use {output} and {output_dir} for output paths
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Args, Serialize)]
struct Options {
    /// Runtime (required unless provided in the manifest)
    #[arg(long, value_parser = ["blender", "ffmpeg", "python", "node", "remotion", "shell", "native", "browser"])]
    kind: Option<String>,
    /// Path within the submitted project
    #[arg(long)]
    entry: Option<String>,
    /// Parallel workers (1 to 8, omit for automatic selection)
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..=8))]
    workers: Option<u32>,
    /// Reserve this much GPU memory for admission control, in MiB
    #[arg(long)]
    vram_mib: Option<u32>,
    /// Maximum job runtime in seconds
    #[arg(long)]
    timeout_secs: Option<u32>,
    /// Prior job whose outputs are available at /previous
    #[arg(long)]
    resume_from: Option<String>,
    /// First frame, inclusive
    #[arg(long)]
    start: Option<u32>,
    /// Last frame, inclusive
    #[arg(long)]
    end: Option<u32>,
    /// Frames per second
    #[arg(long)]
    fps: Option<u32>,
    /// Samples per frame for a Blender scene
    #[arg(long)]
    samples: Option<u32>,
    /// Frame width in pixels
    #[arg(long)]
    width: Option<u32>,
    /// Frame height in pixels
    #[arg(long)]
    height: Option<u32>,
    /// Output codec for supported presets
    #[arg(long, value_parser = ["h264_nvenc", "hevc_nvenc", "av1_nvenc", "libx264", "png"])]
    codec: Option<String>,
    /// Keep frame images alongside the encoded movie
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    keep_frames: Option<bool>,
    /// Use GPU decoding for the FFmpeg preset
    #[arg(long, num_args=0..=1, default_missing_value="true", require_equals=true)]
    hw_decode: Option<bool>,
    /// Blender scene engine
    #[arg(long, value_parser = ["CYCLES", "EEVEE"])]
    engine: Option<String>,
    /// Cycles denoising method
    #[arg(long, value_parser = ["OPTIX", "OPENIMAGEDENOISE","NONE"])]
    denoiser: Option<String>,
    /// Path relative to the job output directory
    #[arg(long)]
    output: Option<String>,
}

impl Submit {
    fn job(&self) -> Result<Value> {
        let mut job = match &self.manifest {
            Some(path) => serde_json::from_slice(&std::fs::read(path).context("read manifest")?)
                .context("invalid render manifest")?,
            None => json!({}),
        };
        let fields = job
            .as_object_mut()
            .context("manifest must be a JSON object")?;
        let flags = serde_json::to_value(&self.options)?;
        for (key, value) in flags.as_object().context("invalid options")? {
            if !value.is_null() {
                fields.insert(key.clone(), value.clone());
            }
        }
        if !self.args.is_empty() {
            fields.insert("args".into(), json!(self.args));
        }
        ensure!(
            job["kind"].as_str().is_some_and(|s| !s.is_empty()),
            "set --kind or supply a manifest with a kind"
        );
        Ok(job)
    }
}

pub fn run(args: &[String]) {
    let cli = Cli::parse_from(argv_with_name("render", args));
    run_async(exec(cli));
}

fn wait_message(state: &str, job: &Value) -> String {
    let mut message = state.to_owned();
    if state == "queued" {
        if let Some(position) = job["queue_position"].as_u64() {
            message.push_str(&format!(" #{position}"));
        }
        if let Some(reason) = job["admission_wait_reason"].as_str() {
            message.push_str(&format!(" ({})", reason.replace('_', " ")));
        }
    } else if let Some(progress) = job["progress"].as_str() {
        message.push(' ');
        message.push_str(progress);
    }
    message
}

async fn wait(client: &Render, id: &str, json: bool) -> Result<()> {
    let mut previous = String::new();
    loop {
        let job = client.status(id).await?;
        let state = job["status"].as_str().context("missing job status")?;
        match state {
            "queued" | "running" | "cancelling" => {
                let update = wait_message(state, &job);
                if !json && previous != update {
                    eprintln!("{}", sanitize_for_tty(&update));
                    previous = update;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            "succeeded" | "failed" | "cancelled" => {
                print_json(&job, json)?;
                ensure!(state == "succeeded", "job {id} {state}");
                return Ok(());
            }
            other => bail!("unexpected job status: {other}"),
        }
    }
}

async fn exec(cli: Cli) -> Result<()> {
    if let Command::Submit(s) = &cli.cmd
        && s.dry_run
    {
        let files = archive::preview(&s.project)?;
        return print_json(&json!({"job":s.job()?, "files":files}), cli.json);
    }
    let client = Render::load().await?;
    let result = match cli.cmd {
        Command::Info => client.info().await?,
        Command::Submit(s) => {
            let response = client
                .submit(&s.project, &s.job()?, s.idempotency_key.as_deref())
                .await?;
            let id = response["id"].as_str().context("missing job ID")?;
            if s.wait {
                eprintln!("job {}", sanitize_for_tty(id));
                return wait(&client, id, cli.json).await;
            }
            if !cli.json {
                println!("{}", sanitize_for_tty(id));
                return Ok(());
            }
            response
        }
        Command::List => client.list().await?,
        Command::Status { id } => client.status(&id).await?,
        Command::Wait { id } => return wait(&client, &id, cli.json).await,
        Command::Logs { id } => {
            let logs = client.logs(&id).await?;
            if !cli.json {
                println!("{}", sanitize_multiline(&logs));
                return Ok(());
            }
            json!({"logs":logs})
        }
        Command::Cancel { id } => client.cancel(&id).await?,
        Command::Purge { id } => client.purge(&id).await?,
        Command::Fetch {
            id,
            file,
            all,
            partial,
            out,
        } => {
            client
                .fetch(&id, file.as_deref(), all, partial, out)
                .await?
        }
    };
    print_json(&result, cli.json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_handles_old_and_new_status() {
        assert_eq!(wait_message("queued", &json!({})), "queued");
        assert_eq!(
            wait_message(
                "queued",
                &json!({"queue_position":2,"admission_wait_reason":"gpu_memory"})
            ),
            "queued #2 (gpu memory)"
        );
        assert_eq!(
            wait_message("running", &json!({"progress":"render 143/600"})),
            "running render 143/600"
        );
    }

    use clap::CommandFactory;

    #[test]
    fn flags_and_args_keep_values() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from([
            "atlas render",
            "submit",
            "project",
            "--kind",
            "ffmpeg",
            "--workers",
            "2",
            "--",
            "-c:v",
            "h264_nvenc",
            "{output}",
        ])
        .unwrap();
        let Command::Submit(s) = cli.cmd else {
            panic!()
        };
        assert_eq!(
            s.job().unwrap(),
            json!({"kind":"ffmpeg","workers":2,"args":["-c:v","h264_nvenc","{output}"]})
        );
    }
}
