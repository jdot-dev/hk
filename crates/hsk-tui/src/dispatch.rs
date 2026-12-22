use crate::Error;
use hsk_sources::runs::{ProcessLiveness, supervisor_identity};
use hsk_types::TaskSpec;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

/// Execution adapter selected in Compose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    /// Native file-tool leaf workers.
    Leaf,
    /// Hermes profile with optional launch-local route overrides.
    Hermes {
        /// Catalog profile name.
        profile: String,
        /// Optional provider override.
        provider: Option<String>,
        /// Optional model override.
        model: Option<String>,
    },
}
/// Exact detached launch, persisted without environment values.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Launch {
    /// hsk executable.
    pub program: PathBuf,
    /// Literal argument vector, never a shell command.
    pub args: Vec<String>,
    /// Directory containing specs, logs, and the ledger.
    pub run_dir: PathBuf,
    /// Child-only environment, excluded from durable launch records.
    #[serde(skip)]
    pub environment: hsk_sources::Environment,
}
/// Injectable process launcher.
pub trait Launcher: Send + Sync {
    /// Captured ordinary environment and overlaid credentials; never serialized.
    fn environment(&self) -> hsk_sources::Environment {
        hsk_sources::Environment::default()
    }
    /// Start a supervisor and return its PID.
    fn launch(&self, launch: &Launch) -> Result<u32, Error>;
}
/// Starts hsk's safe, pre-runtime setsid bootstrap with explicit environment overrides.
pub struct DetachedLauncher {
    /// Environment passed only to the child, never persisted in launch records.
    pub environment: hsk_sources::Environment,
}
impl Launcher for DetachedLauncher {
    fn environment(&self) -> hsk_sources::Environment {
        self.environment.clone()
    }
    fn launch(&self, launch: &Launch) -> Result<u32, Error> {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(launch.run_dir.join("hsk.log"))?;
        let mut child = Command::new(&launch.program)
            .args(&launch.args)
            .env_clear()
            .envs(&launch.environment.0)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success()
                    || (!launch.run_dir.join("supervisor.pid").exists()
                        && !launch.run_dir.join("run.jsonl").exists())
                {
                    return Err(Error::Invalid(format!(
                        "supervisor failed to start ({status}): {}",
                        hsk_sources::runs::log_tail(&launch.run_dir.join("hsk.log"))
                    )));
                }
                return Ok(pid);
            }
            if launch.run_dir.join("supervisor.pid").exists()
                || launch.run_dir.join("run.jsonl").exists()
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::Invalid(format!(
                    "supervisor did not start within 3 seconds: {}",
                    hsk_sources::runs::log_tail(&launch.run_dir.join("hsk.log"))
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Reap while the UI lives; leaving the UI does not kill this independent session.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(pid)
    }
}
/// Validate and persist a new run, then invoke the injected launcher.
#[allow(clippy::too_many_arguments)]
pub fn dispatch(
    program: &Path,
    root: &Path,
    specs: &[TaskSpec],
    target: &Target,
    concurrency: usize,
    now: u64,
    launcher: &dyn Launcher,
    http: &dyn hsk_sources::HttpGet,
    sources: &hsk_sources::SourcesConfig,
    yes_paid: bool,
) -> Result<Launch, Error> {
    dispatch_with_attempts(
        program,
        root,
        specs,
        target,
        concurrency,
        now,
        launcher,
        http,
        sources,
        yes_paid,
        3,
    )
}
/// Validate and persist a new run, then invoke the injected launcher.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_with_attempts(
    program: &Path,
    root: &Path,
    specs: &[TaskSpec],
    target: &Target,
    concurrency: usize,
    now: u64,
    launcher: &dyn Launcher,
    http: &dyn hsk_sources::HttpGet,
    sources: &hsk_sources::SourcesConfig,
    yes_paid: bool,
    max_attempts: u32,
) -> Result<Launch, Error> {
    if specs.is_empty() || concurrency == 0 || max_attempts == 0 {
        return Err(Error::Invalid("empty dispatch or zero concurrency".into()));
    }
    let mut ids = std::collections::BTreeSet::new();
    for spec in specs {
        spec.validate().map_err(|e| Error::Invalid(e.to_string()))?;
        if !spec.workdir.is_dir() || !ids.insert(&spec.id) {
            return Err(Error::Invalid(
                "working directory missing or duplicate task id".into(),
            ));
        }
    }
    let mut resolved = std::collections::BTreeSet::new();
    while resolved.len() < specs.len() {
        let before = resolved.len();
        for spec in specs {
            if spec.depends_on.iter().all(|id| resolved.contains(id)) {
                resolved.insert(spec.id.clone());
            }
        }
        if before == resolved.len() {
            return Err(Error::Invalid("unknown dependency or cycle".into()));
        }
    }
    let profile_config = matches!(
        target,
        Target::Hermes {
            provider: None,
            model: None,
            ..
        }
    );
    let hermes = matches!(target, Target::Hermes { .. });
    if hermes && !yes_paid {
        return Err(Error::Invalid("Hermes dispatch requires typed yes".into()));
    }
    if let Target::Hermes {
        provider, model, ..
    } = target
        && (provider.as_deref().is_some_and(|p| p != "custom")
            || (provider.is_none() && model.is_some()))
    {
        return Err(Error::Invalid(
            "Hermes provider must be empty or selected with a catalog model".into(),
        ));
    }
    {
        let routes = model_routes(specs, !profile_config);
        let costs = hsk_sources::routes::validate_fresh(http, sources, &routes, now)
            .map_err(|e| Error::Invalid(e.to_string()))?;
        for (route, cost) in routes.iter().zip(costs) {
            if let hsk_sources::routes::Gate::Confirm(error) = hsk_sources::routes::request_gate(
                hsk_sources::routes::RequestAction::Dispatch,
                &route.model,
                cost,
                yes_paid,
                false,
            ) {
                return Err(Error::Invalid(error));
            }
        }
        if let Target::Hermes {
            model: Some(model), ..
        } = target
            && specs.iter().any(|s| s.route.model != *model)
        {
            return Err(Error::Invalid(
                "Hermes model override differs from verified task route".into(),
            ));
        }
    }
    fs::create_dir_all(root)?;
    let root = root.canonicalize()?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (run_dir, staging) = loop {
        let name = format!(
            "{now}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = root.join(&name);
        let staging = root.join(format!(".{name}.tmp"));
        if path.exists() {
            continue;
        }
        match fs::create_dir(&staging) {
            Ok(()) => break (root.join(name), staging),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    };
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(staging.clone());
    fs::create_dir(staging.join("input"))?;
    for spec in specs {
        fs::write(
            staging.join("input").join(format!("{}.json", spec.id)),
            serde_json::to_vec_pretty(spec)?,
        )?;
    }
    let tasks = run_dir.join("input");
    let mut args = vec!["--detach".into()];
    match target {
        Target::Leaf => args.extend(["run".into(), "--mode".into(), "subprocess".into()]),
        Target::Hermes {
            profile,
            provider,
            model,
        } => {
            args.extend(["hermes".into(), "--profile".into(), profile.clone()]);
            if let Some(p) = provider {
                args.extend(["--provider".into(), p.clone()]);
            }
            if let Some(m) = model {
                args.extend(["--model".into(), m.clone()]);
            }
        }
    }
    args.extend([
        "--tasks".into(),
        tasks.to_string_lossy().into_owned(),
        "--out".into(),
        run_dir.to_string_lossy().into_owned(),
        "--concurrency".into(),
        concurrency.to_string(),
        "--max-attempts".into(),
        max_attempts.to_string(),
    ]);
    let launch = Launch {
        program: program.into(),
        args,
        run_dir,
        environment: child_environment(launcher.environment(), specs, target, sources),
    };
    fs::write(
        staging.join("launch.json"),
        serde_json::to_vec_pretty(&launch)?,
    )?;
    fs::rename(&staging, &launch.run_dir)?;
    match launcher.launch(&launch) {
        Ok(_) => Ok(launch),
        Err(e) => {
            fs::write(
                launch.run_dir.join("launch-error.txt"),
                "Supervisor could not be launched.\n",
            )?;
            Err(e)
        }
    }
}
/// Captured executable identity; replacing it requires restarting the cockpit.
#[derive(Debug, Clone)]
pub struct ExecutableStamp {
    /// Canonical executable path captured at startup.
    pub path: PathBuf,
    size: u64,
    modified: std::time::SystemTime,
}
impl ExecutableStamp {
    /// Resolve and record an executable once.
    pub fn capture(path: &Path) -> Result<Self, Error> {
        let path = path.canonicalize()?;
        let metadata = path.metadata()?;
        Ok(Self {
            path,
            size: metadata.len(),
            modified: metadata.modified()?,
        })
    }
    /// Refuse dispatch if the executable disappeared or changed.
    pub fn validate(&self) -> Result<(), Error> {
        if self
            .path
            .metadata()
            .is_ok_and(|m| m.len() == self.size && m.modified().ok() == Some(self.modified))
        {
            Ok(())
        } else {
            Err(Error::Invalid(
                "hsk executable changed; restart the TUI before dispatch".into(),
            ))
        }
    }
}
fn child_environment(
    mut environment: hsk_sources::Environment,
    specs: &[TaskSpec],
    target: &Target,
    sources: &hsk_sources::SourcesConfig,
) -> hsk_sources::Environment {
    let mut private: std::collections::BTreeSet<String> = environment
        .0
        .get("HSK_PRIVATE_ENV_KEYS")
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    private.insert(sources.router_key_env.clone());
    private.extend(sources.local_key_env.iter().cloned());
    let all_routes = model_routes(specs, true);
    private.extend(all_routes.iter().filter_map(|r| r.api_key_env.clone()));
    let allowed_routes = model_routes(
        specs,
        !matches!(target, Target::Hermes { provider: None, .. }),
    );
    let allowed: std::collections::BTreeSet<_> = allowed_routes
        .iter()
        .filter_map(|r| r.api_key_env.as_ref())
        .collect();
    for key in &private {
        if !allowed.contains(key) {
            environment.0.remove(key);
        }
    }
    // Names only: the supervisor uses this manifest to strip credentials from each worker.
    environment.0.insert(
        "HSK_PRIVATE_ENV_KEYS".into(),
        serde_json::to_string(&private).unwrap_or_default(),
    );
    environment
}

/// Recheck the captured executable immediately before invoking a launcher.
pub struct CheckedLauncher<'a> {
    /// Startup executable identity.
    pub executable: &'a ExecutableStamp,
    /// Actual child launcher.
    pub inner: &'a dyn Launcher,
}
impl Launcher for CheckedLauncher<'_> {
    fn environment(&self) -> hsk_sources::Environment {
        self.inner.environment()
    }
    fn launch(&self, launch: &Launch) -> Result<u32, Error> {
        self.executable.validate()?;
        self.inner.launch(launch)
    }
}

/// Injectable SIGTERM delivery after identity validation.
pub trait Signaller {
    /// Signal exactly this positive PID.
    fn terminate(&self, pid: u32) -> Result<(), Error>;
}
/// Unix SIGTERM backend.
pub struct UnixSignaller;
impl Signaller for UnixSignaller {
    fn terminate(&self, pid: u32) -> Result<(), Error> {
        let pid = i32::try_from(pid)
            .ok()
            .filter(|p| *p > 1)
            .ok_or_else(|| Error::Invalid("invalid supervisor pid".into()))?;
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGTERM,
        )
        .map_err(|e| Error::Io(e.into()))
    }
}
/// Cancel only a still-live PID whose kernel start ticks match the saved identity.
pub fn cancel_run(
    dir: &Path,
    liveness: &dyn ProcessLiveness,
    signal: &dyn Signaller,
) -> Result<(), Error> {
    let (pid, start) = supervisor_identity(&fs::read_to_string(dir.join("supervisor.pid"))?)
        .ok_or_else(|| Error::Invalid("invalid supervisor identity".into()))?;
    if pid <= 1 || pid > i32::MAX as u32 || !liveness.is_alive(pid, start) {
        return Err(Error::Invalid(
            "supervisor identity no longer matches; no signal sent".into(),
        ));
    }
    signal.terminate(pid)
}

/// Model destinations that must be validated and funded before dispatch.
pub fn model_routes(specs: &[TaskSpec], workers: bool) -> Vec<hsk_types::ModelRoute> {
    let mut routes = vec![];
    for spec in specs {
        if workers {
            routes.push(spec.route.clone());
        }
        for check in &spec.accept {
            if let hsk_types::AcceptCheck::Judge { route, .. } = check {
                routes.push(route.clone());
            }
        }
    }
    routes
}
