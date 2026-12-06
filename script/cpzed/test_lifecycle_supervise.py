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

    # fixtures
    def agents(self, rows):
        with open(os.path.join(self.fake, "agents.json"), "w") as f:
            json.dump(rows, f)

    def keep(self, *entries):
        with open(os.path.join(self.lc, "keep.json"), "w") as f:
            json.dump(list(entries), f)

    def entry(self, jid="abcd1234", name="cpzed-x", sid=SID):
        return {"id": jid, "name": name, "sessionId": sid, "model": "sonnet"}

    def job(self, jid="abcd1234", state="done", name="cpzed-x", sid=SID):
        d = os.path.join(self.home, ".claude", "jobs", jid)
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "state.json"), "w") as f:
            json.dump({"state": state, "name": name, "sessionId": sid}, f)

    def config(self, doc):
        d = os.path.join(self.home, ".config", "cpzed")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "lifecycle.json"), "w") as f:
            f.write(doc if isinstance(doc, str) else json.dumps(doc))

    def run_cli(self, *args, dt=0):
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
        self.run_cli("--clear", "cpzed-x")
        self.run_cli("--once")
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
    def test_backoff_then_park_alert_and_clear(self):
        self.dead_session()
        self.config({"restart": {"max_restarts": 3, "backoff_s": [100, 500],
                                 "verify_after_s": 10}})
        self.run_cli("--once")                    # restart 1 (t=0)
        self.run_cli("--once", dt=50)             # backoff 100 s
        self.assertEqual(len(self.respawns()), 1)
        self.run_cli("--once", dt=150)            # restart 2
        self.assertEqual(len(self.respawns()), 2)
        r = self.run_cli("--once", dt=400)        # backoff[1]=500 s from t=150
        self.assertIn("backoff", r.stdout)
        self.assertEqual(len(self.respawns()), 2)
        self.run_cli("--once", dt=700)            # restart 3
        self.assertEqual(len(self.respawns()), 3)
        self.run_cli("--once", dt=1500)           # budget used up: park + alert
        self.assertEqual(len(self.respawns()), 3)
        self.assertEqual(len(self.alerts()), 1)
        self.assertIn("parked", self.alerts()[0])
        self.assertTrue(list(self.ledger().values())[0]["parked"])
        self.run_cli("--once", dt=2000)           # parked stays parked
        self.assertEqual(len(self.respawns()), 3)
        self.run_cli("--clear", "cpzed-x")
        self.run_cli("--once", dt=2100)
        self.assertEqual(len(self.respawns()), 4)

    def test_failed_verify_recorded(self):
        self.dead_session()
        self.config({"restart": {"verify_after_s": 30}})
        self.run_cli("--once")
        r = self.run_cli("--once", dt=45)
        self.assertIn("verified FAILED", r.stdout)
        self.assertIs(list(self.ledger().values())[0]["attempts"][0]["verified"], False)

    def test_window_expiry_allows_restart(self):
        self.dead_session()
        self.config({"restart": {"max_restarts": 1, "window_min": 5}})
        self.run_cli("--once")
        self.run_cli("--once", dt=400)  # 400 s > 5 min window: attempt aged out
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


if __name__ == "__main__":
    unittest.main()
