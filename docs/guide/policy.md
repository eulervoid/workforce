# The policy

The policy says how the workforce works: what every task has unless it names its own, the
review and recovery levels, and where approved work is merged. It is part of the log, signed with your principal
key, so every machine follows the same policy. It is not a file in the repository.

```sh
wf policy show                   # the policy in effect
wf policy edit                   # edit it in $VISUAL or $EDITOR, then apply it
wf policy apply policy.toml      # replace it with a file
```

`edit` and `apply` refuse a key wf does not know, at any level, and name the known key closest to
it, so that a typo such as `[claim]` for `[claims]` does not leave the policy as it was without a
word:

```text
this version of wf does not know `claim`; did you mean `claims`?
```

A policy already in the log is read with such keys, as a newer wf may have set them for what it
knows: every machine goes on with what its version reads, and `wf status` names the keys it does
not. Remove them with `wf policy edit` once no machine needs them, or update wf if a newer one set
them.

Changing it needs the principal key of the founder or of an [owner](machines.md#owners). What only one machine should do, such as running
programs outside the agents' sandbox or calling paid APIs, goes in the
[machine config](machine-config.md) instead.

## The default policy

`wf init` starts with this policy. Each part is explained below.

```toml
# What every task has unless it names its own.
[tasks]
review = "manual"
recovery = "standard"

[merge]
mode = "local"
target = "main"

[[review]]
name = "none"
steps = []

[[review]]
name = "light"
steps = [{ requires = ["review"] }]

[[review]]
name = "standard"
steps = [{ requires = ["review", "strong-model"] }]

[[review]]
name = "critical"
steps = [{ requires = ["review", "strong-model"] }, "principal"]

[[review]]
name = "manual"
steps = ["principal"]

# What happens when a session ends without finishing: one step per unsuccessful attempt.
[[recovery]]
name = "none"
steps = ["principal"]

[[recovery]]
name = "standard"
steps = ["retry", "retry", "principal"]

# A reviewer says what went wrong before the one retry.
[[recovery]]
name = "diagnose"
steps = [{ agent = { requires = ["review"] } }, "retry", "principal"]
```

## Presets

`wf policy preset <name>` prints a policy to start from. Each preset is the default policy with a
different review level for tasks, and its comments name what else it needs. The sandbox is set
in each machine's config, not in the policy:

| Preset | Tasks reviewed by | Sandbox | Also needs |
|---|---|---|---|
| `barebones` | no one (`none`) | the machine's own: `[sandbox] kind = "external"` | |
| `simple` | you (`manual`); the default policy | nono, as `wf sandbox init` sets up | |
| `automated` | an agent (`standard`) | nono, as `wf sandbox init` sets up | an agent with `review` and `strong-model` |

```sh
wf policy preset automated > policy.toml
wf policy apply policy.toml
```

## `default_agent`

The agent `wf session start` uses when you give no `--agent`; the default policy has none. Add it at
the top, before any `[table]`, with `wf policy edit`:

```toml
default_agent = "ada"
```

`wf session start <task> -a <name>` overrides it.

## Tasks

`[tasks]` gives every task the levels it has unless it names its own:

* `review`: its review level (`manual`);
* `recovery`: its recovery level (`standard`).

A policy with the `[types]` of an earlier version is refused; `[tasks]` takes their place.
So is one with `[lanes]`, or a `lane` in `[tasks]`: the [roles](agents.md#defining-agents) of an agent
say which kinds of session it takes, and what a task requires says which agents can take it.

## Review levels

A review level is a list of entries the submitted work goes through, in order. An entry is a step, or
a list of steps that run at once and must all approve before the next entry. A step is an agent that
has the capabilities it `requires`, or `"principal"`: you. A level without entries is not reviewed:
the work is merged as soon as the session submits. Levels are listed from least to most strict; an agent
may raise the level of the task it works on, never lower it.

| Level | Steps |
|---|---|
| `none` | merged as submitted |
| `light` | an agent with the capability `review` |
| `standard` | an agent with `review` and `strong-model` |
| `critical` | an agent with `review` and `strong-model`, then you |
| `manual` | you alone; the default for tasks |

### Reviews at once

For important work you may want several reviews at once, each with its own instructions, such as one
on style and one on security. An agent step can have a `name` and `instructions`; the agents that take
them are the regular agents whose capabilities match, and an agent never takes two steps of one entry.

```toml
[[review]]
name = "critical"
steps = [
  [
    { name = "style", requires = ["review"], instructions = """
Naming, idiom and readability against AGENTS.md.
""" },
    { name = "security", requires = ["review", "strong-model"], instructions = """
Injection, sandbox escapes, secrets in logs, unchecked input from peers.
""" },
    { name = "general", requires = ["review", "strong-model"] },
  ],
  "principal",
]
```

The instructions go into the brief of the reviewer beside the instructions of its agent. They live in
the policy, which is signed, and never in a file of the repository, which the reviewed work could
change. Steps of one entry with the same name, or both without one, have to be identical. Any
reviewer requesting changes sends the work back; your approval satisfies the whole entry.

The daemon starts one session for each step of the entry, so this level needs three agents that can
review; the others finish their reviews after one asked for changes, and their approvals count for
nothing. `wf task show` says, say, `awaiting style, security; general approved`, and `wf status` names the
steps no agent can take. See [steps at once](review-and-merge.md#steps-at-once).

### Limiting the rounds

Work can go back and forth between an agent and its reviewer for as long as one keeps asking for
changes the other does not make. `max_rounds` stops that after a number of rounds:

```toml
[[review]]
name = "standard"
steps = [{ requires = ["review", "strong-model"] }]
max_rounds = 3
```

A round is a submission that an agent's review sent back with `request changes`; your own change
requests, and those of the daemon for a conflict, do not count. Once the task has had `max_rounds`
of them since you last acted on it, the next request for changes does not send it back: the task
stays in review and waits for you in `wf inbox`, with the open change requests and the number of
rounds. Approve it, send it back with `wf review <task> --request-changes`, edit it, or cancel it;
whatever you do starts the count over. A level without `max_rounds` sends the work back every time.
`max_rounds` is a positive number.

See [review-and-merge.md](review-and-merge.md) for how a review goes.

## Recovery levels

A recovery level says what happens when a session ends without finishing (it released the task, ran
out of time or nudges, or failed): one step per unsuccessful attempt, and after the last one the task
waits for you.

| Step | Does |
|---|---|
| `"retry"` | the task may be started again, by any agent that can take it |
| `{ agent = { requires = [...] } }` | an agent with these capabilities says what went wrong, in a diagnose session, before the next step |
| `"principal"` | the task waits for you in `wf inbox` |

`standard`, the default for tasks, tries twice more and then asks you.

## Merge

`[merge] target` is the branch approved work is merged into, `main` by default, unless
[its task or bundle names another](tasks.md#a-branch-other-than-main). It must be a name
git accepts for a branch (`git check-ref-format --branch`), and must not start with `-`. `mode = "local"`
merges in this repository; see [review-and-merge.md](review-and-merge.md#the-merge).

Any machine of the workforce may merge, the first to claim the merge of a task. `[merge] requires`
keeps merges, and with them the checks, on machines whose hardware offers what it lists, the way a
task's `requires` keeps its sessions there:

```toml
[merge]
target = "main"
requires = ["os:linux"]
```

`mode = "origin"` hands approved work to a GitHub repository, which decides the merge with its CI
and branch protection. It names the repository as git reaches it, and whether wf turns on GitHub's
auto-merge for the pull requests it opens (`false` by default); `requires` then names the machines
that hold credentials for it:

```toml
[merge]
mode = "origin"
repository = "git@github.com:owner/repo.git"
auto_merge = true
target = "main"
requires = ["github"]
```

The machines that meet `requires` fetch the target from the origin every minute, and every
machine's `main` in wf's repository follows it: the origin's `main` is the truth. Your checkout
keeps tracking `origin`: merged work comes in with `git pull` from it, and your own commits go out
with `git push origin main`. wf pushes nothing of yours to `wf`, and a commit you push there anyway
is put back and waits in `wf inbox` as `lost_push` until the origin has it. A force push at the
origin is not followed by itself: it waits in `wf inbox` as `rewritten_origin` until you `wf target
adopt` it (see [Rewriting the target](machines.md#rewriting-the-target)). An origin that cannot be
reached, for the network or the credentials on a machine, is one entry in `wf inbox` until a fetch
goes through.

Approved work goes to the origin as a pull request, opened by the machine that
claims the merge, which comments its URL on the task; no `[[merge.check]]` runs then, since the
origin's CI decides (they still run when work is submitted). Once GitHub merges it, however it was
merged, the task is done. A pull request that conflicts sends the task back to open, and the
rebased work goes to the same pull request once approved; one closed without merging waits for you
as a blocker: reopen it on GitHub and resolve the blocker, or cancel the task. While it is open,
`wf status`, `wf task show` and the dashboard say it waits at origin, and `wf inbox` lists what
GitHub waits for you to do. See [origin.md](origin.md) for setting it up, and
[SPEC section 10](../SPEC.md#merge).

wf reaches GitHub through the [`gh` CLI](https://cli.github.com), logged in with `gh auth login` on
the machines that make merges; `wf status` says when one of them has no `gh` or is not logged in.

Commands that run after a merge, such as a release or a deploy, are planned as `[[merge.after]]`; a
policy that names them is refused for now.

### Checks

`[[merge.check]]` names a command that has to pass on the merge result before the target moves. Each
has a `name`, unique in the policy, a `run` (the program and its arguments, without a shell) and a
`timeout`, 30 minutes by default. Without checks, work merges as soon as it is approved. These are the
checks of wf's own repository:

```toml
[[merge.check]]
name = "fmt"
run = ["cargo", "fmt", "--all", "--check"]

[[merge.check]]
name = "clippy"
run = ["cargo", "clippy", "--workspace", "--all-targets", "--", "-D", "warnings"]

[[merge.check]]
name = "test"
run = ["cargo", "test", "--workspace"]
timeout = "20m"

[[merge.check]]
name = "examples"
run = ["cargo", "build", "--workspace", "--examples"]
```

A check gets the agents' environment and always runs in the agents' sandbox, at submission and at the
merge alike (see [machine-config.md](machine-config.md#checks)). Being in the policy, it is out of
reach of the work it checks: a branch cannot turn its own checks off. The daemon runs the checks when
an agent submits, so the agent hears what fails before anyone reviews, and again before the merge;
what happens when one fails is in [review-and-merge.md](review-and-merge.md#checks). `wf check` runs
them on your checkout.

### What the history shows

By default agents commit under their own name (`@ada/coder`), and approved work lands as a merge
commit that names its task, `Merge #k3f7ab: Parse durations`. For a repository whose history should
not show that wf was at work, or should have another shape, three keys change that. They are
independent of each other, and the first value is the default:

| Key | Values | Decides |
|---|---|---|
| `[commits] attribution` | `"agent"`, `"principal"` | the name on commits: the agent's, or yours from the git config |
| `[merge] landing` | `"merge"`, `"commits"`, `"squash"` | what `main` gets: a merge commit, the agent's commits as they are, or one commit |
| `[merge] task_reference` | `"included"`, `"omitted"`, `"trailer"` | whether and where the history names the task |

```toml
[merge]
mode = "local"
target = "main"
landing = "squash"
task_reference = "omitted"

[commits]
attribution = "principal"
```

* With `"commits"` the history is linear. If `main` moved since the work was submitted, the daemon
  replays the commits on it and runs the checks on the result.
* With `"squash"` the agent writes the message of the one commit when it submits (`wf work submit
  --message "..."`). It is a comment on the task, so you read it when you review. With `"included"`
  the commit ends in the line `Task: #k3f7ab`.
* With `"omitted"` a merge commit is `Merge: Parse durations`, and references in the title of the task
  are left out.
* With `"trailer"` the task is always in a trailer at the end of the message, `Task: #k3f7ab`, and
  never in the subject, so `git log --grep "Task: #k3f7ab"` finds the work however it lands:

  | `landing` | What names the task |
  |---|---|
  | `"merge"` | the merge commit, `Merge: Parse durations`, ends in the trailer |
  | `"squash"` | the one commit ends in the trailer, as with `"included"` |
  | `"commits"` | every commit ends in the trailer, which the agent writes |

* With `"principal"` merges cannot be signed with the device key, which names a device of the
  workforce: `wf policy apply` refuses the combination with `merge_signing = "device"`, and a machine
  configured so merges nothing until you change it, which `wf inbox` says.

The brief tells agents what to leave out of commit messages, code and comments. A submission is
refused, with the commits, while a commit message still has it: a reference to a task or a comment
of the workforce, an agent's name, or the `Co-Authored-By` line a harness adds. `#123` of your issue
tracker is fine. With `task_reference = "trailer"` and `landing = "commits"` the brief gives agents the
trailer to write, and a submission is refused while a commit lacks it, with the git command that adds
it. In mode `"origin"` that holds too, and pull requests follow the three keys: see
[What a pull request shows](origin.md#what-a-pull-request-shows). What landed before you changed the
policy stays as it is, and so does work that was submitted before. To have others see nothing of wf at
all, see [Working without a trace](without-a-trace.md).

## Claims

A session claims what it alone works on: the task, its review step, its blockers or its diagnosis.
`[claims] lease` is how long a device may go unheard before what its sessions claim can be taken
over, `3m` by default and at least that: devices announce themselves every minute, and two lost
announcements must not give a claim away.
