# Tasks

A task is a piece of work, written so that an agent can take it from start to
submission in one session. Everything about it lives on the task: its description and steps, the
comments and questions, the sessions that worked on it, the review, the merge.

## Adding tasks

```sh
wf task add                      # write it in $VISUAL or $EDITOR
wf task add --title "Parse durations in policy" --priority P1 --body "$(cat <<'EOF'
Accept `2h`, `30m` and `1h30m` wherever the policy takes a duration.

- [ ] Parse durations with humantime
- [ ] Error messages name the field
- [ ] Tests for both
EOF
)"
```

```
created #k3f7ab
 TASK (STATE)       PRIORITY  TITLE                      STEPS  BLOCKING
 ◌ #k3f7ab (draft)  P1        Parse durations in policy  0/3
```

A new task is a **draft**: nothing starts it until you release it with `wf task open k3f7`. To release
it as you add it, pass `--open`, or write `state = "open"` in the editor.

The body is markdown. Every `- [ ]` line is a **step**: the agent ticks them off as it goes, and
reports on each. Size a task for one session; split work into several tasks only where the parts
can run in parallel, need a different review level or different capabilities.

| Flag | Says |
|---|---|
| `--title`, `--body` | what the task is about; the body in markdown |
| `--priority` | `P0` (most urgent) to `P3`; `P2` unless given |
| `--label` | a label; repeat for several |
| `--requires` | what an agent or machine needs to take it, such as `rust` or `gpu`; repeat for several |
| `--review` | its review level, such as `light` or `critical` |
| `--recovery` | what happens when a session ends without finishing, such as `diagnose` |
| `--bundle` | the [bundle](#bundles) it is in |
| `--target` | the [branch](#a-branch-other-than-main) its work starts from and is merged into, if not `main` |
| `--depends-on` | a task that has to be done first; repeat for several |
| `--open` | release it at once, instead of leaving it a draft until `wf task open` |
| `--draft` | leave it a draft, which is the default |
| `--edit` | open the editor, filled in with the flags given |

`wf task edit <task>` changes a task, in the editor or with the same flags (`--add-label`,
`--remove-requires`, `--review default`, `--no-target` and so on).

Tasks, like bundles, are named by the start of their id, as `#k3f7ab` (`k3f7` is enough while it
is unique). Most commands that take one offer a picker at a terminal when you leave it out; `wf task
check`, `wf inbox read` and `wf mentions read` need it.

### A branch other than `main`

Work starts from and is merged into the policy's `[merge] target`, `main` by default. For work on
another branch, such as a fix for a release, make the branch in your checkout and name it:

```sh
git branch release/1.2 v1.2.0
wf task add --title "Fix the crash on start" --target release/1.2
wf bundle add --title "Release 1.2.1" --target release/1.2   # for every task in it that names none
```
```
release/1.2: pushed to wf, as a new branch
created #k3f7ab
...
```

`wf` pushes the branch to its own repository, where agents start from it, and from then on the two
[follow each other](review-and-merge.md#the-merge) as `main` does, whichever branch you have checked
out. A branch that is nowhere is refused, with the command that creates it. In merge mode `origin` the
branch has to be at the origin: `git push origin release/1.2` first. An agent can name a branch only
once it is in wf's repository, or at the origin.

A task's own target goes before that of its bundle, and that before the policy's. It stays once work
on the task has begun, and a task cannot depend on one with another target, as it would start without
that work. `wf task list`, `wf task show` and the dashboard name the target where it is not the
policy's (`Fix the crash on start → release/1.2`), and `wf status` counts the tasks of each.

## States

A task shows one of seven states:

| State | Meaning |
|---|---|
| `draft` ◌ | where a new task starts: held back while it is thought through; nothing starts it |
| `open` ○ | ready to be worked on, once its dependencies are done |
| `active` ◐ | a session works on it |
| `review` ◎ | the work is submitted and waits for a verdict |
| `merging` ◕ | the work is approved, or needs no review, and is on its way into the target branch |
| `done` ✓ | finished; what depends on it can start |
| `cancelled` ✗ | finished without success |

`merging` is not a state of its own in the log, which says `review` for both: wf works out from the
verdicts and the policy whether a verdict is still awaited. With the review level `none`, submitted
work is `merging` at once. When something keeps it from merging it stays `merging`, since it needs no
review, with another icon: `⧗` for an open blocker, `!` when the merge fails on this machine and is
tried again. `wf task show` says what is wrong, and `wf inbox` lists it when it waits on you.

Agents and the daemon move tasks into `active` and `review` and, after the merge, to `done`. You move
them with verbs:

```sh
wf task open k3f7 a8c2           # release drafts, or reopen tasks
wf task draft k3f7               # hold back as a draft
wf task done k3f7                # finish without a session
wf task cancel k3f7 a8c2         # cancel them; a session on one stops after its turn
wf task review k3f7              # put submitted work back in review
```

Each takes `--note` to say why.

`wf task review` undoes a mistake, such as reopening a task whose work was waiting for its review: the
review goes on where it was. It works only while the latest submission stands: the work is not
merged, no work session is on the task, and none has changed the work since.

## Dependencies

```sh
wf task add --title "Use the parser" --depends-on a8c2   # a new task that waits for a8c2
wf task link k3f7 --depends-on a8c2         # k3f7 cannot start before a8c2 is done
wf task link k3f7 --remove-depends-on a8c2
```

Name the dependencies of a new task when you add it (in the editor, as `depends_on`): it waits from the
start. An open task linked only afterwards is ready until then, and an agent that starts by itself may take it.

An open task is **ready** when all its dependencies are done and no blocker is open. It is
**blocked** while some are not, and **stranded** when a dependency was cancelled: then someone has
to remove the dependency or cancel the task.

A task that would be ready is **unstaffed** when it requires something that no agent offers, such as
`gpu` in a workforce without such a machine. What counts is one agent with the role `work` that meets all of
`--requires` on one machine that runs it, with its capabilities and the machine's hardware; an agent
you start by hand counts, and so does a machine that is busy or offline. `wf task show` says what is
missing (`no agent offers gpu`), also while the task is blocked, held or stranded. The task is ready again
once an agent has the capability (`wf agent edit`), a machine the hardware
(`wf device edit --hardware`), or the task no longer requires it (`wf task edit`).

## Finding tasks

```sh
wf task list                     # the live tasks
wf task list --ready             # what can be worked on now
wf task list --ready --for ada   # what agent ada would be given on this machine
wf task list --blocked           # waiting on dependencies; --stranded: a dependency was cancelled
wf task list --unstaffed         # ready but for a requirement that no agent offers
wf task list --held              # kept from starting by a hold on the workforce or their bundle
wf task list --state draft,open --label parser --group-by priority
wf task list --state review      # what waits for a verdict; merging: approved, not merged yet
wf task list --state done --sort merged   # what went into the target last, at the bottom
wf task search packed-refs       # by words in titles, bodies and comments; all words must occur
wf task search nudges --state open --label parser   # narrowed by the list's filters
wf task show k3f7                # the task, its comments, links, review and history
wf mentions @ada/grace           # where someone is mentioned
wf inbox read k3f7 a8c2          # seen, not now: drafts and mentions leave your inbox, drafts stay drafts
wf mentions read k3f7            # read, nothing to do: its mentions leave your inbox
wf mentions read k3f7 --up-to q4tz   # only those up to comment q4tz; later ones still wait
```

`wf task search` ignores case. Tasks with the words in the title come first, then in the body, then
only in comments; a task id or its first letters (`#k3f7`, `k3`) find that task. Under each task it
shows the line of each field that matched, with the words highlighted, and the author for a comment.
Archived tasks are included with `--archived`, and `wf task show` shows them in full, as it does
live ones.

## Why a line is there

```sh
wf blame src/main.rs:42
wf blame 3e8a1c4f                # the same for a commit, when the code is no longer there
```

`wf blame` goes from a line of your checkout to the reason it was written: the commit and the task
that brought it in, the reports and the submit note of the session that wrote it, and the passage of
its transcript where it did, with the command that opens the transcript there. Agents use it too,
before they change something whose reason is not clear.

For code that is gone, find a commit that had or removed it with `git log -- <file>` and give that:
`wf blame <commit>` tells the task it came from and the reports. Both work however the policy lets
work land, also when the history does not name tasks.

When it cannot tell all of it, it shows what it knows and says why it stopped: the commit was made
outside wf, say, or the session ran on a machine that does not answer. Transcripts stay on the
machine that ran the session, so for those of other machines the daemon has to run and the machine
has to be reachable.

## Grouping and sorting

`--group-by` takes `state`, `readiness`, `label`, `priority` or `bundle`, and `--bundle k3f7`
lists the tasks of one bundle.

`--sort` orders the tasks within each group, and `--json` lists them in that order:

- `priority`, the default: `P0` first and tasks without a priority last, then by creation
- `created`: the oldest first
- `merged`: in the order their work went into the target, by the latest merge; tasks not merged
  come after them, by priority
- `state`: `draft`, `open`, `active`, `review`, `merging`, `done`, then `cancelled`, and by priority within
  each; with `--group-by bundle`, it shows what is left of each bundle before what is finished

Archived tasks, with `--archived`, come after the live ones in every order, by when they were
archived. The filters and groups treat them as live ones: `--archived --label parser` lists the
archived tasks with that label too.

## Bundles

A bundle plans, runs and follows several tasks as one: a feature that takes five tasks, say. It has a
title, a body (the goal, and the plan while it is drafted), comments, a priority and a state of its
own: `draft`, `open`, `done` or `cancelled`. A task is in one bundle at most.

```sh
wf bundle add --draft --title "Several principals" --priority P1   # plan it first
wf task add --title "Invite flow" --bundle k3f7                      # a task in the bundle
wf task edit a8c2 --bundle k3f7                                      # move a task into it
wf task edit a8c2 --no-bundle                                        # and out again
wf task open a8c2                                                    # release the task: held until the bundle is open
wf bundle open k3f7 --note "the plan is written"                     # its open tasks can start, all at once
wf bundle list                                                       # the bundles and their progress
wf bundle show k3f7                                                  # its tasks, comments and history
wf bundle edit k3f7 --priority P0                                    # or in the editor, without flags
wf bundle done k3f7                                                  # or draft, cancel
wf bundle archive k3f7                                               # once done or cancelled
wf bundle list --archived                                            # those too
wf bundle unarchive k3f7                                             # bring it back
```

An agent can create a bundle only as a draft. It waits in your `wf inbox` as `draft`, one entry for
the bundle and the agents' draft tasks in it, until you open, edit, comment on or cancel it, or mark it
read with `wf inbox read`, which keeps it as a draft. Draft tasks in it wait by themselves once you
open the bundle, as opening it does not release them.

A task added with `--bundle`, or with `n` on the bundle in the dashboard, is in it from the start, so
nothing starts a task you add to a draft bundle. It is a draft of its own, as every new task is, and
opening the bundle does not release it: open its tasks too (`wf task open`), or add them with `--open`.

Only the open state of a bundle lets its tasks run: while it is a draft, done or cancelled, its open
tasks read `held` and nothing starts a session on them, and a task that waits for a verdict stays in review. Moving a
bundle never moves its tasks: a done task stays done, and a session on one ends as it would. `wf
status` flags the tasks of a done or cancelled bundle that are not finished.

The dispatcher takes the tasks of a more urgent bundle first: everything in a `P1` bundle comes
before a `P2` bundle, whatever the tasks' own priorities, which order the tasks within it. A task
without a bundle counts its own priority for both.

A comment on a bundle is plain: blockers, change requests and steps are about work, which happens on
its tasks. Mentions in it work as on a task: yours wait in the inbox, those of an agent or a session
are told to it.

## Comments

All text about a task is a comment: discussion, questions, reports, the reasons for a verdict.

```sh
wf comment k3f7 "Keep the old syntax working too."
wf comment k3f7                                   # write it in the editor
wf comment k3f7 "Done with the parser." --step 1 --done   # about step 1, and tick it
```

`#a8c2` in a comment refers to a task, `@ada/grace` mentions someone. A comment id, such as `q4tz`,
is shown next to each comment.

Comments reach the sessions they are for while they work: at once if the harness speaks ACP v2, as
`claude-code` does, else at the end of their current turn. A session is told every comment on its
task, and every comment on another task or on a bundle that mentions its agent (`@ada/coder`) or the
session itself (`@ada/coder/s4k2`). So a change of plan written on the task needs no restart. An agent with no live
session finds the mentions in the brief of its next one. A comment that mentions you (`@ada`) waits
in `wf inbox` until you act on its task (comment, edit or move it) or mark it read (`wf inbox
read`).

`wf task check k3f7 1 3` ticks steps 1 and 3 without a comment; `--remove` unticks them.

## Blockers and change requests

Two kinds of comments stay **open** until a later comment resolves them:

* A **blocker** says the work cannot start or go on until someone answers or acts. The task is not
  ready while it is open, and a session working on it **parks**: it waits, and continues once the
  blocker is resolved. An agent asks its questions this way. A blocker that mentions someone goes to
  them; otherwise to a supervisor agent (one with the role `supervise`), and without one, to you.
* A **change request** says what the work has to do before it is submitted. The agent cannot submit,
  and the work cannot be approved, while one is open. Reviewers write them; you can too.

```sh
wf comment k3f7 "Which error type should this return?" --block
wf comment k3f7 "Name the field in the error." --request-change
wf comment k3f7 "Use PolicyError." --resolve q4tz          # answer and resolve
wf comment k3f7 --resolve-blockers                          # resolve every open blocker
wf comment k3f7 "Done in 3e8a1c." --resolve-change-requests
```

Blockers that wait on you are in `wf inbox` and the dashboard, where `r` answers them. Once the task is
done or cancelled, they wait on no one; open it again, and they are back.

## Archiving

```sh
wf task archive k3f7             # hide a done or cancelled task from lists; its history stays
wf task archive --done           # archive every done task; --cancelled for the cancelled ones
wf task list --archived          # the live tasks, then the archived
wf task unarchive k3f7
```

In the dashboard, `A` archives the selected task, or every marked one that is done or cancelled.
