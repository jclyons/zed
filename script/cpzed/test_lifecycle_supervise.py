"""Tests for lifecycle-supervise.  Everything runs in a temp HOME with a fake
`claude` first on PATH and fake job dirs: the real ~/.claude, keychain and
Zed data are never touched.   python3 -I -m unittest test_lifecycle_supervise
"""
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "lifecycle-supervise")
FAKE_CLAUDE = """#!/bin/sh
D="$FAKE_CLAUDE_DIR"
case "$1" in
  agents) cat "$D/agents.json" ;;
  respawn) echo "$2" >> "$D/respawn.log"; echo "restarted $2"; exit "$(cat "$D/respawn.rc" 2>/dev/null || echo 0)" ;;
  *) exit 9 ;;
esac
"""
OTHER = {"id": "99999999", "sessionId": "zzzz", "name": "unrelated", "state": "idle"}
SID = "aaaaaaaa-1111-2222-3333-444444444444"


class Env(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = os.path.join(self.tmp.name, "home")
        self.fake = os.path.join(self.tmp.name, "fake")
        bindir = os.path.join(self.tmp.name, "bin")
        for d in (self.home, self.fake, bindir):
            os.makedirs(d)
        p = os.path.join(bindir, "claude")
        with open(p, "w") as f:
            f.write(FAKE_CLAUDE)
        os.chmod(p, 0o755)
        self.bindir = bindir
        self.lc = os.path.join(self.home, ".claude", "cpzed-lifecycle")
        os.makedirs(self.lc)
        self.t = 1_800_000_000
        self.load = "1"
        self.agents([])
        self.autowarm = True   # the first --once of a test is preceded by one silent pass
        self.warmed = False

    # fixtures
    def agents(self, rows):
        """Rows of `claude agents --json`; an unrelated live row is always present
        (an EMPTY list means a restarting daemon = unknown, tested separately)."""
        with open(os.path.join(self.fake, "agents.json"), "w") as f:
            json.dump(list(rows) + [OTHER], f)

    def keep(self, *entries):
        with open(os.path.join(self.lc, "keep.json"), "w") as f:
            json.dump(list(entries), f)

    def entry(self, jid="abcd1234", name="cpzed-x", sid=SID):
        return {"id": jid, "name": name, "sessionId": sid, "model": "sonnet"}

    def job(self, jid="abcd1234", state="done", name="cpzed-x", sid=SID):
        import datetime
        d = os.path.join(self.home, ".claude", "jobs", jid)
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "state.json"), "w") as f:
            json.dump({"state": state, "name": name, "sessionId": sid,
                       "updatedAt": datetime.datetime.fromtimestamp(self.t - 60, datetime.timezone.utc)
                       .strftime("%Y-%m-%dT%H:%M:%S.000Z")}, f)

    def config(self, doc):
        d = os.path.join(self.home, ".config", "cpzed")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "lifecycle.json"), "w") as f:
            f.write(doc if isinstance(doc, str) else json.dumps(doc))

    def run_cli(self, *args, dt=0):
        if args and args[0] == "--once" and self.autowarm and not self.warmed:
            self.warmed = True   # 2 consecutive dead passes are required: pass 1
            self._run(*args, dt=-1)
        return self._run(*args, dt=dt)

    def _run(self, *args, dt=0):
        env = dict(os.environ, HOME=self.home, FAKE_CLAUDE_DIR=self.fake,
                   PATH=self.bindir + ":/usr/bin:/bin",
                   CPZED_LIFECYCLE_NOW=str(self.t + dt),
                   CPZED_LIFECYCLE_LOAD=self.load,
                   CPZED_LIFECYCLE_HOSTNAME="test-host")
        return subprocess.run([sys.executable, "-I", SCRIPT, *args], env=env,
                              capture_output=True, text=True, timeout=60)

    def respawns(self):
        try:
            with open(os.path.join(self.fake, "respawn.log")) as f:
                return f.read().split()
        except FileNotFoundError:
            return []

    def alerts(self):
        try:
            with open(os.path.join(self.lc, "alerts.log")) as f:
                return f.read().splitlines()
        except FileNotFoundError:
            return []

    def ledger(self):
        with open(os.path.join(self.lc, "ledger.json")) as f:
            return json.load(f)

    def dead_session(self):
        self.keep(self.entry())
        self.job()


class Restart(Env):
    def test_dead_restarted_once_via_respawn(self):
        self.dead_session()
        r = self.run_cli("--once")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(self.respawns(), ["abcd1234"])
        # respawn brings it back; the next pass leaves it alone
        self.agents([{"id": "abcd1234", "sessionId": SID, "name": "cpzed-x", "state": "idle"}])
        self.run_cli("--once", dt=120)
        self.assertEqual(self.respawns(), ["abcd1234"])
        with open(os.path.join(self.lc, "supervise.log")) as f:
            self.assertIn("verified OK", f.read())

    def test_failed_row_is_dead(self):
        self.dead_session()
        self.agents([{"id": "abcd1234", "sessionId": SID, "name": "cpzed-x", "state": "failed"}])
        self.run_cli("--once")
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_live_not_restarted(self):
        self.dead_session()
        self.agents([{"id": "abcd1234", "sessionId": SID, "name": "cpzed-x", "state": "blocked"}])
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])

    def test_stopped_not_restarted(self):
        self.keep(self.entry())
        self.job(state="stopped")
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])

    def test_job_dir_gone_not_restarted(self):
        self.keep(self.entry())  # no job dir
        r = self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.assertIn("job dir gone", r.stdout)

    def test_held_not_restarted_then_cleared(self):
        self.dead_session()
        self.assertEqual(self.run_cli("--hold", "cpzed-x").returncode, 0)
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.run_cli("--clear", "cpzed-x")   # also resets the ledger streak
        self.run_cli("--once", dt=10)
        self.run_cli("--once", dt=70)
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_off_file_does_nothing(self):
        self.dead_session()
        open(os.path.join(self.lc, "OFF"), "w").close()
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])

    def test_disabled_flags_do_nothing(self):
        self.dead_session()
        for cfg in ({"enabled": False}, {"supervisor": {"enabled": False}},
                    {"restart": {"enabled": False}}, {"restart": {"scope": "off"}}):
            self.config(cfg)
            self.run_cli("--once")
            self.assertEqual(self.respawns(), [], cfg)

    def test_duplicate_by_sessionid_and_by_name(self):
        self.dead_session()
        self.agents([{"id": "ffff0000", "sessionId": SID, "name": "other", "state": "idle"}])
        self.run_cli("--once")
        self.agents([{"id": "ffff0000", "sessionId": "x", "name": "cpzed-x", "state": "idle"}])
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.agents([{"id": "ffff0000", "sessionId": "x", "name": "cpzed-x-2", "state": "idle"}])
        self.run_cli("--once")  # similar but not exact name: restart
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_missing_keep_file_and_bad_cli(self):
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.dead_session()
        with open(os.path.join(self.fake, "agents.json"), "w") as f:
            f.write("garbage")
        r = self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.assertIn("unknown", r.stdout)

    def test_bad_config_does_nothing_with_one_alert(self):
        self.dead_session()
        self.config("{not json")
        self.run_cli("--once")
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.assertEqual(len(self.alerts()), 1)
        self.config({"version": 2})
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])


class LoopGuard(Env):
    def pair(self, dt):
        """A restart needs the session dead in 2 consecutive passes: run two."""
        self.run_cli("--once", dt=dt - 1)
        return self.run_cli("--once", dt=dt)

    def test_backoff_then_park_alert_and_clear(self):
        self.dead_session()
        self.config({"restart": {"max_restarts": 3, "backoff_s": [100, 500],
                                 "verify_after_s": 10}})
        self.run_cli("--once")                    # restart 1 (t=0)
        self.pair(50)             # backoff 100 s
        self.assertEqual(len(self.respawns()), 1)
        self.pair(150)            # restart 2
        self.assertEqual(len(self.respawns()), 2)
        r = self.pair(400)        # backoff[1]=500 s from t=150
        self.assertIn("backoff", r.stdout)
        self.assertEqual(len(self.respawns()), 2)
        self.pair(700)            # restart 3
        self.assertEqual(len(self.respawns()), 3)
        self.pair(1500)           # budget used up: park + alert
        self.assertEqual(len(self.respawns()), 3)
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("parked", self.alerts()[0])
        self.assertTrue(list(self.ledger().values())[0]["parked"])
        self.pair(2000)           # parked stays parked
        self.assertEqual(len(self.respawns()), 3)
        self.run_cli("--clear", "cpzed-x")
        self.pair(2100)
        self.assertEqual(len(self.respawns()), 4)

    def test_failed_verify_recorded(self):
        self.dead_session()
        self.config({"restart": {"verify_after_s": 30}})
        self.run_cli("--once")
        self.pair(45)
        with open(os.path.join(self.lc, "supervise.log")) as f:
            self.assertIn("verified FAILED", f.read())
        self.assertIs(list(self.ledger().values())[0]["attempts"][0]["verified"], False)

    def test_window_expiry_allows_restart(self):
        self.dead_session()
        self.config({"restart": {"max_restarts": 1, "window_min": 5}})
        self.run_cli("--once")
        self.pair(400)  # 400 s > 5 min window: attempt aged out
        self.assertEqual(len(self.respawns()), 2)

    def test_load_gate_skips_restart_not_detection(self):
        self.dead_session()
        self.load = "9"
        self.config({"restart": {"load_gate": 8}})
        r = self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.assertIn("dead", r.stdout)
        self.assertIn("load_gate", r.stdout)
        self.load = "7"
        self.run_cli("--once")
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_respawn_failure_counts(self):
        self.dead_session()
        with open(os.path.join(self.fake, "respawn.rc"), "w") as f:
            f.write("1")
        self.run_cli("--once")
        self.assertFalse(list(self.ledger().values())[0]["attempts"][0]["ok"])


class Safety(Env):
    def setUp(self):
        super().setUp()
        self.autowarm = False

    def test_two_consecutive_dead_passes_required(self):
        self.dead_session()
        r = self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.assertIn("1/2", r.stdout)
        self.run_cli("--once", dt=60)
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_live_between_resets_the_streak(self):
        self.dead_session()
        self.run_cli("--once")
        self.agents([{"id": "abcd1234", "sessionId": SID, "name": "cpzed-x", "state": "idle"}])
        self.run_cli("--once", dt=60)
        self.agents([])
        self.run_cli("--once", dt=120)
        self.assertEqual(self.respawns(), [])  # dead only 1 pass since live
        self.run_cli("--once", dt=180)
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_empty_agents_list_is_unknown_never_dead(self):
        """Daemon restart: `claude agents --json` prints [] while sessions run."""
        self.dead_session()
        with open(os.path.join(self.fake, "agents.json"), "w") as f:
            f.write("[]")
        for n in range(4):
            r = self.run_cli("--once", dt=60 * n)
        self.assertEqual(self.respawns(), [])
        self.assertIn("unknown", r.stdout)

    def test_unknown_between_resets_the_streak(self):
        self.dead_session()
        self.run_cli("--once")                       # dead 1/2
        with open(os.path.join(self.fake, "agents.json"), "w") as f:
            f.write("[]")
        self.run_cli("--once", dt=60)                # unknown: reset
        self.agents([])
        self.run_cli("--once", dt=120)               # dead 1/2 again
        self.assertEqual(self.respawns(), [])

    def test_off_file_appearing_before_respawn(self):
        self.dead_session()
        self.run_cli("--once")
        open(os.path.join(self.lc, "OFF"), "w").close()
        self.run_cli("--once", dt=60)
        self.assertEqual(self.respawns(), [])

    def test_own_live_row_is_a_duplicate_even_without_sid_or_name(self):
        import importlib.machinery, importlib.util
        loader = importlib.machinery.SourceFileLoader("sup", SCRIPT)
        spec = importlib.util.spec_from_loader("sup", loader)
        sup = importlib.util.module_from_spec(spec)
        sys.path.insert(0, HERE)
        loader.exec_module(sup)
        e = {"id": "abcd1234"}
        self.assertIn("own row", sup.duplicate(e, None, [{"id": "abcd1234", "state": "idle"}]))
        self.assertIsNone(sup.duplicate(e, None, [{"id": "abcd1234", "state": "failed"}]))
        # stale rows of other ids never block
        self.assertIsNone(sup.duplicate({"id": "abcd1234", "name": "n"}, SID,
                                        [{"id": "ffff0000", "sessionId": SID, "name": "n", "state": "stopped"}]))

    def test_prefix_scope_recency_bound(self):
        self.config({"restart": {"scope": "prefixes", "prefixes": ["cpzed-"],
                                 "prefix_max_age_min": 30}})
        import datetime
        def iso(age_min):
            return datetime.datetime.fromtimestamp(self.t - age_min * 60, datetime.timezone.utc) \
                .strftime("%Y-%m-%dT%H:%M:%S.000Z")
        for jid, age in (("11111111", 10), ("22222222", 31), ("33333333", 60 * 24 * 20)):
            self.job(jid, state="failed", name="cpzed-" + jid, sid="s" + jid)
            path = os.path.join(self.home, ".claude", "jobs", jid, "state.json")
            doc = json.load(open(path))
            doc["updatedAt"] = iso(age)
            json.dump(doc, open(path, "w"))
        self.run_cli("--once")
        self.run_cli("--once", dt=60)
        self.assertEqual(self.respawns(), ["11111111"])

    def test_prefix_scope_missing_updated_at_not_restarted(self):
        self.config({"restart": {"scope": "prefixes", "prefixes": ["gld-"]}})
        self.job("11111111", state="failed", name="gld-a", sid="s1")
        path = os.path.join(self.home, ".claude", "jobs", "11111111", "state.json")
        doc = json.load(open(path))
        del doc["updatedAt"]
        json.dump(doc, open(path, "w"))
        self.run_cli("--once")
        self.run_cli("--once", dt=60)
        self.assertEqual(self.respawns(), [])


class Scope(Env):
    def test_prefixes_scope_only_failed_prefix_jobs(self):
        self.config({"restart": {"scope": "prefixes", "prefixes": ["gld-"]}})
        self.job("11111111", state="failed", name="gld-a", sid="s1")
        self.job("22222222", state="done", name="gld-b", sid="s2")      # maybe stopped: skip
        self.job("33333333", state="failed", name="other", sid="s3")    # wrong prefix
        self.run_cli("--once")
        self.assertEqual(self.respawns(), ["11111111"])

    def test_keep_list_scope_ignores_prefixes(self):
        self.config({"restart": {"prefixes": ["gld-"]}})
        self.job("11111111", state="failed", name="gld-a", sid="s1")
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])


class DryRun(Env):
    def snapshot(self):
        out = []
        for root, _, files in os.walk(self.home):
            out += [os.path.join(root, f) for f in files]
        return sorted(out)

    def test_dry_run_flag_writes_nothing(self):
        self.dead_session()
        self.config({"restart": {"max_restarts": 0}})  # would also park + alert
        before = self.snapshot()
        r = self.run_cli("--dry-run")
        self.assertEqual(self.respawns(), [])
        self.assertEqual(self.snapshot(), before)
        self.assertIn("DRY-RUN", r.stdout)

    def test_dry_run_would_restart(self):
        self.dead_session()
        self.autowarm = False
        self.run_cli("--once", dt=-1)   # a real first pass records dead 1/2
        before = self.snapshot()
        r = self.run_cli("--dry-run")
        self.assertIn("would run: claude respawn abcd1234", r.stdout)
        self.assertEqual(self.snapshot(), before)

    def test_dry_run_config_with_once(self):
        self.dead_session()
        self.config({"dry_run": True})
        self.run_cli("--once")
        self.assertEqual(self.respawns(), [])
        self.assertFalse(os.path.exists(os.path.join(self.lc, "ledger.json")))


class Status(Env):
    def test_status_text_and_json(self):
        self.dead_session()
        self.config({"restart": {"max_restarts": 7}})
        self.run_cli("--once")
        r = self.run_cli("--status")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("restart.max_restarts = 7  [file]", r.stdout)
        self.assertIn("restart.backoff_s = [60, 300, 900]  [default]", r.stdout)
        self.assertIn("cpzed-x [abcd1234] dead", r.stdout)
        self.assertIn("ledger:", r.stdout)
        j = json.loads(self.run_cli("--status", "--json").stdout)
        self.assertEqual(j["restart"]["max_restarts"], 7)
        self.assertEqual(j["keep_list"][0]["restarts_in_window"], 1)
        self.assertEqual(j["config"]["sources"]["restart.max_restarts"], "file")

    def test_status_shows_errors_and_off(self):
        self.config({"restart": {"max_restarts": "lots"}})
        open(os.path.join(self.lc, "OFF"), "w").close()
        out = self.run_cli("--status").stdout
        self.assertIn("error: restart.max_restarts", out)
        self.assertIn("DISABLED (OFF file present)", out)


class StopRecords(Env):
    """Temp HOME and fake `claude` only (see module docstring)."""

    def record(self, jid="abcd1234", name="cpzed-x", stopped_at=None, text=None):
        d = os.path.join(self.lc, "stopped")
        os.makedirs(d, exist_ok=True)
        path = os.path.join(d, jid + ".json")
        with open(path, "w") as f:
            if text is None:
                json.dump({"id": jid, "sessionId": SID, "name": name,
                           "stopped_at": stopped_at or self.t * 1000, "by": "agent-stop"}, f)
            else:
                f.write(text)
        return path

    def row(self, started_at, state="idle"):
        return {"id": "abcd1234", "sessionId": SID, "name": "cpzed-x", "state": state,
                "startedAt": started_at}

    def passes(self, start, n=3):
        for i in range(n):
            r = self.run_cli("--once", dt=start + 60 * i)
        return r

    def test_dead_with_record_is_skipped(self):
        self.dead_session()
        path = self.record()
        r = self.passes(0)
        self.assertEqual(self.respawns(), [])
        self.assertIn("stopped (stop record)", r.stdout)
        self.assertTrue(os.path.exists(path))

    def test_failed_row_older_than_record_is_skipped(self):
        self.dead_session()
        self.record()
        self.agents([self.row(self.t * 1000 - 1, "failed")])
        self.passes(0)
        self.assertEqual(self.respawns(), [])

    def test_void_record_cleared_then_restarted_again(self):
        self.dead_session()
        path = self.record()
        self.passes(0)
        self.agents([self.row(self.t * 1000 + 1)])  # revived after the stop
        r = self.run_cli("--once", dt=200)
        self.assertIn("void", r.stdout)
        self.assertFalse(os.path.exists(path))
        self.agents([])                             # and later dies
        self.passes(300, 2)
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_void_failed_row_is_restarted(self):
        self.dead_session()
        self.record()
        self.agents([self.row(self.t * 1000 + 1, "failed")])
        self.passes(0, 2)
        self.assertEqual(self.respawns(), ["abcd1234"])

    def test_garbage_record_is_restarted(self):
        self.dead_session()
        for n, text in enumerate((
                "{{garbage", "[]", '{"id":"abcd1234"}', '{"id":"bbbb2222","stopped_at":5}',
                '{"id":"abcd1234","stopped_at":"5"}', '{"id":"abcd1234","stopped_at":5.5}',
                '{"id":"abcd1234","stopped_at":-1}', '{"id":"abcd1234","stopped_at":5,"name":7}',
                '{"id":"abcd1234","stopped_at":5,"x":NaN}')):
            self.config({"restart": {"max_restarts": 50, "backoff_s": [1]}})
            self.record(text=text)
            self.passes(1000 * (n + 1), 2)
            self.assertEqual(len(self.respawns()), n + 1, text)

    def test_dry_run_does_not_clear_void_record(self):
        self.dead_session()
        path = self.record()
        self.agents([self.row(self.t * 1000 + 1)])
        r = self.run_cli("--dry-run")
        self.assertIn("would clear", r.stdout)
        self.assertTrue(os.path.exists(path))

    def test_status_lists_records(self):
        self.dead_session()
        self.record()
        self.record("11111111", name="gone")
        self.record("22222222", text="garbage")
        out = self.run_cli("--status").stdout
        self.assertIn("cpzed-x [abcd1234] stopped (stop record)", out)
        self.assertIn("gone [11111111] stopped ", out)
        self.assertNotIn("22222222", out)
        j = json.loads(self.run_cli("--status", "--json").stdout)
        self.assertEqual([s["id"] for s in j["stop_records"]], ["11111111", "abcd1234"])
        self.assertFalse(j["stop_records"][1]["void"])

    def test_clear_removes_only_that_names_records(self):
        self.dead_session()
        by_keep = self.record(name=None)             # matched via keep.json id
        by_name = self.record("11111111")            # matched via the record's name
        other = self.record("33333333", name="other")
        r = self.run_cli("--clear", "cpzed-x")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse(os.path.exists(by_keep))
        self.assertFalse(os.path.exists(by_name))
        self.assertTrue(os.path.exists(other))
        self.passes(0, 2)
        self.assertEqual(self.respawns(), ["abcd1234"])


if __name__ == "__main__":
    unittest.main()
