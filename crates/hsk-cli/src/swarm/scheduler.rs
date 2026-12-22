use super::{
    admission::{Admission, Grant},
    gateway::{self, Window},
    policy::{self, Kind, Plan, Provider, capability, config, marked_shareable},
    privacy::{cloud_allowed, eligible_route, local_refusal},
    quality::Table,
    store::{Budget, Job, Phase, Project, hash, now},
};
use crate::runner;
use anyhow::{Context, Result, ensure};
use hsk_sources::Environment;
use hsk_types::{ModelRoute, ReviewVerdict, Status, TaskResult, TaskSpec};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    time::Duration,
};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub(super) fn turns(t: &TaskSpec) -> u64 {
    if t.tools.is_empty() {
        1
    } else {
        t.limits.max_turns.into()
    }
}

fn reserve(t: &TaskSpec, p: &Provider) -> Option<u64> {
    if p.quota.as_ref()?.tokens.is_some() {
        t.limits.token_budget
    } else {
        None
    }
}

fn eligible(plan: &Plan, p: &Provider, t: &TaskSpec, private: bool) -> bool {
    if p.kind.is_cloud()
        && !cloud_allowed(
            plan.cloud,
            marked_shareable(t),
            !t.tools.is_empty(),
            private,
        )
    {
        return false;
    }
    if t.metadata
        .get("hk.eval_provider")
        .is_some_and(|name| name != &p.name)
        || (p.kind == Kind::Gateway && t.policy.max_output_tokens.is_some_and(|n| n > 4096))
        || !p.supports(t, private)
    {
        return false;
    }
    p.quota.as_ref().is_none_or(|q| {
        turns(t) <= q.requests
            && q.tokens
                .is_none_or(|limit| t.limits.token_budget.is_some_and(|n| n > 0 && n <= limit))
    })
}

pub(super) fn candidates(plan: &Plan, t: &TaskSpec, private: bool) -> Vec<usize> {
    plan.pool
        .providers
        .iter()
        .enumerate()
        .filter_map(|(i, p)| eligible(plan, p, t, private).then_some(i))
        .collect()
}

struct Queue {
    private: Vec<bool>,
    deps: Vec<Vec<usize>>,
    providers: Vec<Vec<usize>>,
}

impl Queue {
    fn new(plan: &Plan) -> Self {
        let ids: BTreeMap<_, _> = plan
            .tasks
            .iter()
            .enumerate()
            .map(|(i, t)| (&t.id, i))
            .collect();
        let private = plan.private();
        let deps = plan
            .tasks
            .iter()
            .map(|t| t.depends_on.iter().map(|id| ids[id]).collect())
            .collect();
        let providers = plan
            .tasks
            .iter()
            .map(|t| candidates(plan, t, private.contains(&t.id)))
            .collect();
        let private = plan.tasks.iter().map(|t| private.contains(&t.id)).collect();
        Self {
            deps,
            providers,
            private,
        }
    }

    fn ready(&self, project: &Project, i: usize) -> bool {
        project.jobs[i].phase == Phase::Queued
            && self.deps[i]
                .iter()
                .all(|d| project.jobs[*d].phase == Phase::Done)
    }

    fn spec(&self, project: &Project, i: usize, job: &Job) -> Result<TaskSpec> {
        let plan = &project.plan;
        let mut t = plan.tasks[i].clone();
        let p = &plan.pool.providers[job.provider];
        t.route = ModelRoute {
            model: job.model.clone(),
            base_url: p.base_url.clone(),
            api_key_env: p.api_key_env.clone(),
        };
        t.metadata.insert("hk.provider".into(), p.name.clone());
        t.metadata.remove("hk.gateway_ticket");
        if let Some(ticket) = &job.ticket {
            t.metadata
                .insert("hk.gateway_ticket".into(), ticket.clone());
        }
        if t.context_from_deps && !self.deps[i].is_empty() {
            // One copy of each answer, with a single aggregate bound across all predecessors.
            let mut evidence = Vec::new();
            // Charge a leading '[' or ',' to each item and reserve the final ']'.
            let mut remaining = 32_767 - 1;
            for (position, d) in self.deps[i].iter().enumerate() {
                let source = &plan.tasks[*d];
                let (_, result) = project.evidence(*d)?;
                let checks = hsk_super::dependency_checks(source, &result);
                let text = result.final_text.context("missing dependency result")?;
                let share = remaining / (self.deps[i].len() - position);
                let verdict = project.jobs[*d].verdict;
                // If the middle must be clipped, carry the worker's citations
                // or named gap without crowding out both ends of the answer.
                let highlights = verdict
                    .and_then(|v| v.highlights(&text))
                    .filter(|note| note.to_string().len() <= share / 2);
                // Try the full excerpt first. If escapes push it over budget, fit
                // the largest two-ended excerpt using actual serialized sizes.
                let mut low = 0;
                let mut high = text.len().min(share);
                let mut budget = high;
                let mut best = None;
                while budget > low {
                    let (answer, clipped) = hsk_super::dependency_excerpt(&text, budget);
                    let mut value = serde_json::json!({
                        "task": source.id, "answer": answer, "clipped": clipped, "checks": checks
                    });
                    if let Some(verdict) = verdict {
                        value["verdict"] = verdict.as_str().into();
                    }
                    if clipped && let Some(note) = &highlights {
                        value["review_excerpt"] = note.clone();
                    }
                    let size = serde_json::to_vec(&value)?.len() + 1;
                    if size <= share {
                        low = budget;
                        if !answer.is_empty() {
                            best = Some((value, size));
                        }
                    } else {
                        high = budget - 1;
                    }
                    budget = (low + high).div_ceil(2);
                }
                let (value, size) = best.with_context(|| {
                    format!(
                        "too many dependencies for {}. Split the review into smaller groups",
                        t.id
                    )
                })?;
                remaining -= size;
                evidence.push(value);
            }
            t.prompt.push_str("\n\n");
            t.prompt.push_str(hsk_super::DEPENDENCY_GUIDANCE);
            t.prompt.push('\n');
            t.prompt.push_str(&serde_json::to_string(&evidence)?);
        }
        t.depends_on.clear();
        if t.tools.is_empty() {
            t.limits.max_turns = 1;
            t.workdir = project.path.join(job.dir(&t.id)).join("output");
        }
        t.policy.max_output_tokens.get_or_insert(1024);
        Ok(t)
    }
}

fn settle(project: &mut Project, i: usize) -> Result<()> {
    let (digest, result) = project.evidence(i)?;
    let mut job = project.jobs[i].clone();
    let k = job.provider;
    let mut budget = project.budgets[k].clone();
    let t = &project.plan.tasks[i];
    let provider = &project.plan.pool.providers[k];
    ensure!(
        u64::from(result.turns) <= turns(t),
        "turn limit exceeded for {}",
        t.id
    );
    let verified = result.served_models.iter().any(|m| m == &job.model);
    let refusal = result.error.as_ref().filter(|e| {
        local_refusal(
            provider.kind == Kind::Gateway,
            job.ticket.is_some(),
            e.kind == "gateway_refused"
                && !e.retryable
                && result.status == Status::Failed
                && result.turns == 1
                && result.usage == Default::default()
                && result.final_text.is_none()
                && result.served_models.is_empty(),
            verified,
        )
    });
    let actual = if refusal.is_some() {
        0
    } else {
        u64::from(result.turns)
    };
    budget.used = budget.used.saturating_sub(turns(t) - actual);
    budget.calls = budget.calls.saturating_add(actual);
    budget.tokens = budget.tokens.saturating_add(result.usage.total_tokens);
    if provider.kind.is_cloud() {
        if actual == 0 {
            budget.cloud_attempts = budget.cloud_attempts.saturating_sub(1);
        } else if verified {
            // Only a response accepted by the pinned client can contribute a served model.
            budget.verified_zero = budget.verified_zero.saturating_add(1);
            if let Some(c) = &mut budget.gateway {
                c.remaining = c.remaining.saturating_sub(1);
                c.rate_remaining = c.rate_remaining.saturating_sub(1);
            }
        }
    }
    if let Some(tokens) = reserve(t, provider) {
        // Keep the reservation for uncertain calls and account for reported overruns.
        let usage = result.usage.total_tokens;
        let charge = if actual == 0 || result.status == Status::Done {
            usage
        } else {
            tokens.max(usage)
        };
        budget.charged_tokens = budget
            .charged_tokens
            .saturating_sub(tokens)
            .saturating_add(charge);
    }
    job.receipt_hash = Some(digest);
    job.sample = Some((&result).into());
    job.accepted = result.accepted;
    job.verdict = ReviewVerdict::from_result(t, &result);
    job.answer_hash = result.final_text.as_ref().map(|s| hash(&s.trim()));
    let (phase, note) = if let Some(error) = refusal {
        let reason = gateway::reason(&error.message);
        budget.local_refusals = budget.local_refusals.saturating_add(1);
        budget.note = reason.into();
        if let Some(delay) = error.retry_after_ms {
            budget.retry_ms = now().saturating_add(delay);
        }
        budget.gateway = None;
        (Phase::Queued, reason)
    } else {
        if provider.kind == Kind::Gateway && actual > 0 && !verified {
            budget.gateway = None;
            budget.suspended = true;
            budget.note = "gateway outcome unknown, reconcile ledger".into();
        }
        match (job.verdict, result.accepted) {
            (Some(ReviewVerdict::Unknown), None) => (Phase::Done, "missing evidence"),
            (Some(ReviewVerdict::Fail), Some(true)) => (Phase::Done, "finding reported"),
            (Some(ReviewVerdict::Pass), Some(true)) => (Phase::Done, "citations matched"),
            _ if let Some(reason) = policy::correction(t, &result) => {
                if project.plan.repair_once
                    && policy::repairable(t)
                    && !project.corrections.contains_key(&i)
                    && !budget.suspended
                    && (!provider.kind.is_cloud() || verified)
                {
                    (Phase::Queued, "correction queued")
                } else {
                    (Phase::Rejected, reason)
                }
            }
            _ => outcome(&result, &mut budget, provider, !t.accept.is_empty()),
        }
    };
    job.phase = phase;
    job.detail = note.into();
    project.update(k, budget, Some((i, job)))
}

fn outcome(r: &TaskResult, b: &mut Budget, p: &Provider, checks: bool) -> (Phase, &'static str) {
    if r.status == Status::Cancelled {
        return (Phase::Interrupted, "cancelled");
    }
    if r.status == Status::TimedOut && p.kind.is_cloud() && r.turns > 0 {
        b.suspended = true;
        b.note = "cloud timeout, cost unknown".into();
        return (Phase::Failed, "cloud timeout, cost unknown");
    }
    if r.status == Status::Done {
        if checks && r.accepted != Some(true) {
            return (Phase::Rejected, "check failed or inconclusive");
        }
        return (
            Phase::Done,
            if checks { "checks passed" } else { "unchecked" },
        );
    }
    if let Some(error) = &r.error
        && error.kind == "model"
    {
        if error.retryable
            && (error.retry_after_ms.is_some() || error.message.starts_with("rate limited ("))
        {
            let delay = error.retry_after_ms.unwrap_or(60_000).max(1_000);
            b.retry_ms = b.retry_ms.max(now().saturating_add(delay));
            b.note = "rate limited".into();
            return (Phase::Queued, "rate limited");
        }
        if p.kind == Kind::Gateway {
            b.suspended = true;
            b.note = "gateway outcome unknown, reconcile ledger".into();
            return (Phase::Failed, "gateway outcome unknown, quota retained");
        }
        if p.kind.is_cloud() {
            b.suspended = true;
            b.note = "unverified cloud response".into();
            return (Phase::Failed, "cloud error, check price and identity");
        }
    }
    (Phase::Failed, "worker failed")
}

/// Adopt receipts committed just before a crash. Unknown calls keep their entire reservation.
fn recover(project: &mut Project, retry: bool) -> Result<()> {
    project.verify()?;
    for i in 0..project.jobs.len() {
        let mut job = project.jobs[i].clone();
        if job.phase == Phase::Running {
            let id = &project.plan.tasks[i].id;
            if project
                .path
                .join(job.evidence(id))
                .join("receipt.json")
                .try_exists()?
            {
                settle(project, i)?;
                job = project.jobs[i].clone();
            } else {
                job.phase = Phase::Interrupted;
                job.detail = "missing receipt, quota retained".into();
            }
        }
        if job.phase == Phase::Interrupted && (retry || project.jobs[i].phase == Phase::Running) {
            if retry {
                job.phase = Phase::Queued;
                job.detail = "retry authorized".into();
            }
            let mut budget = project.budgets[job.provider].clone();
            if job.ticket.is_some() && job.receipt_hash.is_none() {
                budget.gateway = None;
                budget.note = "missing receipt, reconcile gateway ledger".into();
            }
            project.update(job.provider, budget, Some((i, job)))?;
        }
    }
    Ok(())
}

// One set of counters covers one window. Drain any prior reservations before rolling
// it forward, even when a reset happens during a catalog request.
fn current_window(p: &Provider, b: &mut Budget, running: usize, at: u64) -> bool {
    if running == 0 {
        b.refresh(p, at);
        true
    } else {
        p.quota.is_none() || at < b.reset_ms
    }
}

fn headroom(p: &Provider, b: &Budget) -> u64 {
    p.quota.as_ref().map_or(0, |q| {
        let fraction = |n: u64, max: u64| {
            ((u128::from(max.saturating_sub(n)) * 10000) / u128::from(max)) as u64
        };
        fraction(b.used, q.requests).min(q.tokens.map_or(10000, |t| fraction(b.charged_tokens, t)))
    })
}

pub(super) fn blocked_until(t: &TaskSpec, p: &Provider, b: &Budget) -> u64 {
    let mut wait = b.retry_ms;
    if let Some(q) = &p.quota
        && (q.requests.saturating_sub(b.used) < turns(t)
            || q.tokens.is_some_and(|limit| {
                limit.saturating_sub(b.charged_tokens) < reserve(t, p).unwrap_or(0)
            }))
    {
        wait = wait.max(b.reset_ms);
    }
    wait
}

struct Run<'a> {
    env: &'a Environment,
    cancel: CancellationToken,
    queue: Queue,
    windows: Vec<Option<Window>>,
    held: BTreeSet<usize>,
    quality: Table,
    running: JoinSet<Result<usize>>,
}

impl Run<'_> {
    fn finish(&mut self, project: &mut Project, i: usize) -> Result<()> {
        settle(project, i)?;
        self.quality.record(project, i);
        let job = &project.jobs[i];
        if job.ticket.is_some() {
            let k = job.provider;
            let b = &project.budgets[k];
            if !matches!(job.phase, Phase::Done | Phase::Rejected) && !job.pending_correction() {
                self.windows[k] = None;
                if job.phase == Phase::Queued && b.retry_ms == 0 {
                    self.held.insert(k);
                }
            }
            if b.gateway.as_ref().is_some_and(|c| c.remaining == 0) {
                self.held.insert(k);
            }
        }
        Ok(())
    }

    fn start(
        &mut self,
        project: &mut Project,
        i: usize,
        k: usize,
        grant: Grant,
        mut b: Budget,
    ) -> Result<()> {
        let Grant {
            model,
            ticket,
            slot,
        } = grant;
        let attempt = project.jobs[i]
            .attempt
            .checked_add(1)
            .context("attempt counter exhausted")?;
        let job = Job {
            attempt,
            provider: k,
            ticket,
            model: model.clone(),
            phase: Phase::Running,
            ..Default::default()
        };
        let t = &project.plan.tasks[i];
        let dir = project.path.join(job.dir(&t.id));
        ensure!(!dir.try_exists()?, "existing attempt for {}", t.id);
        let mut job = job;
        let mut spec = self.queue.spec(project, i, &job)?;
        if let Some(hint) = project.correction_hint(i)? {
            spec.policy
                .system_prompt
                .push_str(&format!("\n\nCorrection requested: {hint}."));
        }
        let p = &project.plan.pool.providers[k];
        let worker = runner::admitted_leaf(&spec, p.client(&spec, self.env)?);
        let cfg = config(&project.plan.run_id, dir);
        job.spec_hash = hash(&spec);
        b.loaded = Some(model);
        if p.kind.is_cloud() {
            b.cloud_attempts = b.cloud_attempts.saturating_add(1);
        }
        b.used = b.used.saturating_add(turns(t));
        b.charged_tokens = b
            .charged_tokens
            .saturating_add(reserve(t, p).unwrap_or_default());
        b.note.clear();
        project.update(k, b, Some((i, job)))?;
        if spec.tools.is_empty() {
            fs::create_dir_all(&spec.workdir)?;
        }
        spec.validate()?;
        let child = self.cancel.child_token();
        self.running.spawn(async move {
            let _slot = slot;
            let summary = hsk_super::run_all(cfg, vec![spec], worker, child).await;
            ensure!(
                summary.errors.is_empty(),
                "supervisor could not persist task evidence"
            );
            Ok(i)
        });
        Ok(())
    }

    /// Sweep once, remembering unavailable capabilities so an offline route is not probed per job.
    async fn fill(&mut self, project: &mut Project) -> Result<Option<u64>> {
        let mut retry = None::<u64>;
        let mut unavailable = BTreeSet::new();
        let mut live = vec![0usize; project.budgets.len()];
        for job in &project.jobs {
            if job.phase == Phase::Running {
                live[job.provider] += 1;
            }
        }
        let mut ready: Vec<_> = (0..project.jobs.len())
            .filter(|&i| self.queue.ready(project, i))
            .collect();
        // Rank idle providers using the current window, including after a long pause.
        if !ready.is_empty() {
            let at = now();
            for (k, &running) in live.iter().enumerate() {
                if running == 0 {
                    let mut b = project.budgets[k].clone();
                    b.refresh(&project.plan.pool.providers[k], at);
                    project.update(k, b, None)?;
                }
            }
        }
        // Give constrained tasks first choice of a scarce route.
        ready.sort_by_key(|&i| self.queue.providers[i].len());
        for i in ready {
            if self.cancel.is_cancelled() || self.running.len() >= project.plan.pool.concurrency {
                break;
            }
            let mut candidates = self.queue.providers[i].clone();
            candidates.sort_by_key(|&k| {
                let b = &project.budgets[k];
                (
                    self.quality.rank(project, i, k),
                    std::cmp::Reverse(headroom(&project.plan.pool.providers[k], b)),
                    b.calls.saturating_add(live[k] as u64),
                )
            });
            for k in candidates {
                let t = &project.plan.tasks[i];
                let p = &project.plan.pool.providers[k];
                let capability = capability(t).to_owned();
                let running = live[k];
                let mut b = project.budgets[k].clone();
                let at = now();
                let allowed = cloud_allowed(
                    project.plan.cloud,
                    marked_shareable(t),
                    !t.tools.is_empty(),
                    self.queue.private[i],
                );
                let healthy = !b.suspended
                    && !self.held.contains(&k)
                    && !unavailable.contains(&(k, capability.clone()));
                // Verify one response before allowing parallel cloud requests.
                let idle = running < p.slots
                    && (!p.kind.is_cloud() || running == 0 || b.verified_zero > 0);
                let current = current_window(p, &mut b, running, at);
                let wait = blocked_until(t, p, &b);
                let fits = current && wait <= at && (wait == 0 || running == 0);
                if !eligible_route(p.kind.is_cloud(), allowed, healthy, fits, idle) {
                    if !healthy || !idle || !current || wait == 0 {
                        continue;
                    }
                    retry = Some(retry.map_or(wait, |n| n.min(wait)));
                    b.note = if b.retry_ms > at {
                        "rate limited"
                    } else {
                        "allowance exhausted"
                    }
                    .into();
                    project.update(k, b, None)?;
                    continue;
                }
                let admission = tokio::select! {
                    biased;
                    _=self.cancel.cancelled()=>return Ok(None),
                    a=p.admit(t,&mut b,&mut self.windows[k],self.env,running)=>a,
                };
                match admission {
                    Admission::Ready(grant) => {
                        if !current_window(p, &mut b, running, now()) {
                            continue;
                        }
                        if !self.cancel.is_cancelled() {
                            self.start(project, i, k, grant, b)?;
                            live[k] += 1;
                        }
                        break;
                    }
                    Admission::Busy => {
                        let next = now() + 500;
                        retry = Some(retry.map_or(next, |n| n.min(next)));
                        b.note = "Basalt busy".into();
                    }
                    Admission::Hold(hold) => {
                        b.note = hold.note.into();
                        if let Some(delay) = hold.delay {
                            b.retry_ms = now().saturating_add(delay);
                            retry = Some(retry.map_or(b.retry_ms, |n| n.min(b.retry_ms)));
                        } else if p.kind == Kind::Gateway {
                            self.held.insert(k);
                            b.gateway = None;
                        }
                    }
                }
                unavailable.insert((k, capability));
                project.update(k, b, None)?;
            }
        }
        Ok(retry)
    }
}

pub(super) async fn drive(
    project: &mut Project,
    env: &Environment,
    cancel: CancellationToken,
    wait: bool,
    retry: bool,
) -> Result<u8> {
    ensure!(project.decision.is_none(), "project is already approved");
    project.plan.validate()?;
    recover(project, retry)?;
    let mut run = Run {
        env,
        cancel: cancel.clone(),
        queue: Queue::new(&project.plan),
        windows: (0..project.budgets.len()).map(|_| None).collect(),
        // A crash may leave a gateway debit without local evidence. Do not
        // send other jobs there until the operator has addressed the interruption.
        held: project
            .jobs
            .iter()
            .filter(|j| {
                j.phase == Phase::Interrupted && j.ticket.is_some() && j.receipt_hash.is_none()
            })
            .map(|j| j.provider)
            .collect(),
        quality: Table::new(project),
        running: JoinSet::new(),
    };
    loop {
        while let Some(done) = run.running.try_join_next() {
            run.finish(project, done??)?;
        }
        let wake = run.fill(project).await?;
        if let Some(done) = run.running.join_next().await {
            run.finish(project, done??)?;
            continue;
        }
        if cancel.is_cancelled() {
            return Ok(130);
        }
        if wait && let Some(at) = wake {
            tokio::select! {
                _=cancel.cancelled()=>return Ok(130),
                _=tokio::time::sleep(Duration::from_millis(at.saturating_sub(now()).clamp(25,60_000)))=>continue,
            }
        }
        if project.jobs.iter().all(|j| j.phase == Phase::Done) {
            return Ok(0);
        }
        if project
            .jobs
            .iter()
            .any(|j| matches!(j.phase, Phase::Failed | Phase::Rejected))
        {
            return Ok(1);
        }
        return Ok(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_ancestry_and_direct_checks_cover_every_four_task_dag() {
        use super::super::policy::{Pool, router};
        use hsk_types::ToolName;
        use serde_json::json;

        let mut plan = Plan {
            schema: "hk.swarm.v1".into(),
            run_id: "privacy".into(),
            cloud: true,
            repair_once: false,
            pool: Pool {
                quality_routing: false,
                concurrency: 1,
                providers: vec![router(vec!["openrouter/vendor/model:free".into()], 4, 60)],
            },
            tasks: (0..4)
                .map(|i| {
                    serde_json::from_value(json!({
                        "id": i.to_string(), "prompt":"synthetic", "workdir":"/",
                        "policy":{"name":"review","system_prompt":"Check."},
                        "route":{"model":"unused","base_url":"http://unused.invalid"},
                        "limits":{"max_turns":1,"wall_clock_secs":10}
                    }))
                    .unwrap()
                })
                .collect(),
        };
        // Six possible edges in topological order. Independently compute the
        // ancestor masks, then give HK the tasks in reverse order.
        for edges in 0..64 {
            let mut ancestors = [0u32; 4];
            let mut bit = 1;
            for (i, task) in plan.tasks.iter_mut().enumerate() {
                task.depends_on.clear();
                task.context_from_deps = i % 2 == 0;
                ancestors[i] = 1 << i;
                for j in 0..i {
                    if edges & bit != 0 {
                        task.depends_on.push(j.to_string());
                        ancestors[i] |= ancestors[j];
                    }
                    bit *= 2;
                }
            }
            plan.tasks.reverse();
            for labels in 0..16u32 {
                for tools in 0..16u32 {
                    for (i, task) in plan.tasks.iter_mut().rev().enumerate() {
                        task.metadata.clear();
                        task.tools.clear();
                        if labels & (1 << i) != 0 {
                            task.metadata
                                .insert("hk.privacy".into(), "shareable".into());
                        }
                        if tools & (1 << i) != 0 {
                            task.tools.push(ToolName::ReadFile);
                        }
                    }
                    let privacy = plan.private();
                    for cloud in [false, true] {
                        plan.cloud = cloud;
                        for (i, task) in plan.tasks.iter().rev().enumerate() {
                            let private = privacy.contains(&task.id);
                            let expected = ancestors[i] & (!labels | tools) != 0;
                            assert_eq!(private, expected);
                            assert_eq!(
                                !candidates(&plan, task, private).is_empty(),
                                cloud && !expected
                            );
                            // A stale ancestor cache must never authorize a private root.
                            if (!labels | tools) & (1 << i) != 0 {
                                assert!(candidates(&plan, task, false).is_empty());
                            }
                        }
                    }
                }
            }
            plan.tasks.reverse();
        }
    }

    #[test]
    fn rollover_drains_prior_requests_and_preserves_a_longer_cooldown() {
        let p = super::super::policy::router(vec!["opencode-zen/test-free".into()], 4, 10);
        let mut b = Budget::new(&p, 0);
        b.used = 3;
        b.charged_tokens = 100;
        b.retry_ms = 16_000;
        assert!(current_window(&p, &mut b, 2, 9_999));
        assert!(!current_window(&p, &mut b, 1, 10_000));
        assert_eq!((b.used, b.charged_tokens, b.reset_ms), (3, 100, 10_000));
        assert!(current_window(&p, &mut b, 0, 11_000));
        assert_eq!((b.used, b.charged_tokens, b.reset_ms), (0, 0, 20_000));
        assert_eq!(b.retry_ms, 16_000);
        assert_eq!(headroom(&p, &b), 10_000);
        assert!(current_window(&p, &mut b, 0, 55_050));
        assert_eq!((b.retry_ms, b.reset_ms), (0, 60_000));
    }
}
