//! `wf import --resign`: the export of a fork by event version 2 becomes one plain workforce of
//! the current version. Delete with `wf_core::resign` once no log of version 2 is left.

mod common;

use std::path::PathBuf;

use common::{Sandbox, comments, short};
use serde_json::Value;
use wf_core::id::{HashId, SessionId, TaskId};
use wf_core::item::TaskState;
use wf_core::session::EndReason;

fn workforce_id(sandbox: &Sandbox) -> String {
    sandbox.json(&["status"])["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn workforce_directory(sandbox: &Sandbox, id: &str) -> PathBuf {
    sandbox.data.join("workforce").join(id)
}

/// Starts and ends a session of `agent` on `item` by writing the events the daemon would,
/// straight into the store of the sandbox.
fn ended_session(sandbox: &Sandbox, agent: &str, item: TaskId) -> SessionId {
    let started = sandbox.author(wf_core::testing::start_session(agent, item));
    let session = SessionId::from(started.id());
    sandbox.author(wf_core::testing::end_session(session, EndReason::Released));
    session
}

/// The policy's `[tasks]` as version 2 wrote it, as the type `task`.
const TASKS: &str = "[tasks]\nreview = \"manual\"\nrecovery = \"standard\"\n";
const TASK_TYPE: &str = "[types.task]\nreview = \"manual\"\nrecovery = \"standard\"\n\
                         lane = \"default\"\nfields = [\"priority\", \"labels\", \"requires\"]\n\
                         depends_on = [\"task\"]\ninitial = \"open\"\n\
                         states = [\"draft\", \"open\", \"active\", \"review\", \"done\", \"cancelled\"]\n";

/// The body of an event as version 5 showed it: nothing named a target, agents had lanes in place
/// of roles and tasks one lane, none of their own here.
fn with_lanes(kind: &Value, body: &mut Value) {
    body.as_object_mut().unwrap().remove("target");
    if kind == "AgentDefined" {
        let body = body.as_object_mut().unwrap();
        body.remove("roles").unwrap();
        body.insert("lanes".to_string(), serde_json::json!(["default"]));
    }
    if kind == "TaskCreated" {
        body["lane"] = Value::Null;
    }
}

/// What an export by version 5 showed where the current one differs: the version, lanes, and
/// those of the policy. The task titled `Docs` is in the lane `docs`.
fn as_version_five(export: &str) -> String {
    let mut text = String::new();
    for line in export.lines() {
        let mut event: Value = serde_json::from_str(line).unwrap();
        event["content"]["v"] = 5.into();
        let kind = event["kind"].clone();
        let body = &mut event["content"]["body"];
        with_lanes(&kind, body);
        if body["title"] == "Docs" {
            body["lane"] = "docs".into();
        }
        if kind == "Genesis" || kind == "PolicySet" {
            let policy = body["statement"]["policy"].as_str().unwrap();
            let laned = policy.replace("[tasks]\n", "[tasks]\nlane = \"default\"\n");
            assert_ne!(laned, policy);
            body["statement"]["policy"] =
                format!("[lanes.default]\n[lanes.docs]\n[lanes.supervision]\n\n{laned}").into();
        }
        text.push_str(&serde_json::to_string(&event).unwrap());
        text.push('\n');
    }
    text
}

/// What an export by version 2 showed where the current one differs: lanes, the version, the names of
/// the bodies of tasks and the `item` that names a task, the type of an item, its recovery level
/// and its bundle and dependencies outside its creation, the link of a dependency, and the types of
/// the policy.
fn as_version_two(export: &str) -> String {
    let mut text = String::new();
    for line in export.lines() {
        let mut event: Value = serde_json::from_str(line).unwrap();
        event["content"]["v"] = 2.into();
        let kind = event["kind"].clone();
        let body = &mut event["content"]["body"];
        with_lanes(&kind, body);
        if kind == "TaskCreated" {
            let body = body.as_object_mut().unwrap();
            assert_eq!(body.remove("recovery"), Some(Value::Null));
            assert_eq!(body.remove("bundle"), Some(Value::Null));
            assert_eq!(body.remove("depends_on"), Some(serde_json::json!([])));
            body.insert("item_type".to_string(), "task".into());
        }
        if kind == "TaskLinked" {
            let depends_on = body.as_object_mut().unwrap().remove("depends_on").unwrap();
            body["link"] = serde_json::json!({ "DependsOn": depends_on });
        }
        if let Some(task) = body.as_object_mut().and_then(|body| body.remove("task")) {
            body["item"] = task;
        }
        if let Some(rest) = kind.as_str().and_then(|kind| kind.strip_prefix("Task")) {
            event["kind"] = format!("Item{rest}").into();
        }
        let body = &mut event["content"]["body"];
        if kind == "Genesis" || kind == "PolicySet" {
            let policy = body["statement"]["policy"].as_str().unwrap();
            assert!(policy.contains(TASKS), "{policy}");
            body["statement"]["policy"] = policy.replace(TASKS, TASK_TYPE).into();
        }
        text.push_str(&serde_json::to_string(&event).unwrap());
        text.push('\n');
    }
    text
}

fn item_by_title<'a>(list: &'a Value, title: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|item| item["title"] == title)
        .unwrap_or_else(|| panic!("no item {title} in {list}"))
}

/// Title, state, priority and how many items wait on it of every item, in the order of their titles.
fn summaries(list: &Value) -> Vec<(String, String, String, usize)> {
    let mut summaries: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            (
                item["title"].as_str().unwrap().to_string(),
                item["state"].as_str().unwrap().to_string(),
                item["priority"].to_string(),
                item["blocking"].as_array().unwrap().len(),
            )
        })
        .collect();
    summaries.sort();
    summaries
}

#[test]
fn the_export_of_a_fork_is_signed_again_as_one_workforce_with_its_local_data() {
    let sandbox = Sandbox::new();
    wf_vcs::testing::init_repository(&sandbox.repository);
    sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);
    sandbox.run(&["agent", "add", "coder", "--harness", "opencode"]);
    let first = sandbox.add(&["--title", "First", "--priority", "P1"]);
    let second = sandbox.add(&[
        "--title",
        "Second",
        "--body",
        &format!("after #{}\n\n- [ ] one step", short(&first)),
    ]);
    sandbox.run(&["task", "done", short(&second)]);
    let session = ended_session(&sandbox, "coder", first.parse().unwrap());

    sandbox.run(&["fork", "--name", "demo v2"]);
    let fork = workforce_id(&sandbox);
    sandbox.run(&[
        "comment",
        short(&first),
        &format!("see #{}", short(&second)),
    ]);
    let comment = comments(&sandbox.json(&["task", "show", short(&first)]))[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let third = sandbox.add(&[
        "--title",
        "Third",
        "--body",
        &format!("like #{}", short(&first)),
    ]);
    sandbox.run(&["task", "link", short(&third), "--depends-on", short(&first)]);
    let policy = sandbox.run(&["policy", "show"]);
    let file = sandbox.root.path().join("policy.toml");
    std::fs::write(&file, format!("{policy}\n# rewritten\n")).unwrap();
    sandbox.run(&["policy", "apply", file.to_str().unwrap()]);
    let items = sandbox.json(&["task", "list"]);

    // What this machine keeps of the fork by id.
    let old_directory = workforce_directory(&sandbox, &fork);
    let first_name = &first[..12];
    let bare = wf_vcs::GitCli::open(&old_directory.join("git")).unwrap();
    let main = bare.branch_head("main").unwrap();
    let first_item: TaskId = first.parse().unwrap();
    bare.create_agent_repository(
        &old_directory.join("repos").join(first_name),
        &wf_vcs::item_branch(first_item),
        main,
    )
    .unwrap();
    bare.ensure_item_branch(first_item, main).unwrap();
    std::fs::write(
        old_directory.join("repos").join(first_name).join("new.txt"),
        "uncommitted",
    )
    .unwrap();
    let snapshot = wf_vcs::take_snapshot(&old_directory, first_item, session).unwrap();
    std::fs::create_dir_all(
        old_directory
            .join("repos")
            .join(format!("{first_name}-review-x")),
    )
    .unwrap();
    let transcripts = old_directory.join("transcripts");
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(transcripts.join(format!("{session}.jsonl")), "said\n").unwrap();
    std::fs::write(
        transcripts.join(format!("{session}.agent-session.json")),
        serde_json::json!({ "id": "agent-1", "prompted_ms": 1, "model": "m", "told": [comment] })
            .to_string(),
    )
    .unwrap();
    std::fs::write(transcripts.join("stray.jsonl"), "").unwrap();
    std::fs::create_dir_all(old_directory.join("check-logs")).unwrap();
    std::fs::write(old_directory.join("check-logs").join("tree.log"), "ok\n").unwrap();

    let export = as_version_two(&sandbox.run(&["export"]));
    let file = sandbox.root.path().join("export.jsonl");
    std::fs::write(&file, export).unwrap();

    // A workforce file that cannot be read stops the import before it writes anything.
    let workforce_file = sandbox.repository.join(".workforce.toml");
    let valid = std::fs::read_to_string(&workforce_file).unwrap();
    std::fs::write(&workforce_file, format!("<<<<<<< HEAD\n{valid}")).unwrap();
    let error = sandbox.fail(&["import", "--resign", file.to_str().unwrap()]);
    assert!(error.contains("not a valid workforce file"), "{error}");
    std::fs::write(&workforce_file, valid).unwrap();

    let resigned = sandbox.json(&["import", "--resign", file.to_str().unwrap()]);

    let new = resigned["workforce"].as_str().unwrap().to_string();
    assert_eq!(resigned["old_workforce"], fork.as_str());
    assert_eq!(workforce_id(&sandbox), new, "{resigned}");
    assert_eq!(resigned["dropped_events"]["Genesis"], 2, "{resigned}");
    assert_eq!(resigned["dropped_events"]["PolicySet"], 1, "{resigned}");

    // One plain workforce, with the items the fork had.
    let status = sandbox.json(&["status"]);
    assert_eq!(status["name"], "demo v2");
    assert_eq!(status["forked_from"], Value::Null, "{status}");
    let resigned_items = sandbox.json(&["task", "list"]);
    assert_eq!(summaries(&resigned_items), summaries(&items));
    assert!(
        sandbox.run(&["policy", "show"]).contains("# rewritten"),
        "the latest policy is the policy of the new genesis"
    );

    // References name the new ids.
    let new_first = item_by_title(&resigned_items, "First")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let new_second = item_by_title(&resigned_items, "Second")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let shown = sandbox.json(&["task", "show", short(&new_second)]);
    assert_eq!(
        shown["body"][0]["text"],
        format!("after #{}", short(&new_first))
    );
    assert_eq!(shown["body"][1]["text"], "one step");
    let shown = comments(&sandbox.json(&["task", "show", short(&new_first)]));
    assert_eq!(shown[0]["text"], format!("see #{}", short(&new_second)));
    let new_comment = shown[0]["id"].as_str().unwrap();

    // The map of ids beside the store.
    let new_directory = workforce_directory(&sandbox, &new);
    let map = std::fs::read_to_string(new_directory.join("resigned-ids.tsv")).unwrap();
    assert!(
        map.contains(&format!("{fork}\t{new}\tWorkforce\n")),
        "{map}"
    );
    assert!(
        map.contains(&format!("{first}\t{new_first}\tTaskCreated\n")),
        "{map}"
    );
    let new_session = map
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{session}\t")))
        .and_then(|rest| rest.strip_suffix("\tSessionStarted"))
        .unwrap_or_else(|| panic!("no session in {map}"));

    // The local data, moved under the new ids.
    let new_first_name = &new_first[..12];
    let repository = new_directory.join("repos").join(new_first_name);
    assert_eq!(
        wf_vcs::agent_branch_head(
            &repository,
            &wf_vcs::item_branch(new_first.parse().unwrap())
        ),
        Some(main)
    );
    let new_bare = wf_vcs::GitCli::open(&new_directory.join("git")).unwrap();
    assert_eq!(
        new_bare
            .branch_head(&wf_vcs::item_branch(new_first.parse().unwrap()))
            .unwrap(),
        main
    );
    let new_transcripts = new_directory.join("transcripts");
    assert_eq!(
        std::fs::read_to_string(new_transcripts.join(format!("{new_session}.jsonl"))).unwrap(),
        "said\n"
    );
    let record: Value = serde_json::from_str(
        &std::fs::read_to_string(new_transcripts.join(format!("{new_session}.agent-session.json")))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(record["told"], serde_json::json!([new_comment]));
    assert_eq!(
        std::fs::read_to_string(new_directory.join("check-logs/tree.log")).unwrap(),
        "ok\n"
    );
    // The snapshot, its committed files read through the new workforce's repository.
    let snapshots = wf_vcs::snapshot_repository(&new_directory, new_first.parse().unwrap());
    for (file, contents) in [("file.txt", "one\ntwo\nthree"), ("new.txt", "uncommitted")] {
        let blob = format!("{}:{file}", snapshot.tree);
        assert_eq!(
            wf_vcs::testing::git_in(&snapshots, &["cat-file", "blob", &blob]),
            contents
        );
    }
    assert_eq!(
        std::fs::read_to_string(snapshots.join("objects/info/alternates")).unwrap(),
        format!("{}\n", new_directory.join("git/objects").display())
    );
    let dropped = resigned["dropped"].to_string();
    assert!(
        dropped.contains(&format!("repos/{first_name}-review-x")),
        "{dropped}"
    );
    assert!(dropped.contains("transcripts/stray.jsonl"), "{dropped}");

    // The old directory is the backup, and a second import does not overwrite the first.
    assert!(old_directory.join("store.redb").is_file());
    assert!(old_directory.join("repos").join(first_name).is_dir());
    let again = sandbox.fail(&["import", "--resign", file.to_str().unwrap()]);
    assert!(again.contains("exists already"), "{again}");
}

/// A workforce with a work session of `coder` on "First", which is active, and a review session on
/// "Second", neither ended, as a daemon that stops leaves them. Returns the task and the sessions.
fn with_open_sessions(sandbox: &Sandbox) -> (TaskId, [SessionId; 2]) {
    wf_vcs::testing::init_repository(&sandbox.repository);
    sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);
    sandbox.run(&["agent", "add", "coder", "--harness", "opencode"]);
    let first: TaskId = sandbox.add(&["--title", "First"]).parse().unwrap();
    let second: TaskId = sandbox.add(&["--title", "Second"]).parse().unwrap();
    let work = sandbox.author(wf_core::testing::start_session("coder", first));
    sandbox.author(wf_core::testing::moved(first, TaskState::Active));
    sandbox.author(wf_core::testing::moved(second, TaskState::Review));
    let review = sandbox.author(wf_core::testing::start_review("coder", second, None));
    (first, [work.id().into(), review.id().into()])
}

#[test]
fn the_sessions_a_stopped_daemon_left_open_end_interrupted_with_the_commits_of_their_work() {
    let sandbox = Sandbox::new();
    let (first, [work, review]) = with_open_sessions(&sandbox);
    let old_directory = workforce_directory(&sandbox, &workforce_id(&sandbox));
    let bare = wf_vcs::GitCli::open(&old_directory.join("git")).unwrap();
    let main = bare.branch_head("main").unwrap();
    bare.ensure_item_branch(first, main).unwrap();
    let agent = wf_vcs::item_repository(&old_directory, first);
    let branch = wf_vcs::item_branch(first);
    bare.create_agent_repository(&agent, &branch, main).unwrap();
    // Committed after the daemon last copied the commits of the agent.
    std::fs::write(agent.join("work.txt"), "work").unwrap();
    wf_vcs::testing::git_in(&agent, &["add", "--all"]);
    let identity = ["-c", "user.name=A", "-c", "user.email=a@example.com"];
    let commit = ["-c", "commit.gpgsign=false", "commit", "--quiet", "-m", "w"];
    wf_vcs::testing::git_in(&agent, &[&identity[..], &commit[..]].concat());
    let head = wf_vcs::agent_branch_head(&agent, &branch).unwrap();
    std::fs::write(agent.join("unfinished.txt"), "not yet").unwrap();

    let file = sandbox.root.path().join("export.jsonl");
    std::fs::write(&file, as_version_two(&sandbox.run(&["export"]))).unwrap();
    let resigned = sandbox.json(&["import", "--resign", file.to_str().unwrap()]);

    let ended = resigned["ended_sessions"].as_array().unwrap();
    assert_eq!(ended.len(), 2, "{resigned}");
    for (view, old, role, title, state, head) in [
        (&ended[0], work, "work", "First", "open", Some(head)),
        (&ended[1], review, "review", "Second", "review", None),
    ] {
        assert_eq!(view["old_session"], old.to_string());
        assert_eq!(view["agent"], "coder");
        assert_eq!(view["role"], role);
        assert_eq!(view["title"], title);
        assert_eq!(view["state"], state);
        let head = head.map_or(Value::Null, |head| head.to_string().into());
        assert_eq!(view["head"], head);
    }
    assert_eq!(
        sandbox.json(&["session", "list", "--live"]),
        serde_json::json!([])
    );
    let tasks = sandbox.json(&["task", "list"]);
    assert_eq!(item_by_title(&tasks, "First")["state"], "open");

    // The commits are in the repository of the new workforce, the rest in the agent's.
    let new_first: TaskId = ended[0]["task"].as_str().unwrap().parse().unwrap();
    let directory = workforce_directory(&sandbox, resigned["workforce"].as_str().unwrap());
    let bare = wf_vcs::GitCli::open(&directory.join("git")).unwrap();
    assert_eq!(
        bare.branch_head(&wf_vcs::item_branch(new_first)).unwrap(),
        head
    );
    let agent = wf_vcs::item_repository(&directory, new_first);
    assert_eq!(
        wf_vcs::testing::git_in(&agent, &["status", "--porcelain"]),
        "?? unfinished.txt"
    );
}

#[test]
fn a_workforce_with_lanes_is_signed_again_and_the_import_names_the_tasks_of_other_lanes() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);
    sandbox.run(&["agent", "add", "coder", "--harness", "opencode"]);
    sandbox.add(&["--title", "Code"]);
    sandbox.add(&["--title", "Docs"]);
    // Another policy than the genesis had, as the new workforce has the id of the old one otherwise.
    let policy = format!("{}\n# rewritten\n", sandbox.run(&["policy", "show"]));
    let file = sandbox.root.path().join("policy.toml");
    std::fs::write(&file, &policy).unwrap();
    sandbox.run(&["policy", "apply", file.to_str().unwrap()]);
    let file = sandbox.root.path().join("export.jsonl");
    std::fs::write(&file, as_version_five(&sandbox.run(&["export"]))).unwrap();

    let printed = sandbox.run(&["import", "--resign", file.to_str().unwrap()]);
    assert!(
        printed.contains("Docs, which is open, was in the lane docs"),
        "{printed}"
    );
    assert!(!printed.contains("Code"), "{printed}");
    assert_eq!(
        sandbox.json(&["agent", "list"])[0]["roles"],
        serde_json::json!(["work", "review", "diagnose"])
    );
    assert_eq!(sandbox.run(&["policy", "show"]).trim(), policy.trim());
    assert_eq!(
        summaries(&sandbox.json(&["task", "list"]))
            .iter()
            .map(|(title, ..)| title.as_str())
            .collect::<Vec<_>>(),
        ["Code", "Docs"]
    );
}

#[test]
fn open_sessions_of_another_device_end_only_with_the_word_that_its_daemon_is_stopped() {
    let sandbox = Sandbox::new();
    let (_, [_, review]) = with_open_sessions(&sandbox);
    let export: String = as_version_two(&sandbox.run(&["export"]))
        .lines()
        .map(|line| {
            let mut event: Value = serde_json::from_str(line).unwrap();
            if event["id"] == review.to_string() {
                let other = wf_core::testing::Fixture::new(1).devices[0].key();
                event["content"]["author"] = serde_json::to_value(other).unwrap();
            }
            format!("{event}\n")
        })
        .collect();
    let file = sandbox.root.path().join("export.jsonl");
    std::fs::write(&file, export).unwrap();
    let old = workforce_id(&sandbox);

    let error = sandbox.fail(&["import", "--resign", file.to_str().unwrap()]);
    assert!(error.contains(&review.short()), "{error}");
    assert!(error.contains("--other-devices-stopped"), "{error}");
    assert_eq!(workforce_id(&sandbox), old, "nothing was written");

    let printed = sandbox.run(&[
        "import",
        "--resign",
        "--other-devices-stopped",
        file.to_str().unwrap(),
    ]);
    assert!(
        printed.contains(&format!("ended session {} as interrupted", review.short())),
        "{printed}"
    );
}
