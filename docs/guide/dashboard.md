# Keeping an eye on it: the dashboard and friends

## The dashboard

Plain `wf` at a terminal opens the dashboard. It is meant to stay open, for example in a pane next to
your editor: it shows what waits on you, who works on what, and lets you answer right there. It
follows the daemon and refreshes twice a second. When no daemon runs, it starts one as `wf daemon
start` does and says so in its status line, "started the daemon (pid 48213); it logs to
…/daemon.log; `wf daemon stop` stops it". That daemon runs on after you close the dashboard, until `wf daemon stop`.

```sh
wf                   # the dashboard
wf --open k3f7       # the dashboard, opened on a task or a bundle
```

Piped, plain `wf` prints the help instead; `wf log --follow` prints the event stream there.

```
 workforce            1 Now  2 Tasks  3 Agents  4 Log
 2 live · 1 parked · 14 open · 3 waiting · 1 blocked · 2 devices
──────────────────────────────────────────────────────
 WAITING ON YOU
▸? coder on #k3j1 wants: rm -rf target        a / d
 ⧗ #x7k2 blocker from coder
   "Should the span live on ParseError or Loc…"
 ◎ #ab4c review 3e8a1c  Archive by category

 MENTIONS
 @ #k3j1 from coder
   "@ada FYI the loader is lazy now"

 WORKING
 ◆ coder     #k3j1 Parse config lazily         12m
   ⠋ cargo test -p wf-core
 ◇ coder     #x7k2 Fix error spans     parked  40m
 ◆ reviewer  #ab4c Archive by category          2m

 MERGE CHECKS
 #m4p8 Cache the fold
   checks running · test (2 of 4), 2m
 #r2d9 Retry the sync
   queued behind #m4p8

 NEEDS ATTENTION
 ! #q9r1 stranded: #m2n3 was cancelled
──────────────────────────────────────────────────────
 07:04  #ab4c  @ada/coder/s4k2 · submitted 3e8a1c → review
```

### Tabs

| Tab | What it shows |
|---|---|
| `1 Now` | what waits on you and who works on what; the line under the tabs counts what waits (`3 waiting`) |
| `2 Tasks` | the live tasks and bundles |
| `3 Agents` | the summary of [`wf stats`](#wf-stats), and each agent with its load, its figures and its live and latest sessions |
| `4 Log` | the whole event stream, as `wf log --follow` prints it, under the date of each day |

**The Agents tab** opens with the summary of [`wf stats`](#wf-stats): the same figures, bars and `*` with
its footnote. Under the name of each agent that had sessions are the figures and bars that compare it
with the others: its cost, its time in turns, its sessions and those that failed. The summary takes at
most half of the height, so that the agents stay on screen: in a low window it leaves out its last
lines, and the footnote goes below the agents. In a narrow one the bars shrink, and the figures of the
agents leave out the bars, then the sessions. The detail of an agent shows what its sessions used in the
same way.

**The Now tab** has these sections, each only while there is something in it:

* **Waiting on you**: permission requests (`?`), blockers (`⧗`), reviews (`◎`), pull requests that wait
  for you at the origin (`⇡`), drafts and other notices about a task (`•`), and what is wrong with the
  machine or a target (`!`).
* **Mentions** (`@`): comments that mention you, which you have neither answered nor marked read. They
  are information, not something that holds work up.
* **Working**: live sessions (`◆`) and parked ones (`◇`), each with what it is doing right now and how
  much of its context it has used. One on another machine shows which machine that is.
* **Merge checks**: approved work on its way into the target branch. Each task shows the check that
  runs on its merge and for how long, or the task it waits behind. A check that failed there runs
  again on the target alone, to tell whose fault it is. `enter` opens the task, which says the same on
  its `merging:` line. A task leaves the section once it is merged, or once a failing check sent it
  back with a change request.
* **At origin**: in merge mode `origin`, the approved tasks whose pull request is open, with its URL and
  what it waits for, as far as GitHub says (a required review, a failing check). `b` opens it in the
  browser.
* **Waiting for commits**: commits the log names that have not arrived from another machine yet; what
  needs them starts once they have.
* **Needs attention**: the flags of `wf status`, such as stranded and unstaffed tasks.
* **Devices**: with several machines, when each was last heard from, and `gone` once its lease ran out.
* **Members**: with several members, who they are and whether each is the founder, an owner or a member.

**The Tasks tab** groups the live tasks by state, bundle or priority, and sorts them by priority,
creation, merge or state, as `wf task list --sort` does. Each row has the task's steps and priority.

* **By state**, drafts come first, and approved work (`merging` ◕) is apart from work that waits for a
  verdict (`review` ◎).
* **By bundle**, each bundle is a row of its own, most urgent first, with its state, its priority and
  how many of its tasks are finished; its tasks are under it, and those without a bundle come last. A
  bundle without tasks is listed too, unless a filter is on.
* **Otherwise**, the id of a task in a bundle has a colour of its own, and `B` shows which bundle that
  is: first by title (cut to 18 columns), then by id.
* `.` hides the finished tasks, `done` and `cancelled`, and the finished bundles that have no other task
  listed. The progress of a bundle still counts every task.
* A held task says what holds it: `held: bundle draft`, `held: workforce`.

While a hold on the workforce or this machine stands, a line above the tabs says so, with who
placed it, for how long it has stood, why, and the `wf resume` that lifts it
([Pausing work](agents.md#pausing-work)).

The last line hints at the keys that work on what is on screen: first those that answer what waits
on you, such as `a allow` or `R review`. A window too narrow for all of them says how many it leaves
out, `… 5 more`; `?` lists every key.

Each tab is a list with a detail. From 120 columns the detail sits right of the list and follows the
selection; narrower, `enter` opens it and `esc` goes back. A task's detail shows its body, steps,
comments and history; a session's detail is its live transcript, fetched from the machine it runs
on when that is another one, yours or another member's; one further right is the diff of the
task's work, as `wf task diff` computes it, against the target or, once merged, as its merge brought
it in: a header for each file with what it adds and removes, then its hunks, each line with its
numbers before and after.

While an agent works on another machine, yours or another member's, the diff is read from that
machine: a line above it says which device and how long ago it answered. The dashboard asks again
every few seconds while the diff is on screen, and when the machine cannot be reached it keeps the
last diff, with its age and the reason. What its agent has yet to commit shows as its latest
snapshot (below) on that machine.

A session's transcript is fetched from its machine the same way, every second while it is on screen.
The daemon keeps a copy of it. When the machine cannot be reached, a line under the transcript says
so, and what was fetched before stays on screen.

While an agent works on the task on this machine, the diff follows what it has committed, as the
daemon copies its commits into wf's repository within seconds. The daemon also keeps a
snapshot of the agent's files, committed or not, at the end of each run of tool calls (when the
agent writes again after them, and after every 50 calls without a word), after each of its comments,
at the end of each turn and when its session ends, also when it is stopped, runs out of time or
fails, in `snapshots/` of the workforce's data, without running anything of the agent's repository's
own git config. The snapshots stay after the task is merged, as long as its transcripts. Under the committed part, the diff shows the uncommitted one: the latest snapshot
against the head. Only the committed part takes comments on lines: the uncommitted lines are not in
any commit to anchor to, and `c` and `r` do nothing on them. `p` shows the committed part through
git.

In a session's transcript, under each run of tool calls, are the files its snapshot changed against
the one before, shell commands such as `sed`, formatters or `rm` included, folded to their headers;
`enter` on them opens their diff in place, read once from the machine the session runs on, and
closes it again.

When an agent compacts its context, its transcript says so where it began: that it runs, that the
context was compacted, or that it failed. Under it is the summary the agent goes on with, which
explains what it still knows; it is abridged as long output is, and `enter` opens it. A notice the
agent sends, such as that a usage limit is reached, shows with its severity (`info`, `warning`,
`error`, or the agent's own word). Only agents that report these, as some do in ACP v2, have them.

The work at a comment shows the files as they were when it was written: `w` on a task picks one of
its comments that show work, the newest first, and in the task's detail the id of such a comment is a
link to it. A comment by the agent's work session shows its files then; an answer to a blocker shows
them as the session parked on it, which is what the one answering saw. It is read from the machine
the session ran on, and only read: the lines take no comments. When that machine cannot be reached
or has no snapshot of it, the pane says so.

### When the daemon restarts

After `wf daemon restart` the dashboard stays open. While the daemon is down the status line says it
is restarting, and the dashboard connects again on every refresh until the daemon answers. A daemon
that stays away is said not to run, with `wf daemon start` to start it.

A daemon of a newer build speaks a newer protocol than the `wf` that is open. If the `wf` executable
was rebuilt since the dashboard started, the dashboard restores the terminal and runs it with the
same arguments, so the rebuilt `wf` takes over in the same terminal. That drops the drafts of a
review and texts not sent, so while there are any it waits and says so: copy them, then quit with
`q`. If it was not rebuilt, the status line says to rebuild wf and start it again. A daemon older
than the dashboard needs `wf daemon restart`. Only the dashboard does this; other commands fail at
once with the mismatch.

### Keys

`?` shows them all. The keys that act work on the selected entry of the Now tab, or on the task or
session that is open.

| Key | Does |
|---|---|
| `1`–`4`, `tab`, `shift-tab` | switch tabs |
| `j`/`k`, `↓`/`↑`, `g`/`G` | move, top, end (and follow a log or transcript) |
| `pgup`/`pgdn`, `space` | a page up, down |
| `enter`, `l`, `→` | open; on a task, its session, or its diff without one. On a session, `l` and `→` open the diff of its task, and `enter` opens or closes the entry under the cursor |
| `esc`, `h`, `←` | go back |
| `ctrl+o` | back to where you followed a link |
| `ctrl+h`, `ctrl+l` | scroll the first table on screen that is wider than its view to the left, right; see [Wide tables](#wide-tables) |
| `H`, `L` (or `shift ←/→`) | only the list, both, or only the detail, in a wide window |
| `a` / `d` | allow / deny a permission request. `a` opens a request that is not on screen in full, at the top of its task, and allows it from there; `d` denies at once on its row of the Now tab |
| `r` / `R` | answer a blocker in the footer / in `$EDITOR` |
| `M` | on a draft (a task or a bundle) or a mention of the Now tab: mark it read, as `wf inbox read` does: seen, not now. A draft leaves **Waiting on you** for good and stays a draft; the mentions on it are marked up to the newest listed, and one written later still shows. On a draft with mentions, it marks both. Opening it marks nothing |
| `v` | review: then `a` approves, `r` writes change requests in `$EDITOR`, `D` opens the diff |
| `D` | open the diff of the task |
| `w` | the work at a comment: pick one of the task's comments, and see its files as they were then |
| `b` | in merge mode `origin`: open the task's pull request in the browser, while it is open at the origin |
| `t` | on a task whose approved work this machine could not merge: try the merge now, as after you unlocked the signing key, instead of when the entry says it is tried again. The key shows in the footer only on such a task, and not while its merge is being tried |
| `]` / `[`, `enter` | in the diff: the next, previous file; fold a file to its header, or unfold it |
| `v`, then `j`/`k` | in the diff: select lines, as in vim's visual line mode, within one hunk; `esc` ends the selection |
| `c` / `r` | in the diff: comment on the selected lines, or the line of the cursor, or request a change to them |
| `e` / `d` | in the diff, on a comment of the review being written: edit it, drop it |
| `R` | in the diff: review, as `v` does elsewhere, sending the comments written on lines with the verdict |
| `p` | in the diff: show it through git instead, with your pager and diff config, such as delta |
| `s` | start a session on the task (pick the agent), or release a draft |
| `x` | stop the session: asks why, which may stay empty; `enter` stops it, `esc` does not. A blocker then holds its task until you answer it with `r` |
| `m` / `p` | move the task to another state / set its priority (pick it) |
| `c` | comment on the task |
| `e` | edit the task in `$EDITOR`; on an agent of yours, on its row of the Agents tab or in its detail: [edit the agent](#agents-in-the-editor) |
| `E` | on an agent of yours: [its edit menu](#the-edit-menu-of-an-agent). Elsewhere the edit menu of the task: state, priority, review, recovery, labels, requirements, bundle, and the text. Pick with `j`/`k` and `enter`, or `1`–`9`. For labels and requirements, type to search; `enter` marks or creates what you typed, and with nothing typed applies; `esc` drops the changes. Dependencies are not in it: `wf task link` changes them |
| `A` | archive the task, once it is done or cancelled; the footer says that `wf task unarchive` brings it back |
| `i` | on a session or a diff: open its task |
| `f` | on a session: the full transcript, without the abridged tool output |
| `o` / `O` / `F` / `/` | on the Tasks tab: grouping, order, readiness filter (ready, blocked, unstaffed, stranded), search the tasks as you type: every word in the title, or the start of an id (`#` optional); start with `//` to search the full text, the title, body and comments, as `wf task search` does. The footer shows `/` or `//` before the words, and while you type, what is searched; `esc` clears |
| `.` | on the Tasks tab: hide the finished tasks (`done`, `cancelled`), or show them again; the list header says `finished hidden` while they are |
| `B` | on the Tasks tab: show the bundles of the tasks by title, then by id, then hide them again, as they are at first. A list narrower than 90 columns, as beside a detail, has no room for titles: it shows ids in their place, and `B` shows or hides them. Does nothing while grouped by bundle |
| `space`, `J` / `K` (or `shift ↑/↓`) | on the Tasks tab: mark the task under the cursor, or every task passed over; see [Changing several tasks](#changing-several-tasks) |
| `/` | on the Log tab: filter the events |
| `n` | on a session that ended: the session its task went on in. On the Agents tab: write [a new agent](#agents-in-the-editor) in `$EDITOR`. From another list: write a new task there; on a bundle, or on one of its tasks, while grouped by bundle, the draft starts with `bundle = "…"` |
| `ctrl+g` | carry the comment or answer you are typing to `$EDITOR` |
| `q`, `ctrl+c` | quit; asks first when drafts of a review or a text not sent would be lost. A second `ctrl+c` quits |

Answering a blocker posts a comment that resolves it. Requesting changes in a review writes one change
request per line you write, then the verdict; the task goes back to the agent.

While you write a comment, an answer, a comment on lines or why you stop a session, the wheel still
scrolls the detail above, so you can read again what you are answering; clicks do nothing until the
footer closes. `esc` keeps what you typed: the next time you write the same (on the same task,
blocker or lines), `↑` in the empty footer brings it back, as a shell brings back the last command.
A text that could not be sent is kept the same way, also one written in `$EDITOR`. When it is an edit
of a task or a bundle, saving it later applies only what you edited, so what was changed elsewhere
meanwhile, such as the priority, stays. Sending it drops it, and none is kept once the dashboard quits, which asks first. A review with drafts shows
`✎ 2 drafts` in the lists. `esc` while editing a draft of the review with `e` leaves the draft as it was
and keeps nothing else.

`p` keeps `less` open however short the diff is, so quitting it goes straight back to the
dashboard: it runs without the `F` of your `LESS`, or with `LESS=RX` when you have not set it. A
pager other than less has to stay open on its own, or a short diff closes at once.

On a bundle, `enter` opens it as `wf bundle show` prints it (its body, its tasks by state, its
comments), and the keys act on the bundle: `m` moves it (open, draft, done, cancelled, as `wf bundle
open`, `draft`, `done` and `cancel` do), `p` sets its priority, `e` edits its title and body in
`$EDITOR`, `E` opens its edit menu, `c` comments on it and `A` archives it once it is done or
cancelled. An archived bundle still lists above the tasks that are in it, marked `archived`.

### Agents in the editor

On the Agents tab, `n` opens the draft of a new agent in `$EDITOR`, with a free name filled in: name its
harness and save. Left as it was, it creates nothing. `e` opens the agent you selected or opened, as
`wf agent edit` does without flags; what the draft says is in
[agents.md](agents.md#in-the-editor). Only the principal of an agent can edit it: on one of another
member, `e` says so. What you edited is applied to the agent as it is when you save, also when a text
that could not be saved comes back with `e` later.

### The edit menu of an agent

`E` on an agent of yours, on its row of the Agents tab or in its detail, opens a menu to change one
thing quickly:

```
┌ edit irene ─────────────────────────────┐
│ 1  model          opus                  │
│ 2  harness        claude-code           │
│ 3  start          auto                  │
│ 4  permissions    allow                 │
│ 5  roles          work review diagnose  │
│ 6  capabilities   none                  │
│ 7  sessions here  up to 4               │
│ 8  instructions   none                  │
└─────────────────────────────────────────┘
```

Pick a field with `j`/`k` and `enter`, or its number.

* **Model:** type to search the models the harness offers and pick one with `↑`/`↓` and `enter`, or
  pick the name as you typed it. The first option leaves it to the harness. wf starts the harness to
  ask for its models, which can take up to 30 seconds: you can type a name meanwhile, and when it
  fails the prompt says why. The answer is kept until you quit.
* **Harness, start, permissions:** pick one. A new harness sets the model back to the harness's own
  choice, as the name of a model rarely fits another harness. Start `auto` also has this machine run
  the agent, unless it does already.
* **Roles, capabilities:** as the labels of a task: `enter` marks what you typed, and with nothing
  typed applies the marks. An agent has at least one role. Of the capabilities, those other
  agents have and those tasks require are offered, and you can type a new one.
* **Sessions here:** how many sessions of the agent this machine runs at once, as
  `wf device edit --agent` sets it, but its other agents stay as they are. `none` stops running the
  agent here. When the machine runs fewer sessions in all (`--max-sessions`), the menu shows that too.
* **Instructions:** opens the draft, as `e` does. The draft also has the fields that are not in the
  menu.

A change applies to the agent as it is at that moment and leaves its other fields alone. Only the
principal of an agent can edit it: on one of another member, `E` says so.

### Wide tables

A markdown table wider than the detail or transcript it is in keeps each row on one line and scrolls
sideways, while the text around it stays where it is. A dim `‹` or `›` beside its rows says that it
goes on to that side. The sideways wheel (or a trackpad) scrolls the table under the pointer, and
`ctrl+l` and `ctrl+h` scroll the first such table on screen; scroll down until it is the first to
reach another one. Links in it can be clicked wherever they show, and a selection copies the part of
the rows that is on screen. On the Log tab, as in `wf task show`, a table wraps inside its cells
instead.

Some terminals send `ctrl+h` for backspace; there backspace also scrolls a table to the left while
no text is being typed. A multiplexer that uses `ctrl+h` and `ctrl+l` to switch panes keeps them for
itself, and the wheel remains.

### Changing several tasks

On the Tasks tab, `space` marks the task under the cursor, and `J` / `K` (or `shift ↑/↓`) mark the
tasks from where they started to the cursor, as a selection in a text editor: going back unmarks
again what they marked, and what was marked before stays. While tasks are marked, the marked rows are highlighted and the cursor has a
wider bar, on a dimmer blue when it is not marked; `j`/`k` move it without marking, `space` marks or
unmarks the task under it, and the list header says how many are marked. A marked task that leaves
the list, by a filter, by `.` or because it was archived, is unmarked, so nothing changes a task you cannot
see.

`m`, `p`, `E` and `A` then change every marked task: the choice offers what any of them can take, and a
task that cannot take what you pick (a session holds it, or it is there already) is skipped. When
none can, the footer says so as an error and the marks stay. In the labels and requirements, `[-]` marks a value some of the tasks
have; each task gets only what you put on or took off. Every task gets its own event, and the footer
sums it up: `moved 3 to done; skipped #k3f7ab (held by a session)`. The marks go once it ran; `esc`
clears them before it clears the filter. The keys that act on one task, such as `e`, `c` or `s`,
are refused while tasks are marked; `enter` still opens the task under the cursor.

### Comments on lines

In the diff, select lines with `v` and `j`/`k` or a drag, then `c` comments on them and `r` requests a
change to them; without a selection, they are about the line of the cursor. While the work waits for
your review, what you write is a draft of the review: it shows under its lines, `e` edits it and `d`
drops it, and the verdict (`R`, or `v` on the task) sends them all with it, so the agent gets one
review. Change requests on lines take the place of the ones written in `$EDITOR`; approving is refused
while there are some. With no review waiting, a comment on lines is posted at once.

A comment on lines names the commit, the file and the lines, and quotes them; `wf task show`, `wf log`
and the agent's brief show it as `src/lib.rs:12-14 at a8d49484` with the lines above its text. In the
diff, comments of the log show under their lines, or, when they are about an earlier commit, under the
header of their file, outdated, with the lines they quote.

### Mouse

The wheel scrolls what is under the pointer, also while you write in the footer; sideways it scrolls
a [table too wide](#wide-tables) for its view. A click picks a tab
or an entry, and a second click opens it. `#id`, `@you/agent`, sessions and commits are links. A
link opens in place of the detail it is in, so the breadcrumb at the top of a detail shows only the
way along `l`: task, session, diff. `esc` goes back along that way and `ctrl+o` back to where the link
was followed. The footer's key hints and the breadcrumb are clickable too. Allowing a request by click
needs a second click on it within three seconds; denying acts at once. In the diff, a click moves the
cursor and a drag selects lines.

A drag over the text of a task, an agent, a flag or a transcript selects it, and letting go copies
it to the clipboard; the footer says how much. A click without a drag stays a click, so a drag that
starts on a link selects the link rather than following it. What is copied is the text as shown, but
a line broken at the edge of the pane, such as a long command in a code block, is copied in one piece.
Prose wrapped between words is copied row by row. The bar and chevrons of a transcript and the spaces
at the ends of lines are left out. The selection stays
on its text as it scrolls; `esc` or a click clears it.

The copy goes through the terminal (OSC 52), so it also works over ssh. In tmux it needs
`set -g set-clipboard on`. A terminal without OSC 52 copies nothing, although the footer still says
it did. Its own selection, across the whole screen, is still there with a modifier held while
dragging: Option in Terminal.app and iTerm2, Shift elsewhere.

### Warnings

When the daemon moves a task from review back to open, as it does when approved work conflicts with
the target, the dashboard warns in yellow at the bottom right, on the line above the key hints:

```
⚠ #wjgenw back to open: merging into main conflicts in README.md
```

A click opens the task. The warning stays until you press a key or open the task; several at once show
the latest with ` · 2 more`. A tip under the pointer takes its place while it is hovered. Moves from
before the dashboard started do not warn.

As it refreshes, the dashboard fast-forwards your checkout's `main` to the work merged in wf's
repository, and when it starts or opens a task it pushes the commits of yours that wf's lacks; the
line of what it did says so, `main: pushed 2 commits to wf`. What it cannot do the header says beside
the name: `⚠ main 3 ahead of wf: git push wf main`, how to rebase when the two have diverged, or a
dimmed `main 2 behind wf: git switch main && git pull` when uncommitted changes keep `main` from moving. It does the same
for the other branches that tasks have as their target, whose rows name it: `Fix the crash → release/1.2`. See
[The merge](review-and-merge.md#the-merge).

### Focus

The place that has the keys is marked in blue; the rest is dimmed. The label of the tab on screen is
white. The whole dashboard dims while its terminal pane is not focused, that label included. In tmux this needs `set -g focus-events on`.

The blue, and every other colour of the dashboard and the CLI, can be changed with `[theme]` in the
machine config: see [Colours](machine-config.md#colours).

## `wf inbox`

What waits on you, as a table:

```
$ wf inbox
 WAITING           ID       TITLE                          WHAT
 principal_review  #rz7rl6  Disk budget for build caches   review of c0e32354: `wf task diff`, then `wf review`
 blocker           #x7k2ab  Fix error spans                blocker q4tz: answer with `wf comment x7k2ab "..." --resolve q4tz`
```

The `WHAT` column says what to do. The kinds:

| Kind | What waits | How to answer |
|---|---|---|
| `blocker` | a question or a wait that someone has to resolve | `wf comment <id> "<answer>" --resolve <comment>` |
| `principal_review` | your step of a review, or a review that reached its round limit | `wf task diff <task>`, then `wf review <task> --approve` or `--request-changes` |
| `recovery` | sessions that did not finish, and the task's recovery level leaves it to you | comment with what to do differently, or `wf session start <task>` |
| `mention` | a comment that mentions you | `wf comment <id> "<answer>"`, or anything else you do to the task or bundle; `wf inbox read <id>` when there is nothing to do |
| `draft` | a draft task an agent wrote down beside its task, or a bundle it drafted | `wf task open <task>` to release it, edit or comment on it, or `wf task cancel <task>`; for a bundle `wf bundle open` or `wf bundle cancel`; `wf inbox read <id>` to keep it as a draft for later |
| `permission` | an agent waits for an answer | `wf session allow <session>` or `wf session deny <session>` |
| `cannot_merge` | approved work this machine tried to merge and could not, as git or a signing key refused it | fix what the entry says fails; it is tried again by itself, or at once with `t` in the dashboard |
| `machine_fault` | something wrong with this machine keeps work from going on: a full disk, a harness whose login lapsed or that cannot be reached, a machine config that cannot be read, a sandbox that is not set up or does not work, a git config without the address agents commit with, an origin or forge that cannot be reached | what the entry says, on this machine |
| `lost_push` | a push of yours to the target that lost: another device moved the target first, or, in merge mode `origin`, the origin does not have it yet | rebase it onto the target and push again, or `wf target adopt <commit>` if it rewrites the target on purpose |
| `unrelated_target` | the target branch of wf's repository shares no history with the tip the log names, so nothing merges into it | `wf target adopt <commit>`, or put the branch back |
| `missing_target` | tasks have a branch as their target that wf's repository (in merge mode `origin`: the origin) does not have, so no work on them starts or merges; other tasks go on | `git push wf <branch>`, or `git push origin <branch>` in merge mode `origin` |
| `rewritten_origin` | in merge mode `origin`, the origin's target was rewritten, so it is not followed | `wf target adopt <commit>` |
| `at_origin` | in merge mode `origin`, a pull request that waits for you at the origin | review or merge it there |

`wf inbox read <id>...` marks drafts and mentions read, on all your machines: they leave the inbox,
and a draft stays a draft (`wf task list --state draft`, `wf bundle list`). It fails for a task or bundle with neither waiting.
`wf mentions read <id> --up-to <comment>` marks only the mentions up to a comment.

A bundle an agent drafted is one entry, also for the draft tasks the agent put in it. They wait by
themselves once the bundle is no longer a draft.

`wf inbox` shows permission requests, and what only the daemon knows (`cannot_merge`, `machine_fault`,
`unrelated_target`, `missing_target`, `rewritten_origin`, `at_origin`), while the daemon runs. These are the entries
the dashboard's Now tab lists, and [notifications](machine-config.md#notifications) tell you of
each.

## `wf status`

A summary of the workforce, and what to do next:

```
$ wf status
workforce "eulerforce" kjfllqz46iuxrcrez4e4kqnmvkuxdtbupjm7t3a5v5bno6qqniva
members: @eulervoid (founder)
events: 1,274  heads: 1  pending: 0  agents: 4
devices: namioka (this)
daemon: running
sessions: 2 live, 0 parked
tasks: 6 ready, 2 in review, 1 merging, 3 archived
waiting on you: 2
next: 2 waiting on you: `wf inbox`
```

It also flags what needs someone, such as stranded tasks, tasks whose
requirements no agent meets (unstaffed), unfinished tasks in a finished bundle, review
steps no agent can take, agents that start on their own but that no machine runs, and policy keys this
version of wf does not know.
A `held:` line names each hold that stands ([Pausing work](agents.md#pausing-work)), by whom,
since when and why, and the command that lifts it. A session that waits on a dependency or a blocker
counts as parked, not as live.

`wf status` first fast-forwards your checkout's `main` to merged work, as every command does. Under the
workforce, a `target:` line says when your checkout's `main` and wf's still differ, with the git
command that fixes it: `git push wf main` when yours has commits agents cannot see,
`git switch main && git pull` when uncommitted changes keep it behind. Each other target of unfinished tasks gets such a line too, and an
`other targets:` line counts the tasks that go into each: `other targets: release/1.2 (2 tasks)`. See [The merge](review-and-merge.md#the-merge).

## `wf log`

`wf log` prints every event of the log, verified. `wf log --follow` prints the whole log, then each
event as it arrives, one line per thing it did under the date of its day, until you interrupt it.
`--follow` needs the daemon. `wf log <id>` keeps only the events of one task or bundle, also with `--follow`. With `--json`, `--follow` prints one JSON object per line.

With `--json`, each event names the task or bundle it is about (`item`) and its title. A review carries its `outcome`: the
commit it judged, the verdict and the comment that says why. A session's end carries the reason it
ended, the commit it submitted and its note.

## `wf stats`

`wf stats` shows on one screen how this week went and what all sessions used, and compares the
agents:

```
  this week   43 done · 33m start to done · $3.39 a task · 1 done task of unknown cost
  quality     2 of 60 attempts failed · 9 of 43 done tasks sent back this week
  used        $1,068.28* · 2.2B* tokens · 22,431 tool calls, 504 failed
  time        4d 13h  ██████████░░░░░░░░░░░░░░  █ model 1d 20h · ░ tools 2d 17h
  commands    cargo test 7h42m, python3; cargo test 1h55m, ...

  @ada/betty    $439.54* ██████████████████████████  1d 18h █████░░░░░░░  251 sessions   6 failed
  @ada/irene    $324.18* ███████████████████▏         1d 6h █████░░░░░░░  139 sessions*  4 failed
  @ada/richard   $26.98  █▋                           1h47m ██████░░░░░░   22 sessions

  wf stats agents · wf stats tasks for the full tables

* leaves out 21 turns without tokens, 10 turns without cost, 4 sessions not counted yet · costs are
  the harness's estimates
```

* **this week**: the tasks done in the last seven days, the median time from start to done and the
  median cost of a done task;
* **quality**: of the attempts that ended in the last seven days, those that failed; of the tasks done
  in them, those sent back at least once, by a reviewer or by the daemon for a conflict or a failed
  check. `--json` also has the attempts and the change requests on merged work over all time;
* **used**, **time** and **commands**: what all sessions used, how their time in turns splits into
  model and tools, and the three commands that ran longest;
* **a line for each agent**, the highest cost first: its cost, a bar of it against the most
  expensive agent's, its time in turns, a bar that splits it into model (`█`) and tools (`░`), and
  its sessions. Costs in different currencies do not compare: with more than one, or without any
  cost, the time in turns orders the agents and draws their first bar.

A narrow terminal shrinks the first bar, leaves out the second, then the first, then the start of the
names. The dashboard shows the same summary and figures on its [Agents tab](#tabs).

`wf stats agents` prints every figure of each agent in the same order: its sessions and those that
failed, tokens, cost, time in turns, model, tools, tool calls and failed calls. `wf stats tasks`
lists every task that had sessions, archived ones included: its sessions, its submissions (each a
round of review), its change requests, the time from its first work session to done, its tokens and
cost, and its title, cut to the width of the terminal. The tasks with the most rounds come first.
`wf task show` prints the same for one task, and each session's own count on the line of its end in
the activity.

`wf stats --json` prints the figures of the workforce, the agents and the tasks; `wf stats agents
--json` and `wf stats tasks --json` print only theirs, agents by name.

What sessions used is counted by the daemon of the machine that ran them once they end, so a
session on another machine counts as soon as its count arrives:

* **tokens**: every kind (input, output, thought, cache) of every model;
* **cost**: the harness's estimate, not what you paid, per currency; costs in different currencies
  are not added up;
* **in turns**: the time the agent spent working, from each prompt to its response;
* **tool calls**, and how many failed or were denied.

Where the time in turns went is counted with it, as `wf task show` says: `time in turns 2h10m: model 25m · tools 1h45m
(cargo test 1h02m, cargo build 18m, git 6m, ...)`. **Tools** is the time any tool call ran, from
the moment its input was whole to its end, so calls at the same time count once. **Model** is the
rest of the turn: no harness says how much of it was thinking and how much writing. The commands
are what `execute` calls ran, by program, with the subcommand for `cargo` and `wf`. Words of the
shell such as `for` and `do`, variables set before a command and what a pipeline sends its output to
are left out; so are `cd`, `export` and other builtins that only prepare the shell, unless nothing
else ran. A program that runs another counts as that one, so `timeout 60 cargo test` is `cargo
test`. A chain keeps its commands, as `cargo fmt && cargo test`, since nothing says how long each
part ran. Each command and each kind of tool counts the time its calls ran, so those at the same
time each count it and the parts can add up to more than the tools. Sessions counted before wf
counted tool time, or when it named commands in another way, are counted again when the daemon
starts; until then the former are `time not counted yet`, not time without tools.

`wf task show` also says what the merge checks took, from each run the daemon wrote at submission
and at the merge: `checks 3 runs in 12m (2 at submission, 1 at the merge): test 10m, clippy 2m ·
2 skipped, passed on the same tree · 1m waiting for the check worktree`. A failed check's run on
the target's own tree counts with it. And it says where the task's own time went: `task 2h00m
before its first session · 3h00m in sessions · 1h00m waiting on a principal · 20m from approval to
merge`. Waiting on a principal is the time a blocker waited on one, until it was resolved, and the
time a principal's review step waited, from the submission or the agent review before it to the
verdict; each counts time that overlaps once, and all end when the task is done or cancelled.

What is not known is said. In `wf stats`, its tables and the dashboard, a `*` marks a figure that leaves turns
out, model and tools time that leaves sessions out, and a number of sessions of which some are not
counted yet, so that the other figures of the line leave them out. One footnote names all that is
left out; without one, nothing is. A `-` is a figure that is not known, or that there is nothing to
know of. In `wf task show`, `$4.12 estimated, 2 turns unreported` is the cost of the turns the
harness reported a cost for, and `1 session not counted yet` is a session, live or not counted yet,
left out of the sums. The median cost of a done task takes only the tasks whose whole cost is
known, and counts the others as `done tasks of unknown cost`.

## Sessions

```sh
wf session list                  # live sessions first; --live for only those
wf session show <session>        # one session, its machine, why it ended, and what was scrubbed
wf session watch <task>          # the transcript of the task's latest session, followed
wf session watch <session>       # or of one session
wf session stop <session>        # stop it, and hold its task with a blocker; --note says why
```

`wf session watch` renders the agent's markdown, shows thoughts dimmed, and shows tool results,
plans and diffs, and under each run of tool calls the files it changed. Long tool
output and diffs are cut to the first and last five lines of a block; `--full` shows everything. `--raw` prints plain text without markdown or
color, and streams text as it comes instead of a paragraph at a time. `--no-follow` prints what is
there and stops. `--at <snapshot>`, as `wf blame` prints it, shows one block of tool calls and what
follows in its turn. `Ctrl-C` stops watching; the session goes on.

A session that runs on another machine, yours or another member's, is watched the same way. The
daemon fetches its transcript from that machine every second while you watch, into a copy beside
this machine's own transcripts. When the machine cannot be reached, `wf session watch` says so and
shows what was fetched before. It keeps watching a live session until the machine answers again.

Every command that takes a task or a session offers a picker at a terminal when you leave it out:
`wf session stop` offers the live sessions of this machine, `wf session allow` and `deny` the pending
requests, `wf session watch` the sessions with a transcript here and those of other machines.
