#!/usr/bin/env python3
"""Tests for lifecycle_config.py. Every test uses a temp HOME (never the real
~/.config or ~/.claude).  Run: python3 -I script/cpzed/test_lifecycle_config.py"""
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import lifecycle_config as lc  # noqa: E402

STUDIO = "Jonathans-Mac-Studio.local"
MBP = "Jonathans-MacBook-Pro.local"


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.home = self.tmp.name
        self.addCleanup(self.tmp.cleanup)

    def write(self, text):
        path = os.path.join(self.home, lc.CONFIG_REL)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "w") as f:
            f.write(text if isinstance(text, str) else json.dumps(text))

    def off(self):
        path = os.path.join(self.home, lc.OFF_REL)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        open(path, "w").close()


class Precedence(Base):
    def test_missing_file_is_defaults(self):
        res = lc.load(self.home, STUDIO)
        self.assertEqual(res["effective"], lc.schema_defaults(lc.load_schema()))
        self.assertEqual(set(res["sources"].values()) - {"machine"}, {"default"})
        self.assertFalse(res["do_nothing"])
        self.assertEqual(res["errors"], [])

    def test_file_over_default(self):
        self.write({"version": 1, "thread": {"poll_s": 9}, "dry_run": True})
        res = lc.load(self.home, STUDIO)
        self.assertEqual(res["effective"]["thread"]["poll_s"], 9)
        self.assertEqual(res["sources"]["thread.poll_s"], "file")
        self.assertEqual(res["sources"]["dry_run"], "file")
        self.assertEqual(res["sources"]["thread.stale_debounce_polls"], "default")
        self.assertEqual(res["effective"]["thread"]["stale_debounce_polls"], 2)

    def test_machine_over_file(self):
        self.write({"thread": {"poll_s": 9}, "machines": {"mbp": {"thread": {"poll_s": 20}}}})
        mbp = lc.load(self.home, MBP)
        self.assertEqual(mbp["host"], "mbp")
        self.assertEqual(mbp["effective"]["thread"]["poll_s"], 20)
        self.assertEqual(mbp["sources"]["thread.poll_s"], "machine")
        studio = lc.load(self.home, STUDIO)
        self.assertEqual(studio["effective"]["thread"]["poll_s"], 9)
        self.assertEqual(studio["sources"]["thread.poll_s"], "file")
        other = lc.load(self.home, "elsewhere.local")
        self.assertIsNone(other["host"])
        self.assertEqual(other["effective"]["thread"]["poll_s"], 9)

    def test_default_machines_section_applies_to_mbp(self):
        res = lc.load(self.home, "jonathans-macbook-pro")  # case and .local insensitive
        self.assertEqual(res["host"], "mbp")
        self.assertFalse(res["effective"]["supervisor"]["enabled"])
        self.assertEqual(res["sources"]["supervisor.enabled"], "machine")

    def test_off_file_forces_enabled_false(self):
        self.write({"enabled": True, "machines": {"studio": {"enabled": True}}})
        self.off()
        res = lc.load(self.home, STUDIO)
        self.assertFalse(res["effective"]["enabled"])
        self.assertEqual(res["sources"]["enabled"], "OFF")
        self.assertTrue(res["off"])

    def test_off_beats_machine_override(self):
        self.write({"machines": {"studio": {"enabled": True}}})
        self.off()
        self.assertEqual(lc.load(self.home, STUDIO)["sources"]["enabled"], "OFF")

    def test_hosts_from_file_pick_the_machine(self):
        self.write({"hosts": {"box": "box.local"}, "machines": {"box": {"thread": {"poll_s": 7}}}})
        res = lc.load(self.home, "BOX")
        self.assertEqual(res["host"], "box")
        self.assertEqual(res["effective"]["thread"]["poll_s"], 7)


class Merge(Base):
    def test_machines_and_hosts_merge_over_defaults(self):
        self.write({"hosts": {"box": "box.local"},
                    "machines": {"box": {"thread": {"poll_s": 7}}, "mbp": {"restart": {"max_restarts": 5}}}})
        mbp = lc.load(self.home, MBP)
        self.assertFalse(mbp["effective"]["restart"]["enabled"])  # default survives
        self.assertFalse(mbp["effective"]["supervisor"]["enabled"])
        self.assertEqual(mbp["effective"]["restart"]["max_restarts"], 5)
        self.assertEqual(mbp["effective"]["hosts"]["studio"], STUDIO)
        self.assertEqual(mbp["effective"]["hosts"]["box"], "box.local")
        self.assertEqual(mbp["sources"]["hosts"], "file")
        self.assertEqual(lc.load(self.home, "box")["effective"]["thread"]["poll_s"], 7)

    def test_version_must_be_the_integer_one(self):
        for text in ('{"version": 1.0}', '{"version": true}', '{"version": "1"}', '{"version": 0}'):
            self.write(text)
            self.assertTrue(lc.load(self.home, STUDIO)["do_nothing"], text)
        self.write('{"version": 1}')
        self.assertFalse(lc.load(self.home, STUDIO)["do_nothing"])


class Validation(Base):
    def test_bad_value_falls_back_and_is_listed(self):
        self.write({"thread": {"poll_s": "fast", "stale_debounce_polls": 4},
                    "mirror": {"direction": "two-way", "interval_s": 3, "max_writes_per_pass": 51},
                    "restart": {"backoff_s": []}})
        res = lc.load(self.home, STUDIO)
        eff = res["effective"]
        self.assertEqual(eff["thread"]["poll_s"], 5)
        self.assertEqual(eff["thread"]["stale_debounce_polls"], 4)
        self.assertEqual(eff["mirror"]["direction"], "one-way")
        self.assertEqual(eff["mirror"]["interval_s"], 60)
        self.assertEqual(eff["mirror"]["max_writes_per_pass"], 10)
        self.assertEqual(eff["restart"]["backoff_s"], [60, 300, 900])
        self.assertEqual(res["sources"]["thread.poll_s"], "default")
        text = "\n".join(res["errors"])
        for key in ("thread.poll_s", "mirror.direction", "mirror.interval_s",
                    "mirror.max_writes_per_pass", "restart.backoff_s"):
            self.assertIn(key, text)
        self.assertIn("not implemented", text)
        self.assertFalse(res["do_nothing"])

    def test_bool_is_not_an_integer(self):
        self.write({"thread": {"poll_s": True}})
        res = lc.load(self.home, STUDIO)
        self.assertEqual(res["effective"]["thread"]["poll_s"], 5)
        self.assertEqual(len(res["errors"]), 1)

    def test_bad_machine_value_is_dropped_and_listed(self):
        self.write({"thread": {"poll_s": 9}, "machines": {"studio": {"thread": {"poll_s": 0}}}})
        res = lc.load(self.home, STUDIO)
        self.assertEqual(res["effective"]["thread"]["poll_s"], 9)
        self.assertTrue(any("machines.studio.thread.poll_s" in e for e in res["errors"]))

    def test_unknown_key_is_a_warning(self):
        self.write({"surprise": 1, "thread": {"nope": 2}})
        res = lc.load(self.home, STUDIO)
        self.assertEqual(res["errors"], [])
        self.assertEqual(len(res["warnings"]), 2)

    def test_unparsable_file_means_do_nothing(self):
        self.write("{ not json")
        res = lc.load(self.home, STUDIO)
        self.assertTrue(res["do_nothing"])
        self.assertEqual(res["effective"], lc.schema_defaults(lc.load_schema()))
        self.assertTrue(res["errors"])

    def test_non_object_file_means_do_nothing(self):
        self.write("[1, 2]")
        self.assertTrue(lc.load(self.home, STUDIO)["do_nothing"])

    def test_unknown_version_means_do_nothing(self):
        self.write({"version": 2, "thread": {"poll_s": 9}})
        res = lc.load(self.home, STUDIO)
        self.assertTrue(res["do_nothing"])
        self.assertEqual(res["effective"]["thread"]["poll_s"], 5)
        self.assertIn("version", res["errors"][0])

    def test_do_nothing_still_honours_off(self):
        self.write("garbage")
        self.off()
        res = lc.load(self.home, STUDIO)
        self.assertTrue(res["do_nothing"])
        self.assertFalse(res["effective"]["enabled"])


class Status(Base):
    def test_status_json_cli_uses_the_given_home(self):
        self.write({"thread": {"poll_s": 11}})
        out = subprocess.run(
            [sys.executable, "-I", os.path.join(HERE, "lifecycle_config.py"), "--status", "--json",
             "--home", self.home, "--hostname", STUDIO],
            capture_output=True, text=True, check=True).stdout
        data = json.loads(out)
        self.assertEqual(data["effective"]["thread"]["poll_s"], 11)
        self.assertEqual(data["sources"]["thread.poll_s"], "file")

    def test_status_text_lists_sources_and_errors(self):
        self.write({"thread": {"poll_s": -1, "stale_debounce_polls": 3}})
        text = lc.format_status(lc.load(self.home, STUDIO))
        self.assertIn("thread.stale_debounce_polls = 3  [file]", text)
        self.assertIn("thread.poll_s = 5  [default]", text)
        self.assertIn("error: thread.poll_s", text)


if __name__ == "__main__":
    unittest.main()
