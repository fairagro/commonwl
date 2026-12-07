use crate::{
    environment::workdir::{self, WorkDirMount},
    string_url_to_file_path,
};
use bollard::{Docker, body_full, query_parameters::BuildImageOptions};
use bon::Builder;
use cwl_core::files::FileOrDirectory;
use futures_util::TryStreamExt;
use indexmap::IndexMap;
use std::{
    fmt::Display,
    io::BufRead,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
};

/// builds a Docker container using the bollard Docker client
pub(crate) async fn build_container(
    client: &Docker,
    docker_file: impl AsRef<Path>,
    tag: &str,
) -> crate::Result<()> {
    let mut archive = tar::Builder::new(vec![]);

    archive.append_path_with_name(docker_file, "Dockerfile")?;
    let tarball = archive.into_inner()?;

    let options = BuildImageOptions {
        dockerfile: "Dockerfile".to_string(),
        t: Some(tag.to_string()),
        rm: true,
        ..Default::default()
    };

    let mut stream = client.build_image(options, None, Some(body_full(tarball.into())));

    while let Some(msg) = stream.try_next().await? {
        if let Some(stream) = msg.stream {
            tracing::info!("{stream}");
        }
        if let Some(error) = msg.error_detail.and_then(|d| d.message) {
            crate::bail!("Docker build error: {error}");
        }
    }

    Ok(())
}

#[derive(Default, Clone, Debug, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContainerEngine {
    #[default]
    Docker,
    Podman,
    Singularity,
    Apptainer,
}

impl Display for ContainerEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContainerEngine::Docker => write!(f, "docker"),
            ContainerEngine::Podman => write!(f, "podman"),
            ContainerEngine::Singularity => write!(f, "singularity"),
            ContainerEngine::Apptainer => write!(f, "apptainer"),
        }
    }
}

impl FromStr for ContainerEngine {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str(){
            "docker" => Ok(ContainerEngine::Docker),
            "podman" => Ok(ContainerEngine::Podman),
            "singularity" => Ok(ContainerEngine::Singularity),
            "apptainer" => Ok(ContainerEngine::Apptainer),
            _ => anyhow::bail!("unknown container engine {s:?} (expected docker|podman|singularity|apptainer)"),
        }
    }
}

#[derive(Clone, Debug, Builder)]
pub struct ContainerBuildOptions {
    #[builder(into)]
    pub engine: ContainerEngine,
    #[builder(into)]
    pub docker_image_id: String,
    #[builder(into)]
    pub docker_file: Option<String>,
    #[builder(into)]
    pub workdir: String,
    #[builder(into)]
    pub outdir: String,
    #[builder(into)]
    pub tmpdir: String,
    #[builder(into)]
    pub env: IndexMap<String, String>,
    #[builder(into)]
    pub network: bool,
    #[builder(into)]
    pub mounts: Vec<WorkDirMount>,
    #[builder(default)]
    pub gpu: bool,
}

/// Builds a container command from the given raw command
/// # Panics
/// Building containers currently is unimplemented
/// # Errors
/// Throws if building dockerfile fails
#[allow(clippy::too_many_lines)]
pub fn build_container_command(
    raw_command: Vec<String>,
    inputs: &[FileOrDirectory],
    options: ContainerBuildOptions,
    specificationdir: &Path,
) -> crate::Result<Vec<String>> {
    if let Some(df) = &options.docker_file {
        build_docker_file(df, specificationdir, &options)?;
    }

    let outdir = safe_mount(&options.outdir)?;
    let tmpdir = safe_mount(&options.tmpdir)?;

    let workdir = to_linux_path(&options.workdir);
    let tmpdir_mount = to_linux_path(&options.tmpdir);
    let apptainer = options.engine == ContainerEngine::Singularity || options.engine == ContainerEngine::Apptainer;
    let raw_command = raw_command
        .into_iter()
        .map(|arg| unixify_arg(&arg))
        .collect::<Vec<_>>();

    let mut args = if options.engine == ContainerEngine::Singularity
        || options.engine == ContainerEngine::Apptainer
    {
        vec![
            "-q".to_string(),
            "exec".to_string(),
            "--containall".to_string(),
            "--cleanenv".to_string(),
            "-H".to_string(),
            format!("{outdir}:{workdir}"),
            bind_mount(&tmpdir, &tmpdir_mount, false)?,
            "--pwd".to_string(),
            workdir.clone(),
        ]
    } else {
        let workdir_mount = bind_mount(&outdir, &workdir, false)?;
        let tmpdir_mount = bind_mount(&tmpdir, &tmpdir_mount, false)?;
        let workdir_arg = format!("--workdir={workdir}");

        vec![
            "run".to_string(),
            "-i".to_string(),
            workdir_mount,
            tmpdir_mount,
            workdir_arg,
            "--rm".to_string(),
        ]
    };
    if apptainer && options.gpu {
        args.push("--nv".to_string());
    }
    for input in inputs {
        let loc = string_url_to_file_path(input.location().unwrap())?;
        let loc = safe_mount(&loc)?;
        let target = to_linux_path(input.path().unwrap());
        let mount = bind_mount(&loc, &target, true)?;
        args.push(mount);
    }

    for mount in options.mounts {
        let workdir::Source::Url(loc) = mount.source else {
            continue;
        };
        let loc = loc
            .to_file_path()
            .map_err(|()| anyhow::anyhow!("{loc} is not a path"))?;
        let loc = safe_mount(&loc)?;

        crate::ensure!(
            mount.target.scheme() == "file",
            "mount target must be a file:// URL"
        );
        let target = mount
            .target
            .to_file_path()
            .map_err(|()| anyhow::anyhow!("Not a local path!"))?;
        let target = to_linux_path(&target);
        let mount = bind_mount(&loc, &target, mount.readonly)?;
        args.push(mount);
    }

    #[cfg(unix)]
    {
        if !apptainer {
            args.push(get_user_flag());
        }
    }
    if !apptainer {
        args.push(format!("--env=HOME={workdir}"));
    }
    args.push(format!("--env=TMPDIR={tmpdir_mount}"));

    for (key, val) in options
        .env
        .into_iter()
        .filter(|(key, _)| key != "HOME" && key != "TMPDIR")
    {
        args.push(format!("--env={key}={val}"));
    }

    if !options.network {
        if apptainer {
            args.push("--net".to_string());
            args.push("--network=none".to_string());
        }
        else {
            args.push("--net=none".to_string());
        }
    }
    if apptainer && !options.docker_image_id.contains("://") {
        let path = Path::new(&options.docker_image_id);
        if path.exists(){
           args.push(std::path::absolute(path)?.to_string_lossy().into_owned()); 
        } else {
             args.push(format!("docker://{}", options.docker_image_id));
        } 
    } else {
        args.push(options.docker_image_id);
    }

    args.extend(raw_command);

    args.splice(0..0, vec![options.engine.to_string()]);

    Ok(args)
}

fn build_docker_file(
    df: &str,
    specificationdir: &Path,
    options: &ContainerBuildOptions,
) -> crate::Result<()> {
    let path = specificationdir.join(df);
    let dockerfile_path = safe_mount(&path)?;

    let context_dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Dockerfile path has no parent: {}", path.display()))?;
    let context_path = safe_mount(context_dir)?;

    let mut build = Command::new(options.engine.to_string());
    let mut process = build
        .args([
            "build",
            "-f",
            &dockerfile_path,
            "-t",
            &options.docker_image_id,
            &context_path,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = process.stdout.take().expect("Failed to capture stdout");
    let stderr = process.stderr.take().expect("Failed to capture stderr");

    // Stream stdout in a thread
    let stdout_thread = std::thread::spawn(move || {
        let reader = std::io::BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => println!("{line}"),
                Err(e) => eprintln!("stdout read error: {e}"),
            }
        }
    });

    // Stream stderr in a thread
    let stderr_thread = std::thread::spawn(move || {
        let reader = std::io::BufReader::new(stderr);
        for line in reader.lines() {
            match line {
                Ok(line) => eprintln!("{line}"),
                Err(e) => eprintln!("stderr read error: {e}"),
            }
        }
    });

    // Wait for both streams to finish, then get exit status
    stdout_thread.join().expect("stdout thread panicked");
    stderr_thread.join().expect("stderr thread panicked");

    let status = process.wait()?;
    if status.success() {
        tracing::info!("Docker build successful");
        Ok(())
    } else {
        let mut stderr = String::new();
        if let Some(mut err) = process.stderr.take() {
            use std::io::Read;
            err.read_to_string(&mut stderr)?;
        }
        crate::bail!("Docker build failed: {stderr}");
    }
}

#[cfg(unix)]
fn get_user_flag() -> String {
    use nix::unistd::{getgid, getuid};
    format!("--user={}:{}", getuid().as_raw(), getgid().as_raw())
}

fn safe_mount(input: impl AsRef<Path>) -> crate::Result<String> {
    let path = input.as_ref();

    let input = if path.exists() {
        dunce::canonicalize(path)?
    } else {
        std::path::absolute(path)?
    };

    #[cfg(unix)]
    {
        Ok(input.to_string_lossy().into_owned())
    }
    #[cfg(windows)]
    {
        let path_str = input.to_string_lossy();
        let stripped = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);
        Ok(stripped.replace('\\', "/"))
    }
}

fn to_linux_path(input: impl AsRef<Path>) -> String {
    #[cfg(unix)]
    {
        input.as_ref().to_string_lossy().into_owned()
    }
    #[cfg(windows)]
    {
        let s = input.as_ref().to_string_lossy();
        let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s);
        let with_slashes = stripped.replace('\\', "/");
        // "C:/foo/bar" -> "/c/foo/bar"
        if let Some(after_drive) = with_slashes.get(1..)
            && with_slashes.starts_with(|c: char| c.is_ascii_alphabetic())
            && after_drive.starts_with(":/")
        {
            let drive = with_slashes.chars().next().unwrap().to_ascii_lowercase();
            return format!("/{}{}", drive, &after_drive[1..]);
        }
        with_slashes
    }
}

fn unixify_arg(arg: &str) -> String {
    #[cfg(not(windows))]
    {
        arg.to_string()
    }
    #[cfg(windows)]
    {
        let looks_windows_abs = arg.len() >= 3
            && arg.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && (arg[1..].starts_with(":/") || arg[1..].starts_with(":\\"));

        if looks_windows_abs {
            to_linux_path(Path::new(arg))
        } else if arg.contains('\\') {
            arg.replace('\\', "/")
        } else {
            arg.to_string()
        }
    }
}

pub(crate) fn find_image_file(img: &str, dir: &Path) -> Option<PathBuf> {
    image_file_names(img).into_iter().map(|name| dir.join(name)).find(|path| path.is_file())
}

fn image_file_names(img: &str) -> Vec<String> {
    let img = img.split_once("://").map_or(img, |(_, rest)| rest);
    let name = img.rsplit('/').next().unwrap_or(img);
    let mut refs = vec![img.to_string()];
    if !name.contains(':') && !name.contains('@') {
        refs.push(format!("{img}:latest"));
    }
    let mut names = Vec::new();
    for r in &refs {
        let name = r.rsplit('/').next().unwrap_or(r);
        for candidate in [format!("{}.sif", r.replace(['/', ':', '@'], "_")), format!("{}.sif", r.replace('/', "_")),
            format!("{}.sif", name.replace([':', '@'], "_")), format!("{name}.sif"), name.to_string()] {
            if !names.contains(&candidate) {
                names.push(candidate);
            }
        }
    }
    names
}

fn bind_mount(source: &str, target: &str, read_only: bool) -> crate::Result<String> {
    for path in [source, target] {
        crate::ensure!(!path.contains([',', '"']), "Cannot mount {path:?}, paths must not contain commas or quotes");
    }
    Ok(format!("--mount=type=bind,source={source},target={target}{}", if read_only { ",ro" } else { "" }))
}

const APPTAINER_SUPPORTED_IMG_SCHEMES: &[&str] = &["docker", "library", "oras", "shub", "http", "https"];

pub(crate) fn validate_image_id(img_id: &str, container_engine: ContainerEngine) -> crate::Result<()> {
    crate::ensure!(!img_id.is_empty(), "The container image must not be empty");
    crate::ensure!(!img_id.starts_with('-'), "Invalid container image {img_id:?}, cannot start with '-'");
    crate::ensure!(!img_id.chars().any(char::is_control), "Invalid container image {img_id:?}, not allowed to contain control characters");
    if matches!(container_engine, ContainerEngine::Apptainer | ContainerEngine::Singularity) && 
        let Some((img_scheme, _)) = img_id.split_once("://") {
            crate::ensure!(
                APPTAINER_SUPPORTED_IMG_SCHEMES.contains(&img_scheme),
                "Unsupported container image source {img_scheme}:// in {img_id:?}, supported are {}",
                APPTAINER_SUPPORTED_IMG_SCHEMES.join(", ")
            );
    }
    Ok(())
}