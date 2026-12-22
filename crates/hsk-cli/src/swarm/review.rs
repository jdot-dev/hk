//! Compact local handoff. The parent reviews individual artifacts and records its decision.
use super::{
    policy::{Kind, capability, group},
    scheduler::candidates,
    store::{Decision, Phase, Project, hash, now},
};
use crate::brief::safe_id;
use anyhow::{Context, Result, ensure};
use hsk_tui::swarm::{Board, Row};
use hsk_types::{ReviewBrief, ReviewVerdict, check_scope};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

type Groups = BTreeMap<String, Vec<String>>;

fn disagreements(p: &Project) -> Groups {
    let mut groups = BTreeMap::<&str, Vec<usize>>::new();
    for (i, t) in p.plan.tasks.iter().enumerate() {
        if let Some(g) = group(t) {
            groups.entry(g).or_default().push(i);
        }
    }
    groups
        .into_iter()
        .filter_map(|(g, ids)| {
            let answers: BTreeSet<_> = ids
                .iter()
                .filter_map(|i| p.jobs[*i].answer_hash.as_ref())
                .collect();
            (answers.len() > 1).then(|| {
                (
                    g.to_owned(),
                    ids.iter().map(|i| p.plan.tasks[*i].id.clone()).collect(),
                )
            })
        })
        .collect()
}

#[derive(Serialize, Default)]
struct Counts {
    total: usize,
    queued: usize,
    running: usize,
    done: usize,
    blocked: usize,
    failed: usize,
    rejected: usize,
    interrupted: usize,
    unchecked: usize,
    basic: usize,
    findings: usize,
    unknown: usize,
    corrections: usize,
    check_scopes: BTreeMap<&'static str, usize>,
    review: usize,
}

impl Counts {
    fn text(&self) -> String {
        format!(
            "{}/{} done   {} active   {} queued   {} blocked   {} review",
            self.done, self.total, self.running, self.queued, self.blocked, self.review
        )
    }
}

pub(super) struct Snapshot {
    pub json: Value,
    pub board: Board,
    pub exceptions: Vec<Value>,
    pub groups: Groups,
}

impl Project {
    pub fn snapshot(&self) -> Snapshot {
        let mut counts = Counts {
            total: self.jobs.len(),
            ..Default::default()
        };
        let groups = disagreements(self);
        let conflicts: BTreeSet<_> = groups.values().flatten().collect();
        let plan = &self.plan;
        let private = plan.private();
        let ix: BTreeMap<_, _> = plan
            .tasks
            .iter()
            .zip(&self.jobs)
            .map(|(t, j)| (&t.id, j.phase))
            .collect();
        let mut task_rows = vec![];
        let mut jobs = vec![];
        let mut exceptions = vec![];
        for (i, (t, j)) in plan.tasks.iter().zip(&self.jobs).enumerate() {
            let first = self.corrections.get(&i);
            counts.corrections += usize::from(first.is_some_and(|r| r.attempt < j.attempt));
            let local = private.contains(&t.id);
            let eligible = candidates(plan, t, local);
            let scope = check_scope(&t.accept);
            *counts.check_scopes.entry(scope).or_default() += 1;
            let mut reason = j.detail.clone();
            let verdict = j.verdict.map_or("", ReviewVerdict::as_str);
            let state = match j.phase {
                Phase::Done => {
                    counts.done += 1;
                    if scope == "unchecked" {
                        counts.unchecked += 1;
                    } else if scope == "basic" {
                        counts.basic += 1;
                        reason = "basic checks only".into();
                    } else if matches!(scope, "format" | "pattern") {
                        reason = format!("{scope} checks only");
                    }
                    counts.findings += usize::from(j.verdict == Some(ReviewVerdict::Fail));
                    counts.unknown += usize::from(j.verdict == Some(ReviewVerdict::Unknown));
                    if conflicts.contains(&t.id) {
                        reason = "disagreement".into();
                    }
                    "done"
                }
                Phase::Running if self.active => {
                    counts.running += 1;
                    "running"
                }
                Phase::Running | Phase::Interrupted => {
                    counts.interrupted += 1;
                    if reason.is_empty() {
                        reason = "driver stopped, resume to recover receipt".into();
                    }
                    "interrupted"
                }
                Phase::Queued if t.depends_on.iter().any(|d| ix.get(d) != Some(&Phase::Done)) => {
                    counts.blocked += 1;
                    reason = "waiting for dependencies".into();
                    "blocked"
                }
                Phase::Queued if eligible.is_empty() => {
                    counts.blocked += 1;
                    reason = if local {
                        "no eligible local route"
                    } else {
                        "no eligible route or allowance"
                    }
                    .into();
                    "blocked"
                }
                Phase::Queued => {
                    counts.queued += 1;
                    "queued"
                }
                Phase::Failed => {
                    counts.failed += 1;
                    "failed"
                }
                Phase::Rejected => {
                    counts.rejected += 1;
                    "rejected"
                }
            };
            let attention = matches!(state, "failed" | "rejected" | "interrupted")
                || (state == "done"
                    && (conflicts.contains(&t.id)
                        || j.accepted.is_none()
                        || matches!(scope, "basic" | "format" | "pattern")
                        || j.verdict == Some(ReviewVerdict::Fail))
                    && self.decision.is_none());
            let receipt = j
                .receipt_hash
                .as_ref()
                .map(|_| j.evidence(&t.id).join("receipt.json"));
            let provider = (j.attempt > 0).then(|| &plan.pool.providers[j.provider].name);
            let privacy = if local { "local only" } else { "shareable" };
            let cap = capability(t);
            if attention {
                counts.review += 1;
                exceptions.push(
                    json!({"id":t.id,"issue":reason,"receipt":receipt,"group":group(t),
                        "check_scope":scope,"verdict":j.verdict}),
                );
            }
            jobs.push(json!({"id":t.id,"state":state,"attempt":j.attempt,"provider":provider,"model":j.model,
                "private":local,"capability":cap,"reason":reason,"receipt":receipt,"accepted":j.accepted,
                "check_scope":scope,"verdict":j.verdict,
                "correction_for":first.map(|r|r.evidence(&t.id).join("receipt.json")),
                "gateway_ticket":j.ticket,"sample":j.sample,"eval_split":t.metadata.get("hk.eval_split"),
                "eligible":eligible.iter().map(|&k|&plan.pool.providers[k].name).collect::<Vec<_>>()}));
            let detail = receipt.map_or_else(
                || "No completed receipt".into(),
                |path| path.display().to_string(),
            );
            task_rows.push(Row {
                name: t.id.clone(),
                status: if !verdict.is_empty() && !conflicts.contains(&t.id) {
                    verdict.into()
                } else if attention && state == "done" {
                    reason.clone()
                } else {
                    state.into()
                },
                summary: format!("{scope}  /  {}", provider.map_or(privacy, String::as_str)),
                remaining: None,
                attention,
                details: vec![
                    format!("{verdict} {scope}  /  {reason}"),
                    format!("{privacy}  /  {cap}  /  attempt {}", j.attempt),
                    detail,
                    format!("Model    {}", j.model),
                    format!("Dependencies    {}", t.depends_on.join(", ")),
                ],
            });
        }
        let phase = if self.decision.is_some() {
            "approved"
        } else if counts.done == counts.total {
            "awaiting review"
        } else if self.active
            && counts.running == 0
            && counts.queued > 0
            && self.budgets.iter().any(|b| {
                matches!(
                    b.note.as_str(),
                    "rate limited" | "allowance exhausted" | "Basalt busy"
                )
            })
        {
            "waiting"
        } else if self.active {
            "running"
        } else if counts.failed + counts.rejected > 0 {
            "needs attention"
        } else {
            "paused"
        };
        let hint = match phase {
            "approved" => "Approved. The recorded decision is available in review.",
            "awaiting review" => "Next   hk swarm review DIR   /   Awaiting parent approval",
            "running" => "Read only   /   Closing this view leaves workers running",
            "waiting" => "Waiting for a slot or quota reset. Closing this view is safe.",
            "needs attention" => "Inspect failed evidence with hk swarm review DIR",
            _ if counts.interrupted > 0 => "Check receipts, then resume DIR --retry-interrupted",
            _ if counts.queued == 0 && counts.blocked > 0 => {
                "No eligible route. Edit the draft and start a new run."
            }
            _ if self.budgets.iter().any(|b| {
                !matches!(
                    b.note.as_str(),
                    "" | "Basalt busy" | "rate limited" | "allowance exhausted"
                )
            }) =>
            {
                "Inspect provider holds before running hk swarm resume DIR"
            }
            _ => "Resume   hk swarm resume DIR --wait",
        };
        let mut providers = vec![];
        let attempted = self.budgets.iter().any(|b| b.cloud_attempts > 0);
        let unverified = self
            .budgets
            .iter()
            .any(|b| b.cloud_attempts != b.verified_zero);
        let spend = if unverified {
            "Cloud cost unknown"
        } else if attempted {
            "$0 reported"
        } else {
            "No cloud calls"
        };
        let reported = (attempted && !unverified).then_some(0);
        let mut provider_rows = vec![];
        let at = now();
        for (k, (provider, budget)) in plan.pool.providers.iter().zip(&self.budgets).enumerate() {
            let mut b = budget.clone();
            let running = self
                .jobs
                .iter()
                .filter(|j| j.phase == Phase::Running && j.provider == k && self.active)
                .count();
            if running == 0 {
                b.refresh(provider, at);
            }
            let limit = provider.quota.as_ref().map(|q| q.requests);
            let left = limit.map(|n| n.saturating_sub(b.used));
            let tokens_left = provider
                .quota
                .as_ref()
                .and_then(|q| q.tokens)
                .map(|n| n.saturating_sub(b.charged_tokens));
            let exhausted =
                left == Some(0) || tokens_left == Some(0) || b.note == "allowance exhausted";
            let state = if provider.kind.is_cloud() && !plan.cloud {
                "disabled"
            } else if b.suspended {
                "suspended"
            } else if b.retry_ms > at {
                "rate limited"
            } else if running > 0 {
                "running"
            } else if b.gateway.as_ref().is_some_and(|c| c.remaining == 0)
                || b.note == "gateway budget exhausted"
            {
                "gateway exhausted"
            } else if exhausted {
                "exhausted"
            } else if !b.note.is_empty() {
                "on hold"
            } else if b.loaded.is_none() {
                "unchecked"
            } else if provider.kind == Kind::Basalt {
                "local"
            } else {
                "available"
            };
            let retry_ms = b.retry_ms.max(if exhausted { b.reset_ms } else { 0 });
            let wait = if retry_ms > at {
                let seconds = (retry_ms - at).div_ceil(1000);
                match seconds {
                    0..=59 => format!("in {seconds}s"),
                    60..=3599 => format!("in {}m{}s", seconds / 60, seconds % 60),
                    _ => format!("in {}h{}m", seconds / 3600, seconds / 60 % 60),
                }
            } else {
                String::new()
            };
            let models = provider
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let selected = b.loaded.clone().unwrap_or(models);
            let remaining = left
                .zip(limit)
                .map(|(a, n)| ((u128::from(a) * 100) / u128::from(n)) as u8);
            let summary = left.zip(limit).map_or_else(
                || format!("{running}/{} slots  {selected}", provider.slots),
                |(a, n)| format!("{a}/{n}  {wait}"),
            );
            let note = b.note.as_str();
            let capabilities: BTreeSet<_> = provider
                .models
                .iter()
                .flat_map(|m| m.capabilities.iter().map(String::as_str))
                .collect();
            provider_rows.push(Row {
                name: provider.name.clone(),
                status: state.into(),
                remaining,
                summary,
                attention: matches!(
                    state,
                    "suspended" | "rate limited" | "exhausted" | "gateway exhausted" | "on hold"
                ),
                details: vec![
                    if matches!(state, "on hold" | "suspended") {
                        format!("{note}  /  {selected}")
                    } else {
                        selected.clone()
                    },
                    if let Some(c) = &b.gateway {
                        format!(
                            "Gateway ~{} left   Rattle {}   {} local refusals",
                            c.remaining,
                            if c.rattle { "on" } else { "off" },
                            b.local_refusals
                        )
                    } else {
                        format!(
                            "{} calls   {} tokens   {running}/{} slots",
                            b.calls, b.tokens, provider.slots
                        )
                    },
                    left.map_or_else(
                        || "Local inference".into(),
                        |a| format!("{a} requests left in this project window"),
                    ),
                    tokens_left.map_or_else(
                        || {
                            format!(
                                "Capabilities    {}",
                                capabilities.into_iter().collect::<Vec<_>>().join(", ")
                            )
                        },
                        |n| format!("{n} tokens left in this project window"),
                    ),
                ],
            });
            providers.push(json!({"name":provider.name,"kind":provider.kind,"model":selected,"state":state,
                "slots":provider.slots,"running":running,"limit":limit,"remaining":left,"tokens_remaining":tokens_left,
                "calls":b.calls,"tokens":b.tokens,"reset_at_ms":b.reset_ms,"retry_at_ms":retry_ms,"note":note,
                "cloud_attempts":b.cloud_attempts,"verified_zero":b.verified_zero,
                "unverified":b.cloud_attempts.saturating_sub(b.verified_zero),
                "local_refusals":b.local_refusals,"gateway":b.gateway}));
        }
        let board = Board {
            phase: phase.into(),
            spend: spend.into(),
            counts: counts.text(),
            progress: ((100 * counts.done) / counts.total.max(1)) as u8,
            hint: hint.into(),
            providers: provider_rows,
            tasks: task_rows,
        };
        let json = json!({"schema":"hk.swarm.status.v1","run_id":plan.run_id,"phase":phase,
            "cloud_enabled":plan.cloud,"spend_limit_usd":0,"reported_cloud_cost_usd":reported,"counts":counts,"providers":providers,"tasks":jobs,
            "disagreements":groups,"decision":self.decision,
            "repair_once":plan.repair_once, "quality_routing":plan.pool.quality_routing, "evaluation":super::quality::report(self)});
        Snapshot {
            board,
            json,
            exceptions,
            groups,
        }
    }
}

fn fingerprint(p: &Project) -> String {
    if p.corrections.is_empty() {
        hash(&(&p.plan_hash, &p.jobs))
    } else {
        hash(&(&p.plan_hash, &p.jobs, &p.corrections))
    }
}

pub(super) fn collect(
    dir: &Path,
    task: Option<&str>,
    with_brief: bool,
    offset: usize,
    limit: usize,
) -> Result<()> {
    let project = Project::open(dir, false)?;
    if let Some(id) = task {
        let i = project
            .plan
            .tasks
            .iter()
            .position(|t| t.id == id)
            .context("unknown task")?;
        let job = &project.jobs[i];
        ensure!(job.receipt_hash.is_some(), "no settled receipt for {id}");
        let (digest, result) = project.evidence(i)?;
        let mut answer = json!({"schema":"hk.swarm.answer.v1","run_id":project.plan.run_id,"id":id,
            "private":project.plan.private().contains(id),"group":group(&project.plan.tasks[i]),
            "attempt":job.attempt,"provider":project.plan.pool.providers[job.provider].name,"model":job.model,
            "receipt":job.evidence(id).join("receipt.json"),"receipt_sha256":digest,
            "state":job.phase,"reason":job.detail,"accepted":result.accepted,"usage":result.usage,
            "check_scope":check_scope(&project.plan.tasks[i].accept),"verdict":job.verdict,
            "correction_for":project.corrections.get(&i).map(|r|r.evidence(id).join("receipt.json")),
            "untrusted_answer":result.final_text});
        if with_brief {
            // Extract only modeled worker inputs. Never print the full spec or acceptance checks.
            let brief = ReviewBrief::from_prompt(&project.plan.tasks[i].prompt)
                .map_err(|_| anyhow::anyhow!("this task has no structured review brief"))?;
            answer["untrusted_brief"] = serde_json::to_value(brief)?;
        }
        println!("{answer}");
        return Ok(());
    }
    project.verify()?;
    let view = project.snapshot();
    let complete = project.jobs.iter().all(|j| j.phase == Phase::Done);
    let digest = complete.then(|| fingerprint(&project));
    if let Some(decision) = &project.decision {
        ensure!(
            digest.as_ref() == Some(&decision.digest),
            "approval and evidence no longer match"
        );
    }
    let total = view.exceptions.len();
    let page = &view.exceptions[offset.min(total)..offset.saturating_add(limit).min(total)];
    let next = offset.saturating_add(limit);
    let mut disputes = Groups::new();
    for row in page {
        if let Some(name) = row["group"]
            .as_str()
            .filter(|g| view.groups.contains_key(*g))
        {
            disputes
                .entry(name.to_owned())
                .or_default()
                .push(row["id"].as_str().unwrap_or_default().into());
        }
    }
    println!(
        "{}",
        json!({"schema":"hk.swarm.review.v1","run_id":project.plan.run_id,
        "phase":view.json["phase"],"counts":view.json["counts"],"digest":digest,"exceptions":page,
        "offset":offset,"next_offset":(next<total).then_some(next),"exception_count":total,
        "disagreements":disputes,"decision":project.decision,"spend_limit_usd":0,"reported_cloud_cost_usd":view.json["reported_cloud_cost_usd"]})
    );
    Ok(())
}

pub(super) fn approve(
    dir: &Path,
    digest: String,
    reviewer: String,
    choices: Vec<String>,
) -> Result<()> {
    ensure!(safe_id(&reviewer), "use a short reviewer name");
    let mut project = Project::open(dir, true)?;
    ensure!(
        project.jobs.iter().all(|j| j.phase == Phase::Done),
        "finish all tasks and resolve rejected answers before approval"
    );
    project.verify()?;
    ensure!(
        digest == fingerprint(&project),
        "stale review digest. Collect this project again"
    );
    let mut conflicts = disagreements(&project);
    let mut picks = BTreeMap::new();
    for choice in choices {
        let (group, id) = choice.split_once('=').context("use --pick GROUP=TASK")?;
        ensure!(
            conflicts
                .remove(group)
                .is_some_and(|ids| ids.iter().any(|s| s == id)),
            "expected one member of a disputed group"
        );
        picks.insert(group.to_owned(), id.to_owned());
    }
    ensure!(
        conflicts.is_empty(),
        "resolve each disagreement with --pick GROUP=TASK"
    );
    project.approve(Decision {
        digest,
        reviewer,
        picks,
        at_ms: now(),
    })?;
    println!("{}", serde_json::to_string(&project.decision)?);
    Ok(())
}
