//! Whether a failed GitHub Actions attempt failed only because spot runners were lost.
//!
//! The reusable workflow `.github/workflows/rerun-runner-loss.yml` saves the API data into a directory, asks `failed`
//! which jobs' annotations to fetch, and reruns the failed jobs when `decide` prints `rerun`; anything else is the
//! reason to leave the run red. The directory holds `jobs.json` (`gh api --paginate --slurp .../attempts/N/jobs`),
//! `annotations/ID.json` per failed job and `newest.json` (the newest run of the workflow on the branch for the same
//! event).
//!
//! A step can print either runner message as its own `::error::`, so a message is trusted only beside the step state
//! the runner leaves, which a step that prints the message does not match (it finishes `failure`):
//!   - runner lost: a step never finished, or no step was reported;
//!   - runner shut down by a reclaim notice: a step cancelled, and the annotations only the shutdown notice and "The
//!     operation was canceled.". A human cancel leaves the job `cancelled` and a timeout adds its own annotation.
//!
//! The optional sweep job fails beside any lost gate part, so it does not by itself make the run red on its merits.

use std::{
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::LazyLock,
};

use clap::{Parser, Subcommand};
use regex::Regex;
use serde::{Deserialize, de::DeserializeOwned};

/// The annotation GitHub adds to a job that hit `timeout-minutes`.
const TIMEOUT: &str = "exceeded the maximum execution time";

static RUNNER_LOST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^The self-hosted runner(?:: \S+)? lost communication with the server\.")
        .expect("a pattern")
});
static RUNNER_CANCELLED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^The (?:runner has received a shutdown signal|operation was canceled)\.")
        .expect("a pattern")
});

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    step: Step,
}

/// What the workflow asks of the decision.
#[derive(Subcommand)]
enum Step {
    /// The ids of the failed and cancelled jobs, one per line, whose annotations to fetch.
    Failed { dir: PathBuf },
    /// `rerun`, or `refuse:` and the reason, for the attempt of run `run_id`.
    Decide {
        dir: PathBuf,
        run_id: u64,
        /// The name of a job that fails beside any lost part and so is not a failure on its merits.
        #[arg(long)]
        sweep_job: Option<String>,
    },
}

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Conclusion {
    Failure,
    Cancelled,
    #[serde(other)]
    Other,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Completed,
    #[serde(other)]
    Unfinished,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: Option<String>,
    conclusion: Option<Conclusion>,
    steps: Option<Vec<Task>>,
}

#[derive(Deserialize)]
struct Task {
    conclusion: Option<Conclusion>,
    status: Status,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Level {
    Failure,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Annotation {
    annotation_level: Level,
    message: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    jobs: Vec<Job>,
}

#[derive(Deserialize)]
struct Runs {
    workflow_runs: Vec<Newest>,
}

#[derive(Deserialize)]
struct Newest {
    id: u64,
}

/// How a failed job failed.
#[derive(PartialEq)]
enum Kind {
    LostRunner,
    Sweep,
    OnItsMerits,
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

impl Job {
    fn failed(&self) -> bool {
        self.conclusion == Some(Conclusion::Failure)
    }

    fn kind(&self, annotations: &[Annotation], sweep_job: Option<&str>) -> Kind {
        let steps = self.steps.as_deref().unwrap_or_default();
        let ended = |wanted| steps.iter().any(|step| step.conclusion == Some(wanted));
        let errors: Vec<&str> = annotations
            .iter()
            .filter(|each| each.annotation_level == Level::Failure)
            .map(|each| each.message.as_deref().unwrap_or_default())
            .collect();
        let unfinished =
            steps.iter().any(|step| step.status != Status::Completed) || steps.is_empty();
        let lost = unfinished && errors.iter().any(|message| RUNNER_LOST.is_match(message));
        let shut_down = ended(Conclusion::Cancelled)
            && !errors.is_empty()
            && errors.iter().all(|m| RUNNER_CANCELLED.is_match(m));
        if !ended(Conclusion::Failure) && (lost || shut_down) {
            Kind::LostRunner
        } else if sweep_job.is_some() && self.name.as_deref() == sweep_job {
            Kind::Sweep
        } else {
            Kind::OnItsMerits
        }
    }
}

/// The jobs of every page `gh api --paginate --slurp` saved that did not succeed: failed ones, and cancelled ones, whose
/// annotations may say a timeout cancelled them.
fn unsuccessful_jobs(dir: &Path) -> Result<Vec<Job>, String> {
    let pages: Vec<Page> = read_json(&dir.join("jobs.json"))?;
    Ok(pages
        .into_iter()
        .flat_map(|page| page.jobs)
        .filter(|job| {
            matches!(
                job.conclusion,
                Some(Conclusion::Failure | Conclusion::Cancelled)
            )
        })
        .collect())
}

/// `rerun` or `refuse: why`, for run `run_id`, whose failed jobs are in `dir`.
fn decide(dir: &Path, run_id: u64, sweep_job: Option<&str>) -> Result<String, String> {
    let mut kinds = Vec::new();
    for job in unsuccessful_jobs(dir)? {
        let saved = dir.join("annotations").join(format!("{}.json", job.id));
        let annotations: Vec<Annotation> = if saved.exists() {
            read_json::<Vec<Vec<Annotation>>>(&saved)?
                .into_iter()
                .flatten()
                .collect()
        } else {
            Vec::new()
        };
        let name = job.name.as_deref().unwrap_or("None");
        // `gh run rerun --failed` reruns a timed-out job too, and a timeout is never a lost runner.
        if annotations
            .iter()
            .any(|each| each.message.as_deref().is_some_and(|m| m.contains(TIMEOUT)))
        {
            return Ok(format!("refuse: job {} ({name}) timed out", job.id));
        }
        if !job.failed() {
            continue;
        }
        match job.kind(&annotations, sweep_job) {
            Kind::OnItsMerits => {
                return Ok(format!(
                    "refuse: job {} ({name}) failed on its merits",
                    job.id
                ));
            }
            kind @ (Kind::LostRunner | Kind::Sweep) => kinds.push(kind),
        }
    }
    if !kinds.contains(&Kind::LostRunner) {
        return Ok("refuse: no job lost its runner".to_owned());
    }
    let runs: Runs = read_json(&dir.join("newest.json"))?;
    let newest = runs
        .workflow_runs
        .first()
        .ok_or("newest.json lists no run")?
        .id;
    // A workflow that cancels an older run on the same ref when a newer one starts would have the rerun of a superseded
    // run cancel the run that replaced it.
    Ok(if newest == run_id {
        "rerun".to_owned()
    } else {
        format!("refuse: run {run_id} is superseded by {newest}")
    })
}

/// What the workflow asks for, which the process writes to stdout where the workflow reads it: nothing when no job
/// failed or was cancelled.
fn run(step: &Step) -> Result<Option<String>, String> {
    Ok(match step {
        Step::Failed { dir } => {
            let ids: Vec<String> = unsuccessful_jobs(dir)?
                .iter()
                .map(|job| job.id.to_string())
                .collect();
            (!ids.is_empty()).then(|| ids.join("\n"))
        }
        Step::Decide {
            dir,
            run_id,
            sweep_job,
        } => Some(decide(dir, *run_id, sweep_job.as_deref())?),
    })
}

fn main() -> ExitCode {
    match run(&Cli::parse().step) {
        Ok(out) => {
            if let Some(out) = out {
                println!("{out}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
