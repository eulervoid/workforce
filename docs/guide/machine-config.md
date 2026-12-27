# The machine config

The policy says how the workforce works, and it syncs to every machine. What only makes sense on
one machine lives in its **machine config**: the sandbox agents and checks run in, the environment
they get, how commits are signed, how you are notified, the colours of `wf`, and who decides
permission requests (see [permissions.md](permissions.md)). It is never synced, so another machine
can never make yours run a program or call a paid API.

The file is `~/.config/workforce/config.toml`, or `$XDG_CONFIG_HOME/workforce/config.toml` when that
is set. Without a file, every default below applies, and no agent starts until
[a sandbox](#the-sandbox) is set up. Unknown keys are an error, so a typo does not
pass silently. The daemon reads the file anew each time it needs it, so a change applies to the next
session or permission request without a restart.

A file that cannot be read keeps every agent from starting. `wf daemon start` and `restart` refuse
it, naming the key and its line, and leave a daemon that runs as it is. A daemon that runs, or one
that started by itself, shows it in `wf inbox`, `wf status` and the dashboard as a machine fault
until the file is fixed: no agent starts meanwhile, and the sessions an earlier daemon left live wait
and resume once it is. Permission requests go to you, with the reason. You are
[notified](#notifications) with the command the daemon last read; if it has read none since it
started, its log says that it cannot tell you.

A complete example:

```toml
[sandbox]
kind = "nono"

[environment]
set = { CARGO_TARGET_DIR = "~/.cache/workforce/target", CARGO_HOME = "~/.cache/workforce/agents/cargo" }

[agent.coder]
environment = { set = { RUST_LOG = "debug" } }
sandbox_profile = "docs"

[scrub]
exceptions = ['ops@acme\.dev']

[commits]
agent_signing = "unsigned"
merge_signing = "as_configured"

[notify]
command = ["terminal-notifier", "-title", "wf: {title}", "-message", "{what}"]

[check]
max_timeout = "15m"

[permissions]
guidance = "Allow reading anything and writing in the agent's repository. Ask about the network."

[acp]
protocol = "v2"

[acp.harness.gemini-cli]
protocol = "v1"

[continue_within]
claude-code = "55m"

[theme]
accent = "#1e50a0"
state.review = "bold yellow"
```

## The sandbox

wf runs every agent, its judges, the `[prepare]` command and the [checks](#checks) in
[nono](https://nono.sh), which confines them. Until `[sandbox]` says so no agent starts, and
`wf inbox` says it as a machine fault while an agent is to start on this machine. Install nono 0.84.0
or later, so that it is on the daemon's `PATH`, and set it up:

```sh
wf sandbox init                  # writes `kind = "nono"` and tries it out
wf sandbox check                 # tries it out again
```

These are all the keys, with their defaults:

```toml
[sandbox]
kind = "nono"        # or "off" or "external", which take none of the keys below
login_proxy = true   # agents see a placeholder of their logins
gpu = false          # agents use the GPU, and with it the graphics driver
keychain = false     # macOS: agents read your login keychain
local_udp = false    # macOS: agents use UDP on localhost
isolate = "auto"     # Linux: agents have a localhost of their own; or "always", "never"
```

A change takes effect in sessions that start afterwards. An agent may:

* write in its own repository and temporary files, and talk to the daemon (your own checkout is
  not readable to it, unless you allow it);
* write the config, state and sessions of its harness, which wf keeps in
  `~/.local/share/workforce/harness/<harness>` instead of your `~/.claude`, `~/.codex` and so on;
* reach model APIs, git hosts and package registries. About any other domain
  [you are asked](#domains-that-are-not-listed).

It writes nowhere else, your home included: what an agent writes in `~/.cache`, `~/.npm`, `~/.bun`,
`~/.cargo` or a harness's directory would run the next time *you* run `npx`, a global install,
pre-commit, a build or the harness, outside the sandbox. Because the sandbox holds agents in, an agent
with `--permissions allow` (the default) is allowed what it asks without anyone being asked.

### What you allow on top

Which domains and files agents may reach on top is said in a nono profile of yours, such as
`~/.config/nono/profiles/my-game.json` (`nono profile guide` describes the format):

```json
{
  "meta": { "name": "my-game" },
  "extends": "default",
  "filesystem": {
    "read": ["~/assets"],
    "allow": ["~/.cache/workforce"]
  },
  "network": {
    "allow_domain": ["*.example.com"],
    "deny_domain": ["*.doubleclick.net"]
  }
}
```

`allow` under `filesystem` is reading and writing; what an agent writes there you may run later. The
machine config says which workforce gets which profile, by the id that `wf status` prints:

```toml
[sandbox]
kind = "nono"

[sandbox.profiles]
default = "wf-agents"    # of every workforce without one of its own
zrdheir4ul3nbikzysrfazp3gji3qydrdijuipbcteaexzn4j4ka = "my-game"
```

The agents, judges, `[prepare]` and checks of the workforce all get the profile. Without
`default`, a workforce that is not named gets your profile `default` if you have one, and otherwise only
what wf allows itself.

To give one agent another profile, name it for the agent. It replaces the one of the workforce for
the agent's sessions, their `[prepare]` and the agent as a judge; checks keep that of the workforce:

```toml
[agent.coder]
sandbox_profile = "docs"
```

wf reads the profile, with those it `extends`, and writes one of its own from it for nono. It takes
these keys:

| Key | What of it |
|---|---|
| `extends` | your own profiles and `default`, not those of a nono pack |
| `filesystem` | everything |
| `network` | `allow_domain`, `deny_domain`, `open_port`, `listen_port`, `connect_port` and the ranges of the first two, `custom_credentials`, and `credentials` with names from `custom_credentials` |
| `groups`, `session_hooks`, `meta`, `$schema` | everything |

Any other key is an error, so that nothing you wrote is silently left out.

**What wf denies stays denied.** An agent never reads wf's keys and the machine config, and never writes
git's config, nono's config with your profiles, nono itself or your session hooks. A profile that lets
agents write one of these, or a directory with one of them in it such as `~`, is refused, as is a
`bypass_protection` for one. What is wrong with a profile is said with its file and key by
`wf sandbox check`, and by `wf inbox` while an agent is to start; no agent starts with it.

### Domains that are not listed

When an agent connects to a domain that neither wf nor your profile lists, the
[deciders](permissions.md#domains) are asked, and then you. In the profile you choose how much:

* `"allow_domain": ["*"]` lets agents reach every domain without asking anyone, except for those in
  `deny_domain`. An agent can then send whatever it reads anywhere, also when a web page it read
  talked it into that. Its tools may still ask: that is `--permissions ask` of the agent.
* A domain in `allow_domain` or `deny_domain` is allowed or refused without asking. `deny_domain` also
  takes away what wf allows itself.
* Everything else is asked about, and refused for an agent with `--permissions deny`.

Checks, judges and `[prepare]` have nobody waiting for an answer: a domain they need goes in the profile.

### Without nono

`kind = "off"` runs agents with your own privileges. Then an agent set to `allow` is asked instead:
each permission request goes through the deciders and then to you. Agents then use your own harness
directories and caches.

`kind = "external"` is for a machine that is a sandbox itself, such as a container or a virtual
machine: agents run as with `"off"`, but an agent set to `allow` is allowed what it asks without
anyone being asked. Whatever the machine can reach, its agents can reach too.

```toml
[sandbox]
kind = "external"
```

To use another sandbox than nono, run wf itself in it, with `kind = "external"`.

### What to know about nono

Agents read system files, tool chains and what is allowed, and nothing else in your home. No commands
are denied: what keeps an agent from pushing or publishing is that it reads no credentials.

An agent is told with its brief that `nono why --self` says why a path or a domain is refused.

`keychain = true` lets agents on macOS read your login keychain, where Claude Code keeps its login,
and with it what other programs keep there, such as the token of `gh`. A token of their own is safer:
see [Harness logins](#harness-logins).

`gpu = true` is for a game or another program that draws with the GPU, which finds none otherwise.
Agents then reach the graphics driver too, in which a malicious program may find a hole. On macOS it
was tried on Apple Silicon, the only Macs nono supports it on; on Linux it was not tried with a GPU,
and without one nothing starts with it.

`local_udp = true` is for tests of a program that talks over QUIC, such as with iroh: agents cannot
use UDP otherwise. On macOS they can then send UDP to every program that listens on your localhost,
and see your network interfaces and routes; other machines stay out of reach. On Linux nono refuses
all UDP, whatever the config says.

Agents have a `TMPDIR` of their own, `/tmp/wf-agents-<uid>`. Tests connect to the Unix sockets they
make there, but not to those of your programs.

On macOS agents reach every port of your localhost, so a service that trusts whoever connects from
your machine trusts them too.

wf was tested with nono 0.84.0. It does not run an older one, and uses a newer one if it passes
[what wf tries out](#what-wf-tries-out); `wf status` and `wf sandbox check` then say that wf was not
tested with it.

**On Linux**, what was tried is Ubuntu 24.04 with kernel 6.8 on ARM. No agent session was tried, and
nothing on x86.

* **`isolate` chooses how much agents share with you.** With `"always"`, agents have a localhost and a
  `/tmp` of their own, except for their `TMPDIR`: tests can listen on any port, and servers on your
  localhost are out of reach. It needs user namespaces, which Ubuntu gives only programs with an
  AppArmor profile. With `"never"`, they share your `/tmp` and your localhost, on which they can
  listen on ports 1024 to 65535 they name; a test that asks the system for a free port (port 0)
  fails. `"auto"` isolates agents where nono can start that way, and `wf sandbox check` says so when
  it cannot. For the AppArmor profile, save this as `/etc/apparmor.d/nono`, with the path of your
  nono, and run `sudo apparmor_parser -r /etc/apparmor.d/nono`:

  ```text
  abi <abi/4.0>,
  include <tunables/global>
  profile nono /usr/local/bin/nono flags=(unconfined) {
    userns,
  }
  ```
* **An agent in nono cannot open a terminal**, as your own are in the same `/dev/pts`: a test that
  needs one fails, unless your profile allows `/dev/pts` and `/dev/ptmx`, with which an agent can
  also read and write your terminals.
* **An agent in nono can end your processes**, the daemon included, isolated or not.

### What wf tries out

Before the first agent starts in nono with a profile, and again once nono, `[sandbox]`, the profile, wf
or the harness changed, the daemon runs a process of its own in it. The process has to write in its
directory and that of the harness, reach the daemon, look at its output, which has to arrive in a log,
and end with its own exit code. It must not read a file among wf's keys, write a file next to its
directory, or connect to another socket than the daemon's. If any of this is wrong, no agent starts,
and `wf inbox` says what. The process also tries to connect to `1.1.1.1` directly, past nono's proxy;
`wf sandbox check` says whether that got out.

**This finds a sandbox that is not set up right. It does not prove that the sandbox is safe**: how well
it holds is up to nono and to what you allow.

### Harness logins

The harness's directory of wf's is shared by the agents of the machine, so it is set up once. Your
own settings, instructions, skills and MCP servers of the harness do not apply to agents. Whether
your login is found there depends on the harness:

| Harness | Your login in the sandbox |
|---|---|
| `claude-code` | set `CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`) or `ANTHROPIC_API_KEY`; on macOS it is also found in the keychain, if you let agents read that ([`keychain = true`](#what-to-know-about-nono)) |
| `codex` | set `CODEX_API_KEY` or `OPENAI_API_KEY` |
| `gemini-cli` | set `GEMINI_API_KEY` |
| `opencode` | API keys of providers from the environment work when set; OAuth logins (Claude, Copilot, ChatGPT) are not found |

```toml
[environment]
set = { CLAUDE_CODE_OAUTH_TOKEN = "sk-ant-oat01-…" }
```

Keep the config to yourself then (`chmod 600 ~/.config/workforce/config.toml`); agents cannot read it.
`inherit = ["CLAUDE_CODE_OAUTH_TOKEN"]` works too, but **on macOS agents can then read the real value**:
there a process sees the environment of your other processes, so that of the daemon and of whatever else
you started with the variable, such as an editor from a shell that exports it. On Linux nono keeps
agents from looking.

#### What the login proxy does

Of these variables agents get a **placeholder** instead of the real value. nono puts the real value
into the requests to the provider's own host, and to no other:

| Variable | Tried with |
|---|---|
| `CLAUDE_CODE_OAUTH_TOKEN` | Claude Code 2.1 |
| `ANTHROPIC_API_KEY` | Claude Code 2.1, OpenCode |
| `CODEX_API_KEY` | Codex 0.180 |
| `OPENAI_API_KEY`, `GOOGLE_GENERATIVE_AI_API_KEY`, `MISTRAL_API_KEY`, `OPENROUTER_API_KEY` | OpenCode |
| `GEMINI_API_KEY` | Gemini CLI 0.74 |

They were tried on macOS, with made-up keys and a stand-in for the provider. What to know:

* **Agents can still use the login** while they run, with any program and as much as they like. They
  cannot take it along.
* **Every other variable you pass on is visible to agents**, unless you
  [hide it too](#hiding-another-login). So is a login they read from a file or the keychain.
* **One login for each host.** If both `ANTHROPIC_API_KEY` and `CLAUDE_CODE_OAUTH_TOKEN` are set, the API
  key is used; `CODEX_API_KEY` goes before `OPENAI_API_KEY`, and `GEMINI_API_KEY` before
  `GOOGLE_GENERATIVE_AI_API_KEY`, for every harness.
* **Codex starts about 10 seconds later**, as nono refuses its WebSocket and it then goes on over HTTPS.
* **nono opens the TLS connections** to the provider of a login, on your machine.

nono gets each login in a file only you can read, in `~/.local/state/wf-logins`, which agents cannot
read. It is gone before the agent starts, and a `before` under `session_hooks` of your profile runs
after that. If wf and nono are killed in that moment, the next start with a login removes it.

With `login_proxy = false` agents see the real value of every login you pass on, each harness uses its
own, and Codex starts at once. An agent talked into sending its environment somewhere then gives your
logins away, so give agents logins you can revoke, with a spending limit where the provider has one.

#### Hiding another login

A login of another provider, or of a service your agents use, is hidden in the same way by a
`custom_credentials` in [your profile](#what-you-allow-on-top):

```json
"network": {
  "allow_domain": ["api.example.com"],
  "credentials": ["example"],
  "custom_credentials": {
    "example": {
      "upstream": "https://api.example.com",
      "credential_key": "env://EXAMPLE_API_KEY",
      "inject_header": "Authorization",
      "credential_format": "Bearer {}"
    }
  }
}
```

`env://` names a variable of [`[environment]`](#the-environment). wf hands its value to nono in a file
as well, and agents see a placeholder. This works with `login_proxy = false` too; with `true`, a host
wf has a login for itself is refused.

#### A login in a file

To give agents your own login stored in a file instead, point the harness at your directory, and allow
writing it in [your profile](#what-you-allow-on-top), as a token refresh rewrites the file. Agents then
also run with, and can change, your settings of that harness, hooks and MCP servers included:

```toml
[environment]
set = { CODEX_HOME = "~/.codex" }
```
```json
"filesystem": { "allow": ["~/.codex"] }
```

The variables are `CLAUDE_CONFIG_DIR` (`~/.claude`), `CODEX_HOME` (`~/.codex`), `GEMINI_CLI_HOME`
(`~`, with `~/.gemini` in `allow`) and, for OpenCode, `XDG_DATA_HOME` (`~/.local/share`, with
`~/.local/share/opencode` in `allow`). `inherit` works too, with the daemon's value. When a harness
says at start that it needs a login, the session ends and `wf status` says so; while the harness keeps
its state in wf's directory, it also names these ways.

## The environment

Agents do not get the daemon's environment. They get:

* what wf sets: its own `WF_*` variables, `PATH`, their git identity and, in
  nono, the directory of their harness;
* what every program expects: `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `LANG`, `LC_ALL`,
  `LC_CTYPE` and the `XDG_*_HOME` directories;
* what the machine config names.

So the API key a model decider uses does not reach the agents unless you pass it on.

```toml
[environment]
inherit = ["NPM_TOKEN"]  # passed on from the daemon's environment, when it is set
set = { CARGO_TARGET_DIR = "~/.cache/workforce/target" }
```

Values under `set` are expanded when the config is read: `~`, `$NAME` and `${NAME}` come from the
daemon's environment, and `$$` is a literal `$`. A variable that is not set is an error. A relative
path is relative to the agent's directory, its repository. wf's own variables (`PATH`, `WF_*`,
`GIT_AUTHOR_NAME`, `GIT_COMMITTER_NAME`, `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_*`, `GIT_CONFIG_VALUE_*`) cannot be set or inherited here; the
variables of a harness's directory can, and replace wf's: with your value under `set`, or under
`inherit` with the daemon's, or none when the daemon has none, so the harness uses its default.

The values of these variables are [scrubbed](#keys-and-personal-data) from transcripts and from what
agents write, as most are keys. Name those that hold no secret, such as the path of a cache, under
`not_secret`; otherwise their values are missing where you read what an agent did:

```toml
[environment]
inherit = ["NPM_TOKEN"]
set = { CARGO_TARGET_DIR = "~/.cache/workforce/target" }
not_secret = ["CARGO_TARGET_DIR"]
```

Setting a variable allows nothing by itself: a directory an agent is to write to goes in
[your nono profile](#what-you-allow-on-top) as well.

### A shared build cache

Each task gets its own repository, so each would build from scratch. One build directory for every
repository saves the time and the disk. Set it, and allow it in [your nono
profile](#what-you-allow-on-top); make the directory first, as nono leaves out what is not there:

```toml
[environment]
set = { CARGO_TARGET_DIR = "~/.cache/workforce/target" }
```
```json
"filesystem": { "allow": ["~/.cache/workforce/target"] }
```

The same works for other build tools with a cache directory set by a variable.

### Caches of package managers

wf gives agents no caches: cargo, npm, bun, uv or pre-commit run in the sandbox cannot write theirs
in your home, so a build that downloads dependencies fails. Give agents caches of their own, in one
directory apart from yours, as what an agent puts there is code your tools would run:

```toml
[environment]
set = { CARGO_HOME = "~/.cache/workforce/agents/cargo", npm_config_cache = "~/.cache/workforce/agents/npm", BUN_INSTALL = "~/.cache/workforce/agents/bun", XDG_CACHE_HOME = "~/.cache/workforce/agents/cache" }
```

and let them write there in [your nono profile](#what-you-allow-on-top):

```json
"filesystem": { "allow": ["~/.cache/workforce/agents"] }
```

Agents then download the crates and packages once for the machine. Your `~/.cargo/config.toml`
does not apply to them, and nothing they install globally lands on your `PATH`. Checks run with
the same environment and sandbox, so they need the same setup.

## Keys and personal data

Every member can read every transcript, and what an agent writes into the log is there for good. So
the daemon scrubs both before it writes them, and puts the kind in place of what it found, in
capitals, such as `[GITHUB_TOKEN]`:

* **the values of the variables you give agents** (`[environment]`, of all agents on this machine),
  unless marked `not_secret`, as they are and in JSON, base64, hex and URLs, as the name of the
  variable: `[ANTHROPIC_API_KEY]`. Values shorter than 8 characters stay. A value of several lines is
  also found line by line;
* **keys and tokens with a known form**: those the rules of
  [gitleaks](https://github.com/gitleaks/gitleaks) know, private keys, and passwords and tokens in
  URLs and `Authorization` headers;
* **e-mail addresses**, as `[EMAIL]`, except those git publishes already (the authors, committers and
  co-authors in wf's repository, and the address your commits get) and those of nobody, such as
  `ann@example.com` or `noreply@...`.

**This does not find everything.** A key without a known form that you did not give agents through
`[environment]`, a password in a sentence, the name, address or phone number of a person: nothing
recognises them, and they are written as they are. So is a key an agent splits or encodes in some
other way. Do not give agents what the other members must not see.

It applies to the transcripts of sessions on this machine, to the comments, reports, notes and drafts
of its agents, and to what the daemon quotes, such as the output of a failed check. It does not
apply to:

* what you write yourself;
* the work: commits, diffs of the work and [snapshots](dashboard.md) are the code, and stay as the
  agent made them;
* **transcripts and comments written before wf scrubbed them**: they are left as they are, and other
  members can still read them. Replace a key that is in one;
* what the harness keeps itself, in `~/.local/share/workforce/harness`, which stays on this machine.

Text an agent writes shows up in its transcript line by line, as a key may come in two parts; a line
it has not ended shows up once it does something else.

`[scrub]` adds forms of your own, and exceptions:

```toml
[scrub]
exceptions = ['ops@acme\.dev', '.*@lists\.acme\.dev']

[[scrub.pattern]]
kind = "customer number"         # shown as [CUSTOMER_NUMBER]
regex = 'CUST-[0-9]{6}'
```

Both are [regular expressions](https://docs.rs/regex/latest/regex/#syntax), best in single quotes. A
pattern scrubs what it matches, or its first group if it has one. An exception keeps what it matches
from start to end, whatever would scrub it except the value of a variable: that takes `not_secret`.
A session keeps the config it started with; a change applies to the next one.

`wf session show <session>` counts what was scrubbed, by kind and never with the value, on the
machine the session ran on:

```text
  scrubbed 3 × ANTHROPIC_API_KEY, 1 × EMAIL
```

## Storage

A shared build cache mixes the builds of different branches; one in each repository (cargo's default
`target`, without `CARGO_TARGET_DIR`) does not, but each takes its own space, also while its task
waits in review. With a budget, the daemon keeps the caches in the repositories under it: when a session
ends and when the daemon starts, it deletes the caches of the least recently built repository that no
session runs in, whole, until the rest fits. It measures them at most every 5 minutes, unless the disk
is full, and the budget is that of each workforce, not of the machine. A cold build the next time is the only cost. Without
`[storage]`, nothing is deleted. `wf status` shows what the caches take.

```toml
[storage]
budget = "20GB"
caches = ["target"]              # paths inside a repository that can be rebuilt
```

The repository of a review goes when the review ends, the repository of a task when it is done or
cancelled, and a daemon that starts removes whatever else is left in its repositories directory.

## Preparing a new repository

`[prepare]` names a command the daemon runs in each repository it makes for a session, the
repository of a task at its first session and that of each review, before the agent starts. Later
sessions on the task continue the repository as it is, without running it again. It runs without a
shell, in the sandbox and environment of the session's agent (a script next to the machine config is
out of reach there; keep one elsewhere, and let agents read it in [your nono
profile](#what-you-allow-on-top)), and gets `WF_CHECK_DIRECTORY`: the
workforce's check worktree, where the checks build the merge results, so its build output is close
to the tip of the target. It is not there before the first check, and it may change while the
command reads it, as a check can run at the same time.

```toml
[prepare]
run = ["sh", "-c", "cp -c -R \"$WF_CHECK_DIRECTORY/target\" target || true"]
timeout = "10m"                  # the default
```

The session starts at once and its task is `active` while the command runs; its agent starts after
it. A command that fails or runs longer than its timeout ends the session `failed`, with the end of
its output and the path of its whole log in the comment that says why, and the repository is
removed, so the next start makes and prepares it again; so is one whose session is stopped while the
command runs. A cache that may be missing, as above, ends in `|| true`. The command runs once per
repository, so the time it takes is waited for once per task, but sessions do not wait for each
other's: keep it quick, as by leaving out caches the agents' builds do not use.

What to copy depends on the build tool:

* **Cargo**: copy `target`, as above. On macOS, `cp -c` clones the files, which takes seconds and no
  space until one of the copies changes; on Linux, `cp --reflink=auto -R` does the same where the
  file system can. The dependencies are fresh; the crates of the repository build again, as their
  files are newer than the copy. Without `CARGO_INCREMENTAL = "0"` the copy carries
  `target/debug/incremental` too. `[storage]` counts each copy at its full size, whatever the clones
  share.
* **npm, bun, uv**: a copied `node_modules` or `.venv` often does not work in another directory. Their
  package caches ([Caches of package managers](#caches-of-package-managers)) make an install fast,
  so the command can install: `["npm", "ci"]`, `["uv", "sync"]`.

## The protocol

wf speaks to the harnesses over ACP, the Agent Client Protocol, in version 2 by default, and in
version 1 to a harness that offers only v1. `[acp]` chooses the highest version for every harness on
this machine, and `[acp.harness.<name>]` for one harness, instead:

```toml
[acp]
protocol = "v2"                  # "v2", the default, or "v1"

[acp.harness.codex]
protocol = "v1"                  # codex is spoken to in v1, the others in v2
```

v2 is unstable upstream: its SDK has it behind the `unstable_protocol_v2` feature, and a minor
release may change it. wf pins `agent-client-protocol` to its minor version, so its own side
changes only when the SDK is updated on purpose (see [the harnesses in the SPEC](../SPEC.md#12-harnesses)).
A harness updated on the machine may speak a newer draft of v2 than wf does. When the two do not
understand each other, the session fails, and the task and the daemon log name the harness and the
config that sends it back to v1:

```text
The session failed: coder stopped answering: agent connection failed: Invalid params;
codex was spoken to in ACP v2, which is unstable upstream, and a draft of it may differ between
the harness and wf: `[acp.harness.codex] protocol = "v1"` in the machine config goes back to v1 for it
```

The daemon log says which version each session speaks (`session k3f9ab: claude-code speaks ACP
v2`), and so do the `initialize` lines at the start of its transcript. The change applies to the
next session that starts; one that runs keeps its version, and so does one that is resumed after a
restart, unless its harness is sent back to v1 meanwhile. A session that is resumed in v2 does not
replay its history, where one that a v1 harness can only load does.

## Continuing a conversation

When work comes back, with changes requested or a check that failed at the merge, the next session
[goes on in the agent's conversation](agents.md) as long as the provider still has it in its prompt
cache, and starts a new one after that. How long that is depends on the harness and on how this
machine is logged in to it, so `[continue_within]` says it for each harness, counted from the last
thing the agent sent. These are the defaults; an entry replaces that of its harness:

```toml
[continue_within]
claude-code = "55m"
codex = "25m"
opencode = "never"
gemini-cli = "never"
```

`"never"` always starts a new conversation, and is the default for any other harness. The values stay
a little under the lifetime of the cache (looked up in December 2026):

* **Claude Code** keeps it for an hour on a subscription within its limits, and for 5 minutes with an
  API key, a cloud provider or usage credits
  ([its documentation](https://code.claude.com/docs/en/prompt-caching)). With one of those, set
  `claude-code = "4m"`, or have it keep the cache for an hour with
  `set = { CLAUDE_CODE_PROMPT_CACHE_TTL = "1h" }` in [`[environment]`](#the-environment).
* **Codex**: OpenAI keeps it for at least 30 minutes on GPT-5.6 and later
  ([its documentation](https://developers.openai.com/api/docs/guides/prompt-caching)); this was not
  checked for Codex itself.
* **Gemini CLI** documents no fixed lifetime, and with **opencode** it depends on the provider.

## One agent

`[agent.<name>]` gives one of your agents more, on top of what every agent gets. Where both set the
same variable, the agent's value wins.

```toml
[agent.coder]
environment = { inherit = ["SSH_AUTH_SOCK"], set = { RUST_LOG = "debug" } }
sandbox_profile = "docs"
```

`sandbox_profile` is the exception: the agent gets that [nono profile](#what-you-allow-on-top) instead of
the one of the workforce.

## Checks

The checks of the policy (`[[merge.check]]`) run on the merge result when an agent submits and again
before the target moves, in the workforce's check worktree. They get the environment of every agent, without
`CARGO_TARGET_DIR`, so their build output stays their own. Commits they make, such as those of
tests, are not signed: they read your global git config with signing turned off, so they never sign
with your key. A repository that turns signing on in its own config, as tests of signing do, still
signs.

They run in `[sandbox]`, with the profile of the workforce and not that of an agent, at
submission and at the merge alike: checks run the code of the work they check, and that code never
runs with your privileges. A test that needs what the sandbox does not allow fails in the checks
until the sandbox allows it; or it skips itself when `NONO_CAP_FILE` is set, which nono
sets for what it runs.

```toml
[check]
max_timeout = "20m"              # the longest a check runs here, whatever the policy says
```

A check that passed at submission runs again at the merge only if the target moved, or `[sandbox]`,
the profile or the version of nono changed meanwhile. A check that fails says the sandbox it ran in. `wf check` outside a session runs
them the same way; in a session it runs them in the session's sandbox, with the policy's timeouts.

## Commits and signatures

Agents commit as themselves, `@you/coder`, with the email of your git config, or under your own name
if the policy says so ([What the history shows](policy.md#what-the-history-shows)). They commit
unsigned, so they never wait for a key you have to unlock or approve.

When your git config signs commits (`commit.gpgsign`), the merge commit that brings approved work
into the target branch is signed as you: the signature says you accepted the work. The merge is made
in wf's own repository, `<data>/<workforce id>/git`, so it is the config of that repository and of
your account that counts; `wf init` copied the signing config and the identity of your checkout into
it. Or the daemon signs it with its device's key, which needs nobody to approve it.

```toml
[commits]
agent_signing = "unsigned"       # the default; "as_configured" signs as your git config says
merge_signing = "as_configured"  # the default; "unsigned" never signs, "device" signs with the device key
```

With `merge_signing = "device"`, let git check those merges against the devices of the workforce:

```sh
wf device allowed-signers > .git/allowed_signers
git config gpg.ssh.allowedSignersFile .git/allowed_signers
```

`git log --show-signature` and `git verify-commit` then name the device that signed, as
`<handle>@<device name>`. As that names the workforce, a policy with `attribution = "principal"` does
not go with it: `wf policy apply` refuses it, or this machine merges nothing and `wf inbox` says why.

## Notifications

With a command under `[notify]`, the daemon runs it once for each new entry of `wf inbox`: a
blocker, a review that is yours, sessions that did not finish, a comment that mentions you, a draft
an agent wrote, a permission request, approved work this machine could not merge, something wrong
with the machine (such as a full disk, a lapsed login, or this file itself), a push the target lost,
a target or origin that went its own way, a pull request that waits for you at the origin. An origin,
or `gh`, that cannot be reached is notified only once that has lasted 5 minutes, and a target branch
that wf's repository lacks after a minute.

```toml
[notify]
command = ["terminal-notifier", "-title", "wf: {title}", "-message", "{what}"]          # macOS
# command = ["osascript", "-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run", "wf: {title}", "{what}"]
# command = ["notify-send", "wf: {title}", "{what}"]                                    # Linux
```

The command runs without a shell. In its arguments, `{kind}`, `{item}`, `{title}` and `{what}` are
replaced as `wf inbox` shows them; `{kind}` is one of the
[kinds of `wf inbox`](dashboard.md#wf-inbox), and `{item}` is empty for what is about neither a task nor a bundle,
such as a full disk. What it already told you of is not told again after a restart, but a fault that
went away and comes back is. A command that fails is logged in the daemon's log.

## Colours

`[theme]` sets the colours of the CLI and the dashboard on this machine. Every key is optional;
what you leave out keeps the built-in style. Values use git's color syntax, as in `.gitconfig`: a
foreground, then a background, then attributes, such as `"bold red"`, `"#1e50a0"`,
`"brightblue dim"`, `"black yellow"` or `"normal"`. A colour is a name (`red`, `brightred`, …), a
number of the terminal's palette (`0` to `255`) or `#rrggbb`. The names follow your terminal's
palette; `#rrggbb` does not.

```toml
[theme]
background = "#1b1d23"           # "none", the default, keeps the terminal's own
text = "#d0d0d0"
text_dimmed = "#6c7080"          # a colour in place of the dim attribute
divider = "#3a3d46"
accent = "#1e50a0"
state.review = "yellow"
priority.p1 = "bold yellow"
```

| Key | Built in | What it colours |
|---|---|---|
| `background` | `"none"` | behind every cell of the dashboard, popups included; one colour |
| `text` | the terminal's | text with no other style, in the dashboard |
| `text_dimmed` | `dim` | secondary text: counts, hints, timestamps |
| `text_bold` | `bold` | names, titles, headings, markdown bold |
| `divider` | `dim` | rules, pane separators, the frames of popups |
| `link` | `ul` | what the pointer is over, in the dashboard |
| `accent` | `#1e50a0` | the selection that has the keys; one colour |
| `accent_dimmed` | `#1e2d4b` | a selection without the keys, or in an unfocused pane; one colour |
| `on_accent` | `brightwhite` | text on the full accent |
| `tab_active` | `bold brightwhite #555a69` | the label of the tab on screen |
| `tab_active_dimmed` | `bold brightwhite #32363f` | the label of the tab on screen, in an unfocused pane: the same text on a dimmer background |
| `key` | `yellow` | keys to press, in hints |
| `id` | `cyan` | ids of tasks and bundles |
| `id_bundled` | `brightcyan` | the id of a task in a bundle, on the Tasks tab while it is not grouped by bundle |
| `principal`, `agent`, `daemon` | `magenta`, `brightblue`, `green` | who did something; in transcripts, the headers of answers (`agent`) and of prompts from wf or the brief (`daemon`) |
| `success`, `error` | `green`, `red` | what went through or failed; in transcripts, ✓ and ✗ |
| `warning` | `bold red` | what went wrong and needs you |
| `attention` | `yellow` | what waits on you |
| `live` | `blue` | live sessions |
| `share` | `green` | the bars of `wf stats` and the Agents tab that compare the agents |
| `model_time`, `tool_time` | `blue`, `cyan` | the time the model and the tools took, in the bars of `wf stats` and the dashboard |
| `code` | `blue` | inline code |
| `diff_added`, `diff_removed` | `green`, `red` | lines of diffs in transcripts and in the diff of the dashboard |
| `state.draft`, `state.open`, `state.active`, `state.review`, `state.merging`, `state.done`, `state.cancelled` | `dim`, `green`, `blue`, `yellow`, `cyan`, `magenta`, `brightblack` | tasks in each state |
| `readiness.blocked`, `readiness.unstaffed`, `readiness.stranded` | `red`, `bold red`, `bold red` | ready and claimed tasks look like `state.open` and `state.active` |
| `priority.p0` … `priority.p3` | `bold red`, `yellow`, `normal`, `dim` | priorities |

`background` and `text` apply to the dashboard only: printed output stays in the terminal's own
colours, where a background would break as soon as it scrolls. Without a terminal, wf prints no
colours at all, whatever the theme. `wf task diff` uses git's own colours.

`wf` reads `[theme]` when it starts, so a change shows in the next command or dashboard. Unlike the
rest of the file, a mistake in it does not stop `wf`: it warns, naming the key, and uses the
built-in colours. Likewise, a mistake elsewhere in the file leaves the colours alone.

## Permission requests

`[permissions]` sets who decides what an agent asks before you are asked. That has its own guide:
[permissions.md](permissions.md).
