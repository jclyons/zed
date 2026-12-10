# `zed --agent-close` / `--agent-rename` (fork notes)

Companion to `--agent-new` / `--agent-list` (design: `designs/cpzed-3-agent-new.md`, sandbox root).

- `zed --agent-close <thread-id>`: closes that **terminal** thread (the sidebar's close: the terminal process
  and the metadata store entry go). Stale threads of closed workspaces (store only) are deleted too.
  Unknown id: exit 0, `{"closed": false, "message": "no such thread: ..."}`. Malformed id: exit 1.
  An agent-panel (non-terminal) thread id is refused: exit 7, nothing changed.
- `zed --agent-close --title "<exact title>"`: same by exact (custom) title. No match: exit 0. Several
  matches: exit 5, stderr lists the ids, nothing is closed (close one by id).
- `zed --agent-rename <id> "<title>"`: sets the custom title; replies with the `--agent-new` JSON
  (`id, kind, title, working_directory, folder_paths, window_id, workspace_id`). Unknown id: exit 3.
  Empty, multi-line or over-200-character title: exit 1.
- Exit codes (one table for all `--agent-*` commands): 0 ok (also: close of an unknown id/title);
  1 generic (bad args, invalid id/title, read-only, app too old to answer); 2 timeout (incl. metadata
  load); 3 no match / unknown id (rename); 4 AI disabled; 5 ambiguous title (close); 6 reserved for
  hierarchy refusals (cycle etc., H7); 7 not a terminal thread (agent-panel thread refused);
  8 remote session, 10 stop failed or unconfirmed (both `--agent-stop`), 9 liveness unknown
  (`--agent-stop`, `--agent-close-stale`). Success reply for close:
  `{"id", "kind", "title", "closed": true, "was_open": bool}`.
- Wire: `CliRequest::CloseAgentThread { id, title }` and `RenameAgentThread { id, title }` appended last
  (bincode; CLI and app must come from the same tree). Handler: `crates/zed/src/zed/cli_agent.rs`.
- `zed --agent-stop <session-8hex | thread-id> [--dry-run]`: stops the background session
  (`claude stop`) and closes **every** local terminal thread running `claude attach <that id>`. A stop
  record (`~/.claude/cpzed-lifecycle/stopped/<id>.json`) is written before the stop, so neither the
  thread marking nor the supervisor treats it as a crash. Reply: `{"target", "dry_run",
  "session": {"id", "name", "result": "stopped|already_gone|would_stop", "record"},
  "threads": [{"id", "title", "closed"}], "mirror": "not_synced"}`. Safe to repeat (`already_gone`,
  `threads: []`). Another machine's threads (the MBP mirror) are not touched.
  Exit 3: not an 8-hex id or an attach thread. Exit 4: this build is too old (or AI is disabled).
  Exit 8: the thread attaches over ssh; stderr has the command to run on that host. Exit 9:
  nothing done, because `claude agents --json` failed or listed no session, or the session moved to
  another job id (stderr names it). Exit 10: nothing closed. `session.result` is `stop_failed`
  (`claude stop` failed or the session is still listed; no stop record left) or `stop_unconfirmed`
  (`claude stop` exited 0 but the list could not be read afterwards; the record is kept).
  Timeouts: `stop.timeout_s` (10) and `stop.verify_s` (5) in `lifecycle.json`.
  Wire: `CliRequest::StopAgentSession { target, dry_run }` (index 11).
- `zed --agent-close-stale [--parent <id>] [--title-prefix <p>] [--dry-run]`: closes every local
  `claude attach` thread whose session is gone or stopped. Stops nothing. `--parent` limits it to that
  thread's descendants; `--title-prefix` matches the title without its `[stale] ` / `[stopped] ` marker.
  A thread is closed only if CPZed has had it marked for `close_stale.min_stale_s` (120, minimum 10;
  the clock restarts with CPZed), a fresh agents list does not contain its session, and it is not on
  `~/.claude/cpzed-lifecycle/keep.json` without a stop record (`close_stale.skip_keep_list`, true).
  Reply: `{"dry_run", "agents_rows", "closed": [{"id", "title", "session", "class": "dead|stopped",
  "stale_for_s"}], "skipped": [{"id", "title", "session", "reason"}]}`; a dry run lists under
  `would_close` and leaves `closed` empty. Reasons: `not_attach`, `remote`, `live`, `unknown`,
  `too_recent`, `keep_list`, `close_failed` (exit 1).
  Exit 9, nothing closed: empty or failed agents list, host up less than `close_stale.boot_grace_s`
  (600), or an unreadable keep.json. Exit 3: unknown `--parent`. Exit 4: this build is too old (or AI
  is disabled). Wire: `CliRequest::CloseStaleAgentThreads { parent, title_prefix, dry_run }` (index 12).
- Wind-down recipe: `bin/cpzed-launch --close NAME` (sandbox root).
