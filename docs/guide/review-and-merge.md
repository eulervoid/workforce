# Review and merge

When an agent submits, its commits go through the task's **review level**. Once every step approves,
the daemon merges the work into the target branch and the task is done.

## Review levels

The default policy has five levels, from least to most strict:

| Level | Who reviews |
|---|---|
| `none` | nobody: the work is merged as it is submitted |
| `light` | an agent with the capability `review` |
| `standard` | an agent with `review` and `strong-model` |
| `critical` | an agent with `review` and `strong-model`, then you |
| `manual` | you alone; the default for tasks |

A task gets the level of the policy's `[tasks]` unless it names one: `wf task add --review light`,
or later `wf task edit k3f7 --review critical` (`--review default` goes back to the policy's). An agent may raise
the level of the task it works on, never lower it. You can change the levels, or add your own, in the
[policy](policy.md#review-levels).

A review step for an agent is taken by one of your agents whose capabilities meet it, with `--start
auto` and a free slot. It never reviews a task it worked on. If no agent can take a step, `wf status`
says so, and names the step when it has a name.

### Steps at once

When a level has an entry of several steps, the daemon starts one review session for each open step,
as agents and machines have room, so three steps need three agents (an agent never takes two steps of
one entry). `wf task show` and the dashboard tell where they stand:

```
review: awaiting security, style; general approved
```

If one reviewer requests changes, the task goes back to open at once. The reviewers still at work
are not stopped: they finish, their change requests reach the next work session along with the first
one's, and their approvals are recorded but count for nothing. After the new submission the whole
entry is reviewed again, and a review of the replaced commit is closed.

To review a step yourself, or to start an agent on it, `wf session start k3f7 --agent grace --step
security` starts the review of that step. Without `--step` it takes the only step that is open and
free, and at a terminal it offers the steps in a picker when several are.

## Your review

A step of yours waits in `wf inbox` and on the dashboard's first tab:

```
 WAITING           ID       TITLE                      WHAT
 principal_review  #k3f7ab  Parse durations in policy  review of 3e8a1c4f: `wf task diff`, then `wf review`
```

Look at the work:

```sh
wf task show k3f7                # what the agent reported, step by step
wf task diff k3f7                # the diff, through git: your pager, colors and diff config apply
wf task diff k3f7 --stat         # anything after the task goes to `git diff`, such as `-- src/`
wf task checkout k3f7            # fetch the work and put your main checkout on it, detached, to build and try it
wf task checkout -               # and back to where it was
cd $(wf task path k3f7)          # or go to the repository its agent works in
```

`wf task diff` shows what the work changes since it left the target. Once the task is merged, it shows
what the merge brought into the target, however far the target moved since, and `wf task checkout`
still checks out the work itself. While the branch has no commits ahead of the target, it says the
agent has not made any commits; with `--json`, `committed` is then `null`, where commits that change nothing
give an empty one.

While an agent works on the task, the diff shows what it has committed so far: the daemon copies
the agent's commits into wf's repository within seconds. Under it, headed `uncommitted,
against <head>`, comes what the agent has not committed, as the daemon's latest snapshot of its
files shows it (taken at each of its comments and turn ends; `uncommitted` with `--json`). Git
shows it too, with the same options, such as `--stat` or `-- src/`; at a terminal each part goes
through your pager in turn, the committed part first. Only commits carry over to a later session
and are what review and merge see.

```sh
wf task diff k3f7 --at 5mq2      # the work when comment 5mq2 was written, committed and uncommitted apart
```

`--at` shows the work at a comment: for a comment by the agent's work session, its files as they
were when it wrote it; for a comment that resolves a blocker the session parked on, as they were
when it parked, which is what the one answering saw. The machine the session ran on answers, as for
the live diff.

When the agent's session runs on another machine, yours or another member's, `wf task diff` asks
that machine through the daemon and prints what it has committed and its uncommitted part, saying
which device it came from; `--json` has the device in `device`. Git's own options and pager do not
apply to it. A machine that cannot be reached is said as such, not as a missing branch; the diff of
a task with no running session is read here.

Then give a verdict:

```sh
wf review k3f7 --approve
```
```
approved #k3f7ab
```

To send it back, write what has to change as change requests first, one comment each, then the
verdict:

```sh
wf comment k3f7 "Name the field in the error message." --request-change
wf comment k3f7 "Test the empty string." --request-change
wf review k3f7 --request-changes --note "Close; two things."
```
```
requested changes on #k3f7ab
```

The task goes back to open, and the next session continues the same branch with your change requests
in its first prompt. It resolves each one before it can submit again. In the dashboard, `v` then `a` approves,
and `v` then `r` writes the change requests in your editor, one per line, and sends the work back.

A reviewer agent can also `--escalate`: then a step of yours is added after its own.

When the level has `max_rounds` (see [policy.md](policy.md#limiting-the-rounds)), work that agent
reviews keep sending back stops coming back on its own: once it has had that many rounds since you
last acted on it, the next request for changes leaves it in review, and `wf inbox` shows it:

```
 principal_review  #k3f7ab  Parse durations in policy  changes requested again after 3 rounds, the round limit: approve with `wf review --approve`, send it back with `wf review --request-changes`, or edit or cancel it
```

`wf task show` quotes the open change requests. Approving merges the work as it is and resolves the
agents' open change requests, since you overruled them, so that work the merge sends back (a check
that fails, a conflict) is not held up by them:

```
approved #k3f7ab, resolving the 2 change requests it overruled
```

Requesting changes yourself sends it back for another round, and the count starts over. A comment
of yours starts the count over too, but the task keeps waiting for your verdict: a request for
changes from another step still under way waits with it.

## The merge

Once the last step approves, the daemon merges the reviewed commit into the target branch: the
policy's, `main` by default, or the one [the task or its bundle names](tasks.md#a-branch-other-than-main). It builds the merge commit,
`Merge #k3f7ab: Parse durations in policy`, in wf's own repository and moves the branch there. Then it
removes the agent's repository and the task's `wf/<task>` branch, and the task is done; what depended on
it can start. The policy can have the work land as its own commits or as one squashed commit instead,
and leave the task or the agent out of the history: see
[What the history shows](policy.md#what-the-history-shows).

`wf init` made wf's own repository, `~/.local/share/workforce/<workforce id>/git`, with only the
target and the task branches, and gave your checkout its path as the remote `wf`, the upstream of the
target. Agents start from `main` there, not from your checkout, and the daemon merges there. The two
follow each other on their own, where one fast-forwards the other:

* **Behind**, as after merges: every `wf` command run in your checkout, and the dashboard as it
  refreshes, fast-forwards your `main`, so merged work shows up without a pull:
  `main: fast-forwarded 3 merged commits from wf`. With `main` checked out, the files move with it as
  `git merge --ff-only` moves them, which refuses to touch uncommitted changes; then it stays behind,
  a hint in `wf status` and the dashboard's header, until you commit or stash them, or run
  `git switch main && git pull`. With another branch checked out, `main` moves alone.
* **Ahead**, your `main` has commits wf's lacks: the commands that lead to agents starting from it,
  `wf task add`, `wf task open`, `wf bundle open`, `wf task edit` and `wf bundle edit` with `--target`,
  `wf session start`, and the dashboard when it starts or opens a task, push it to `wf` first, as `git push wf main` would: `main: pushed 2 commits to wf`. Other
  commands warn on stderr until then, `wf status` says it first in `next:`, and the dashboard's header
  has it.
* **Diverged**, each has commits the other lacks: nothing moves, and every command warns, as your
  push would be refused. Rebase onto wf's `main`,
  `git switch main && git fetch wf main && git rebase FETCH_HEAD`, then push
  (not with `git pull --rebase`, which can [leave out a commit you pushed](machines.md#the-target-across-devices)).
  After a [rewrite](machines.md#rewriting-the-target) the command ends in `--onto FETCH_HEAD <commit>`,
  so that what the rewrite replaced stays out: run the one wf names.

The same goes for every other branch that unfinished tasks have as their target, checked out or not;
the messages name it: `release/1.2: pushed 1 commit to wf`. Once no unfinished task goes into it, wf
still brings its last merges into your checkout, and leaves commits of yours on it alone. wf sets no
upstream for such a branch, so one it has at your origin stays; to pull or push it by hand, name it,
as in `git push wf release/1.2`.

wf never forces a push, nor rebases or merges your work: anything but a fast-forward is yours to do.
It compares the two directly, without a fetch, as `wf/main` in your checkout may be stale, and leaves
your checkout alone inside a session. With `--json` it says nothing of what moved, and warns of
nothing. `git pull` and `git push` work as ever:

```sh
git pull                         # brings in what the daemon merged into main
git push                         # sends your own commits on main to wf's repository
```

The remote `wf` fetches `main` only, and a plain `git push wf` pushes `main` only, so your checkout has no `wf/<task>` branches: look at a task's
work with `wf task diff` or `wf task checkout`.

Your pushes are taken only as fast-forwards: a push that rewrites `main` is refused, as wf's merges
build on it; see [machines.md](machines.md#rewriting-the-target) for a rewrite you mean. If your push
and a merge cross, the daemon merges again on top of yours. Your branches that are no target are never sent to wf's repository, and nothing in it is pushed anywhere. The merge commit is
made and signed as the git config of wf's repository and of your account say (`wf init` copied your
checkout's `user.name`, `user.email` and signing config into it; `git -C ~/.local/share/workforce/<workforce
id>/git config` changes them); see `merge_signing` in [machine-config.md](machine-config.md#commits-and-signatures).

Work on a task whose level has no steps is merged as soon as the session submits.

With several machines, the first to claim a task's merge makes it, among those that meet the
policy's `[merge] requires` and have the approved commit; another takes over only once it is gone. See
[machines.md](machines.md#the-target-across-devices) for what happens when machines that cannot
reach each other move `main` at once.

Two things can hold a merge: a failing [check](#checks) and a conflict. On a conflict, the daemon
comments which files conflict, the task goes back to open, and the dashboard warns of it (see
[Warnings](dashboard.md#warnings)). The next session resolves the conflict and submits again, for a
new review.

What was reviewed is what gets merged: a new submission starts the review over.

## Checks

With checks in the policy (see [policy.md](policy.md#checks)), the daemon runs them on the merge of
the work into the target twice: when the agent submits, before anyone reviews, and before it moves
the target. They run one after another, all of them even when one fails, in a worktree of their own.
They always run in the agents' sandbox, `[sandbox]` of the machine config, so the code of the work
never runs with your privileges. A check that passed on a tree is not run on it again, unless
`[sandbox]`, the nono profile or the version of nono changed.

**At submission** `wf work submit`
answers at once that they run, and the agent ends its turn; a whole test suite takes longer than an
agent's harness lets a command run. The session waits until they are done.

* **They fail:** the daemon prompts the same session with each failed check's name, command, the end
  of its output and where its whole log is, and writes one change request with the same. The agent
  fixes them, resolves the change request and submits again. Nobody reviews work that fails its
  checks.
* **They pass:** the session ends and the task goes to review.

**At the merge** only a check that ran on another merge result, because the target moved, runs
again.

* **All pass:** the work is merged.
* **The work broke one:** the daemon writes a change request that the check fails on the merge into
  `main`, and the task goes back to open. The next session has to resolve it before it submits again;
  the new submission is checked and reviewed again.
* **It is not the work's fault:** a check that fails on the target itself too, or runs out of time,
  is a blocker for you, at submission as well as at the merge, and the task waits, as `merging` with the icon `⧗` once it
  needs no more review. Fix the
  target, or the timeout, and resolve the blocker; the merge is checked again.
* **The disk was full while it ran:** that says nothing of the work, so nobody is sent back and it
  does not count as a failed run. `wf inbox` says that the disk is full; the checks run again once
  there is space, at submission as well as at the merge. At submission the agent is told after the third
  such run, as its own work may be what fills the disk, and submits again.
* **It keeps failing:** after two failed runs, at submission or merge, since you last acted on the
  task, the next failure is a blocker for you instead of going back to the agent.

`wf check` runs the policy's checks on a checkout as it is, uncommitted changes included, and
`wf check clippy` runs one. It prints `✓` or `✗` per check, with the end of the output of each that
failed and where its log is, and fails when one does. Agents are told not to run the whole suite
while they work, since submitting runs it; `wf check` is for when it is worth it. Not to be mixed up
with `wf task check`, which ticks steps.

The merge commit is signed as your git config says, or as the machine config chooses; see
[machine-config.md](machine-config.md#commits-and-signatures).

## When a session does not finish

A session that releases its task, runs out of nudges or time, or fails, did not finish. The task's
**recovery level** says what happens next, one step per unsuccessful attempt:

| Level | After each unsuccessful attempt |
|---|---|
| `none` | the task waits for you |
| `standard` | try again, try again, then it waits for you; the default for tasks |
| `diagnose` | a reviewer agent says what went wrong, then one more try, then it waits for you |

Set it with `wf task add --recovery diagnose` or `wf task edit --recovery`. A task that waits for you
shows in `wf inbox` as `recovery`, with how the last session ended. Comment with what to do
differently: whatever you do to the task starts its recovery level over, so the daemon tries again,
and the next brief carries your comment. Or start a session yourself with `wf session start <task>`,
or cancel the task.
