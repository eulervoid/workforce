# Merging at the origin

By default wf merges approved work itself, in its own repository (`[merge] mode = "local"`, see
[review-and-merge.md](review-and-merge.md#the-merge)). With `mode = "origin"` it hands approved work
to a GitHub repository instead, as a pull request, and the origin decides the merge with its CI and
branch protection. wf follows what becomes of each pull request, and the origin's `main` is the
truth. The full rules are in [SPEC section 10](../SPEC.md#merge).

## Setting the policy

`wf policy edit`, then under `[merge]`:

```toml
[merge]
mode = "origin"
repository = "git@github.com:owner/repo.git"   # as git reaches it: a URL or the scp-like form
auto_merge = true                               # GitHub merges once checks and reviews allow
target = "main"
requires = ["github"]                           # the machines that hold the credentials
```

`auto_merge` is `false` by default: then a pull request that may merge waits for you to merge it on
GitHub. `requires` names what a machine's hardware must offer to make merges, here a tag of your
own; give it to the machines that have the credentials below:

```sh
wf device edit --hardware github
```

Without `requires`, every machine of the workforce may make merges, and each needs the credentials.

## What a machine needs

Each machine that meets `requires`:

- reaches the repository with **git**, as you do: an ssh agent with your key, or a credential
  helper for HTTPS. The daemon runs git without a prompt, so a passphrase or a password has to come
  from the agent or the helper.
- has the **[`gh` CLI](https://cli.github.com)**, logged in with `gh auth login` (or `GH_TOKEN` in
  the daemon's environment), with an account that may push to the repository and open pull
  requests in it. wf reaches GitHub only through `gh`.

`wf status` on such a machine says when `gh` is missing or not logged in. When `gh` fails while the
daemon follows the pull requests, as when its login lapsed or GitHub cannot be reached, `wf inbox`
has one entry for it ("Pull requests cannot be followed at the origin"), with what `gh` said, until
a pass goes through. An origin git cannot fetch from is one entry too ("The origin cannot be
reached").

## Your checkout

Your checkout tracks `origin`, not `wf`: merged work comes in with `git pull`, and your own commits go
out with `git push origin main`, through the origin's protection like anyone's. wf pushes nothing of
yours to `wf`. A workforce made with `wf init` in mode `local` set the upstream of `main` to `wf`;
after switching, set it back:

```sh
git branch --set-upstream-to=origin/main main
```

The machines that meet `requires` fetch `main` from the origin every minute, and every machine's
`main` in wf's repository follows it, so agents start from what the origin has. A commit you push to
`wf` anyway is put back, and waits in `wf inbox` as `lost_push`, saying to push it to `origin`, until
the origin has it.

A task with [another target](tasks.md#a-branch-other-than-main) needs that branch at the origin: push
it there first, `git push origin release/1.2`.

## A pull request's life

When work is approved, the machine that claims its merge pushes it to a branch of its own and opens a
pull request into `main`. By default the branch is `wf/<task>` at the reviewed commit, and the pull
request is titled `#<task>: <title>`, with the task's body and who approved it; the policy can
[have it otherwise](#what-a-pull-request-shows). It comments the pull request's URL on the task. No `[[merge.check]]` runs then:
the origin's CI decides (they still run when the agent submits).

While the pull request is open, the task shows as `merging`, not as `review`, and **waits at origin**.
That holds while GitHub wants a review too: the review in wf is over, and `wf review` cannot give the
one on GitHub.

- `wf task show` says `merging: waits at origin · <what it waits for> · <url>`;
- `wf status` lists each open pull request with its task;
- the dashboard lists them under AT ORIGIN on the Now tab, and `b` on one, or on its task, opens it
  in the browser.

GitHub says what the pull request waits for, and wf passes that on without looking at the checks
themselves: its checks running, a required review, changes requested, a failing check, a branch
behind `main`, a draft, or nothing (it is ready to merge). What does not move on by itself waits on
you: `wf inbox` lists it as `at_origin` with the URL, and so does WAITING ON YOU in the dashboard
(`⇡`). A pull request whose checks are still running does not wait on you, and neither does one that
is ready while `auto_merge` merges it.

Review comments made on GitHub do not come back into wf; to have the agent change the work, say so
on the task in wf.

## What a pull request shows

The keys for [what the history shows](policy.md#what-the-history-shows) hold for pull requests too:

* With `[merge] task_reference = "omitted"` nothing in it names the task. The branch has the words of
  the title the task was created with and a few characters that keep it unique, such as
  `parse-durations-3fa94c`. The agent writes the title and text when it submits (`wf work submit
  --message "..."`, the first line is the title), and a submission without them is refused. They are a
  comment on the task, so you read them when you review.
* With `[merge] task_reference = "trailer"` the title is that of the task without its id, and the text
  ends in the line `Task: #k3f7ab`. The branch is `wf/<task>`, as by default.
* With `[commits] attribution = "principal"` no agent is named in the title, the body or the line that
  says who approved.
* With `[merge] landing = "squash"` the branch has one commit, with the message the agent wrote.
* `auto_merge` has GitHub make a merge commit, a rebase or a squash, as `landing` says. The
  repository must allow that method, or `wf inbox` says that GitHub refused. When you merge by hand,
  choose the method yourself.

A pull request that is open when you change the policy keeps its branch, title and body.

## When it merges

However the pull request is merged on GitHub (a merge commit, a squash or a rebase), the task is
done once wf's `main` has the merge: it is fetched within a minute, the task moves to `done`, and its
branch is deleted at the origin. This holds even for work that was not approved in wf, such as a
pull request someone merged by hand after a conflict sent its task back.

## A conflict

When GitHub says the pull request conflicts with `main`, the task goes back to `open` with a comment
that names the pull request. The next session rebases the branch onto `main` when it submits; once
approved again, the branch is pushed over its last push and the same pull request goes on. Nothing
needs doing at the origin.

## A closed pull request

A pull request closed without merging waits for you as a blocker on the task; nothing is pushed or
opened again by itself. Reopen it on GitHub and resolve the blocker, and wf follows it again; or
cancel the task.

## A force push at the origin

wf never takes a rewrite by itself.

- **Of `main`**: when the origin's `main` no longer goes on from where wf has it, it is not
  followed. `wf inbox` shows it as `rewritten_origin` with both commits: if the rewrite was on
  purpose, `wf target adopt <commit>`; if not, push wf's commit back to the origin. See
  [Rewriting the target](machines.md#rewriting-the-target).
- **Of a task's branch**: wf pushes the branch only with a lease on where it last
  pushed or fetched it, so someone else's push there is never overwritten. The next push of the
  task (after a rebase, or by a machine that takes over the merge) is refused instead, and waits for
  you as a blocker on the task: put the branch back at the origin, or cancel the task, then resolve
  the blocker.

## Several machines

Any machine that meets `requires` may hold a task's merge: the first to claim it. If that machine
goes away, another one takes over, finds the pull request by its branch on GitHub, and follows it
from there. What a pull request waits for is known to the machine that holds its merge, so `wf
status`, `wf inbox` and the dashboard say it on that machine.
