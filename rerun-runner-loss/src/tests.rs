use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::json;

use super::*;

/// An example sweep job name, passed as `--sweep-job`.
const SWEEP: &str = "gate sweep";

/// A fresh directory under the system temp dir, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "rerun-runner-loss-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("annotations")).expect("a directory");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The saved attempt the lines describe, decided for run 100. Each line is `job ID NAME
/// STEPS` (`cjob` for a job that concluded cancelled), `note ID LEVEL TEXT` or `newest ID`. Steps are letters, or `-` for none (success, failure, cancelled,
/// skipped, running, pending); a level is `failure` or `notice`; a text and a name are tokens (`null` is a null
/// message).
fn decision(attempt: &[&str]) -> String {
    let word = |token| match token {
        "lost" => "The self-hosted runner lost communication with the server. Verify the machine",
        "shut" => {
            "The runner has received a shutdown signal. This can happen when the runner service"
        }
        "cancel" => "The operation was canceled.",
        "exit1" => "Process completed with exit code 1.",
        "timeout" => {
            "The job running on runner X has exceeded the maximum execution time of 60 minutes."
        }
        "sweep" => SWEEP,
        other => other,
    };
    let step = |conclusion, status| json!({ "conclusion": conclusion, "status": status });
    let (mut jobs, mut notes, mut newest) = (Vec::new(), Vec::new(), 100);
    for line in attempt {
        match line.split(' ').collect::<Vec<_>>()[..] {
      [kind @ ("job" | "cjob"), id, name, letters] => {
        let steps: Vec<_> = letters
          .chars()
          .filter(|letter| *letter != '-')
          .map(|letter| match letter {
            's' => step(Some("success"), "completed"),
            'f' => step(Some("failure"), "completed"),
            'c' => step(Some("cancelled"), "completed"),
            'k' => step(Some("skipped"), "completed"),
            'r' => step(None, "in_progress"),
            _ => step(None, "pending"),
          })
          .collect();
        jobs.push((
          id,
          json!({ "conclusion": if kind == "job" { "failure" } else { "cancelled" }, "id": id.parse::<u64>().expect("an id"), "name": word(name), "steps": steps }),
        ));
      }
      ["note", id, level, text] => notes.push((
        id,
        json!({ "annotation_level": level, "message": (text != "null").then(|| word(text)) }),
      )),
      ["newest", id] => newest = id.parse().expect("a run id"),
      _ => panic!("{line}"),
    }
    }
    let dir = Scratch::new();
    let listed: Vec<_> = jobs.iter().map(|(_, job)| job).collect();
    fs::write(
        dir.0.join("jobs.json"),
        json!([{ "jobs": listed }]).to_string(),
    )
    .expect("jobs");
    fs::write(
        dir.0.join("newest.json"),
        json!({ "workflow_runs": [{ "id": newest }] }).to_string(),
    )
    .expect("newest");
    for (id, _) in &jobs {
        let own: Vec<_> = notes
            .iter()
            .filter(|(job, _)| job == id)
            .map(|(_, note)| note)
            .collect();
        fs::write(
            dir.0.join(format!("annotations/{id}.json")),
            json!([own]).to_string(),
        )
        .expect("annotations");
    }
    decide(&dir.0, 100, Some(SWEEP)).expect("a decision")
}

/// Each attempt rerun or refused: the first six are real CI attempts trimmed to the fields read, and the shutdown
/// case is the state actions/runner's `StepsRunner` leaves on one.
#[test]
fn an_attempt_is_rerun_only_when_every_failed_job_lost_its_runner() {
    let mid = ["job 1 dylint sssssssssssssssrpp", "note 1 failure lost"];
    let failed = "job 1 dylint ssssssssfsksssss";
    let sweep = [
        "job 2 sweep sfs",
        "note 2 failure exit1",
        "note 2 notice migrate",
    ];
    let cases: [(&str, &[&str], &str); 15] = [
        ("lost mid-step", &mid, "rerun"),
        (
            "a lost gate part beside the sweep",
            &[
                "job 1 part sssksssspppp",
                "note 1 failure lost",
                sweep[0],
                sweep[1],
                sweep[2],
            ],
            "rerun",
        ),
        (
            "shut down by a reclaim notice",
            &[
                "job 1 d sssssssckk",
                "note 1 failure shut",
                "note 1 failure cancel",
            ],
            "rerun",
        ),
        (
            "cancelled beside the cancel message",
            &["job 1 d sck", "note 1 failure cancel"],
            "rerun",
        ),
        (
            "cancelled beside a timeout",
            &[
                "job 1 d sck",
                "note 1 failure timeout",
                "note 1 failure cancel",
            ],
            "job 1 (d) timed out",
        ),
        (
            "lost before any step (spec-1)",
            &[
                "job 1 spec-1 -",
                "note 1 failure lost",
                sweep[0],
                sweep[1],
                "note 2 notice null",
            ],
            "rerun",
        ),
        (
            "lost before any step (main), beside a null message",
            &[
                "job 1 part -",
                "note 1 failure null",
                "note 1 failure lost",
                sweep[0],
                sweep[1],
            ],
            "rerun",
        ),
        (
            "an ordinary failure",
            &[failed, "note 1 failure exit1"],
            "job 1 (dylint) failed on its merits",
        ),
        (
            "a failing step that prints both runner messages",
            &[failed, "note 1 failure lost", "note 1 failure shut"],
            "failed on its merits",
        ),
        (
            "a step failed before the runner was lost",
            &["job 1 d sfsrpp", "note 1 failure lost"],
            "failed on its merits",
        ),
        (
            "the shutdown message without a cancelled step",
            &["job 1 d sss", "note 1 failure shut"],
            "failed on its merits",
        ),
        (
            "a lost runner beside an ordinary failure",
            &[mid[0], mid[1], "job 2 d2 sfs", "note 2 failure exit1"],
            "job 2 (d2) failed on its merits",
        ),
        ("the sweep alone", &sweep, "no job lost its runner"),
        (
            "a superseded run",
            &[mid[0], mid[1], "newest 101"],
            "run 100 is superseded by 101",
        ),
        (
            "no annotations",
            &["job 1 part -"],
            "job 1 (part) failed on its merits",
        ),
    ];
    for (name, attempt, want) in cases {
        let decided = decision(attempt);
        assert!(
            decided == want || decided.contains(want) && decided.starts_with("refuse: "),
            "{name}: {decided}"
        );
    }
}

/// Without `--sweep-job` the sweep's name means nothing, so the same job fails on its merits.
#[test]
fn the_sweep_is_exempt_only_when_named() {
    let dir = Scratch::new();
    let job = json!({ "id": 7, "name": SWEEP, "conclusion": "failure", "steps": [] });
    fs::write(
        dir.0.join("jobs.json"),
        json!([{ "jobs": [job] }]).to_string(),
    )
    .expect("jobs");
    assert_eq!(
        decide(&dir.0, 100, Some(SWEEP)).expect("a decision"),
        "refuse: no job lost its runner"
    );
    assert_eq!(
        decide(&dir.0, 100, None).expect("a decision"),
        format!("refuse: job 7 ({SWEEP}) failed on its merits")
    );
}

/// `failed` names exactly the failed and cancelled jobs, whose annotations the workflow fetches.
#[test]
fn failed_names_the_failed_and_cancelled_jobs_only() {
    let dir = Scratch::new();
    let jobs = json!([{ "jobs": [
    { "id": 1, "conclusion": "failure" },
    { "id": 2, "conclusion": "success", "steps": [] },
    { "id": 3, "conclusion": "failure", "steps": [] },
            { "id": 4, "conclusion": "cancelled" },
  ] }]);
    fs::write(dir.0.join("jobs.json"), jobs.to_string()).expect("jobs");
    let ids: Vec<u64> = unsuccessful_jobs(&dir.0)
        .expect("jobs")
        .iter()
        .map(|job| job.id)
        .collect();
    assert_eq!(ids, [1, 3, 4]);
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

/// Real attempts as the GitHub API returned them, cut to the fields read and renamed (`newest.json` is the run itself).
/// The reclaim kills carry only "The operation was canceled." beside a cancelled step, so they hold the cancel-message
/// path; the timed-out job concluded `cancelled` and carries the timeout annotation.
#[test]
fn real_attempts() {
    let cases = [
        ("shutdown-1", 200, "rerun"),
        ("shutdown-2", 200, "rerun"),
        ("timeout", 300, "refuse: job 1 (build) timed out"),
        ("merits", 400, "refuse: job 1 (test) failed on its merits"),
        ("sweep-only", 500, "refuse: no job lost its runner"),
    ];
    for (name, run_id, want) in cases {
        assert_eq!(
            decide(&fixture(name), run_id, Some(SWEEP)).expect("a decision"),
            want,
            "{name}"
        );
    }
}

/// A timed-out job concludes `cancelled`, so a lost job beside it must not get the timed-out job rerun with it, while a
/// cancelled sibling with no timeout text (a fail-fast matrix sibling) rides along.
#[test]
fn a_timed_out_sibling_blocks_the_rerun_and_a_plain_cancelled_one_does_not() {
    let lost = ["job 1 part sssrp", "note 1 failure lost"];
    assert_eq!(
        decision(&[
            lost[0],
            lost[1],
            "cjob 2 slow sssc",
            "note 2 failure timeout",
            "note 2 failure cancel"
        ]),
        "refuse: job 2 (slow) timed out"
    );
    assert_eq!(
        decision(&[
            lost[0],
            lost[1],
            "cjob 2 sibling sssc",
            "note 2 failure cancel"
        ]),
        "rerun"
    );
}
