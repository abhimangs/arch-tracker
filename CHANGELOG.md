# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Clawd moves at his full rate all the time, 15 frames a second at work, where he fell to one or two to save
  processor time. His frames are drawn once into a buffer the compositor keeps, and each frame shown is only
  another part of it. Of a loop too long to keep, a stretch whose end meets its start is played.
- He keeps moving while you only watch, and holds still after 5 minutes without input (it was 30 seconds).
  Asleep he goes on breathing (he lay still after 20 seconds), and done he goes on celebrating until you have seen it.
- Every Claude Code and Codex session is on Clawd's list: Codex terminals that run their conversation
  themselves, several in one folder, Claude Code's background agents and Codex turns whose terminal
  was closed (a click opens them in a new tab), and Codex's subagents. A long list scrolls.
- A click goes to the exact place: tmux panes inside kitty and Ghostty (a detached tmux session opens
  in a new tab), Ghostty's tabs by themselves, the right one of several Ghostty windows on Plasma, and
  a terminal started from another one.
- On Plasma, titles that blink or turn (Codex waiting for approval, a spinner) and Clawd's own window no
  longer make the tracker look at every window again: a quarter of the CPU while Codex waits in front.
- Claude Code's agents view: a session opened inside it is found in the tab, pane or window that shows
  it (kitty, Ghostty, tmux), counts as seen there, and sends no notice while you look at it.
- Codex's questions that don't hold its turn up (the cards in the ChatGPT app, and the same in a terminal):
  the session shows "needs your answer" instead of done, until you answer or have seen it.
- A double click opens a detached session once, and with several tmux clients the right terminal
  comes forward. Claude Code's spare background processes are not listed as sessions.
- One Clawd per session shows as many as the screen has room for, the last with how many more.
- niri: windows come from niri's IPC event stream, so the tracker sees each change at once, and a click on an
  agent brings its window forward. The socket is found from `NIRI_SOCKET` or the one niri left in the runtime
  folder, and `doctor` shows the `spawn-at-startup` line to add to niri's config.
- A locked screen on Hyprland, Sway and other desktops whose lock screens tell nobody (hyprlock,
  swaylock, gtklock, waylock): a running one now counts as locked, not idle, and the unlock is
  noticed the moment it ends.
- Arm64 (aarch64) Arch Linux: the packages build for ARM64 as well as x86_64, and CI builds and
  tests on an arm64 runner.
- A Nix flake: `nix build`, `nix run` and `nix develop` for x86_64 and aarch64 Linux, installing the
  same files as the Arch package.
- Codex sessions on the overlay, with the same ranking, numbers, list and notices as Claude's: from
  what Codex's own background server says of each conversation (working, waiting for your approval
  or answer, done, stopped on an error, out of its plan's limit), over its local socket, read-only.
- Codex pets: a Codex session plays a pet (running while it works, waving when it needs you, jumping
  when done, sorry on an error). Pick one you have or find one in the community gallery (petdex.dev)
  on the Codex page's Pet tab; installing puts it in ~/.codex/pets for Codex's app too. Without one, Clawd
  wears Codex's mark.
- Codex in the ChatGPT app: its conversations show on Clawd like terminal ones (they use the same
  Codex server), from when one starts working until you have seen it finish; a click on Clawd or
  its notice opens that conversation in the app (codex://threads/…), and while the ChatGPT window is
  in front its finished ones count as seen.
- Codex's page has a **Pet** tab: your pets, each playing, the moves the chosen one makes on Clawd,
  and the gallery. Sheets may be PNG too (some gallery pets are).
- Claude app sessions: sessions in the Claude app's Code tab count as seen while the app is in front
  (they stayed done until clicked), and a click on Clawd (or their notice) opens that very session
  in the app.

- The Claude overlay: Clawd, the Claude Code mascot, on top of every window while a Claude Code
  session is open. He sleeps between turns, builds while Claude works, blinks a beacon when it
  needs you (a permission, a question or plan to approve, an MCP form, another dialog) and
  celebrates when it is done. Click him to jump to that exact session (kitty tab and split, tmux pane, Ghostty tab), drag
  him anywhere, scroll over him to resize him, right-click him for his settings, hide him with his ×
  and bring him back from the tray menu. One Clawd for all sessions or one each; his size (a
  slider), label, frame rate and animations are on the Claude Code page's Clawd tab, linked from the
  tray menu and his right-click.
- The overlay and Claude's notices follow the status Claude Code itself keeps for each session
  (`~/.claude/sessions`: busy, waiting for you and why, idle), watched with inotify: exact, within
  milliseconds, nothing to install, and nothing spent while nothing changes.
- Subagents on the overlay: every agent a session sends out (an agent's own agents too) shows as a
  small Clawd below its session's: it comes out of him, builds while it works, celebrates when it is
  done and fades; hover one for its task, and more than four show as "+n". From Claude Code's own
  file for each agent, watched with inotify like the status.
- `arch-tracker overlay show|hide|reset|status`.
- Clawd can play any of clawd-pet's 148 animations in each state (working, needs you, done, asleep,
  waiting for the usage limit, a subagent at work or done). Pick them on the Clawd tab: every one
  plays as it will on screen, cropped like the overlay, the ones that suit a state first, with a
  search. Clawd changes at once. The overlay's player now also draws text, clip paths, CSS
  variables and calc(), currentColor, round line caps and joins, animated sizes and transforms in an
  element's own box, and matches Chromium's drawing of all 148 frame by frame.
- Waiting for the usage limit: a session whose turn ran into your limit shows its own animation
  (Clawd with a clock) until the limit resets, the label saying when; known from the note Claude
  Code leaves at the end of the transcript.
- The dashboard serves Clawd's pictures (`/clawd/<name>.svg`, `/api/clawd`).
- With one Clawd for several sessions, resting the pointer on him lists every session beside him,
  the one that wants you most first: a small Clawd in its state, its project, what it does and for
  how long, its agents. A click on a row opens that session's tab. A second, orange number on him
  counts the sessions that want you (need you or are done); the grey one still counts those open.

### Changed

- CI runs the tracker under a headless Hyprland as well as Sway and GNOME: it opens two terminals,
  focuses one through Hyprland's own dispatch, and checks that the tracker follows each change.
- The whole app stays under half a percent of one core in every state and idles at about 0.01 %.
  The overlay redraws only the pictures that move (straight into the buffer the compositor reads),
  draws its label, list and badges once, reads a burst of pointer motion at once, defaults to 15
  frames a second, and a governor skips frames when its thread would use more than 0.2 % of a core,
  never below 10 a second. The tracker does nothing on a timer while nothing changes: while the screen is locked or
  you are away it skips windows and terminals and looks at programs once a minute; media is polled
  every 2 minutes instead of 15 seconds (players announce their changes), the tray's total every 5
  minutes, the agent check every 15 seconds when no agent runs, the readers of Claude Code's,
  Codex's, opencode's and Hermes' records only when their files change, and the notices' report not
  at all while you are away.
- Clawd sleeps only once you have looked at the finished session: a wait that ends while you are
  elsewhere is "done" too, a "done" survives a restart of the daemon, and a tab in front of you
  counts only while you are at the computer. The tab in front is noticed within two seconds even
  when terminal titles change quickly.
- The label on hover says what the number on Clawd counts, and how many agents work.
- Claude Code's "finished" and "waiting for you" notices come from that status: the moment it
  stops or asks, saying what it needs (a permission, an answer), and never for a turn you stopped.
  Codex, opencode and other agents keep the check of their logs.
- A click on an agent's notice also switches Ghostty to its tab.
- Clawd's settings moved from Settings to a Clawd tab on the Claude Code page (the tray menu and a
  right-click on him open it), and every change there applies at once.
- Dropdowns across the dashboard are drawn in the theme, their open list too (in Chromium 135 and
  later).
- With several sessions open, Clawd shows the one that wants you most in this order: needs you,
  done, working, waiting for the usage limit, asleep (working used to come before done).
- Clawd costs less: only the part of him that moved goes to the compositor, a frame that changes
  nothing isn't sent, and the overlay wakes once a frame instead of three times (about 30 times a
  second while he builds, 15 asleep) and not at all while frames aren't shown (a locked screen).

### Fixed

- A turn that finished while its terminal tab was in front showed as done for only 2.5 seconds
  before Clawd went to sleep, too short to notice (a tab in front is not always the one you watch,
  say on a second screen): he now celebrates for 10 seconds, and sleeps then only if the tab is
  still in front.
- Clicking a session in Clawd's list did nothing while a Codex turn ran in a kitty tab, and kitty's tabs went
  untracked then: kitty lists a helper process it can't read with a null folder, which spoiled its whole
  answer. Such a field now reads as empty.
- A finished session went to sleep the instant its tab came to the front, or the instant you were
  back at the keyboard with it in front, so a quick look elsewhere and back hid it at once: coming
  to it now gives the same 10 seconds.
- A short turn could finish without Clawd ever showing it done: when Claude Code wrote "busy" and
  "idle" before he read its status file, he saw only "idle". The time Claude Code stamps on each
  status now tells him a turn went by, so it shows as done until you look at it.
- Changing Clawd's pictures in the settings left every Clawd after the first in the stacked layout showing
  its old picture until something else made him redraw.
- hyprlock, swaylock and the other lock screens are seen the moment they start (the tracker watches
  their programs being run), not at the next look at running programs up to 10 seconds later.
- `doctor`, `status` and the dashboard no longer call window tracking healthy before the desktop
  has sent a single window (a GNOME extension that is off looked fine for its first minutes), and
  the Hyprland advice gives the Lua line Hyprland 0.57 and later read as well as the old one.
- Choosing another picture for a state in the dashboard could leave the old one on screen (when the
  new picture's frame had the same number at that moment); it is replaced at once.
- The overlay costs a fraction of what it did on a scaled screen (a 4K output at 1.7: working 1.75 % of
  a core, waiting 1.0 %, done 0.75 %, now each under 0.4 %). Pictures that repeat (building, sleeping,
  the beacon's waves and body) are kept as what each frame changes and replayed, the ones that don't
  are drawn a few frames at a time, only what moved is copied and shown, and when a picture is still
  too dear at 15 frames a second Clawd runs at 10 (evenly spaced) instead of at the setting. The
  frames kept take at most 8 MB.
- `arch-tracker doctor` says when it can't reach the systemd user manager instead of printing empty
  parentheses, and exits 1 when it printed any FIX line.
- `arch-tracker doctor` no longer sends you in a circle when the service is enabled but never runs
  because the compositor was started from a tty or a plain login-manager session (so
  graphical-session.target never starts): it says so and prints the line to add to the compositor's
  startup (and mentions uwsm). On a system without systemd (Artix) it no longer talks about
  systemctl; the package now installs an autostart entry that starts `arch-tracker daemon` there.
- The small Clawds of a workflow's agents leave when the agent ends (a finished one celebrates, a failed
  one fades), read from the workflow's own journal, and they are called "Workflow step" instead of
  "workflow-subagent". A stopped agent is also noticed when Claude Code writes bookkeeping lines after
  the stop.
- Claude Code's token cost and Clawd's agent lookup also read `$CLAUDE_CONFIG_DIR/projects` when that
  is set.
- GNOME's lock screen is heard at once (gnome-shell announces it as org.gnome.ScreenSaver, not on
  the freedesktop name), instead of waiting for the next check of logind.
- Budgie and GNOME Flashback, which name GNOME but run no gnome-shell, are reported as unsupported
  desktops instead of asking for a GNOME Shell extension that can't load.
- On an X11 session, idle time says once that it needs Wayland instead of retrying for ever, and
  `doctor` marks the session as X11. Without WAYLAND_DISPLAY in the daemon's environment (a unit
  started before the session exported it), idle finds the Wayland socket in the runtime folder.
- On Plasma 5, `status` and `doctor` now say the window script needs Plasma 6.
- A second daemon exits quietly with status 75, which the unit does not restart, instead of failing
  and being restarted into the lock every 5 seconds. The autostart entry for systems without systemd
  (`arch-tracker daemon --autostart`) does nothing at all where systemd runs.
- The dashboard's "tracker is not running" hints say how to start it without systemd too.
- A Hyprland that answers an empty reply to the Lua focus command (a success) no longer gets the old
  command sent after it.
- Clawd no longer stutters: the governor that spaced out frames to save CPU could cut them to 5 or 6
  a second (and stayed there); now he is drawn at 10 frames a second at least (or the setting, if
  lower), evenly spaced, in every state, even a sleeping one.
- Clawd no longer keeps a small Clawd for a subagent that its session stopped itself (Claude Code
  writes no "stopped" mark for those): the end of the agent's transcript tells.
- Clicking an agent's notice on Hyprland did not bring its window forward on Hyprland 0.57 and later,
  which read only a Lua config and refuse the old focus command. The Lua form is asked first now,
  and the old one still covers the versions before it.
- On a desktop it can't read windows from (COSMIC, labwc, an X11 session…) the tracker took itself
  for KDE Plasma. It now names the desktop, and `status` and `doctor` say that windows can't be
  read there while the rest works.
- Clawd could vanish until the daemon restarted: when he changed size while the compositor still
  held a frame of the old size, copying the next frame ran past that buffer and stopped his thread.
  Such a buffer is now filled whole, and if the overlay ever fails it starts over by itself, waiting
  longer each time it fails again soon, but never giving up.
- A folder under "Not projects" still showed up: a git repository counted anyway when you were in a
  folder inside it, an editor's title named it, and the agents' pages, the Apps page and the live
  view listed its folder. Now it is left out everywhere, with everything inside it; home and the
  folders holding your projects leave out only themselves.
- Clawd kept animating behind the lock screen (KWin goes on asking for frames): he now holds still
  while the screen is locked or you are away, and hides while a fullscreen window is in front.
- Clawd stays exactly where you drop him: he hangs from the corner nearest to him (not to his label
  area), can be dragged right up to every screen edge, and no longer jumps by the width of his label
  when he changes sides of the screen or when a session changes during the drag.
- No flicker when the pointer reaches Clawd: a new size or corner goes to the compositor together
  with the frame drawn for it, so an old frame is never shown at a new size or place.

- Time away from the desk after a clock jump (an NTP correction, a missed suspend) no longer counts
  as screen time: the no-input stretch it cut now goes on.
- The daemon's memory: it uses one malloc arena instead of one per worker thread, which kept about
  35 MB between reports, and the tray's tooltip reuses the day total the notifications already
  count instead of building the same report again.
- A lock or unlock is handled and logged once (KDE signals it twice), and a config save is read
  and logged as one reload instead of up to three.
- Sway: events are read whole, so a busy desktop no longer knocks window tracking out of step.
- The agent notices read Claude Code's and Codex's logs read-only like everything else (no link
  followed, no access time changed).
- `arch-tracker pause 0` and durations too long for the clock are refused instead of ending the
  pause at once or wrapping into the past.
- `arch-tracker status`, `doctor` and the dashboard's notice name the desktop the windows come
  from (GNOME, Hyprland, Sway) instead of KWin; `doctor` checks the daemon's own memory figure.
- The tray's "paused until" follows the 12-hour clock setting.
- Renaming a category in Settings keeps its "counts as deep work" tick.
- A hand-edited setting outside the dashboard's limits is clamped on load, so Settings can still
  be saved.
- A folder linked back into itself among the desktop entries is no longer indexed dozens of
  times, and a malformed /proc line or stored interval can no longer stop a report.
- Without systemd, a daemon started by the session's autostart or the compositor ends with its
  session (its session bus or Wayland display goes away, the data saved as on a stop) instead of
  living on with a dead bus and keeping the next login's copy from starting.
- Hyprland, Sway and niri: a socket left behind by a compositor that crashed no longer holds the
  window tracking; it finds the compositor that runs now.
- On a desktop whose windows can't be read (Xfce, Cinnamon, COSMIC, X11) the dashboard says so
  instead of "hasn't reported windows", and on Plasma 5 it says Plasma 6 is needed.
- A CLAUDE_CONFIG_DIR that links to ~/.claude no longer has its transcripts read twice.
- The AUR files for 0.2.0 match that release: no aarch64 tarball for arch-tracker-bin (aur-bump
  adds it for a release that has one), and the install note mentions the autostart entry only
  when the package installed it.
- A turn that finished in the tab in front went to sleep after 10 seconds even when you had turned
  away just before (you count as at the computer for 30 seconds after your last input). It now
  sleeps only once you have used the keyboard or mouse after it finished; until then it stays done,
  and when you come back to it, it celebrates 10 seconds, then sleeps. The compositor says when
  input pauses for 5 seconds and when it comes back: once per pause, never per key.
- A permission turned down in the Claude app while it was in front made Clawd celebrate a finished
  turn; he goes back to sleep, as for a session in a terminal.
- A Codex turn that finished in its terminal tab in front stayed done until you switched away and
  back; it now celebrates 10 seconds and sleeps, like Claude's.
- A quick command of yours (a `!` shell command, a slash command) that went by between two reads of
  a session's status no longer shows as a finished turn: it counts only if Claude answered since.
- A frame Clawd drew while the compositor still held every buffer was kept in the buffers but never
  told to the compositor as changed, so it could keep stale pixels there; the next frame shown now
  reports that area too.
- After /resume of an earlier conversation in the same session, or when file events were lost, the
  small Clawds of subagents that had finished long before came back and celebrated again.

## [0.2.0] - 2026-11-28

### Added

- A new logo, the day drawn as an arch, everywhere: the dashboard, the tray icon (grey while
  paused), desktop notifications (the package installs it as the `arch-tracker` icon), the
  browser extension in both browser families, and the README and GitHub preview image.
- Codex's page shows how long its turns ran, from Codex's own records (back to its first use,
  runs inside VS Code included), beside the time the tracker saw it working, per day or hour.
  Cost per hour of work uses the turns.
- Archived Codex conversations, which Codex compresses (.jsonl.zst), are read too.
- Hermes Agent at list prices: its token counts per session and model are read from its own
  database (~/.hermes/state.db and each profile's, read-only; prompts and replies are never read)
  and priced on its page. Models named through a router ("anthropic/claude-…") are priced as the
  model. Settings → AI agents switches it off.
- opencode at list prices: each response's tokens are read from opencode's own database
  (~/.local/share/opencode/opencode.db, read-only; prompts and replies are never read) and priced on
  its page at the model maker's list price, whichever service ran it (DeepSeek and GLM models are
  built in now, besides Claude and OpenAI). Free tiers and stealth models count their tokens and
  show as free. Settings → AI agents switches it off.
- Codex plan-limit alerts: a desktop notification when its 5-hour or weekly limit passes a share
  you choose in Settings → Notifications (70% unless you change it), once per limit, and a banner
  in the dashboard until the limit resets. Notifications can play a sound (on by default).
- Plan value on Claude Code's and Codex's pages: pick the plan you pay for (Codex's is read from
  its logs) and see its monthly list price for the period next to the API-equivalent cost, and how
  many times over the plan pays for itself.
- Agent needs you: a notification when an AI agent you aren't looking at finishes its turn or
  waits for your answer. Claude Code's transcripts, Codex's logs and opencode's database say when a
  turn ends or a tool waits for approval (only the kind and time of their last entries are read);
  any other agent counts once it has gone quiet after working (20 seconds unless you change it).
  Clicking the notice brings its terminal forward: the kitty tab and pane, or the tmux pane, and
  the window, on whichever virtual desktop. Settings → Notifications switches it off.
- GNOME (45 to 51): a small Shell extension, installed with the package and switched on by
  `arch-tracker setup`, sends the daemon the same window snapshots as the KWin script, and raises
  an agent's window when you click its notice; idle time comes from GNOME's own idle monitor. CI
  runs the tracker under a headless GNOME Shell with the extension and real windows.
- Hyprland and Sway: windows come from their IPC sockets (found on their own, also when the session
  didn't export its variables to systemd) as the same snapshots KWin gives, so focus, visible
  windows, terminals, agents and browsers work as on Plasma; a click on an agent's notice raises its
  window there too. `arch-tracker doctor` names the desktop and how to fix it, and CI runs the
  tracker under a headless Sway with real windows.
- AUR-ready packages in `packaging/aur`: `arch-tracker` (built from the release's source) and
  `arch-tracker-bin` (its prebuilt binary), with `scripts/aur-bump.sh` to move them to a new
  release. Every PKGBUILD installs through one script, CI builds both AUR packages on every commit
  and checks their .SRCINFO, namcap and that they install the same files, and the release's binary
  tarball now holds every file the package installs.
- `arch-tracker today`: the day in the terminal (screen time against your goal, categories against
  their limits, top apps and sites, projects, and each agent's work and cost); `--date` for another
  day or "yesterday", `--json` for scripts.
- A Week page: screen time day by day, categories, top apps and sites, and agent work and cost,
  each against the week before (while a week runs, against the same days of the week before).
  On the first morning of each week a notification sums up the week before and opens it.

- An Agents group in the sidebar, like Browsers: Claude Code and Codex (and Hermes once it is
  installed), each with its icon, the time it worked today and a dot while it runs, plus All agents.
  An agent's page shows the time it worked beside the time you watched it, per project and per hour
  or day, your sessions in its terminal with what came right before and after, and its stretches of
  work. The Agents and Claude Code pages moved here; Claude Code's cost is on its page.
- Codex at API prices: its token use per response is read from its own logs in ~/.codex (read-only;
  prompts and replies are never kept) and priced at OpenAI's list prices (standard tier, no batch or
  other discounts, long-context rates over 272K tokens), with its plan's 5-hour and weekly limits.
  Settings → AI agents switches it off.
- An OLED theme, now the default: true black with near-black panels, one quiet accent and soft
  category colours, with a Paper light mode.
- Browsers in the dashboard: a sidebar group lists every browser the extension has connected from,
  with its own icon, today's time and a dot while its extension is connected, plus All browsers
  when there are two or more. A browser's page groups its sites by domain, then subdomain, then
  page title, each with the hours of the day it was used; shows time per hour or day, categories,
  background audio and private-window time; and lists each visit of a day to the millisecond, with
  what came right before and after it, in order or by site. The Timeline can show one browser, site
  rows show which browsers their time came from, and Settings can rename or hide a browser.
  Installed web apps count under the browser that runs them.
- One-click rules: the ⋯ menu on a row in Today, Apps and sites, and Projects sets its category,
  stops recording an app or site, or renames or ignores a project, saved to config.toml at once.
- Dashboard redesign: a sidebar with a sliding highlight, and new Now (live, to the millisecond),
  Timeline (sessions with exact start and end) and Projects (coding time per project) pages. Today
  adds focus stats, a daily goal and category limits.
- Live updates over server-sent events, the moment focus changes.
- Settings for the clock, milliseconds, density, motion, start page, goals, sessions, deep work,
  code editors, project renames and history retention.
- System-tray icon: today's screen time in the tooltip, click to open the dashboard, pause and
  resume from the menu or with a middle click.
- Dashboard themes: Catppuccin (Mocha, Macchiato, Frappé, Latte) and Rosé Pine (Main, Moon, Dawn)
  besides the original, with every accent, a header palette picker, and category colours that
  follow the theme.
- `arch-tracker open` opens the dashboard signed in.
- Firefox-family browsers (Firefox, Zen, LibreWolf, Floorp, Waterfox): a Firefox build of the
  extension, bridge registration, `scripts/sign-firefox.sh` for private Mozilla signing, and a
  system-wide bridge in the package. Chromium-family browsers are found by their profile files, so
  Helium and others work without a list.
- A man page.
- Project folders, picked from a folder browser in Settings that suggests the folders you worked
  in: parent folders (each folder directly inside, like `~/projects/app`, is a project) and single
  project folders, git repository or not.
- A Recompute history button in Settings, which rebuilds Trends' day summaries from the raw data.
- A Claude Code page: what its requests would cost at Anthropic's API prices (built in, so it
  works offline, with cache writes and reads, long prompts, fast mode, US-only inference and web
  search priced as Anthropic does), per day or hour, by kind of token, model and project, next to
  the time Claude worked. New requests show up seconds after Claude Code writes them, workflow
  agents' transcripts included. For the months whose transcripts Claude Code has already deleted
  (after 30 days by default), an estimate from its own statistics, with their double counting
  removed. Transcripts and statistics are only read, never changed; prompts and replies are never
  kept. Your own prices can be added under `[agents.prices]`.
- Desktop notifications: a heads-up before and a notice when a category reaches its daily limit or
  the day reaches its screen-time goal, and a reminder to take a break after a long stretch on
  screen (held during calls and videos). Each comes once a day, clicking one opens Today, one switch
  turns them all off, and Settings can send a test notice.

### Changed

- The sidebar lists its pages first and the Browsers and Agents groups after them; the current page
  gets a flat, darker highlight and focus rings only show for the keyboard. Claude Code and Codex
  show their own logos, and so does Hermes.
- CI opens every dashboard page on made-up data, at desktop and phone widths and in both themes,
  and fails on any script error, failed request, empty page or "NaN" on screen.
- Cost per hour of work counts only days with both tracked work and cost, and a plan limit that has
  reset since Codex last reported it shows 0%.

- A calmer look on every page: headline numbers without boxes, solid bars instead of hatched and
  dotted ones, neutral charts, tighter headings, a wider sidebar whose times are never cut off, and a
  content width limit on very wide screens.

- A session is an unbroken stretch of screen time: switching apps or sites no longer ends one (the
  Timeline still lists each app), so session counts and deep work mean something.
- The Now page's window clock follows the window or tab, not its title; plainer labels, and the
  tracker's own memory and CPU use.
- Thin scrollbars in the theme's colours.
- The dashboard is locked to you and served as `http://arch-tracker.localhost:<port>/`.
- A dashboard port change applies however the config changes, not only from Settings.
- A broken `config.toml` no longer stops the daemon: it starts with defaults and says why.
- Agent "working" time ignores long-running helpers (MCP, language and dev servers), counts
  wrapped agent processes, and measures output per 10 seconds.
- Exports stream instead of being built in memory; ranges use a small per-day cache.
- `arch-tracker status` prints a readable summary (`--json` for the raw status).

### Fixed

- Deep work counted any long stretch on screen, videos included, so it came out close to the
  whole day. It now counts only time in the focus categories (Development, AI, Productivity and
  Learning unless you pick others in Settings → Goals and sessions); a detour elsewhere shorter
  than a session break doesn't end a stretch but isn't counted, and a longer one does.
- Now no longer shows a wall of empty cards: terminals, agents, media and browsers with nothing
  to show fold into one line at the bottom.
- The headline figures on a browser's or an agent's page are evenly spaced.
- The database's write-ahead log is cut back to 1 MB after each checkpoint instead of staying at
  its largest size.

- Codex's use counted far too low: Codex moves older conversations into its own database and
  removes their logs, so only the newest few were read. Its database is now read too (read-only;
  titles and prompts are never read): a conversation's tokens beyond the responses in the logs are
  estimated, split like your logged responses and spread over its turns, and say so on the page.
  Usage already read is kept for good, whatever Codex later removes.
- Every model Codex has run is priced at OpenAI's list price (standard tier, no batch,
  promotional or other discounts): gpt-5.6 Luna, Terra and Sol, gpt-6 Astra, Sol and Luna,
  gpt-6.1 Terra and Sol, and gpt-6.2 Astra and Sol.

- An extension connection that went quiet for five minutes (the machine asleep) lost track of its
  browser: background audio from it was filed under a generic "Browser", and with two browsers open
  its tabs could be matched to the other one's windows. Each connection is now tied to its browser
  by the socket itself, a window or the browser's program, and `arch-tracker doctor` lists every
  browser the extension has connected from.
- The Today page multiplied its refresh timer every minute.
- Agent and running-app time kept counting while suspended or paused.
- A failed database write could lose spans or overwrite another span's end.
- Spans could cross midnight; idle gaps across midnight were split before the threshold.
- Terminal titles (which hold command lines) and rewritten process titles stored arguments; untitled
  pages stored their URL; a private window the extension couldn't see could be recorded as a normal
  tab.
- Browser audio was counted twice without Plasma Browser Integration.
- Lost KWin, idle and D-Bus connections now recover instead of stopping a source for good.
- "Pause until resumed" survives a restart.
- Settings saves no longer undo hand edits, and invalid fields are named.
- `brave://` category rules, CSV formula escaping, daylight-saving hours, and keyboard access to
  the day chart.
- A broken `config.toml` is kept as `config.toml.broken` instead of being overwritten, and the theme
  picker no longer replaces it.
- Trends recomputes days after a time-zone change instead of showing numbers from the old zone.
- Sessions and projects no longer count an extra second for each focus switch.
- Saving settings from an old browser tab no longer empties your custom CSS.
- Starting the daemon and `arch-tracker serve` together on first run no longer leaves them with
  different dashboard keys.
- The live status no longer shows media titles of private windows.
- Clearing old history no longer loses the details of something in use at that moment.
- A very large `keep_days` value can no longer delete all history.
- Kitty windows are never matched to another kitty instance.
- Compositors with idle protocol v1 no longer record every idle gap as "inhibited".
- An unfocused private window is no longer recorded as a normal tab with the same title.
- The dashboard's tab title no longer changes with the page, which restarted the window clock every
  time you opened Now.

## [0.1.1] - 2026-11-22

### Added

- `arch-tracker serve`: a read-only dashboard for any tracker database, without tracking.
- Continuous integration on every push: formatting, clippy, tests, a dashboard script check, and an
  Arch package build in an archlinux container.
- Tagged releases publish the Arch package, a binary tarball and SHA-256 checksums.
- README screenshots, security policy, contributing guide, code of conduct, and issue and pull
  request templates.

### Changed

- Release builds use thin LTO and are stripped, for a smaller binary.

### Fixed

- `arch-tracker doctor` no longer reports the Plasma Browser Integration fallback as missing before
  a browser window has been on screen.

## [0.1.0] - 2026-11-22

### Added

- Focus and visible-window tracking through a KWin script loaded at runtime.
- Idle detection with Wayland `ext-idle-notify` v2 (raw no-input gaps), plus lock-screen and
  suspend handling with a flush before sleep.
- Brave/Chromium extension with native messaging for exact active tabs (host and title only);
  Plasma Browser Integration and session-file fallbacks; incognito counted without details; web
  apps shown as their own apps; split-view tabs counted as visible.
- Terminal tracking: kitty remote control, a `/proc` fallback for other terminals, and tmux panes.
- AI agents per project, with the time you watched them and the time they were working.
- Media and microphone signals for "watching" and "call" time; background listening.
- Running apps from windows, systemd app units and tray icons, never counted as screen time.
- Query-time classification: idle, call and watching rules apply to all past days.
- Local dashboard: day ribbon, apps and sites, agents, trends, settings, custom CSS, light and dark
  themes, and a live port change.
- Command line: `status`, `pause`, `resume`, `setup`, `doctor` and `export`.
- Arch PKGBUILD and a systemd user unit.

[Unreleased]: https://github.com/abhimangs/arch-tracker/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/abhimangs/arch-tracker/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/abhimangs/arch-tracker/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/abhimangs/arch-tracker/tree/v0.1.0
