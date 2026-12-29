# workforce (`wf`)

**Run a team of coding agents across your own machines, from your terminal, and decide what gets merged.**

<p align="center"><img src="docs/images/demo.gif" alt="The wf dashboard at work: four tasks wait, three agents start on them and the tasks turn active, the agents' live transcripts and the Agents tab show them working, the principal reads the diff of a submission and approves it, a second approval unblocks the last task, and an agent starts on it" width="100%"></p>

One coding agent in a terminal is easy to follow. With several, you have to remember which one waits
for an answer, keep them out of each other's files, and review more code than you can keep up with.

With `wf` you write down the work as **tasks**. A daemon on your machine starts **agents** (Claude Code,
opencode, Codex, Gemini CLI) on them, each in its own clone of the repository, on the task's own
branch. Their questions and submissions come to one inbox. You review, or have another agent review,
and approved work is merged into your target branch.

- **Your machines work as one.** Your laptop, desktop and VM share the tasks and all run agents. They
  sync peer to peer, encrypted end to end: no account, and no server to run. They find each other
  through the public relays and address lookup of [iroh](https://iroh.computer); you can
  [run your own relay](docs/guide/machines.md#syncing).
- **Agents are held in a sandbox.** They run in [nono](https://nono.sh) and cannot read your checkout or
  write to your home unless you allow it. Of the
  [supported provider logins](docs/guide/machine-config.md#what-the-login-proxy-does) you pass on, they
  see only a placeholder.
- **You can ask why a line is there.** `wf blame src/main.rs:42` goes from a line an agent wrote to its
  task, the agent's reports and the conversation in which it was written.
- **Every step is on record.** Tasks, reviews and merges are events in a signed log, and each of your
  machines keeps a copy.

wf is built with wf: agents write most of its code, as tasks like the ones below.

> [!WARNING]
> wf is in early, rapid development. Expect breaking changes between versions, including to the
> event log, the policy and the machine config.

## Install

wf runs on macOS and Linux. You need Rust 1.100 or later, git 2.38 or later, [nono](https://nono.sh) 0.84.0 or
later, in which agents run
([or a machine that is a sandbox](docs/guide/machine-config.md#without-nono)), and at least one harness, logged
in, with its ACP (Agent Client Protocol) adapter on your `PATH`:

```sh
claude-agent-acp                 # Claude Code
opencode acp                     # opencode
codex-acp                        # Codex
gemini --experimental-acp        # Gemini CLI
```

Then build `wf`:

```sh
git clone https://github.com/eulervoid/workforce && cd workforce
cargo install --locked --path crates/wf-cli   # installs `wf` into ~/.cargo/bin
```

With Nix, `nix profile add .` installs `wf` with git and nono, and `nix develop` gives a
shell with the toolchain, `just`, git and nono. The flake covers Linux and Macs with Apple silicon.

### Upgrading

Read the [changelog](CHANGELOG.md), then rebuild `wf` and restart the daemon, which runs the old
build until then:

```sh
git pull
cargo install --locked --path crates/wf-cli   # or `nix profile upgrade --all`
wf daemon restart
```

The new daemon resumes the sessions of the old one where their harness supports that. Upgrade all
your machines, and the other members theirs: two versions that do not speak the same protocol do
not sync until both are upgraded. All 0.1.x versions read each other's logs; should a later version
not read yours, see [Moving to a new event version](docs/guide/machines.md#moving-to-a-new-event-version).

## Quick start

In the repository the agents should work on, create a workforce, define an agent that starts on
its own, and start the daemon:

```sh
cd ~/src/app
wf init --name app
wf agent add --harness claude-code --start auto
wf daemon start
```
```
created workforce "app" (vyxpmlnxamsk37bpvfy7x6ba52ck3vpkhwjn3dhtkarek5zkr7ka)
you are @ada
merged work comes into this checkout with `git pull` and your commits go out with `git push`: wf/main
...
defined agent cecilia; this device runs it, `wf device edit --agent` changes that
the daemon runs (pid 48213); it logs to /Users/ada/.local/share/workforce/daemon.log, shown by `wf daemon log`
```

You are `@ada`, the **principal**: the person the agents work for. `wf init` writes
`.workforce.toml`; commit it, so that clones on your other machines find it, or keep wf out of what
others see of the repository: [Working without a trace](docs/guide/without-a-trace.md). It also adds wf's own
repository as the remote `wf` of your checkout. The two follow each other: `wf` brings merged work
into your checkout, and sends your own commits on `main` to wf's repository before agents start from
it; when they diverge, it says what to run.

Set up the sandbox of this machine, without which no agent starts:

```sh
wf sandbox init                  # has agents run in nono, and tries it out
```

Agents then see only a placeholder of the logins you pass on
([how that works](docs/guide/machine-config.md#what-the-login-proxy-does)). What they may reach on top is
said in [a nono profile](docs/guide/machine-config.md#what-you-allow-on-top).

Your login of the harness may not be found in it: Claude Code needs a token passed on to it, for
example. [Harness logins](docs/guide/machine-config.md#harness-logins)
says what each harness needs.

Add a task. The `- [ ]` lines are **steps** the agent ticks off and reports on:

```sh
wf task add --open --title "Parse durations in policy" --priority P1 --body "$(cat <<'EOF'
Accept `2h`, `30m` and `1h30m` wherever the policy takes a duration.

- [ ] Parse durations with humantime
- [ ] Error messages name the field
- [ ] Tests for both
EOF
)"
```
```
created #k3f7ab
 TASK (STATE)      PRIORITY  TITLE                      STEPS  BLOCKING
 ○ #k3f7ab (open)  P1        Parse durations in policy  0/3
```

`--open` releases it at once; without it a new task is a draft, which nothing starts until `wf task open`.
Within seconds the daemon starts `cecilia` on it. Open the dashboard to follow along:

```sh
wf                               # what waits on you, who works on what; `?` lists the keys
```

The dashboard starts the daemon itself when none runs, so `wf` alone is enough to get going.

To have approved work go to GitHub as pull requests, merged by your CI and branch protection, set
`[merge] mode = "origin"` in the policy ([origin.md](docs/guide/origin.md)).

When the agent is done, it submits, and the review waits for you:

```sh
wf inbox
```
```
 WAITING           ID       TITLE                      WHAT
 principal_review  #k3f7ab  Parse durations in policy  review of 3e8a1c4f: `wf task diff`, then `wf review`
```

Look at the work, then approve it or send it back:

```sh
wf task show k3f7                # the task, its comments, the agent's reports
wf task diff k3f7                # the diff, in your pager

wf review k3f7 --approve         # merged into main as `Merge #k3f7ab: Parse durations in policy`

wf comment k3f7 "Name the field in the error." --request-change
wf review k3f7 --request-changes # back to the agent, on the same branch
```

All of this works in the dashboard too: `enter` on a session opens its live transcript, `c`
comments on a task, `D` opens the diff, `v` reviews.

## Everyday use

```sh
# What is going on
wf                               # the dashboard: keep it open next to your editor
wf inbox                         # blockers, reviews, merges, permission requests
wf status                        # a summary, and what to do next
wf log --follow                  # the whole log, then events as they arrive; an id for one task
wf blame src/main.rs:42          # why a line is there: its task, the reports, the conversation

# Tasks
wf task list --ready             # what can be worked on now
wf task add --title "…"          # a draft: held back until `wf task open`
wf task open k3f7                # release it: an agent can start on it
wf task link k3f7 --depends-on x7k2      # k3f7 starts once x7k2 is done
wf comment k3f7 "Use PolicyError." --resolve q4tz    # answer a blocker

# Sessions
wf session watch k3f7            # the transcript of the task's latest session
wf session start k3f7 --agent cecilia   # start an agent by hand
wf session allow s4k2            # or deny: answer a permission request
```

Agents run in a sandbox and are allowed what they ask inside it by default. An agent with
`--permissions ask` holds each request for the deciders of your machine config, and then for you.

Every command explains itself (`wf <command> --help`), offers a picker at a terminal when you leave
out the task or session, and prints machine-readable output with `--json`.

## Agents, review and policy

```sh
wf agent add reviewer --harness codex --role review --capability review    # an agent that reviews
wf harness models claude-code                                # the models a harness offers
wf device edit --max-sessions 3 --agent cecilia=2            # what this machine runs
wf task add --open --title "…" --review light                # reviewed by an agent, not by you
wf policy edit                   # task defaults, review and recovery levels, the merge target
```

Tasks are reviewed by you by default (`manual`). The other review levels hand the review to an agent
(`light`, `standard`), or to an agent and then you (`critical`). The policy is part of the log,
signed by you, so every machine follows it. What only one machine should do (the sandbox, the
agents' environment, notifications, commit signing) is in its machine config,
`~/.config/workforce/config.toml`, which is never synced.

## Several machines

Add your other machines, a desktop or a VM, so they sync the log and run agents too:

```sh
wf invite device                 # on a machine with your principal key; prints a wfi2... code
wf join wfi2... --name vm        # on the other machine, inside a clone of the repository
wf daemon start                  # on both: they find each other and sync
```

Invite another person as a member, with their own principal key, agents and inbox. Members trust each
other: all code and every transcript are open to them.

```sh
wf invite member bob             # owners; prints a wfi2... code for @bob
wf join wfi2... --name bobs-laptop   # on bob's machine, inside a clone of the repository
```

See [machines.md](docs/guide/machines.md#adding-a-member) for how a member differs from a device.

## Guides

- [tasks.md](docs/guide/tasks.md): states, steps, dependencies, comments, blockers, change requests
- [agents.md](docs/guide/agents.md): harnesses, defining agents, reviewers and supervisors, sessions
- [review-and-merge.md](docs/guide/review-and-merge.md): review levels, your review, the merge, recovery
- [dashboard.md](docs/guide/dashboard.md): the dashboard and its keys, `wf inbox`, `wf status`, `wf log`
- [machine-config.md](docs/guide/machine-config.md): sandbox, environment, storage, checks, signing, notifications
- [permissions.md](docs/guide/permissions.md): permission requests and their deciders
- [policy.md](docs/guide/policy.md): the policy and its defaults
- [origin.md](docs/guide/origin.md): merging through GitHub pull requests instead of in wf
- [without-a-trace.md](docs/guide/without-a-trace.md): keeping wf out of what others see of the repository
- [machines.md](docs/guide/machines.md): creating a workforce, several machines, the daemon as a service, keys, forks, backups

How wf works inside, and where it is going: [docs/SPEC.md](docs/SPEC.md).

## Working on wf

`just check` needs [`cargo-nextest`](https://nexte.st), which `nix develop` brings along.

```sh
just check                                                  # formatting, clippy and all tests
PROPTEST_CASES=10000 cargo test --release -p wf-core        # the 10k-case property tests
cargo test --release -p wf-store -- --ignored --nocapture   # the 100k-event startup check
cargo test --release -p wf-net --test scale -- --ignored --nocapture   # a 100k-event join
cargo test --release -p wf-net --test simulation -- --ignored   # 1,000 random sync schedules
```

## License
Workforce is licensed under [GPL-3.0-only](LICENSE).
