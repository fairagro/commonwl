use crate::backend::local::command::{stage_inputs, stage_outputs};
use anyhow::Context;
use crankshaft::engine::{
    Task,
    service::runner::backend::TaskRunError,
    task::{Execution, execution::ExecutionResult, Input, Output, input::{self, Contents}},
};
use bon::Builder;
use crankshaft::events::Event;
use cwl_engine_storage::StorageBackend;
use futures_util::{FutureExt, future::BoxFuture};
use nonempty::NonEmpty;
use std::{fmt::Write as _, io::SeekFrom, path::{Path, PathBuf}, process::{ExitStatus, Stdio}, sync::Arc, time::Duration};
use tokio::{
    fs,
    io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader},
    process::{Command, Child},
    select,
    sync::{Semaphore, broadcast},
    time::timeout
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn, error};

const CANCEL_JOB_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_MAX_JOBS: usize = 32;
const SACCT_ATTEMPTS: usize = 5;
const SACCT_RETRY_DELAY: Duration = Duration::from_secs(2);
const SCANCEL_TIMEOUT: Duration = Duration::from_secs(10);
const LOG_LAST_LINES: usize = 20;
const LOG_LAST_MAX_BYTES: u64 = 1 << 20;
const TIMEOUT_EXIT_CODE: i32 = 124;
const TIMEOUT_KILL_AFTER: u64 = 10;

#[derive(Debug, Clone, Builder)]
pub struct SlurmConfig {
    #[builder(default)]
    pub sbatch_args: Vec<String>,
    #[builder(into)]
    pub log_dir: Option<PathBuf>,
    #[builder(into, default = String::from("sbatch"))]
    pub sbatch: String,
    #[builder(into, default = String::from("scancel"))]
    pub scancel: String,
    #[builder(into, default = String::from("sacct"))]
    pub sacct: String,
    #[builder(into, default = String::from("sinfo"))]
    pub sinfo: String,
    #[builder(into)]
    pub image_path: Option<PathBuf>,
    #[builder(into)]
    pub time_limit: Option<String>,
    #[builder(into)]
    pub jobstore: Option<PathBuf>,
    #[builder(default = false)]
    pub restart: bool,
    #[builder(default = DEFAULT_MAX_JOBS)]
    pub max_jobs: usize,
    #[builder(into)]
    pub gpu_partition: Option<String>,
    #[builder(default)]
    pub gpu_types: Vec<(String, f64)>,

}

impl Default for SlurmConfig {
    fn default() -> Self {
        Self::builder().build()
    }
}

#[derive(Debug, Clone)]
pub struct SlurmCommandBackend {
    storage: Arc<StorageBackend>,
    config: SlurmConfig,
    link_inputs: bool,
    time_limit: Option<u64>,
    jobs: Arc<Semaphore>,
    job_id_file: Option<PathBuf>,
    detected_gpu_partition: Option<String>,
    gpu_type: Option<String>,
}

impl SlurmCommandBackend {
    #[must_use]
    pub fn new(storage: Arc<StorageBackend>, config: SlurmConfig) -> Self {
        for arg in overridden_sbatch_args(&config.sbatch_args) {
            warn!("The user-supplied sbatch argument '{arg}' may override the backend's value, potentially causing unexpected behavior.");
        }
        let jobs = Arc::new(Semaphore::new(config.max_jobs.max(1)));
        Self { storage, config, link_inputs: false, time_limit: None, job_id_file: None, jobs, detected_gpu_partition: None, gpu_type: None  }
    }
    #[must_use]
    pub fn with_linked_inputs(&self, link_inputs: bool) -> Self {
        Self {link_inputs, ..self.clone()}
    }
    #[must_use]
    pub fn with_time_limit(&self, seconds: Option<u64>) -> Self {
        Self {time_limit: seconds, ..self.clone()}
    }
    #[must_use]
    pub fn with_job_id_file(&self, file: Option<PathBuf>) -> Self {
        Self {job_id_file: file, ..self.clone()}
    }
    pub fn cancel_jobs(&self, ids: &[String]) {
        for id in ids {
            warn!("Cancelling leftover Slurm job {id}");
            if let Err(err) = cancel(&self.config.scancel, id, SCANCEL_TIMEOUT) {
                warn!("Failed to execute `{} {id}`: {err}", self.config.scancel);
            }
        }
    }
    #[must_use]
    pub fn config(&self) -> &SlurmConfig {
        &self.config
    }
    #[must_use]
    pub fn with_gpu_placement(&self, partition: Option<String>, gpu_type: Option<String>) -> Self {
        Self {detected_gpu_partition: partition, gpu_type, ..self.clone()}
    }
}

impl crankshaft::engine::service::runner::backend::Backend for SlurmCommandBackend {
    fn default_name(&self) -> &'static str {
        "slurm"
    }

    fn run(
        &self,
        task: Task,
        _events: Option<broadcast::Sender<Event>>,
        token: CancellationToken,
    ) -> anyhow::Result<BoxFuture<'static, Result<NonEmpty<ExecutionResult>, TaskRunError>>> {
        let storage = self.storage.clone();
        let config = self.config.clone();
        let link_inputs = self.link_inputs;
        let time_limit = self.time_limit;
        let jobs = self.jobs.clone();
        let job_id_file = self.job_id_file.clone();
        let detected_gpu_partition = self.detected_gpu_partition.clone();
        let gpu_type = self.gpu_type.clone();
        Ok(async move {
            let _jobs = select! {
                biased;
                () = token.cancelled() => return Err(TaskRunError::Canceled),
                jobs = jobs.acquire_owned() => jobs.map_err(|e| TaskRunError::Other(e.into()))?,
            };
            let mut status_vec = Vec::new();
            stage_job_inputs(storage, task.inputs(), link_inputs)
                .await
                .map_err(|e| TaskRunError::Other(e.into()))?;
            let name = job_name(&task);
            let disk_limit = disk_limit(&task);
            for exec in task.executions() {
                if token.is_cancelled() {
                    return Err(TaskRunError::Canceled);
                }
                for path in [exec.stdout(), exec.stderr()].into_iter().flatten() {
                    if let Some(parent) = Path::new(path).parent() {
                        fs::create_dir_all(parent)
                            .await
                            .with_context(|| format!("Could not create dir: {}", parent.display()))?;
                    }
                }
                let mut res = resource_args(&task, &config, detected_gpu_partition.as_deref(), gpu_type.as_deref());
                res.extend(time_limit.map(time_arg));
                let script = job_script(exec, disk_limit.as_ref(), time_limit).map_err(TaskRunError::Other)?;
                let step_dir = exec.work_dir().and_then(|d| Path::new(d).parent());
                let status = submit(&config, &name, &res, &script, &token, JobDir { log_dir: step_dir, chdir: exec.work_dir(), id_file: job_id_file.as_deref() }).await?;
                if let Some(limit) = time_limit && status.code() == Some(TIMEOUT_EXIT_CODE) {
                    error!("Timelimit reached: {limit}");
                    return Err(TaskRunError::Other(anyhow::anyhow!("The time limit of {limit} seconds was reached, the job was stopped")));
                }
                status_vec.push(ExecutionResult {
                    image: Some(exec.images().first().clone()),
                    status,
                });
            }
            if let Some(root) = task.executions().find_map(Execution::work_dir).and_then(|d| Path::new(d).parent()) {
                ensure_no_escaping_links(task.outputs(), root).await.map_err(TaskRunError::Other)?;
            }
            stage_outputs(task.outputs())
                .await
                .map_err(|e| TaskRunError::Other(e.into()))?;
            Ok(NonEmpty::from_vec(status_vec).unwrap())
        }
        .boxed())
    }
}

async fn submit(slurm_config: &SlurmConfig, name: &str, res: &[String], script: &str, token: &CancellationToken, 
 job_dir: JobDir<'_>) -> Result<ExitStatus, TaskRunError> {
    let JobDir { log_dir, chdir, id_file } = job_dir;
    let log_dir = slurm_config.log_dir.as_deref().or(log_dir);
    let log = log_dir.map_or_else(|| "/dev/null".to_string(), |d| d.join("cwl-%j.out").to_string_lossy().into_owned());    
    let mut cmd = Command::new(&slurm_config.sbatch);
    if let Some(dir) = chdir {
        cmd.arg(format!("--chdir={dir}"));
    }
    cmd
        .arg(format!("--job-name={name}"))
        .arg("--no-requeue")
        .arg(export_arg())
        .args(&slurm_config.sbatch_args)
        .args(res)
        .arg("--parsable")
        .arg("--wait")
        .arg(format!("--output={log}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let submitted = std::iter::once(cmd.as_std().get_program()).chain(cmd.as_std().get_args())
        .map(|a| a.to_string_lossy()).collect::<Vec<_>>().join(" ");
    debug!("Slurm job with command {:?} submitted", cmd);
    let mut child = cmd.spawn().with_context(|| format!("Not able to run {:?}", slurm_config.sbatch))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin.write_all(script.as_bytes()).await.context("Not able to pass script")?;
    drop(stdin);
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
    let mut j = JobGuard {
        scancel: slurm_config.scancel.clone(),
        name: name.to_owned(),
        job_id: None,
        submitted: true,
        id_file: id_file.map(Path::to_path_buf),
    };
    select! {
        biased;
        () = token.cancelled() => {
            let _ = child.kill().await;
            return Err(TaskRunError::Canceled);
        },
        line = stdout.next_line() => {
            j.job_id = line.context("Unable to read sbatch")?.and_then(|l| l.split(';').next().map(|i| i.trim().to_string())).filter(|i| !i.is_empty());
        }
    }
    if let Some(id) = &j.job_id {
        info!("A new slurm job with id {id} was submitted");
        if let Some(file) = id_file && let Err(e) = std::fs::write(file, format!("{id}\n")) {
            warn!("Unable to record slurm job {id} in {}, it won't be cancelled by a restart: {e}", file.display());
        }
    }
    if token.is_cancelled() {
        return Err(cancel_job(&mut j, &mut child).await);
    }
    let status = select! {
        biased;
        () = token.cancelled() => return Err(TaskRunError::Canceled),
        status = child.wait() => status.context("Unable to wait for sbatch")?,
    };
    if j.job_id.is_some() && status.code().is_none() {
        return Err(TaskRunError::Other(anyhow::anyhow!("sbatch was terminated: {status}")));
    }
    j.submitted = false;
    j.forget_id();
    let Some(id) = j.job_id.take() else {
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr).await;
        }
        return Err(TaskRunError::Other(anyhow::anyhow!("sbatch failed: {}\nsubmitted with: {submitted}", stderr.trim())));
    };
    let job_log_tail = match log_dir {
        Some(dir) => log_tail(&dir.join(format!("cwl-{id}.out"))).await,
        None => None,
    };
    if let Some(reason) = check_termination(&slurm_config.sacct, &id).await {
        let log_details = job_log_tail.as_deref()
            .map(|tail| format!("\nlog of the job:\n{tail}")).unwrap_or_default();
        return Err(TaskRunError::Other(anyhow::anyhow!(
            "Slurm job {id} did not finish normally: {reason}{log_details}"
        )));
    }
    if !status.success() && let Some(tail) = &job_log_tail {
        warn!("Slurm job {id} failed and wrote to its log:\n{tail}");
    }
    Ok(status)
}

async fn log_tail(file_path: &Path) -> Option<String> {
    let mut log_file = fs::File::open(file_path).await.ok()?;
    let file_size = log_file.metadata().await.ok()?.len();
    if file_size == 0 {
        return None;
    }
    let start_position = file_size.saturating_sub(LOG_LAST_MAX_BYTES);
    log_file.seek(SeekFrom::Start(start_position)).await.ok()?;
    let mut buffer = Vec::new();
    log_file.take(LOG_LAST_MAX_BYTES).read_to_end(&mut buffer).await.ok()?;
    let decoded_log = String::from_utf8_lossy(&buffer);
    let recent_lines: Vec<&str> = decoded_log.lines().rev().take(LOG_LAST_LINES).collect();
    let result = recent_lines.into_iter().rev().collect::<Vec<_>>().join("\n");
    if result.trim().is_empty() {
        None
    } else {
        Some(result)
    }
}

struct JobGuard {
    scancel: String,
    name: String,
    job_id: Option<String>,
    submitted: bool,
    id_file: Option<PathBuf>,
}

impl JobGuard {
    fn forget_id(&self) {
        if let Some(file) = &self.id_file {
            let _ = std::fs::remove_file(file);
        }
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        let mut cmd = std::process::Command::new(&self.scancel);
        let target = if let Some(id) = self.job_id.take() {
            cmd.arg(&id);
            id
        } else if self.submitted {
            cmd.arg(format!("--name={}", self.name));
            format!("name {}", self.name)
        } else {
            self.forget_id();
            return;
        };
        warn!("Cancelling Slurm job {target}");
        if let Err(e) = cancel(&self.scancel, cmd.get_args().next().unwrap().to_str().unwrap(), SCANCEL_TIMEOUT) {
            warn!("Could not run `{} {target}`: {e}", self.scancel);
        }
        self.forget_id();
    }
}

fn resource_args(task: &Task, config: &SlurmConfig, detected_gpu_partition: Option<&str>, gpu_type: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(resources) = task.resources() {
        if let Some(cpu) = resources.cpu() {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let cpus = cpu.ceil().max(1.0) as u64;
            args.push(format!("--cpus-per-task={cpus}"));
        }
        // convert ram
        if let Some(ram) = resources.ram() {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            args.push(format!("--mem={}M", (ram * 1024.0).ceil().max(1.0) as u64));
        }
        if let Some(gpu) = resources.gpu(){
            args.push(gpu_type.map_or_else(|| format!("--gres=gpu:{gpu}"), |t| format!("--gres=gpu:{t}:{gpu}")));
            if let Some(partition) = config.gpu_partition.as_deref().or(detected_gpu_partition).filter(|_| super::partition_of(&config.sbatch_args).is_none()) {
                args.push(format!("--partition={partition}"));
            }
        }
    }
    args
}

fn job_script(execution: &Execution, disk_limit: Option<&DiskSpace>, time_limit: Option<u64>) -> anyhow::Result<String> {
    let mut script = String::from("#!/bin/sh\n");
    if time_limit.is_some() {
        script.push_str("command -v timeout >/dev/null 2>&1 || { echo 'The command timeout is needed to enforce the time limit but is not available on this node' >&2; exit 127; }\n");
    }
    let redirect = execution.stderr().map_or_else(|| ">&2".to_owned(), |stderr| format!(">> {}", quote(stderr)));
    for (key, value) in execution.env() {
        anyhow::ensure!(is_valid_env_name(key), "Invalid environment variable name {key:?}");
        writeln!(script, "export {key}={}", quote(value)).expect("writing to a String cannot fail");
    }
    if let Some(limit) = disk_limit {
        let dirs = limit.dirs.iter().map(|d| quote(d)).collect::<Vec<_>>().join(" ");
        let _ = writeln!(script, "( while sleep {secs}; do kill -0 $$ 2>/dev/null || exit; \
            used=$(du -skH {dirs} 2>/dev/null | awk '{{s+=$1}} END {{print s+0}}'); \
            if [ \"$used\" -gt {kib} ]; then echo \"Stopping job, it uses $used KiB of disk, more than the requested {kib} KiB\" {redirect}; \
            kill -TERM $$; sleep {secs}; kill -0 $$ 2>/dev/null && kill -KILL $$; exit; fi; done ) &", secs = Duration::from_secs(30).as_secs(), kib = limit.kib);
    }
    if let Some(dir) = execution.work_dir() {
        writeln!(script, "cd {} || exit 1", quote(dir)).expect("writing to a String cannot fail");
    }
   match time_limit {
        Some(seconds) => write!(script, "exec timeout -k {TIMEOUT_KILL_AFTER} {seconds} {}", quote(execution.program())),
        None => write!(script, "exec {}", quote(execution.program())),
    }.expect("writing to a String cannot fail");
    for arg in execution.args() {
        write!(script, " {}", quote(arg)).expect("writing to a String cannot fail");
    }
    match execution.stdin() {
        Some(stdin) => {
            write!(script, " < {}", quote(stdin)).expect("writing to a String cannot fail");
        }
        None => script.push_str(" < /dev/null"),
    }
    if let Some(stdout) = execution.stdout() {
        write!(script, " > {}", quote(stdout)).expect("writing to a String cannot fail");
    }
    if let Some(stderr) = execution.stderr() {
        write!(script, " 2> {}", quote(stderr)).expect("writing to a String cannot fail");
    }
    script.push('\n');
    Ok(script)
}

fn is_valid_env_name(name: &str) -> bool {
    let mut c = name.chars();
    matches!(c.next(), Some('A'..='Z' | 'a'..='z' | '_')) && c.all(|c| matches!(c, 'A'..='Z' | 'a'..='z' | '0'..='9' | '_'))
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

async fn stage_job_inputs(storage: Arc<StorageBackend>, inputs: impl Iterator<Item = &Input>, link_inputs: bool) -> crate::Result<()> {
    if link_inputs {
        return stage_inputs(storage, inputs).await;
    }
    let mut other = Vec::new();
    for i in inputs {
        match i.contents() {
            Contents::Path(src) => {
                let dest = Path::new(i.path());
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).await.with_context(|| format!("Could not create dir: {}", parent.display()))?;
                }
                let result = match i.ty() {
                    input::Type::File => copy_file(src, dest).await,
                    input::Type::Directory => copy_dir(src, dest).await,
                };
                result.with_context(|| {
                    format!("Could not copy from {} to {}", src.display(), dest.display())
                })?;
            }
            _ => other.push(i),
        }
    }
    stage_inputs(storage, other.into_iter()).await?;
    Ok(())
}

async fn copy_file(src: &Path, dest: &Path) -> anyhow::Result<()> {
    if src == dest {
        return Ok(());
    }
    let _ = fs::remove_file(dest).await;
    fs::copy(src, dest).await?;
    Ok(())
}

async fn copy_symlink(src: &Path, dest: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        let _ = fs::remove_file(dest).await;
        fs::symlink(fs::read_link(src).await?, dest).await?;
        Ok(())
    }
    #[cfg(not(unix))]
    copy_file(src, dest).await
}

fn copy_dir<'a>(src: &'a Path, dest: &'a Path) -> BoxFuture<'a, anyhow::Result<()>> {
    async move {
        fs::create_dir_all(dest).await?;
        let mut entries = fs::read_dir(src).await?;
        while let Some(entry) = entries.next_entry().await? {
            let src = entry.path();
            let dest = dest.join(entry.file_name());
            let file_type = entry.file_type().await?;
            if file_type.is_symlink() {
                copy_symlink(&src, &dest).await?;
            } else if file_type.is_dir() {
                copy_dir(&src, &dest).await?;
            } else {
                copy_file(&src, &dest).await?;
            }
        }
        Ok(())
    }
    .boxed()
}

async fn cancel_job(job: &mut JobGuard, sbatch: &mut Child) -> TaskRunError {
    let Some(id) = job.job_id.as_deref() else {
        return TaskRunError::Canceled;
    };
    info!("Cancelling Slurm job with {id}");
    match timeout(SCANCEL_TIMEOUT, Command::new(&job.scancel).arg(id).kill_on_drop(true).status()).await {
        Ok(Ok(status)) if !status.success() => warn!("`{} {id}` failed with {status}", job.scancel),
        Ok(Err(e)) => warn!("Could not run `{} {id}`: {e}", job.scancel),
        Err(_) => warn!("`{} {id}` did not answer within {}s", job.scancel, SCANCEL_TIMEOUT.as_secs()),
        Ok(Ok(_)) => {}
    }
    if timeout(CANCEL_JOB_TIMEOUT, sbatch.wait()).await.is_ok() {
        info!("Slurm job {id} cancelled");
        job.job_id = None;
        job.submitted = false;
        job.forget_id();
    } else {
        warn!("Slurm job {id} did not stop within {}s after cancelling it", CANCEL_JOB_TIMEOUT.as_secs());
    }
    TaskRunError::Canceled
}

fn job_name(task: &Task) -> String {
    let name = task.name().unwrap_or_default().chars().map(|c| {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            c
        } else {
            '_'
        }
    })
    .take(64).collect::<String>();
     format!("s4n-{}-{}", name.trim_matches('_'), &uuid::Uuid::new_v4().simple().to_string()[..8])
}

fn time_arg(seconds: u64) -> String {
    format!("--time={}", seconds.div_ceil(60) + 1)
}

#[derive(Debug)]
struct DiskSpace {
    dirs: Vec<String>,
    kib: u64,
}

fn disk_limit(task: &Task) -> Option<DiskSpace> {
    let gib = task.resources()?.disk()?;
    let mut dirs: Vec<_> = task.inputs().filter(|input| !input.read_only() && 
        input.name().is_some_and(|n| n == "outdir")).map(|input| input.path().to_owned()).collect();
    dirs.sort();
    dirs.dedup_by(|dir, parent| {
        Path::new(dir).starts_with(Path::new(parent))
    });
    if dirs.is_empty() {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let kib = (gib * 1024.0 * 1024.0).ceil() as u64;
    Some(DiskSpace { dirs, kib })
}

async fn check_termination(sacct_res: &str, job_id: &str) -> Option<String> {
    for retry in 0..SACCT_ATTEMPTS {
        let result = Command::new(sacct_res)
            .args(["-j", job_id, "-X", "-n", "-P", "-o", "State,ExitCode"]).output().await;
        let command_output = match result {
            Ok(output) if output.status.success() => output,
            Ok(output) => {
                warn!("`{sacct_res}` exited with {} unable to verify if {job_id} terminated", output.status);
                return None;
            }
            Err(error) => {
                warn!("Execution failed `{sacct_res}` unable to verify job {job_id} terminated: {error}");
                return None;
            }
        };
         match classify_job_end(String::from_utf8_lossy(&command_output.stdout).lines().find(|l| !l.trim().is_empty())) {
            JobEnd::Normal => return None,
            JobEnd::Error(m) => return Some(m),
            JobEnd::Unknown if retry + 1 < SACCT_ATTEMPTS => {
                tokio::time::sleep(SACCT_RETRY_DELAY).await;
            }
            JobEnd::Unknown => break,
        }
    }
    warn!("Accounting did not report a final state for job {job_id}");
    None
}


fn classify_job_end(rec: Option<&str>) -> JobEnd {
    let Some((job_state, exit_code)) = rec.and_then(|entry| entry.split_once('|')) else {
        return JobEnd::Unknown;
    };
    let state = job_state.split_whitespace().next().unwrap_or_default();
    let sig = exit_code.split_once(':').and_then(|(_, signal)| signal.trim().parse::<u32>().ok()).unwrap_or(0);
    match state {
        "COMPLETED" => JobEnd::Normal,
        "FAILED" if sig == 0 => JobEnd::Normal,
        "FAILED" => {
            JobEnd::Error(format!("terminated by signal {sig}"))
        }
        "PENDING" | "RUNNING" | "REQUEUED" | "RESIZING" | "SUSPENDED" | "COMPLETING" | "CONFIGURING" => JobEnd::Unknown,
        other => JobEnd::Error(other.to_string()),
    }
}

enum JobEnd {
    Normal,
    Error(String),
    Unknown,
}

fn export_arg() -> String {
    let names: Vec<_> = ["PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "TERM"]
        .into_iter().filter(|n| std::env::var_os(n).is_some()).collect();
    format!("--export={}", if names.is_empty() { "NONE".to_string() } else { names.join(",") })
}


fn cancel(cmd: &str, arg: &str, timeout: Duration) -> std::io::Result<()> {
    let mut child = std::process::Command::new(cmd).arg(arg).spawn()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("command timeout {timeout:?}")));
        }
        std::thread::sleep(Duration::from_millis(50).min(deadline - now));
    }
}

#[derive(Default, Clone, Copy)]
struct JobDir<'a> {
    log_dir: Option<&'a Path>,
    chdir: Option<&'a str>,
    id_file: Option<&'a Path>,
}

async fn ensure_no_escaping_links(outputs: impl Iterator<Item = &Output>, root: &Path) -> anyhow::Result<()> {
    let root = fs::canonicalize(root).await.with_context(|| format!("Could not resolve {}", root.display()))?;
    for output in outputs {
        check_links(Path::new(output.path()), &root).await?;
    }
    Ok(())
}

fn check_links<'a>(path: &'a Path, root: &'a Path) -> BoxFuture<'a, anyhow::Result<()>> {
    async move {
        let metadata = match fs::symlink_metadata(path).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            let t = fs::canonicalize(path).await.with_context(|| format!("Output links to non-existent file {}", path.display()))?;
            anyhow::ensure!(t.starts_with(root), "Output {} links to {} outside of {}", path.display(), t.display(), root.display());
        } else if metadata.is_dir() {
            let mut entries = fs::read_dir(path).await?;
            while let Some(entry) = entries.next_entry().await? {
                check_links(&entry.path(), root).await?;
            }
        }
        Ok(())
    }
    .boxed()
}

const LONG_OPTIONS: [&str; 8] = ["--export", "--output", "--chdir", "--wait", "--parsable", "--job-name", "--requeue", "--no-requeue"];
const SHORT_OPTIONS: [&str; 4] = ["-o", "-D", "-W", "-J"];

pub(crate) fn overridden_sbatch_args(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).filter(|value| {
        let matches_long = LONG_OPTIONS.iter().any(|option| {
            *value == *option || value.strip_prefix(option).is_some_and(|suffix| suffix.starts_with('='))
        });
        let matches_short = !value.starts_with("--") && SHORT_OPTIONS.iter().any(|option| value.starts_with(option));
        matches_long || matches_short
    }).collect()
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crankshaft::engine::task::Resources;
    use indexmap::IndexMap;
    use nonempty::nonempty;
    use std::os::unix::fs::symlink;
    use tempfile::tempdir;

    fn script(dir: &Path, name: &str, body: &str) -> String {
        use std::io::Write as _;
        let path = dir.join(name);
        let mut writer = std::process::Command::new("sh").args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path).stdin(std::process::Stdio::piped()).spawn().unwrap();
        writer.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        assert!(writer.wait().unwrap().success());
        path.to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn test_args_slurm_backend() {
        let dir = tempdir().unwrap();
        let sbatch = script(dir.path(), "sbatch",
    r#"#!/bin/sh
                echo "$@" > "$(dirname "$0")/sbatch.calls"
                cat > "$(dirname "$0")/sbatch.script"
                echo 42
                "#);
        let config = SlurmConfig::builder().sbatch(sbatch)
            .sbatch_args(vec!["--partition=test".to_string()]).log_dir("/logs").sacct("/nonexistent/sacct").build();
        let status = submit(&config, "s4n-test", &["--mem=1024M".to_string()], "#!/bin/sh\necho hello\n",
            &CancellationToken::new(), JobDir::default()).await.unwrap();
        assert!(status.success());
        let calls = std::fs::read_to_string(dir.path().join("sbatch.calls")).unwrap();
        for arg in ["--partition=test", "--mem=1024M", "--no-requeue", "--export=", "--parsable", "--wait", "--output=/logs/cwl-%j.out"] {
            assert!(calls.contains(arg), "missing {arg} in {calls}");
        }
        let script = std::fs::read_to_string(dir.path().join("sbatch.script")).unwrap();
        assert_eq!(script, "#!/bin/sh\necho hello\n");
    }

    #[tokio::test]
    async fn test_submit_and_cancel() {
        let dir = tempdir().unwrap();
        let d = dir.path();
        let token = CancellationToken::new();
        let id_file = d.join("job_id");
        let job_dir = JobDir { id_file: Some(&id_file), log_dir: Some(d), ..JobDir::default() };
        let sbatch = |name: &str, body: &str| script(d, name, &format!("#!/bin/sh\ncat > /dev/null\n{body}\n"));
        let sacct = |name: &str, state: &str| script(d, name, &format!("#!/bin/sh\necho '{state}'\n"));
        let config = |sbatch: String, sacct: String| SlurmConfig::builder().sbatch(sbatch).sacct(sacct).scancel("true").build();
        let ok = sbatch("sbatch-ok", "echo '42;cluster'");
        let completed = config(ok.clone(), sacct("sacct-completed", "COMPLETED|0:0"));
        assert!(submit(&completed, "j", &[], "", &token, job_dir).await.unwrap().success());
        assert!(!id_file.exists());
        std::fs::write(d.join("cwl-42.out"), "out of memory\n").unwrap();
        let killed = config(ok, sacct("sacct-killed", "FAILED|0:9"));
        let Err(TaskRunError::Other(e)) = submit(&killed, "j", &[], "", &token, job_dir).await else {
            panic!("expected the job to fail");
        };
        assert!(e.to_string().contains("signal 9") && e.to_string().contains("out of memory"), "{e}");
        let failing = config(sbatch("sbatch-failing", "echo nope >&2; exit 1"), String::new());
        let Err(TaskRunError::Other(e)) = submit(&failing, "j", &[], "", &token, JobDir::default()).await else {
            panic!("expected sbatch to fail");
        };
        assert!(e.to_string().contains("nope"), "{e}");
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let slow = config(sbatch("sbatch-slow", "sleep 30"), String::new());
        let result = submit(&slow, "j", &[], "", &cancelled, JobDir::default()).await;
        assert!(matches!(result, Err(TaskRunError::Canceled)));
        assert_eq!(check_termination(&script(d, "broken", "#!/bin/sh\nexit 1\n"), "1").await, None);
        let end = |rec| match classify_job_end(rec) { JobEnd::Normal => "normal".into(), JobEnd::Error(m) => m, JobEnd::Unknown => "unknown".into() };
        assert_eq!([Some("FAILED|1:0"), Some("CANCELLED by 1|0:15"), Some("RUNNING|0:0"), None].map(end), ["normal", "CANCELLED", "unknown", "unknown"]);
        let calls = d.join("calls");
        let scancel = script(d, "scancel", &format!("#!/bin/sh\necho \"$1\" >> '{}'\n", calls.display()));
        let backend = SlurmCommandBackend::new(Arc::new(StorageBackend::new()),
            SlurmConfig::builder().scancel(scancel).sbatch_args(vec!["--wait".to_string()]).build());
        backend.cancel_jobs(&["1".to_string(), "2".to_string()]);
        assert_eq!(std::fs::read_to_string(calls).unwrap(), "1\n2\n");
        SlurmCommandBackend::new(Arc::new(StorageBackend::new()), SlurmConfig::builder().scancel("/nonexistent").build())
            .cancel_jobs(&["3".to_string()]);
        assert_eq!(cancel("sleep", "5", Duration::from_millis(100)).unwrap_err().kind(), std::io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn test_script_resources_and_files() {
        let mut env = IndexMap::new();
        let exec = |env| Execution::builder().work_dir("/work".to_string()).env(env).program("echo")
            .args(&["hi".to_string()][..]).images(["img"]).expect("image list must not be empty")
            .stdout("/work/out").stderr("/work/err").build();
        let mut task = Task::builder().name("t").executions(nonempty![exec(IndexMap::new())])
            .resources(Resources::builder().maybe_cpu(Some(1.5)).maybe_disk(Some(0.5)).maybe_ram(Some(2.0)).maybe_gpu(Some(2_u64)).build()).build();
        assert_eq!(resource_args(&task, &SlurmConfig::default(), Some("gpu"), Some("a100")),
            ["--cpus-per-task=2", "--mem=2048M", "--gres=gpu:a100:2", "--partition=gpu"]);
        let user_partition = SlurmConfig::builder().sbatch_args(vec!["-p".to_string(), "mine".to_string()]).build();
        assert!(!resource_args(&task, &user_partition, Some("gpu"), None).iter().any(|a| a.starts_with("--partition")));
        assert!(disk_limit(&task).is_none(), "no outdir to watch");
        task.add_input(Input::builder().name("outdir").contents(Contents::Path(PathBuf::from("/host")))
            .path("/work").ty(input::Type::Directory).read_only(false).build());
        let limit = disk_limit(&task).unwrap();
        let script = job_script(&exec(IndexMap::new()), Some(&limit), Some(30)).unwrap();
        assert!(script.contains("exec timeout -k 10 30 'echo' 'hi'") && script.contains("-gt 524288 ]"), "{script}");
        env.insert("1BAD".to_string(), "x".to_string());
        assert!(job_script(&exec(env), None, None).is_err());
        assert_eq!(time_arg(59), "--time=2");
        let dir = tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let log = root.join("job.out");
        for content in ["", "  \n"] {
            std::fs::write(&log, content).unwrap();
            assert!(log_tail(&log).await.is_none());
        }
        let (src, dest) = (root.join("src"), root.join("dest"));
        std::fs::create_dir_all(src.join("nested")).unwrap();
        std::fs::write(src.join("nested/file"), "content").unwrap();
        symlink("nested/file", src.join("link")).unwrap();
        copy_dir(&src, &dest).await.unwrap();
        copy_file(&dest.join("nested/file"), &dest.join("nested/file")).await.unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("link")).unwrap(), "content");
        check_links(&dest, &root).await.unwrap();
        check_links(&root.join("missing"), &root).await.unwrap();
        symlink("/", dest.join("escape")).unwrap();
        assert!(check_links(&dest, &root).await.is_err());
    }
}
