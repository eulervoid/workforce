# Working without a trace

Others who work on a repository need not know that you use wf. In this mode what you share, the
branches at the origin, their commits and your pull requests, names neither wf nor the workforce, its
tasks or its agents. wf itself loses nothing: its log knows which task and agent a commit came from,
and `wf blame` tells you.

## Setting it up

In your checkout, keep wf's file out of commits, then create the workforce:

```sh
echo .workforce.toml >> .git/info/exclude
wf init --name app --without-trace
```

`.workforce.toml` tells `wf` which workforce the checkout belongs to. Ignore it in
`.git/info/exclude`, which holds for this clone, or in your global gitignore
(`~/.config/git/ignore`), which holds for all of them. Do not use the repository's `.gitignore`: it is
pushed, and the line names wf. On your other machines, ignore the file in the clone before `wf join`,
which writes it there.

`--without-trace` starts the [policy](policy.md) with these settings:

```toml
[commits]
attribution = "principal"

[merge]
landing = "commits"
task_reference = "omitted"
```

For a workforce you already have, set them with `wf policy edit`. They hold for work submitted from
then on.

wf does not push to your origin in merge mode `local`. Merged work comes into your checkout, and you
push it: `git push origin main`. Name the origin, as `wf init` made wf's own repository the upstream
of `main`. To have wf open pull requests instead, set [merge mode `origin`](origin.md).

## What each setting does alone

| Setting | Alone, it | What still shows without the others |
|---|---|---|
| `attribution = "principal"` | puts your name and email from the git config on every commit, and refuses commit messages that name an agent or credit its tools | merge commits and pull requests name the task |
| `task_reference = "omitted"` | leaves the task out of merge commits, squashed commits and pull requests, and refuses commit messages that refer to one | agents are the authors of their commits, `@ada/coder` |
| `landing = "commits"` | puts the agent's commits on the branch as they are, without a merge commit | the agents as authors; the task in pull requests |

`landing` is about the shape of the history. `"squash"` leaves no trace either: the work is one
commit, with a message the agent writes. With `"merge"` and the other two settings nothing is named,
but each task leaves a merge commit, `Merge: Parse durations`. See
[What the history shows](policy.md#what-the-history-shows) for the details.

## What the mode covers

- **Commits**: author, committer, message and signature. Merges cannot be signed with the device key,
  which names a device of the workforce.
- **Branches**: `wf/<item>` branches stay in wf's own repository. A pull request comes from a branch
  named after the title of the task, such as `parse-durations-3fa94c`.
- **Pull requests**: title and body are what the agent wrote for them.

## What it does not cover

- **Your own checkout.** It has `.workforce.toml`, the remote `wf` and its branch `wf/main`, which
  `git status` and `git branch -vv` name. A normal push sends none of that; `git push --mirror` would
  send `refs/remotes/wf/main`.
- **Earlier history.** What landed before you changed the policy keeps its names and messages, and so
  do work submitted before and pull requests already open. wf does not rewrite them.
- **A `.workforce.toml` that was already committed.** Ignoring has no effect on a file git tracks. Take
  it out with `git rm --cached .workforce.toml` and commit that; the file stays in your checkout, but
  other clones lose theirs when they pull and need it put back. The earlier commits still have it.
- **What agents write in files.** Their brief tells them to leave tasks and agents out of code and
  comments, but only commit messages are checked. Look for it when you review.
- **Missing signatures.** Agents commit unsigned by default, and with `landing = "commits"` their
  commits land that way. Where your own commits are signed, that sets them apart: set
  `agent_signing = "as_configured"` in the
  [machine config](machine-config.md#commits-and-signatures), or use `"squash"`, whose commit is signed
  as your git config says.
