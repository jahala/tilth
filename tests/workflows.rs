//! GitHub's machines are held no longer than the work needs, and run every
//! fuzz target.
//!
//! A job with no limit of its own may hang for GitHub's six hours, and a pull
//! request's older run tests a commit nobody will merge.

#![expect(
    clippy::disallowed_methods,
    reason = "by design: tests read the files they check directly"
)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::{fs, io};

use tilth_core::{DataFormat, DataOutline};

/// The longest limit a job may have, in minutes: three times the slowest job
/// measured, the tests on Windows.
const LONGEST: u32 = 25;

/// Runs of one pull request share a group, and any other run is alone in its
/// own, so a run on `main` or of a release is never cancelled.
const ONE_RUN_PER_PULL_REQUEST: &str = "
concurrency:
  group: ${{ github.workflow }}-${{ github.event.pull_request.number || github.run_id }}
  cancel-in-progress: true
";

/// Each job of the workflow `text`, with the limit it sets.
fn jobs(text: &str) -> Vec<(&str, Option<u32>)> {
    let mut jobs = Vec::new();
    let body = text.lines().skip_while(|line| *line != "jobs:").skip(1);
    for line in body {
        let key = line.trim_start();
        match line.len() - key.len() {
            0 if !key.is_empty() => break,
            2 if !key.starts_with('#') => jobs.push((key.trim_end_matches(':'), None)),
            4 => {
                if let (Some(minutes), Some((_, limit))) =
                    (key.strip_prefix("timeout-minutes: "), jobs.last_mut())
                {
                    *limit = minutes.parse().ok();
                }
            }
            _ => {}
        }
    }
    jobs
}

/// GitHub runs nothing of a workflow it cannot read, and no check of a pull
/// request says so.
#[test]
fn every_workflow_can_be_read() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let text = fs::read_to_string(&path).unwrap();
        let outline = DataOutline::of(&text, DataFormat::Yaml).unwrap();
        assert_eq!(outline.unread, [], "{path:?}");
    }
}

#[test]
fn every_job_has_a_time_limit_and_a_new_push_ends_the_run_before_it() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    let mut faults = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let file = path.file_name().unwrap().to_owned();
        let text = fs::read_to_string(&path).unwrap().replace("\r\n", "\n");

        let jobs = jobs(&text);
        assert!(!jobs.is_empty(), "no job is read from {file:?}");
        for (job, limit) in jobs {
            if limit.is_none_or(|minutes| minutes > LONGEST) {
                faults.push(format!("{file:?}: {job} has the limit {limit:?}"));
            }
        }
        if text.contains("\n  pull_request:") && !text.contains(ONE_RUN_PER_PULL_REQUEST) {
            faults.push(format!("{file:?}: a new push does not end the older run"));
        }
    }
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

/// The files and folders in `folder`, by name without an extension.
fn names_in(folder: &Path) -> io::Result<BTreeSet<String>> {
    let name = |path: PathBuf| {
        path.with_extension("")
            .file_name()?
            .to_str()
            .map(str::to_owned)
    };
    let paths = fs::read_dir(folder)?.map(|entry| Ok(entry?.path()));
    paths
        .filter_map(|path| path.map(name).transpose())
        .collect()
}

/// A fuzz target that the workflow leaves out never runs, and neither does a
/// past finding whose folder is no target's.
#[test]
fn every_fuzz_target_runs_with_its_past_findings() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let targets = names_in(&root.join("fuzz/fuzz_targets")).unwrap();
    let read = |file: &str| fs::read_to_string(root.join(file)).unwrap();

    let workflow = read(".github/workflows/fuzz.yml");
    let matrix = workflow.split_once("target: [").unwrap().1;
    let matrix = matrix.split_once(']').unwrap().0.split(", ");
    assert_eq!(matrix.map(str::to_owned).collect::<BTreeSet<_>>(), targets);

    let guide = read("fuzz/README.md");
    let rows = guide.lines().filter_map(|line| line.strip_prefix("| `"));
    let rows = rows.map(|row| row.split_once('`').unwrap().0.to_owned());
    assert_eq!(rows.collect::<BTreeSet<_>>(), targets);

    let mut seeds = names_in(&root.join("fuzz/seeds")).unwrap();
    seeds.remove("README");
    assert!(seeds.is_subset(&targets), "{seeds:?}");
}
