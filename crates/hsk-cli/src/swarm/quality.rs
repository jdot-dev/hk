//! Per-project, per-route acceptance evidence. Holdout scores never influence dispatch.
use super::{
    policy::{Kind, capability},
    privacy::quality_tier,
    store::{Phase, Project},
};
use hsk_types::{AcceptCheck, TaskSpec};
use serde_json::{Value, json};
use std::{cmp::Reverse, collections::BTreeMap};

#[derive(Default)]
struct Score {
    passed: u32,
    checked: u32,
}

impl Score {
    fn observe(&mut self, pass: bool) {
        self.passed = self.passed.saturating_add(u32::from(pass));
        self.checked = self.checked.saturating_add(1);
    }
}

// Ordinary patterns can describe only shape (for example "an integer").
// Count them for routing only in an explicitly designated calibration set.
fn ranks(task: &TaskSpec) -> bool {
    let split = task.metadata.get("hk.eval_split").map(String::as_str);
    split != Some("holdout")
        && task.accept.iter().any(|check| match check {
            AcceptCheck::Exact { .. } => true,
            AcceptCheck::MustMatch { .. } => split == Some("calibration"),
            _ => false,
        })
}

#[derive(Default)]
pub(super) struct Table(BTreeMap<(usize, String, String), Score>);

impl Table {
    pub fn new(project: &Project) -> Self {
        let mut table = Self::default();
        if project.plan.pool.quality_routing {
            for i in 0..project.jobs.len() {
                table.record(project, i);
            }
        }
        table
    }

    pub fn record(&mut self, project: &Project, i: usize) {
        let job = &project.jobs[i];
        let task = &project.plan.tasks[i];
        if project.plan.pool.quality_routing
            && job.receipt_hash.is_some()
            && matches!(job.phase, Phase::Done | Phase::Rejected)
            && ranks(task)
            && !project.corrections.contains_key(&i)
            && let Some(passed) = job.accepted
        {
            self.0
                .entry((job.provider, job.model.clone(), capability(task).to_owned()))
                .or_default()
                .observe(passed);
        }
    }

    pub fn rank(&self, project: &Project, i: usize, k: usize) -> (Reverse<u32>, bool) {
        if !project.plan.pool.quality_routing {
            return (Reverse(1), false);
        }
        let p = &project.plan.pool.providers[k];
        let model = project.budgets[k]
            .loaded
            .as_ref()
            .unwrap_or(&p.models[0].id);
        let key = (
            k,
            model.clone(),
            capability(&project.plan.tasks[i]).to_owned(),
        );
        let tier = self
            .0
            .get(&key)
            .map_or(1, |s| quality_tier(s.passed, s.checked));
        (Reverse(tier), p.kind != Kind::Basalt)
    }
}

#[derive(Default)]
struct Metrics {
    score: Score,
    scopes: BTreeMap<&'static str, usize>,
    ranked: Score,
    unchecked: usize,
    inconclusive: usize,
    failed: usize,
    timed_out: usize,
    checked_tokens: u64,
    measured_checks: u32,
    elapsed: Vec<u64>,
}

impl Metrics {
    fn percentile(&self, percent: usize, min: usize) -> Option<u64> {
        let n = self.elapsed.len();
        (n >= min).then(|| self.elapsed[(n * percent).div_ceil(100) - 1])
    }
}

/// Latest terminal result per task. The provider budget separately includes prior attempts.
pub(super) fn report(project: &Project) -> Vec<Value> {
    let mut groups = BTreeMap::new();
    for (i, (task, job)) in project.plan.tasks.iter().zip(&project.jobs).enumerate() {
        if !matches!(job.phase, Phase::Done | Phase::Rejected | Phase::Failed)
            || job.receipt_hash.is_none()
        {
            continue;
        }
        let split = task
            .metadata
            .get("hk.eval_split")
            .map_or("work", String::as_str);
        let key = (job.provider, &job.model, capability(task), split);
        let m = groups.entry(key).or_insert_with(Metrics::default);
        *m.scopes
            .entry(hsk_types::check_scope(&task.accept))
            .or_default() += 1;
        if job.phase == Phase::Failed {
            m.failed += 1;
            m.timed_out += usize::from(job.sample.as_ref().is_some_and(|s| s.timed_out));
            continue;
        }
        if let Some(s) = &job.sample {
            m.elapsed.push(s.wall_ms);
        }
        if task.accept.is_empty() {
            m.unchecked += 1;
        } else if let Some(passed) = job.accepted {
            m.score.observe(passed);
            if project.plan.pool.quality_routing
                && ranks(task)
                && !project.corrections.contains_key(&i)
            {
                m.ranked.observe(passed);
            }
            if let Some(s) = &job.sample {
                m.checked_tokens = m.checked_tokens.saturating_add(s.tokens);
                m.measured_checks += 1;
            }
        } else {
            m.inconclusive += 1;
        }
    }
    groups.into_iter().map(|((k,model,cap,split), mut m)| {
        m.elapsed.sort_unstable();
        let Score {passed,checked} = m.score;
        let tokens = (m.measured_checks == checked && checked > 0).then_some(m.checked_tokens);
        let per_pass = tokens.and_then(|n| n.checked_div(u64::from(passed)));
        json!({"provider":project.plan.pool.providers[k].name, "model":model, "capability":cap,
            "split":split,"check_scopes":m.scopes,"checked":checked,"passed":passed,"rejected":checked-passed,
            "unchecked":m.unchecked,"inconclusive":m.inconclusive,"failed":m.failed,"timeouts":m.timed_out,
            "rank_checks":m.ranked.checked,"rank_passed":m.ranked.passed,
            "checked_tokens":tokens,"tokens_per_pass":per_pass,
            "wall_samples":m.elapsed.len(),"p50_ms":m.percentile(50,2),"p95_ms":m.percentile(95,20)})
    }).collect()
}
