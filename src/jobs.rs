//! Only this session's tools see its jobs. Workers never hold the owning Jobs.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pi_rs_core::{CancellationToken, Outcome, ToolContext};
use tokio::sync::{Semaphore, watch};
use uuid::Uuid;

use super::child::{Child, Host, Model};
use super::{AwaitArgs, TaskArgs};

const CONCURRENCY: usize = 4;
const MAX_OUTSTANDING: usize = 16;
const HISTORY: usize = 64;
const MAX_ANSWER: usize = 50 * 1024;

pub(super) struct Jobs {
    entries: Mutex<Vec<Job>>,
    slots: Arc<Semaphore>,
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
            slots: Arc::new(Semaphore::new(CONCURRENCY)),
        }
    }
}

impl Drop for Jobs {
    fn drop(&mut self) {
        self.abort();
    }
}

#[derive(Clone)]
struct Job {
    id: Uuid,
    label: String,
    child: Arc<Child>,
    stop: CancellationToken,
    result: watch::Receiver<Option<Result<String, String>>>,
    reported: bool,
    reminded: bool,
}

impl Job {
    async fn wait(&mut self) {
        let _ = self.result.wait_for(Option::is_some).await;
    }

    fn running(&self) -> bool {
        self.result.borrow().is_none() && self.result.has_changed().is_ok()
    }

    fn report(&self, limit: usize) -> (String, bool, bool) {
        let result = self.result.borrow();
        let (status, text, failed) = match &*result {
            Some(Ok(answer)) => ("done", answer.as_str(), false),
            Some(Err(error)) if self.stop.is_cancelled() => ("aborted", error.as_str(), true),
            Some(Err(error)) => ("failed", error.as_str(), true),
            None if self.result.has_changed().is_err() => ("failed", "Task worker stopped", true),
            None => ("running", "", false),
        };
        let mut output = format!(
            "task_id: {}\nstatus: {status}\ndescription: {}\n{}",
            self.id,
            self.label,
            self.child.summary()
        );
        if !text.is_empty() {
            output.push_str("\n\n");
            let mut end = limit.min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            output.push_str(&text[..end]);
            if end < text.len() {
                output.push_str("\n[Task output truncated]");
            }
        }
        (output, status != "running", failed)
    }
}

async fn wait_all(mut jobs: Vec<Job>) {
    for job in &mut jobs {
        job.wait().await;
    }
}

impl Jobs {
    pub(super) async fn start(
        &self,
        host: &Host,
        parent: Model,
        args: TaskArgs,
        context: ToolContext,
    ) -> Outcome {
        let mut job = match self.launch(host, parent, &args, &context) {
            Ok(job) => job,
            Err(error) => return Outcome::Failed(error),
        };
        if args.run_in_background {
            return self.outcome(&[job]);
        }
        // A dropped foreground invocation must stop its child even if the
        // host ends the tool call without polling its cancellation branch.
        let guard = job.stop.clone().drop_guard();
        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => Outcome::Failed("Task aborted".into()),
            _ = job.wait() => {
                guard.disarm();
                self.outcome(&[job])
            }
        }
    }

    fn launch(
        &self,
        host: &Host,
        parent: Model,
        args: &TaskArgs,
        context: &ToolContext,
    ) -> Result<Job, String> {
        if context.cancellation.is_cancelled() {
            return Err("Task aborted".into());
        }
        if args.prompt.trim().is_empty() || args.prompt.len() > 100 * 1024 {
            return Err("Task requires a non-empty prompt up to 100 KiB".into());
        }
        let mut jobs = self.entries.lock().expect("pstack jobs");
        let index = match args.resume {
            Some(id) => {
                let index = jobs
                    .iter()
                    .position(|job| job.id == id)
                    .ok_or_else(|| format!("Unknown task_id {id} in this session"))?;
                if jobs[index].running() {
                    return Err(format!(
                        "Task {id} is still running. Await it before resuming."
                    ));
                }
                Some(index)
            }
            None => None,
        };
        if jobs.iter().filter(|job| !job.reported).count() >= MAX_OUTSTANDING
            && index.is_none_or(|i| jobs[i].reported)
        {
            return Err("Too many pending tasks. Use Await before starting more.".into());
        }

        let child = Arc::new(host.prepare(parent, args, index.map(|i| jobs[i].child.as_ref()))?);
        let (sender, result) = watch::channel(None);
        let stop = CancellationToken::new();
        let job = Job {
            id: args.resume.unwrap_or(context.operation_id),
            label: if args.description.trim().is_empty() {
                index.map_or_else(|| "Task".into(), |i| jobs[i].label.clone())
            } else {
                args.description
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            },
            child: child.clone(),
            stop: stop.clone(),
            result,
            reported: false,
            reminded: false,
        };
        if let Some(index) = index {
            jobs.remove(index);
        } else if jobs.len() == HISTORY {
            let oldest = jobs
                .iter()
                .position(|j| j.reported)
                .expect("bounded pending tasks");
            jobs.remove(oldest);
        }
        jobs.push(job.clone());
        let slots = self.slots.clone();
        let prompt = args.prompt.clone();
        tokio::spawn(async move {
            let result = tokio::select! {
                biased;
                _ = stop.cancelled() => Err("Task aborted".into()),
                permit = slots.acquire() => {
                    let _permit = permit.expect("task slots stay open");
                    child.run(&prompt, stop).await
                }
            };
            sender.send_replace(Some(result));
        });
        Ok(job)
    }

    pub(super) async fn collect(&self, args: AwaitArgs, context: ToolContext) -> Outcome {
        let targets = match self.targets(&args.task_ids) {
            Ok(jobs) if jobs.is_empty() => {
                return Outcome::Succeeded("No outstanding tasks.".into());
            }
            Ok(jobs) => jobs,
            Err(error) => return Outcome::Failed(error),
        };
        let timeout = match args
            .timeout_seconds
            .map(Duration::try_from_secs_f64)
            .transpose()
        {
            Ok(timeout) => timeout,
            Err(_) => return Outcome::Failed("Invalid timeout_seconds".into()),
        };
        let deadline = async {
            match timeout {
                Some(duration) => tokio::time::sleep(duration).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => return Outcome::Failed("Await aborted".into()),
            _ = wait_all(targets.clone()) => {}
            _ = deadline => {}
        }
        self.outcome(&targets)
    }

    fn targets(&self, ids: &[Uuid]) -> Result<Vec<Job>, String> {
        let jobs = self.entries.lock().expect("pstack jobs");
        if ids.is_empty() {
            return Ok(jobs.iter().filter(|job| !job.reported).cloned().collect());
        }
        let mut targets = Vec::new();
        for id in ids {
            if !targets.iter().any(|job: &Job| &job.id == id) {
                let job = jobs
                    .iter()
                    .find(|job| &job.id == id)
                    .ok_or_else(|| format!("Unknown task_id {id} in this session"))?;
                targets.push(job.clone());
            }
        }
        Ok(targets)
    }

    fn reports(&self, targets: &[Job]) -> (String, bool) {
        let mut jobs = self.entries.lock().expect("pstack jobs");
        let mut output = Vec::new();
        let mut failed = false;
        let limit = MAX_ANSWER.min(512 * 1024 / targets.len().max(1));
        for job in targets {
            let (report, finished, error) = job.report(limit);
            failed |= error;
            output.push(report);
            if finished
                && let Some(live) = jobs.iter_mut().find(|j| j.result.same_channel(&job.result))
            {
                live.reported = true;
            }
        }
        (output.join("\n\n---\n\n"), failed)
    }

    fn outcome(&self, targets: &[Job]) -> Outcome {
        let (text, failed) = self.reports(targets);
        if failed {
            Outcome::Failed(text)
        } else {
            Outcome::Succeeded(text)
        }
    }

    // Native settlement callbacks share a ten-second deadline. A slow
    // worker stays alive and can still be collected by the Await tool.
    pub(super) async fn finish(&self) -> Option<String> {
        let jobs = self.targets(&[]).expect("all jobs");
        if jobs.is_empty() {
            return None;
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), wait_all(jobs.clone())).await;
        // A model that ignores a reminder must not trigger a loop of paid
        // turns. A later Await still sees the job, including any final result.
        let mut pending = false;
        let mut updates = Vec::new();
        {
            let mut live = self.entries.lock().expect("pstack jobs");
            for job in jobs {
                if job.running() {
                    if job.reminded {
                        continue;
                    }
                    if let Some(entry) =
                        live.iter_mut().find(|j| j.result.same_channel(&job.result))
                    {
                        entry.reminded = true;
                    }
                    pending = true;
                }
                updates.push(job);
            }
        }
        if updates.is_empty() {
            return None;
        }
        let mut text = self.reports(&updates).0;
        if pending {
            text.push_str("\nCall Await with the running task_ids before finishing. Do not launch replacement tasks.");
        }
        Some(text)
    }

    pub(super) fn abort(&self) {
        for job in self.entries.lock().expect("pstack jobs").iter_mut() {
            if !job.reported {
                job.stop.cancel();
                job.reported = true;
            }
        }
    }

    pub(super) async fn clear(&self) {
        let jobs = std::mem::take(&mut *self.entries.lock().expect("pstack jobs"));
        for job in &jobs {
            job.stop.cancel();
        }
        wait_all(jobs).await;
    }
}
