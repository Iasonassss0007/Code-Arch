//! Stage 4 — Git signals.
//!
//! Job    Read commit history and emit co-change pairs and per-file churn.
//! In     Repository root, Inventory
//! Out    CoChange { pairs, churn }
//! Fails  No git binary, no `.git`, an empty or unreadable history -> empty
//!        output. The graph proceeds on imports alone and the map says so.
//!
//! Two files that keep changing in the same commit are coupled whether or not
//! either imports the other. That is the whole point: annotation-driven
//! registration, event buses and dependency injection leave the import graph
//! incomplete, and git does not care what language it is looking at.
//!
//! Time is anchored to the newest commit in the log rather than to the wall
//! clock, so the stage is a pure function of the repository. Running it twice
//! on the same checkout produces the same weights tomorrow as today.

use crate::cache::StoredGit;
use crate::inventory::Inventory;
use crate::types::{FileClass, FileId};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// Commits read from the tip. Enough history to see coupling, little enough to
/// stay fast on a repository with a decade behind it.
const LOG_COMMITS: usize = 2_000;

/// Commits older than this contribute nothing. Architecture that changed three
/// years ago is not the architecture being mapped.
const WINDOW_DAYS: f64 = 730.0;

/// Age at which a commit's evidence is worth half of a fresh one's.
const HALF_LIFE_DAYS: f64 = 180.0;

/// A commit touching more mapped files than this is a refactor, a rename sweep
/// or a formatting pass. It says nothing about which files belong together.
const MAX_COMMIT_FILES: usize = 50;

/// A pair seen once is a coincidence.
const MIN_PAIR_COMMITS: usize = 2;

const SECONDS_PER_DAY: f64 = 86_400.0;

/// One commit as the log reports it: when, and which paths it touched.
#[derive(Debug, Clone, PartialEq)]
pub struct Commit {
    pub seconds: i64,
    pub files: Vec<String>,
}

#[derive(Debug, Default)]
pub struct CoChange {
    /// Normalized weights in `(0, 1]`, keyed by `(low, high)` file id and
    /// sorted by key. Sorted because everything downstream must reproduce.
    pub pairs: Vec<((FileId, FileId), f64)>,
    /// Commits touching each file, densely indexed by `FileId`.
    pub churn: Vec<usize>,
    /// Commits actually read, after the age window. Zero means the stage
    /// degraded and the map should say so.
    pub commits_read: usize,
}

impl CoChange {
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Whether git history was available at all, regardless of whether any
    /// pair survived filtering.
    pub fn has_history(&self) -> bool {
        self.commits_read > 0
    }
}

/// Runs `git log` at `root` and builds the signal. Every failure path returns
/// an empty result: this stage degrades, it does not abort the run.
pub fn collect(root: &Path, inv: &Inventory) -> CoChange {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "log",
            "--no-merges",
            "--name-only",
            &format!("-n{LOG_COMMITS}"),
            "--pretty=format:%x00%ct",
        ])
        .output();

    let Ok(out) = out else {
        return CoChange::default(); // no git binary on PATH
    };
    if !out.status.success() {
        return CoChange::default(); // not a repository, or no commits yet
    }

    let text = String::from_utf8_lossy(&out.stdout);
    build(&parse_log(&text), inv)
}

/// Cached collection. History is a pure function of HEAD: same HEAD, same
/// signal. Stored pairs/churn are rel-keyed and mapped through the *current*
/// inventory (missing paths dropped, ids re-stamped — the same staleness
/// rule as cached parses). On HEAD mismatch or any git failure the full
/// collection runs and refreshes the entry; a repo without git never writes
/// one, so failed lookups stay fast failures instead of cached empties.
pub fn collect_cached(
    root: &Path,
    inv: &Inventory,
    git: &mut Option<StoredGit>,
) -> CoChange {
    let head = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

    if let (Some(head), Some(stored)) = (&head, &git)
        && stored.head == *head
    {
        return remap(stored, inv);
    }

    let cc = collect(root, inv);
    if let Some(head) = head {
        let by_id = |id: FileId| inv.get(id).rel.clone();
        *git = Some(StoredGit {
            head,
            pairs: cc
                .pairs
                .iter()
                .map(|((a, b), w)| (by_id(*a), by_id(*b), *w))
                .collect(),
            churn: cc
                .churn
                .iter()
                .enumerate()
                .map(|(id, &n)| (by_id(id), n))
                .collect(),
            commits_read: cc.commits_read,
        });
    }
    cc
}

/// Rebuild a CoChange from stored rels against today's inventory. Pairs are
/// re-sorted by id key to restore the sorted invariant the graph relies on.
fn remap(stored: &StoredGit, inv: &Inventory) -> CoChange {
    let by_path: HashMap<&str, FileId> =
        inv.files.iter().map(|f| (f.rel.as_str(), f.id)).collect();
    let mut pairs: Vec<((FileId, FileId), f64)> = stored
        .pairs
        .iter()
        .filter_map(|(a, b, w)| {
            let i = by_path.get(a.as_str()).copied()?;
            let j = by_path.get(b.as_str()).copied()?;
            Some(((i.min(j), i.max(j)), *w))
        })
        .collect();
    pairs.sort_by_key(|a| a.0);
    pairs.dedup_by(|a, b| a.0 == b.0);
    let mut churn = vec![0usize; inv.len()];
    for (rel, n) in &stored.churn {
        if let Some(&id) = by_path.get(rel.as_str()) {
            churn[id] = *n;
        }
    }
    CoChange {
        pairs,
        churn,
        commits_read: stored.commits_read,
    }
}

/// Splits `git log --name-only` output into commits. Pure, so the test suite
/// needs neither a git binary nor a repository.
pub fn parse_log(text: &str) -> Vec<Commit> {
    let mut commits = Vec::new();
    // The NUL in the pretty format is the only unambiguous record separator:
    // commit messages are excluded, but file paths may contain anything else.
    for chunk in text.split('\0').skip(1) {
        let mut lines = chunk.lines();
        let Some(seconds) = lines.next().and_then(|l| l.trim().parse::<i64>().ok()) else {
            continue;
        };
        let files: Vec<String> = lines
            .map(str::trim_end)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        if !files.is_empty() {
            commits.push(Commit { seconds, files });
        }
    }
    commits
}

/// Turns parsed commits into weighted pairs and churn counts.
///
/// Credit per commit is `1 / (files - 1)`, so a two-file commit is strong
/// evidence and a forty-file commit is nearly none, and it decays with age.
/// Pairs need [`MIN_PAIR_COMMITS`] separate commits to survive, and two test
/// files coupled only to each other are dropped: they have no import basis and
/// would pull a tests blob out of the real subsystems. A test and the file it
/// exercises are kept, because that agreement with the import graph is exactly
/// what the confidence model reads.
pub fn build(commits: &[Commit], inv: &Inventory) -> CoChange {
    let mut churn = vec![0usize; inv.len()];
    if commits.is_empty() {
        return CoChange {
            pairs: Vec::new(),
            churn,
            commits_read: 0,
        };
    }

    let by_path: HashMap<&str, FileId> = inv.files.iter().map(|f| (f.rel.as_str(), f.id)).collect();
    // Anchored on the last commit that touched mapped code, not the last commit
    // of any kind. An archived repository whose recent history is documentation
    // and CI would otherwise have its whole code history fall outside the
    // window, and the signal would vanish exactly where nothing has moved.
    let anchor = commits
        .iter()
        .filter(|c| c.files.iter().any(|p| by_path.contains_key(p.as_str())))
        .map(|c| c.seconds)
        .max()
        .unwrap_or(0);

    let mut totals: HashMap<(FileId, FileId), (f64, usize)> = HashMap::new();
    let mut commits_read = 0usize;

    for commit in commits {
        let age_days = (anchor - commit.seconds).max(0) as f64 / SECONDS_PER_DAY;
        if age_days > WINDOW_DAYS {
            continue;
        }
        let mut ids: Vec<FileId> = commit
            .files
            .iter()
            .filter_map(|p| by_path.get(p.as_str()).copied())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            continue;
        }
        commits_read += 1;
        for &id in &ids {
            churn[id] += 1;
        }
        if ids.len() < 2 || ids.len() > MAX_COMMIT_FILES {
            continue;
        }

        let decay = 0.5f64.powf(age_days / HALF_LIFE_DAYS);
        let credit = decay / (ids.len() - 1) as f64;
        for (a, &i) in ids.iter().enumerate() {
            for &j in &ids[a + 1..] {
                if inv.get(i).class == FileClass::Test && inv.get(j).class == FileClass::Test {
                    continue;
                }
                let slot = totals.entry((i, j)).or_insert((0.0, 0));
                slot.0 += credit;
                slot.1 += 1;
            }
        }
    }

    let mut pairs: Vec<((FileId, FileId), f64)> = totals
        .into_iter()
        .filter(|(_, (_, n))| *n >= MIN_PAIR_COMMITS)
        .map(|(k, (w, _))| (k, w))
        .collect();
    pairs.sort_by_key(|a| a.0);
    normalize(&mut pairs);

    CoChange {
        pairs,
        churn,
        commits_read,
    }
}

/// Scales weights into `(0, 1]` against the 99th-percentile pair rather than
/// the maximum: one runaway pair — a file and its generated mirror, say —
/// would otherwise flatten every real signal against it.
fn normalize(pairs: &mut [((FileId, FileId), f64)]) {
    if pairs.is_empty() {
        return;
    }
    let mut sorted: Vec<f64> = pairs.iter().map(|(_, w)| *w).collect();
    sorted.sort_by(f64::total_cmp);
    let idx = ((sorted.len() as f64 * 0.99).ceil() as usize).min(sorted.len()) - 1;
    let scale = sorted[idx];
    if scale <= 0.0 {
        return;
    }
    for (_, w) in pairs.iter_mut() {
        *w = (*w / scale).min(1.0);
    }
}

/// Returns repo-relative forward-slashed paths changed in the working tree
/// (staged, unstaged, and untracked non-ignored files), or relative to `base`
/// (from `merge-base(base, HEAD)` through the current working tree).
pub fn changed_files(root: &Path, base: Option<&str>) -> Result<Vec<String>, String> {
    let name_only = |rev: &str| run_git(root, &["diff", "--name-only", "--no-renames", "--relative", rev]);

    let mut paths = Vec::new();
    if base.is_some() {
        paths.extend(parse_name_only(&name_only(&comparison_revision(root, base)?)?));
    } else {
        match name_only("HEAD") {
            Ok(out) => paths.extend(parse_name_only(&out)),
            Err(err) => {
                // Unborn HEAD (fresh repo with no commits): fall back to staged + unstaged.
                if run_git(root, &["rev-parse", "--verify", "HEAD"]).is_err() {
                    paths.extend(parse_name_only(&name_only("--cached")?));
                    paths.extend(parse_name_only(&run_git(root, &["diff", "--name-only", "--relative"])?));
                } else {
                    return Err(err);
                }
            }
        }
    }

    if let Ok(untracked) = run_git(root, &["ls-files", "--others", "--exclude-standard"]) {
        paths.extend(parse_name_only(&untracked));
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn run_git(root: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "core.quotePath=false"])
        .args(args)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("git {} failed with status {}", args.join(" "), out.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn comparison_revision(root: &Path, base: Option<&str>) -> Result<String, String> {
    let Some(base) = base else {
        return Ok("HEAD".to_string());
    };
    if base.starts_with('-') {
        return Err(format!("base must be a git ref, not an option: '{base}'"));
    }
    Ok(match run_git(root, &["merge-base", base, "HEAD"]) {
        Ok(merge_base) if !merge_base.trim().is_empty() => merge_base.trim().to_string(),
        _ => base.to_string(),
    })
}

pub fn previous_contents(root: &Path, base: Option<&str>, paths: &[String]) -> HashMap<String, String> {
    let Ok(revision) = comparison_revision(root, base) else { return HashMap::new() };
    let requests: String = paths.iter().map(|p| format!("{revision}:./{p}\n")).collect();
    let output = batch_cat_file(root, requests).unwrap_or_default();

    let mut found = HashMap::new();
    let mut rest = output.as_slice();
    for path in paths {
        let Some(eol) = rest.iter().position(|&b| b == b'\n') else { break };
        let header = String::from_utf8_lossy(&rest[..eol]).into_owned();
        rest = &rest[eol + 1..];
        let mut fields = header.rsplit(' ');
        let Some(size) = fields.next().and_then(|s| s.parse::<usize>().ok()).filter(|&n| n < rest.len()) else {
            continue;
        };
        if fields.next() == Some("blob")
            && let Ok(text) = std::str::from_utf8(&rest[..size])
        {
            found.insert(path.clone(), text.to_string());
        }
        rest = &rest[size + 1..];
    }
    found
}

fn batch_cat_file(root: &Path, requests: String) -> std::io::Result<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let writer = std::thread::spawn(move || stdin.write_all(requests.as_bytes()));
    let output = child.wait_with_output()?;
    let _ = writer.join();
    Ok(output.stdout)
}

fn parse_name_only(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.replace('\\', "/"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FileRecord, Language};
    use std::path::PathBuf;

    fn inv(paths: &[(&str, FileClass)]) -> Inventory {
        let files = paths
            .iter()
            .enumerate()
            .map(|(id, (rel, class))| FileRecord {
                id,
                rel: (*rel).into(),
                abs: PathBuf::from(rel),
                language: Language::Ts,
                bytes: 100,
                loc: 10,
                class: *class,
            })
            .collect();
        Inventory {
            root: PathBuf::from("."),
            files,
            skipped: Vec::new(),
            manifests: Vec::new(),
            excluded: Default::default(),
        }
    }

    fn src(paths: &[&str]) -> Inventory {
        let v: Vec<(&str, FileClass)> = paths.iter().map(|p| (*p, FileClass::Source)).collect();
        inv(&v)
    }

    fn commit(seconds: i64, files: &[&str]) -> Commit {
        Commit {
            seconds,
            files: files.iter().map(|f| (*f).to_string()).collect(),
        }
    }

    const DAY: i64 = 86_400;

    #[test]
    fn parses_commits_and_their_paths() {
        let log = "\x001700000000\nsrc/a.ts\nsrc/b.ts\n\x001699000000\nsrc/c.ts\n";
        let commits = parse_log(log);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].seconds, 1_700_000_000);
        assert_eq!(commits[0].files, vec!["src/a.ts", "src/b.ts"]);
        assert_eq!(commits[1].files, vec!["src/c.ts"]);
    }

    #[test]
    fn skips_commits_that_touched_no_files_and_malformed_records() {
        // A merge-free log can still contain a commit with no name-only body,
        // and a truncated read can leave a record with no timestamp.
        let commits = parse_log("\x001700000000\n\x00notanumber\nsrc/a.ts\n\x001699000000\nsrc/b.ts\n");
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].files, vec!["src/b.ts"]);
    }

    #[test]
    fn empty_log_parses_to_nothing() {
        assert!(parse_log("").is_empty());
    }

    #[test]
    fn pairs_need_two_commits() {
        let inv = src(&["a.ts", "b.ts", "c.ts"]);
        let cc = build(
            &[
                commit(1_000 * DAY, &["a.ts", "b.ts"]),
                commit(1_001 * DAY, &["a.ts", "b.ts"]),
                commit(1_002 * DAY, &["a.ts", "c.ts"]),
            ],
            &inv,
        );
        let keys: Vec<(FileId, FileId)> = cc.pairs.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![(0, 1)]);
    }

    #[test]
    fn small_commits_outweigh_large_ones() {
        let inv = src(&["a.ts", "b.ts", "c.ts", "d.ts", "e.ts"]);
        // (a,b) twice alone; (c,d) twice inside five-file commits.
        let cc = build(
            &[
                commit(1_000 * DAY, &["a.ts", "b.ts"]),
                commit(1_000 * DAY, &["a.ts", "b.ts"]),
                commit(1_000 * DAY, &["c.ts", "d.ts", "e.ts", "a.ts", "b.ts"]),
                commit(1_000 * DAY, &["c.ts", "d.ts", "e.ts", "a.ts", "b.ts"]),
            ],
            &inv,
        );
        let w = |i: FileId, j: FileId| cc.pairs.iter().find(|(k, _)| *k == (i, j)).unwrap().1;
        assert!(w(0, 1) > w(2, 3), "tight pair {} vs {}", w(0, 1), w(2, 3));
    }

    #[test]
    fn giant_commits_contribute_no_pairs() {
        let paths: Vec<String> = (0..60).map(|i| format!("f{i}.ts")).collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let inv = src(&refs);
        let cc = build(
            &[commit(1_000 * DAY, &refs), commit(1_001 * DAY, &refs)],
            &inv,
        );
        assert!(cc.pairs.is_empty());
        // Churn still counts them: the files did change.
        assert_eq!(cc.churn[0], 2);
    }

    #[test]
    fn recent_coupling_outweighs_old_coupling() {
        let inv = src(&["a.ts", "b.ts", "c.ts", "d.ts"]);
        let cc = build(
            &[
                commit(1_000 * DAY, &["a.ts", "b.ts"]),
                commit(1_000 * DAY, &["a.ts", "b.ts"]),
                commit(640 * DAY, &["c.ts", "d.ts"]),
                commit(640 * DAY, &["c.ts", "d.ts"]),
            ],
            &inv,
        );
        let w = |i: FileId, j: FileId| cc.pairs.iter().find(|(k, _)| *k == (i, j)).unwrap().1;
        assert!(w(0, 1) > w(2, 3));
    }

    #[test]
    fn commits_outside_the_window_are_ignored() {
        let inv = src(&["a.ts", "b.ts", "c.ts", "d.ts"]);
        let cc = build(
            &[
                commit(2_000 * DAY, &["a.ts", "b.ts"]),
                commit(2_000 * DAY, &["a.ts", "b.ts"]),
                commit(1_000 * DAY, &["c.ts", "d.ts"]),
                commit(1_000 * DAY, &["c.ts", "d.ts"]),
            ],
            &inv,
        );
        let keys: Vec<(FileId, FileId)> = cc.pairs.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![(0, 1)]);
        assert_eq!(cc.churn[2], 0, "out-of-window commits do not count as churn");
    }

    #[test]
    fn the_window_hangs_off_the_last_commit_that_touched_code() {
        // An archived repository: the code stopped moving, then documentation
        // and CI kept committing for years. The code history must still count.
        let inv = src(&["a.ts", "b.ts"]);
        let cc = build(
            &[
                commit(3_000 * DAY, &["README.md"]),
                commit(2_900 * DAY, &[".github/workflows/ci.yml"]),
                commit(1_000 * DAY, &["a.ts", "b.ts"]),
                commit(1_001 * DAY, &["a.ts", "b.ts"]),
            ],
            &inv,
        );
        assert_eq!(cc.commits_read, 2);
        assert_eq!(cc.pairs.len(), 1);
    }

    #[test]
    fn test_to_test_pairs_are_dropped_and_source_to_test_kept() {
        let inv = inv(&[
            ("a.ts", FileClass::Source),
            ("a.test.ts", FileClass::Test),
            ("b.test.ts", FileClass::Test),
        ]);
        let cc = build(
            &[
                commit(1_000 * DAY, &["a.ts", "a.test.ts", "b.test.ts"]),
                commit(1_001 * DAY, &["a.ts", "a.test.ts", "b.test.ts"]),
            ],
            &inv,
        );
        let keys: Vec<(FileId, FileId)> = cc.pairs.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, vec![(0, 1), (0, 2)]);
    }

    #[test]
    fn paths_outside_the_inventory_are_ignored() {
        let inv = src(&["a.ts", "b.ts"]);
        let cc = build(
            &[
                commit(1_000 * DAY, &["a.ts", "b.ts", "deno_dist/a.ts", "README.md"]),
                commit(1_001 * DAY, &["a.ts", "b.ts", "deno_dist/a.ts", "README.md"]),
            ],
            &inv,
        );
        assert_eq!(cc.pairs.len(), 1);
        assert_eq!(cc.churn.len(), 2);
    }

    #[test]
    fn weights_are_scaled_against_the_ninety_ninth_percentile() {
        let inv = src(&["a.ts", "b.ts", "c.ts", "d.ts"]);
        let mut commits = Vec::new();
        // One runaway pair, one ordinary pair.
        for i in 0..40 {
            commits.push(commit(1_000 * DAY + i, &["a.ts", "b.ts"]));
        }
        for i in 0..2 {
            commits.push(commit(1_000 * DAY + i, &["c.ts", "d.ts"]));
        }
        let cc = build(&commits, &inv);
        let w = |i: FileId, j: FileId| cc.pairs.iter().find(|(k, _)| *k == (i, j)).unwrap().1;
        assert!((w(0, 1) - 1.0).abs() < 1e-9, "runaway pair clamps to 1.0");
        assert!(w(2, 3) > 0.0 && w(2, 3) <= 1.0);
    }

    #[test]
    fn no_commits_degrades_to_empty() {
        let cc = build(&[], &src(&["a.ts"]));
        assert!(cc.is_empty());
        assert!(!cc.has_history());
        assert_eq!(cc.churn, vec![0]);
    }

    #[test]
    fn a_directory_without_git_degrades_rather_than_failing() {
        let tmp = std::env::temp_dir().join(format!("codearch-nogit-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let cc = collect(&tmp, &src(&["a.ts"]));
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(!cc.has_history());
        assert!(cc.is_empty());
    }

    #[test]
    fn changed_files_reads_working_tree_and_base_diff() {
        assert_eq!(parse_name_only("src\\a.ts\n\nsrc/b.ts\n"), vec!["src/a.ts", "src/b.ts"]);
        let tmp = std::env::temp_dir().join(format!("codearch-git-diff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git").arg("-C").arg(&tmp).args(args).status().unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(tmp.join("src/a.ts"), "export const a = 1;\n").unwrap();
        std::fs::write(tmp.join("src/b.ts"), "export const b = 1;\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        assert!(changed_files(&tmp, None).unwrap().is_empty());

        git(&["checkout", "-b", "feat"]);
        std::fs::write(tmp.join("src/a.ts"), "export const a = 2;\n").unwrap();
        git(&["add", "src/a.ts"]);
        git(&["commit", "-m", "edit a"]);
        std::fs::write(tmp.join("src/new.ts"), "export const n = 1;\n").unwrap();

        assert_eq!(changed_files(&tmp, None).unwrap(), vec!["src/new.ts"]);
        assert_eq!(changed_files(&tmp, Some("main")).unwrap(), vec!["src/a.ts", "src/new.ts"]);

        std::fs::write(tmp.join("victim.txt"), "keep me").unwrap();
        let option = format!("--output={}", tmp.join("victim.txt").display());
        assert!(changed_files(&tmp, Some(&option)).unwrap_err().contains("not an option"));
        assert!(previous_contents(&tmp, Some(&option), &["src/a.ts".to_string()]).is_empty());
        assert_eq!(std::fs::read_to_string(tmp.join("victim.txt")).unwrap(), "keep me");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
