use crate::{
    backend::{
        DEFAULT_DOCKER_CONTAINER, TaskBackend, TaskExecutionRequest, TaskExecutionResult,
        mount::{MountStrategy, mount_input, mount_workdir_item},
    }, 
    docker::{ContainerBuildOptions, ContainerEngine, build_container_command, find_image_file},
    environment::runtime::Runtime, Jobstore, jobstore::{create_private_dir, OrphanedJobs},
};
use anyhow::Context;
use async_trait::async_trait;
use chrono::Utc;
use crankshaft::engine::{
    Task,
    task::{
        Execution, Input, Output, Resources,
        input::{self, Contents},
        output::{self},
    },
};
use cwl_core::{files::FileOrDirectory, requirements::{ResourceRequirement, StringOrInclude}};
use cwl_engine_storage::{StorageBackend, StoragePath};
use nonempty::nonempty;
use std::{env, fs::{self, remove_dir_all}, path::{Path, PathBuf}, sync::Arc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn, info};
use url::Url;
use uuid::Uuid;

pub mod command;

pub use self::command::{SlurmCommandBackend, SlurmConfig};

pub const IMAGE_PATH: &str = "SLURM_IMAGE_PATH";
pub const SHARED_DIR: &str = "SLURM_SHARED_DIR";
pub const CONTAINER_ENGINE: &str = "SLURM_CONTAINER_ENGINE";
pub const LOG_DIR: &str = "SLURM_LOG_DIR"; 
pub const RESTART_ENV: &str = "SLURM_RESTART";
pub const JOB_STORE_ENV: &str = "SLURM_JOB_STORE"; 
pub const SBATCH_ARGS: &str = "SLURM_SBATCH_ARGS";
pub const MAX_JOBS: &str = "SLURM_MAX_JOBS";

#[derive(Debug)]
pub struct SlurmBackend {
    uuid: String,
    container_engine: ContainerEngine,
    storage: Arc<StorageBackend>,
    data_store: StoragePath,
    base_path: PathBuf,
    image_path: Option<PathBuf>,
    backend: Arc<SlurmCommandBackend>,
    jobstore: Option<Arc<Jobstore>>,
    images: Arc<ImageCache>,
}

impl SlurmConfig {
    pub fn from_env() -> crate::Result<Self> {
        let path = |name: &str| {
            env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from)
        };
        let max_jobs = match env::var(MAX_JOBS).ok().filter(|v| !v.is_empty()) {
            Some(value) => {
                let n = value.parse::<usize>().ok().filter(|n| *n > 0).with_context(|| {
                    format!("{MAX_JOBS} must be a positive number, got '{value}'")
                })?;
                Some(n)
            }
            None => None,
        };
        let sbatch_args = env::var(SBATCH_ARGS).map(|args| args.split_whitespace()
            .map(str::to_owned).collect()).unwrap_or_default();
        let restart = env::var(RESTART_ENV).is_ok_and(|value| {
            matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
        });
        Ok(Self::builder().sbatch_args(sbatch_args).maybe_log_dir(path(LOG_DIR)).maybe_image_path(path(IMAGE_PATH))
            .maybe_max_jobs(max_jobs).maybe_jobstore(path(JOB_STORE_ENV)).restart(restart).build())
    }
}

impl SlurmBackend {
    pub fn new(
        container_engine: ContainerEngine,
        storage: Arc<StorageBackend>,
        data_store: StoragePath,
        slurm_config: SlurmConfig,
    ) -> crate::Result<Self> {
        let apptainer = container_engine == ContainerEngine::Apptainer || container_engine == ContainerEngine::Singularity;
        crate::ensure!(apptainer, "{container_engine} is not supported on slurm, use apptainer or singularity");
        crate::ensure!(data_store.is_local(),"slurm requires a data store on a filesystem that is shared with the clusters compute nodes");
        let base_path = data_store.as_local_path()?;
        create_private_dir(&base_path).with_context(|| format!("Could not create {}", base_path.display()))?;
        let image_path = slurm_config.image_path.clone().or_else(|| env::var_os(IMAGE_PATH).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty()).map(std::path::absolute).transpose()?;
        if let Some(path) = &image_path {
            crate::ensure!(path.is_dir(), "image directory {} does not exist", path.display());
        } else if apptainer {
            warn!("No image directory set, set {IMAGE_PATH} if they exist locally.")
        }
        let jobstore = slurm_config.jobstore.as_ref().map(|d| Jobstore::new(d, slurm_config.restart)).transpose()?.map(Arc::new);
        if slurm_config.restart && jobstore.is_none() {
            crate::bail!("restarting a workflow requires a job store ({JOB_STORE_ENV})");
        }
        let backend = Arc::new(SlurmCommandBackend::new(storage.clone(), slurm_config));
        let uuid = Uuid::new_v4().to_string()[..8].to_string();
        let images = Arc::new(ImageCache::new(base_path.join("images"), container_engine.to_string()));
        Ok(Self {
            uuid,
            container_engine,
            storage,
            data_store,
            base_path,
            image_path,
            backend,
            jobstore,
            images,
        })
    }

    pub fn from_env(storage: Arc<StorageBackend>, jobstore: Option<PathBuf>, restart: bool) -> crate::Result<Self>{
        let shared_dir = env::var_os(SHARED_DIR).filter(|d| !d.is_empty()).map(PathBuf::from)
            .with_context(|| {
                format!("{SHARED_DIR} must be a directory shared with compute nodes")
            })?;
        crate::ensure!(shared_dir.is_dir(), "{SHARED_DIR} {} does not exist", shared_dir.display());
        let shared_dir = std::path::absolute(&shared_dir)?;
        let container_engine = match env::var(CONTAINER_ENGINE){
            Ok(engine) if !engine.is_empty() => engine.parse()?,
            _ => ContainerEngine::Apptainer,
        };
        let mut config = SlurmConfig::from_env()?;
        config.jobstore = jobstore.or_else(|| env::var_os(JOB_STORE_ENV).filter(|d| !d.is_empty()).map(PathBuf::from));
        config.restart |= restart;
        Self::new(container_engine, storage, StoragePath::from_local(&shared_dir), config)
    }

    fn step_dir(&self) -> PathBuf {
        self.base_path.join(&self.uuid)
    }
    
    fn resolve_image(&self, img: String) -> crate::Result<String> {
        let apptainer =  self.container_engine == ContainerEngine::Apptainer || self.container_engine == ContainerEngine::Singularity;
        let Some(dir) = &self.image_path else {
            return Ok(img);
        };
        if !apptainer || fs::exists(&img).unwrap_or_default(){
            return Ok(img);
        }
        let Some(path) = find_image_file(&img, dir) else {
            crate::bail!("No prebuilt image for {img} in {} ({IMAGE_PATH}) use `{} pull {}/<name>.sif docker://{img}`", dir.display(),
                self.container_engine, dir.display());
        };
        debug!("Using {} for {img}", path.display());
        Ok(path.to_string_lossy().into_owned())
    }
}

#[allow(clippy::too_many_lines)]
#[async_trait]
impl TaskBackend for SlurmBackend {
    async fn run(
        &self,
        request: &TaskExecutionRequest<'_>,
        token: CancellationToken,
    ) -> crate::Result<TaskExecutionResult> {        
        let started_at = Utc::now().naive_utc();
        let stdout_file = if let Some(s) = request.stdout_file {
            &format!("{}/{s}", self.container_tmp_dir())
        } else {
            &format!("{}/stdout", self.container_tmp_dir())
        };
        let stderr_file = if let Some(s) = request.stderr_file {
            &format!("{}/{s}", self.container_tmp_dir())
        } else {
            &format!("{}/stderr", self.container_tmp_dir())
        };
        let mut inputs = request.inputs.to_vec();
        crate::ensure!(request.outdir.is_local(), "slurm backend requires a local outdir");
        let outdir = request.outdir.as_local_path()?;
        if let Some(file) = self.jobstore.as_ref().and_then(|s| s.step_dir_file(request.job_outdir)){
            fs::write(&file, format!("{}\n", self.step_dir().display())).with_context(|| 
                format!("Could not record step directory in {}", file.display()))?;
        }
        crate::ensure!(request.tmpdir.is_local(), "slurm backend requires a local tempdir");
        let tmpdir = request.tmpdir.as_local_path()?;
        for file in &mut inputs
            .iter_mut()
            .filter_map(|f| {
                if let FileOrDirectory::File(f) = f {
                    Some(f)
                } else {
                    None
                }
            })
            .filter(|f| f.location.is_none() && f.contents.is_some())
        {
            let file_uuid = &Uuid::new_v4().to_string()[0..8];
            let location = tmpdir.join(file_uuid);
            debug!("Writing File literal to {:?}", location);
            fs::write(&location, file.contents.as_ref().unwrap()).with_context(|| {
                format!("Could not lock in File Literal at {}", location.display())
            })?;
            file.location = Some(
                Url::from_file_path(&location)
                    .map_err(|()| {
                        anyhow::anyhow!("Could not create URL from {}", location.display())
                    })?
                    .to_string(),
            );
        }
        let mut args = request.command.iter().map(ToString::to_string).collect::<Vec<_>>();

        let (extras, mounts): (Vec<_>, Vec<_>) = request.mounts.iter().cloned().partition(|m| {
            !m.target.to_file_path().unwrap().starts_with(&outdir) && request.use_container
        });
        if request.docker.is_some() {
            let resolved = crate::backend::resolve_docker_requirement(
                request.docker,
                DEFAULT_DOCKER_CONTAINER,
            );

            let df = match &resolved.dockerfile {
                Some(StringOrInclude::Include(include)) => Some(include.include.clone()),
                Some(StringOrInclude::String(s)) => {
                    let tmp = request.tmpdir.join("Dockerfile")?;
                    self.storage
                        .upload_bytes(s.as_bytes(), &tmp.as_url()?)
                        .await?;
                    Some(tmp.as_local_path()?.to_string_lossy().into_owned())
                }
                None => None,
            };
            let img = if df.is_none() {
                self.images.get(self.resolve_image(resolved.image_id)?, &token).await?
            } else {
                resolved.image_id
            };
            let options = ContainerBuildOptions::builder()
                .docker_image_id(img)
                .network(request.network)
                .engine(self.container_engine)
                .env(request.env.clone())
                .outdir(self.container_work_dir())
                .tmpdir(request.runtime.tmpdir.to_string_lossy())
                .workdir(request.execution_path)
                .maybe_docker_file(df)
                .mounts(extras)
                .build();
            let staged = inputs.iter().cloned().map(|mut i| {
                if let Some(path) = i.path().cloned() {
                    let url = Url::from_file_path(&path)
                        .map_err(|()| anyhow::anyhow!("Unable to create URL form {:?}", path))?;
                    i.set_location(Some(url.to_string()));
                }
                Ok(i)
            }).collect::<crate::Result<Vec<_>>>()?;
            args = build_container_command(args, &staged, options, request.specificationdir)?;
        }
        let (cores, ram) = get_resources(request.resources, request.runtime);
        //build crankshaft task object
        #[allow(clippy::cast_precision_loss)]
        let mut task = Task::builder()
            .name(request.id)
            .maybe_description(request.description)
            .executions(nonempty![
                Execution::builder()
                    .work_dir(self.container_work_dir())
                    .env(request.env.clone())
                    .program(&args[0])
                    .args(&args[1..])
                    .images(["unsupported"])
                    .expect("image list must not be empty")
                    .stdout(stdout_file)
                    .stderr(stderr_file)
                    .maybe_stdin(request.stdin_file)
                    .build()
            ])
            .resources(
                Resources::builder()
                    .maybe_cpu(cores.map(|c| c as f64))
                    .maybe_disk(outdir_limit_in_gib(request.resources, request.runtime))
                    .maybe_ram(ram.map(|r| r as f64 / 1024.0))
                    .build(),
            )
            .build();

        for input in &inputs {
            mount_input(&mut task, input)?;
        }

        for mount in mounts {
            let inputs = mount_workdir_item(
                mount.clone(),
                &request.outdir.as_url()?,
                request.execution_path,
                request.use_container,
                self.storage(),
                MountStrategy::Local,
            )
            .await?;
            for input in inputs {
                task.add_input(input);
            }
        }

        task.add_input(
            Input::builder()
                .name("outdir")
                .contents(Contents::Path(outdir.clone()))
                .path(self.container_work_dir())
                .ty(input::Type::Directory)
                .read_only(false)
                .build(),
        );

        task.add_input(
            Input::builder()
                .name("tmpdir")
                .contents(Contents::Path(tmpdir.clone()))
                .path(self.container_tmp_dir())
                .ty(input::Type::Directory)
                .read_only(false)
                .build(),
        );

        let stderr_out = crate::backend::resolve_output_location(
            request.stderr_file,
            "stderr",
            request.outdir,
            request.tmpdir,
            request.eval_context,
        )?;
        task.add_output(
            Output::builder()
                .name("stderr")
                .path(stderr_file)
                .url(stderr_out.as_url()?)
                .ty(output::Type::File)
                .build(),
        );

        let stdout_out = crate::backend::resolve_output_location(
            request.stdout_file,
            "stdout",
            request.outdir,
            request.tmpdir,
            request.eval_context,
        )?;
        task.add_output(
            Output::builder()
                .name("stdout")
                .path(stdout_file)
                .url(stdout_out.as_url()?)
                .ty(output::Type::File)
                .build(),
        );

        task.add_output(
            Output::builder()
                .name("workdir")
                .path(self.container_work_dir())
                .url(Url::from_file_path(&outdir).unwrap())
                .ty(output::Type::Directory)
                .build(),
        );
        let timelimit = crate::backend::evaluate_timelimit(request.timelimit, request.eval_context)
            .and_then(|t| u64::try_from(t).ok()).filter(|t| *t > 0);
        let backend = self.backend.with_linked_inputs(request.docker.is_some()).with_time_limit(timelimit)
            .with_job_id_file(self.jobstore.as_ref().and_then(|s| s.job_id_file(request.job_outdir)));
        let exit_status = crate::backend::run_with_timelimit(
            &backend,
            task,
            token,
            None,
            request.eval_context,
        )
        .await?;

        let finished_at = Utc::now().naive_utc();
        Ok(TaskExecutionResult {
            exit_status,
            stdout_file: stdout_out,
            stderr_file: stderr_out,
            started_at: Some(started_at),
            finished_at: Some(finished_at),
        })
    }

    fn task_scoped(&self) -> Arc<dyn TaskBackend> {
        Arc::new(SlurmBackend {
            uuid: Uuid::new_v4().to_string()[..8].to_string(),
            container_engine: self.container_engine,
            storage: self.storage(),
            data_store: self.data_store.clone(),
            base_path: self.base_path.clone(),
            image_path: self.image_path.clone(),
            backend: self.backend.clone(),
            jobstore: self.jobstore.clone(),
            images: self.images.clone(),
        }) as Arc<dyn TaskBackend>
    }

    fn storage(&self) -> Arc<StorageBackend> {
        self.storage.clone()
    }

    fn container_input_dir(&self) -> String {
        self.step_dir().join("inputs").to_string_lossy().into_owned()
    }
    fn container_work_dir(&self) -> String {
        self.step_dir().join("work").to_string_lossy().into_owned()
    }
    fn container_tmp_dir(&self) -> String {
        self.step_dir().join("tmp").to_string_lossy().into_owned()
    }

    fn data_store(&self) -> &StoragePath {
        &self.data_store
    }

    fn get_jobstore(&self) -> Option<Arc<Jobstore>> {
        self.jobstore.clone()
    }
    
    fn cancel_orphaned_jobs(&self, orphans: &OrphanedJobs) {
        self.backend.cancel_jobs(&orphans.job_ids);
        for dir in &orphans.step_dirs {
            let is_step_dir = dir.parent() == Some(self.base_path.as_path()) && dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() == 8 
                && n.chars().all(|c| c.is_ascii_hexdigit())) && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
            if is_step_dir {
                warn!("Removing {} left by an interrupted run", dir.display());
                if let Err(e) = remove_dir_all(dir) {
                    warn!("Could not remove {}: {e}", dir.display());
                }
            }
        }
    }
}

impl Drop for SlurmBackend {
    fn drop(&mut self) {
        if fs::exists(self.container_input_dir()).unwrap_or_default() && let Err(e) = fs::remove_dir_all(self.container_input_dir()) {
            warn!("Could not remove backend's input directory: {e}");
        }
        if fs::exists(self.container_tmp_dir()).unwrap_or_default() && let Err(e) = fs::remove_dir_all(self.container_tmp_dir()) {
            warn!("Could not remove backend's tmp directory: {e}");
        }
        if fs::exists(self.container_work_dir()).unwrap_or_default() && let Err(e) = fs::remove_dir_all(self.container_work_dir()) {
            warn!("Could not remove backend's working directory: {e}");
        }
        if fs::exists(self.step_dir()).unwrap_or_default() && let Err(e) = fs::remove_dir_all(self.step_dir()){
            warn!("Could not remove backend's directory {}: {e}", self.step_dir().display());
        }
    }
}

fn get_resources(rr: Option<&ResourceRequirement>, rt: &Runtime) -> (Option<u64>, Option<u64>){
    let cores = rr.is_some_and(|rr| rr.cores_min.is_some() || rr.cores_max.is_some()).then_some(rt.cores);
    let ram  = rr.is_some_and(|rr| rr.ram_min.is_some() || rr.ram_max.is_some()).then_some(rt.ram);
    (cores, ram)
}

fn outdir_limit_in_gib(rr: Option<&ResourceRequirement>, rt: &Runtime) -> Option<f64> {
    #[allow(clippy::cast_precision_loss)]
    rr.is_some_and(|rr| rr.outdir_max.is_some()).then(|| rt.outdir_size as f64 / 1024.0)
}

#[derive(Debug)]
struct ImageCache {
    dir: PathBuf,
    cmd: String,
    lock: tokio::sync::Mutex<()>,
}

impl ImageCache {
    fn new(dir: PathBuf, cmd: String) -> Self {
        Self { dir, cmd, lock: tokio::sync::Mutex::default() }
    }
    async fn get(&self, img: String, token: &CancellationToken) -> crate::Result<String> {
        if Path::new(&img).exists() {
            return Ok(img);
        }
        let src = match img.split_once("://") {
            None if img.rsplit('/').next().is_some_and(|n| !n.contains(':') && !n.contains('@')) => format!("docker://{img}:latest"),
            None => format!("docker://{img}"),
            Some(("docker" | "library" | "oras", _)) => img.clone(),
            Some(_) => return Ok(img),
        };
        let name = src.replace(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'), "_");
        let file = self.dir.join(format!("{name}.sif"));
        let _pulling = self.lock.lock().await;
        if file.exists() {
            return Ok(file.to_string_lossy().into_owned());
        }
        fs::create_dir_all(&self.dir).with_context(|| format!("Could not create {}", self.dir.display()))?;
        let tmp = file.with_extension(format!("{}.tmp", Uuid::new_v4()));
        info!("Pulling {src}");
        let mut cmd = tokio::process::Command::new(&self.cmd);
        cmd.arg("pull").arg(&tmp).arg(&src).stdin(std::process::Stdio::null()).kill_on_drop(true);
        let output = tokio::select! {
            () = token.cancelled() => {
                let _ = fs::remove_file(&tmp);
                crate::bail!("Pulling {src} was cancelled")
            }
            output = cmd.output() => output,
        };
        let output = match output {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                warn!("{:?} is not available, the compute nodes pull {src}", self.cmd);
                return Ok(img);
            }
            output => output.with_context(|| format!("Could not run {:?} pull", self.cmd))?,
        };
        if !output.status.success() {
            let _ = fs::remove_file(&tmp);
            crate::bail!("Could not pull {src}: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        fs::rename(&tmp, &file).with_context(|| format!("Could not moveimage to {}", file.display()))?;
        Ok(file.to_string_lossy().into_owned())
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::{create_execution_request, execute};
    use std::{os::unix::fs::PermissionsExt, path::Path};
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_slurm_backend_runs_tool_as_job() {
        let dir = dunce::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata")).unwrap();
        let cluster = tempdir().unwrap();
        let shared = tempdir().unwrap();
        let sbatch = cluster.path().join("sbatch");
        std::fs::write(
        &sbatch,
    r#"#!/bin/sh
                echo "$@" >> "$(dirname "$0")/sbatch.calls"
                script=$(mktemp)
                cat > "$script"
                echo 42
                sh "$script"
                status=$?
                rm -f "$script"
                exit $status
                "#,
        ).unwrap();
        std::fs::set_permissions(&sbatch, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = SlurmConfig::builder().sbatch(sbatch.to_string_lossy().into_owned())
            .sacct("/nonexistent/sacct").sbatch_args(vec!["--partition=test".to_string()]).build();
        let backend = Arc::new(
            SlurmBackend::new(ContainerEngine::Apptainer, Arc::new(StorageBackend::new()),
                StoragePath::from_local(shared.path()), config).unwrap()
        );
        let outdir = tempdir().unwrap();
        let request = create_execution_request(dir.join("cat-tool.cwl"), dir.join("cat-job.json"), Some(outdir.path())).unwrap();
        let result = execute(backend, &request, CancellationToken::new()).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(fs::read_to_string(outdir.path().join("output")).unwrap(), fs::read_to_string(dir.join("hello.txt")).unwrap());
        let calls = fs::read_to_string(cluster.path().join("sbatch.calls")).unwrap();
        assert!(calls.contains("--partition=test"), "{calls}");
        assert!(calls.contains("--wait"), "{calls}");
    }

    #[test]
    fn test_slurm_backend_requires_local_data_store() {
        let url = Url::parse("s3://bucket/prefix/").unwrap();
        let backend = SlurmBackend::new(ContainerEngine::Apptainer, Arc::new(StorageBackend::new()),
            StoragePath::from_url(url), SlurmConfig::default());
        assert!(backend.is_err());
    }
}