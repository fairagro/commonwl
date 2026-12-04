use crate::{
    backend::{
        DEFAULT_DOCKER_CONTAINER, TaskBackend, TaskExecutionRequest, TaskExecutionResult,
        mount::{MountStrategy, mount_input, mount_workdir_item},
    }, 
    docker::{ContainerBuildOptions, ContainerEngine, build_container_command, find_image_file, validate_image_id},
    environment::runtime::Runtime, Jobstore, jobstore::{create_private_dir, OrphanedJobs},
};
use anyhow::Context;
use base16ct::HexDisplay;
use sha1::{Digest, Sha1};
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
use std::{env, fs::{self}, path::{Path, PathBuf}, sync::Arc, time::{Duration, SystemTime}};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn, info};
use url::Url;
use uuid::Uuid;
use indexmap::IndexMap;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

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
pub const GPU_PARTITION: &str = "SLURM_GPU_PARTITION";
pub const GPU_TYPES: &str = "SLURM_GPU_TYPES";
const RUN_PREFIX: &str = ".s4n-run-";
const OWNER_FILE: &str = ".s4n_owner";
const STALE_RUN_AGE: Duration = Duration::from_hours(168);
const HEARTBEAT_INTERVAL: Duration = Duration::from_hours(1);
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
    sinfo: Arc<tokio::sync::OnceCell<String>>,
    images: Arc<ImageCache>,
}

impl SlurmConfig {
    /// Reads the Slurm configuration from the environment variables
    /// # Errors
    /// Return an error if `SLURM_MAX_JOBS` is not a positive numbber or
    /// if `SLURM_GPU_TYPES` is not a list like 'tesla=7.0,a100=8.0'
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
        let gpu_types = match env::var(GPU_TYPES).ok().filter(|v| !v.is_empty()) {
            Some(value) => value.split(',').map(|entry| {
                entry.split_once('=').and_then(|(name, cc)| Some((name.trim().to_owned(), cc.trim().parse::<f64>().ok()?)))
                    .with_context(|| format!("{GPU_TYPES} must look like 'tesla=7.0,a100=8.0', got '{entry}'"))
            }).collect::<anyhow::Result<Vec<_>>>()?,
            None => Vec::new(),
        };
        Ok(Self::builder().sbatch_args(sbatch_args).gpu_types(gpu_types).maybe_log_dir(path(LOG_DIR)).maybe_image_path(path(IMAGE_PATH))
            .maybe_gpu_partition(env::var(GPU_PARTITION).ok().filter(|p| !p.is_empty())).maybe_max_jobs(max_jobs).maybe_jobstore(path(JOB_STORE_ENV)).restart(restart).build())
    }
}

impl SlurmBackend {
    /// Creates a new `SlurmBackend` instance with the given configuration
    /// # Errors
    /// Returns an error if container engine is not Apptainer or Singularity or if `data_store` is not on a local filesystem or 
    /// if the run directory cannot be created or if the image directory does not exist or if the jobstore cant be opened or
    /// if a request is requested without a jobstore
    pub fn new(
        container_engine: ContainerEngine,
        storage: Arc<StorageBackend>,
        data_store: &StoragePath,
        slurm_config: SlurmConfig,
    ) -> crate::Result<Self> {
        let apptainer = container_engine == ContainerEngine::Apptainer || container_engine == ContainerEngine::Singularity;
        crate::ensure!(apptainer, "{container_engine} is not supported on slurm, use apptainer or singularity");
        crate::ensure!(data_store.is_local(),"slurm requires a data store on a filesystem that is shared with the clusters compute nodes");
        let shared_dir = data_store.as_local_path()?;
        fs::create_dir_all(&shared_dir).with_context(|| format!("Could not create {}", shared_dir.display()))?;
        let uuid = Uuid::new_v4().to_string()[..8].to_string();
        let base_path = shared_dir.join(format!("{RUN_PREFIX}{uuid}"));
        create_private_dir(&base_path).with_context(|| format!("Could not create {}", base_path.display()))?;
        fs::write(base_path.join(OWNER_FILE), "").with_context(|| format!("Could not create {}", base_path.join(OWNER_FILE).display()))?;
        remove_abandoned_runs(&shared_dir, &base_path);
        let data_store = StoragePath::from_local(&base_path);
        let image_path = slurm_config.image_path.clone().or_else(|| env::var_os(IMAGE_PATH).map(PathBuf::from))
            .filter(|p| !p.as_os_str().is_empty()).map(std::path::absolute).transpose()?;
        if let Some(path) = &image_path {
            crate::ensure!(path.is_dir(), "image directory {} does not exist", path.display());
        } else if apptainer {
            warn!("No image directory set, set {IMAGE_PATH} if they exist locally.");
        }
        let jobstore = slurm_config.jobstore.as_ref().map(|d| Jobstore::new(d, slurm_config.restart)).transpose()?.map(Arc::new);
        if slurm_config.restart && jobstore.is_none() {
            crate::bail!("restarting a workflow requires a job store ({JOB_STORE_ENV})");
        }
        let backend = Arc::new(SlurmCommandBackend::new(storage.clone(), slurm_config));
        let images = Arc::new(ImageCache::new(base_path.join("images"), container_engine.to_string()));
        Ok(Self {
            uuid,
            sinfo: Arc::default(),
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
    /// Creates a new `SlurmBackend` from environment variables
    /// # Errors
    /// Returns an error if `SLURM_SHARED_DIR` is unset or does not exist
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
        Self::new(container_engine, storage, &StoragePath::from_local(&shared_dir), config)
    }

    fn step_dir(&self) -> PathBuf {
        self.base_path.join(&self.uuid)
    }
    
    fn resolve_image(&self, img: String) -> crate::Result<String> {
        validate_image_id(&img, self.container_engine)?;
        let apptainer =  self.container_engine == ContainerEngine::Apptainer || self.container_engine == ContainerEngine::Singularity;
        let Some(dir) = &self.image_path else {
            return Ok(img);
        };
        if !apptainer {
            return Ok(img);
        }
        if let Ok(path) = fs::canonicalize(&img) && path.starts_with(fs::canonicalize(dir)?) {
            return Ok(path.to_string_lossy().into_owned());
        }
        let Some(path) = find_image_file(&img, dir) else {
            warn!("No prebuilt image for {img} in {} ({IMAGE_PATH}), the image is pulled.", dir.display());
            return Ok(img);
        };
        debug!("Using {} for {img}", path.display());
        Ok(path.to_string_lossy().into_owned())
    }

    async fn gpu_requirement(&self, wanted: u64, requirement: Option<&str>) -> RequestedGpu {
        let config = self.backend.config();
        let sinfo = self.sinfo.get_or_init(|| async {
            let mut cmd = tokio::process::Command::new(&config.sinfo);
            cmd.args(["-h", "-o", "%P|%G"]);
            match cmd.stdin(std::process::Stdio::null()).kill_on_drop(true).output().await {
                Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).into_owned(),
                Ok(output) => {
                    warn!("`{}` failed: {}", config.sinfo, String::from_utf8_lossy(&output.stderr).trim());
                    String::new()
                }
                Err(e) => {
                    warn!("Unable to run `{}`: {e}", config.sinfo);
                    String::new()
                }
            }
        }).await;
        let req = requirement.and_then(|c| c.split(',').filter_map(|c| c.trim().parse::<f64>().ok()).reduce(f64::min));
        let req = req.filter(|required| {
            let known = parse_sinfo(sinfo).iter().flat_map(|l| &l.gpus).any(|(ty, _)| check_version(ty.as_deref(), *required));
            if !known {
                warn!("There is no GPU type of the cluster that can fulfill the requirement {required}");
            }
            known
        });
        let explicit = partition_of(&config.sbatch_args).or(config.gpu_partition.as_deref());
        let (available, partition) = choose_gpu_partition(sinfo, explicit, wanted, req);
        let gres_type = req.and_then(|r| choose_gpu_type(sinfo, explicit.or(partition.as_deref()), wanted, r));
        RequestedGpu { available, partition, gres_type }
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
        let _heartbeat = Heartbeat::start(self.base_path.join(OWNER_FILE));   
        let timelimit = crate::backend::evaluate_timelimit(request.timelimit, request.eval_context);
        crate::ensure!(timelimit.is_none_or(|t| t >= 0), "The time limit must not be negative, got {}", timelimit.unwrap_or_default());
        let timelimit = timelimit.and_then(|t| u64::try_from(t).ok()).filter(|t| *t > 0);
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
                let (gpus, gpu_partition, gpu_type) = match request.gpus {
            Some(wanted) => {
                let RequestedGpu { available, partition, gres_type } = 
                    self.gpu_requirement(wanted, request.gpu_compute_capability).await;
                if !request.gpus_from_hint {
                    (Some(wanted), partition, gres_type)
                } else if available == 0 {
                    warn!("CUDARequirement is only a hint and no GPU that matches requirement was found, the step runs without a GPU");
                    (None, None, None)
                } else {
                    (Some(wanted.min(available)), partition, gres_type)
                }
            }
            None => (None, None, None),
        };
        if let Some(partition) = &gpu_partition {
            info!("{partition} was chosen to run the step");
        }
        let (mut extras, mut mounts) = (Vec::new(), Vec::new());
        for mount in request.mounts.iter().cloned() {
            let target = mount.target.to_file_path().map_err(|()| anyhow::anyhow!("The mount target {} is not a local path", mount.target))?;
            if !target.starts_with(&outdir) && request.use_container {
                extras.push(mount);
            } else {
                mounts.push(mount);
            }
        }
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
            .env(IndexMap::new())
            .outdir(self.container_work_dir())
            .tmpdir(request.runtime.tmpdir.to_string_lossy())
            .workdir(request.execution_path)
            .maybe_docker_file(df)
            .mounts(extras)
            .gpu(gpus.is_some())
            .build();
        let staged = inputs.iter().cloned().map(|mut i| {
            if let Some(path) = i.path().cloned() {
                let url = Url::from_file_path(&path)
                    .map_err(|()| anyhow::anyhow!("Unable to create URL form {path:?}"))?;
                i.set_location(Some(url.to_string()));
            }
            Ok(i)
        }).collect::<crate::Result<Vec<_>>>()?;
        args = build_container_command(args, &staged, options, request.specificationdir)?;
        let (cores, ram) = get_resources(request.resources, request.runtime);
        //build crankshaft task object
        #[allow(clippy::cast_precision_loss)]
        let mut task = Task::builder()
            .name(request.id)
            .maybe_description(request.description)
            .executions(nonempty![
                Execution::builder()
                    .work_dir(self.container_work_dir())
                    .env(container_env_vars(self.container_engine, request.env))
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
                    .maybe_gpu(gpus)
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
        let outdir_url = Url::from_file_path(&outdir)
            .map_err(|()| anyhow::anyhow!("Could not create URL from {}, the outdir must be an absolute path", outdir.display()))?;
        task.add_output(
            Output::builder()
                .name("workdir")
                .path(self.container_work_dir())
                .url(outdir_url)
                .ty(output::Type::Directory)
                .build(),
        );
        let backend = self.backend.with_gpu_placement(gpu_partition, gpu_type).with_linked_inputs(true).with_time_limit(timelimit)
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
            sinfo: self.sinfo.clone(),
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
            let is_step_dir = dir.parent().and_then(Path::file_name).is_some_and(|run| run.to_string_lossy().starts_with(RUN_PREFIX))
                && dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() == 8 && n.chars().all(|c| c.is_ascii_hexdigit()))
                && fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
            if is_step_dir {
                warn!("Removing {} left by an interrupted run", dir.display());
                if let Err(e) = remove_dir_ro(dir) {
                    warn!("Could not remove {}: {e}", dir.display());
                }
            }
        }
    }
}

impl Drop for SlurmBackend {
    fn drop(&mut self) {
        if fs::exists(self.container_input_dir()).unwrap_or_default() && let Err(e) = remove_dir_ro(Path::new(&self.container_input_dir())) {
            warn!("Could not remove backend's input directory: {e}");
        }
        if fs::exists(self.container_tmp_dir()).unwrap_or_default() && let Err(e) = remove_dir_ro(Path::new(&self.container_tmp_dir())) {            warn!("Could not remove backend's tmp directory: {e}");
        }
        if fs::exists(self.container_work_dir()).unwrap_or_default() && let Err(e) = remove_dir_ro(Path::new(&self.container_work_dir())) {
            warn!("Could not remove backend's working directory: {e}");
        }
        if fs::exists(self.step_dir()).unwrap_or_default() && let Err(e) = remove_dir_ro(&self.step_dir()){
             warn!("Could not remove backend's directory {}: {e}", self.step_dir().display());
        }
        if self.base_path.ends_with(format!("{RUN_PREFIX}{}", self.uuid)) && let Err(e) = remove_dir_ro(&self.base_path) {
            warn!("Could not remove {}, remove it by hand: {e}", self.base_path.display()); 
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

struct RequestedGpu {
    available: u64,
    partition: Option<String>,
    gres_type: Option<String>,
}

fn gpu_capability(ty: &str) -> Option<f64> {
    Some(match ty.to_ascii_lowercase().as_str() {
        "k40" | "kepler" => 3.5,
        "k80" => 3.7,
        "maxwell" | "m40" => 5.2,
        "pascal" | "p100" => 6.0,
        "p40" => 6.1,
        "volta" | "v100" => 7.0,
        "turing" | "t4" => 7.5,
        "a100" | "a30" | "ampere" => 8.0,
        "a40" | "a10" | "a16" | "a2" | "rtx3090" | "rtx_3090" => 8.6,
        "ada" | "l4" | "l40" | "l40s" => 8.9,
        "hopper" | "h100" | "h200" | "gh200" => 9.0,
        "blackwell" | "b100" | "b200" => 10.0,
        _ => return None,
    })
}

fn check_version(ty: Option<&str>, required: f64) -> bool {
    ty.and_then(gpu_capability).is_some_and(|g| g >= required)
}

fn max_gpus_per_node(sinfo: &str, partition: Option<&str>, required: Option<f64>) -> u64 {
    parse_sinfo(sinfo).iter().filter(|l| l.is_in(partition)).map(|l| {
        l.gpus.iter().filter(|(ty, _)| required.is_none_or(|r| check_version(ty.as_deref(), r))).map(|(_, n)| n).sum::<u64>()
    }).max().unwrap_or(0)
}

fn choose_gpu_partition(sinfo: &str, explicit: Option<&str>, wanted: u64, required: Option<f64>) -> (u64, Option<String>) {
    let def = max_gpus_per_node(sinfo, explicit, required);
    if explicit.is_some() || def >= wanted.max(1) {
        return (def, None);
    }
    let mut names = Vec::new();
    for name in parse_sinfo(sinfo).into_iter().filter_map(|l| l.partition) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let partitions = names.into_iter().map(|n| { let g = max_gpus_per_node(sinfo, Some(&n), required); (n, g) }).filter(|(_, g)| *g > def).collect::<Vec<_>>();
    let fullfiled = partitions.iter().filter(|(_, g)| *g >= wanted).min_by_key(|(_, g)| *g);
    match fullfiled.or_else(|| partitions.iter().max_by_key(|(_, g)| *g)) {
        Some((name, gpus)) => (*gpus, Some(name.clone())),
        None => (def, None),
    }
}

fn choose_gpu_type(sinfo: &str, partition: Option<&str>, wanted: u64, required: f64) -> Option<String> {
    let mut types: Vec<(String, u64)> = Vec::new();
    let mut all_fine = true;
    for (ty, n) in parse_sinfo(sinfo).iter().filter(|l| l.is_in(partition)).flat_map(|l| &l.gpus) {
        match ty.as_ref().filter(|ty| check_version(Some(ty), required)) {
            Some(ty) => match types.iter_mut().find(|(t, _)| t == ty) {
                Some((_, max)) => *max = (*max).max(*n),
                None => types.push((ty.clone(), *n)),
            },
            None => all_fine = false,
        }
    }
    if all_fine {
        return None;
    }
    types.sort_by(|(a, _), (b, _)| gpu_capability(a).partial_cmp(&gpu_capability(b)).unwrap_or(std::cmp::Ordering::Equal));
    types.iter().find(|(_, n)| *n >= wanted).or_else(|| types.iter().max_by_key(|(_, n)| *n)).map(|(t, _)| t.clone())
}

fn parse_sinfo(sinfo: &str) -> Vec<SinfoGPU> {
    sinfo.lines().map(|l| {
        let (name, gres) = l.split_once('|').map_or((None, l), |(n, g)| (Some(n.trim()), g));
        let gpus = gres.trim().split(',').filter_map(|gres| {
            let mut parts = gres.split('(').next()?.split(':');
            (parts.next()? == "gpu").then_some(())?;
            let rest = parts.collect::<Vec<_>>();
            let count = rest.last().and_then(|n| n.parse::<u64>().ok());
            let ty = rest.first().filter(|t| t.parse::<u64>().is_err()).map(|t| (*t).to_owned());
            Some((ty, count.unwrap_or(1)))
        }).collect();
        SinfoGPU {
            partition: name.map(|n| n.trim_end_matches('*').to_owned()),
            default: name.is_some_and(|n| n.ends_with('*')),
            gpus,
        }
    }).collect()
}

struct SinfoGPU {
    partition: Option<String>,
    default: bool,
    gpus: Vec<(Option<String>, u64)>,
}

impl SinfoGPU {
    fn is_in(&self, partition: Option<&str>) -> bool {
        self.partition.as_deref().is_none_or(|name| partition.map_or(self.default, |p| p == name))
    }
}

fn partition_of(sbatch_args: &[String]) -> Option<&str> {
    let mut args = sbatch_args.iter();
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--partition=").or_else(|| arg.strip_prefix("-p").filter(|v| !v.is_empty() && !v.starts_with('-'))) {
            return Some(value);
        }
        if arg == "--partition" || arg == "-p" {
            return args.next().map(String::as_str);
        }
    }
    None
}

fn remove_abandoned_runs(shared_dir: &Path, own: &Path) {
    for entry in fs::read_dir(shared_dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path == own || !entry.file_name().to_string_lossy().starts_with(RUN_PREFIX) {
            continue;
        }
        let is_my_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && owned_by_user(&m));
        if !is_my_dir {
            continue;
        }
        let is_stale = fs::metadata(path.join(OWNER_FILE)).and_then(|metadata| metadata.modified())
            .ok().and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > STALE_RUN_AGE);
        if !is_stale {
            continue;
        }
        warn!("Removing {} left by an abandoned run", path.display());
        if let Err(error) = remove_dir_ro(&path) {
            warn!("Unable to remove {}: {error}", path.display());
        }
    }
}

#[cfg(unix)]
fn owned_by_user(metadata: &fs::Metadata) -> bool {
    metadata.uid() == nix::unistd::Uid::current().as_raw()
}

#[cfg(not(unix))]
fn owned_by_user(_metadata: &fs::Metadata) -> bool {
    false
}

struct Heartbeat(tokio::task::JoinHandle<()>);

impl Heartbeat {
    fn start(owner_file: PathBuf) -> Self {
        Self(tokio::spawn(async move {
            let mut int = tokio::time::interval(HEARTBEAT_INTERVAL);
            loop {
                int.tick().await;
                let _ = tokio::fs::write(&owner_file, "").await;
            }
        }))
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn remove_dir_ro(dir: &Path) -> std::io::Result<()> {
    if let Ok(()) = fs::remove_dir_all(dir) { Ok(()) } else {
        make_writable(dir);
        fs::remove_dir_all(dir)
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn make_writable(path: &Path) {
    #[cfg(unix)]
    {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return;
        };
        if !metadata.is_dir() {
            return;
        }
        let perm = fs::Permissions::from_mode(metadata.permissions().mode() | 0o700);
        let _ = fs::set_permissions(path, perm);
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            make_writable(&entry.path());
        }
    }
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
        let file = self.dir.join(cache_img_name(&src));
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

fn cache_img_name(src: &str) -> String {
    let name = src.chars().take(100).map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect::<String>();
    let h = Sha1::digest(src.as_bytes());
    format!("{name}-{}.sif", HexDisplay(&h[..8]))
}

fn container_env_vars(engine: ContainerEngine, env: &IndexMap<String, String>) -> IndexMap<String, String> {
    let prefix = if engine == ContainerEngine::Singularity { "SINGULARITYENV_" } else { "APPTAINERENV_" };
    env.iter()
        .filter(|(key, _)| *key != "HOME" && *key != "TMPDIR")
        .map(|(key, value)| (format!("{prefix}{key}"), value.clone()))
        .collect()
}


#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::{create_execution_request, execute};
    use std::{os::unix::fs::PermissionsExt, path::Path};
    use tempfile::tempdir;

    fn script(dir: &Path, name: &str, body: &str) -> String {
        use std::io::Write as _;
        let path = dir.join(name);
        let mut writer = std::process::Command::new("sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        writer.stdin.take().unwrap().write_all(body.as_bytes()).unwrap();
        assert!(writer.wait().unwrap().success());
        path.to_string_lossy().into_owned()
    }

    fn backend(shared: &Path, config: SlurmConfig) -> crate::Result<SlurmBackend> {
        SlurmBackend::new(ContainerEngine::Apptainer, Arc::new(StorageBackend::new()), &StoragePath::from_local(shared), config)
    }

     #[tokio::test]
    async fn test_slurm_backend_runs_tool_as_job() {
        let dir = dunce::canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata")).unwrap();
        let cluster = tempdir().unwrap();
        let shared = tempdir().unwrap();
        let sbatch = script(cluster.path(), "sbatch",
    r#"#!/bin/sh
                echo "$@" >> "$(dirname "$0")/sbatch.calls"
                script=$(mktemp)
                cat > "$script"
                echo 42
                PATH="$(dirname "$0"):$PATH" sh "$script"
                status=$?
                rm -f "$script"
                exit $status
                "#);
        script(
            cluster.path(),
            "apptainer",
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do case \"$1\" in *://*|*.sif) shift; break;; esac; shift; done\n[ $# -gt 0 ] || exit 97\nexec \"$@\"\n",
        );
        let config = SlurmConfig::builder().sbatch(sbatch)
            .sacct("/nonexistent/sacct").sbatch_args(vec!["--partition=test".to_string()]).build();
        let backend = Arc::new(
            SlurmBackend::new(ContainerEngine::Apptainer, Arc::new(StorageBackend::new()),
                &StoragePath::from_local(shared.path()), config).unwrap()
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
            &StoragePath::from_url(url), SlurmConfig::default());
        assert!(backend.is_err());
    }

    #[test]
    fn test_backend_setup_and_cleanup() {
        let shared = tempdir().unwrap();
        let s = shared.path();
        assert!(SlurmBackend::new(ContainerEngine::Docker, Arc::new(StorageBackend::new()),
            &StoragePath::from_local(s), SlurmConfig::default()).is_err());
        assert!(backend(s, SlurmConfig::builder().restart(true).build()).is_err());
        assert!(backend(s, SlurmConfig::builder().image_path(s.join("missing")).build()).is_err());
        let b = backend(s, SlurmConfig::builder().jobstore(s.join("jobstore")).build()).unwrap();
        let base = b.base_path.clone();
        assert!(b.get_jobstore().is_some() && base.join(OWNER_FILE).is_file());
        assert_eq!(b.data_store(), &StoragePath::from_local(&base));
        drop(b.task_scoped());
        assert!(base.exists(), "a task scoped backend keeps the run directory");
        let (step, other) = (base.join("abcd1234"), base.join("keep-me"));
        fs::create_dir_all(step.join("ro")).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::set_permissions(step.join("ro"), fs::Permissions::from_mode(0o500)).unwrap();
        b.cancel_orphaned_jobs(&OrphanedJobs { job_ids: Vec::new(), step_dirs: vec![step.clone(), other.clone()] });
        assert!(!step.exists() && other.exists());
        drop(b);
        assert!(!base.exists());
        let runs = ["own", "fresh", "stale"].map(|n| s.join(format!("{RUN_PREFIX}{n}")));
        let unrelated = s.join("unrelated");
        let old = SystemTime::now() - STALE_RUN_AGE - Duration::from_hours(1);
        for (dir, stale) in [(&runs[0], true), (&runs[1], false), (&runs[2], true), (&unrelated, true)] {
            fs::create_dir_all(dir).unwrap();
            let owner = fs::File::create(dir.join(OWNER_FILE)).unwrap();
            if stale {
                owner.set_modified(old).unwrap();
            }
        }
        remove_abandoned_runs(s, &runs[0]);
        assert!(runs[0].exists() && runs[1].exists() && unrelated.exists() && !runs[2].exists());
    }

    #[tokio::test]
    async fn test_gpu_selection() {
        let sinfo = "cpu*|(null)\ngpu|gpu:a100:4(S:0-1),gpu:v100:2\nsmall|gpu:t4:1\n";
        assert_eq!(parse_sinfo(sinfo)[1].gpus, vec![(Some("a100".to_string()), 4), (Some("v100".to_string()), 2)]);
        assert!(parse_sinfo("gpu:2")[0].is_in(Some("any")));
        assert_eq!(choose_gpu_partition(sinfo, None, 2, None), (6, Some("gpu".to_string())));
        assert_eq!(choose_gpu_partition(sinfo, None, 10, None), (6, Some("gpu".to_string())));
        assert_eq!(choose_gpu_partition(sinfo, Some("small"), 2, None), (1, None));
        assert_eq!(choose_gpu_partition("cpu*|(null)", None, 1, None), (0, None));
        assert_eq!(choose_gpu_type(sinfo, Some("gpu"), 2, 8.0), Some("a100".to_string()));
        assert_eq!(choose_gpu_type(sinfo, Some("gpu"), 16, 8.0), Some("a100".to_string()));
        assert_eq!(choose_gpu_type(sinfo, Some("gpu"), 2, 6.0), None);
        let args = |a: &[&str]| a.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(partition_of(&args(&["-pgpu"])), Some("gpu"));
        assert_eq!(partition_of(&args(&["--partition", "gpu"])), Some("gpu"));
        assert_eq!(partition_of(&args(&["--mem=1G"])), None);
        let dir = tempdir().unwrap();
        let fake = script(dir.path(), "sinfo", &format!("#!/bin/sh\ncat <<'EOF'\n{sinfo}EOF\n"));
        let b = backend(dir.path(), SlurmConfig::builder().sinfo(fake).build()).unwrap();
        let gpu = b.gpu_requirement(2, Some("8.0")).await;
        assert_eq!((gpu.available, gpu.partition.as_deref(), gpu.gres_type.as_deref()), (4, Some("gpu"), Some("a100")));
        assert_eq!(b.gpu_requirement(1, Some("12.0")).await.gres_type, None, "unknown requirements are ignored");
        let b = backend(dir.path(), SlurmConfig::builder().sinfo("/nonexistent/sinfo").build()).unwrap();
        assert_eq!(b.gpu_requirement(1, None).await.available, 0);
    }

    #[tokio::test]
    async fn test_images() {
        let dir = tempdir().unwrap();
        let d = dir.path();
        let token = CancellationToken::new();
        let prebuilt = d.join("prebuilt");
        fs::create_dir_all(&prebuilt).unwrap();
        fs::write(prebuilt.join("ubuntu_latest.sif"), "").unwrap();
        let b = backend(d, SlurmConfig::builder().image_path(prebuilt.clone()).build()).unwrap();
        assert!(b.resolve_image("ubuntu".to_string()).unwrap().ends_with("ubuntu_latest.sif"));
        let inside = prebuilt.join("ubuntu_latest.sif").to_string_lossy().into_owned();
        assert!(b.resolve_image(inside).unwrap().ends_with("ubuntu_latest.sif"));
        assert_eq!(b.resolve_image("alpine:3".to_string()).unwrap(), "alpine:3");
        assert!(b.resolve_image("-bad".to_string()).is_err());
        let cache = ImageCache::new(d.join("cache"), "/nonexistent/apptainer".to_string());
        let local = prebuilt.join("ubuntu_latest.sif").to_string_lossy().into_owned();
        for img in [local.as_str(), "shub://x/y", "alpine:3"] {
            assert_eq!(cache.get(img.to_string(), &token).await.unwrap(), img);
        }
        let pull = script(d, "apptainer", "#!/bin/sh\n[ \"$1\" = pull ] && touch \"$2\"\n");
        let cache = ImageCache::new(d.join("cache2"), pull);
        let pulled = cache.get("busybox".to_string(), &token).await.unwrap();
        assert!(Path::new(&pulled).is_file());
        assert_eq!(cache.get("busybox".to_string(), &token).await.unwrap(), pulled);
        let cache = ImageCache::new(d.join("cache3"), script(d, "failing", "#!/bin/sh\nexit 1\n"));
        assert!(cache.get("busybox".to_string(), &token).await.is_err());
        assert!(container_env_vars(ContainerEngine::Singularity, &IndexMap::from([("A".to_string(), "b".to_string())])).contains_key("SINGULARITYENV_A"));
    }
}