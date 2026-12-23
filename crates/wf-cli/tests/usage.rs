//! What sessions used, read back through `wf task show` and `wf stats`: summed over the sessions
//! of every role and device, with what is not known said to be not known.

mod common;

use std::path::Path;

use common::{Sandbox, short};
use serde_json::Value;
use wf_core::event::{DeviceBound, Event, EventBody, InviteCreated, InviteKind};
use wf_core::id::{SessionId, TaskId, WorkforceId};
use wf_core::identity::{Actor, DeviceSigner, InviteSigner, PrincipalSigner, Signed};
use wf_core::session::{EndReason, SessionRole};
use wf_core::testing::{count_usage, end_session, start_session, start_session_as};
use wf_core::usage::{Tokens, Usage};
use wf_store::{RedbStore, Replica};

fn read_key(path: &Path) -> [u8; 32] {
    let text = std::fs::read_to_string(path).unwrap();
    let bytes = data_encoding::HEXLOWER
        .decode(text.trim().as_bytes())
        .unwrap();
    bytes.try_into().unwrap()
}

/// The store of the sandbox's workforce, written as its daemon and another device of the
/// principal would.
struct Store {
    replica: Replica<RedbStore>,
    workforce: WorkforceId,
    principal: PrincipalSigner,
    device: DeviceSigner,
}

impl Store {
    fn open(sandbox: &Sandbox) -> Self {
        let id = sandbox.json(&["status"])["id"]
            .as_str()
            .unwrap()
            .to_string();
        let directory = sandbox.data.join("workforce").join(&id);
        let workforce: WorkforceId = id.parse().unwrap();
        Self {
            replica: Replica::open(
                RedbStore::open(directory.join("store.redb")).unwrap(),
                workforce,
            )
            .unwrap(),
            workforce,
            principal: PrincipalSigner::from_bytes(&read_key(&directory.join("principal.key")))
                .unwrap(),
            device: DeviceSigner::from_bytes(&read_key(
                &sandbox.data.join("workforce/keys/device.key"),
            ))
            .unwrap(),
        }
    }

    fn actor(&self) -> Actor {
        Actor::Principal(self.principal.key())
    }

    /// Writes `body` from this device.
    fn here(&mut self, body: EventBody) -> Event {
        let actor = self.actor();
        self.replica
            .author(&self.device, actor, wf_store::now_ms(), body)
            .unwrap()
    }

    /// Writes `body` from `device`, another device of the principal.
    fn on(&mut self, device: &DeviceSigner, body: EventBody) -> Event {
        let event = self
            .replica
            .state()
            .builder(device.key(), self.actor(), wf_store::now_ms())
            .unwrap()
            .sign(device, body)
            .unwrap();
        self.replica.receive(event.clone()).unwrap();
        event
    }

    /// Binds a second device to the principal, as `wf device join` would.
    fn bind_another_device(&mut self) -> DeviceSigner {
        let secret = InviteSigner::generate([7; 32]);
        let invite = self.here(EventBody::InviteCreated(
            Signed::sign(
                &self.principal,
                Some(self.workforce),
                InviteCreated {
                    kind: InviteKind::Device,
                    invite: secret.key(),
                    expires_ms: wf_store::now_ms() + 60 * 60 * 1000,
                },
            )
            .unwrap(),
        ));
        let other = DeviceSigner::from_bytes(&[8; 32]).unwrap();
        let proof = secret
            .prove(self.workforce, invite.id(), other.key())
            .unwrap();
        let bound = self
            .replica
            .state()
            .builder(other.key(), self.actor(), wf_store::now_ms())
            .unwrap()
            .depending_on(invite.id())
            .sign(
                &other,
                EventBody::DeviceBound(DeviceBound {
                    invite: invite.id(),
                    proof,
                }),
            )
            .unwrap();
        self.replica.receive(bound).unwrap();
        other
    }
}

/// `turns` turns of a minute, of which the harness left the cost of `without_cost` out, costing
/// `micros` dollars in millionths for the rest, with `calls` tool calls of which one failed.
fn used(turns: u32, without_cost: u32, micros: u64, calls: u32) -> Usage {
    let mut usage = Usage {
        counting: 1,
        turns,
        turns_without_cost: without_cost,
        turn_time_ms: u64::from(turns) * 60_000,
        tool_calls: calls,
        failed_tool_calls: 1,
        ..Usage::default()
    };
    usage.cost.insert("USD".into(), micros);
    usage.add_tokens(
        Some("model"),
        Tokens {
            input: 100_000,
            output: 50_000,
            cache_read: 350_000,
            ..Tokens::default()
        },
    );
    usage
}

fn session_id(event: &Event) -> SessionId {
    event.id().into()
}

#[test]
fn what_the_sessions_of_an_item_used_is_summed_over_its_devices_and_says_what_is_unreported() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    sandbox.run(&["agent", "add", "coder", "--harness", "opencode"]);
    sandbox.run(&["agent", "add", "reviewer", "--harness", "opencode"]);
    let item = sandbox.add(&["--title", "Count the cost"]);
    let id: TaskId = item.parse().unwrap();

    let mut store = Store::open(&sandbox);
    let other = store.bind_another_device();
    // A work session here, counted whole.
    let work = session_id(&store.here(start_session("coder", id)));
    store.here(end_session(work, EndReason::Released));
    store.here(count_usage(work, used(3, 0, 2_000_000, 10)));
    // A work session on the other device, whose harness left the cost of 2 of 9 turns out.
    let elsewhere = session_id(&store.on(&other, start_session("coder", id)));
    store.on(&other, end_session(elsewhere, EndReason::Submitted));
    store.on(&other, count_usage(elsewhere, used(9, 2, 4_120_000, 20)));
    // A review that is still running: not counted yet.
    store.here(start_session_as(
        "reviewer",
        id,
        SessionRole::Review {
            commit: None,
            step: None,
        },
    ));
    drop(store);

    let shown = sandbox.json(&["task", "show", short(&item)]);
    let usage = &shown["stats"]["usage"];
    assert_eq!(
        (&usage["counted"], &usage["uncounted"]),
        (&2.into(), &1.into()),
        "{usage}"
    );
    assert_eq!(usage["tokens"]["input"], 200_000, "{usage}");
    assert_eq!(usage["cost"]["USD"], 6_120_000, "{usage}");
    assert_eq!(
        (&usage["turns"], &usage["turns_without_cost"]),
        (&12.into(), &2.into())
    );
    assert_eq!(usage["turn_time_ms"], 12 * 60_000);
    assert_eq!(
        (&usage["tool_calls"], &usage["failed_tool_calls"]),
        (&30.into(), &2.into())
    );
    let counted: Vec<&Value> = shown["activity"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["kind"] == "session_ended")
        .map(|entry| &entry["usage"])
        .collect();
    assert_eq!(counted.len(), 2, "{shown}");
    assert_eq!(counted[1]["turns_without_cost"], 2, "{counted:?}");

    let text = sandbox.run(&["task", "show", short(&item)]);
    assert!(
        text.contains(
            "3 sessions · 1 submission · 0 change requests · 1M tokens · $6.12 estimated, 2 turns \
             unreported · 12m in turns · 30 tool calls, 2 failed · 1 session not counted yet"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "submitted without commits\n         \
             9 turns in 9m, 500k tokens, $4.12 estimated (7 of 9 turns)"
        ),
        "the session's own count is under its end: {text}"
    );

    let stats = sandbox.json(&["stats"]);
    assert_eq!(stats["items"][0]["id"], shown["id"], "{stats}");
    assert_eq!(stats["items"][0]["usage"], *usage);
    assert_eq!(
        stats["workforce"]["usage"], *usage,
        "the only item's are all"
    );
    let agents = stats["agents"].as_array().unwrap();
    let agent = |name: &str| {
        agents
            .iter()
            .find(|agent| agent["agent"].as_str().unwrap().ends_with(name))
            .unwrap_or_else(|| panic!("no {name} in {stats}"))
    };
    assert_eq!(agent("coder")["usage"]["counted"], 2);
    assert_eq!(agent("coder")["usage"]["cost"]["USD"], 6_120_000);
    assert_eq!(agent("reviewer")["usage"]["uncounted"], 1);

    assert_eq!(sandbox.json(&["stats", "agents"]), stats["agents"]);
    // Without the item's own time, which goes on while it is open.
    let items = sandbox.json(&["stats", "items"]);
    assert_eq!(items.as_array().unwrap().len(), 1, "{items}");
    for part in ["id", "title", "sessions", "submissions", "usage"] {
        assert_eq!(items[0][part], stats["items"][0][part], "{part}");
    }

    let footnote = "* leaves out 2 turns without cost, 1 session not counted yet, model and tools \
                    time of 2 sessions not counted yet · costs are the harness's estimates";
    let text = sandbox.run(&["stats"]);
    assert!(
        text.contains("used        $6.12* · 1M tokens · 30 tool calls, 2 failed"),
        "{text}"
    );
    assert!(text.contains(footnote), "{text}");
    for (table, row) in [("agents", "@ada/coder"), ("items", "Count the cost")] {
        let text = sandbox.run(&["stats", table]);
        let row = text.lines().find(|line| line.contains(row)).unwrap();
        assert!(row.contains(" $6.12* "), "{text}");
        assert!(text.contains(footnote), "{text}");
        assert!(!text.contains('\u{1b}'), "no color when piped: {text}");
    }
}

#[test]
fn the_median_cost_of_a_done_item_leaves_out_items_whose_cost_is_not_known() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    sandbox.run(&["agent", "add", "coder", "--harness", "opencode"]);
    let whole = sandbox.add(&["--title", "Whole"]);
    let partial = sandbox.add(&["--title", "Partial"]);
    let mut store = Store::open(&sandbox);
    for (item, without_cost) in [(&whole, 0), (&partial, 1)] {
        let session = session_id(&store.here(start_session("coder", item.parse().unwrap())));
        store.here(end_session(session, EndReason::Released));
        store.here(count_usage(session, used(3, without_cost, 3_000_000, 5)));
    }
    drop(store);
    sandbox.run(&["task", "done", short(&whole)]);
    sandbox.run(&["task", "done", short(&partial)]);

    let stats = sandbox.json(&["stats"]);
    let workforce = &stats["workforce"];
    assert_eq!(
        workforce["median_done_cost"]["USD"], 3_000_000,
        "{workforce}"
    );
    assert_eq!(workforce["done_cost_unknown"], 1, "{workforce}");
    let text = sandbox.run(&["stats"]);
    assert!(
        text.contains("$3.00 an item · 1 done item of unknown cost"),
        "{text}"
    );
}
