//! One writer per project. A synced journal entry is the boundary for each reservation.
use super::{
    gateway::Capacity,
    policy::{Kind, Plan, Provider},
};
use anyhow::{Context, Result, bail, ensure};
use hsk_types::{Receipt, Status, TaskResult, TaskSpec, canonical_json, sha256_hex};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(super) fn hash(value: &impl Serialize) -> String {
    sha256_hex(canonical_json(value).as_bytes())
}

pub(super) fn create_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .context("choose a new directory under an existing parent")
}

fn file(path: &Path) -> Result<File> {
    let fd = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    ensure!(fd.metadata()?.is_file(), "expected a regular file");
    Ok(fd)
}

fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_reader(BufReader::new(file(path)?))
        .with_context(|| format!("bad JSON in {}", path.display()))
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    #[default]
    Queued,
    Running,
    Done,
    Rejected,
    Failed,
    Interrupted,
}

#[derive(Default, Clone, Deserialize, Serialize)]
pub(super) struct Job {
    pub phase: Phase,
    pub attempt: u32,
    pub provider: usize,
    pub model: String,
    pub spec_hash: String,
    pub receipt_hash: Option<String>,
    pub answer_hash: Option<String>,
    pub accepted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<hsk_types::ReviewVerdict>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample: Option<Sample>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
pub(super) struct Sample {
    pub wall_ms: u64,
    pub tokens: u64,
    pub timed_out: bool,
}

impl From<&TaskResult> for Sample {
    fn from(result: &TaskResult) -> Self {
        Self {
            wall_ms: result.wall_ms,
            tokens: result.usage.total_tokens,
            timed_out: result.status == Status::TimedOut,
        }
    }
}

fn zero(n: &u64) -> bool {
    *n == 0
}

impl Job {
    pub fn pending_correction(&self) -> bool {
        self.phase == Phase::Queued && self.accepted == Some(false) && self.receipt_hash.is_some()
    }

    pub fn dir(&self, id: &str) -> PathBuf {
        PathBuf::from(format!("attempts/{id}/{}", self.attempt))
    }

    pub fn evidence(&self, id: &str) -> PathBuf {
        self.dir(id).join("tasks").join(id)
    }
}

#[derive(Default, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Budget {
    pub used: u64,
    pub charged_tokens: u64,
    pub reset_ms: u64,
    pub retry_ms: u64,
    pub calls: u64,
    // Cumulative cloud attempts include unsettled calls, even across window resets.
    pub cloud_attempts: u64,
    pub verified_zero: u64,
    pub tokens: u64,
    pub note: String,
    pub suspended: bool,
    pub loaded: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<Capacity>,
    #[serde(default, skip_serializing_if = "zero")]
    pub local_refusals: u64,
}

impl Budget {
    pub fn new(p: &Provider, at: u64) -> Self {
        let mut b = Self::default();
        if let Some(q) = &p.quota {
            b.used = q.requests - q.remaining.unwrap_or(q.requests);
            b.reset_ms = q.reset_at.map_or(at + q.window_secs * 1000, |n| n * 1000);
        }
        b
    }

    pub fn refresh(&mut self, p: &Provider, at: u64) {
        if let Some(q) = &p.quota
            && at >= self.reset_ms
        {
            let span = q.window_secs * 1000;
            self.reset_ms = at + span - (at - self.reset_ms) % span;
            self.used = 0;
            self.charged_tokens = 0;
            if self.note == "allowance exhausted" {
                self.note.clear();
            }
        }
        if self.retry_ms <= at {
            self.retry_ms = 0;
            if self.note == "rate limited" {
                self.note.clear();
            }
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Decision {
    pub digest: String,
    pub reviewer: String,
    pub picks: BTreeMap<String, String>,
    pub at_ms: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    Open {
        plan_hash: String,
    },
    Update {
        provider: usize,
        budget: Budget,
        job: Option<Box<(usize, Job)>>,
    },
    Approved {
        decision: Decision,
    },
}

#[derive(Deserialize, Serialize)]
struct Record {
    seq: u64,
    at_ms: u64,
    checksum: String,
    #[serde(flatten)]
    event: Event,
}

pub(super) struct Project {
    pub path: PathBuf,
    pub plan: Plan,
    pub jobs: Vec<Job>,
    // First rejected answer per task, derived from the synced journal. A 429
    // or refusal can change the latest reservation without losing this evidence.
    pub corrections: BTreeMap<usize, Job>,
    pub budgets: Vec<Budget>,
    pub decision: Option<Decision>,
    pub active: bool,
    pub plan_hash: String,
    seq: u64,
    checksum: String,
    offset: u64,
    manifest_time: SystemTime,
    journal: Option<File>,
    lock: File,
}

fn busy(lock: &File) -> Result<bool> {
    match lock.try_lock_shared() {
        Ok(()) => {
            lock.unlock()?;
            Ok(false)
        }
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

impl Project {
    pub fn create(path: &Path, plan: Plan) -> Result<Self> {
        create_dir(path)?;
        let lock = File::open(path)?;
        lock.try_lock().context("project is busy")?;
        let mut manifest = BufWriter::new(File::create_new(path.join("swarm.json"))?);
        serde_json::to_writer(&mut manifest, &plan)?;
        manifest.flush()?;
        manifest.get_ref().sync_all()?;
        let journal = File::create_new(path.join("swarm.jsonl"))?;
        lock.sync_all()?;
        let mut project = Self::new(path, plan, lock, Some(journal))?;
        project.record(Event::Open {
            plan_hash: project.plan_hash.clone(),
        })?;
        Ok(project)
    }

    fn new(path: &Path, plan: Plan, lock: File, journal: Option<File>) -> Result<Self> {
        let active = journal.is_some() || busy(&lock)?;
        // Canonicalizing all prompts together would make two extra full-size copies.
        let task_hashes: Vec<_> = plan.tasks.iter().map(hash).collect();
        let fields = (
            &plan.schema,
            &plan.run_id,
            &plan.pool,
            plan.cloud,
            task_hashes,
        );
        // Keep pre-correction manifests readable and bind new authority to this run.
        let plan_hash = if plan.repair_once {
            hash(&(fields, "repair_once"))
        } else {
            hash(&fields)
        };
        Ok(Self {
            path: path.canonicalize()?,
            jobs: vec![Job::default(); plan.tasks.len()],
            corrections: BTreeMap::new(),
            budgets: vec![],
            plan_hash,
            plan,
            decision: None,
            active,
            seq: 0,
            checksum: String::new(),
            manifest_time: fs::symlink_metadata(path.join("swarm.json"))?.modified()?,
            offset: 0,
            journal,
            lock,
        })
    }

    pub fn open(path: &Path, write: bool) -> Result<Self> {
        let lock = File::open(path)?;
        ensure!(lock.metadata()?.is_dir(), "expected a project directory");
        if write {
            lock.try_lock()
                .context("another HK driver owns this project")?;
        }
        let plan: Plan = read(&path.join("swarm.json"))?;
        let ledger = path.join("swarm.jsonl");
        let journal = if write {
            Some(
                OpenOptions::new()
                    .append(true)
                    .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                    .open(&ledger)?,
            )
        } else {
            None
        };
        let mut project = Self::new(path, plan, lock, journal)?;
        project.read_updates()?;
        Ok(project)
    }

    /// Follow only complete new events. The dashboard never reparses the whole plan per tick.
    pub fn follow(&mut self) -> Result<()> {
        ensure!(self.journal.is_none(), "only read-only projects can follow");
        ensure!(
            self.manifest_time == fs::symlink_metadata(self.path.join("swarm.json"))?.modified()?,
            "manifest changed, reopen the project"
        );
        self.active = busy(&self.lock)?;
        self.read_updates()
    }

    fn read_updates(&mut self) -> Result<()> {
        let mut fd = file(&self.path.join("swarm.jsonl"))?;
        ensure!(
            fd.metadata()?.len() >= self.offset,
            "swarm journal was truncated"
        );
        fd.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(fd);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? != 0 {
            if line.last() != Some(&b'\n') {
                // A crash before sync cannot have launched a reserved call. A finished receipt
                // whose update tore will be adopted on resume.
                if let Some(fd) = &self.journal {
                    fd.set_len(self.offset)?;
                    fd.sync_data()?;
                }
                break;
            }
            self.apply(serde_json::from_slice(&line).context("invalid swarm event")?)?;
            self.offset += line.len() as u64;
            line.clear();
        }
        ensure!(self.seq > 0, "uninitialized swarm journal");
        Ok(())
    }

    // Detect corruption and cross-project records. This is an integrity check, not a signature.
    fn checksum(&self, at_ms: u64, event: &Event) -> Result<String> {
        Ok(sha256_hex(&serde_json::to_vec(&(
            &self.checksum,
            self.seq + 1,
            at_ms,
            event,
        ))?))
    }

    fn apply(&mut self, r: Record) -> Result<()> {
        ensure!(
            r.seq == self.seq + 1 && self.decision.is_none(),
            "out of order swarm event"
        );
        ensure!(
            r.checksum == self.checksum(r.at_ms, &r.event)?,
            "corrupt swarm journal at event {}",
            r.seq
        );
        match r.event {
            Event::Open { plan_hash } => {
                ensure!(
                    self.seq == 0 && self.plan_hash == plan_hash,
                    "changed swarm manifest"
                );
                self.budgets = self
                    .plan
                    .pool
                    .providers
                    .iter()
                    .map(|p| Budget::new(p, r.at_ms))
                    .collect();
            }
            Event::Update {
                provider,
                budget,
                job,
            } => {
                *self.budgets.get_mut(provider).context("invalid provider")? = budget;
                if let Some(row) = job {
                    let (i, job) = *row;
                    ensure!(job.provider == provider, "inconsistent reservation");
                    if job.pending_correction() {
                        ensure!(
                            self.plan.repair_once && !self.corrections.contains_key(&i),
                            "unexpected correction in journal"
                        );
                        self.corrections.insert(i, job.clone());
                    }
                    *self.jobs.get_mut(i).context("invalid task")? = job;
                }
            }
            Event::Approved { decision } => {
                ensure!(self.seq > 0, "missing initial event");
                self.decision = Some(decision);
            }
        }
        self.seq = r.seq;
        self.checksum = r.checksum;
        Ok(())
    }

    fn record(&mut self, event: Event) -> Result<()> {
        ensure!(self.decision.is_none(), "this project is already approved");
        let at_ms = now();
        let entry = Record {
            seq: self.seq + 1,
            at_ms,
            checksum: self.checksum(at_ms, &event)?,
            event,
        };
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        let journal = self.journal.as_mut().context("read-only project")?;
        journal.write_all(&bytes)?;
        journal.sync_data()?;
        self.apply(entry)
    }

    pub fn update(
        &mut self,
        provider: usize,
        budget: Budget,
        job: Option<(usize, Job)>,
    ) -> Result<()> {
        if job.is_none() && self.budgets[provider] == budget {
            return Ok(());
        }
        self.record(Event::Update {
            provider,
            budget,
            job: job.map(Box::new),
        })
    }

    pub fn approve(&mut self, decision: Decision) -> Result<()> {
        self.record(Event::Approved { decision })
    }

    /// Verify the actual attempt recorded at dispatch and its output before reuse or sign-off.
    pub fn evidence(&self, i: usize) -> Result<(String, TaskResult)> {
        if let Some(first) = self.corrections.get(&i)
            && first.attempt != self.jobs[i].attempt
        {
            self.evidence_for(i, first)?;
        }
        self.evidence_for(i, &self.jobs[i])
    }

    pub fn correction_hint(&self, i: usize) -> Result<Option<&'static str>> {
        let Some(first) = self.corrections.get(&i) else {
            return Ok(None);
        };
        let t = &self.plan.tasks[i];
        ensure!(
            self.plan.repair_once && super::policy::repairable(t),
            "unauthorized correction"
        );
        let (_, previous) = self.evidence_for(i, first)?;
        Ok(Some(
            super::policy::correction(t, &previous)
                .context("correction requires a rejected answer")?,
        ))
    }

    fn evidence_for(&self, i: usize, row: &Job) -> Result<(String, TaskResult)> {
        let t = &self.plan.tasks[i];
        let path = self.path.join(row.evidence(&t.id));
        let receipt: Receipt = read(&path.join("receipt.json"))?;
        let spec: TaskSpec = read(&path.join("spec.json"))?;
        let result: TaskResult = read(&path.join("result.json"))?;
        let digest = hash(&receipt);
        let provider = &self.plan.pool.providers[row.provider];
        if provider.kind == Kind::Gateway {
            ensure!(
                row.ticket
                    .as_deref()
                    .is_some_and(hsk_llm::valid_gateway_ticket)
                    && spec.metadata.get("hk.gateway_ticket") == row.ticket.as_ref()
                    && spec.route.base_url == provider.base_url
                    && spec.route.api_key_env == provider.api_key_env
                    && row.model == provider.models[0].id,
                "gateway binding mismatch for {}",
                t.id
            );
        } else {
            ensure!(
                row.ticket.is_none(),
                "unexpected gateway ticket for {}",
                t.id
            );
        }
        ensure!(
            receipt.schema == "hsk.receipt.v1"
                && receipt.task_id == t.id
                && receipt.run_id == self.plan.run_id
                && receipt.attempt == 1
                && result.task_id == t.id
                && spec.id == t.id
                && receipt.route == spec.route
                && spec.route.model == row.model
                && receipt.spec_sha256 == row.spec_hash
                && hash(&spec) == row.spec_hash
                && receipt.policy_sha256 == hash(&spec.policy)
                && receipt.result_sha256 == hash(&result)
                && receipt.status == result.status
                && receipt.usage == result.usage
                && receipt.accepted == result.accepted
                && row.receipt_hash.as_ref().is_none_or(|s| {
                    *s == digest
                        && row.accepted == result.accepted
                        && row.verdict == hsk_types::ReviewVerdict::from_result(t, &result)
                        && row
                            .sample
                            .as_ref()
                            .is_none_or(|s| *s == Sample::from(&result))
                        && row.answer_hash == result.final_text.as_ref().map(|s| hash(&s.trim()))
                        && (row.phase != Phase::Done
                            || result.status == Status::Done
                                && (t.accept.is_empty()
                                    || result.accepted == Some(true)
                                    || (result.accepted.is_none()
                                        && row.verdict == Some(hsk_types::ReviewVerdict::Unknown))))
                }),
            "receipt mismatch for {}",
            t.id
        );
        if result.status == Status::Done
            && let Some(relative) = &spec.result_file
        {
            let output = spec.workdir.join(relative);
            let text = result.final_text.as_ref().context("missing result text")?;
            let mut bytes = Vec::new();
            file(&output)?
                .take(text.len() as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(bytes == text.as_bytes(), "changed result file for {}", t.id);
        }
        Ok((digest, result))
    }

    pub fn verify(&self) -> Result<()> {
        for (i, row) in self.jobs.iter().enumerate() {
            if row.receipt_hash.is_some() {
                self.evidence(i)?;
            } else if matches!(row.phase, Phase::Done | Phase::Rejected | Phase::Failed) {
                bail!("missing receipt for {}", self.plan.tasks[i].id);
            }
        }
        Ok(())
    }
}
