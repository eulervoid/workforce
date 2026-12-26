# Agents

An agent is a worker you define once: a harness (the program that runs the model), a model, what it
can do, which kinds of work it takes, and how much it may do on its own. It is yours: `@ada/grace` is
the agent `grace` of the principal `@ada`. A **session** is one run of an agent on one task.

## Harnesses

wf talks to coding agents over ACP, the Agent Client Protocol. Install the harness you want to use and
its ACP adapter, and log in to it as you normally would:

| Harness | wf runs |
|---|---|
| `claude-code` | `claude-agent-acp` |
| `opencode` | `opencode acp` |
| `codex` | `codex-acp` |
| `gemini-cli` | `gemini --experimental-acp` |

`wf init` lists the ones it finds on your `PATH`. `wf harness models <harness>` starts one and lists
the models it offers.

In the sandbox a harness keeps its settings and sessions in a directory of wf's, not in yours, so
your own settings, instructions and MCP servers of the harness do not apply to agents, and on most
setups your login is not found there either. How to give agents a login is in
[machine-config.md](machine-config.md#harness-logins).

## Defining agents

```sh
wf agent add --harness claude-code
```
```
defined agent grace
```

Without a name, wf picks the first name of a scientist that no agent in the workforce has yet. Or name
it by role: `wf agent add coder --harness opencode`. The name cannot change later; everything else can,
with `wf agent edit`.

| Flag | Says |
|---|---|
| `--harness` | `claude-code`, `opencode`, `codex` or `gemini-cli` |
| `--model` | the model, as `wf harness models` lists it; left out, the harness's own choice |
| `--capability` | what it can do, matched against what tasks and review steps require, such as `rust`, `review` or `strong-model`; repeat for several |
| `--role` | the kinds of session the daemon starts it for: `work`, `review`, `supervise` (answer blockers) or `diagnose` (say why work failed); repeat for several. `work`, `review` and `diagnose` when left out |
| `--instructions` | what it is told in every brief, such as how strictly to review |

Its autonomy:

| Flag | Default | Says |
|---|---|---|
| `--start` | `manual` | `auto` lets the daemon start it on ready tasks; `manual` runs it only through `wf session start` |
| `--permissions` | `allow` | `allow`, `ask` or `deny` what its sessions ask permission for; see [permissions.md](permissions.md) |
| `--nudges` | `3` | how many turns in a row without a commit are answered with a nudge to go on; the next one releases the session |
| `--park-timeout` | `2h` | how long a session may wait for an answer to a blocker |
| `--background-limit` | `30m` | how long a turn may wait only for work the agent left running in the background before the agent is asked about it (ACP v2) |
| `--max-duration` | none | how long a session may run, such as `1h` |

`wf agent edit` takes the same flags, and `--no-model`, `--no-capabilities` and `--no-max-duration`
to clear what was set.

Both refuse a harness the `wf` of this machine does not know, since the name is most often a typo. When
the `wf` of another member's machine does know it, `--harness-unknown-here` defines the agent anyway,
with a warning:

```sh
wf agent add tester --harness their-harness --harness-unknown-here
```

```sh
wf agent list                    # your agents and those of other members
wf agent show grace              # its definition, the devices that run it, its sessions and activity
wf agent edit grace --model opus --start auto
wf agent remove grace            # its sessions stay in the log; `wf agent add` brings it back
```

### In the editor

At a terminal, `wf agent add` without `--harness` and `wf agent edit <name>` without flags open the agent
in `$VISUAL` or `$EDITOR`, as `n` and `e` do on the Agents tab of the
[dashboard](dashboard.md#agents-in-the-editor):

```
+++
harness = "claude-code"
model = "opus"
capabilities = ["rust"]
roles = ["work", "review", "diagnose"]
start = "manual"
permissions = "allow"
nudges = 3
park_timeout = "2h"
background_limit = "30m"
# max_duration = "1h"  # how long a session may run
+++

Prefer small commits.
```

The text below is its instructions. Without `model` the harness chooses, and without `max_duration` a
session runs for as long as it takes. The draft of a new agent also has its `name`, and starts from the
flags you gave. Saving an edit changes only the fields you changed, so what was changed elsewhere
meanwhile stays, and a draft saved as it was writes nothing. A draft that is not valid opens again with
the reason. A new harness has to be one this machine knows; an agent that has another one can still be
edited in its other fields.

To change one thing, such as the model, `E` on the agent in the dashboard opens
[a menu](dashboard.md#the-edit-menu-of-an-agent).

## A small team

A coder that works on tasks, a reviewer for the `light` and `standard` review levels, and a supervisor
that answers the coder's questions where it can:

```sh
wf agent add coder --harness opencode --capability rust --start auto
wf agent add reviewer --harness claude-code --role review --capability review --capability strong-model --start auto
wf agent add supervisor --harness claude-code --role supervise --start auto
wf device edit --max-sessions 3 --agent coder=1 --agent reviewer=1 --agent supervisor=1
wf task add --open --title "Parse durations in policy" --review standard
```

* **Workers** are agents with the role `work`. They take tasks whose `requires` their capabilities (and
  the machine's hardware) meet.
* **Reviewers** are agents with the role `review` whose capabilities meet a review step's `requires`. A reviewer never
  reviews a task it worked on. When a review level has steps that run at once, the daemon starts
  a session of a different agent for each, told the step's name and instructions in its brief.
* **Supervisors** are agents with the role `supervise`. When an agent asks a question with a blocker
  that mentions no one, a supervisor that never worked on the task gets it, with the task's history.
  It answers, or escalates the question to you. Without a supervisor, questions come to you.

When the daemon has a free slot for an agent with `--start auto`, it starts, in this order: a review
the agent can take, a blocker to supervise, work to diagnose, then
the first ready task, each only if the agent has the role for it. A blocker that mentions an agent goes
to that agent whatever its roles, and `wf session start` starts any agent by hand.

## Where agents run

Each machine says how many sessions it runs at once, and of which agents:

```sh
wf device edit --max-sessions 3                  # at most 3 sessions on this machine
wf device edit --agent coder=2 --agent reviewer=1   # replaces the list: these agents, this many each
wf device edit --hardware gpu                    # tasks that require `gpu` can run here
```

To change how many sessions of one agent this machine runs and leave the others as they are, pick
**sessions here** in [its edit menu](dashboard.md#the-edit-menu-of-an-agent) in the dashboard.

`--hardware` replaces what was given before; the `os:` and `arch:` wf detects stay, unless you name
others.

An agent added with `--start auto`, or changed from `manual` to `auto`, is added to this machine with
one session, unless the machine lists it already. Other edits leave where it runs as it is: an agent
you took off this machine stays off it until you list it again. A machine runs one session at a time unless you raise
`--max-sessions`; parked sessions count. `wf status` flags an agent that starts on its own
but that no machine runs, and when tasks are ready but the machines that run the agent are gone, it
names them and the command that has this machine run it too. An agent may run on several machines; which of them takes a task is
in [machines.md](machines.md#adding-a-machine).

## Running a session by hand

```sh
wf session start k3f7 --agent grace          # needs the daemon
wf session start k3f7 --watch                # and follow the transcript
wf session start k3f7 --agent ada --step security   # review the step `security` of a task in review
```

```
started session s4k2ab of grace on #k3f7ab
```

Without `--agent`, the policy's `default_agent` is used (see [policy.md](policy.md#default_agent)).
`--watch` follows the transcript; `Ctrl-C` stops watching and leaves the session running. Watching
takes the `--full` and `--raw` of `wf session watch`.

```sh
wf session stop s4k2 --note "wrong crate"    # stop it, and hold its task with a blocker
```

```
stopped session s4k2ab; blocker q4tz holds #k3f7ab
`wf comment k3f7ab "..." --resolve q4tz` lets work on it go on
```

The task stays held until you resolve the blocker, so nothing starts again on what you stopped: not
the work, nor a review step, a supervisor or a diagnosis. The blocker is yours and waits in your
inbox; no supervisor answers it. The comment that resolves it is in the brief of the next session, so
say there what to do differently. `--note` says why you stopped it, and may be left out. A session
whose task you moved on already, such as to done or back to draft, leaves no blocker.

## Pausing work

A hold pauses work without touching any task: while it stands, no daemon starts a session in any
role or wakes a parked one where it covers. Sessions that run go on until they end, approved work
still merges, and `wf session start` by hand still starts one.

```sh
wf hold --note "cutting the release"     # every machine; open tasks read `held`
wf hold --device                         # only this machine; others go on
wf hold --device laptop                  # another machine of yours, by name or key
wf hold --stop                           # also stop the sessions of this machine
wf resume                                # lift every hold on the workforce
wf resume --device                       # lift every hold on this machine
```

`--stop` leaves no blockers: the hold keeps the tasks, and they go on after `wf resume`.

Any member holds the workforce; only its principal holds a machine. Several holds can stand at
once, and work goes on once the last is lifted. `wf status` and a line above the dashboard's tabs
say which stand, by whom, since when and why.

## What happens in a session

The daemon creates a repository of the agent's own for the task and starts the agent there, on the
branch `wf/<task>` at the tip of the target. It lives outside your checkout, under
`~/.local/share/workforce/<workforce id>/repos/`, and reads the objects of wf's own repository
(`~/.local/share/workforce/<workforce id>/git`, see [review-and-merge.md](review-and-merge.md#the-merge))
without being able to change it at all; `wf task path <task>` prints it. The daemon copies the agent's
commits into wf's repository, on the branch `wf/<task>`, every few seconds while it works and when its
turn or session ends.
`wf task checkout <task>` fetches them into your checkout.
Every session on the task continues the same repository, so the next one picks up where the last one
stopped. `wf work submit` rebases the work onto the target first; when that stops at a conflict, the
agent resolves the files and submits again.

The agent gets a **brief**: the task, its steps, open change requests, what was said before, and how to
report. It works, commits, and reports with `wf comment`, ticking steps as it goes. When the policy has
checks, the brief tells it to build and run the tests near its change and leave the whole suite to
its submission, which runs the checks in its sandbox; a reviewer is told they passed. It asks a question
with a blocker (`wf comment <id> "..." --block`) and parks until it is answered. What it notices
beside its task, such as a flaky test, a wrong doc or a bug on the way, it writes down as a draft
task (`wf task add --draft`) rather than fixing it on the side; a reviewer does the same with a
follow-up that should not hold the work back, and lists the drafts in its approval. Drafts start
nothing: each waits in `wf inbox` as `draft` until you release it (`wf task open`), edit it, comment
on it, cancel it, or mark it read (`wf inbox read`), which keeps it as a draft.

The agent ends its session with one of:

* `wf work submit --note "..."`: the work is done. With checks in the policy the daemon runs them
  first, while the session waits: what fails is the agent's next prompt, and when they pass the work
  goes to review, or is merged right away if the task's review level has no steps. When the policy
  squashes, the agent adds `--message "..."`, the message of the one commit, and so it does for the
  text of a [pull request that does not name its task](origin.md#what-a-pull-request-shows); when the policy leaves
  tasks or agents out of the history, commits that name one are refused until the agent rewords them
  (see [What the history shows](policy.md#what-the-history-shows)).
* `wf work release --note "..."`: it gives up; the task goes back to open, and its recovery level
  says what happens next.

A session also ends when it runs out of nudges or time. Agents commit as themselves (`@ada/grace`),
unless the policy has them commit as you, and unsigned; see [machine-config.md](machine-config.md#commits-and-signatures).

What you write for a live session reaches it while it works, or with its next prompt if its harness
speaks only ACP v1 or the session is parked: a comment on its task, a mention of it or its agent
elsewhere, and an edit of the task's body (as who edited it and the body as it is now). It never
interrupts what the agent does: the agent reads it at its next opportunity, such as between two tool
calls. Nothing you write is lost on a session that submits: `wf work submit` is refused while
something is untold and prints it, and when the checks pass the session is prompted with what came
while they ran instead of ending. It then submits again, which runs no check twice on the same work,
or changes the work. It is refused as well while a blocker of yours or of an agent is open: the
agent waits for the answer, or resolves the blocker itself and says why, then submits.

When submitted work comes back, the next session by the same agent on the same machine goes on in the
conversation that did the work, if the provider still has it in its prompt cache: it is told that the
work came back, the change requests and what else is new. Otherwise it starts a new conversation with
the whole brief. `wf session show` and the transcript say which session it continues;
[`[continue_within]`](machine-config.md#continuing-a-conversation) says for how long.

If the daemon stops, its sessions do not end: the next daemon resumes them in their agents'
conversations, where the harness supports that.
