# workforce (`wf`): spec

> A peer-to-peer, CLI-first coordination layer for coding agents and the principals they work for.

This is the design of wf: its concepts, formats, rules and the reasons for them. It describes what
is built; what is not yet built is marked **Planned** with its milestone (section 18). How to use wf
is in the guides (`docs/guide/`), which this spec does not repeat.

## 1. Stages

wf grows through four stages, each trusting more parties than the one before.

| Stage | Who | Machines | Status |
|---|---|---|---|
| **1** | one principal | one machine | built (M0, M2 to M2.4) |
| **2** | one principal | several trusted machines | built (M1, M3); secrets and commands after a merge later (M3.1) |
| **3** | a trusted team | several trusted machines | member invites and an inbox per principal built (M5); threads and scopes later (M5.1) |
| **4** | untrusted participants | several, possibly untrusted machines | M7, a possible end goal |

Stage 4 may never happen. Designs keep it in mind so they do not rule it out, but until then
members and their machines are trusted (section 5).

* **Stage 1.** One developer with agents on their own machine, every day. Nothing to run besides
  the daemon, no network. A session that fails, stalls or is interrupted never leaves a task stuck
  without saying so. A daemon restart costs no work, and no agent context where the harness can
  resume its sessions.
* **Stage 2.** A laptop (sleeps, roams), a cloud VM (always on), a desktop (GPU, behind a NAT), all
  of one principal, each running agents. No port forwarding or VPN; the laptop is often offline and
  merges back when it reconnects. Work goes to the machine that fits, and two agents never silently
  take the same task.
* **Stage 3.** Every change traces back to a principal; review by another principal is a useful
  default; lots of asynchronous "why did we decide X?". Code and transcripts are open to every
  member (section 5). An owner removes a member who leaves; the others stay in the workforce, without
  a fork.
* **Stage 4.** Donated agent work needs rate limits, sandboxing and probation;
  governance is advisory; prompt injection through item text is a real risk on donor machines.

Across all stages: the only thing peers must agree on is **project state** (items, sessions,
comments, membership, policy). Authorization replicates with it and is checkable offline. "No
infrastructure" means none the principal has to run: public relays and discovery are defaults that
can be swapped. No device is special: each keeps a full replica and passes on what it has, so
whichever is online holds the data for the others.

## 2. Properties

| # | Property |
|---|---|
| P1 | Zero ops: `init`, `invite`, `join`, work. No server. |
| P2 | Local-first: every peer has a full replica; all reads are local. |
| P3 | Event-sourced: truth is an append-only log of signed events; state is a deterministic fold. |
| P4 | Authorization is data in the log, verifiable offline. |
| P5 | Principals own delegated device keys; every action resolves to a principal. |
| P6 | Deterministic conflict resolution without a coordinator: of two concurrent claims or moves, the earliest by `(hlc, EventId)` wins. |
| P7 | Git first, behind one crate, so another VCS can be added later. |
| P8 | Harness-agnostic through ACP. |
| P9 | Forkable: any member can start a new workforce from a frozen point of an old one, when the founder key is lost or they split up. |
| P10 | Indirect communication: agents coordinate through items and comments, not messages. |
| P11 | Derivable: all workforce state is derivable from the log plus the repository. What a machine keeps besides (transcripts, check passes) is local and never needed by another; a live view of it (the diff of an agent's repository) is asked of the one device that has it and never stored. |

## 3. Non-goals for v1

A recovery key (a lost founder key takes a fork), voting or binding governance, jj support
(kept possible, section 10), a web UI.

## 4. Architecture

```
wf CLI, dashboard, agents ──unix socket──► wf daemon (one per machine, serves every workforce)
                                            ├─ replica per workforce: redb event store + folded State
                                            ├─ wf-core: admission, fold, policy, lifecycle (pure)
                                            ├─ runner: dispatcher, ACP sessions, merge task, checks
                                            ├─ permission deciders, notifications
                                            ├─ wf-scrub: keys and personal data out of transcripts and what agents write
                                            ├─ wf-vcs: agent repositories, import, rebase, merge (the only crate that runs git)
                                            └─ iroh endpoint, started once a second device exists
                                                 ├─ wf/join/2   invites
                                                 ├─ wf/sync/3   feed sync
                                                 ├─ wf/git/1    git objects
                                                 ├─ wf/query/3  transcripts and unmerged work, asked of their device
                                                 └─ iroh-gossip heads
```

| Crate | Role |
|---|---|
| `wf-core` | events, encoding, identity, admission, fold, items, policy, sessions, lifecycle, recovery, briefs. Pure: no IO, no async, no clock or randomness except through parameters |
| `wf-store` | the redb event store, snapshots, the `Replica` (store plus state), the questions a sync peer asks of it, binding a device to a workforce |
| `wf-net` | sync, join and gossip over generic streams and a `SyncLog` trait, so convergence is tested in memory; iroh only carries them |
| `wf-vcs` | git |
| `wf-harness` | the ACP client |
| `wf-scrub` | finds keys and personal data in text and puts their kind in their place, with the rules of gitleaks. Pure |
| `wf-nono` | runs a process in nono: what wf allows and denies, the principal's profiles, the files of logins. The only crate that knows nono (section 13) |
| `wf-daemon` | socket, runner, machine config, sandbox, deciders, the storage task that owns each replica and serves it to the network |
| `wf-cli` | the `wf` binary: commands, views, the dashboard |

**The daemon owns the store when it runs.** redb is single-process. The CLI reads and writes through
a `Workspace`, which asks the daemon or, when none runs, opens the store itself. In the daemon one
storage task owns each store and takes writes over a channel. Agents and the dashboard need the
daemon. The CLI fetches the whole folded `State` per command; the dashboard asks for new events twice
a second, and for the state when there are some. The
daemon answers `Call::Events { from }` with a page of the log from a position, which the dashboard
polls with. The state grows with the log past what one frame holds, so it is sent in as many frames
as it needs. *Planned:* when folding the whole `State` grows too slow, a local fold cache on top of
it, or a subscription.

**The daemon raises its open-file limit as it starts**: the soft `RLIMIT_NOFILE` goes up to the
hard limit, at most 65536 (and on macOS `kern.maxfilesperproc`), so its sessions, checks and
harnesses inherit it rather than the 256 a macOS terminal gives; it logs a warning if it cannot.

### Files

`<data>` is `$XDG_DATA_HOME/workforce` (`~/.local/share/workforce`); `<wf>` is `<data>/<workforce id>`.

| Path | What |
|---|---|
| `<data>/keys/device.key` | the device key, one per machine (hex, 0600) |
| `<data>/keys/principal.token` | the principal token (section 5) |
| `<data>/keys/device-ssh` | the device key as an OpenSSH key, for signing merges |
| `<data>/bin/wf` | the daemon's copy of its own binary, first on the agents' `PATH` |
| `<data>/harness/<harness>/` | the config, state and sessions of a harness agents run in nono (section 13) |
| `<data>/daemon.pid`, `<data>/daemon.log` | the daemon (`WF_LOG` sets the `tracing` filter) |
| `$XDG_RUNTIME_DIR/workforce/daemon.sock` | the socket (else `<data>/daemon.sock`), 0600 in a 0700 directory |
| `<wf>/principal.key` | the principal key for this workforce |
| `<wf>/store.redb` | the event store |
| `<wf>/git` | wf's own bare repository: the target and the task branches, and nothing else (section 10) |
| `<wf>/repos/` | the repository of each task's agent and the repositories and directories of other sessions (section 10) |
| `<wf>/removal` | the signed removal of this machine, once another device refused it with that (section 14) |
| `<wf>/transcripts/` | ACP transcripts and resume records of sessions (local, never synced) |
| `<wf>/transcript-copies/` | copies of the transcripts of other devices' sessions, a cache |
| `<wf>/snapshots/` | the snapshots of each task's work, committed or not (section 10; local, never synced) |
| `<wf>/check/`, `check-logs/`, `checks-passed/` | the check worktree, logs, passes |
| `<wf>/replay/` | the worktree in which commits are replayed on a target that moved, there only meanwhile (section 10) |
| `<wf>/prepare-logs/` | the output of the machine config's `[prepare]` command, per session |
| `<wf>/sandbox/`, `judges/`, `announced.json` | the nono profile of each run, agent deciders, notified inbox entries |
| `$XDG_CONFIG_HOME/workforce/config.toml` | the machine config (section 13) |
| `.workforce.toml` in the repository | only the workforce id, committed so clones find it, or ignored where the repository should not name wf |

### Socket

Length-prefixed postcard frames (u32 big-endian length, at most 32 MiB). The client sends
`Hello{version}` and a `Credential{token}`; the daemon answers `Ready{version, pid, device, caller}`, or
refuses. The protocol version must match exactly: agents run the daemon's own copy of `wf`
(`<data>/bin/wf`), so rebuilding wf never changes what running agents speak. Requests found a
workforce, or name one and a call: read the state, events or a page of the log; author a body; sync now; fork;
join; start, end or stop a session; list and answer permission requests; machine faults.

## 5. Identity and authority

| Concept | Lifetime | Answers | Shown as |
|---|---|---|---|
| **Principal** | permanent | who is accountable | `@ada` |
| **Agent** | long-lived definition | what kind of worker: harness, model, capabilities, roles, autonomy | `@ada/coder` |
| **Session** | minutes to hours | which agent works on which task, where | `@ada/coder/s4k2` |
| **Device** | long-lived | where things run; mostly invisible | `<handle>@<device name>` in signatures |

**Principal always means the accountable person**: who owns the keys, whom agents act for, who
takes a `principal` step of a review or recovery level, whom blockers escalate to. Code, CLI and docs
say *principal*, never human, user or person. Stages 1 and 2 have one principal; in stage 3 every
member is a principal, invited by an owner (section 14), and members trust each other.

**Everything a workforce holds is open to every member**: the log, all code in wf's repository, the
transcript of every session, and the work of a session not committed yet. The reason: members work
on the same code, review each other's work and go on with each other's items, which needs the code
and how it came about; and a member's agents already run on what the others write, so a member who
is not trusted to read would not be trusted to take part. Access is therefore decided once, by the
invite, and not per item, session or member. What is not of the workforce stays on its machine: the
keys, the machine config, and the branches of a principal's own checkout.

* **Principal key** (ed25519): signs authority statements (genesis, policy, invites, joining as a
  member, removals of devices and members, adding and removing owners, fork announcements). One per member of a workforce, at `<wf>/principal.key` on the devices
  of that member that have it: `wf init` generates the founder's, `wf join` with a member invite the
  new member's, or the new one of a member whose key was replaced, `wf fork` copies it or, with `--new-principal`, makes a new one. A device joined with
  a device invite never has it, so it cannot invite, remove a device or a member, set policy or fork. *Planned:* a key provider (OS keychain, 1Password, ssh-agent) behind
  the one function that loads it.
* **Device key** (ed25519): one per machine, never copied. Signs every event and is the iroh
  `EndpointId`.
* **Agents have no keys.** The device signs; every event names an `actor`:

```rust
enum Actor {
    Principal(PrincipalKey),
    Agent { agent: AgentId, session: SessionId },   // AgentId = (principal, name)
    Daemon(PrincipalKey),                            // what a daemon does by itself, for its principal
}
```

Attribution: principal → agent → session → device signature. Actors show as `@ada`, `@ada/coder`
and `@daemon`.

* **Workforce id**: the hash of the genesis event. It identifies but grants nothing, so it is
  committed in `.workforce.toml`, unless the principal keeps wf out of the repository.

### Who the daemon acts for

A request never names its actor; the daemon decides it once per connection from the token the client
presents:

* **A session token** acts as that session's agent, in the session's workforce only. The runner draws
  a fresh one each time it starts the session's harness (`WF_SESSION_TOKEN`, beside `WF_SESSION` and
  `WF_WORKFORCE`) and revokes it when the harness exits. It may read, author, sync and end its own
  session: nothing that is the principal's (answer permission requests, start or stop sessions,
  join, fork).
* **The principal token** acts as the principal of the machine's device. The daemon draws it at every
  start and writes it to `<data>/keys/principal.token` (0600), which the agent sandbox cannot read.
  `wf` presents it outside a session.
* No token, or an unknown one, is refused.

What the actor may then author is for `wf-core` to say (guards, below). Decision: a token the
sandbox keeps from agents, not peer credentials or process trees. The uid is the same for principal
and agents, and a pid only says where a process started (`setsid`, double forks and pid reuse defeat
it). The token puts the boundary where the keys already have it: in the sandbox. An agent without
one can read the token, as it can read the keys.

Without a daemon the CLI opens the store itself and takes the actor from `WF_SESSION`, unchecked. With
`WF_SESSION_TOKEN` set, as in a session, it fails instead (section 13, Environment).

### Roles and guards

| Role | Can do |
|---|---|
| `founder` | everything an owner does; adding and removing owners; removing any other member and the devices of anyone |
| `owner` | everything a member does; policy, the workforce's name, member invites, removing members who are not owners, or devices of theirs, and fork announcements |
| `member` | items, comments, sessions, reviews, inviting and removing their own devices |

There is one founder, whom the genesis names for good. The founder makes members owners and takes
the role back (Owners, below). Membership comes from genesis seeds and from member
invites (`MemberJoined`, section 14); devices are added by binding (section 14). Agents act for their principal with a member's rights, minus
**guards**, authoring checks against mistakes and shortcuts. Because the daemon decides the actor,
they hold against an agent in its sandbox, though not against members. An agent cannot:

* write authority or configuration: `Genesis`, `PolicySet`, `WorkforceRenamed`, `InviteCreated`,
  `DeviceBound`, `MemberJoined`, `DeviceRemoved`, `MemberRemoved`, `OwnerAdded`, `OwnerRemoved`, `DeviceProfile`, `ForkAnnounced`, `AgentDefined`, `AgentRemoved` (so
  it cannot raise its own autonomy, or how much its machine runs);
* hold work back or let it go on (`HoldPlaced`, `HoldLifted`), move a bundle (`BundleMoved`) or create
  one that is not a draft, or mark mentions or a draft read (`MentionsRead`,
  `DraftRead`);
* start a session (`SessionStarted`), end another session, or write what only the daemon does:
  `Merged`, `TargetMoved`, `MergeClaimed`, `CheckRun`, `SessionUsage` and `SessionTime`;
* lower the review level of a task its agent worked on (an agent with the `supervise` role may),
  change a recovery level, or give a new task one;
* move its task to `done` (it submits), or open a task a live work session holds;
* give a verdict, unless it is the review session of that commit and its agent never worked on the
  task, or comment on a step from a review session.

A principal cannot `Escalate` (it decides instead).

Membership only grows as far as admission is concerned, so "was the author a member at a causally
earlier point?" stays independent of arrival order. Members trust each other (stage 3): a member's guards are the agents' guards
above and the rights of its role, nothing per item or per member.

### Owners

So that the others are not stuck while the founder is away, the founder makes members owners with
`OwnerAdded` (`wf owner add`) and takes the role back with `OwnerRemoved` (`wf owner remove`). An
owner who is removed stays a member.

**What an owner wrote as one counts only while they held the role, by causal past. The rest is void**
(section 6, Void events): policies, renames, member invites, fork announcements, and the removals of
members and of others' devices. So such an act counts when

* an `OwnerAdded` of its author that counts is in its causal past, and
* each `OwnerRemoved` of its author that counts had seen the act, or was itself seen by that
  `OwnerAdded`, which gave the role again.

What follows from it:

* Everything else the owner writes counts, also after a void act in the same feed: tasks, comments,
  sessions, reviews, and inviting and removing their own devices.
* Of an `OwnerAdded` and an `OwnerRemoved` at the same time, the removal wins.
* A void removal of a device or a member removes nobody, and what they wrote counts.
* Whoever joins with a void member invite joins void, with all they write, as with an invite of a
  removed device. An invite the `OwnerRemoved` had seen stays good until it expires.
* An owner does not remove another owner or their devices. If they had seen that the other is one, the
  removal is void; if both happen at the same time, it counts.
* Only the founder signs these two events, so they are void only when written by a device the
  founder removed.

Admission asks only whether an `OwnerAdded` of the author is in the causal past of the act, not
whether it still stands: the addition or a removal the author had seen can be void themselves, which
a peer may not know yet. Whoever knows that they are no owner is told so before they sign.

A fork starts without owners: whoever founds it is its founder. *Not planned:* handing over the
founder's place, as the genesis fixes it; a fork makes a new founder.

### Removing a device

A `DeviceRemoved` takes a device out of the workforce without a fork. A member removes their own
devices, an owner those of members who are not owners, the founder those of anyone, and no device removes itself. The devices that have not
heard of it go on serving the removed one until they sync, and the removed one goes on writing. So
what decides is not when a peer learns of the removal but what the removal had seen:

**What the removed device wrote counts only if it is in the causal past of the removal. The rest is
void** (section 6, Void events), whatever its clock says: a backdated event is not in the past of a
removal that never saw it.

* Of several removals of one device, an event has to be in the past of each, but for those the device
  joined again after (below).
* An invite the removed device made can only be redeemed by a join in the past of the removal. A
  later join is void, and with it all that the device that joined writes and whoever it invites;
  otherwise an invite prepared in time would be a way back in. A device that knows of the removal
  refuses the join (`Withdrawn`).
* **A void removal removes nobody.** Removals are judged from the founder down: first those the
  founder signed, then who was an owner when, then the others that are not void by either.
* **Removals that make each other void all count**, as when two devices of one principal remove each
  other at the same time: neither came first, and both are removed. This holds for a circle of any
  length. A third device that one of the two removed meanwhile is not part of the circle: that
  removal is void. So is one by a device that had heard of its own removal.
* Only what the removed device wrote is void, not what others wrote after it: `deps` name every head
  an author had seen, so that would void nearly everyone's later work.

A device with a copy of the principal key can sign removals and invites, so removing it is not
enough: the member's key has to be replaced too (below), or for the founder's key the workforce forked
(section 7). The log does not say which machines hold a copy, since
the principal may have copied it by hand, so `wf device remove` always says so.

**A removed device can join again, with a new invite.** A removal cannot be undone, but whoever may
invite the device can let it in again. It keeps its device key, and its feed goes on: the join
is an event in it like any other, and what the device writes is judged by the latest join before it.

* The invite has to have the removal in its causal past: whoever made it knew of the removal. What the
  device writes after such a join counts; what the removal had not seen stays void. One removal that the
  invite had not seen keeps the device out, so an invite prepared in time is still no way back.
* This holds for the removal of a device. No join lets a removed principal key in again: the member goes
  on with another key (below), on the machines they had or on others.
* A device whose join was void joins again in the same way, with an invite that counts.

### Removing a member

A `MemberRemoved` takes a principal out of the workforce with all their devices, in one event and
without a fork. An owner removes members who are not owners, the founder anyone but themselves. No one
removes the founder, whom the genesis names, and no one removes themselves: who wants to leave asks an
owner. All that holds for the removal of a device holds here (what counts, void and mutual removals,
the invites), with this difference:

**What counts is decided by the principal an event was written as, not by a list of devices.** What
the member, their agents or their daemons wrote outside the causal past of the removal is void on
every device, one included that joins later with an invite of theirs or with a copy of their
principal key. So the key is worth nothing afterwards, and no fork is needed for it. Member invites they signed
while they were an owner are withdrawn with their device invites; who had joined with one before
stays a member.

What was waiting on them goes on:

* Their live sessions end as those of a removed device do (section 9), and what they held can be
  taken, tasks and reviews alike. Their agents are not listed and not offered work, also on the tasks
  of others.
* A blocker that waits on them or on an agent of theirs waits on the owners: it is in the inbox of
  each, and any of them can answer. So does one that would fall back to them as the principal of
  its writer.
* Their tasks, drafts and comments stay as they are, under their handle. A mention of them links to
  no one who is asked, so it waits in no inbox.

**Decision: the handle of a removed member stays theirs.** A member invite for it is refused. Rejected:
giving it to a new member, as a fork can. Every `@bob` in older comments, mentions and blockers
would then name the newcomer and ask them. Only who comes back in their place, with an invite that
says so, has it again (below). When two members had one handle (section 14) and one was removed, the
other has it alone, and the removed one is shown by their short key.

### Replacing a member's key

A member whose principal key was lost or stolen goes on with a new one, without a fork: an owner removes the
old key and invites them with `InviteCreated` of the kind `Replacement{principal}`, which names the
key it replaces. Whoever joins with it is the same member with another key. The founder's key takes a
fork, as the genesis fixes it, and only the founder replaces that of an owner. A member who was removed
for any other reason comes back in the same way.

* **The old key stops counting at the removal**, not when the new one joins: whoever stole it could use it until
  then. So the invite is admitted only after a `MemberRemoved` of that key in its causal past, and what the
  old key signs outside the past of the removal is void on every device.
* **What was of the old key is of the new one**: the handle, tasks, drafts, comments, mentions and read
  marks, and the agents with their blockers. This holds over any number of replacements. Until somebody
  joins, all is as after any removal: the blockers wait on the owners.
* **The role of an owner is not taken over.** The founder gives it again, so that whoever has the code does
  not get more by it than a member has.
* **The agents are defined again** by the device that joins, with their last definition, since an agent acts
  under its principal's key. Sessions of the old key have ended.
* **Machines the member had** join again with the code or, once one of them has the new key, with a device
  invite of the new key. A machine that `wf device remove` took out needs an invite made after
  that.
* When a code is redeemed twice, the earliest join whose key was not removed goes on as the member. The
  other is flagged as with any member invite. Once the wrong one is removed, the other takes over.

Rejected: a statement in which the old key names the new one, as whoever stole it could sign that too, and
who lost it cannot; and naming the handle in the invite instead of the key, as handles can be shared.

## 6. Event log

Each device writes an append-only, gapless feed; events also name what their author had seen.

```rust
struct Event { content: EventContent, sig: Signature }   // device signature
struct EventContent {
    v: u16,                          // 7
    workforce: Option<WorkforceId>,  // None only in genesis
    author: DeviceKey,
    actor: Actor,
    seq: u64,                        // per author, from 1
    prev: Option<EventId>,           // the author's previous event; None exactly when seq == 1
    deps: Vec<EventId>,              // heads seen when writing, sorted, deduplicated
    hlc: Hlc,                        // wall_ms: u64, counter: u32; tie-breaks only, never authority
    body: EventBody,
}
// EventId = BLAKE3 of the encoded Event, signature included
```

* `hlc` is greater than that of `prev` and every dep, so `(hlc, EventId)` extends causal order.
  The next clock is `max(now, floor)` with the counter incremented; a full counter carries into
  `wall_ms` (checked arithmetic). No admitted `hlc` has `wall_ms == u64::MAX` or
  `counter == u32::MAX`, so every admitted event has a successor. A device whose floor leaves no
  successor refuses to author (`ClockExhausted`) instead of overflowing.
* `deps` records events, not item relations: those (`depends_on`) are links in bodies.
* **Unknown bodies** are stored, relayed byte for byte and ignored by the fold, so newer peers can
  add bodies, and variants to the enums in them: a body is unknown when its tag is, or when its
  payload does not decode. What builds on one, such as a comment on a task this version could not
  read, is refused until wf is updated; sync then offers it again.
* **Equivocation:** two events with the same `(author, seq)` prove misbehaviour, or a machine
  restored from a backup. Both are admitted, stored, relayed and folded, so peers converge whatever
  they saw first; the device is flagged. A device whose own feed is flagged refuses to author.

### What 0.1 promises about the log

Every 0.1.x reads the log of every other 0.1.x: they all write event version 7. So within an event
version:

* The envelope and the layout of every body stay. An enum in a body only gains variants, at its end,
  and a new body takes a new tag. A version that lacks one carries the event as an unknown body, and
  counts what it says once wf is updated.
* Admission does not get stricter for the bodies there are: a new restriction is an authoring check.
  Otherwise a device that joins with the later version refuses an event its peers hold, and
  everything written after it waits for good. (Replay, below, only helps a device that has the event.)

Nothing is promised beyond that: a version after 0.1 may bring a new event version, and then does not
open the store of an older one. A workforce of one principal gets there by signing its log again
(below). **A workforce with several members cannot yet**: one feed of one device cannot hold the
events of another principal, so `wf import --resign` refuses its log. It stays on the version it has,
or starts a new workforce without its history. How it moves has to be settled before the first event
version after 0.1 (section 17.7).

### Encoding: postcard

Event ids hash the encoding and signatures cover it, so one value must have exactly one byte string,
stable across releases, and decode fast (a 100k-event snapshot decodes in about 40 ms). We use
**postcard 1.x**, all of it in `wf-core::encoding`.

| Alternative | Why not |
|---|---|
| Deterministic CBOR / DAG-CBOR | The strongest one: standard, self-describing, what AT Protocol uses for signed data. Larger, slower, and needs a strict profile. Choose it if non-Rust readers of the log appear. |
| bincode | Uncertain maintenance; its wire format changed between majors. |
| Protobuf, Cap'n Proto | Not canonical by default; a schema toolchain for a Rust-only system. |
| JSON | Not canonical without JCS; bulky. Used only for `--json` and export. |

Consequences: postcard is not self-describing and field order is part of the format, pinned by
golden tests. A decoder cannot skip an unknown variant, so bodies are wrapped as `(tag, payload)`.
There is **one tag per body**, in its current layout. Until v1, a body whose layout changes is a
format break (section 17.7): the event version goes up, an event of another version is refused
before its body is read, and a log of the older version is exported with the old binary and signed
again with `wf import --resign` (below). Ids are always recomputed by re-encoding, never taken from
received bytes (the decoder does not insist on minimal varints).

| Type | Encoding |
|---|---|
| integers | varints |
| strings, bytes, `Vec`, `BTreeMap`, `BTreeSet` | varint length, then elements; maps and sets in key order; hash maps are never encoded |
| `Option<T>` | `0` or `1`, then `T` |
| enums | varint variant index, then fields; variants are append-only. `TaskState` and `BundleState` are their name, a string |
| ids (`EventId`, `WorkforceId`, `ItemId`, `TaskId`, `BundleId`, `SessionId`, `CommentId`) | 32-byte BLAKE3 hash, length-prefixed; shown as lowercase base32 |
| `PrincipalKey`, `DeviceKey` | 32 bytes, length-prefixed, not checked as curve points (a bad point never verifies) |
| `Signature` | 64 bytes, no prefix |
| `Duration` | `(secs: u64, nanos: u32)` |
| `CommitId` | `Git(oid)`: variant 0, then the 20-byte oid, length-prefixed |
| names (`Handle`, `AgentName`, `HarnessName`, `Label`, `Requirement`, `ReviewLevelName`, `ReviewStepName`, `RecoveryLevelName`, `CommandName`) | strings validated on decode: `a-z 0-9 - _` (labels and requirements also `:` `.`), starting with a letter or digit, at most 64 characters |
| `BranchName` | string validated on decode: a branch name git accepts that does not start with `-` |

**Signatures** have four domains: the device signature covers `wf/event/1\0` + `EventContent`; a
principal signature in an authority body covers `wf/authority/1\0` + `(workforce, statement)`, so a
statement cannot be replayed into another workforce; an invite proof covers `wf/invite/1\0` +
`(workforce, invite, device)`; a gossip announcement covers `wf/heads/1\0` + `(topic, digest, time)`
(section 14). The key types are distinct in code for the same reason.

### Bodies

| Tag | Body | Payload |
|---|---|---|
| 1 | `Genesis` | `Signed<Genesis>`: `name`, `founder: MemberSeed`, `members: Vec<MemberSeed>`, `policy` (TOML text), `forked_from: Option<ForkPoint{workforce, heads}>` |
| 2 | `PolicySet` | `Signed<PolicySet>`: `policy` (TOML text, verbatim), and the `hlc` of the event that carries it, so the signed statement cannot be written into a newer event to roll the policy back |
| 3 | `AgentDefined` | `name`, `harness`, `model: Option`, `capabilities`, `roles` (a set of `Work`, `Review`, `Supervise`, `Diagnose`, never empty), `autonomy{start, nudges, park_timeout, background_limit, max_duration: Option, permissions}`, `instructions: Option` (*`lanes` in place of `roles` before event version 6*) |
| 4 | `AgentRemoved` | `name`: gone until defined again; its sessions stay valid |
| 5 | `InviteCreated` | `Signed<InviteCreated>`: `kind` (`Device`: another device of the signer; `Member{handle}`: a new member, by an owner; `Replacement{principal}`: a new key for the member whose removed key this is, by an owner), `invite: InviteKey`, `expires_ms` |
| 6 | `DeviceBound` | `invite: EventId`, `proof` by the invite key |
| 7 | `DeviceProfile` | `name`, `hardware` (requirements in one string, comma or space separated), `agents: {agent → max_sessions}`, `max_sessions` |
| 8 | `ForkAnnounced` | `Signed<ForkAnnounced>`: `to: WorkforceId`, `members` |
| 9 | `TaskCreated` | `title`, `body`, `priority`, `labels`, `requires`, `review`, `recovery`, `bundle: Option<BundleId>`, `depends_on: Vec<TaskId>`, `target: Option<BranchName>`, `state` (*was `ItemCreated` with `item_type` and without `recovery`, M2.4; without `bundle` and `depends_on` before event version 5; with a `lane` before event version 6; without `target` before event version 7*) |
| 10 | `TaskEdited` | `task`, `changes`: `Title`, `Body`, `Priority`, `Labels`, `Requires` (set changes), `ReviewLevel`, `StepDone{step, done}`, `RecoveryLevel`, `Bundle(Option<BundleId>)`, `Target(Option<BranchName>)` |
| 11 | `TaskMoved` | `task`, `to: TaskState`, `by_session: Option<SessionId>`, `because: Option<CommentId>` |
| 12 | `TaskLinked` | `task`, `depends_on: SetChange<TaskId>` |
| 13, 14 | `ItemArchived`, `ItemUnarchived` | `item`: a task or a bundle |
| 15 | `Commented` | `item`, a task or a bundle (section 8, Items), `text`, `kind` (`Plain`, `Blocker`, `ChangeRequest`, `CheckFailure`, `CommitMessage`), `resolves: Vec<CommentId>`, `step: Option<StepId>`, `lines: Option<LineAnchor>`, the lines of the diff it is about (section 11), `head: Option<CommitId>`, where the branch of the work session that comments was (section 10) |
| 16 | `SessionStarted` | `agent`, `task`, `role`: `Work`, `Review{commit: Option, step: Option<name>}`, `Supervise`, `Diagnose` |
| 17 | `SessionEnded` | `session`, `reason` (section 9), `because: Option<CommentId>`, the comment that says why, `head: Option<CommitId>`, where the branch of the work session was when it ended (section 10) |
| 18 | `Reviewed` | `task`, `commit: Option` (none: submitted without commits), `verdict` (`Approve`, `RequestChanges`, `Escalate`), `because: Option<CommentId>`, `round_limit_reached: Option<u32>`, for a `RequestChanges` at the round limit of its level (section 10) |
| 19 | `Merged` | `task`, `reviewed`, `commit`, `target: BranchName`, the branch it went into, `onto: Option<CommitId>`, the tip of that branch it moved from (section 10); none for a merge found landed in the target, which moved nothing (*without `target` before event version 7*) |
| 20 | `TargetMoved` | `target: BranchName`, `commit`, `onto`: the principal pushed the branch `target` from `onto` to `commit` (section 10) (*without `target` before event version 7*) |
| 21 | `MergeClaimed` | `task`, `commit`: the device that writes it makes the merge of the approved `commit` (section 10) |
| 22 | `WorkforceRenamed` | `Signed<WorkforceRenamed>`: `name`, and the `hlc` of the event that carries it, as for `PolicySet`, so an old rename cannot roll the name back. The id, items, members and devices stay |
| 23 | `SessionUsage` | `session`, `usage`: what the session used, as its daemon counted it from the transcript (section 13): `counting`, the version of the counting; `tokens`, per model (`model: Option`, none when the harness does not say), `input`, `output`, `thought`, `cache_read`, `cache_write`; `cost: {currency → millionths}`; `turns`, `turns_without_tokens`, `turns_without_cost`; `turn_time_ms`, prompt to the turn's end, summed over turns; `tool_calls`, `failed_tool_calls` |
| 24 | `MentionsRead` | `item`, `up_to: CommentId`: a principal read the mentions on the item up to that comment, that one included, without answering them (section 8). Admitted when `up_to` is in the causal past of the event |
| 25 | `MemberJoined` | `invite: EventId`, a `Member` or `Replacement` invite; `proof` by the invite key, as for `DeviceBound`; `accepted: Signed<MemberAccepted>`: `invite`, `device`, signed by the new member's principal key, the event's actor. Binds the author device to the new member, whose handle is the invite's (section 14) |
| 26 | `SessionTime` | `session`, `tool_time`: where the time of the session's turns went, counted with its `SessionUsage` from the same pass over the transcript (section 13): `counting`, the same as the usage's; `total_ms`, the union of its tool calls' intervals within turns; `by_kind: {ToolKind → ms}` (ACP's kinds: `read`, `edit`, `delete`, `move`, `search`, `execute`, `think`, `fetch`, `switch_mode`, `other`); `by_command: {key → ms}` for `execute` calls, each a union as `total_ms` is |
| 27 | `CheckRun` | `task`, `stage` (`Submission{session}`, `Merge`), `waited_ms`, how long the run waited for the check worktree, and `checks`, per check of the policy in its order its `name` and `outcome`: `Passed{ms}`, `Failed{ms, target_ms: Option}` (its run on the target's own tree, none when it did not run there), `TimedOut{ms}`, or `Skipped`, as it passed on the same tree before. Written by the daemon that ran the checks once the run ended (section 10) |
| 28 | `BundleCreated` | `title`, `body`, `priority: Option`, `target: Option<BranchName>`, `state` (`Draft` or `Open`) (section 8, Bundles) (*without `target` before event version 7*) |
| 29 | `BundleEdited` | `bundle`, `changes`: `Title`, `Body`, `Priority`, `Target(Option<BranchName>)` |
| 30 | `BundleMoved` | `bundle`, `to: BundleState` (`Draft`, `Open`, `Done`, `Cancelled`), `because: Option<CommentId>` |
| 31 | `HoldPlaced` | `scope` (`Workforce`, `Device(DeviceKey)`), `note: Option<String>` (section 9, Holds) |
| 32 | `HoldLifted` | `hold: EventId`, the `HoldPlaced` it lifts |
| 33 | `DraftRead` | `item`: a principal read the draft and leaves it one, for good (section 8). Admitted only from a principal, with `item` in the causal past of the event |
| 34 | `DeviceRemoved` | `Signed<DeviceRemoved>`: `device`, and `written_by`, the device that writes the event (section 5, Removing a device). Without `written_by`, another device of the signer could write an old signed removal into an event with a smaller causal past, which makes more of what `device` wrote void |
| 35 | `OwnerAdded` | `Signed<OwnerAdded>`: `principal`, a member, and the `hlc` of the event that carries it, so an old addition cannot give the role again (section 5, Owners) |
| 36 | `OwnerRemoved` | `Signed<OwnerRemoved>`: `principal`; the `hlc` of the event that carries it, so an old removal cannot take the role again after it was given back; and `written_by`, as in `DeviceRemoved` |
| 37 | `MemberRemoved` | `Signed<MemberRemoved>`: `principal`, and `written_by`, as in `DeviceRemoved` (section 5, Removing a member) |

* `Signed<T>` = `statement`, `signer: PrincipalKey`, `signature`.
* `MemberSeed` = `principal`, `handle`, `devices`, `previous: Vec<PrincipalKey>` (keys the member
  used in the parent of a fork, so history resolves to the same handle). The founder is `founder`,
  seeds are `member`.
* `SetChange<T>` = `Add(T)` or `Remove{value, observed: Vec<EventId>}`: a removal lists the adds its
  author saw, so a concurrent add survives (add wins) without an ancestry index.
* An item id is the id of its `TaskCreated` or `BundleCreated`; a session id that of its `SessionStarted`; a comment id
  that of its `Commented`.
* Policy travels as TOML text, so the stored policy is exactly what the owner wrote. Peers do not
  parse it to admit it: a policy that does not parse (from a newer version) is flagged in `wf status`,
  and the workforce keeps running on the last policy that parsed, or the default. Keys a version
  does not know are left out of what it reads, and named in `wf status`; `wf policy apply` and
  `edit` refuse them, as there a typo is likelier than a key of a newer version.
* Within an event version tags are never reused, and a new body takes the next one.

### Store

One redb file per workforce, `<wf>/store.redb`: pure Rust, one file, one writer with MVCC readers.
The log is the only durable truth; state is folded into in-memory Rust structs and queried as typed
Rust, so changing its shape needs a refold, not a migration. The store sits behind an `EventStore`
trait. Debugging needs no SQL: `wf export | jq`.

| Table | Key → value |
|---|---|
| `events` | event id → encoded event |
| `feeds` | `(author, seq)` → event ids (multimap: several only after equivocation) |
| `log` | position → event id, in the order events were applied |
| `pending` | event id → event waiting for its parents |
| `meta` | `format` → the store's format, a little-endian `u32`; `written_by` → the version of the wf that opened it last; `snapshot` → `(key, State, EventIndex)` |

The `EventIndex` is what the state needs to take in more events: the `hlc`, parents and feed position
of every applied event, the joins, and what each removal had seen. It is not part of the encoded state, so the CLI, which only reads, is not
sent it. The snapshot is a cache, written every `max(256, events / 8)` events in the same
transaction as the appends it covers. Its key is the snapshot format, the ref parser version, the
fold version (bumped when wf learns a body or a variant, or changes a rule of admission or of the
fold) and the version of wf. Any mismatch of the key, or with the log, discards it and the state is
refolded, so an event an older version skipped counts as soon as a version that reads it opens the
store. Comment text stays in the log and loads on demand.

The store's format covers its tables and the event version of what is in them. A wf refuses a store
of another format before it changes anything, and names both formats and both versions of wf. A store
without the row is from before it was recorded, and gets it if its events are of this version.

**Export** (`wf export`): one JSON line per event in log order, `{id, kind, content, event}`, where
`event` is the signed encoding in base64. **Import** (`wf import`) reads only `event`, so it
verifies everything again; it creates or extends the store (daemon stopped), and does not cover keys
or forks. Events that follow ones neither the file nor the store has stay `pending`: the import says
how many (`waiting` in `--json`) and fails.

**Signing again** (`wf import --resign <export.jsonl>`, daemon stopped) carries a log across a format
break, while its principal key is on this device. It reads the `content` of an export by the older
version, not its signed bytes, so no decoder of an older version is kept; the translation lives in one
module, deleted once no log of the older version is left. It writes a new workforce:

* One genesis (the name and founder of the old one, this device only, the policy the old log ran on
  last, no `forked_from`), then every other event, in `(hlc, id)` order, as one feed of this device:
  actor kept (the events of other devices are signed by this one in the same principal's name),
  `hlc` kept (raised by the least step where two would tie), `seq` renumbered, `deps` mapped. Every id an event names (items, sessions,
  comments, `resolves`, `because`, `observed`, target moves, merge claims) is the new id of the event
  it named; `#refs` in titles, bodies and comments are rewritten, and so are the steps named by their
  text. An old→new map is written beside the new store.
* A fork's export carries the history of its parent: it is taken in as part of the one log, and the
  fork point and `ForkAnnounced` are dropped. Dropped too: policy events and renames (the genesis
  holds the policy and the latest name), invites, member joins, binds, and the profiles of other
  devices.
* Older bodies are read as they were meant: an item of any type becomes a task with its fields and
  state, a `supersedes` link is dropped, and the policy's `[types.task]` gives `[tasks]` its
  review level and recovery level (a type without a level gets one that does the same: no review, or
  the principal after the first attempt). An agent's autonomy without a `background_limit` gets the
  default. A `TaskCreated` without a bundle and dependencies
  has none, and the events that gave it them right after are carried over as they are. It reads exports of
  versions 2 (with types), 3 (without `background_limit`), 4 (without `bundle` and `depends_on` in
  `TaskCreated`), 5 (with lanes) and 6 (without targets).
* A `Merged` and a `TargetMoved` that name no branch get the `[merge] target` of the policy in force
  when they were written, which is the branch wf moved then. So a log whose policy changed its target
  gets a chain for each. Tasks and bundles name no target, and go into the policy's as before.
* Lanes become the roles of agents: an agent in the `supervision` lane alone gets `supervise`; one in
  other lanes only `work`, `review` and `diagnose`; one in both all four; one in none `review` and
  `diagnose`. Tasks lose their lane, an edit of nothing but a lane is dropped, and the policy loses
  `[lanes]` and the `lane` of `[tasks]`. The import prints the tasks that were in another lane than
  that of `[tasks]` (`laned_tasks` in `--json`), since who may take them changes.
* Before the new store is kept, the old and the new log are folded and compared under the id map; the
  import refuses if they differ, and names what does. It compares:
  * of each task its title, body, state, priority, review and recovery level, labels, requirements,
    dependencies, bundle, own target, step ticks, comments, review verdicts, merges, merge claims and
    whether it is archived;
  * of each bundle its title, body, state, priority, target, comments and whether it is archived;
  * of each session its task, agent, role, end and head;
  * the definition of each agent, and the chain of each target branch.

  Of a comment it compares the kind, the step and what resolved it: the fold does not hold its text.
  Both sides are read in the current form, so what an older version lacked (bundles, targets) or had
  besides (lanes) is no difference. The only one it expects is what the ends of open sessions change
  (next point). It refuses too a log with an actor of another principal, or a policy that does not read in the
  current form.
* A session that has not ended, as a daemon that stops leaves it, ends after the last event as the
  daemon ends one it cannot resume: the task of a work session goes from `active` back to `open`, then
  the session ends `Interrupted`, which uses up no recovery step. The end of a work session names the
  `head` its task's branch is at in the agent's repository, if it has commits the target lacks, and the
  import copies those commits into the new workforce's repository. The output names the sessions it
  ended. One of another device is refused, as its daemon may still run it on the old version, until
  the principal says with `--other-devices-stopped` that it does not; its end names no `head`, since
  its commits may be only there.
* Local data keyed by ids (the work branches, agent repositories,
  transcripts and session records, the snapshot repositories) moves with the map; check logs, keyed by tree, carry over. The
  old data directory is left as it was, as the backup.

### Admission and fold

A rule is safe for peers to enforce only if its answer cannot depend on arrival order. So rules come
in two kinds.

**Admission** (`State::receive`, every peer; depends only on the event's causal past): version; at
most 1 MiB, encoded;
device signature; workforce; all parents known; `prev` is the author's `seq - 1`; `hlc` above every
parent's and neither part at its maximum; the author is a bound device and the actor belongs to its
principal, by the latest binding before it on the branch of the author's feed that the event continues (that of the genesis, or a `DeviceBound` anywhere in the feed, with its invite among its deps and a valid
proof; a `MemberJoined` likewise, which makes its actor a member); an agent actor is a defined agent and its session belongs to that agent on that
device; authority bodies carry a valid principal signature of the event's actor (the founder's for
`OwnerAdded` and `OwnerRemoved`; for an owner's, that of the founder or of a principal with an
`OwnerAdded` in the event's causal past, for `PolicySet`, `WorkforceRenamed`, `ForkAnnounced` and a `Member` invite, a member's for a `Device`
invite and a `DeviceRemoved`); a `DeviceRemoved` names its own author as `written_by` and another
device as the one it removes, which is bound in the event's causal past, to the signer unless an
owner signed, and to the founder only if the founder signed; a `MemberRemoved`,
which an owner signs, names its own author as `written_by` and a principal who is a member in the
event's causal past, neither the founder nor its signer; an `OwnerAdded` or `OwnerRemoved` names
the `hlc` of its own event and a principal other than the founder, who is a member, or for a removal
has an `OwnerAdded`, in the event's causal past, and an `OwnerRemoved` its own author as `written_by`; a `Replacement` invite names a principal whose `MemberRemoved` is in the event's causal past; a `MemberJoined` redeems a `Member` or `Replacement` invite, and its `accepted` names that invite and the
author device and is signed by the actor's principal, which is not a member in the event's causal
past; a `PolicySet`
or `WorkforceRenamed` names the `hlc` of its own event, and a `WorkforceRenamed` a name that is not
blank; genesis is signed by its founder from a founder device, with unique principals, handles and
devices; referenced items, sessions and agents exist; the bundle and the dependencies a
`TaskCreated` names are in the event's causal past; a `SessionUsage` or `SessionTime` is of a session
of the actor's principal; a `SessionEnded` is by the device of the session, or a takeover by a daemon
of the principal who started it (`LeaseExpired`, section 9); a `head` is named only by a work session, from its
own device, at its end or in a comment on its task; a `CheckRun` at submission names a session of its
task; only a principal writes a `BundleMoved`, and a comment on a bundle is plain; a hold on a device
is placed and lifted by the device's principal, by its bindings in the event's causal past, and the hold a `HoldLifted` lifts is in the event's
causal past; no item links to itself; the comments a `Commented` resolves and the one a
`MentionsRead` reads up to are in the event's causal past, and so is the item of a `DraftRead`, which
only a principal writes.

* **Clock tolerance:** a peer's event whose `hlc.wall_ms` is more than one hour ahead of the
  receiving device's clock (`State::receive_at` takes `now_ms`; wf-core reads no clock) is
  **refused, not pending**, before its parents are looked at: it is not stored, nor is any event
  that builds on it, and nothing wakes it as time passes. Sync offers it again, and it is admitted
  once the clock has caught up. An event already waiting is never refused by a later clock. This
  check depends on the receiver's clock, so it is the one admission rule that is not a function of
  the causal past; the maxima above are, and are refused for good. Replay from the local store
  applies no tolerance.
* **Replay** of the local store checks the rules again, without signatures. An event this version
  refuses and an earlier one admitted is kept, sent to peers and recorded in its feed, so what
  follows it is admitted, but what it says is left out of the state. `wf status` flags it with the
  reason. Only a refused genesis, refused history that a fork still needs, or an event of another
  workforce keeps the store from opening.
* Events with missing parents wait in a **pending set** (at most 10,000, of them 64 that bind a device
  or a member, including events waiting
  on a fork's history, which first need a bound device of their actor's principal, or to be a
  `DeviceBound` or `MemberJoined`; a device bound only later is refused, and sync offers its events again once
  the history is complete; history events need consistent `seq`/`prev`) and are applied when their parents arrive. Any arrival order and duplication
  give the same state, tested with generated event sets and a simulation of 1,000 sync schedules.

**Authoring checks** (`check_policy` and `check_actor`, run by the author before signing; peers do
not repeat them, because a concurrent policy change would make acceptance order-dependent): the guards
of section 5; a new item starts `open` or as a draft, a task with a priority; the levels exist; no
dependency cycle and no dependency between tasks with different targets; the target of a task that
work has begun on stays (section 8, Target); archive only from `done` or `cancelled`; verdict rules (section 10), including what
a verdict records of the round limit. The fold keeps whatever a peer wrote.

**Fold:**
* Concurrent writes order by `(hlc, EventId)`.
* Last-writer-wins registers: title, body, priority, review level, recovery level, bundle,
  target, each step's tick, archived.
* A task's state follows from all its moves, taken in the order of their stamps: the last one counts,
  but for moves of a session (`by_session`, or a request for changes by a review session). One written
  after the session was ended `LeaseExpired` does not count, nor does one of a task that is `done` or
  `cancelled` at that point: only a move for no session, by a principal or the daemon, opens it
  again. So a device that had not heard of the takeover, the merge or the cancellation does not undo
  it, in whatever order the events arrive.
* A verdict that a review session gave after it was ended `LeaseExpired` counts for no step.
* Observed-remove sets, add wins: labels, requires, `depends_on`.
* `depends_on` cycles from concurrent links are resolved at query time: edges in `(hlc, EventId)`
  order, an edge that would close a cycle is ignored and flagged.
* Comments keep author, kind, resolutions, step and the tokens parsed from the text; the text stays
  in the log. Resolving is grow-only, so concurrent resolutions converge. `#refs` and `@mentions` are
  resolved at query time, since resolution depends on what is known.
* Each target branch has a chain of its own, of the moves and merges that name it (section 10).
* Handles come from the genesis seeds, and that of a member who joined later from the invite of its
  earliest `MemberJoined`, or for a `Replacement` invite that of the key it replaces; a device bound twice resolves to its earliest `DeviceBound` or `MemberJoined`,
  but one that joined again later in its feed to the latest of those. What it wrote on
  the branch of another binding stays of the principal of that one: admission cannot ask which is the
  earliest, as an earlier one may still arrive.
* The workforce's name is a last-writer-wins register: the latest by stamp, from the genesis or a
  `WorkforceRenamed`, so concurrent renames converge.
* What a session used is a last-writer-wins register per session: the latest `SessionUsage` by
  stamp, so a count written again, by a fixed counting or concurrently, replaces the one before.
* How far the mentions on an item are read is the latest comment, by its stamp, that a principal's
  `MentionsRead` names: a maximum, so marks only move on and converge in any order.
* Who marked an item read as a draft is a grow-only set of principals, one per `DraftRead`: two marks
  are the same as one, and they converge in any order.

**Void events.** An event can be void: what a removed device wrote that the removal had not seen, and
what came in by its invites after the removal (section 5, Removing a device); the same of a removed
member, on all their devices (section 5, Removing a member); and what was written as
an owner by who was none, with what came in by a member invite among it (section 5, Owners).

* **Admission does not ask.** A void event is admitted, stored and relayed as any other, so admission
  stays independent of arrival order and gets no stricter. The fold leaves out what it says.
* **What a void event created stays known to admission**: tasks, bundles, sessions, agents, invites,
  bindings, joins and holds, beside the state, where no query shows them. Otherwise a comment that
  another member wrote on a void task would be refused, and everything they write afterwards would
  wait for good. Such a comment is admitted and has no effect. A dependency on a void task is no
  dependency, and a task put into a void bundle is in none; a session that another device started on
  a void task is kept, as it did run.
* **What a removal had seen is worked out once**, when it is applied, as the position it had reached
  in the feed of the device (one per branch of a feed that equivocated) and the joins by the
  device's invites; for a member, in the feeds of all their devices. What arrives later was not seen
  by it. A join keeps which removals of its device the invite had seen: they do not concern what the device
  writes from that join on.
* **Who goes on for a replaced key is judged with the removals**, as a void join replaces nobody. The
  events keep the key they were signed with, and admission asks only for that one; the fold and
  the queries read it as the current key of the member.
* **Folding again.** A removal can arrive after events it makes void were folded. Then the state is
  folded again from the log (`State::is_outdated`, `State::refold`), and the store writes a snapshot
  of it. When nothing that was folded changes, the usual case, it is not. A removal that turns out
  void has the same effect: what it had made void counts again.
* **A fork** judges the history it takes in by the removals in it, so what was void in the parent is
  not in the fork. A removal only concerns the workforce it was written in: a device or a member
  that the fork seeds again writes there as any other.
* The state says which devices and members are removed, by whom and when, and which events are void
  (`State::removals`, `State::void_events`).

### Planned: `seen` and compaction (M6)

History matters most for recent and active items. Compaction lets a device drop old events without
changing the folded state; keeping everything stays valid. Every merge rule is commutative,
associative and idempotent, and the state keeps the stamp of every register and set tag, so an item's
folded state is a valid base for any later event, even one arriving months late.

* **`seen`.** `deps` becomes `seen: Vec<EventRef{author, seq, id}>`, so a peer can tell whether a
  missing parent lies below its frontier. This changes every event id and lands first.
* **Item checkpoints** (a new tag): an ordinary event carrying an item's folded state with every
  stamp, add tag and comment text. It covers every event of the item in its causal past, a version
  vector since feeds are chains. Applying it merges by stamp; a set tag the checkpoint covers but
  lacks is removed. A peer holding the covered events refolds and compares, flagging a mismatch
  (a flag, not admission: a joiner cannot check). Any device writes checkpoints for items quiet for
  the policy's `[compaction] after`; duplicates are harmless. Equivocating feeds are never covered.
* **Checkpoints and void events.** A checkpoint must not carry what void events said (Void events,
  above), also when the removal arrives after the checkpoint was written: folding again needs the
  covered events, which may be gone by then. Open until M6. What a removal had seen of a feed must
  stay answerable below the frontier too.
* **Frontier**: a version vector below which a device dropped events. It may rise when everything
  below is covered or kept: authority bodies, the newest checkpoint per item, uncovered events and
  unknown tags. A parent at or below the frontier counts as known; equivocation below it goes
  unnoticed (accepted). Sync sends kept events plus the frontier for the gap, and a joiner starts from
  the frontier of the peer it joins through. Each device decides how far to compact; one that never
  does is an archive, and makes forks from before a frontier possible. P11 then reads: the log means
  the kept events plus everything above the frontier.
* Tested: for any cut, checkpointing and arrival order, checkpoints plus later events fold to the
  same state as the full log.

## 7. Forking

A fork is a **new genesis that points at a frozen point of the parent's history**
(`forked_from: ForkPoint{workforce, heads}`). It is for a founder key that was lost or stolen, in
place of recovery keys in v1, and for a split, when some members want to go on separately. It is not for
removing someone: a device or a member is removed without it (section 5).

* The genesis continues the forker's device feed (`seq` = its head + 1), and the fork point is the
  forker's current heads. The policy text is copied.
* **History is admitted by descent.** A parent event is admitted unchecked when its id is wanted:
  named by the fork point, or a parent of history already admitted. The id is the proof. Once nothing
  is wanted, the history is folded at once in `(hlc, id)` order. Parent events after the fork point
  never get in. The fork's own events wait until the history is complete, and the device refuses to
  author before that, so it cannot equivocate against its own history.
* **The repository carries over.** `wf fork` and `wf fork accept` make the fork's `<wf>/git` as a
  local clone of the parent's: its branches and every object, so the commits the history names are
  there whether a branch reaches them or not. The checkout they run in gets it as its remote `wf`.
* What carries over: items, comments, links, the agents of kept members and the profiles of kept
  devices. What does not: policy, renames (the fork's genesis names it; `wf fork` defaults to the
  current name and " (fork)"), invites, bindings, holds, sessions, reviews
  and merges.
* **Unfinished work is open again.** No session, review or merge in the fork stands behind a task
  that was `active` or in `review` (waiting for a verdict or for its merge), so whoever founds the fork
  writes, as `@daemon` and before anyone else reads it, a comment that says why and names the last commit
  of its work, and a move to `open`; to `done` when its work was merged already. The next session goes
  on from the task's branch, and what was approved is reviewed again. A task whose state came from
  a verdict the fork does not read (changes requested) is moved to where it was, in the same way.
  Sessions in the old workforce run on there.
* Principals the fork leaves out keep their handle on what they wrote (from the geneses, invites
  and joins of the history), unless a member of the fork has that handle: then they are shown by their
  short key, so that neither is taken for the other.
* Excluded members and devices, and those that were removed before, are absent from the new seeds, so their events are not admitted and
  their sync connections are refused once they name the fork. A lost machine is excluded as a device;
  the forker cannot exclude itself.
* The seed of a member whose key was replaced lists the keys before as `previous`, so what they wrote
  stays theirs.
* `--new-principal` founds the fork with a fresh principal key, for when the lost machine held it;
  the seed lists the old key as `previous`.
* Any member that holds the principal key on the machine can fork and becomes the founder. An owner
  forking without `--new-principal` writes `ForkAnnounced{to, members}` in the old workforce. Devices
  follow by hand: `wf fork accept <id>` fetches the fork from the devices of the kept members, takes the
  old history from this machine's own store when it has it, then rewrites `.workforce.toml`, which is
  to be committed. A member the announcement does not name is told that the fork leaves them out, and
  `wf fork accept` refuses.

*Planned:* following a fork automatically once a fork is not a security event; asking first for
non-owner forks; archiving the old workforce locally; importing a fork from an export.

## 8. Items

An **item** is a **task** or a **bundle**. A task is a unit of work: sessions work on it, review it
and merge it. A bundle groups tasks into what a principal plans, runs and follows as one (below).
Both have a title, a markdown body and comments, so comments, references, mentions and the inbox work
the same for both (Items, below); more kinds of item can be added the same way when they are needed.

A question is not an item but a blocker on the item it is about (section 11).

### States

Every task is in one of six fixed states (a bundle has its own four, Bundles, below). Built-in behaviour keys on them.

| State | Meaning | Behaviour |
|---|---|---|
| `draft` | held back while it is thought through | nothing starts it |
| `open` | actionable | ready once dependencies are done and no blocker is open |
| `active` | a work session holds it | returns to `open` when the session ends without submitting |
| `review` | submitted work waits for its review steps or, once approved, for its merge | not claimable |
| `done` | finished | terminal; satisfies dependents |
| `cancelled` | finished without success | terminal; open dependents become stranded |

Tasks show their state, as `(open)`, with one difference: work in `review` that is approved, or needs
no review, and has a commit to merge shows as `merging`. No verdict is awaited then, only the merge
(section 10).

| Stored state | Review status | Shown as |
|---|---|---|
| `review` | steps open, or the round limit reached | `review` |
| `review` | approved or no review needed, with a commit to merge | `merging` |

`merging` is computed (`State::shown_state`), never stored: whether work is approved follows from the
verdicts, the submitted commit and the policy (`ReviewStatus`). A state in the log would repeat that,
could contradict it while devices are out of sync, and could be set on work nobody approved. So the
log, `wf log` and the activity of a task say `review`, and no verb moves a task to `merging`. All that
shows a task's state takes it from there: the lists, their groups and counts, a bundle's progress,
`--state`, and `state` in `--json`, where `review` means that a verdict is awaited.

Approved work that cannot merge now still shows as `merging`, as it needs no review, and is marked as
stuck, in `--json` as `waiting`: `⧗` (`blocker`) for an open blocker, `!` (`cannot_merge`) for a merge
that fails on this device, which only its daemon knows. Work whose pull request is open at the origin
shows as `merging` too, also while the origin wants a review: wf's own review is over, no verdict in wf
moves it on, and only the device that follows the pull request knows what it waits for. That is on the
`merging:` line (section 16) and, when it waits on the principal, in the inbox (`at_origin`).

The daemon moves tasks into `active`,
`review` and, after the merge, `done`. A principal moves them with verbs: `wf task open` (release a
draft, reopen), `draft`, `review` (put submitted work back in review, as after reopening it by
mistake), `done` (finish without a session), `cancel`. Nothing moves a task by hand into `active`:
an `active` task without a session would never return to `open`. A move by hand into `review` needs
the latest submission to stand: not merged, no work session holding the task, and no work session
that named a later head since (`State::ensure_reviewable`); its review goes on where it was. `wf task add` creates a draft, in
a bundle or not, and `--open` an open task, in the one `TaskCreated`, so the dispatcher never sees a draft
open. What else decides whether a task may start is in that event too: its bundle (`--bundle`) and its
dependencies (`--depends-on`). Written in a second event, they would leave a moment in which the task is
ready, and an idle agent takes it.

**Readiness** is computed for open, unarchived tasks, never stored:

| Readiness | When |
|---|---|
| `stranded` | some dependency is `cancelled`: waiting will not free it; someone removes the dependency or cancels the task |
| `held` | otherwise, its bundle is not `open`, or a workforce hold stands (section 9, Holds): nothing starts a session on it until that changes |
| `blocked` | some dependency is not done, or a blocker on the task is open |
| `claimed` | otherwise, and a live work session holds it |
| `unstaffed` | otherwise, and it has requirements that no agent with the `work` role meets, all of them on one device that hosts it, with its capabilities and the hardware of that device |
| `ready` | otherwise |

Agents with `start = manual` staff a task too, and so do busy and offline devices: those pass by
starting or waiting. A task without requirements is never `unstaffed`. The readiness says what is shown,
not what may start: `wf session start` starts a session on an `unstaffed` task as on a `ready` one.
What is missing is said as `no agent offers gpu`, or, when some agent offers each requirement and none
offers them all, `no agent offers gpu and rust together`; `wf task show` says it of every open task,
whatever its readiness.

`wf status` flags stranded and unstaffed tasks.

### Task config

Tasks have no types. The policy's `[tasks]` table (section 15) gives every task its defaults: the
`review` level (`manual`) and the `recovery` level (`standard`), which a task can set for itself.
Every task can have a priority, labels and requirements, uses all six states, starts as a `draft` (or
`open` with `--open`), and depends only on tasks.

*Removed (M2.4):* the policy's `[types]`, the types `task`, `decision` and `distill`, the
`supersedes` link and the inbox's `proposal`. Decisions can come back as a kind of item of their own
(`Item = Task | Bundle | Decision`) once there is a use for them. A log with types is carried over by
`wf import --resign` (section 6): every item becomes a task with its fields and state; a `supersedes`
link is dropped.

### Priority

A field of every task: `P0` (drop everything), `P1` (this cycle), `P2` (normal, the default), `P3`
(when nothing else waits). `task list` orders by priority, then creation, then id (`--sort`, section
16). *Not decided:* inheriting the highest priority of the tasks a task blocks.

### Target

The **target** of a task is the branch its work starts from and is merged into: its own if it names
one, else that of its bundle, else `[merge] target` of the policy. A task and a bundle name one in
the event that creates them or in an edit; with `Target(None)` they name none again. It is computed,
never copied: a task that names none follows its bundle and the policy.

* **A dependency stays within a target.** A task whose target is `release` cannot depend on one whose
  target is `main`: it would start on `release` without the work it waited for. The author refuses
  it from both sides: when the link is written (also with the task), and when the target of either
  end changes, by its own target, by joining or leaving a bundle, or by the bundle's target. The
  state of the two tasks makes no difference. Tasks that depend on each other change their target
  together, through a bundle.
* **Work keeps its target.** Once the log names a commit of the work on a task (`head`), or while
  a work session holds it, its target cannot change, also not through its bundle: the commits are on
  top of that branch. A change that leaves the target as it is, such as leaving a bundle with the
  policy's target, is fine.
* Both are authoring checks (section 6), so two devices that write at once can still leave a
  dependency between two targets, which the fold keeps. So can a change of `[merge] target`, which
  moves every task that names no target, directly or by its bundle, and is not refused.

Sessions, checks, merges and pull requests of a task use its target (section 10). `--target <branch>`
names one for `wf task add` and `edit` and for `wf bundle add` and `edit`, `--no-target` takes it back,
and the editor form has it as `target`.

* **The branch has to be there.** Before `wf` writes an event that gives work to a target other than
  the policy's (a task or bundle created with it, an edit that changes it, also by moving a task into a
  bundle, a task that is opened), it looks for the branch: in the log, in `<wf>/git`, and in merge mode
  `origin` at the origin (`git ls-remote`; an origin that cannot be asked refuses nothing). One that
  only the checkout has is pushed to `<wf>/git` first (in merge mode `origin` it is refused, with the
  `git push origin <branch>` to run). One that is nowhere is refused, with the command that creates it.
  A session cannot see the principal's checkout, so there a branch that is only in it is refused too,
  and the agent is told to ask for the push. This is a check of the CLI, not of the author: an event of
  another device or an older `wf` can still name a branch that is missing (section 10).
* **Where it shows.** `wf task show` and `list`, `wf bundle show` and `list` and the dashboard name the
  target of a task or bundle where it is not the policy's (`target` in the JSON, else null), and `wf
  status` lists those targets with how many unfinished tasks go into each (`other_targets`).

### Relations

| Relation | Source | Semantics |
|---|---|---|
| `depends_on` | `TaskCreated` and `TaskLinked`, many, acyclic, between tasks with the same target (above) | readiness |
| references | `#k3f7a2` or `#k3f7a2/c7f2` in body and comments | backlinks to an item or a comment |
| mentions | `@ada`, `@ada/coder`, `@ada/coder/s4k2` in body and comments | `wf mentions`; delivered (below); a blocker goes to the first one it names |

* No parent/child among items: decomposition is "the big task depends on its parts", which makes it
  ready for integration exactly when the parts are done. A bundle groups items to run and follow them
  together; it does not decompose anything, and is done when a principal says so. `task show` lists dependents as "required by".
* `depends_on` is never derived from text: a stray `#ref` must not block work.
* References and mentions are parsed with `pulldown-cmark`, skipping code, by a versioned parser in
  the fold; a better parser means a refold. Item ids take any unique prefix of at least 4 characters.
  A handle wins over an agent name; a short `@coder` resolves when exactly one agent has the name.
  `@ada/coder/s4k2` names a session of that agent by a prefix of its id.

**Mentions are delivered** by the comments they are in; a mention in a body is shown, not delivered:

* `@ada`: the comment waits in `@ada`'s `wf inbox` as `mention` until `@ada` acts on its item after
  it (comments, edits, moves, links, reviews or archives it, as for recovery), so answering it is what
  takes it out, or until `@ada` marks the mentions on the item read up to it or a later comment
  (`MentionsRead`, `wf mentions read`): read, nothing to do. Another principal acting on the item
  takes nothing out of `@ada`'s inbox, and a mark counts only for the principal who wrote it. Of a
  principal's marks on an item the one up to the latest comment by stamp counts, so marks converge in
  any order, sync to the principal's other devices, and a mention written after the mark still waits. Marking is not acting on the item: it
  does not start its recovery level again. Opening or showing the item marks nothing: the principal
  may only have looked. A blocker is in the inbox as a blocker instead, and a principal's own comment
  does not mention them. A mention is information, not something that holds work up: the dashboard
  lists it apart from what waits (section 16).
* `@ada/coder`: every live session of the agent is told, wherever the comment is, on a task or a
  bundle (section 9). Without one, it waits in the agent's inbox, which is `wf mentions @ada/coder`;
  the brief of the agent's next session lists the mentions written since its previous session started.
* `@ada/coder/s4k2`: that session is told, while it is live, wherever the comment is.

**A draft an agent wrote**, a task or a bundle, **waits** in its principal's `wf inbox` as `draft` until a principal acts on it
(section 16), or until its principal marks it read (`DraftRead`, `wf inbox read`): seen, not now. A mark
counts only for the principal who wrote it, on all their devices, and is for good: the draft does not
come back when an agent edits it or comments on it, though a comment that mentions the principal waits
as a mention. It stays a draft, so nothing starts it. As with mentions, marking is not acting on the
item: it does not change when the item was updated and starts no recovery level again, and opening or
showing the draft marks nothing.

A draft bundle of an agent stands for the draft tasks in it: while it is a draft, those of the same
principal's agents have no entry of their own, also after the bundle was marked read or commented on,
as nothing in it starts until it is opened. Once it is opened (or done or cancelled), each task that
is still a draft waits by itself. In a bundle a principal created, or an agent of another one, a draft
task waits by itself from the start.

### Bundles

A **bundle** is a piece of work planned, run and followed as one, such as "several principals": a
record of its own, not a task. It has a title, a body (the goal, and the plan while it is drafted),
comments, a priority, a state and optionally a target (above) for its tasks, and holds tasks. A task is in at most one bundle, and bundles do
not nest.

| State | Meaning | Its open members |
|---|---|---|
| `draft` | being planned: tasks are added and thought through | `held` |
| `open` | running | as their own state and readiness say |
| `done` | finished | `held`; `wf status` flags them |
| `cancelled` | dropped | `held`; `wf status` flags them |

* **The bundle's state gates its members; it never moves them.** Only principals move a bundle
  (`wf bundle open`, `draft`, `done`, `cancel`), with one `BundleMoved`, whatever it holds. A done
  member stays done; an active one keeps its session until that ends, and is then open and held; a
  member in review waits there, as nothing starts its review. `wf bundle add --draft` creates a
  bundle in `draft`, so a plan can be written into it and released at once. An agent creates a
  bundle only as a draft, which waits on its principal as a draft task does (above).
* **Membership** is a field of the task, `bundle`: a register set by the `TaskCreated` (`wf task add
  --bundle`, `n` on a bundle in the dashboard, `bundle` in the front matter), so a task added to a draft
  bundle is held from its first event, and by the `TaskEdited` change `Bundle(Option<BundleId>)`, the latest by `(hlc, EventId)` winning, so a task
  is in one bundle without a rule to keep. It is admitted when the bundle is in the causal past; the
  author refuses a bundle that is archived, as whether it is depends on what else arrived.
* **Priority** ranks bundles: the dispatch order (section 9) sorts by the priority of a task's
  bundle first, then by the task's own; a task without a bundle counts its own priority for both.
  So everything in a `P1` bundle comes before a `P2` bundle, whatever the members' priorities.
* **Progress** is computed: the members by state, with their steps. `wf bundle show` lists them.
* **Archiving** works for bundles as for tasks (below): only `done` or `cancelled` ones, and the
  members are not archived with it.
* Bundles have no review or recovery level, steps or sessions: no agent works on a bundle, only
  on its members. *Planned:* a bundle that merges as one, through a branch of its own.

### Items

What a task and a bundle share is the **item**: the title, the body with its references and mentions,
the comments, what each principal marked read, and when each principal last acted on it. In `wf-core`,
`Item` holds that and the kind (`Task` or `Bundle`) holds the rest; code about comments, mentions,
references, search, archiving and the `$EDITOR` draft takes an item, whatever its kind.

* An item is named by the id of the event that created it, so tasks and bundles share one id space:
  `#k3f7a2` and `wf comment k3f7` resolve to either. Where only a task will do (`depends_on`, a
  session, a review), the id is a task's, checked once.
* A comment on a bundle is `Plain`, without `resolves`, `step`, `lines` or `head`: blockers, change
  requests and check failures are about work, and work happens on tasks.
* Mentions in a bundle's comments are delivered as on a task: one of a principal waits in the inbox
  until the principal acts on the bundle (comments, edits, moves it) or marks it read, and one of an
  agent or a session is told to it (section 9). A comment on a bundle that mentions no agent or
  session is told to none, also not to the sessions on its members.

### Archiving

`archived` is a flag beside the state, allowed only in `done` or `cancelled`, so an archived item
keeps its outcome. Archived items are hidden from lists and briefs (`--archived` shows them),
but `wf task show` shows one in full, marked as archived;
dependencies on them still resolve. The fold keeps them whole: dropping bodies at fold time would make
the state depend on the order of archive, unarchive and edits. Reclaiming their space is compaction.

### Stored and computed

| Stored (events) | Computed in the fold | Computed per query |
|---|---|---|
| title, body, state, priority, labels, requires, review and recovery level, bundle, own target, step ticks, `depends_on`, archived, comments | author, created, updated, references, mentions, open blockers and change requests, sessions, the chain of each target branch, flags | target of a task, readiness, claim holder, session liveness, review status, recovery step, inbox |

The fold never reads the clock; whatever depends on "now" is computed per query.

### Routing

| Axis | Question | Mechanism |
|---|---|---|
| scope | who can *see* it | *Planned (M5.1):* replication filter; v1 has one scope |
| role | what kind of session an agent *takes* | the agent's roles: `work`, `review`, `supervise`, `diagnose` (section 9) |
| requires | who is *able* to | the task's or the review step's `requires` against the agent's capabilities plus the device's hardware |

Roles and `requires` route; they are not security. *Removed (event version 6):* lanes. Every task
was in one, and agents took tasks only from theirs. If "this agent takes only these tasks" is
needed, a default `requires` in `[tasks]`, which a task replaces with its own, would do it. Judgment
about what to work on lives in tasks, not the dispatcher: planner and supervisor agents create,
split, order and unblock tasks, and the dispatcher follows the data.

## 9. Sessions

A **session** is one attempt by one agent on one device at **exactly one task**, in one role:

| Role | Does | Runs in |
|---|---|---|
| `Work` | does the task; holds its claim | the task's own repository, on branch `wf/<task>` |
| `Review{commit, step}` | takes one review step, by its name, on one submitted commit | a throwaway repository with that commit checked out, detached |
| `Supervise` | answers or escalates blockers waiting on its agent | an empty directory |
| `Diagnose` | says why earlier attempts failed (a recovery step) | an empty directory |

Tasks are sized for a session: steps inside one are a checklist in the body. Work is split into
tasks only where parts can run in parallel, need another review level, or other capabilities.

### Agents and devices

An agent is defined once per principal in the log (`AgentDefined`), with a harness, an optional
model, capabilities, roles, instructions told in every brief, and its **autonomy**:

| Field | Default | Says |
|---|---|---|
| `start` | `manual` | `auto`: the dispatcher starts it; `manual`: only `wf session start` |
| `permissions` | `allow` | `allow`, `ask` or `deny` the harness's permission requests (section 12) |
| `nudges` | 3 | how many turns in a row without a new commit are answered with a nudge; the next one releases the session |
| `park_timeout` | 2h | how long a parked session waits |
| `background_limit` | 30m | how long only the work a v2 agent left running in the background may hold a turn before the agent is asked about it (section 12) |
| `max_duration` | none | the longest a session runs |

Its **roles** are the kinds of session the dispatcher starts it for, at least one of `work`, `review`,
`supervise` and `diagnose`; `work`, `review` and `diagnose` unless given. `supervise` also lets the
agent lower the review level of a task it worked on. Roles are for the dispatcher: `wf session start`
starts any agent, and a blocker that mentions an agent goes to it whatever its roles. (What a member
of the workforce is, such as an owner, is a role of another kind: section 5.)

Agents are named by what they do, not by harness; names are unique per principal and immutable, so
mentions keep resolving. A new `AgentDefined` replaces the definition (last writer wins);
`AgentRemoved` tombstones it until it is defined again. A device signs definitions, but agents
cannot write them.

A device publishes a `DeviceProfile`: its name, hardware (`os:linux, arch:aarch64, gpu`), how many
sessions it runs at once (`max_sessions`, default 1, parked ones included), and which agents it hosts
with how many sessions each. `--hardware` of `wf device edit` and `wf join` keeps the detected `os:`
and `arch:` unless it names others. Defining an agent with `start = auto`, or editing its
start to `auto`, makes this device host it with one session. Any other edit leaves the hosting as it is, so
an agent taken off a device stays off it.

### Lifecycle

* `SessionStarted{agent, task, role}`, written by `@daemon`. A work start moves the task to
  `active` (`TaskMoved{by_session}`) at once. The start returns then: the session's task makes its
  repository or directory and runs the machine's prepare command, which can take minutes, before
  its agent starts and writes a transcript. A setup that fails ends the session `Failed`, saying
  why; a stop meanwhile ends it, and a repository not prepared is removed, so the next start makes
  and prepares it again.
* `SessionEnded{session, reason, because, head}`. `head` is where the work stands (section 10).
  `because` names the comment that says why, written just
  before (the agent's note, how it failed, or the blocker of a stop).

| Reason | Ends when |
|---|---|
| `Submitted` | the agent ran `wf work submit`; the commit it hands in is the `head` of the end (section 10) |
| `Reviewed`, `Supervised`, `Diagnosed` | the agent gave a verdict, resolved a blocker, wrote its diagnosis |
| `Released` | `wf work release`, or the nudges ran out |
| `TimedOut` | `park_timeout` or `max_duration` passed |
| `Failed` | the harness failed or went silent |
| `Cancelled` | the principal stopped it, or its task moved on (cancelled, done, drafted, archived) |
| `Interrupted` | the daemon stopped and could not resume it |
| `MachineFault` | `LoginLapsed`, `UsageLimit`, `NoSpace`, `HarnessUnreachable` or `HarnessUnknown` (no command is known that starts it): the machine, not the attempt |
| `LeaseExpired` | another device took over what the session claimed, after the lease of the session's device ran out |
| `Outclaimed` | an earlier claim on the same thing arrived |
| `DeviceRemoved` | its device was removed from the workforce, by itself or with its member; read from the removal, no `SessionEnded` says it |

**Ending moves the task first.** `after_end` in `wf-core::lifecycle` says what happens to the task:
back to open, to review, merge then done, or nothing. The daemon writes that move while the session
still holds the task (as `TaskMoved{by_session}`), then `SessionEnded`, so the dispatcher never sees
an open task without its session in between. Only work sessions move tasks, and a stale end never
reopens a task that moved on. Ends are split by who decides them: a `Finish` (submit, release,
verdict, answer, diagnosis) is the agent's, and waits up to 20 s for its turn to end, since the
command it ran waits for the answer; an `Interruption` (stop, moved on, timeout, failure, giving up,
machine fault) is the daemon's and acts at once.

**A stop holds the task.** Whoever stops a session wants the work to stop, so `wf session stop
[--note <text>]` and `x` in the dashboard leave a blocker on its task: a comment by the principal who
stopped it that mentions them first, so that it waits in their inbox and no supervisor answers it. It
is written before the end, whose `because` names it, so nothing starts in between. The blocker keeps
work from starting as any does. The other roles start on tasks with open blockers, so for them the
end counts: while the blocker it names is open, no session starts on the task in the role that was
stopped, for a review in the step of that name, not even by hand (`State::stop_blocker`). `wf comment
<task> "..." --resolve <blocker>` frees the task, and the next brief has the comment. A stop leaves no
blocker where nothing would start again: on work that moved on (to draft, review, done or cancelled),
on a review of a task no longer in review, on supervision of a done or cancelled task, and on an
archived task. Nor does `wf hold --stop`, whose
hold keeps the tasks until `wf resume`.

**Claims.** A session claims what it alone may work on: a work session the task's work, a review
session its step of the submitted commit, a supervise session the task's open blockers, a diagnose
session the task's diagnosis (`wf-core::claims`). Its `SessionStarted` is the claim; no other
event is written for it. Of two live claims on the same thing, the earliest by `(hlc, EventId)`
holds it. Starts take a lock per task and role (for a review, per commit and step) and refuse what a live session already claims. A session is
live until its `SessionEnded`, so liveness is read from the log alone, the same on every device.

**Leases.** Across devices nothing coordinates a start. Two devices that claim one thing before they
sync find the earlier claim once they do, and the later session ends itself `Outclaimed`, as an
interruption that keeps its commits: every dispatcher pass, which follows each change of the log,
first ends this device's sessions that `State::outclaimed` names. A session that dies on a running
device is ended by that device's daemon, as on one machine, so the only death others must notice is
the device's, which gossip already announces (section 14). The lease of a claim is therefore the
presence of its session's device: a device not heard from for the policy's `[claims] lease` (default
and least 3 minutes, measured by the receiver's clock from the last announcement it accepted, so two
lost announcements do not expire it; a sync with the device counts as hearing from it as soon as it
is connected, whichever side began it, and so does an event it wrote, as of when it wrote it, whoever
passed it on) counts as gone, once the receiver's daemon has itself listened
that long without a break, so a daemon that just started does not count every device as gone.

A sleep of the receiver's machine is such a break: it could hear no one, so the time says nothing
about the others. The daemon notes every 10 s that it listens (`wf-core::claims::Listener`), and
whatever reads the presence of devices notes it too. When the wall clock moved by more than 30 s
since the last note, forward as over a sleep or back as when it is set, the daemon has listened only
since then: it takes nothing over for a whole lease, neither a session nor the claim of a merge
(section 10), and a device that is really gone is taken over after that. A pause of 30 s or less
counts as listening. The others meanwhile see the sleeping device as gone after the lease, as they
should.

Nothing is written per renewal; `State::claimable` takes the presence of devices and the time as
parameters, and the dispatcher's candidates take the sessions whose leases expired
(`State::expired`), so it is offered what only they hold, an active task among them.

A device that would claim what a gone device's session claims first ends that session
`LeaseExpired`, with a comment saying which device was gone and since when, and moves the task back
to open as after any interruption, then writes its own `SessionStarted`, under the same lock, which
moves it on again; a start that fails in between leaves the task ready. A start by hand does the
same; the dashboard refuses at once only what no takeover could free (a session of its own device or
of another principal) and leaves the rest to the daemon (`State::ensure_takeable`). The end is the
takeover, so every device agrees on who holds what, whatever it heard from whom. Only a daemon of
the principal ends a session of another device, and only as `LeaseExpired`. A device that comes back
finds its sessions ended, stops them, and names the last head of each work session in a comment
written as the session's agent (the one event an ended session may still write, only after a
`LeaseExpired` end, and only its device's daemon writes it, since an agent never names a head
itself), so what they committed reaches every device (section 10) and the brief of the next session
names it, to rebase onto. A head named that way counts as of the takeover, so the next session goes on
from what the sessions after the takeover named, if they did. The overlap is accepted, not prevented: for a few minutes two sessions may
work on one thing. `LeaseExpired` and `Outclaimed`, like `Interrupted`, cost no recovery step.

**A removed device** (section 5) has no lease to wait for. The fold ends its live sessions as of the
removal (`DeviceRemoved`) and puts an active task they held back to open, the same on every device
and without an event, since the removal may arrive while no daemon of its principal runs. So its
tasks can be taken at once. It hosts no agents, is asked for no commits and has no part in placement,
and its claims on merges are free (section 10). A commit that only it had is unavailable: a session
starts from the last head of the task that others can have, and a submission it alone had waits for
the principal.

**Coming back.** A daemon that starts may have a log from long ago, so before it resumes or starts
any session, by hand too, it hears from the other devices: until it reached one at least, which has
what the rest told it, and tried to sync with each, for which it waits 3 s at most once it reached
the first, as a try at a device that is off takes long to fail. While it reaches none it waits 20 s
at most, tries again meanwhile as the network may come up after it, and then works with the log it
has, as a machine that is offline must. The log says which devices it went on without. A workforce
with one device, or a machine without a network endpoint, does not wait. Only then it resumes the
sessions that are still its own, names the last heads of those that were taken over, and dispatches.
A machine that stays offline for longer may still work on what others finished or took over. Its
moves then do not count for a session that was taken over, or on a finished or cancelled task
(section 6), and it stops those sessions once it syncs. What a new session submits offline on a task
that is in review elsewhere does replace that submission.

A daemon whose machine slept while it ran comes back in the same way: once it finds that its
listening broke off (the wall clock moved by more than 30 s, above), it syncs with every device at
once, giving up a sync that the sleep cut off, and starts nothing new, by hand either, until it
heard from them as above or 20 s passed; a start that the sleep fell into is decided anew after
that. Its own sessions go on meanwhile. A machine that sleeps again before that starts over at the
next wake.

One branch per task: every work session on it (after a release, a crash or requested changes)
continues `wf/<task>`. Context carries over within a session in the conversation, and across sessions
through comments. Reassignment carries only what was committed (across devices: what the log names a
head for, section 10), which is why agents commit small.

### Dispatch

Each daemon dispatches for the agents its device hosts, woken by new events, ended sessions and a
30 s tick. A round first queues approved work for the merge task and finishes approved work without
commits. Then, for each agent with `start = auto` and a free slot, it starts the first of the
following that its roles include and no hold covers (Holds, below); a blocker that mentions the
agent needs no role:

1. a **review** of a task waiting on a step the agent can take: its capabilities and the device's hardware meet the step's
   `requires`, it never worked on the task, and no live review session holds the step. The steps of
   an entry that run at once are started one session each, on as many agents and devices as have a
   slot; an agent that gave a verdict on the commit is not offered the task again;
2. a **supervise** session for a blocker waiting on the agent (section 11), on a task it never
   worked on and without a live supervise session;
3. a **diagnose** session for a task whose recovery level asks for one whose `requires` the agent and device
   meet;
4. a **work** session on the first ready task whose `requires` the agent and device meet, in
   dispatch order.

Every start also needs the task's recovery level to allow another attempt of that role. Agents whose
harness is at fault wait, all agents wait while the disk is full, and a start that failed is not
retried for that task and agent for 10 minutes.

**Dispatch order** finishes started work before starting new work, so branches do not go stale.
Priority first (`P0` first, none last): that of the task's bundle, then the task's own (Bundles,
section 8); within a priority: work sent back by review with change
requests still open, then other started work, then work never started; within each, fewer unchecked
steps first (for other started work, more checked steps first when equal), then oldest, then id. A plain sort key, no weights.
`wf task list --ready` keeps its own order; `--for <agent>` applies the dispatcher's filter.

`wf session start <task> [--agent] [--step <name>]` starts a session by hand, for any agent (by
default the policy's `default_agent`): a review when the task awaits one, otherwise work. The review
is of the step named by `--step`; without it, of the only open step that no live session holds, or
else of the unnamed one. When several are open and none fits, a terminal offers them in a picker, and
a script is told the open steps. Supervision and diagnosis need hosted `start = auto` agents. Work
does not start on a blocked task, not even by hand, since its session would only wait: the daemon
refuses it while a dependency is not done or a blocker on it is open, naming which, and on a task that
is done or cancelled, which has to be opened again first (`State::ensure_unblocked`), and the dashboard says so at once, or offers a blocked draft only for
release to the dispatcher. A hold does not refuse a start by hand (section 9).

**Placement across devices.** The dispatch target stays an agent; any device that hosts it with a
free slot may run it. Claims (above) keep two devices from working on one thing for long, and
**placement** makes it rare that they try: every device ranks, by the same rules, the devices that
could take a claimable thing (a task in a role, as claims count it), and only the first starts at
once (`State::placement`, `wf-core::placement`). Ranked are the devices with a hosted `start = auto`
agent that has a free slot and would be offered the thing, as the log says (roles, `requires`
against capabilities and hardware, recovery, never worked on the task); left out are those whose
lease ran out, though a device never leaves itself out. The rest rank by, first to last:

1. **where the work is**: the next work session of a task goes to the device of its latest one,
   which has its agent repository, branch and build caches; one that ended `Outclaimed` does not
   count, as the loser of a race does not have the winning branch;
2. **where it was written**: a review goes to the device of the work session that submitted it,
   where the commit is and the checks just ran;
3. **where it waits**: a supervise session goes to the device of the session that wrote the oldest
   blocker an agent answers (a supervisor, or the agent it names);
4. a hash of the thing and the device (rendezvous hashing, blake3), which spreads the rest evenly
   and moves only a leaving device's share. Each review step is a thing of its own, so the steps of
   one entry spread too. A diagnosis has no device of its own and goes by the hash alone.

*Planned (M3.1):* **where it was reviewed**, a merge goes to the device of
the review session that approved it, before the hash.

The device of rank *r* waits *r* times 15 s (well above the few seconds a claim takes to sync) from
when its dispatcher first saw the thing claimable, and then starts it only if no claim arrived. Its
wait begins only once its daemon has heard from every device ranked ahead of it since it started, or
since its machine last slept (a sync or an announcement, as for leases), since until then a claim of
theirs could not have reached it, however long it waited; a device it never hears from is left out
of the ranking once its lease runs out (`Placement::turn`). Meanwhile the agent waits with it rather
than start something after it in its order (a lower priority it ranks first), so priority holds when
the device ahead fails to start; the claim of the device ahead usually arrives within seconds, and
the agent goes on to its next thing. A thing it stops seeing (a claim arrived, or it has no slot) is
forgotten, and waits from the start once it is claimable again. The dispatcher sleeps until the next
wait is over rather than for its tick. The ranking reads only the log, profiles and presence, so
devices agree on it; what only one device knows (a failed start, a harness at fault, a commit not
yet here) makes it skip the thing, and the next device takes over after its wait, never sooner. A
ranking that is wrong costs a delay or a race the claims resolve, never correctness. With one device
nothing waits; a daemon that just started, or whose machine just woke, counts every device as
present, so it waits out the lease for one that is not there. Ranking is pure (`wf-core`); waiting
is the dispatcher's.

### Holds

A **hold** pauses work without touching a task. While one covers a task, no dispatcher starts a
session on it in any role (work, review, supervise, diagnose) or nudges a parked one. Sessions running
when it is placed go on until they end, approved work still merges, and `wf session start` by hand
still starts one, as the principal decides.

| Scope | Covers | Placed and lifted by |
|---|---|---|
| workforce | every task: its open tasks read `held` | any member |
| device | what that device's dispatcher would start; other devices go on | the device's principal |
| bundle | its members, while the bundle is not `open` (Bundles, section 8) | moving the bundle |

`HoldPlaced{scope, note}` places one and `HoldLifted{hold}` lifts it by its id, so concurrent places
and lifts never cancel the wrong one. Several holds can stand at once, and work goes on when the last
is lifted. `wf hold [--device [<device>]] [--note <text>] [--stop]` places one, on this device for a
bare `--device`; `--stop` also stops the live sessions of this device it covers (a device stops only
its own sessions), without the blockers `wf session stop` leaves, so `wf resume` lets the tasks go on.
`wf resume [--device [<device>]]` lifts every hold of the scope. `wf status` and the dashboard say which holds stand, by whom, since when and why.

### Briefs

The first prompt is the brief (`wf work brief` prints it again): the agent's instructions, the task
with its numbered steps, every earlier comment with its kind, and the comments on other tasks and on
bundles that mention the agent and were written since its previous session started (the agent's
inbox, section 8). By role it adds:

* **Work:** dependencies with their last comment; open change requests, each to resolve; the rules:
  commit small on the branch, tick steps (`wf task check`), report per step (`wf comment --step
  [--done]`), build and run the tests near the change while working and leave the whole suite to the
  submission, which runs the policy's checks and says what failed (`wf check` stays for when it is
  worth it), ask with a blocker and end the turn, and end with `wf work submit --note` or
  `release --note`. Trouble outside the task (a flaky test, a tool in the way, a wrong or outdated
  doc, a bug found on the way) becomes a draft task, not a fix on the side or a note; departing from
  the brief in a protocol, an event or a file format is a blocker to the principal first, not a note
  at submission.
* **Review:** the commit and its diff (inline up to 60 kB), the step in words, change nothing,
  request changes for what must change before the merge, even when small, give exactly one verdict. A
  point that should not hold the work back (a follow-up, a limit the work disclosed, tests the
  reviewer's sandbox cannot run) is no change request but a draft task that names the task and says
  what is left; the approval's note lists the drafts. The checks passed in the sandbox before the
  review; tests the reviewer's sandbox cannot run are not a reason to escalate.
* **Supervise:** the blockers waiting on the agent: answer with `--resolve`, or escalate with a
  blocker mentioning the principal that resolves the old one.
* **Diagnose:** the attempts that did not finish, with their reasons and last words.

Both work and review briefs say how to look up **why code is as it is**, before changing or removing
something whose reason is not clear and not for every line: `wf blame <file>:<line>` tells the task
behind a line, the reports of the session that wrote it and what the agent said as it did (section
16). For what is no longer there, `git log -- <file>` leads to a commit, `wf blame <commit>` tells
the task it came from with the reports, and `wf task show` has the task's submit notes and reviews
too; `wf task search --archived` finds tasks by words. None of it depends on how work lands or on
whether the history names tasks (section 10). So a session does not undo an earlier decision
without knowing there was one.

A work brief says what the policy leaves out of the history (section 10): which names and
references do not go into commit messages, code and comments in it, and how the work lands, with
`--message` in the command that submits when it is squashed, or goes to the origin as a pull request
that does not name its task. A review brief says the same of what it reviews, and that the message is
among the comments.

Both work and review briefs say how to write a **draft task**: `wf task add --draft`, one for each
thing, with a title that says what is wrong and a body that someone without the session's context
can act on. A draft starts nothing, and it waits in `wf inbox` until the principal acts on it or marks
it read (section 16), so what a session notices beside its task is neither lost nor started unseen.

### What a session is told

A live session is told what is written **for it**: every comment on its task by someone else
(a principal, another session or `@daemon`), every comment on another item, a task or a bundle, that
mentions the session, and every one there that mentions its agent and was written since the agent's
previous session started (section 8); and an edit of its task's body by someone else, as who made it and the
whole body as it is now. The whole body rather than what changed: its steps are numbered in it, so
the agent ticks the steps it sees, the log keeps no older body to compare with, and an edit that won
over another would read as a change from a body the agent never saw. Never what it wrote or edited
itself, and one thing twice only after a crash (What was told, below).

In ACP v2 a session that works is told **during its turn**, as soon as it is written: v2 takes a
further prompt while a turn runs (section 12). The prompt says that it came just now, while the
agent works, and what was written, then that the turn goes on; or, to a work session whose task has
an open blocker (its own question, say, that a supervisor escalated), that it ends its turn
if the work has to wait for the answer, which parks it until no blocker is open, or resolves the
blocker itself. One such prompt is underway at a
time; what is written before the agent answers it is told in the next one. A session whose agent is
done but waits on its background work is told the same way. Nothing is told during the turn

* while the checks of a submission run, or once they ended and the turn did not yet: the prompt
  after them tells it (below). A submission that passed ends with the commit it was made on, so
  the agent should not start on something new meanwhile;
* for the rest of a turn in which the agent did not take such a prompt in;
* in v1, which takes one prompt at a time.

What was not told during a turn is told with the next prompt the session gets:

| Prompt | Tells |
|---|---|
| the brief | everything for it so far (Briefs, above) |
| the first prompt of a session that continues a conversation ("The work you submitted on task #k3f7ab came back") | the open change requests, and what was written for it that the conversation was not told yet |
| the end of a turn that goes on (a nudge, or the checks that failed) | what was written for it and not told yet, before the nudge; a check failure's own change request is told by the prompt it is in |
| the end of a park ("What you were waiting for is resolved") | the same, so what came during the turn that parked and while parked |
| a resume after a restart ("wf restarted") | the same, so nothing is told again that the agent accepted before |
| the end of a submission whose checks passed, with something untold | the same (below) |

A session that submits must not do so without knowing what was written for it meanwhile, which a
turn that does the work and submits, the common case, would otherwise never hear:

* **`wf work submit` is refused** while something is untold, before any check runs. The refusal
  says what, as a prompt would, and counts as told: the agent read the output of its own command.
  It changes the work, or submits again as it is; while its task has an open blocker, the refusal
  tells it to wait or to resolve the blocker, as the prompt during a turn does. While a prompt that tells it
  is underway, the refusal says only that, so that nothing is told twice: the agent reads the
  prompt, then submits again.
* **It is refused too while a blocker is open**, before any check runs, and the refusal names how
  to go on: the agent ends its turn and parks until the answer comes, or it resolves the blocker
  itself and says why, as any session may, and submits again. If it asked while the checks ran, it
  is prompted with the refusal once they pass, and they do not run again on the same work. The daemon's
  own blockers refuse nothing (`State::blockers_of_submission`): one for a check that fails by
  another fault than the work's is for the merge to wait for (section 10), and one for checks that
  failed too often is followed by the same checks when the work is submitted again. A blocker that
  arrives as the session ends does not undo the submission; the merge waits for it.
* **When the checks pass**, the session's task looks once more before it ends the session. If
  something was written while they ran, the session is prompted with it instead of ending, and
  submits again (which runs no check on the same work again) or changes the work, or ends its turn
  while a blocker is open. It ends `Submitted` once it submits with nothing untold. The blockers
  that passed checks write to the principal (section 10) are not for the session and count as told
  without being shown.

A parked session is not woken by a comment, in v2 either, only by its task being ready.
`State::untold(session, told)` in `wf-core` says what to tell, from the state and what the session
was told already (the comments, and the version of the body by the event that wrote it); the daemon
sends it and adds it to what was told.

**What was told** is kept by the device running the session, in the session's resume record beside
its transcript (section 4), never in the log: only that device prompts the session. What a prompt
tells is written once the agent accepted the prompt, with its first update in the turn that works on
it (a message, a thought, a tool call, a plan) or its answer, not when it is sent. A prompt sent
during a turn counts once the agent answers it, which in v2 it does when it took the message in; one
that it refuses, or that a cancel or the end of the session drops, was not told, and the next prompt
tells it. An update about the session (its commands, mode, title or usage) does not count, as an
agent sends those when it likes, also before it read the prompt. A crash in between tells it again
on the resume rather than never; what a refused submission told is written at once. A lost comment
is the worse failure, as it is often a change of plan or an answer and nothing shows it was lost;
one told twice is harmless to an agent. A record from before this, without the told comments, counts
as told every comment for the session written before its last prompt, and the body as told if it was
written before then. Across devices nothing new goes on the wire: the comment syncs, and the device
that runs the session tells it as above.

### Turn end

When a prompt turn returns, the runner checks, in order (`State::turn_outcome`):

| Situation | Next |
|---|---|
| the session ended | close the harness |
| a work session's task moved on (review, done, cancelled, draft, archived) | end `Cancelled` |
| new work replaced the commit a review session judges | end `Cancelled` |
| the machine is at fault | end `MachineFault` |
| a work session's task has an open blocker or an unfinished dependency | **park**: keep the harness and its conversation; once the task is ready, prompt again with what is untold; end `TimedOut` after `park_timeout` |
| more than `nudges` turns in a row without a new commit on the branch (for other roles every turn counts: a verdict, an answer or a diagnosis ends the session) | end `Released`, by `@daemon`, with the agent's last words |
| otherwise | nudge: what is untold, then a role-specific "continue"; with a rebase stopped by a refused submission, name its files |

### Recovery levels

What happens when sessions end without finishing is configured like review: an ordered list of
levels in the policy, each a list of steps, one taken per unsuccessful attempt. `[tasks]` names the
default level; a task can name another (`--recovery`).

| Step | Does |
|---|---|
| `"retry"` | any agent that can take the task may start again |
| `{ agent = { requires = [...] } }` | a diagnose session says what went wrong before the next step (for work; for other roles it acts as a retry) |
| `"principal"` | the task waits in `wf inbox` with how the last attempt ended |

* **Attempts:** a session ending `Released`, `TimedOut` or `Failed` takes the next step, as does a
  finished diagnosis. `Interrupted`, `Cancelled` and `MachineFault` never do: they say nothing about
  the attempt.
* **Computed, not stored** (`State::recovery(task, role)`): the step is the number of unsuccessful
  attempts of the role since the task last moved on (work: since the last submission; review: since
  the submission and its latest verdict; supervise: since the oldest open blocker), and always since
  the principal last acted on the task (created, edited, moved, linked, commented on or reviewed it).
  So the level can change at any time and applies at once, and the principal's action starts it over.
* After the last step the principal decides. Starting a session by
  hand is not held back by recovery.

### Continuing a conversation

A work session goes on in the conversation of its task's previous work session **while the provider
still has it in its prompt cache**: that is cheap, and the agent knows what it did and why. Once the
cache is cold, the whole conversation would be processed again at full price, so the session starts a
new one. It continues when all of these hold (`State::conversation_to_continue` in `wf-core`):

* the previous work session of the task ended `Submitted` and the task is open again: changes were
  requested, or a check failed at the merge. A session that ended otherwise was stuck, and a new
  conversation is the better attempt.
* it is the same agent on the same device, with the same harness and model
* the agent last sent something of its work in that conversation (text, a thought, a tool call, a
  plan) no longer ago than the harness's `[continue_within]` (section 13). Not the last prompt: a
  turn can take longer than the cache lives, and each model request in it renews the cache.

Which agent takes the task does not depend on it, and nothing waits for a warm agent.

It is a session of its own, with its own `SessionStarted`, claim, transcript, usage and end. It opens
the conversation by the ACP session id in the previous session's record, as a resume after a restart
does, and is prompted with what is new instead of the brief (What a session is told, above). What the
previous session was told or wrote itself counts as told. Its record and the first lines of its
transcript name the session it continues, and `wf session show` says it; the log does not, as only
the device that has the conversation can continue it.

If the conversation cannot be opened, or opens with another model, the same session opens a new one
and gets the whole brief: no recovery step is used. The record gets the time the agent last sent
something once the harness has closed, so a task that comes back before that starts a new
conversation too.

### Resume and faults

* **Restart.** A daemon that stops cancels its sessions' turns and closes their harnesses, but leaves
  the sessions live. It keeps, beside each transcript, the agent's ACP session id, the times of the
  last prompt and of what the agent last sent, the harness and model, and the comments the session
  was told. The next daemon, once it has heard from the other devices (Coming back, above), resumes each session
  in the agent's own conversation (ACP `session/resume`, else `session/load` with the replayed history
  left out of the transcript): a working session is told that wf restarted and what is untold, a
  parked one parks again, and `max_duration` counts from the resume. A session whose task moved on
  ends `Cancelled`; one the agent cannot resume ends `Interrupted`, which costs no recovery step.
* **No silent stalls.** A harness has 3 minutes to start, else `HarnessUnreachable`; a turn silent for
  20 minutes with no permission request pending ends the session `Failed`; ACP `AuthRequired` is
  `LoginLapsed`; an error with `errorKind: "rate_limit"` is `UsageLimit`; a write that fails for lack
  of space is `NoSpace`, and so is a check that does not pass while the disk is full (section 10). A
  machine fault ends the session without using a recovery step, holds the harness's agents for 10
  minutes (all agents and merges while the disk is full, probed each round), and shows
  once in `wf inbox` as `machine_fault` rather than as a comment on every task. A `UsageLimit` holds
  them until the reset its message gives (`resets 7:50pm (Europe/Berlin)`); the 10 minutes are the
  fallback when no reset is given. A session end that cannot be written is retried.
* **Processes end with the session.** When a session ends, for any reason (`Outclaimed`,
  `LeaseExpired` and a stop among them), the daemon stops every process the session started that
  still runs: the harness's process group, and what left it, in a group or session of its own and
  reparented to `launchd` or init, as a server an agent daemonized or a job in the background of
  its harness. `TERM` first, `KILL` 2 s later; the daemon log says how many it stopped, and how
  many still run 5 s after `KILL` (one in uninterruptible sleep), which it gives up on. A
  session's process is one of the daemon's user that carries the session's `WF_SESSION` and
  `WF_WORKFORCE` in the environment it was started with (`/proc/<pid>/environ` on Linux,
  `KERN_PROCARGS2` on macOS). macOS hides that environment for Apple's own programs (`sh`,
  `sleep`, `yes`); such a process is the session's only if it is an orphan (its parent is
  `launchd`), its working directory is inside the session's directory (canonical, compared by
  path component) and it started while the session was live, and no live session's directory and
  time hold it as well, since the work sessions of a task run in one repository one after the
  other. Nothing outside the session's directory counts, not even a worktree registered in its
  repository: every mark of one is something the agent can write, so it could point the rule at a
  directory of the principal's, and stopping the principal's processes is worse than missing an
  agent's leftover.
  One whose working directory macOS does not give is counted in the log and left running. A
  process whose environment is readable is judged by the mark alone: without it, it is not the
  session's, wherever it runs. A live session keeps its processes, also over a restart; daemon
  start does the same for the sessions of the device that ended while no daemon ran. A command
  the daemon runs on code (a check) runs in its own process group, killed when it exits or times
  out, and carries a `WF_COMMAND_RUN` of its own, by which what left the group is stopped the same
  way, with the check worktree as its directory; one `wf check` runs in a session leaves its
  orphans of Apple programs to the session's end, as it runs in the session's directory. A check
  or `[prepare]` that is dropped midway, as its session stops, has its group and what carries its
  mark killed at once, before the next check gets the check worktree; a daemon that stops stops its
  checks first. What the daemon runs also carries `WF_DAEMON_COMMAND`, its data directory: daemon
  start stops what carries it, and the orphans of Apple programs in a check worktree, which an
  earlier daemon that did not stop its checks left.
* **Storage.** Daemon start removes stray repositories. With a `[storage]` budget in the machine config,
  the build caches of the least recently built idle repositories are deleted until the rest fits.

## 10. VCS, review and merge

* Git only, through the `git` CLI (2.38 or later), run by `wf-vcs` alone, always with
  `core.hooksPath=/dev/null`, `core.fsmonitor=false`, `LC_ALL=C` and no terminal prompt. Hooks from the
  config (`hook.<name>.event`, git 2.54 or later) are off too, also the principal's own. Commit ids
  are a `vcs` enum with one variant, so jj can be added without a format change.
* **wf's own repository.** Each device keeps a bare repository, `<wf>/git`, with only the
  targets (the policy's, and each branch that is the target of a task, below) and the task branches. Agent repositories take their alternates from it; imports, rebases, the check
  worktree and merges work in it; in the principal's checkout wf only keeps the targets in step, below,
  and fetches for `wf task checkout`. `wf init`
  makes it: from the checkout it is run in (when that is a git repository) it starts with the target
  and the `wf/*` branches the checkout has, and takes the checkout's own `user.*` and signing config,
  which is what the merge commits are made and signed by (`[commits] merge_signing =
  "as_configured"` reads the config of `<wf>/git` and of the principal's account, not of the
  checkout); the principal's other branches are never in it. The checkout gets `<wf>/git` as its
  remote `wf`, the upstream of the target (`branch.<target>.remote`/`merge`), which pushes the
  target alone (`remote.wf.push = refs/heads/<target>:refs/heads/<target>`), so a plain `git push`
  cannot carry another branch into `<wf>/git`, and fetches the target alone (`remote.wf.fetch =
  +refs/heads/<target>:refs/remotes/wf/<target>`), as git fails a fetch that asks for a task branch
  the daemon deletes at that moment; a remote that fetches every branch, as `git remote add` sets
  it up, is changed to this when wf next moves a target between the two (below). This config is about
  the policy's target alone: wf sets no upstream for another, which may have one at the origin, and
  moves it by naming the branch and both repositories. Merged work comes in
  with `git pull`, and the principal's own commits on the target go out with `git push`, taken only as
  a fast-forward (`receive.denyNonFastForwards`; `receive.autogc` is off, as the daemon never packs or
  prunes). The merge moves the target by compare-and-swap, so a push that landed first is not
  overwritten, and the merge is made again on top of it. A daemon that loads a workforce without
  `<wf>/git` makes it once, from the `<wf>/repository` an earlier version left (which it then
  removes), or empty. `wf task checkout` fetches the commit from `wf` by its id
  before it checks the work out.
* **The checkout follows `<wf>/git`.** The CLI, never the daemon, which does not know the checkout,
  compares each target in the checkout with `<wf>/git`'s directly, without a fetch, and moves whichever is
  behind where the other fast-forwards it, never inside a session. Behind: every command run in the
  checkout, and the dashboard when the standing it shows changes, fast-forwards the checkout's branch,
  with `git merge --ff-only` when it is checked out (which refuses to touch uncommitted changes), and
  otherwise by a fetch into the branch, which only fast-forwards and refuses a branch another worktree
  has checked out or is rebasing. Ahead: `wf task add`, `wf task open`, `wf bundle open`, `wf task edit`
  and `wf bundle edit` with `--target`, `wf session start`, and the
  dashboard when it starts or opens a task, push it to `<wf>/git`, unforced, which the daemon writes
  as `TargetMoved` like any push; a target in use that `<wf>/git` and the log lack is pushed as a new
  branch. Either keeps `wf/<target>` in step and is said in one line
  (`main: pushed 2 commits to wf`). Diverged, a move that failed, and ahead for the other commands:
  every command warns on stderr (not with `--json`), `wf status` has a `target:` line for each with the
  git command to run (`checkout_targets` in the JSON), and so does the dashboard's header; behind is only a
  hint there. In merge mode
  `origin` nothing pushes the checkout's target to `wf`, which follows the origin (below): ahead
  only warns, and the commands named push to and rebase onto `origin` (`git push origin main`). Nothing rebases,
  merges or force-pushes the principal's work. No machine config turns it off: it only does what
  `git pull --ff-only` and `git push` would, and what it cannot do it leaves as it was.

  The targets it follows are those in use (below), whichever branch is checked out, and every other
  branch the log has a move of: that one is only fast-forwarded, so that the merge that finished its
  last task comes in, and is neither pushed nor warned of, as no agent starts from it. A branch that
  is no target is never looked at, and one the checkout does not have is not made there.
* **A target per task.** Work on a task starts at the tip of the task's target (section 8), its
  submission is rebased onto it, and its diff, checks, merge and pull request are against it; "the
  target" of a task means that one below. The **targets in use** are the policy's and those of the
  tasks that are not finished: the daemon follows each on its own ([the target is a chain in the
  log](#the-target-is-a-chain-in-the-log)), so one that is missing, rewritten or moving holds up no
  other. `wf` pushes a target other than the policy's from the checkout to `<wf>/git` when a task or
  bundle names it (section 8, Target); `git push wf release` does the same by hand. A target
  no longer in use that the log has a move of is **left**: its branch still goes to the tip of the log
  on every device, and is made there where it is missing, so that the merge that finished its last
  task arrives. Nothing else is done with it: a push to it stays in `<wf>/git` and is written as a
  move once a task needs the target again.
* One branch per task, `wf/<task>`, where `<task>` is the first 12 characters of the task id, and one
  **agent repository** per task, `<wf>/repos/<task>`: a repository of the agent's own, outside the
  principal's. Its `objects/info/alternates` points at `<wf>/git/objects`, it has no
  remote, and its branch starts at the tip of the task's target (at `wf/<task>` after a change request) and
  is checked out. The daemon runs git there only while it creates it, before the agent touches it.
  The agent can write all of it and none of `<wf>/git`, so no rule about which
  parts of a `.git` it may write exists (and any sandbox that cannot express per-ref write rules,
  such as a container, works the same way). Later sessions on the task continue in the same
  repository; it is removed once the task is merged, done or cancelled (a session that submits
  without commits makes it done), and the task's snapshots of the work stay. A review gets a throwaway repository of the same kind with the commit
  checked out, detached, in `<task>-review-<session>` (an empty `<task>-review-<session>` directory
  for a submission without commits), removed when it ends.
* **Import.** The daemon copies the agent's commits into `<wf>/git` while a turn of a work session
  runs (it looks for new ones every 3 s), at the end of every turn (so that `wf task diff` and the
  live diff follow the work) and when the session ends. It reads the agent's ref from the file (or `packed-refs`) itself, accepting only a
  regular file holding a commit id, and in `<wf>/git`, with
  `GIT_ALTERNATE_OBJECT_DIRECTORIES=<agent repo>/.git/objects`, runs
  `git rev-list --objects <commit> --not <target> [wf/<task>] | git pack-objects --stdout`.
  The pack goes into `<wf>/git` through `git index-pack --strict`, without the agent's objects, which
  refuses malformed objects and a pack that does not connect; then `git update-ref` moves
  `refs/heads/wf/<task>`. A submission must name a commit that contains the
  tip of the target, else it is refused and the agent rebases again; work in progress is copied as it
  is. No git process runs with the agent repository's config, hooks or attributes, and the objects
  copied are only those the commit reaches, so an edited `alternates` file adds nothing. Review,
  checks and merge see only `wf/<task>` in `<wf>/git`.
* If the target is rewritten behind the agent's base (wf never does and a push cannot, but a direct
  write of the ref can: see [the target is a chain in the log](#the-target-is-a-chain-in-the-log)), the objects
  that agent repository got through its alternates can be pruned and git there fails with missing
  objects; the repository is then removed and made again. `gc` or `pack-refs` in either repository
  changes nothing the import relies on.

### Review

Review levels are an ordered list in the policy, least strict first. Each is a sequence of entries; an
entry is a step or a list of steps that run at once and must all approve; a step is an agent matched
by capabilities, with an optional `name` and `instructions` (in the signed policy, never in a file of
the repository), or the principal. Steps of one entry with the same name, or both without, are
identical. Default levels: `none` (no steps),
`light`, `standard`, `critical` (an agent, then the principal) and `manual` (the principal alone, the
default for tasks).

* A task's level is its own `review` or the one of `[tasks]`; `--review default` goes back to that
  one, so `default` is not a level name. A task whose level has no steps is not reviewed.
* **Submitting** (`wf work submit`) is refused while a change request is open, or with uncommitted
  changes. `wf work submit` first **rebases** the branch in the agent's repository onto the tip of the
  target (which the daemon tells it), so the reviewer sees the commits as they will land; nobody
  has approved them, so rewriting costs nothing (the rebased commits are signed as agents' commits
  are, with the environment of the session). A conflict refuses the submission with the files: the
  rebase stays stopped in the repository, the agent resolves the files and submits again, and
  `wf work submit` continues the rebase. A rebase left stopped when the turn ends is named in the
  next prompt. Once the rebase is through and the daemon has imported the commits, the session ends
  `Submitted` and the task moves to `review`. A submission with something the policy leaves out of
  the history is refused too (*What the history names*, below).
* Entries run in order, the steps of one at once. A review session records the name of the step it
  was started for, and its verdict counts for an open step of that name in the current entry. The
  status (`Awaiting{steps, approved}` with the steps of the entry still open and those that approved,
  `ChangesRequested`, `RoundLimitReached` (below), `Approved`, `Merged`, or `NotNeeded` for a level
  without steps) is
  computed from the latest submitted commit, the level and the verdicts on that commit. A new
  submission starts the level over; what was reviewed is what gets merged.
* **Verdicts** (`wf review <task>`; in a review session it also ends the session `Reviewed`) name the
  commit and are refused on any other one. A principal's verdict is refused on a task that is not in
  `review`; an agent's is not, as the review sessions beside one that requested changes finish on a
  task that is open again:
  * `Approve` moves on to the next step; refused while a change request is open, unless a step of
    this round requested changes: the other steps' sessions finish their reviews, and their approvals
    are recorded and count for nothing. A principal step is
    satisfied only by a principal's verdict; a principal's `Approve` may also stand in for an agent step.
    An agent verdict that cannot satisfy the current step (an `Approve` or `Escalate` on a principal
    step, as from review sessions started concurrently on two devices) is ignored, not counted for a
    later step.
  * `RequestChanges` needs an open change request (written first, one comment each) and moves the task
    back to its open state in the same event. The next work session continues the branch and resolves
    them; a resolution the reviewer does not accept gets a new change request. At the round limit of
    the level an agent's `RequestChanges` does not move the task (below).
  * `Escalate` (agents only) inserts a principal step after the current entry.
  * `RequestChanges` from any step of an entry sends the work back. The other review sessions on
    that commit are not stopped: they finish, and their change requests go to the next work session
    with the first one's, if it has not submitted yet. Once new work replaces the commit, a review
    of the old one has nothing left to judge and is closed. A principal's `Approve` satisfies the
    whole entry.
  * A verdict may carry a plain comment as its `because`.
* **Round limit.** A level's optional `max_rounds` bounds how often agent reviews send the work
  back. A round is a submission that an agent's `RequestChanges` sent back since the principal last
  acted on the task (`State::review_rounds`); several steps requesting changes on one submission
  make one round, and the requests of the principal and of `@daemon` make none. This is apart from
  recovery (section 9), which counts attempts without a result, not results that are rejected. An
  agent's `RequestChanges` after `max_rounds` rounds records `round_limit_reached` with the count
  (`State::after_changes_requested` in `lifecycle`; the author check refuses a verdict that records
  otherwise, and a principal's records nothing), and the fold leaves the task in review, so the
  fold does not read the policy. The status is then `RoundLimitReached{rounds}`: the task waits in
  `wf inbox` as `principal_review` with that reason and its open change requests, and the other
  steps' verdicts on the commit count for nothing. The principal approves (over the open change
  requests; it decides the entry as at any step), sends the work back with their own
  `RequestChanges`, edits or cancels the task. An approval at the limit overrules the agents' open
  change requests: `wf review` and the dashboard resolve them with a comment right after the
  verdict (`State::overruled_change_requests`), so that a merge that fails its checks or conflicts
  sends the work back without requests the next session would have to resolve before it can submit.
  Any action of theirs starts the count over, so another round needs no verb of its own, but only
  their verdict, a move or a cancel ends the hold: an agent's `RequestChanges` on the commit while
  it lasts, after a comment of theirs too, records `round_limit_reached` as well. Without
  `max_rounds` every request sends the work back.
* Before a review step is offered the daemon builds the merge of the work into the target
  (`git merge-tree`). Work that conflicts goes back to its open state with a change request from
  `@daemon` naming the files. If the work merged when offered and stops merging while the principal
  waits, it stays in the inbox, with the same change request; the entry says since when it is stale
  (the inbox and the dashboard both show it). When the work merges again the daemon resolves that
  change request. A daemon that restarted cannot tell which principal reviews it offered, so its
  first check keeps the conflicting ones in the inbox as stale rather than sending them back.
* `wf task show` and the dashboard show an entry of several steps as the open ones and those that
  approved: `awaiting security, style; general approved`. The flag for a review no hosted agent can
  take names the steps.
* Principal steps wait in `wf inbox` as `principal_review`. `wf task diff` shows the work through git
  (the principal's pager and diff settings apply) from `<wf>/git`; `wf task checkout` fetches it from
  the remote `wf` and puts the main checkout on it, detached, since the task's agent repository may
  have it checked out.
* When the last step approves, the task is merged and then done, which unblocks its dependents. A
  task someone moved after the submission is left where it is.

*Planned:* `wf review --annotate`, turning annotations made in a diff tool (such as lumen) into change
requests.

### Merge

`[merge] mode = "local"` merges approved work into the target of its task in `<wf>/git`. Any device that
meets the policy's `[merge] requires` (its checks run there) merges: on each, one **merge task** per
workforce merges one task at a time, outside the dispatch loop; the dispatcher and session ends only
queue work for it. Work whose review level has no steps waits in `review` too while queued; like
approved work, it shows as `merging` (section 8).

1. Claim the merge once the approved commit is here: `MergeClaimed{task, commit}`, unless another
   claim holds it (below). Then sync with the other devices that are there and meet `[merge]
   requires` (5 s at most), so that a claim one of them wrote at the same time is seen, and go on
   only if this claim still holds.
2. Build the result with `git merge-tree --write-tree` on the target's tip in the log (below), or by
   replaying the commits (*How work lands*).
3. Run the policy's checks on that tree (below), unless they passed on it already.
4. Commit it as `[merge] landing` says, with `git commit-tree`, and advance the target by
   compare-and-swap with `git update-ref`, if the claim still holds. A target that moved meanwhile
   (a push of the principal, say) is tried again on top of the new tip (3 times, then one comment).
5. Write `Merged{task, reviewed, commit, target, onto}`, remove the branch and the agent repository, move the
   task to done.

* **The claim.** The earliest `MergeClaimed` by `(hlc, EventId)` for the approved commit holds the
  merge, among those of devices that meet `[merge] requires` and are there: its lease is its device's
  presence (section 9), so the claim of a device gone for longer than the lease passes to the next.
  No event ends a claim; a device writes one only when none holds the merge. Devices that reach each
  other therefore never merge the same task at once; only devices cut off from each other can.

* **How work lands** (`[merge] landing`):
  * `"merge"`: a merge commit, `Merge #<task>: <title>` by default (*What the history names*, below),
    with the target's tip and the reviewed commit as its parents.
  * `"commits"`: the target is fast-forwarded to the agent's commits, and no commit is added. When
    the target moved after the submission, the commits are first replayed on its tip with `git rebase
    --merge` in the worktree `<wf>/replay`, and the checks run on the result; they keep their authors,
    dates and messages. (`git replay` needs no worktree, but a newer git than wf asks for.)
  * `"squash"`: one commit on the target's tip with the message the agent gave with `wf work submit
    --message`, which is in the log as a comment of the kind `CommitMessage` right before the
    submission's note, so the reviewer reads it and any device can merge. A submission without the
    message is refused, and one that brings it when nothing would use it. Work submitted before the
    policy squashed has none, and lands with the message of its merge. In merge mode `origin` it is
    also needed with `task_reference = "omitted"` (*What the pull request names*, below). The author is that of the last
    commit of the work.
* **Landed, and not in the log yet.** A squashed or replayed commit does not have the reviewed one in
  its history. So the ref `refs/wf/landed/<reviewed commit>` is set to it in one transaction with
  the target: a daemon that stops before it writes `Merged` finds there that the work landed, and as
  what. It is removed once `Merged` is written, which names both. A merge that lost a fork is made
  again from the reviewed commit, whatever `landing` says.
* **What the history names.** `[merge] task_reference` says whether and where it names the task, and
  `[commits] attribution` whether it names agents:
  * `task_reference = "included"`: the merge commit names the task as above, and a squashed one in the
    trailer `Task: #<task>`. `"omitted"`: `Merge: <title>`, no trailer, and no reference to an item or
    a comment, also not one the title has. `"trailer"`: always in the trailer, never in the subject,
    so `git log --grep "Task: #<task>"` finds the work however it lands. A merge commit is `Merge:
    <title>` with the trailer, a squashed one is as with `"included"`, and with `landing =
    "commits"` the agent ends every commit message with it.
  * The daemon adds the trailer to those the message ends in, or as a new last paragraph; a message
    that has it does not get it twice. What counts as trailers is what git reads as such: the last
    paragraph, unless it is the subject, when all of it is trailers, or a quarter with one that git
    writes (`Signed-off-by`, `(cherry picked from commit ...)`).
  * `attribution = "agent"`: agents commit under their own name. `"principal"`: under the name and
    email of the git config (*Commit identity and signatures*, below), and no mention of an agent.
  * A submission is refused while a commit it brings, or its `--message`, has what is left out, with
    the commits, what each has and how to change them: with `"omitted"` a reference that an item or
    a comment of the workforce answers to, or the branch of the task; with `"principal"` an agent as
    author or committer, a mention of one, or a `Co-Authored-By` trailer of a harness (an address
    `noreply@`, or one named like the harness of an agent). `#123` of another tracker is no
    reference and passes. The agent rewords: the daemon never changes a message it was given, as the
    reviewer read it.
  * With `"trailer"` and `landing = "commits"`, in both merge modes, a submission is also refused while
    a commit it brings, merges included, lacks the trailer of its task. The refusal names those commits
    and the `git rebase --exec` that adds it, and the brief tells the agent the line. With the other
    landings nothing is asked of the agent's own commits.
  * Nothing that landed is rewritten, and commits submitted before the policy changed land with
    the names and messages they have.
* A **conflict** sends the task back to its open state with a comment naming the files; approved work
  is never resolved by the daemon. The next session's submission rebases it.
* Any other failure, such as a signer of the merge commit that fails, leaves the task in `review`,
  shown as `merging` and marked `!`, to retry and waits on the principal until it merges: `wf inbox` (`cannot_merge`), `wf status`,
  `wf task show`, the dashboard and a notification say what failed and when it is tried again. It
  is kept by the daemon of the device, not in the log, which grows by nothing while it fails. The
  first retry is 10 s after the failure, each after it waits twice as long, up to 10 min, and a new
  reviewed commit starts over; a failure does not start the retry by itself. The principal, never a
  session, can have it tried at once: `t` in the dashboard, on the task. A reviewed commit that
  already landed only moves the task to done.
* What the daemon says about merging a task (that it cannot be merged and why, that the target
  kept moving, that the target shares no history with the tip) is said once for the task, the
  reviewed commit and what it says, however often the merge is tried, until the daemon restarts.

**Checks.** `[[merge.check]]` commands (section 15) must pass on the merge result twice: when the work
is submitted, before anyone reviews it, and before the target moves (in `local` mode; in `origin`
only at submission). They run in the workforce's one check worktree (`<wf>/check`, cleaned before each run, build
caches warm), one after another in the policy's order, all of them even after a failure, each without
a shell, for its timeout at most (capped by the machine config's `[check] max_timeout`). They get the
agents' environment without `CARGO_TARGET_DIR` (a shared target could give a false pass), the global
git config with signing off, and `[sandbox]` of the machine config (section 13) with the profile of the
workforce, not that of `[agent.<name>]`, at submission and at the merge alike: no check runs outside the
sandbox. Each run's output stays in `check-logs/<name>/`. A pass is kept per tree, command and sandbox
on this machine, the nono profile and the version of nono included, so a check does not run twice on the
same tree, and runs again once one of them changed. Runs of one workforce take turns in the check
worktree: a waiting merge goes before a waiting submission, since its work is approved and every merge
moves the target under the merges behind it; merges keep the merge queue's order, submissions the
order they came in.

**Where a merge is.** The merge task keeps, in memory and not in the log, the task it merges and the
step it is at, and the tasks queued behind it: queued (behind which task), making the merge, its
checks waiting for the worktree a submission holds (since when), running the check *n* of *m*
(its name, since when), or running a check that failed on the merge again on the target's own tree,
to tell whose fault it is (its name, since when). The daemon answers `Call::Merges` with that, in the order the tasks are
merged, as it answers machine faults; `wf task show` and the dashboard read it (section 16). It names
what this machine's merge task does; under `mode = "origin"` it names, after them, the open pull
requests this machine follows (below). A task is gone from it once merged, or sent back by a failing check, whose change
request says why.

* **At submission.** After the submit rebase the daemon builds the merge of the branch into the target
  and runs the checks on it. `wf work submit` answers
  `Checking` at once, with the names of the checks, since a suite takes longer than a harness lets a
  command run; the session stays live and waits, after its turn, until they are done. A failure is
  the session's next prompt: each failed check's name, command, tree, the end of its output and its
  log's path, also written as one change request by `@daemon` for the run, which the session resolves
  before it submits again. When all pass, the session ends `Submitted` as the agent said and the
  task moves to review, unless something was written for it meanwhile (What a session is told,
  section 9): then it is prompted with that, and a new submission of the same commit runs no check. A submission with open change requests, or with an open blocker that the daemon did
  not write (section 9), is refused before anything runs; a
  new submission while the checks run is refused; stopping the session stops them. A daemon that
  restarts loses the run, and the resumed session submits again.
* **At the merge** checks that passed at submission on the same tree do not run again; they run again
  when the target of the task moved. A merge into another target changes nothing for it.
* **A check fails:** it runs on the target's own tree too. If it passes there, the work broke it: one
  change request by `@daemon` for the run (per failed check: name, command, tree, the end of the
  output, the log's path). At submission it goes back to the session; at the merge the task goes back
  to open. If it fails there too, or timed out, it is not the work's fault: a blocker to the principal
  and it does not hold the work back at submission. The blocker is written before the session ends,
  so the task waits in `review` with it open (shown as `merging`, marked `⧗`, once no verdict is
  awaited), and the merge does not run until it is resolved.
  Mixed results send the work back for its own failures and tell the principal of the others.
* **The disk is full** while a check runs that does not pass, on the merge or on the target: the
  machine is at fault, not the work. The daemon measures the free space of the disks of its data
  directory and of the temporary files as the check starts, every second and as it ends, since a check
  removes what it wrote; a disk is full with less than 512 MiB free, or less than a twentieth of a
  smaller disk. The output is not searched for the error, which a test may print for its own reasons.
  The whole run is given up: no change request, no blocker, no `CheckRun`, and it is no failed run. The
  inbox shows the full disk, and the run is made again once there is space: at submission the session
  waits for it, and is told after the third such run, as its work may be what fills the disk; at the
  merge the task stays in `review` and is tried again as any merge this machine cannot make.
* After two failed runs, at submission or merge, since the principal last acted on the task
  (`failed_check_runs`: one `CheckFailure` comment is one run), failures go to the principal instead of back to the agent; at submission the session then parks on
  the blocker.
* A check's output is about one machine's toolchain, so it stays in its log. What a run took goes
  into the log, once the run ended, as a `CheckRun` (section 6): per check its name, outcome and
  duration, its run on the target's tree after a failure, and how long the run waited for the
  check worktree. A check that did not run because it passed on the same tree is `Skipped`, not a
  run of no time. A run in which no check ran, each having passed on the same tree, writes nothing,
  so a merge tried again on one tree does not grow the log. A run the daemon lost by stopping,
  or gave up for a full disk, writes nothing.
* `wf check [<name>...]` runs the checks on the checkout it is run in, as it is, and prints a mark per
  check with the end of each failure's output: in a session in the session's sandbox, otherwise in
  `[sandbox]`. Agents are told not to run the whole suite while they work, since submitting
  runs it; the daemon's runs are the ones that count.

**Merge mode `origin`** (M3). `[merge] mode = "origin"` hands approved work to the origin, a
GitHub repository the policy names (`repository`, as git reaches it: a URL or the scp-like
`git@github.com:owner/repo.git`), which decides the merge with its CI and branch protection; wf
follows. The target of a task and `requires` mean the same as in `local`; `requires` names the devices
that hold credentials for the origin. With several devices the origin is a mirror, not how they
reach each other (below). The origin's branches are the truth for the targets, and `<wf>/git` mirrors them.

* **The remote.** `<wf>/git` has the policy's `repository` as its remote `origin`. Git runs there
  as everywhere else (no hooks, no prompt), with the machine's credentials (an ssh agent, a
  credential helper). `wf-vcs` fetches each target in use into `refs/remotes/origin/<target>`,
  forced so that a rewrite is seen as one, and pushes `wf/<task>` with `--force-with-lease`
  against what `<wf>/git` last pushed of it (`refs/remotes/origin/wf/<task>`), since a later
  submission rebases: a branch someone else moved at the origin is not overwritten.
* **Following.** Each device that meets `[merge] requires` fetches the targets in use from the
  origin every 60 s, and at once when the policy names another origin or a target comes into use. One
  the origin does not have is missing (below), and the others are fetched all the same. A target at the origin that goes on from the
  tip of the log (or from the branch while the log names no tip) is written as
  `TargetMoved{target, commit, onto}` from the tip, as a push of the principal is in `local` mode, and every
  device follows the chain as in `local` mode; one at the tip or behind it is nothing to write. Two
  devices that see the same move at once write it twice; the second is off the chain but makes the
  same move as one on it, so it is no lost push and nothing goes on from it differently (below).
* **A rewrite at the origin** (a force push), whose target neither is at the tip, behind it nor
  goes on from it, is not taken by itself: the device keeps it, `wf inbox` shows it
  (`rewritten_origin`, with both commits), and `wf target adopt <commit>` takes it as it takes a
  rewrite of `<wf>/git`'s target; or the principal pushes the tip back to the origin.
* **An origin that cannot be reached**, for the network, the credentials or a repository that is
  not there, is one fault of the machine in `wf inbox` (`machine_fault`), not a comment per task,
  until a fetch goes through.
* **The principal's checkout tracks `origin`.** A repository made for a checkout in this mode
  (by a fork, as `wf init` founds in `local`) gets `wf` as a remote, for `wf task checkout`, and
  leaves `branch.<target>.remote` alone; nothing pushes the checkout's target to `wf` (above).
  Merged work reaches the checkout with `git pull` from the origin. A commit pushed to `wf`'s target
  anyway is not written: the daemon puts the branch back at the tip, and the push waits in `wf
  inbox` as `lost_push`, saying to push to `origin`, until the target has it. It is kept by the
  daemon of the device, not in the log, as a `TargetMoved` for it would win the fork against the
  origin's next move.

* **The merge task.** Approved work is claimed as in `local` mode (`MergeClaimed`, by a device that
  meets `requires`). The device that holds the claim pushes the work to a branch of the task at the
  origin and opens a pull request into the target of the task with the `gh` CLI (wf reaches the forge only
  through it). It comments the pull request's URL on the task as `@daemon`, once, and turns
  on the origin's auto-merge if `[merge] auto_merge` says so: right after it opens the pull request,
  and on each pass after that while the forge says it is off (`gh pr view`'s `autoMergeRequest`),
  as when turning it on failed. A forge that cannot be asked is the fault of the machine below; one
  that refuses it (a repository that does not allow auto-merge, say) leaves the pull request
  waiting on the principal, with what the forge said, until it merges or auto-merge goes on.
* **What the pull request names.** It follows the policy as the history does (*What the history
  names*, above), and so does a submission:
  * `task_reference = "included"`: the branch is `wf/<task>`, the title `#<task>: <title>`, and the
    body that of the task with a line naming the reviewed commit and who approved it. With
    `attribution = "principal"`, title and body have no mention of an agent, and the line names only
    the principals who approved.
  * `"trailer"`: the branch is `wf/<task>`, the title that of the task without its id, and the body as
    with `"included"`, with the trailer `Task: #<task>` as its last paragraph.
  * `"omitted"`: the title and the body are what the agent wrote for it with `wf work submit
    --message`, the first line and the rest, as the body of a task is written for agents. There is
    no approval line. A submission without the message is refused, whatever `landing` says; it is in
    the log as the `CommitMessage` of a squashed commit is, which it also is when the policy
    squashes. Work submitted before the policy left tasks out has none: its pull request has the
    title of the task without references, and no body.
  * With `"omitted"` the branch is `<words>-<6 hex digits>`: the words of the title in `TaskCreated`,
    in ASCII, without references, mentions and the word `wf`, up to 50 characters, and a hash of the
    task's id, which keeps tasks with the same title apart. It is made only of what never changes, so
    that every device works out the same name, also after the title was edited.
  * A pull request that is open when `task_reference` changes goes on under its branch: a device looks
    for one by the name of the policy first, then by the other. The title and body of an open pull
    request are never rewritten.
* **What the branch has.** The reviewed commit with `landing = "merge"` and `"commits"`. With
  `"squash"` one commit with all its changes, on the commit of the target the work began at, with the
  message, author and signature that it would have in `local` mode; merging it onto the target, and
  the conflicts, are the origin's. The branch has the work when its commit has those files, that
  parent and that message, whoever made it, so a device that takes over pushes nothing. Auto-merge
  asks the forge for a merge commit, a rebase or a squash, as `landing` says. A pull request someone
  merges by hand lands as they choose.
* `wf status` on a device that may make merges flags it when `gh` is missing there or has no
  account (`gh auth token` fails); it does not ask GitHub.
* No checks run at the merge: the origin's decide. `[[merge.check]]` still runs at submission.
* **Following the pull request.** The device that holds the claim asks the forge every 60 s while
  there is work at the origin, and when the log's target moves, which is how the origin's merges
  arrive. What follows for the task is a pure function of the task and the pull request's state
  (`State::after_pull_request`):
  * **Merged:** once the target, as the log has it, has the origin's merge commit (fetched and
    written as `TargetMoved`, above), the device writes `Merged{task, reviewed, commit, target,
    onto: None}` with that commit, so squash and rebase merges count; `onto` is `None` because the
    origin's own move is the link of the chain. The task moves to `done`, and its branch is
    removed at the origin as the refs pass removes it and the agent repository here.
  * **Conflicting:** the task goes back to open with a comment naming the pull request, as a
    conflict does in `local` mode. The next submission rebases; once approved, the same branch is
    pushed with its lease and the same pull request goes on.
  * **Closed without merging:** a blocker to the principal on the task, who reopens it at the
    origin or cancels the task; nothing is pushed again by itself.
  * **Open:** nothing; the task waits in `review`, shown as `merging`. The device keeps, in memory, the pull request's
    URL and what it waits for as the forge says (`OriginWait`: the origin itself, as while its
    checks run; nothing, so it merges once merged there; a required review; changes requested; a
    failing check; a branch behind the target; a draft), from `gh pr view`'s `mergeStateStatus`,
    `reviewDecision` and whether a check of `statusCheckRollup` failed, not which. It answers
    `Call::Merges` with it as `AtOrigin`, which `wf inbox`, `wf status`, `wf task show` and the
    dashboard read: *waits at origin*. What does not move on by itself waits on the principal, an
    `at_origin` entry of `wf inbox` with the URL: all but the origin's own work, a pull request
    that may merge while auto-merge is off at the origin, whatever `auto_merge` says, and one whose
    auto-merge the origin refused.
* **The origin decides.** A pull request merged at the origin ends as `Merged` also for work that
  was not approved in wf, as when someone merges it by hand after a conflict sent the task back:
  the device follows the pull request of every open, active or in-review task that had a merge
  claimed, at the commit of its latest claim.
* **Taking over.** The claim lasts as long as its device is there, as in `local` mode; another
  device that meets `requires` then claims it and follows the pull request, which it finds by the
  task's branch. Its first push leases against the branch as it fetches it from the origin; a push
  the lease refuses is a blocker to the principal, and nothing is overwritten.
* **A forge that cannot be asked** (no `gh`, not logged in, the network, a repository its account
  may not use) is one fault of the machine in `wf inbox` (`machine_fault`), until a pass over the
  pull requests goes through without it.
* The pull request's URL is only in the comment: a device that needs the pull request finds it by
  its branch, so no event carries it. Review comments on the origin do not come back into wf.

**Planned (M3.1):**
* `[[merge.after]]`: a command after a merge (release, deploy), run only by the device the policy
  names for it (`[merge] after_device`), since across devices a merge can still lose a fork (below),
  outside the sandbox with secrets from the broker. Its failure goes to the inbox and never reopens the
  task. wf does not become a CI system: no jobs, artifacts or matrices.

### The log names the commits

`head: Option<CommitId>` on `Commented` and `SessionEnded` names where the branch of a work session
is, so that the log says every commit another device needs.

* On `Commented`, the daemon sets it, never the agent (a head the agent brings is dropped): when a
  work session comments on its task and its head moved since the log last named one for the
  session, the daemon imports first, so the commit is in `<wf>/git` when the event is
  written. Step reports make this about once per step. A comment is not held up by commits
  that cannot be imported.
* On `SessionEnded`, for a work session, it is where the branch was when the session ended,
  whatever the reason, or `None` when the branch has no commits of its own. `Submitted` carries no
  commit: the submission is the `head` of the session's end, so the two cannot disagree, and
  `None` is work submitted without commits.
* Admission: a `head` is accepted only from the device that runs the work session, and only on a
  comment on the session's task or on the end of a work session; any other event naming one is
  invalid.
* Fold: a session's head is the last one named, by `(hlc, EventId)`; the task's head
  (`State::work_head`) is the one any of its work sessions named last. The branch `wf/<task>` follows
  the session that holds the claim first (Repositories across devices, below).

With the submission (the `head` of a submitted end) these are every commit another device needs.
Task heads get no event of their own and stay out of gossip.

### Snapshots of the work

Agents commit irregularly and a turn can last hours, so the commits say little about what a session
changed when. A **snapshot** is the tree of the agent repository's files at one moment, committed or
not, so that the transcript can show the changes where they were made and a comment the work as it
was when it was written.

* **Taken** by the daemon of the session's device for a work session, at three points:
  * a **block**: the agent writes text again after one or more tool calls (the first message chunk
    after them), so each snapshot holds what one run of tool calls changed, shell commands
    included; and after every 50 tool calls without text in between;
  * a **comment** by the session on its task, after the import that sets its `head`; the note of a
    submission or release is one, and its snapshot is taken before the end is written;
  * the **end of a turn**, which is also where a session parks on a blocker. A submission or release
    without a note counts as the end of the last turn: its snapshot, too, is taken before the end is
    written. So does any interruption (a stop, no time left, a failure of the harness or the machine,
    a lost claim, or a session an earlier daemon left that cannot be resumed) once the agent was
    prompted. On a stop the harness still runs then, and what it changes until it closes is in no
    snapshot of the session: once the end is written, the next session may work in the same
    repository. A session that another device took over takes its last snapshot when its own device
    hears of it, before the harness is stopped, at the comment that names its last head if it
    writes one.
* **How:** in the task's snapshot repository, `<wf>/snapshots/<task>`, a bare repository of the
  daemon's own whose alternates point at `<wf>/git/objects`, git runs with `--work-tree=<agent
  repository>` and an index of the session's own (`<wf>/snapshots/<task>/<session>.index`, kept
  between snapshots so only changed files are read; its latest recorded tree is the reference
  `refs/snapshots/<session>` there, moved only once the entry is in the transcript; where the branch
  was when the session started is `refs/started/<session>`): `add -A`, then `write-tree`. No git
  process reads the agent repository's `.git`, so its config, hooks and filters play no part;
  `.gitignore` and `.gitattributes` among the files apply as in a commit. A file over 8 MiB is left
  out and the snapshot names it as left out.
* **Recorded** in the session's transcript as an entry written by wf (`{"snapshot": <tree>, "head":
  <commit>?, "base": <commit>?, "at": "block" | "comment" | "turn_end", "comment": <id>?,
  "left_out": [<path>, ...], "changes": {"against": <tree or commit>, "files": [{"path", "change",
  "added", "removed"}, ...]}}`, `head` where the task's branch was, `base` its merge base with the
  target then, `changes` the files it changed against the session's previous recorded snapshot, the
  first against where the branch was when the session started), at a comment always, so that the
  comment finds it, and otherwise only when the tree differs from the session's previous recorded
  snapshot. Snapshots never enter the log: no other device has their objects, and the log names only
  what every device can fetch. Other devices ask for their diffs over `wf/query/3` (section 14; `3`:
  `Changes` was added).
* **Shown:** the transcript (the dashboard and `wf session watch`) shows under each block the files
  its snapshot changed against the one before (the session's first against the branch's head when it
  started), from its entry, folded to their headers as in the diff; in the dashboard `enter` on them
  opens their diff in place, asked once of the session's device (`Query::Changes`). A snapshot that
  comes after a turn's footer, as when the agent ended the turn right after its text, shows below
  it. The diffs that edit tool calls carry stay as they are; a comment by a work session shows the
  work at its snapshot against the target, committed (from its `base`, so a later merge leaves it as
  it was) and uncommitted (against its `head`) apart. A comment resolving a blocker that parked a
  session shows the snapshot the session parked on, which is the work as the one who resolved it saw
  it, as a parked session changes nothing. The live diff's uncommitted part is the latest snapshot
  against the head. In the dashboard, `w` on a task opens a chooser of its comments that show work,
  the newest first, and in the task's detail the id of such a comment is a link; either opens the
  work at it, read-only. `wf task diff --at <comment>` prints the same.
* The snapshot repository is kept as long as the transcripts of the task's sessions; the daemon
  never packs or prunes it.

### Repositories across devices

Every commit the log names reaches every device, peer to peer: no server, no credentials between
devices, nothing new for the principal to run.

* **`wf/git/1`.** Each daemon serves `git upload-pack` on `<wf>/git` over an iroh stream, to members,
  fetch only: no device writes into another's repository. Everything in `<wf>/git` is shared with
  the workforce (imports, fetched commits, merges, the principal's pushes to the target) and served
  by id under protocol version 2, which the server sets, as a client behind an `ext::` bridge
  cannot ask for it: a head rewritten away stays fetchable from a device that has it, as nothing in
  `<wf>/git` prunes, and a device that fetched a commit relays it without a ref. The boundary is
  that the principal's other branches never enter `<wf>/git`. A commit the device lacks is refused
  (`not our ref`), which the fetching side reports as `the device does not have commit <id>`. A
  device is served at most four `upload-pack` at once (`429` beyond), and a fetch on which neither
  side has sent a byte for 30 s is given up, from either end, without cutting a long pack short;
  the process is waited for either way. The fetching side runs `git fetch` with
  `fetch.fsckObjects` through an `ext::` bridge, so git does the negotiation, thin packs and
  checks, and wf-net only carries bytes. The bridge is the hidden `wf git-bridge` of the daemon's
  own copy of `wf`: for each fetch the daemon makes a socket pair, `git fetch` inherits one end as
  descriptor 3 and hands it to the bridge, and the daemon pipes the other to `wf/git/1` of the
  device. No path leads to the socket, so no other process, an agent's included, can take the
  bridge's place.
* **What is fetched.** A device fetches the commits something still needs: the head of the session
  holding each live task's claim, the heads of its other work sessions (to keep apart), and the
  submitted commit of a task in review, which its reviews and its merge start on, and the tip of each
  target the log has a move of. Not the history
  of done or cancelled tasks, nor verdicts on heads rebased away since. Each is fetched as its event
  arrives, from its author's device first, else from any other bound device, four at a time, beside
  everything else the daemon does: a fetch that hangs holds up no other fetch, no ref and no start.
  A device that has a commit serves it, so an always-on device relays for those asleep. A commit
  that no device had when every one was asked is unavailable: it is asked for again every 5 min,
  and shown once as such (which device named it, since when) rather than as an open wait. What is
  still missing is `Call::AwaitedCommits`, which `wf status` (`waiting: ...` lines, or `... is
  unavailable: ...`) and the Now tab of the dashboard (`WAITING FOR COMMITS`) show.
* **Waiting.** A work session starts only once the head the log names for its task is present, a
  review only once its commit is, and a merge only once the reviewed commit is; until then the
  dispatcher leaves that task alone (it is not a failed start), and the rest goes on; it looks
  again when commits arrive. A work session that starts moves `wf/<task>` to the named head, if the
  branch does not contain it, once its `SessionStarted` is written: a start refused for the claim
  moves nothing.
* **Task branches.** `wf/<task>` in `<wf>/git` is at the latest head named by the session holding
  the task's claim (when none holds it, the latest head any of its work sessions named, by when it
  was named). Every move is a compare-and-swap from where the branch was read, and none happens
  while a work session of the device runs on the task: the daemon's import keeps that branch, even
  for a session that lost the claim after a partition. A head of another work session, if neither
  the holder's nor an ancestor of it, is kept under `refs/wf/diverged/<session>` and named in the
  brief of the next work session; the ref goes once its session holds the claim or its head is in
  the branch. When the task is merged, done or cancelled every device removes the refs and its
  agent repository (unless one of its sessions still runs there). The pass that moves the refs is
  the only one that removes them, and the imports and starts that move a branch take turns with
  it: it reads the log only once none is under way, so it never brings back a branch on a reading
  older than the removal.
* **Joining.** `wf join`, or the daemon when it runs, makes the repository and fetches the
  branches of the device it joined through, so it has the target and the task branches at once:
  into a repository without branches they are taken as they are, and a branch the repository has
  already (made from a checkout) only moves forward. `wf join` prints where the repository is and
  how to point a checkout at it: `git remote add -t <target> wf <wf>/git` and `git fetch wf`. When
  that fetch fails, the join stands and says that the target is not there yet, and the daemon fills
  the repository from the commits the log names when it runs.
* **Not iroh-blobs.** Packs are built per request, so they have no stable hash to fetch by, and git
  verifies what it receives. iroh-blobs is planned for large files that are not git
  (attachments).

### The target is a chain in the log

Every move of a target names the branch and the tip it moved from, so every device agrees where it is.

* **One chain per branch.** Tasks can have different targets (section 8), so each branch that a move or
  a merge names has a chain of its own. What follows is decided within one branch: a merge into
  `release` and one into `main` onto the same commit are no fork, and neither makes the other lost.
* **Where a chain begins.** Every device starts with the branch of the policy's target, so its chain
  begins with the first move and nothing is written before. Another target begins with the push that
  makes its branch on one device: its daemon writes `TargetMoved` from the pushed commit to itself
  (`onto` = `commit`), so that every device learns where the target is, fetches the commit and makes
  the branch. In merge mode `origin` the devices that fetch the origin write it, at the commit the
  origin has. Two devices that begin a target at once fork like any two moves, except that such a
  beginning is never a lost push: a branch ahead of where the target began is a push from there.
* **A missing target.** A target that a task needs and that is neither in `<wf>/git` nor named by
  a move (in merge mode `origin`: that the origin does not have) holds back only its own tasks: no
  session starts on them, which is not a failed start, and none of their work merges. The daemon
  keeps it as a fault of its device, and `wf inbox` (`missing_target`), `wf status` and the dashboard
  say what to run, `git push wf <target>` or `git push origin <target>`; a notification waits 60 s, as the
  branch is often pushed right after the task is written. The work goes on once the branch is there.
* **A target still to arrive.** Before the first fetch of a target from the origin, or while the commit
  a move names for it is on its way, no session starts on its tasks either, which is no failed start and
  no fault. The dispatcher starts them once the branch is there; `wf session start` waits up to 10 s
  for that first fetch, then is refused.

* **Moves.** A merge writes `Merged{.., onto}`; a push of the principal to `wf` is written by the
  daemon of the device pushed to as `TargetMoved{target, commit, onto}`, and in merge mode `origin` a move
  of the origin's target by each device that fetches it (above). The daemon looks for pushes to each target in use every
  5 s, and follows the log whenever what it says of the target changes: a target branch in `<wf>/git` that is neither a commit some move made or left
  nor an ancestor of the tip in the log is a push, from the merge base of the two (from the branch
  it last saw while the log has no tip). A merge found landed in the target moves nothing and has
  no `onto`.
* **The chain.** It starts at the earliest move by `(hlc, EventId)`, whose `onto` no earlier move
  made, and at each tip goes on with the earliest later move onto it. Moves that go round in a
  circle (before the log names a tip, a branch the principal deleted and pushed again goes back) are
  followed round it, and the chain cannot loop, as every move on it is later than the one before.
  The target is the end of the chain. The tip of each target, also of one that is left, is fetched like any other commit the log names, from the device that moved it there.
* **Forks.** Two moves onto the same tip of the chain are a fork: the earliest wins, on every device
  alike, and the moves off the chain are lost, with every move made on top of them. A move off the
  chain that makes the same move as one on it, from the same tip to the same commit, is not lost:
  in merge mode `origin` two devices write the origin's move at once. A move made on top of it
  goes on from the same commit, so the chain takes it as it would on top of the winner.
* **Following.** Each daemon moves its `<wf>/git` target to the tip once the commit is there,
  forward or back by compare-and-swap; this resets a move that lost to the winner (wf's ref, not the
  principal's checkout), and it puts back a target the principal rewound without pushing anything new.
* **A lost merge** no longer counts: the device that made it moves its task back to `review` with a
  comment from `@daemon`, or any device of its principal once it is gone (its lease, as for merge
  claims), and it waits for its merge again, which runs on the new tip, checks included.
* **A lost push** of the principal waits in their inbox (`lost_push`), the latest of each device
  and branch, until a later push from it is on the chain of that branch: rebase onto the target
  (`git switch <target> && git fetch wf <target> && git rebase --onto FETCH_HEAD <commit>`, where
  `<commit>` is the one of the chain the push went on from) and push again. A principal who pulled a merge that later lost finds their next push lost the same way.
* **A checkout that diverged.** `wf status` and the warnings name `git switch <target> && git fetch
  wf <target> && git rebase FETCH_HEAD`, with `origin` for `wf` in merge mode `origin`. If the checkout
  has commits that were on the chain and that the target no longer has, a rewrite replaced them: the
  command then ends in `git rebase --onto FETCH_HEAD <commit>`, the newest of them, so that they do not
  come back. A push that lost was never on the chain, so its commits are kept. Neither is
  `git pull --rebase`, which goes by the reflog of `wf/<target>`: a lost push is in it and would be
  left out, and a target other than the policy's has none, so what a rewrite replaced would come back.
* **A rewritten target.** No push rewrites the target, and the daemon never takes a rewrite by
  itself: it cannot tell one from a mistake, nor a rewrite that keeps the older history from a push
  that lost a race. The principal adopts it, `wf target adopt <commit>`
  (`--target <branch>` for another than the policy's), which writes
  `TargetMoved{target, commit, onto}` from the tip, nothing new in the log, and the chain goes on from
  there. The commit must be in `<wf>/git`, and neither in the history of the tip nor ahead of it
  (that is a push). Other devices follow like any move: they fetch the tip and move their branch to
  it, from any commit a move made or left. An adoption is a move like any other, so a merge of
  another device onto the same tip can win the fork: the branch then goes back, and the adoption
  waits as a `lost_push`.

  A rewrite **below the tip** keeps the older history and replaces what came after (a `git
  filter-branch` of the last commits, a rebase that drops a leaked secret). The principal pushes it
  to another branch of `wf` (`git push wf rewrite`), which moves nothing, and adopts it there:
  `wf target adopt rewrite`, a branch or commit of `<wf>/git`. Written directly to the target ref,
  it would share history with the tip and be taken for a push forked off below it, which loses and
  waits as a `lost_push`; its commit stays in `<wf>/git`, and `wf target adopt <commit>` takes it
  from there.

  A rewrite of the **whole history** (`git filter-branch` from the root, or a wrong repository)
  written to the target ref has no merge base with the tip to be a push from, and it never comes to
  one by itself, so the daemon leaves it where it is: no merge into it starts and none is claimed, a first
  attempt says so on the task, the daemon warns once per branch and tip, and the principal is told
  by `wf inbox` (`unrelated_target`), `wf status` and the dashboard. That is kept by the daemon of
  the device, not in the log, as only that device's `<wf>/git` is wrong. The principal adopts the
  commit the branch is at, which must still be where it is, so that what they looked at is what is
  adopted; or they put the ref back at the tip, and the next pass finds nothing wrong. A device
  whose branch is on neither history (a push of the old history not yet written, or its own
  rewrite) is told the same way.

  Work on the old history cannot be merged afterwards: work that has no history in common with the
  target, or has a commit the chain was at that the target no longer has, would bring the old
  history back. Its task goes back to `open` with a comment, like a conflict, and the agent's
  submission refuses a rebase, which would replay the old history too, and says to take its own
  commits across with `git rebase --onto`. Merged work stays done, and its recorded commits stay
  readable while their objects are there. A checkout on the old history diverges, as any does.

### Commit identity and signatures

* An agent commits as itself: the daemon sets `GIT_AUTHOR_NAME` and `GIT_COMMITTER_NAME` to
  `@principal/agent`, with the email of the git config of `<wf>/git`. `SessionEnded` says which session made a
  commit. With `[commits] attribution = "principal"` in the policy, name and email of authors and
  committers are those of the git config of `<wf>/git`.
* A work session does not start while the git config of `<wf>/git` lacks what its commits need. With
  an auto agent that works on the device, that is one fault of the machine in `wf inbox`
  (`machine_fault`), which names the command that sets it; `wf join` says it too. Reviews go on.
* The commits the daemon makes, merges and squashed ones, and its replays have the committer the git
  config names, whatever the environment the daemon was started in says.
* Agents commit unsigned by default (`[commits] agent_signing`), so they never wait for a key the
  principal has to unlock; `as_configured` lets the git config decide. Git config reaches agents only
  through `GIT_CONFIG_*` variables.
* The merge commit (`[commits] merge_signing`) is signed as the git config says (the default; with
  signing configured, the principal's key says "I accepted this"), not at all, or with the device key
  (`device`: "this device of the workforce merged it", carrying out an approval the log records). The daemon signs through
  `ssh-keygen` with `<data>/keys/device-ssh`; `wf device allowed-signers` prints every bound device as
  `<handle>@<device name>` for `git verify-commit`. An SSH signature covers a blob starting with
  `SSHSIG` in namespace `git`, so it never collides with an event signature.
* The signature of a device names the workforce, so `device` conflicts with `attribution =
  "principal"`. `wf policy edit` and `apply` refuse such a policy on a machine that signs so; on
  another, which the one who sets the policy cannot see, approved work is not merged and waits in
  `wf inbox` as `cannot_merge`, with what to change (in merge mode `origin` only with `landing =
  "squash"`, as the daemon signs nothing there otherwise). Neither is ignored.
* A squashed commit and replayed ones are signed as merges are. Commits the target is fast-forwarded to
  stay as the agent made them.
* *Planned:* a signing key per session, readable only by its sandbox, with its public key in
  `SessionStarted`, so a commit's signature names the session, not just "some agent of the machine".

## 11. Comments

All text about an item, a task or a bundle (section 8), is a comment: discussion, questions, change requests, the reasons for a move
or a verdict, and what the working agent reports. There is no second kind of note.

```rust
struct Commented {
    item: ItemId,                   // the task or bundle it is on
    text: String,
    kind: CommentKind,              // Plain | Blocker | ChangeRequest | CheckFailure | CommitMessage
    resolves: Vec<CommentId>,       // blockers and change requests this comment resolves
    step: Option<StepId>,           // the step it is about: the hash of the step's text
    lines: Option<LineAnchor>,      // the lines of the diff of the task's work it is about
    head: Option<CommitId>,         // where the branch of the work session that comments was (section 10)
}

struct LineAnchor {
    commit: CommitId,               // whose diff against the target the lines are of
    path: String,                   // the file, by its path after the change
    side: DiffSide,                 // Old (lines removed) | New: where `first` and `last` count
    first: u32,                     // from 1, `last` no smaller
    last: u32,
    quote: String,                  // the lines as the diff showed them, each after its + - or space
}
```

### Blockers and change requests

Both stay **open** until a later comment resolves them.

| Kind | Says | While open | Goes to |
|---|---|---|---|
| **Blocker** | the work cannot start or go on until someone answers or acts | the task is not ready; a work session on it parks, and its `wf work submit` is refused, but for the daemon's own blockers (section 9) | the first principal or agent it mentions; else a supervisor; else the writer's principal; the owners in place of a removed member or an agent of theirs |
| **Change request** | something the work must do before it is submitted | `wf work submit` is refused, and so is `Approve`, but for the cases in section 10 (Review) | whoever works on the task next; the brief lists it |

* An agent asks by writing a blocker on its own task and ending its turn; its session parks and
  continues, with what was written meanwhile, once the blocker is resolved. The same holds for waits
  outside the model (credentials, a vendor).
* A blocker that mentions no one goes to the agents with the `supervise` role, if any: one that never
  worked on the task gets a supervise session with the task's history in an empty directory. It
  either answers (a comment resolving the blocker) or escalates (a new blocker mentioning the
  principal that resolves the old one), which ends the session `Supervised`. A blocker that mentions
  an agent gets a supervise session for that agent. Blockers waiting on a principal are in `wf inbox`.
* A blocker on a task that is done or cancelled waits on no one, as no answer changes anything there: it
  is not in `wf inbox`, does not mark the task (`⧗`) and gets no supervise session. It stays open all the
  same (`Task::standing_blockers`): once the task is opened again, the blocker holds it up and waits
  on whom it did before.
* Stopping a session leaves a blocker on its task that mentions the principal who stopped it, and
  resolving it lets the task go on (section 9).
* **Resolving:** any comment can resolve open blockers and change requests of its task, including a
  blocker or change request (an escalation), and may have empty text. An agent may resolve any
  blocker, its own too: a blocker informs, and nothing keeps an agent that has the answer waiting. `--resolve-blockers` and
  `--resolve-change-requests` expand to the ids open when the command runs, and the event stores those,
  so a blocker written concurrently elsewhere is never resolved by a reply that did not see it.
  Resolution is grow-only; a resolution someone does not accept gets a new comment.

### Comments on lines

A comment can be about lines of the diff of the task's work, as the dashboard's diff writes them. The
anchor names the commit the diff was of, so it means the same once the branch has moved on, and it
quotes the lines, so it reads without git: everywhere a comment's text is shown (`wf task show`,
`wf log`, a brief) the anchor goes above it, as `src/lib.rs:12-14 at a8d49484` and the lines indented
under it. The dashboard's diff shows each under the last line it is about. One about lines of a commit other
than the one on screen is outdated: it shows under the header of its file with the lines it quotes,
not under lines that may now say something else. While a review waits, comments written in the diff
are drafts of it, sent just before the verdict; otherwise they are posted at once.

### Comment ids

A comment's id is its event id, printed as the first **4** characters of its base32 hash, scoped to
the item: `--resolve c7f2` on `#rpdhor`, or `#rpdhor/c7f2` elsewhere (a backlink). Longer prefixes are
accepted, ambiguous ones refused. Fixed length, not the shortest unique prefix, which would grow when a
later comment collides and break ids already printed; not sequence numbers, which two devices would
write concurrently.

### Reports and steps

A report is a comment by a work session: progress, what was chosen and rejected, and why. It belongs
to its session, so a task's activity shows which attempt said what. Reports are asked for, never
required; nothing depends on commit messages.

* Steps are the `- [ ]` lines of the body. `--step <n>` takes the number `wf task show` prints,
  checked against the body when written, and stores the step's id (the hash of its text). If the text
  changes later, the comment keeps pointing at a hash no longer in the body and shows without a step.
* Ticks are their own edit (`StepDone{step, done}`), written by `wf task check` or `--step <n> --done`,
  so a comment never becomes invalid because a step changed. Review sessions do not comment on steps.
* What an agent writes is scrubbed of keys and personal data before it is signed (section 13).

### Activity

`wf task show` ends with the task's **activity**: one timeline of everything that happened to it, in
fold order, replacing a separate history.

* Comments get a header (time, actor, kind, what they resolve, id) and their text; change requests
  written with a verdict are listed under it.
* Events get one line: moves (with their `because`), edits, links, sessions, verdicts, merges,
  archiving. A move carried out for a session (`by_session`) shows in the session's line
  (`submitted 3e8a1c → review`).
* Other tasks appear where they change this one: a dependency done or cancelled, a new dependent, a
  reference.
* A body edit that lost to a concurrent edit is shown with its text, so nothing disappears silently.
* The header lists what is open: blockers with whom they wait on, and change requests.

`wf task show` and `wf stats` also count each task's sessions, submissions (review rounds), change
requests and the time from its first work session to done, and what its sessions used: the latest
`SessionUsage` of each of its sessions (section 13), of every role and on every device, summed.

* **Tokens**: all kinds (input, output, thought, cache read and write) of all models, of the turns
  whose tokens the harness reported.
* **Cost**: the harness's estimate, such as Claude Code's at list price, not what was paid; shown
  as `estimated` by `wf task show`. Each currency is summed apart; currencies are never added up.
* **Time in turns**: from each prompt to its response, the time the agent worked, apart from the
  wall clock of the session, split as the latest `SessionTime` of each session says (section 13):
  `time in turns 2h10m: model 25m · tools 1h45m (cargo test 1h02m, cargo build 18m, git 6m, ...)`.
  The model's time is the turn time without the tools' and never below zero; the harness does not
  split thinking from writing. It sums only sessions with a `SessionUsage` and a `SessionTime` of
  the same `counting`, so both parts come from the same turns; the others are `time not counted
  yet`, never time without tools. The time per kind and per command can add up to more than the
  tools', as calls at the same time each count it there and once in the tools.
* **Tool calls**, and those that ended failed, denied ones included.
* **Checks**, from the task's `CheckRun`s (section 10): the runs at submission and at the merge, the
  time each check ran, a failure's run on the target's tree included, the checks skipped as they
  passed on the same tree, and the time the runs waited for the check worktree.
* **The task's own time**, on the wall clock of its events up to its end or to now, each part
  counting overlapping spans once: before its first session; in sessions; waiting on a principal,
  a blocker that waits on one until its resolution and a principal's review from the submission or
  agent verdict it came after to the principal's verdict, or to now while the review waits on
  them; and from the approval to the merge.

What is not known is said, not estimated: tokens and cost name the turns the harness did not
report them for (`$4.12 estimated, 2 turns unreported`), and a session without a count yet (live,
or not counted by its device) is left out of the sums and counted as `1 session not counted yet`.
A session's own count is shown on a line of its own below that of its end.

`wf stats` gives the same for all sessions and for each agent as a summary of one screen, with bars
that compare the agents by cost and split their time in turns into model and tools. `wf stats
agents` and `wf stats tasks` print the full tables, of each agent and of each task that had
sessions, archived ones included. Agents are sorted by cost, the highest first; with costs in more
than one currency, or none, by time in turns, since currencies are never compared. All three mark
with a `*` a figure that leaves out turns, model and tools time that leaves out sessions, and a
count of sessions of which some are not counted yet. One footnote names everything left out, and that
costs are estimates; it is absent when nothing is left out. With `--json`, `wf stats` prints the
figures of the workforce, the agents and the tasks, and the other two their part of it.

`wf stats` also gives the median cost of a task done in the last seven days, over the tasks whose
whole cost is known (every session counted, every turn's cost reported, one currency); the others
are counted as of unknown cost.

### Planned: project decisions and search (M4)

Decisions an agent makes while working are reports on the task. Decisions of the project, which
every brief would carry, may come back as a kind of item of their own (`Item = Task | Bundle |
Decision`, section 8) once there is a use for them; how one replaces another is decided then. Search
is local per peer: a derived, rebuildable index (tantivy for keywords, a local vector index with a local embedding
model), fused by reciprocal rank: `wf search "..." --kind comment --since 30d`.

## 12. Harnesses

The daemon is an ACP client. It speaks protocol v2 by default, and v1 to a harness that answers a
v2 `initialize` with v1, on the same connection. The machine config sends every harness back to v1
with `[acp] protocol = "v1"`, or one harness with `[acp.harness.<name>] protocol = "v1"`. A resumed
session speaks the version it was opened in, or v1 if it is not known, as for a session opened
before v2 was the default; and v1 if its harness was sent back to it meanwhile. The `initialize`
lines of a session's transcript, and the daemon log, say which version it speaks. Each session
drives one harness subprocess, in the agent sandbox (section 13).

v2 is unstable upstream: the SDK, `agent-client-protocol`, has it behind its `unstable_protocol_v2`
feature, and a minor release may change it. wf pins the SDK to its minor version (`~5.9` in
`crates/wf-harness/Cargo.toml`), so its side changes only when the SDK is updated on purpose: raise
the pin, read what the release changed in v2, run the tests of `wf-harness` and `wf-cli` (the fake
agent speaks both versions), try each harness below once and update its version in the table. The
pin does not hold the harnesses: one updated on the machine may speak a newer draft of v2 than wf.
When wf and a harness do not understand each other in v2 (a message one cannot parse, a request or
its parameters the other does not know), the session fails, and the task and the daemon log name the
harness and the config that sends it back to v1.

| Harness | ACP command | Speaks, as tried with wf's v2 (2026-12-22) |
|---|---|---|
| `claude-code` | `claude-agent-acp` | v2 (0.119.2) |
| `opencode` | `opencode acp` | v1, offers no v2 (2.6.7) |
| `codex` | `codex-acp` | not tried yet |
| `gemini-cli` | `gemini --experimental-acp` | not tried yet |

wf never handles harness credentials. `wf init` lists the harnesses on `PATH`; `wf harness models`
starts one and lists its models. An agent's model is set as the ACP `model` config option, and a
model the harness does not offer fails the session with the list.

| ACP | Use |
|---|---|
| `session/new` | start in the session's directory with `WF_SESSION`, `WF_SESSION_TOKEN`, `WF_WORKFORCE` |
| `session/resume`, `session/load` | resume after a daemon restart, and continue the conversation of the previous work session (section 9); v1 loads a session it cannot resume and does not record the history the load replays; v2 resumes without a replay |
| `session/prompt` | the brief, "the work you submitted came back", nudges, "what you were waiting for is resolved", "wf restarted"; in v2 also what is written for the session during its turn (section 9) |
| `session/update` | the transcript (kept on the session's device; `wf session watch` and the dashboard, on any device of the workforce) |
| `session/request_permission` | answered by the agent's `permissions` (below) |
| `session/cancel` | `wf session stop`, `max_duration`, a lost claim, daemon halt; not when the task moved on, which ends the session after its turn, nor when the agent ended its own session, which gets 20 s to finish its turn |
| `terminal/cancel`, `tool_call/cancel` (v2) | when a session ends, for each item of the agent's `background` list that advertises `capabilities.cancel` |
| `terminal/*`, `fs/*` (client side) | not offered; harnesses use their own tools |

In v2 the answer to `session/prompt` accepts the prompt, and the turn ends with the session's `idle`
`state_update`: its stop reason, or, for `error`, the error the turn fails with. `requires_action`
waits on the principal, as a permission request does, so it is not silence. Updates of a subagent's
own session are recorded; only the session wf opened ends a turn. A compaction of the agent's
context (`compaction_update`, `compaction_summary_chunk`) and a `notice` are recorded and shown in
the transcript; neither begins or ends a turn, nor counts as what the agent said. In v1 a prompt
counts as accepted with the first update that works on it, and the answer to `session/prompt` ends
the turn.

In v2 the daemon also sends prompts while a turn runs, one that the agent took up by itself
included. The agent takes such a prompt in when it can, as `claude-code` does between two tool
calls, and then sends its `user_message` and the answer, in either order. The prompt belongs to the
running turn, which is over only when the agent is `idle` and no such prompt is unanswered; one sent
while the agent is `idle` and only its background work runs begins a turn, followed as one the agent
takes up by itself. A `session/cancel` answers with an error (`-32800`) those the agent did not take
in. The daemon never cancels a turn to tell the session something. In v1 no prompt is sent while a
turn runs: a session is told at its end. The transcript view shows the message where the agent took
it in.

A v2 agent may go `idle` with terminals, tool calls or subagents still running, which the
`background` list of each `state_update` names. The daemon takes the turn as over only once that
list is empty or left out: it waits for the work, within `max_duration`, and the wait is not
silence. An agent that takes up a turn by itself meanwhile, without a prompt, is followed as a
prompted turn is, and the last such turn counts as the turn. Once only background work has run for
the agent's `background_limit`, the agent is prompted with what still runs and asked to stop what it
no longer needs and go on; its answer is the turn. What it leaves running then no longer holds this
turn or a later one, and runs until the session ends. A stop or the end of the session
cancels each listed terminal and tool call that advertises `capabilities.cancel` before the harness
closes. The dashboard's session line and `wf session watch` say what runs
(`⠋ 2 in the background: cargo test, cargo clippy`).

The CLI and the dashboard are thin layers over the same daemon calls.

*Planned:* a `wf` MCP server attached at `session/new` (not scheduled: agents use the `wf` CLI); `wf attach <session>` over an iroh ALPN `wf/acp/1`
(M5.1); probing harnesses with ACP `initialize`.

### Permission requests

An agent's `permissions` decide its harness's requests: `deny` refuses, `allow` allows (on a machine
without a sandbox it is treated as `ask`), and `ask` passes the request through a chain of
**deciders**, in the machine config's order, until one allows or denies:

* **`rules`** (built in): a command that only runs `wf task show|list|search|check|path`, `wf bundle
  show|list`, `wf blame|comment|work|review|inbox|status|log|mentions`, `wf task add --draft` with no flags
  but `--title`, `--body`, `--priority`, `--label`, `--requires`, `--bundle` and `--json` (so `--draft` cannot be
  the value of another flag; `--review` and `--recovery` are passed on, as an agent sets no level), or asks any `wf` command for `--help`, alone or joined by `;` or
  `&&`, optionally piped into `head`, `tail`, `grep`, `rg`, `wc`, `sort`, `uniq`, `cut` or `jq`. A
  filter takes only flags from a short list per filter and, for `grep`, `rg` and `jq`, one pattern or
  program: no file, and no flag that reads, writes or runs (`-o`, `-f`, `--pre`, `-r`, `-e`; a jq
  program that imports or reads the environment). `wf task checkout` and `wf task diff` are not
  among them. Nothing that changes
  devices, agents, policy or permissions, so an agent cannot widen its own rights. Whatever it does not
  fully understand it passes on.
* **`hook`**: a program, run without a shell in the session's directory, gets the request as JSON
  and answers `{"permission": "allow" | "deny" | "ask", "reason": ...}`.
* **`model`**: a decision model behind the System One API at a configured `url`, asked either for the
  probability that the call should be allowed (`noul`: allow above one threshold, deny below another)
  or to choose (`choice`, taken above a minimum confidence). Its key comes from a daemon environment
  variable that agents do not get.
* **`agent`**: an agent of the workforce, in a harness session the daemon keeps per agent, replaced
  after `turns` requests, answering like a hook. It runs in the sandbox of its agent, in a directory
  of its own, and every permission request of its own is denied. The model decider is preferred: one judge session serializes requests, and an
  injection stays in its context for later decisions.

A decider that fails, times out or answers something unparseable passes the request on; it never
decides by accident. What every decider passes on goes to the principal (`wf inbox`, the dashboard,
`wf session allow|deny`); only a principal connection may answer, never a session. Without a config
the chain is `rules`, then the principal. Each decision, its decider and reason go into the session's
transcript. `wf permissions test` runs the chain on a request without a session.

**Domains.** nono asks about a domain that neither wf nor the profile lists (section 13). `allow` does not
answer that: what an agent is allowed is safe because its sandbox bounds it, and a domain widens the
bound. So with `allow` and `ask` alike the request goes through the deciders, then to the principal; the
`rules` allow none. With `deny` the session has no socket, and what is not listed is
refused. In the request of a hook, a model or an agent, `domain` (`host`, `port`) stands in place of
`tool`. A decision holds for the host and port until the session ends or the daemon restarts, and
all connections that want it meanwhile share one request. The client of the agent does not wait as
long as the principal may take: what is not decided in time is refused, the request stays, and once it
is decided the agent is told, during its turn in v2 and with its next prompt in v1, to try again.
The transcript has each decision, and that a connection was refused without one.

Deciders live in the machine config, never in the signed policy: policy that syncs must not make
other machines run programs or call paid APIs.

### Hooks

Every program wf asks for a decision speaks one protocol: one JSON object on stdin naming the hook and
its version (`{"hook": "permission", "version": 1, ...}`), one object on stdout, unknown fields
ignored on both sides, and failure passes on. Only the permission hook is built.

**Planned: command steps.** A review or recovery step may name a command, `{ command = "ci-gate" }`;
the machine config's `[commands.<name>]` says what it runs there (argv, timeout), and a machine without
it cannot take the step (flagged like an unstaffed step). The command gets the task, the submission
and earlier steps (`"hook": "review"`) or the ended attempts (`"hook": "recovery"`) and answers a
verdict with a note and change requests, or `retry | principal | cancel` with a note. wf validates the
answer and writes the events, attributed to `@daemon` with the command's name; a command needs no key,
session or socket. `wf hook schema` prints JSON Schema generated from the Rust types (`schemars`), from
which bindings (a TypeScript library first) are generated; `wf hook test` runs a command on a request.
Open: whether review commands run in the sandbox; progress output for long gates; whether a scheduler hook
for dispatch and turn-end decisions uses the same protocol.

### Notifications

With `[notify] command` in the machine config, the daemon runs it, without a shell, once for each new
entry of the inbox of the principal of its device (section 16, `wf inbox`), of every kind.
`{kind}`, `{item}`, `{title}` and `{what}` in its arguments are replaced; `{item}` is empty for an
entry that is not about an item. Entries are announced after each dispatcher round, so work about to
merge is not announced; a permission request is announced when it is held.

What was announced is kept in `<wf>/announced.json`, so a restart does not repeat it, and an entry
that goes and comes back (a resubmission, a disk that is full again) is announced again. What only the
daemon knows is new by what it is about, not by its error or its retries: the fault, with the harness
for a harness; the commits of a target or origin that went its own way; the push that was lost; the
task and commit that cannot be merged; the pull request and what it waits for. Faults are not kept
over a restart, so one that was announced counts as still there for 15 minutes after it, by when the
daemon has found it again or it is over. A fault of the machine itself, which every workforce shows,
is announced by one of them.

An origin or forge that cannot be reached is announced only once that has lasted 5 minutes: both are
tried again every minute, and a short network drop is not worth a notification. A missing target is
announced after 1 minute, as it may still be on its way from another device or the origin. While the machine
config cannot be read, the daemon uses the command it last read; if it has read none since it
started, its log says that it cannot tell. A command that fails or takes over 20 s is logged and
stopped.

## 13. Machine config, sandbox and secrets

What makes sense on one machine only lives in its **machine config**,
`$XDG_CONFIG_HOME/workforce/config.toml`, never synced: another machine can never make this one run a
program or call a paid API. Unknown keys are errors; without a file every default applies. The daemon
reads it anew for each session and permission request; a broken config sends permission requests to
the principal with the reason. A mistake in `[theme]` only warns and keeps the built-in colours.

A config that cannot be read is one machine fault in `wf inbox`, `wf status` and the dashboard, with
the error (`<path>:<line>: <what>`, naming the key) and since when, until a read finds it fixed: no
agent starts meanwhile, and a session an earlier daemon left live stays live, unresumed, and
resumes once it is fixed, instead of ending `Interrupted`. It is notified with the command that was
last read (section 12). `wf daemon start` and `restart` refuse it before anything is stopped; a daemon started
otherwise (`wf daemon run`, or by a command that needs one) runs and shows the fault. A machine
without `[sandbox]`, or whose nono is missing, refused or fails the probe (below), is the same kind
of fault, while an agent is to start on the machine or a session waits to resume.

| Section | Sets |
|---|---|
| `[sandbox]` | `kind`: `"nono"`, `"off"` or `"external"`. No default: without it no agent starts. With `"nono"` also `login_proxy` (default on), `gpu`, `keychain`, `local_udp` (default off), `isolate` (`"auto"`, `"always"`, `"never"`) and `[sandbox.profiles]`, the nono profile of each workforce by its id, and of the others by `default` |
| `[environment]` | `inherit` from the daemon's environment, `set` values (with `~`, `$NAME` expanded), and `not_secret`, which of these are not scrubbed |
| `[scrub]` | `[[scrub.pattern]]` (`kind`, `regex`) and `exceptions`, on top of what is scrubbed anyway |
| `[agent.<name>]` | more `environment` for one agent, and `sandbox_profile`, the nono profile it gets instead of the workforce's |
| `[commits]` | `agent_signing`, `merge_signing` (section 10) |
| `[check]` | `max_timeout` |
| `[storage]` | `budget` and the rebuildable `caches` paths inside agent repositories (section 9) |
| `[prepare]` | `run`, the command that prepares each new agent repository before its agent starts, and its `timeout` |
| `[acp]` | `protocol`, the highest version of ACP spoken to the harnesses: `"v2"` (default) or `"v1"`; `[acp.harness.<name>]` for one harness |
| `[continue_within]` | by harness, how long after the agent last sent something its conversation is continued when its work comes back (section 9): a duration, or `"never"`. Defaults: `claude-code = "55m"`, `codex = "25m"`, every other harness `"never"` |
| `[notify]` | `command` (section 12) |
| `[permissions]` | `guidance` text for models and agents, and the `[[permissions.decider]]` chain |
| `[theme]` | colours of the CLI and dashboard, in git's colour syntax |

### The agent sandbox

wf confines nothing itself: the daemon runs every harness, judge, `[prepare]` command and check in
**nono** (https://nono.sh), as `[sandbox] kind = "nono"` says, which `wf sandbox init` writes. Without
`[sandbox]`, or with a nono that fails the probe, no session starts, and the inbox says so (above); there
is no silent fallback. `kind = "off"` runs agents with the principal's privileges, and then `allow` is
treated as `ask`. `kind = "external"` does so on a machine that is a sandbox itself (a container, a
virtual machine), and keeps `allow`.

**One sandbox, and not any.** Until 0.1 the machine config named a command of the principal's, usually a
script that `wf sandbox init` wrote for nono, which got what to allow in a file. That was to keep wf
independent of any sandbox and the rules the principal's to change. But nono was the only one wf came
with, and what this independence cost was a script that:

* was a copy on each machine, so that a fix in wf, also of a hole, reached no machine where the script was
  there already;
* was shell with `jq`, which had to look at the principal's profiles for what undoes a denial, and whose
  mistakes showed only once an agent started;
* had switches that were config, but neither checked nor documented as such.

So wf runs nono itself. What wf needs and denies is in its code (`wf-nono`, the only crate that knows
nono), and what the principal decides is in the machine config and in their nono profiles. Another sandbox
would be another `kind`, with keys of its own. Whoever wants one now runs wf in it, with `"external"`.

**The switches.** The keys of `[sandbox]` are what differs between machines and no profile can say, because
wf has to do something for it: `login_proxy`, `gpu`, `keychain`, `local_udp` and `isolate` (below). The
domains agents reach and the logins that are hidden are not among them: they are constants of wf, on top of
which a profile adds (`allow_domain`, `custom_credentials`) and takes away (`deny_domain`).

**The principal's profile.** Which domains and files agents reach on top is said in a nono profile of the
principal's. `[sandbox.profiles]` names one for each workforce by its id, and `default` for every other;
without either it is the principal's profile `default` if they have one. `sandbox_profile` of
`[agent.<name>]` is in place of the workforce's, not on top, so that it can also allow less. It holds
for the agent's sessions, their `[prepare]` and the agent as a judge. A check is of the workforce and
gets the workforce's.

nono would merge a profile with one of wf's, and then an inherited `bypass_protection`,
`platform_overrides` or `unsafe_macos_seatbelt_rules` undoes what wf denies. So wf reads the profile and
those it extends itself, and gives nono **one complete profile without `extends`**, written anew for
each run. It takes only the keys it knows: `$schema`, `meta`, `extends`, `groups`, `session_hooks`, all of
`filesystem`, and of `network` `allow_domain`, `deny_domain`, the lists of ports, `credentials` and
`custom_credentials`. Any other key, also one that a later nono adds, is refused by name, rather than
left out or handed on. `extends` names the principal's own profiles and `default`; one of a pack is refused,
as what it says can change without the principal.

**What wf denies.** Whatever a profile allows, a process in nono

* neither reads nor writes the device key, principal keys, the principal token and the directory of the
  machine config, with which an agent could sign as the device or the principal, have the daemon act for
  the principal, or turn its sandbox off; nor the directory of the login files (below);
* does not write git's global config, with which git would run the agent's code outside the sandbox,
  nor nono's config with the profiles, the program nono and the scripts of `session_hooks`.

Paths that are links are denied both as written and where they lead. A profile with a
`bypass_protection` for one of these paths is refused, as is one that lets agents write one, something in
it or a directory that holds it: whoever writes a directory can move it, and then read what was denied in
it under another name. The same is checked of what wf itself lets agents write.

**Faults are found before an agent starts.** A mistake in `[sandbox]` is one of the machine config, with
its line. One in a profile is a machine fault with the file and the key, as is a profile that is named but
not there, with the key that names it. `wf sandbox check` tries every profile the config names.

**Versions.** wf refuses a nono older than 0.84.0, which has known holes. A newer one than wf was tested
with is used if it passes the probe, so that an update of nono stops nobody's agents; `wf status` and
`wf sandbox check` say that wf was not tested with it.

**The probe.** Before anything runs in nono with a profile, and again when the version of nono,
`[sandbox]`, the profile or one it extends, what wf itself allows, or the harness changed, the daemon runs
`wf sandbox probe-inside` in it, as `wf sandbox check` does when asked. It has to
write its directory and its harness's, connect to the daemon, `fstat` its output (without which Python
prints nothing and Node aborts), have the output arrive in a log and its exit code come back; it must
not read a file in `<data>/keys`, write next to its directory, or connect to another Unix socket. A
direct connection past nono's proxy is tried and only reported. One that failed is tried again after
20 s, as what it needs may be installed meanwhile. The type of a nono to run in is only made by the
probe, so no code path starts a process in one that did not pass. The probe finds a sandbox that is not
set up right; it does not prove that it holds. A check that passed runs again when one of these changed.

A process in nono knows so by `NONO_CAP_FILE`, which nono sets; by this tests that need more skip
themselves. Agents are told with their brief how to find out why something is refused.

**What agents may do:**

* **Write:** the session's directory (its own repository, whole: `.git` included), the directory of the
  session's harness in wf's data directory, temporary files, and what the principal's profile allows.
  Nothing else: not the principal's home, whose caches and harness directories hold code the
  principal runs later, outside the sandbox (`npx` runs packages from `~/.npm/_npx`, `~/.bun/bin` is on
  the principal's `PATH`, `~/.cache` holds e.g. pre-commit's hook repositories, a harness runs the hooks
  and MCP servers of its settings), and no other part of `<data>`. The principal's repository is not
  writable.
* **Read:** system files, tool chains, `<data>/bin`, the git objects the repository borrows, git's
  global config and `/etc/gitconfig`, the log the output of a check or of `[prepare]` goes to, for
  `[prepare]` the check worktree, and what the profile allows.
* **Network:** model APIs, git hosts, package registries and the domains of the principal's profile; wf is
  asked about any other. Tests bind and reach local ports, and Unix sockets they make in the session's
  directory or in the agents' own `TMPDIR`, `/tmp/wf-agents-<uid>`, which is not the principal's, where
  sockets of other programs are; on macOS a local service that trusts any local caller is reachable from
  the sandbox. On Linux `isolate` says whether nono gives agents a localhost and a `/tmp` of their own:
  `"auto"` does where the machine lets it, which the probe tries, and otherwise they get ports 1024 to
  65535 of the shared one.
* **Commands:** none are denied: what holds is that no credentials are readable.
* **Logins:** of a login variable wf knows (the keys and tokens of Anthropic, OpenAI, Google, Mistral and
  OpenRouter) or a `custom_credentials` of the profile names, agents see a placeholder. The proxy of nono
  opens the TLS connection to the provider's host and puts the real value into its header, so an agent can
  use the login while it runs, but not take it along. It takes one login for each host, so a
  `custom_credentials` for a host wf has a login for is refused. The routes are not named after the
  provider: nono sets `<name>_BASE_URL`, and with `ANTHROPIC_BASE_URL` Claude Code takes nono for a
  gateway and leaves out beta features and the shared prompt cache. With `login_proxy = false` agents see
  the real values of the variables wf knows: for a principal whom the proxy costs too much, as it opens
  the TLS connections to the providers and refuses Codex's WebSocket, which delays its start by 10 s.
* **Keychain, GPU:** not without `keychain = true`, which on macOS opens all the login keychain holds, and
  `gpu = true`, which also opens the graphics driver to agents.
* **UDP:** none, unless `local_udp = true`, for tests of programs that talk over QUIC, as wf's
  own do with iroh. On macOS agents can then send UDP to localhost and open the `AF_ROUTE` socket, which
  shows them the interfaces and routes; UDP and TCP to other machines stay refused. nono has no key
  for this, so wf writes `unsafe_macos_seatbelt_rules` itself, and still refuses a profile of
  the principal's that has them. On Linux it changes nothing: nono refuses UDP and netlink with a seccomp
  filter, isolated or not. Its `sandbox_policy = "landlock"` leaves the filter out, but then UDP is open
  to every machine where agents are not isolated, and `io_uring` and `AF_VSOCK` are open where they are.

**Login files.** On macOS a process can read the environment of every other process of the principal's
but those of Apple's programs. So no login wf hides is in the environment of anything it starts: nono gets each in
a file in `~/.local/state/wf-logins`, which agents are denied. A `before` hook of wf's removes the files
before the agent starts, and then runs the principal's own `before` hook, as nono runs only one. wf
removes them too when nono fails, and the next start those of a run that was killed. They are not in
`/tmp`, which agents may write. A harness that is started again, such as for another conversation, gets new
ones. The environment of the daemon stays readable on macOS, and with it what `[environment] inherit`
passes on, so a login belongs under `set`. Every other variable the principal passes on is visible to
agents.

**Asking about a domain.** nono asks wf whether an agent may connect to a host nobody lists, through its
approval webhook, on a Unix socket that speaks HTTP/1.1:

* nono sends `POST /` with a JSON object, `{"request": {"capability_type": "network", "host":
  "docs.rs", "port": 443}}`, and says in the header `X-Nono-Timeout-Secs` how many seconds it waits;
  without it wf takes 10. Fields wf does not know are ignored.
* wf answers `{"decision": ...}` with a status of 200, 2 s before that time is up at the latest:
  `granted_session` and `denied_session` hold for this host and port until the session ends, so
  nono keeps them; `denied` refuses this one connection. A denial may have a `reason`. A
  request for something else than a host is `denied`, as is one that cannot be read, with a status
  of 400 or 405.
* nono refuses the connection when it gets no such answer: the daemon may be gone.

Each session has a socket of its own, which says who asks: `approvals/<session>.sock` beside the
daemon's, where no agent may write, as it could put its own in its place. It goes with the session. A
session whose socket cannot be made, such as for a path too long, runs without, and the daemon's log says so.
Who decides is in section 12. Checks, `[prepare]` and judges have no socket, as nobody waits for them:
they reach what wf and the profile list.

**Harnesses.** The harness wf starts in nono keeps its config, state and sessions in
`<data>/harness/<harness>`, shared by the agents of the machine, through its own variable:
`CLAUDE_CONFIG_DIR` (Claude Code), `CODEX_HOME` (Codex), `GEMINI_CLI_HOME` (Gemini CLI), and
`XDG_DATA_HOME`, `XDG_STATE_HOME` and `XDG_CACHE_HOME` below it (OpenCode). The principal's
settings, instructions, skills and MCP servers of the harness do not apply to agents; what one agent
writes into the shared settings (a hook, an MCP server) runs in the sessions of the others, in the
sandbox. The daemon sets `WF_DATA_DIR` in sessions, so that `wf` finds the data directory whatever
`XDG_DATA_HOME` the harness has. On macOS Claude Code also gets `CLAUDE_SECURESTORAGE_CONFIG_DIR`
empty, with which it keeps using the keychain item of the principal's login, if the sandbox lets it
read the keychain; the variable is not documented by Claude Code. Every other login is not found
from wf's directory (Claude Code on Linux, Codex, Gemini CLI, OpenCode's OAuth providers): the
principal sets an API key or token (`CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY`,
`GEMINI_API_KEY`, a provider's key), or sets the harness's variable to their own directory and has
their nono profile let agents write it. A harness that reports at start that it needs a login ends the
session with an error that names both, unless the machine config already moves the harness's
directory.

**Caches.** wf sets none. The tools an agent runs (cargo, npm, bun, uv, pre-commit) cannot write
their caches in the principal's home; the principal gives agents caches of their own through
`[environment] set` and their nono profile, apart from the principal's own caches.

`wf` in a session reads no key: the daemon signs what it writes.

**Remaining gaps:** what the principal lets agents write can hold code they run later, outside the
sandbox: their own directory of a harness, given to agents for their login, holds its settings with
hooks and MCP servers; a cache the principal's own tools read holds what an agent put there. Which of
these agents need is the principal's call, not a default. The macOS login keychain, which Claude Code
keeps its login in, holds the secrets of other programs too, so agents do not read it by default. In nono on Linux an agent can signal the principal's processes, the daemon included.

**What can outlive a session** (section 9): its processes are found by the mark in their
environment, and on macOS an orphan of an Apple program by its directory, so

* on Linux, a process that cleared its environment (`env -i`) escapes, and so does one started
  through something outside the session, such as `systemd-run --user` (on Linux a cgroup per
  session would be a mark nothing escapes);
* on macOS, an orphaned Apple program whose working directory is outside the session's directory
  escapes, such as one in a worktree the agent added elsewhere (4 of the 16 `yes` of 2026-10-21
  ran in `/private/tmp/wf-main-compare`) or in `mkdir /tmp/x && cd /tmp/x && yes &`, as does one
  whose working directory macOS does not give, and anything `launchd` starts for the session
  (`open`, `launchctl`);
* on macOS, an orphaned Apple program the principal started inside an agent's session directory
  while that session was live is stopped with the session;
* a process that `KILL` does not end (uninterruptible sleep on a mount that hangs) runs on, named
  in the daemon log.

**Repository maintenance** (`gc`, `pack-refs`, repacking) in the agent's repository is the agent's
own business and changes nothing the import relies on. The git the daemon runs in the principal's
repository (merges, commits of the merge, imports) keeps the default `maintenance.auto` off, as
the daemon never packs or prunes it itself; the principal's own git does as it always does.

### Environment

An agent's environment is only: what wf sets (`WF_SESSION`, `WF_SESSION_TOKEN`, `WF_WORKFORCE`,
`WF_DATA_DIR`, `WF_DAEMON_SOCKET`, `PATH` with `<data>/bin` first, `GIT_AUTHOR_NAME`, `GIT_COMMITTER_NAME`, signing
through `GIT_CONFIG_*`, and in nono the variables that give the harness its directory; with `attribution = "principal"` a work session has the principal's name and
email in the git variables, and other sessions have neither); what every program expects (`HOME`, `USER`, `LOGNAME`,
`SHELL`, `TMPDIR`, `LANG`, `LC_ALL`, `LC_CTYPE`, `XDG_*_HOME`); and what the machine config inherits or sets, for
all agents or one (the agent's value wins). wf's own variables cannot be set or inherited there; the
variables of the harness's directory can, and replace wf's, whether set or inherited (an inherited
one the daemon does not have is then unset, and the harness uses its default), which is how the
principal hands an agent their own login. A variable allows nothing in the sandbox by itself: a
directory to write to also goes in the nono profile.

`wf` in a session finds the data directory through `WF_DATA_DIR` and the daemon that started it
through `WF_DAEMON_SOCKET`, wherever its socket is (`$XDG_RUNTIME_DIR/workforce/daemon.sock` when
the daemon has a runtime directory, the data directory otherwise); a session is not given
`XDG_RUNTIME_DIR`. A `wf` with `WF_SESSION_TOKEN` whose daemon does not answer fails at once, saying
so: it never opens the store itself.

### Scrubbing

Transcripts are open to every member and the log is for good, so the daemon scrubs keys and personal
data before it writes either. Each is replaced by just its kind, in capitals with `_` between words:
`[EMAIL]`, `[GITHUB_TOKEN]`, or the name of the variable a known value is from, `[DEPLOY_KEY]`.
`wf-scrub` finds, in this order, which decides the kind where two overlap:

1. **Known values**: those of the variables the machine config gives any agent of the machine, unless
   named in `not_secret`, and the session's `WF_SESSION_TOKEN`. Exactly, escaped in JSON, in base64
   (also within a longer text), hex and URL encoding, and each line of a value of several. Values
   under 8 characters are left out, as they are in every text.
2. **Patterns** of `[[scrub.pattern]]`, whose `kind` is written the same way: `customer number` as
   `[CUSTOMER_NUMBER]`.
3. **Known forms**: the rules of gitleaks, vendored as its own config file
   (`crates/wf-scrub/rules/gitleaks.toml`) with keywords, entropy limits and allowlists. Left out are
   `generic-api-key`, which takes hashes and ids for keys, and the rules that need the path of a
   file. On top: private keys that are cut, numbered or escaped, passwords and tokens in URLs, and
   `Authorization` headers.
4. **Personal data with a form**: e-mail addresses, except the reserved domains, `git@` and
   `noreply@`, and those the history of `<wf>/git` has published (authors, committers, co-authors,
   `user.email`).

What `exceptions` match whole stays, except known values. A key without a known form and names in
prose are not found; the guide says so.

* **Transcripts** are scrubbed line by line as they are written, by `wf-harness`: every string of a
  message, a terminal's output in its base64. Ids, states and choices of ACP by which wf reads a
  transcript (`toolCallId`, `status`, `model`, ...) stay, so counting usage and showing it work on
  the scrubbed one. Resuming uses the session record, not the transcript. Text that comes in chunks
  is held back until its line is whole, or something else happens in the session, as a chunk can cut
  a key in two; an unfinished private key is held back up to 64 KiB. A line says what was scrubbed
  from it, by the same names: `"scrubbed": {"EMAIL": 1}`.
* **The log**: the texts an agent writes (comments, notes, reports, items, holds) and those the
  daemon writes for it or quotes from a check. The transcript notes what was scrubbed from an event
  as an entry by wf, `{"wrote": <event>}` with its `scrubbed`. What a principal writes stays.
* **Not scrubbed**: commits and snapshots, which are the work; transcripts and events from before.
* `wf session show` adds up the counts of the transcript, on the device that has it.
* A session keeps the scrubber it started with, as its agent keeps the environment. What the daemon
  writes by itself uses the config of now, or the last one that could be read.

### Transcripts and planned secrets (M3.1, M7)

* `wf` brokers secrets, it does not store them: sources such as `secretspec.toml`, 1Password `op://`
  references and the system keyring; values are injected into the harness environment and kept in
  memory only.
  *Planned.* Its values become known values to scrub (above).
* Transcripts are never synced. A principal follows a session of another device, their own or another
  member's, by asking that device for its transcript (`wf/query/3`, section 14); the asker keeps a
  copy as a cache. A device answers every bound device and no other: members trust each other, and
  transcripts are open to all of them (section 5), scrubbed as they were written. A per-workforce `publish = none | redacted | full`
  is for stage 4 only (M7), when participants are not trusted.
* What a session used is in the log, so that every device has it: the daemon of the device that ran
  the session counts it from the transcript once the session ended and its harness closed, and
  writes it as a `SessionUsage` (section 6). At start, it counts its ended sessions that have a
  transcript and no count, or a count of an older `counting`: those that ended before counting
  was, or while their daemon was stopped. What is counted, from the ACP lines:
  * **Turns**, each from its prompt to its end: in v1 the response to the prompt; in v2 the `idle`
    `state_update` of the prompted session, as the response only accepts the prompt unless it is an
    error. A prompt sent during a turn belongs to that turn and starts none. A v2 agent also takes
    up a turn by itself, as once background work completes: a `running` state of the session the
    connection prompted last, outside a turn, starts a turn of its own, counted as a prompted one,
    which the next `idle` of that session ends. A subagent's states, with its own `sessionId`, start
    and end no turn, and an `idle` outside a turn, as a resumed session sends, counts for nothing;
    so does a `running` before the first prompt of a connection.
  * **Tokens**, from the end of each turn (the response, or the `idle` update), as the harness
    reports them: Claude's
    `_meta.quota.model_usage`, which lists every model (the `usage` of ACP leaves out side models
    such as haiku), then `usage`, then `_meta.quota.token_count` (Gemini), both without a model.
    Codex reports none. opencode reports only the last model request of a turn, an undercount, so
    its tokens count as not reported. A turn that reports none, or has no end, counts in
    `turns_without_tokens`.
  * **Cost**, from `usage_update`, which says what the connection cost so far: it starts from zero
    when a resume starts a new agent process, so a session's cost is the sum of the last cost of
    each connection. It is the harness's own figure, stored as reported and never computed from a
    price table: Claude's is Claude Code's estimate at list price, not what a subscription pays. A
    turn after which no cost came counts in `turns_without_cost`, so stats can say for how many
    turns the cost is known.
  * **Turn time**, from each prompt to its end: the time the agent worked, apart from the
    session's wall clock. A turn left without an end ends at the last line of its
    connection that is no snapshot, as the next daemon may take one long after (section 10).
  * **Tool calls**, and those that ended `failed` or were denied.
  * **Tool time**, written as a `SessionTime` from the same pass and with the same `counting`: each
    tool call, a subagent's too, runs from the first line of its id that brings its whole input
    (Claude's `tool_call` comes while the model still writes it, with an empty `rawInput`, and the
    input in an update; v2 has only `tool_call_update`, the first of an id starting it) to the update
    that says it `completed` or `failed`, within its turn; a call without an end ends with its
    turn. `total_ms` is the union of the calls, so calls at the same time count once; `by_kind`,
    per ACP kind, and `by_command`, per command of `execute` calls, are each a union of their own
    calls, so together they can be more than `total_ms`. A command's key is the program of each
    command in it, with the subcommand for `cargo` and `wf` (`cargo test`, `wf work submit`),
    joined by the operators between them (`cargo fmt && cargo test`), as no line says how long each
    part of a chain ran. The shell's grammar names nothing: `for c in a b; do cargo test -p $c;
    done` is `cargo test`. A program that runs another (`env`, `timeout`, `time`, `nice`, ...)
    counts as that one, past its own options and assignments, and as itself when it runs none.
    Arguments never go into a key; left out are variable assignments, the commands a pipeline sends
    its output to, the text of a here document, comments, what a `$(...)` in an argument runs (one
    that gives a variable its value counts), and a key that repeats the one before. Builtins that
    only prepare the shell (`cd`, `export`, `unset`, `set`, ...) are left out too, unless the
    command runs nothing else, so that its time has a name. The model's time, the rest of the turn,
    is not stored.
  * A count of an older `counting`, or a session with a `SessionUsage` and no `SessionTime`, is
    counted again at start; only what differs from the log is written.
* Real isolation of donor agents is OS-level, beyond what ACP routes through the client (M7).

## 14. Connectivity

### Creating

`wf init --name <name> [--handle] [--device-name]` inside a git clone writes genesis with the default
policy and the principal as founder (handle `$USER` by default), a fresh principal key, a
`DeviceProfile` (host name; hardware `os:…, arch:…`) and `.workforce.toml`. It lists the harnesses
found on `PATH` with the `wf agent add` command for each, and defines no agent; `wf init -i` asks for
the name and which agents to define. With `--without-trace` the policy starts with `attribution =
"principal"`, `landing = "commits"` and `task_reference = "omitted"` (section 10); it is refused where
`merge_signing = "device"`, as applying such a policy is. The CLI keeps what is the principal's (the dialog, the principal
key, signing the `Genesis`, `.workforce.toml`); the device wraps the genesis, writes the log and makes
wf's repository. When a daemon runs, it does that part (`Request::Found`) and serves the workforce at
once; otherwise the CLI does it with the device key. Outside a git repository it warns: wf's repository
is empty then, and agents have no code until the target is pushed to it.

### Joining

```
wf invite device [--expires 24h]                # on a machine with the principal key; prints wfi2...
wf invite member <handle> [--expires 24h]       # owners: a new member, a principal of their own
wf invite member <handle|key> --replace [--expires 24h]   # owners: a new key for this member
wf join <code> [--name] [--max-sessions] [--agent NAME=N] [--hardware]   # on the new machine, in a clone
```

A device invite adds a device of the inviting principal; a member invite adds a principal, with the
handle the owner gave it, and their first device. Steps 1 to 4 hold for both; what differs for a
member is at the end.

1. The code carries the workforce id, the id of the `InviteCreated` event, the invite secret key and
   the endpoint ids of the inviting device and other devices of the principal. Long codes, no
   rendezvous infrastructure. It ends with a checksum (the first 4 bytes of the payload's BLAKE3
   hash), so a mistyped code is refused before anything is done with it, and starts with `wfi` and
   the version of this format, which goes up whenever the format changes (`2`: the checksum).
2. **Invites are self-authorizing.** The principal signs `InviteCreated{kind, invite key, expires}`.
   The joiner writes `DeviceBound`, as the first event of its feed unless it was in the workforce before, with the invite among its deps and
   a proof by the invite key over its own device key. Any peer verifies it offline; no owner needs to
   be online, the new device never sees the principal key, and nothing in the log could bind another
   device.
3. **Expiry and single use are enforced by the member serving `wf/join/2`**, not by admission: they
   need a clock and coordination, and admission must depend on neither. The member reserves an invite
   for the first device that proves it (in memory). A leaked code redeemed through two members that
   cannot see each other binds both devices, on every peer alike, and both are flagged; the fix is
   `wf device remove` for the one that does not belong.
4. The joiner receives the log, writes `DeviceBound` and its `DeviceProfile`, and pushes them back on
   the same stream. Joining is idempotent for the same device, and goes through the daemon when one
   runs. `wf join` writes `.workforce.toml` only once it joined, so a join that failed can be
   repeated in the same directory, with this invite or another.

**A member invite** names the new member's handle: `wf invite member` refuses a handle that a member
or another open member invite in the inviter's state has. Joining with it, `wf join` generates a
principal key for the new member and keeps it at `<wf>/principal.key`, then writes `MemberJoined`
instead of `DeviceBound`: the same proof by the invite key, and the new
principal's signature over the invite and the device. The CLI keeps the principal key and signs that
statement, as for the genesis at `wf init` (section 14, Creating). The new member then defines
agents and invites their other devices as any member does; their sessions, comments and verdicts are
theirs, and their devices sync and merge like the owner's.

A leaked member invite redeemed twice through members that cannot see each other makes two members
with one handle, on every peer alike: `wf members` flags both, a mention of the handle resolves to
neither, and the fix is `wf members remove <key>` for the one who does not belong. One principal key joining twice, through two invites
or two devices at once, is one member: its first `MemberJoined` by `(hlc, id)` gives the handle, and
the others bind their devices to it.

**A replacement invite** (section 5, Replacing a member's key) comes from `wf invite member @bob --replace`. It
does what `wf members remove` does first (syncs, says what follows, asks at a terminal and writes the
removal), unless that member is removed already, and then writes the invite and prints its code. `--json` has
the removal as `removed`. It refuses the founder's key, a handle that two members share, a caller who is
no owner and an agent session. If the code leaks, the fix is that of a leaked member invite: `wf members
remove <key>` for the one who does not belong, and the other one goes on as the member.

**A machine that was in the workforce before** joins with the same command, once it knows that it was
removed; until then it is told to run `wf sync`. The join learns only from the log whose device it becomes,
so a new principal key waits in `keys/<wf>.joining.key` in the data directory. When the join is
done, the new key moves to `<wf>/principal.key` if the invite was for a member, and is deleted otherwise. A key
of somebody else that was there is not deleted but set aside, as `keys/<wf>.<short key>.key`. Sandboxes
deny all of `keys/`.

*Planned:* an interactive join that offers to host agents and install a service,
mDNS for LAN-only use.

### Removing

`wf device remove <device>` writes the `DeviceRemoved` of section 5, on a machine with the principal
key. It refuses the machine it runs on, one the caller may not remove (section 5), and one that is removed
already.

1. It syncs with every device it reaches, the one to be removed too: what the removal has seen of its
   work counts, and the rest is void.
2. It says what follows: the sessions that end, whether the machine synced, which other devices did
   not and so serve it until they do, and that whoever has a copy of the principal key can add
   machines again, with what helps then: replacing the member's key, or a fork for the founder's. At a terminal it asks; elsewhere it goes on, and
   `--json` has the same in fields (`ended_sessions`, `not_synced`, `unreached`, `key_warning`).
3. It writes the event. A daemon announces it as any write; without one the command syncs once more
   with the devices it reached.

A machine that was removed joins again only with an invite made after the removal (section 5). Until then `wf device list`, `wf status` and
the dashboard list it last, as removed, by whom, and how many of its events are void.

`wf members remove <member>` writes the `MemberRemoved` of section 5 in the same three steps, for an
owner; an agent session cannot run it. The member is named by handle or by the start of their key, which tells two with one handle
apart. Before it asks, it also says how many blockers move to the owners, and what stays open to the
member because wf does not control it (`stays_open`): the origin, logins shared with them, and what is on their
machines already. `--json` has `devices`, `ended_sessions`, `blockers_for_owners`, `not_synced` (their
machines that did not sync), `unreached` (those of others) and `stays_open`. `wf members` and the
dashboard list a removed member last, with who removed them and when. A key that was replaced is not
listed as a removed member but with the member it belongs to (`replaced_keys`).

### Sync

* **`wf/sync/3`**: the initiator opens a workforce; both sides exchange version vectors
  `{author → (max seq, tips)}` (tips for equivocated feeds); each streams what the other lacks, in
  `(hlc, id)` order, in frames of at most 256 events and 8 MiB; then missing parents and wanted history are fetched by id, answered in `Have` frames and an `EndOfHave`.
  One side writes at a time. A peer that neither sends nor accepts a byte for 30 s ends the session, and `Open`, `Versions`, wants and the join messages have small size limits. An event of more than 1 MiB is refused at admission, so every event fits a frame. The ALPN is bumped whenever the message format changes (`2`: `EndOfWants` replaced an empty `Want`; `3`: `Have` is ended by `EndOfHave`), so mismatched peers refuse at the handshake, and the dialing one says that the other runs another version of wf.
* **`wf/git/1`**: git objects, by `git upload-pack` over the stream (section 10). The initiator
  sends one frame naming the workforce, and from then on the stream carries what `git fetch` and
  `git upload-pack` say to each other; wf only moves the bytes. Members only (`403` otherwise); a
  node that serves no repository answers `404`, and one already serving the device four fetches
  `429`. Neither side waits more than 30 s of silence.
* **`wf/query/3`**: a device asks another for what only it has, read from its current state and
  changing and storing nothing: the live diff of a task, which only the device with its branch and
  agent repository has, and the transcript of a session, which only its device writes. One request,
  one answer of the type the request names. `Query::Diff { workforce, item, since }` (the head commit and
  snapshot the asker last saw) is answered with a `DiffAnswer`: `Unchanged` (the work is still at `since`, so polling
  is one small frame), `Work` (the target, the head commit and its diff against the target as git prints it), `NotHere` (no
  branch or agent repository of the task on this device) or `TooLarge` (the work does not fit the answer,
  told apart from a broken connection). A request is at most 1 KiB, an answer at most
  32 MiB, and a peer silent for 30 s ends the exchange. `Work` also carries the diff of the
  session's latest snapshot against the head, the uncommitted part, with the tree of the snapshot.
  `Query::Snapshot { workforce, item, at }` is answered with the work at the snapshot a comment shows,
  as a `DiffAnswer` whose `Work` has the snapshot's head against the target and the snapshot against
  the head (`NotHere` on a device without it). `at` names the snapshot as the log does, since only
  the session's device has its transcript: `Taken { session, comment }`, recorded at the session's
  own comment, or `Parked { session, blocker }`, the last one the session recorded from its blocker
  on before it was prompted again; the asker picks it from the log (`State::comment_snapshot`).
  `Query::Changes { workforce, item, session, against, snapshot }` is answered with a
  `ChangesAnswer`: `Changes` (the diff of the snapshot against `against`, as git prints it),
  `NotHere` (the session's transcript records no such snapshot with what it changed against
  `against`) or `TooLarge`; the asker takes both trees from the snapshot's entry in the transcript
  (section 10). The daemon reads what is uncommitted only through
  snapshots (section 10), never by running git with the agent repository's `.git`. A live view
  is asked of one device and never stored or synced; iroh-docs would replicate every snapshot to
  every replica whether anyone looks. `Query::Transcript { workforce, session, from }` is answered
  with a `TranscriptAnswer`: `Part` (the bytes after byte `from`, at most 1 MiB; more may follow),
  `Last` (the session ended and these are the last bytes, maybe none) or `NotHere` (the session is
  not one of the answering device, which answers only for its own). The device reads whether the
  session ended before it reads the transcript, so `Last` is never early. The asking daemon keeps a
  copy while someone follows the session (`wf session watch`, the dashboard, `wf blame`): each follow
  call keeps it followed for 10 s more, and meanwhile it asks for what follows the end of the copy
  every second, at once while parts come full, and backing off up to 30 s while the device cannot
  be reached. It stops once the copy is complete. Copies live in `<workforce>/transcript-copies/`,
  apart from the transcripts of this device's sessions. They are a cache: the end of the copy is
  where the next request starts, so one that is removed is fetched again from the start.
* **Gossip** on a topic derived from the workforce id announces a digest of each device's heads after
  writes and every 60 s; a digest that differs from its own makes a device sync with that peer. One
  task per peer device syncs on announcements and every 60 s, backing off from 5 s to 5 minutes.
  Each announcement carries the device key, the digest and the time (seconds since the epoch),
  signed by the device key under the `wf/heads/1` domain over the topic, the digest and the time. A
  receiver drops an announcement whose signature does not hold, whose time is more than 5 minutes
  from its own, or whose device is not bound in the workforce of that topic; this is why presence
  ("last seen", kept in memory) can be trusted.
* **Members only**: each protocol handler rejects endpoints that are not bound devices of a workforce
  the node serves; sync checks again once the workforce is named. Join is open, and checks the invite.
* **A removed device is refused on every protocol**, sync, git, query and join, by each device that
  knows of the removal, and its gossip announcements are dropped. A join answers so; the others close the connection with code
  410 and the signed `DeviceRemoved` or `MemberRemoved` as the reason, since the removed device can no longer learn of
  it from the log. It checks the signature, that its principal or an owner it knows of signed it, and that its
  own log does not hold that removal as void, and then keeps it in `<wf>/removal`. From then on it
  stops its sessions, starts none and dials nobody by itself; `wf status` there says who removed it,
  and `wf sync` asks once more, or `wf join` with a new invite brings it back. What is on its disk stays. No device dials a removed one. A device that has not heard of the removal
  serves it until it syncs; what it writes meanwhile is void, but it can read on.
* **The network is off until it is needed.** A daemon starts no endpoint and no gossip for a
  workforce with one device and no open invite; `wf invite` turns it on.
* `wf sync` syncs once without a daemon (`--serve` keeps listening), and says for each device whether
  the connection was direct or relayed when the sync ended (`route` in `--json`). `--relay <url>` replaces n0's
  public relays; address lookup is n0's.
* *Not tested yet:* real NATs and relay fallback.

### iroh

| Need | Piece |
|---|---|
| connectivity, NAT traversal, relays, encryption | `iroh` endpoint, dialed by `EndpointId` |
| announce heads | `iroh-gossip` (digests only; events go over `wf/sync/3`) |
| git objects | `git upload-pack` over an iroh stream (`wf/git/1`) |
| large artifacts (*Planned*: attachments) | `iroh-blobs` |

**Not iroh-docs:** it is a mutable key-value store, not a log. Each `(author, key)` keeps only its
latest value by wall clock, and a write removes the author's older entries under a prefix, so a device
could erase its own events on every replica. That breaks the append-only log, equivocation evidence
and admission against the causal past. Its namespace secret is a bearer credential shared by every
writer. A state-based model on it would be simpler but gives up history, offline authorization and
causal conflict resolution (P3, P4, P6, P9), while removing only `wf/sync/3`. We write sync ourselves,
which also keeps the log independent of transport. Keep the shape compatible with Willow ideas (author
as subspace, `kind/id` as path) in case that matures.

Built by us on top: authorization, members-only gossip, ordering, and (*Planned*) compaction, search
and blob access control.

## 15. Policy

The policy is TOML text in the log, signed by an owner's principal key (`PolicySet`), so every machine
follows the same one. A copy in the repository has no effect. `wf policy show | edit | apply <file>`;
`edit` and `apply` need the principal key. The default is `crates/wf-core/src/default_policy.toml`,
reproduced in `docs/guide/policy.md`.

The policy is the latest readable one by stamp, from the genesis or a `PolicySet`; one this version
cannot read is flagged, and the one before it runs. A `PolicySet` names the `hlc` of its own event, so
an old owner-signed policy written into a new event is refused and cannot roll the policy back.

| Key | Holds |
|---|---|
| `default_agent` | the agent `wf session start` uses without `--agent` |
| `[tasks]` | what every task has unless it names its own: `review` (`manual`), `recovery` (`standard`) (section 8) |
| `[[review]]` | `name`, `steps`: `{ name, requires, instructions }`, `"principal"` or a list of them that run at once, `max_rounds` (optional, positive; section 10) |
| `[[recovery]]` | `name`, `steps`: `"retry"`, `{ agent = { requires = [...] } }` or `"principal"` (section 9) |
| `[merge]` | `mode`: `"local"` (default) or `"origin"`, `target` (default `main`), `requires`: what the hardware of a device must offer for it to merge (default none: any device; section 10) |
| `[merge]`, in both modes | `landing`: `"merge"` (default), `"commits"` or `"squash"`, what the target gets; `task_reference`: `"included"` (default), `"omitted"` or `"trailer"`, whether and where the history names the task (section 10) |
| `[commits]` | `attribution`: `"agent"` (default) or `"principal"`, whose name commits have (section 10) |
| `[merge]`, `mode = "origin"` only | `repository`: the origin's, as git reaches it (a URL or `git@host:owner/repo.git`; required, not empty, no whitespace, no leading `-`), `auto_merge` (default `false`): whether wf turns on the origin's auto-merge for its pull requests |
| `[[merge.check]]` | `name` (unique), `run` (argv, no shell, not empty), `timeout` (default 30m); in both modes |
| `[claims]` | `lease` (default and least `3m`): how long a device may be silent before its claims can be taken over (section 9) |

Validation: level and check names are unique, and `default` is reserved; `[tasks]` names existing
levels; `landing`, `task_reference` and `attribution` go together in every combination; `[types]` is
refused, pointing to `[tasks]`, and `[lanes]` and the `lane` of `[tasks]` are, pointing to the roles
of agents; `repository` and `auto_merge` only with `mode = "origin"`, which needs `repository`. A
policy that does not parse is refused when written, and flagged if it arrives (section 6).

Checks are the one place the policy names programs. They run what the branch contains, as agents
already do, in the environment and `[sandbox]` the machine config gives agents, at submission and at
the merge alike, so each machine's principal decides what they may do. Being in the policy puts them
out of reach of the work they check.

*Planned:* `[compaction] after` (M6),
`[[merge.after]]` and `[merge] after_device` (M3.1, section 10; a policy that names them is refused
until then),
`[transcripts] publish` (M7), `[governance]` (advisory, M7), `wf policy diff`. *Open:* whether
`default_agent`, a convenience of one principal, belongs in the machine config instead.

## 16. CLI

```
wf [--open <id>]                                    # the dashboard at a terminal; piped, the help
wf init | status [--refold] | stats [agents | tasks] | members | log [--follow] [<id>] | export | import [--resign [--other-devices-stopped]] <file>
wf rename <name>                                    # owners
wf owner add | remove <member>                      # the founder
wf policy show | edit | apply <file> | preset <barebones|simple|automated>
wf task add [--open | --draft] [--bundle <bundle>] [--target <branch>] [--depends-on <task>]... | list [--sort priority|created|merged|state] [--group-by bundle|state|readiness|label|priority] | search <word>... | show | edit | link | check | archive | unarchive | diff | checkout | path
wf task edit <task> [--target <branch> | --no-target]       # as wf bundle edit; and the flags of add
wf task open | draft | review | done | cancel <task>...     # [--note]
wf bundle add [--draft] [--target <branch>] | list | show | edit | archive | unarchive
wf bundle open | draft | done | cancel <bundle>             # [--note]
wf hold [--device [<device>]] [--note <text>] [--stop] | resume [--device [<device>]]
wf comment <id> [<text>] [--block | --request-change] [--resolve <c>... | --resolve-blockers |
           --resolve-change-requests] [--step <n> [--done]]
wf mentions <@handle | @handle/agent> | mentions read <id> [--up-to <comment>]
wf review <task> --approve | --request-changes | --escalate [--note]
wf check [<name>...]
wf blame <file>:<line> | <commit>
wf inbox | inbox read <id>...
wf agent add | list | show | edit | remove;  wf harness models <harness>
wf target adopt <commit> [--target <branch>]
wf session start [--step <name>] [--watch] | list [--live] | show | stop [--note <text>] | watch | allow | deny
wf work brief | submit | release                            # agents, inside a session
wf permissions test [--command <cmd>]
wf sandbox init | check
wf daemon start | stop | restart | status | log | run
wf sync [--serve] | invite device | invite member <handle> [--replace] | join <code> | device list | edit | remove <device> | allowed-signers
wf members | members remove <member>                 # remove: an owner
wf fork [--exclude <device|@member|member key>]... [--new-principal] [--name <name>] | fork accept <id> | fork list
```

* **Ids** print as 6 characters of base32 for items (any unique prefix of at least 4 is accepted,
  with or without `#`) and 4 for comments. Missing item or session arguments open a picker at a
  terminal; a missing text opens `$EDITOR`.
* **Errors** go to stderr as plain text: what is wrong on the first line, then, each on lines of its
  own, the causes that do not fit on it, the workforce when the error is about reading it, and what
  to do. What to do is kept apart from the message by type (`Remedy`), also in what the daemon answers,
  so the dashboard shows it on its own lines too and a log line ends with it.
* **`wf task search <word>...`** finds tasks by text with a plain scan of the folded state and the
  comment texts read from the log, no index. Matching is case-insensitive; every word must occur
  somewhere in the task (title, body or comment texts together), and a task id or its start,
  however short, with or without `#`, counts as an occurrence. It takes the filters of `task list`
  (`--state`, `--label`, `--priority`, `--ready`, `--for`, `--blocked`, `--held`, `--unstaffed`,
  `--stranded`, `--bundle`, `--archived`). Tasks named by an id come first, then those with a word in the title, then in the
  body, then only in comments; within each the order of `task list`. The text output is the list row
  with one line under it per field that matched (`body: …`, or the comment's author), the words
  highlighted. `--json` gives, per task, `task` (the list summary) and `matches`: each with `field`
  (`title`, `body`, `comment`), `comment` and `by` for a comment, `text` (the first line of the field
  with a word in it, cropped) and `highlights` (byte ranges in `text`). The matching is
  `wf_core::search`, a pure function over `State` that the dashboard shares; hybrid search (section
  11, M4) can replace what is behind it without changing the command or the shape.
* **`wf blame <file>:<line>`** tells why a line of the checkout is there, the short answer first: its
  commit and the task that brought it in; the reports and the note of the session that wrote it; the
  passage of the transcript where it was written, which is what the agent said around that block of
  tool calls, and the command that opens it there (`wf session watch <session> --at <snapshot>`). It
  is computed when asked, and nothing of it goes into the log.
  * **The task:** `git blame -w` names the commit, and the merges the log records name the task
    whose merge brought it into a target: the one that has the commit in `commit`, and not in
    `onto`, where the target was before. So it is found whether the work landed as a merge commit,
    as its commits or squashed, and no message has to name the task. Every branch that work goes or
    went into is searched, not only the policy's target. Where several have the commit, the earliest
    merge of a task counts, as later ones only carried it on; but a commit made on a target itself
    is told by that target, not by a task that took it into another. Where the log has no `onto`, a
    merge commit went onto its first parent; of a pull request the origin rebased, the log names the
    last commit alone, and the ones before it are matched by author, time and subject with the work
    that was reviewed. A commit that is in no target is looked for on the branches of the tasks.
  * **The block:** commits are rebased at submission, so it is found by the text of the line, not by
    commit id: from the newest snapshot of the task's work sessions back, the block from which on
    the line is there. White space does not count, a line moved within its file is not written
    again, and renames of the file are followed. Where the file has the text more than once, the
    lines around it choose the block, and the answer says it is likely.
  * **Of a commit:** `wf blame <commit>` tells the same of a commit, for code that is no longer
    there: the task it came from, and the reports of the task's work sessions that began before it
    was merged. It takes what git takes for a commit, in the checkout first and then in wf's
    repository. There is no line to look for, so it shows no passage. `--json` has `commit`,
    `origin`, `task` and `sessions`, as for a line.
  * **Where it ends, it says why:** not committed yet; made outside wf; changed by the merge itself;
    maybe a rebased commit, without the reviewed work to compare it with; and per session searched,
    that no snapshot brought the line in, that it has no snapshots, that they left the file out, or
    that its device did not answer or has no transcript. What is known up to there is still shown.
  * **It runs no program of the checkout,** so an agent may use it without asking (section
    [Permission requests](#permission-requests)): git runs without the clean filters, `textconv`,
    fsmonitor and signature program that the config and `.gitattributes` there name, and fetches
    nothing a partial clone misses. So a file is compared as it is on disk, and in a partial clone
    a line whose history is not there is an error.
  * **In a session** it works too: transcripts and snapshots of this device are read from disk, and
    the daemon asks for those of another device on behalf of a session as it does for the principal,
    as transcripts are open to every member (section 13).
* **`wf task show`** says, while the task's approved work is in the merge of the daemon (Where a
  merge is, section 10), where it is, under the status line: `merging: checks running · test (2 of
  4), 2m`, `merging: queued behind #abc123`, `merging: checks wait for a submission's checks, 1m`,
  `merging: checks running · test on the target alone, 3m` or `merging: making the merge`. `--json`
  has it as `merging` (`step`: `queued` with `behind`, `merging`, `awaiting_checks` with `for_ms`,
  `checking` with `check`, `number`, `of` and `for_ms`, `at_origin` with `url`, `waits_for`,
  `waits_on_you` and `auto_merge_refused` (`merging: waits at origin · a review is required · <url>`), `checking_target` with `check` and
  `for_ms`), null otherwise. Without a daemon nothing merges, and there is no line.
* **`wf task add` and `edit`** without flags open a draft in `$EDITOR`: TOML front matter between
  `+++` fences (`title`, `priority`, `labels`, `requires`, `review`, `recovery`, `bundle`, `target`;
  and for new tasks `depends_on` and a commented `state = "open"`, without which the task is a draft), then the body verbatim. Unknown keys are refused. State
  changes only through the verbs. Only what differs from the draft as it was opened is applied, so what
  was changed elsewhere while it was written stays; the drafts of bundles do the same.
* **`wf agent add`** without `--harness` and **`wf agent edit`** without flags open such a draft too, at a
  terminal: `harness`, `model`, `capabilities`, `roles`, `start`, `permissions`, `nudges`,
  `park_timeout`, `background_limit`, `max_duration`, for a new agent also `name`, then the
  instructions. As `AgentDefined` carries the whole definition, only the fields that differ from the
  draft as it was opened are applied, onto the agent as it is when the draft is saved; when that
  changes nothing, no event is written. The changed fields are checked as the flags are.
* **`wf inbox`** lists what waits on the principal: `blocker`, `principal_review`, `recovery`, `mention` (a comment that
  mentions the principal, section 8), `draft` (a task or a bundle an agent's session created as a draft, until a
  principal opens, edits, comments on, moves or links it, or its principal marks it read; showing it is
  neither; a draft task in a draft bundle of an agent waits as the bundle, section 8),
  `permission`, `machine_fault`, `lost_push`, `unrelated_target`,
  `missing_target` (a branch that tasks have as their target and that is not there; section 10), `rewritten_origin`,
  `at_origin` (a pull request that waits on the principal at the origin, with its `url`; section 10)
  and `cannot_merge` (approved work this device could not merge, with why and when it is tried
  again; section 10),
  each with the command that answers it. With several members, each sees what waits on them: what
  waits on *a* principal waits on every member (`principal_review`, `recovery`), what
  names one waits on that one (a `blocker` on the principal it waits on, a `mention` on the principal
  it mentions, a `draft` on the principal of the agent that created it), and what a daemon keeps
  waits on the principal of its device. `wf status` summarises the workforce,
  flags what needs someone (stranded and unstaffed tasks, steps no agent can take, an unreadable
  policy) and says what to do next; its count of what waits on the principal leaves mentions out,
  since they hold nothing up.
* **`wf inbox read <id>...`** marks what waits on each item read: a draft with one `DraftRead`, the
  mentions up to the newest one waiting with one `MentionsRead`, or both (section 8). It fails, and
  marks nothing, when neither waits on one of the items.
* **`wf mentions read <id>`** marks the mentions on the item read up to the newest one waiting, or
  up to `--up-to <comment>`, with one `MentionsRead` (section 8); it fails when no mention waits.
* **`--json`** gives `{"schema": 18, "data": ...}` for every command with output to read (not the
  dashboard or `session watch`; `log --follow` prints one object per line). The number is bumped on
  incompatible changes, and the shapes are snapshot-tested.
* **Plain output**: lists are borderless tables built by one function in `wf-cli`; times are local;
  styling only at a terminal, in the colours of `[theme]`.

### The dashboard

Plain `wf` at a terminal opens a dashboard (ratatui) meant to stay open beside the editor. It needs
the daemon and polls it every 500 ms. It shows only view models the commands show too, and its
actions write the same events as the commands. Four tabs, each a list with a detail beside it (from
120 columns) or opened with `enter`:

* **Now:** what waits on the principal (the inbox but its mentions), the mentions in a section of
  their own, the live and parked sessions with what each is doing and how much context it used, the
  approved work in the merge (MERGE CHECKS: the check running and for how long, or the task it waits
  behind, while there is any), the open pull requests in merge mode `origin` (AT ORIGIN: what each
  waits for and its URL; `b` opens it in the browser), the commits work waits for, the `wf status` flags,
  the devices with when each was last seen, and with several members who they are and their roles, those who were removed last.
* **Tasks:** grouped by bundle, state, priority, filtered by readiness, title or id, or searched in full text (`//`). By
  bundle, each bundle is a row of its own with its state, priority and progress, its members under
  it; its detail is `wf bundle show`, and the keys that move, edit and comment act on it (`n` on it
  writes a new task in it). A hold on the workforce or the device shows as a line above the tabs.
* **Agents:** the summary of `wf stats` (section 11), and each agent's load, the figures and bars of its
  line in `wf stats`, and its sessions. The same code draws both, and the figures in an agent's detail.
  The summary takes at most half of the height; its last lines give way, and its footnote then goes
  below the agents. `n` writes a new agent and `e`
  edits one of the principal's, in the drafts of `wf agent add` and `edit`. `E` opens its edit menu:
  model, harness, start, permissions, roles, capabilities, sessions here, and the instructions in the
  draft. Each change is one `AgentDefined` that changes only its field, on the agent as it is by then;
  the value it has already writes nothing. A new harness also takes the model back to the harness's
  own choice, in the same event. Start `auto` has this device run the agent, as `wf agent edit` does,
  when it does not yet; no other change of the menu does. Sessions here is what
  `wf device edit --agent` says of this agent on this device, in one `DeviceProfile` that leaves its
  other agents as they are. The models are asked of the harness as `wf harness models` does, in the
  background, and kept while the dashboard runs; a harness still being asked is killed when the
  dashboard ends.
* **Log:** `wf log --follow`.

A task's detail is `wf task show`, with its `merging:` line while it is in the merge; a session's is its live transcript, of a session on any device:
another device's comes from the copy the daemon keeps while it is on screen, under a line that says
when that device cannot be reached. Keys answer what waits in place (allow or deny a request, answer a blocker, approve or request
changes, mark a draft or the mentions on an item read, start, stop, move, comment, edit), the mouse selects and follows links, and a footer warns
when the daemon sends approved work back after a conflict. Markdown tables are laid out in columns; in
a task's detail and a transcript one wider than the view keeps a line per row and scrolls sideways by
itself (the wheel, `ctrl+h`/`ctrl+l`), where the commands wrap the text in its cells. Keys are in `docs/guide/dashboard.md`.
*Planned:* a push subscription instead of polling.

## 17. Not yet decided

1. Should merges into the main branch need a principal key once origin-side protection is not enough?
   (v1: a review level with a principal step in `local` mode, the origin in `origin` mode.)
2. *Settled:* heartbeats stay out of the log. A session's lease is its device's presence over
   gossip (section 9); the overlap after a lost device returns is accepted rather than fenced off.
   This keeps compaction at M6.
3. With several principals (M5), can a review step require a principal other than the author?
4. Merging without the checks: `wf task merge --unchecked`, or edit the policy for a moment?
5. Should the limit of two failed check runs be part of the recovery level?
6. Batching several approved tasks into one checked merge, if checks get slow. Not before it hurts.
7. *Settled:* one tag per body, in its current layout; no version byte per body and no tags kept for
   older layouts. A change of a layout is a new event version, and a log of an older version is signed
   again with `wf import --resign` (section 6) while the log is small and has one principal. 0.1 keeps
   the freedom to break the log after it: only 0.1.x versions promise to read each other's. *Open:*
   how a workforce with several members gets to a new event version, to be settled before there is one.
8. Prior art to read before M7: Radicle, p2panda, Keyhive, Matrix state resolution.
9. *Settled:* checks never run outside the sandbox: at the merge, as at submission, they run in
   `[sandbox]`, so code that only another agent reviewed never runs with the principal's privileges.
   `[check] sandbox`, which let them run in another sandbox or in none, is gone.
10. *Parked:* a `raw-cli` fallback for harnesses without ACP (start the agent with a prompt file and
    watch its commits). Not needed while every harness we use speaks ACP.

## 18. Milestones

| M | Scope | Status |
|---|---|---|
| M0 | Signed event log, identity, item model, fold, redb store with snapshots; one peer | built |
| M1 | iroh sync, equivocation, device invites and `wf join`, device profiles, daemon, gossip, `wf fork` | built |
| M2 | Agents on one machine: sessions, agent repositories, ACP runner, turn end and parking, dispatcher, blockers, change requests, supervisors, review levels, local merge, permission modes, inbox, steps, reports, activity | built |
| M2.1 | Machine config, permission deciders, `wf task diff`, `checkout`, `path` | built |
| M2.2 | Daily use on one machine (**stage 1**): recovery levels, machine faults, resume after restart, daemon management, export and import, network off for one device, notifications | built |
| M2.3 | The dashboard | built |
| — | Since: merge checks and `wf check`, rebase at submit, fixed states with verbs, commit signing, storage budget, `[theme]`, `wf stats` | built |
| M2.4 | Items as tasks or bundles (types, decisions and distills removed), holds on the workforce, a device and a bundle | built |
| M3 | Sessions across devices (**stage 2**): claims and leases, placement, repositories across devices (`wf/git/1`, `<wf>/git`), merges by any device, mention delivery, scrubbing, merge mode `origin` | built |
| M3.1 | Secret brokering, `[[merge.after]]`, merges placed on the device that reviewed, overlap notifications from touched files | |
| M4 | Hybrid search; decisions as a kind of item, if needed | |
| M5 | Several principals (**stage 3**): member invites, the inbox per principal | built |
| M5.1 | Threads, scopes, `wf attach`, review requests to a principal | |
| M6 | `seen` and compaction | |
| M7 | Donors (**stage 4**): revocation, rate limits, sandboxing, transcript publishing, governance | |
