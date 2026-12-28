# Several machines, the daemon, and backups

A workforce has no server. Each machine keeps the whole log in its own store and exchanges events
with the others directly, so you can add tasks on your laptop and have them picked up on a desktop
or a VM.

## Creating a workforce

Once per project, on your first machine, in the repository the agents should work on:

```sh
wf init --name app
wf init --interactive            # asks for the name, and which agents to define
```

| Flag | Says |
|---|---|
| `--name` | the name of the workforce; needed unless you use `--interactive` |
| `--interactive`, `-i` | asks for the name and for which of the harnesses it finds to define agents, with their permissions and model |
| `--handle` | your handle, the `ada` in `@ada`; `$USER` when left out |
| `--device-name` | what this machine is called in `wf device list`; its host name when left out |
| `--without-trace` | keeps wf, its tasks and its agents out of what others see: [Working without a trace](without-a-trace.md) |

Your other machines and other people join this workforce, as below; they do not run `wf init`.

## Adding a machine

On a machine that holds your principal key (the one where you ran `wf init`):

```sh
wf daemon start                  # serves sync and join, follows the other devices
wf invite device                 # prints a wfi2... code
```

```
wfi2qk7m3...x9ta
valid until 2026-10-16T09:12:44Z; on the new machine, inside a clone of this repository, run:
  wf join <code> --name <machine>
this machine must be online: run `wf daemon start` or `wf sync --serve`
```

The code works once, for 24 hours by default (`--expires 30m`). On the new machine, inside a clone of
the repository (with its `.workforce.toml`):

```sh
wf join wfi2qk7m3...x9ta --name vm --max-sessions 2 --agent coder=2
wf daemon start
```

```
joined workforce kjfllqz46iux... as vm (@ada) with 1274 events
wf's repository is ~/.local/share/workforce/kjfllqz46iux.../git; the daemon keeps it current with the other devices. To work from a checkout of the project, in it run:
  git remote add -t main wf ~/.local/share/workforce/kjfllqz46iux.../git
  git fetch wf
```

`wf join` fetches the project from the machine that invited, so the commands it prints work right
away, before the daemon runs. If it could not (that machine served with `wf sync --serve`, say, which
sends events only), it says so, and how to see that the daemon has fetched the project since.

Agents commit under their own name, with the email address of your git config, and a fresh machine
has none. `wf join` then says so. Set it for your account, as wf's repository does not read the
config of your checkout there:

```sh
git config --global user.email 'ada@example.com'
```

Until then no agent starts work on this machine: `wf inbox`, `wf status` and the dashboard say what
is missing, and `wf session start` refuses. Reviews go on, and other machines take the work. The daemon
sees the address within half a minute. A policy with `attribution = "principal"` needs `user.name`
as well.

A mistyped code is refused before anything is done with it. A join that failed, say because no
machine of the invite was online, can be repeated in the same directory. Once the machine is a device
of the workforce, joining again does not use `--name`, `--agent` and the other flags: it says what the
machine is called and runs, which `wf device edit` changes. `runs another version of
wf` means that the other machine answered, but its wf does not speak the same protocol: install the
same version on both.

The new machine becomes a device of yours: same principal, its own device key. It never sees your
principal key. `--max-sessions` and `--agent` say how many sessions it runs and of which agents, as
`wf device edit` does later (see [agents.md](agents.md#where-agents-run)). `--hardware` says what it
has beside its os and architecture, which wf detects, such as `gpu`.

Each daemon starts sessions for the agents its machine hosts, and one agent may run on several
machines. When more than one machine could start a session (a free slot for an agent that would
take it, what the task requires, and heard from within the lease), every machine ranks them alike:
first the machine the task's work last ran on, for a review the one that submitted the work, for a
blocker the one whose session asked; the rest by a hash that spreads tasks evenly. The first starts
at once, the second after 15 s, the third after 30 s, and each only if no other session started
meanwhile. So when the first cannot start (its harness needs a login, say), the next takes over
after its wait. With one machine nothing waits. When two machines still start a session on one task
before they sync, the later session ends `outclaimed` once they do, keeping its commits.

A session lasts as long as its machine is there. When a machine has not been heard from for the
policy's `[claims] lease` (3 minutes by default, see [policy.md](policy.md#claims)), another machine
of yours may take its sessions over: the dispatcher, or a start by hand (`wf session start` or the
dashboard's), ends the session `lease_expired` with a comment saying which machine was gone and
since when, then starts its own. While the machine is there, a start by hand refuses a task its
session holds; the dashboard leaves that to the daemon, which alone knows whom it heard from. When
the machine comes back, it stops the sessions that were taken over and names the last commit of
each in a comment, so that commit reaches every machine and the next session's brief names it.

A machine that wakes from sleep heard no one meanwhile, so it takes nothing over until it has
listened for a whole lease again.

A daemon that starts, or whose machine wakes from sleep, first hears from the other machines, so that
it does not resume or start work that they finished meanwhile. Once it reached one, it waits
3 seconds at most for the rest, so a machine that is off does not hold it up. When it reaches none of
them, it goes on after 20 seconds. `wf daemon log` says which it went on without.

`wf status`, `wf device list` and the Now tab of the dashboard show when each machine was last heard
from, and say `gone` once its lease ran out; only a running daemon knows. A session that ended
`lease expired` or `outclaimed` names the session that has its claim and the machine it runs on, in
the task's activity and under its transcript in the dashboard.

## Adding a member

A device invite adds a machine of yours. A member invite adds another person, a principal of their
own, with the handle you give them and their first machine. Only the founder or an [owner](#owners) invites
a member, from a machine that holds their principal key.

Before you invite someone, know what they can read. Members trust each other, so everything in the
workforce is open to every member, from the first task on:

* **the code**: the target and the branch of every task in wf's repository, with their history;
* **every transcript**, of all agents on all machines, also of sessions that ended before they
  joined: the prompts, the answers, and whatever an agent read or printed. Keys and personal data of
  a known form are [scrubbed](machine-config.md#keys-and-personal-data) from them, but not all are
  found, and transcripts from before wf did this are as they were;
* **work not committed yet**: what an agent has changed so far, as `wf task diff` and the dashboard
  show it;
* the log: tasks, bundles, comments, reviews, the policy.

A transcript and work not committed yet are read from the machine that has them, while it is online.
Your keys, your machine config and the other branches of your checkout stay with you. There is no way
to hide a task or a session from a member, nor to take back what they have read. You can
[remove a member](#removing-a-member) later, and they get nothing new from then on.

```sh
wf invite member bob             # prints a wfi2... code for @bob; --expires as for a device
```

With the code it says in one line what `@bob` will be able to read.

A handle that a member has or had, or that another open member invite names, is refused. Bob joins as a
device joins, on his own machine, inside a clone of the repository:

```sh
wf join wfi2pz4n...7kqe --name bobs-laptop
wf daemon start
```

```
joined workforce kjfllqz46iux... as bobs-laptop (@bob) with 1281 events
you are a new member, @bob; your principal key is ~/.local/share/workforce/kjfllqz46iux.../principal.key: keep a copy, nothing else signs as you
...
```

What differs from a device invite:

| | device invite | member invite |
|---|---|---|
| who invites | any member, for their own machines | an owner |
| the new machine acts for | you | the new member |
| principal key on the new machine | none: it never sees yours | a new one, made by `wf join` |
| what it can do then | what your devices do, but not sign invites, policy or forks | what a member does: tasks, bundles, comments, sessions, reviews, agents of their own, invites of their own devices |

A new member defines their own agents (`wf agent add`, shown as `@bob/coder`), whose sessions run on
their machines and merge like yours; their comments, verdicts and commits are theirs. Members trust
each other: a member can work on any task, and watches the sessions of the others as those of their
own machines. The dashboard and `wf session watch` name your own agents `coder` and those of another
member `@bob/coder`. Each sees their own inbox: a blocker waits on the principal it asks, a mention
on the one it names. Bob adds his other machines with `wf invite device` on the machine that has his
principal key.

`wf members` lists every member with their key, role and machines, and last those who were removed. A member invite that leaked and
was redeemed twice, by two machines that could not see each other, makes two members with one
handle: `wf members` flags both, a mention of the handle names neither, and the fix is to
[remove](#removing-a-member) the one who does not belong, by their key (`wf members remove <key>`).

## Commits across devices

The log names every commit that matters: where a session's branch is when it comments or ends, and
what was submitted for review. Each device fetches the ones still needed from the device that wrote
the event (else from any other), over the same connection it syncs on, so work done on one machine
is there on the others without a remote or credentials. Everything in wf's repository is shared
with the workforce this way; your other branches never go there, and a plain `git push` to `wf`
pushes the target only. A session, a review or a merge that needs a commit that has not arrived
starts only once it has; `wf status` lists `waiting: ...` for each such commit, and so does the Now
tab of the dashboard. A commit no device could give is listed once as unavailable, with the device
that named it and since when, and asked for again every few minutes. When two sessions worked on one task and the
later one lost the claim, its commits are kept under `refs/wf/diverged/<session>` in wf's
repository, and the brief of the next session on the task names them.

## The target across devices

Each move of the target is in the log: a merge, and a push of yours to `wf`, which the daemon of
that machine notices within seconds. Every machine moves its `main` in wf's repository to the last
move the log names, so a merge made on one machine is in the others' `main` once its commit arrives.

Machines that cannot reach each other can both move `main` from the same commit. When they meet, the
earlier move wins on every machine, and the other machine puts its `main` back on the winner:

* **A merge that lost** goes back to review, with a comment from `@daemon`, and is merged again on
  the new `main`, checks included.
* **A push of yours that lost** waits in `wf inbox` as `lost_push`, and on the dashboard: rebase onto
  `main` with the command it names, `git switch main && git fetch wf main && git rebase --onto FETCH_HEAD <commit>`,
  where `<commit>` is the one your push went on from, and push again. Not with `git pull --rebase`,
  which leaves out the very commit that lost: git finds it in the reflog of `wf/main` and takes it for
  one dropped on purpose. The same happens to a push on
  top of a merge you pulled before it lost.

### Rewriting the target

A push cannot rewrite `main`, and wf never takes a rewrite by itself: it may just as well be a
mistake. You adopt it with `wf target adopt`, and the log goes on from it. The waiting merges then go
on, and your other machines move their `main` to the rewrite once its commit arrives.

The checkouts there still have what the rewrite replaced. `wf status` says so and names the command
that takes only your own commits along, `git switch main && git fetch wf main && git rebase --onto FETCH_HEAD <commit>`,
where `<commit>` is the last one that was replaced. A plain `git rebase FETCH_HEAD` would bring the
replaced commits back, a removed secret among them.

When the rewrite keeps the older history and replaces the last commits (a `git filter-branch` of the
commits since some point to drop trailers, a rebase that removes a leaked secret), push it to another
branch of wf's repository and adopt that branch:

```sh
git push wf rewrite/no-trailers          # beside main, which it does not move
wf target adopt rewrite/no-trailers      # the log goes on from it
git push wf --delete rewrite/no-trailers # once adopted, if you like
```

Do not write it to `main` there directly: sharing history with `main`, it looks like a push of yours
that lost to another machine, and `main` goes back. It then waits in `wf inbox` as `lost_push`, and
`wf target adopt <commit>` with the commit it names takes it from there.

When the rewrite replaces the whole history, after a `git filter-branch` from the root, say, writing
the ref in wf's repository directly is how it gets there. `main` there then has no history in common
with the commit the log names, and no merge starts: approved tasks stay `merging`, the daemon warns once in
its log, and `wf inbox` (as `unrelated_target`), `wf status` and the dashboard name both commits. You
say which is right:

```sh
wf target adopt 275857e2                 # the rewrite is meant: the log goes on from it
git -C ~/.local/share/workforce/<workforce id>/git update-ref refs/heads/main d5ec7aa4
                                         # it is not: put main back where the log says
```

Name the commit `wf inbox` shows: it must be where `main` is, so that what you looked at is what is
adopted. For a branch other than the policy's target, add `--target <branch>`, as the inbox does.

Either way, do this while nothing else moves `main`: a merge on another machine that crossed the
adoption can win, as above, and it then waits as `lost_push`. Work begun on the old history does not
merge, as it would bring the old history back: its task goes back to `open` with a comment, and the
next session takes its own commits across with `git rebase --onto`. Work merged before stays done.
Your own checkout on the old history has diverged from `main`, and `wf status` says so.

## Syncing

With the daemon running, devices find each other and exchange events by themselves. Without one:

```sh
wf sync                          # one exchange with every device that can be reached
wf sync --serve                  # and keep listening for the others until interrupted
```

```
$ wf sync
laptop (direct): sent 3, received 12 events
1286 events known
```

`direct` means the machines reached each other without a relay, `relayed` that the traffic went
through one, encrypted end to end but often slower. It is the route when the sync ended: a new
connection may start relayed and become direct a moment later, so a single `wf sync` without the
daemon can say `relayed` for a machine that can be reached directly.

Devices find each other through iroh, with the public relays and address lookup of n0. `--relay
<url>` on `wf daemon start`, `restart` and `run`, `wf sync`, `wf join` and `wf fork accept` uses your own relay instead.

## Seeing the work of another machine

A task whose session runs on another machine, yours or another member's, has its agent repository
only there. `wf task diff` and the dashboard's diff ask that machine, through the daemon, for the
work it has committed and the latest snapshot of what it has not, so you can follow an agent from
your laptop while it works on a desktop. `wf task diff --at` and the dashboard ask it the same way
for the work at a comment. Both machines need to be online and have synced; a machine that cannot be
reached is said so, and the dashboard keeps the last diff it had, with its age. The answer is asked
for when you look and is not stored or synced.

`wf task checkout` needs the commits themselves, which arrive once the log names them, as when the
agent comments or submits; until then it names the machine that has them. `wf session stop` works
only on the machine of the session, which `wf session show` names; from elsewhere, `wf task cancel`
stops the session after its current turn.

## Devices and members

```sh
wf device list                   # name, principal, hardware, sessions, last seen or gone, flags
wf device edit --name desktop    # what this machine says about itself
wf members                       # members with their keys, roles and machines, and flags
wf members remove @bob           # owners: a member leaves, with all their machines
wf invite member @bob --replace  # owners: a new principal key for a member whose key was lost or stolen
wf owner add @bob                # the founder: make a member an owner
wf owner remove @bob             # the founder: take that back
wf rename "acme labs"            # owners: give the workforce another name
```

A rename keeps the workforce's id, tasks, bundles, members and devices; every machine shows the new name once
it has synced. Only an owner renames, and not from inside an agent session. Of two renames made at
the same time on different machines, the later one wins everywhere.

### Owners

Whoever ran `wf init` is the founder. While they are away nobody else can invite members, set the
policy or rename the workforce, unless they made another member an owner:

| | member | owner | founder |
|---|---|---|---|
| tasks, comments, sessions, reviews, their own agents and machines | yes | yes | yes |
| set the policy, rename the workforce, invite members | | yes | yes |
| remove other members, or machines of theirs | | those who are no owners | yes |
| add and remove owners | | | yes |

`wf owner add` and `wf owner remove` need the founder's principal key and do not work from inside an
agent session. Each machine knows of the change once it has synced; `wf members` shows the roles.

An owner you remove stays a member, and their tasks, comments and sessions stay as they are. What they
did as an owner counts if the machine you removed them on had already synced it. The rest does not
count on any machine, whatever its clock said: a policy, a new name, or a member they invited, with all
that member wrote. So run `wf sync` first, unless you remove them because you do not trust what they
did. An invite of theirs that you had synced can still be used until it expires.

If you add and remove the same owner from two machines that have not synced, the removal wins. There
is no way to hand over the founder's place; a [fork](#losing-the-founders-key-or-splitting-up-fork) has a founder of its own,
and starts without other owners.

## The daemon

```sh
wf daemon start                  # in the background
wf daemon status                 # whether it runs, and where it logs
wf daemon log                    # its log, in a pager
wf daemon stop                   # stops it; the next daemon resumes its sessions
wf daemon restart                # stop and start again, with the binary that runs this command
wf daemon run                    # in this terminal, until interrupted
```

The daemon logs to `~/.local/share/workforce/daemon.log`, which `wf daemon log` shows; `WF_LOG` takes a `tracing` filter, such as
`WF_LOG=debug`. To run it as a service, have a systemd user unit or a launchd agent run `wf daemon
run`, which stays in the foreground and stops on SIGTERM.

The daemon raises its soft open-file limit to the hard limit (at most 65536) as it starts, and its
sessions and checks inherit it, so a daemon started from a macOS terminal does not keep its 256.

While the daemon runs it owns the store: `wf` commands ask it instead of opening the store
themselves. Without a daemon, commands open the store directly; agents, the dashboard, `wf log --follow`
and watching a session of another machine need the daemon.

Agents call the copy of `wf` the daemon made when it started, so rebuilding `wf` does not change what
running agents call; restart the daemon to give them the new one. Stopping the daemon does not end
its sessions: the next daemon resumes them in their agents' conversations, where the harness
supports that.

## Where things are kept

| What | Where |
|---|---|
| the store of a workforce, its repository, the agents' clones and transcripts | `~/.local/share/workforce/<workforce id>/` |
| copies of the transcripts of sessions on other machines, yours and other members', a cache you can delete | `~/.local/share/workforce/<workforce id>/transcript-copies/` |
| your principal key, one per workforce | `~/.local/share/workforce/<workforce id>/principal.key` |
| this machine's device key | `~/.local/share/workforce/keys/device.key` |
| a principal key this machine had before it [joined again](#replacing-a-members-key) as somebody else or with a new key | `~/.local/share/workforce/keys/<workforce id>.<short key>.key` |
| the settings, state and sessions of a harness agents run in the sandbox | `~/.local/share/workforce/harness/<harness>/` |
| the machine config | `~/.config/workforce/config.toml` |
| the workforce id, so `wf` finds the workforce | `.workforce.toml` in the repository |

`$XDG_DATA_HOME` and `$XDG_CONFIG_HOME` replace `~/.local/share` and `~/.config` when set. If you
created a workforce while the principal key was kept in `~/.local/share/workforce/keys/principal.key`,
move it next to the store.

## Removing a machine

When a machine was lost, sold or replaced, remove it from another one that has your principal key:

```sh
wf device remove vm              # by its name or the start of its key, as `wf device list` shows them
```

You remove your own machines, an [owner](#owners) also those of members who are no owners, and the founder
anyone's. The command first syncs with every
machine it reaches, says what will happen and which machines it did not reach, and asks before it
goes on; in a script or with `--json` it does not ask. Then:

* **Its sessions end**, and your other machines can take their tasks at once.
* **No machine answers it any more**, for syncs, commits or transcripts. A machine that was not reached
  goes on answering it until it syncs.
* **What it wrote that had not arrived when you removed it does not count**: it is void. So turn the machine on
  once more before you remove it, if you can. `wf status` and `wf device list` say how many of its
  events are void, if any arrive later.
* **It stops its agents** as soon as it tries to sync and is refused; `wf status` there says who removed it. Everything it already
  has on its disk stays there: the code, the transcripts and the log. No command can take that back.

A removal cannot be undone, but the machine can join again, as [a new one does](#adding-a-machine): run
`wf invite device` after the removal and `wf join` there. An invite from before the removal does not let it
in, and what was void stays void. If `wf join` says that the machine has already joined, it has not heard
of its removal yet: run `wf sync` there first.

**If the machine held your principal key, removing it is not enough**: whoever has the key can add
machines again. `wf join` never puts your key on a machine, so that is the one where you ran `wf init`,
where you accepted a member invite, and any you copied the key to. What helps then depends on whose
key it was:

* **The founder's**: [fork](#losing-the-founders-key-or-splitting-up-fork).
* **Another member's**: an owner [replaces that key](#replacing-a-members-key) (the founder, if they are an
  owner).

## Removing a member

```sh
wf members remove @bob           # or the start of their key, as `wf members` shows it
```

An [owner](#owners) removes members who are no owners, and the founder anyone else. No one removes the
founder or themselves: ask an owner if you want to leave. The command needs your principal key and does not work from
inside an agent session. It works as for a machine: it syncs first, says what will happen, and asks at a
terminal. Then, for all of Bob's machines at once:

* **No machine answers his any more**, and his agents stop. Machines that were not reached go on answering
  them until they sync.
* **What he and his agents wrote that had not arrived when you removed him does not count.** Nor does
  anything he signs later: his principal key and his open invites are worth nothing, also the invites of
  new members he made as an owner.
* **His sessions end**, and others can take the tasks and reviews.
* **Blockers that waited on him or his agents wait on the owners**: each owner has them in `wf inbox`.
* **His tasks, drafts and comments stay**, under his handle. A mention of him asks no one.

`wf members` and the dashboard go on listing him, with who removed him and when.

**Some things wf cannot close**, and the command lists them. Do these yourself:

* take his access to the origin away, on GitHub or wherever it is hosted;
* replace the logins you shared with him, such as API keys and accounts of harnesses;
* what his machines have already, the code, the transcripts and the log, stays there.

The handle stays with what Bob wrote, so that nobody else is taken for him: no new member can be invited
as `@bob`. To have Bob himself back, with his handle and agents, [replace his key](#replacing-a-members-key).

## Replacing a member's key

When a member lost their principal key, or somebody else may have it, an owner gives them a new one:

```sh
wf invite member @bob --replace  # removes the old key and prints a wfi2... code
```

This removes the old key at once, with all that [removing a member](#removing-a-member) does, so whoever has
it can do nothing with it any more. The command syncs first and asks at a terminal. If Bob was removed before,
it only prints the code. Give it to Bob over a channel you trust: whoever joins with it goes on as `@bob`.

Bob runs this on one of his machines, or on a new one:

```sh
wf join wfi2... --name bobs-laptop
```

The machine makes a new principal key and says where it is. Bob keeps a copy. From then on:

* **He is `@bob` as before**: tasks, drafts, comments, mentions, blockers and agents are his. Until he
  joins, the blockers wait on the owners.
* **His other machines join again** with `wf invite device` on the machine that has the new key, and `wf join`
  on each of them. Do not let a machine back in that somebody else may have.
* **If he was an owner, he is none now**: the founder runs `wf owner add @bob`.
* **Agents and tasks deserve a look** if the key was stolen: what somebody else signed with it and you had synced before the
  removal counts. `wf agent list` and `wf log` show it.

`wf members` lists the new key, with the one it replaced and since when. Only the founder
replaces the key of an owner, and for the founder's own it takes a
[fork](#losing-the-founders-key-or-splitting-up-fork).

If somebody else used the code first, remove them by their key (`wf members remove <key>`): if Bob has
joined with the same code too, he goes on as `@bob`. Otherwise run `wf invite member <key> --replace` again.

## Losing the founder's key, or splitting up: fork

A fork is a new workforce that goes on from the history of this one. You need it in two cases:

* **The founder's principal key was lost or stolen**: the fork has a new key.
* **You split up**: some of you want to go on separately, with a founder of their own.

It is not for removing someone: [remove the machine](#removing-a-machine) or [the
member](#removing-a-member) instead, and everyone else stays where they are. The tasks, bundles, comments and
history carry over to a fork; what you leave out does not.

```sh
wf fork --exclude laptop --new-principal   # when the lost machine held the founder's key
wf fork --exclude @bob           # split up: a member as @handle or by the start of their key, a device by name or the start of its key
wf fork --exclude @bob --name acme         # its name; without it, the old one and "(fork)"
wf fork list                     # what this workforce was forked from, and the forks announced in it
wf fork accept <id>              # on each remaining device: follow the fork
```

A machine or a member you removed before is left out of the fork without `--exclude`.

Both `wf fork` and `wf fork accept` change `.workforce.toml` in the checkout to name the fork. Commit
it, unless you keep it out of git, or other checkouts stay with the old workforce.

Sessions, reviews and merges do not carry over. A task that was being worked on, in review or about
to be merged is open again in the fork, with a comment that says so and names its last commit; the
next session goes on from its branch, and it is reviewed again. A task whose work was merged already
is done. Sessions that still run in the old workforce go on there, so that two agents
may work on one task: run `wf hold --stop` on each machine before you fork. The hold stays behind in
the old workforce.

A member you leave out is told so by `wf status` in the old workforce, and cannot follow the fork.
What they wrote keeps their handle.

## Backups

```sh
wf export > backup.jsonl         # the log as JSON lines, one event per line
wf import backup.jsonl           # adds them to the store of their workforce, or creates it
```

Each line has `content`, the event readable with `jq`, and `event`, its signed encoding. The daemon
must not run during an import. For a `store.redb` that no longer opens, move it away and import a
backup. The keys are not part of an export: back them up yourself. The export of a fork cannot be
imported yet.

## Moving to a new event version

A wf that writes a new event version refuses the store of an older one and says so, with these
steps in short: `this workforce was written by an older wf (event version 2)`. The workforce is signed again, as a new workforce with new ids,
on the device that holds its principal key. Keep the older `wf` binary until this is done. All 0.1.x
versions read each other's logs, so an update within 0.1 needs none of this.

This works for a workforce of one principal. One with several members cannot move to a new event
version yet: keep the `wf` it runs on, or start a new workforce without the history.

1. The new wf reads only the policy the log ran on last, and refuses one it cannot read. Its
   `[types]` become `[tasks]`, which takes the review level and recovery level of the type `task`,
   and its lanes are taken out; if the import refuses the policy anyway, rewrite it with the old binary (`wf policy
   edit`). Every item becomes a task with its fields and state, and a `supersedes` link is left out.
   Agents get the roles their lanes stood for: `supervise` for the lane `supervision`, and `work`,
   `review` and `diagnose` for any other.
2. Stop the daemon: `wf daemon stop`, on every device you have. Sessions may still be open: the
   import ends them as interrupted, and the tasks they worked on are open again, with their commits
   and uncommitted work. An agent's work on another device is not moved, so let the sessions there
   finish before you stop its daemon and sync (`wf sync`).
3. With the old binary, export: `wf export > old.jsonl`.
4. With the new binary, from the checkout: `wf import --resign old.jsonl`. It prints the new
   workforce id, the sessions it ended, the tasks that were in another lane than the policy's for tasks
   (any agent that works and has what they require may take them now), what was left out (policy events, invites, binds, other
   devices' profiles, a fork's link to its parent), and what of this machine's data was moved: the repository and its
   task branches, each task's agent repository and snapshots of the work, transcripts, session
   records and check logs. A map
   of every old id to its new one, `resigned-ids.tsv`, is beside the new store. The checkout's
   `.workforce.toml` and its remote `wf` now name the new workforce. If a session of another device
   has not ended, the import refuses and names it: once the daemon there is stopped, export
   again and add `--other-devices-stopped` to end it too.
5. Start the daemon (`wf daemon start`) and look around: `wf status`, `wf task list`.
6. Other devices join the new workforce again: `wf invite device` here, `wf join` there.
7. Archive the old workforce's directory under the data directory (`~/.local/share/workforce/<old
   id>`), with its `principal.key`, somewhere only you can read; nothing reads it any more. A fork
   leaves its parent's directory too: archive that as well.
