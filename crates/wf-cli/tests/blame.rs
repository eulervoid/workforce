//! `wf blame` on a line of each way a commit comes in, as far as git and the log tell: no daemon
//! runs, and the tasks had no sessions. What a session wrote is tested in `sessions.rs`, and one of
//! another device in `members.rs`.

use serde_json::{Value, json};
use wf_core::event::{EventBody, Merged, TargetMoved};
use wf_core::id::TaskId;
use wf_core::session::CommitId;
use wf_vcs::testing::{git_in, init_repository};

mod common;

use common::{Sandbox, short};

/// A workforce whose repository has wf's own repository as its remote `wf`.
fn workforce() -> Sandbox {
    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    wf
}

fn commit(wf: &Sandbox, file: &str, text: &str) -> CommitId {
    std::fs::write(wf.repository.join(file), text).unwrap();
    git_in(&wf.repository, &["add", file]);
    git_in(
        &wf.repository,
        &["commit", "--quiet", "-m", &format!("change {file}")],
    );
    head(wf, "HEAD")
}

fn head(wf: &Sandbox, revision: &str) -> CommitId {
    CommitId::Git(
        git_in(&wf.repository, &["rev-parse", revision])
            .parse()
            .unwrap(),
    )
}

/// A task with its branch in the checkout and in wf's repository, whose work is `one.txt` and
/// `two.txt`, a commit each. The checkout is on the target.
fn task_with_work(wf: &Sandbox, title: &str) -> (String, String) {
    let task = wf.add(&["--title", title]);
    let branch = format!("wf/{}", &task[..12]);
    git_in(&wf.repository, &["checkout", "--quiet", "-b", &branch]);
    commit(wf, "one.txt", "one\n");
    commit(wf, "two.txt", "two\n");
    git_in(
        &wf.repository,
        &["push", "--quiet", "wf", &format!("{branch}:{branch}")],
    );
    git_in(&wf.repository, &["checkout", "--quiet", "main"]);
    (task, branch)
}

/// Pushes `main` to wf's repository and records that it has the work of `task` as `merge`.
fn merged(wf: &Sandbox, task: &str, reviewed: CommitId, merge: CommitId) {
    merged_into(wf, "main", task, reviewed, merge);
}

/// The same for the target `target`.
fn merged_into(wf: &Sandbox, target: &str, task: &str, reviewed: CommitId, merge: CommitId) {
    landed(wf, target, task, reviewed, merge, None);
}

/// The same when the log says that the target was at `onto` before.
fn landed(
    wf: &Sandbox,
    target: &str,
    task: &str,
    reviewed: CommitId,
    merge: CommitId,
    onto: Option<CommitId>,
) {
    git_in(&wf.repository, &["push", "--quiet", "wf", target]);
    let task: TaskId = task.parse().unwrap();
    wf.author(EventBody::Merged(Merged {
        task,
        reviewed,
        commit: merge,
        target: wf_core::testing::branch(target),
        onto,
    }));
}

fn blame(wf: &Sandbox, line: &str) -> Value {
    wf.json(&["blame", line])
}

#[test]
fn a_line_is_told_with_its_task_before_and_after_the_merge_of_it() {
    let wf = workforce();
    let (task, branch) = task_with_work(&wf, "Count to two");
    git_in(&wf.repository, &["checkout", "--quiet", &branch]);
    let line = blame(&wf, "one.txt:1");
    assert_eq!(line["origin"], json!({"kind": "in_progress"}), "{line}");
    assert_eq!(line["task"]["id"], *task, "{line}");
    git_in(&wf.repository, &["checkout", "--quiet", "main"]);

    // As the merge task resolves nothing itself, only a merge made by hand can change a line.
    git_in(
        &wf.repository,
        &["merge", "--quiet", "--no-ff", "--no-commit", &branch],
    );
    std::fs::write(wf.repository.join("two.txt"), "two\nof the merge\n").unwrap();
    git_in(&wf.repository, &["add", "two.txt"]);
    git_in(&wf.repository, &["commit", "--quiet", "-m", "Merge it"]);
    let merge = head(&wf, "HEAD");
    merged(&wf, &task, head(&wf, &branch), merge);
    wf.run(&["task", "done", short(&task)]);
    wf.run(&["task", "archive", short(&task)]);

    let line = blame(&wf, "one.txt:1");
    assert_eq!(
        line["origin"],
        json!({"kind": "merged", "merge": merge.to_string()}),
        "{line}"
    );
    assert_eq!(line["task"]["title"], "Count to two", "{line}");
    assert_eq!(line["task"]["archived"], true, "{line}");
    assert_eq!(line["commit"]["summary"], "change one.txt", "{line}");

    let line = blame(&wf, "two.txt:2");
    assert_eq!(line["origin"]["kind"], "changed_by_merge", "{line}");
    assert_eq!(line["task"]["title"], "Count to two", "{line}");
}

#[test]
fn a_line_of_a_pull_request_the_origin_squashed_or_rebased_is_told_with_its_task() {
    let wf = workforce();
    let (squashed, branch) = task_with_work(&wf, "Squashed");
    git_in(&wf.repository, &["merge", "--quiet", "--squash", &branch]);
    git_in(
        &wf.repository,
        &["commit", "--quiet", "-m", "Squashed (#1)"],
    );
    let squash = head(&wf, "HEAD");
    merged(&wf, &squashed, head(&wf, &branch), squash);
    let line = blame(&wf, "one.txt:1");
    assert_eq!(
        line["origin"],
        json!({"kind": "merged", "merge": squash.to_string()}),
        "{line}"
    );
    assert_eq!(line["task"]["title"], "Squashed", "{line}");

    let rebased = wf.add(&["--title", "Rebased"]);
    git_in(&wf.repository, &["checkout", "--quiet", "-b", "rebased"]);
    let first = commit(&wf, "three.txt", "three\n");
    let reviewed = commit(&wf, "four.txt", "four\n");
    git_in(&wf.repository, &["push", "--quiet", "wf", "rebased"]);
    git_in(&wf.repository, &["checkout", "--quiet", "main"]);
    commit(&wf, "own.txt", "own\n");
    git_in(
        &wf.repository,
        &["cherry-pick", &first.to_string(), &reviewed.to_string()],
    );
    let last = head(&wf, "HEAD");
    merged(&wf, &rebased, reviewed, last);
    for file in ["three.txt:1", "four.txt:1"] {
        let line = blame(&wf, file);
        assert_eq!(
            line["origin"],
            json!({"kind": "merged", "merge": last.to_string()}),
            "{line}"
        );
        assert_eq!(line["task"]["title"], "Rebased", "{line}");
    }
    // The principal's own commit right before them is not of the pull request.
    let line = blame(&wf, "own.txt:1");
    assert_eq!(line["origin"], json!({"kind": "outside_wf"}), "{line}");
    assert_eq!(line["task"], Value::Null, "{line}");
}

#[test]
fn a_rebased_line_without_the_reviewed_work_is_told_as_a_maybe() {
    let wf = workforce();
    let task = wf.add(&["--title", "Rebased elsewhere"]);
    commit(&wf, "one.txt", "one\n");
    let last = commit(&wf, "two.txt", "two\n");
    let elsewhere = CommitId::Git("0123456789abcdef0123456789abcdef01234567".parse().unwrap());
    merged(&wf, &task, elsewhere, last);
    let line = blame(&wf, "one.txt:1");
    assert_eq!(line["origin"]["kind"], "maybe_rebased", "{line}");
    assert_eq!(line["origin"]["task"], *task, "{line}");
    assert_eq!(blame(&wf, "two.txt:1")["origin"]["kind"], "merged");
}

/// Merges `branch` into the branch the checkout is on.
fn merge(wf: &Sandbox, branch: &str) -> CommitId {
    git_in(
        &wf.repository,
        &["merge", "--quiet", "--no-ff", "-m", "Merge it", branch],
    );
    head(wf, "HEAD")
}

#[test]
fn a_line_merged_into_another_target_is_told_with_the_task_that_first_brought_it_in() {
    let wf = workforce();
    let (fix, branch) = task_with_work(&wf, "Fix the release");
    git_in(&wf.repository, &["checkout", "--quiet", "-b", "release"]);
    let into_release = merge(&wf, &branch);
    merged_into(&wf, "release", &fix, head(&wf, &branch), into_release);
    let told_with_the_fix = || {
        let line = blame(&wf, "one.txt:1");
        assert_eq!(
            line["origin"],
            json!({"kind": "merged", "merge": into_release.to_string()}),
            "{line}"
        );
        assert_eq!(line["task"]["title"], "Fix the release", "{line}");
    };
    told_with_the_fix();

    // The principal takes the release into `main` by hand, which no task is behind.
    git_in(&wf.repository, &["checkout", "--quiet", "main"]);
    commit(&wf, "own.txt", "own\n");
    merge(&wf, "release");
    git_in(&wf.repository, &["push", "--quiet", "wf", "main"]);
    told_with_the_fix();

    // A task takes `main` into the release, with a commit made on `main` outside wf.
    let update = wf.add(&["--title", "Update the release"]);
    git_in(&wf.repository, &["checkout", "--quiet", "release"]);
    let updated = merge(&wf, "main");
    merged_into(&wf, "release", &update, head(&wf, "main"), updated);
    told_with_the_fix();
    let line = blame(&wf, "own.txt:1");
    assert_eq!(line["origin"], json!({"kind": "outside_wf"}), "{line}");
}

#[test]
fn work_that_landed_as_commits_with_a_merge_of_the_target_is_told_apart_from_what_it_merged() {
    let wf = workforce();
    let (counted, branch) = task_with_work(&wf, "Count to two");
    let before = head(&wf, "main");
    git_in(&wf.repository, &["merge", "--quiet", "--ff-only", &branch]);
    let last = head(&wf, "HEAD");
    landed(&wf, "main", &counted, last, last, Some(before));
    // Another agent began before that, and takes the target into its branch before it lands.
    let greeted = wf.add(&["--title", "Greet"]);
    git_in(
        &wf.repository,
        &["checkout", "--quiet", "-b", "greet", &before.to_string()],
    );
    commit(&wf, "hello.txt", "hello\n");
    git_in(&wf.repository, &["checkout", "--quiet", "main"]);
    commit(&wf, "own.txt", "own\n");
    let onto = head(&wf, "main");
    wf.author(EventBody::TargetMoved(TargetMoved {
        target: wf_core::testing::branch("main"),
        commit: onto,
        onto: last,
    }));
    git_in(&wf.repository, &["checkout", "--quiet", "greet"]);
    let update = merge(&wf, "main");
    git_in(&wf.repository, &["checkout", "--quiet", "main"]);
    git_in(&wf.repository, &["merge", "--quiet", "--ff-only", "greet"]);
    landed(&wf, "main", &greeted, update, update, Some(onto));

    for (line, title) in [
        ("one.txt:1", "Count to two"),
        ("two.txt:1", "Count to two"),
        ("hello.txt:1", "Greet"),
    ] {
        let told = blame(&wf, line);
        assert_eq!(told["origin"]["kind"], "merged", "{told}");
        assert_eq!(told["task"]["title"], title, "{told}");
    }
    let own = blame(&wf, "own.txt:1");
    assert_eq!(own["origin"], json!({"kind": "outside_wf"}), "{own}");
}

#[test]
fn a_commit_is_told_with_its_task_also_when_its_lines_are_gone() {
    let wf = workforce();
    let (task, branch) = task_with_work(&wf, "Count to two");
    let work = head(&wf, &format!("{branch}^"));
    let told = blame(&wf, &work.to_string());
    assert_eq!(told["origin"], json!({"kind": "in_progress"}), "{told}");
    assert_eq!(told["task"]["id"], *task, "{told}");

    let onto = head(&wf, "main");
    let merge = merge(&wf, &branch);
    landed(&wf, "main", &task, head(&wf, &branch), merge, Some(onto));
    git_in(&wf.repository, &["rm", "--quiet", "one.txt"]);
    git_in(&wf.repository, &["commit", "--quiet", "-m", "Drop it"]);
    git_in(&wf.repository, &["push", "--quiet", "wf", "main"]);

    let told = blame(&wf, &work.to_string()[..10]);
    assert_eq!(told["commit"]["id"], work.to_string(), "{told}");
    assert_eq!(told["commit"]["summary"], "change one.txt", "{told}");
    assert_eq!(
        told["origin"],
        json!({"kind": "merged", "merge": merge.to_string()}),
        "{told}"
    );
    assert_eq!(told["task"]["title"], "Count to two", "{told}");

    let shown = wf.run(&["blame", &merge.to_string()]);
    assert!(shown.contains("Count to two"), "{shown}");
    assert!(shown.contains("the merge of the task itself"), "{shown}");
    let dropped = blame(&wf, "main");
    assert_eq!(dropped["origin"]["kind"], "outside_wf", "{dropped}");
    assert_eq!(dropped["task"], Value::Null, "{dropped}");
}

#[test]
fn a_line_no_task_is_behind_says_so() {
    let wf = workforce();
    commit(&wf, "own.txt", "own\n");
    let unpushed = wf.run(&["blame", "own.txt:1"]);
    assert!(
        unpushed.contains("no target and no branch of a task has the commit"),
        "{unpushed}"
    );
    git_in(&wf.repository, &["push", "--quiet", "wf", "main"]);
    let own = wf.run(&["blame", "own.txt:1"]);
    assert!(own.contains("change own.txt"), "{own}");
    assert!(own.contains("made outside wf"), "{own}");

    std::fs::write(wf.repository.join("own.txt"), "own\nnew\n").unwrap();
    let new = wf.run(&["blame", "own.txt:2"]);
    assert!(new.contains("not committed yet"), "{new}");

    let past = wf.fail(&["blame", "own.txt:3"]);
    assert!(past.contains("only 2 lines"), "{past}");
    let no_line = wf.fail(&["blame", "own.txt"]);
    assert!(no_line.contains("src/main.rs:42"), "{no_line}");
}
