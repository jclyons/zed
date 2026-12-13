"""Tests for script/cpzed-deliverables.

ISOLATION: every test runs inside a fresh temp prefix: HOME, the deliverables dir, the ledger and the
git repo all live under it, PATH is only the fake gh dir plus /usr/bin:/bin (the real gh is unreachable),
and no real ~/.claude, ~/Library or gh auth is read or written.

Run one case:  python3 -m unittest test_deliverables.Acceptance.test_1_shared_pr_one_fetch
Mutation run:  ./run-mutants.sh   (script path is taken from $CPZED_DELIVERABLES_BIN)
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
BIN = os.environ.get("CPZED_DELIVERABLES_BIN") or os.path.join(HERE, "..", "cpzed-deliverables")
SCHEMA = json.load(open(os.path.join(HERE, "status.schema.v1.json")))


def validate(inst, schema, root=None, path="$"):
    """Minimal JSON-schema subset validator (stdlib only): $ref, type, enum, required, properties, items,
    minimum, pattern. Unknown properties are allowed (append-only schema)."""
    root = root or schema
    if "$ref" in schema:
        node = root
        for part in schema["$ref"][2:].split("/"):
            node = node[part]
        return validate(inst, node, root, path)
    types = schema.get("type")
    if types:
        types = [types] if isinstance(types, str) else types
        ok = False
        for t in types:
            py = {"object": dict, "array": list, "string": str, "integer": int, "boolean": bool, "null": type(None)}[t]
            if isinstance(inst, py) and not (t == "integer" and isinstance(inst, bool)) and not (t != "boolean" and isinstance(inst, bool) and t != "integer"):
                ok = True
        if not ok:
            raise AssertionError("%s: %r is not of type %s" % (path, inst, types))
    if "enum" in schema and inst not in schema["enum"]:
        raise AssertionError("%s: %r not in %s" % (path, inst, schema["enum"]))
    if "pattern" in schema and not re.search(schema["pattern"], inst):
        raise AssertionError("%s: %r !~ %s" % (path, inst, schema["pattern"]))
    if "minimum" in schema and inst < schema["minimum"]:
        raise AssertionError("%s: %r < minimum" % (path, inst))
    if isinstance(inst, dict):
        for r in schema.get("required", []):
            if r not in inst:
                raise AssertionError("%s: missing required %r" % (path, r))
        for k, sub in schema.get("properties", {}).items():
            if k in inst:
                validate(inst[k], sub, root, path + "." + k)
    if isinstance(inst, list) and "items" in schema:
        for n, x in enumerate(inst):
            validate(x, schema["items"], root, "%s[%d]" % (path, n))


def pr_node(number, title, state="OPEN", draft=False, head="h" * 40, merge_oid=None, checks=(("ci1", "SUCCESS"),),
            statuses=()):
    ctx = [{"__typename": "CheckRun", "name": n, "status": "COMPLETED", "conclusion": c} for n, c in checks]
    ctx += [{"__typename": "StatusContext", "context": n, "state": s} for n, s in statuses]
    return {"number": number, "title": title, "url": "https://github.com/jclyons/zed/pull/%d" % number,
            "state": state, "isDraft": draft, "mergedAt": None, "headRefName": "b%d" % number,
            "headRefOid": head, "mergeCommit": {"oid": merge_oid} if merge_oid else None,
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "SUCCESS", "contexts": {"nodes": ctx}}}}]}}


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="cpzed-deliv-test-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.home = os.path.join(self.tmp, "home")
        self.fakebin = os.path.join(self.tmp, "fakebin")
        os.makedirs(self.home)
        os.makedirs(self.fakebin)
        os.symlink(os.path.join(HERE, "fake-gh"), os.path.join(self.fakebin, "gh"))
        self.log = os.path.join(self.tmp, "gh.log")
        self.data = os.path.join(self.tmp, "gh-data.json")
        self.ledger = os.path.join(self.tmp, "ledger.json")
        self.git = os.path.join(self.tmp, "zed.git")
        self.set_data({"prs": {}, "branches": {}})
        with open(self.ledger, "w") as f:
            json.dump({"prs": []}, f)
        open(self.log, "w").close()
        self.env = {
            "HOME": self.home, "PATH": self.fakebin + ":/usr/bin:/bin",
            "FAKE_GH_DATA": self.data, "FAKE_GH_LOG": self.log,
            "CPZED_LEDGER": self.ledger, "CPZED_ZED_GIT": self.git, "CPZED_DELIVERABLES_TTL": "120",
        }

    def set_data(self, d):
        with open(self.data, "w") as f:
            json.dump(d, f)

    def run_cli(self, *args, extra=None, check=True):
        env = dict(self.env)
        env.update(extra or {})
        p = subprocess.run([sys.executable, BIN] + list(args), env=env, capture_output=True, text=True)
        if check and p.returncode != 0:
            raise AssertionError("rc=%d stderr=%s" % (p.returncode, p.stderr))
        return p

    def status(self, session, *more, extra=None):
        p = self.run_cli("status", "--session", session, "--json", *more, extra=extra)
        out = json.loads(p.stdout)
        validate(out, SCHEMA)
        return out

    def gh_calls(self):
        with open(self.log) as f:
            return [l for l in f.read().splitlines() if l]

    def make_git(self):
        """temp bare repo with commits c1 <- c2 <- c3; returns shas"""
        w = os.path.join(self.tmp, "work")
        env = {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@t", "GIT_COMMITTER_NAME": "t",
               "GIT_COMMITTER_EMAIL": "t@t", "PATH": "/usr/bin:/bin", "HOME": self.home}
        subprocess.run(["git", "init", "-q", w], check=True, env=env)
        shas = []
        for n in range(3):
            subprocess.run(["git", "-C", w, "commit", "-q", "--allow-empty", "-m", "c%d" % n], check=True, env=env)
            shas.append(subprocess.run(["git", "-C", w, "rev-parse", "HEAD"], check=True, env=env,
                                       capture_output=True, text=True).stdout.strip())
        subprocess.run(["git", "clone", "-q", "--bare", w, self.git], check=True, env=env)
        return shas


class Acceptance(Base):
    def test_1_shared_pr_one_fetch(self):
        self.set_data({"prs": {"jclyons/zed#17": pr_node(17, "CPZED-BADGES: x")}, "branches": {}})
        self.run_cli("add", "pr", "17", "--session", "alpha")
        self.run_cli("add", "pr", "jclyons/zed#17", "--session", "beta")
        a = self.status("alpha")
        b = self.status("beta")
        self.assertEqual(len(self.gh_calls()), 1, self.gh_calls())
        self.assertEqual(a["items"][0]["shared_with"], ["beta"])
        self.assertEqual(b["items"][0]["shared_with"], ["alpha"])
        self.assertEqual(a["items"][0]["title"], "CPZED-BADGES: x")

    def test_2_merged_released_never_refetched(self):
        shas = self.make_git()
        os.makedirs(os.path.join(self.home, ".claude", "deliverables"), exist_ok=True)
        with open(os.path.join(self.home, ".claude", "deliverables", "deployed.json"), "w") as f:
            json.dump({"commit": shas[2], "version": "1.31.0-cpzed.4"}, f)
        self.set_data({"prs": {
            "jclyons/zed#1": pr_node(1, "merged+released", state="MERGED", merge_oid=shas[1]),
            "jclyons/zed#2": pr_node(2, "open")}, "branches": {}})
        self.run_cli("add", "pr", "1", "--session", "s")
        self.run_cli("add", "pr", "2", "--session", "s")
        env = {"CPZED_DELIVERABLES_TTL": "0"}  # everything not frozen is always stale
        first = self.status("s", extra=env)
        by = {i["ref"]: i for i in first["items"]}
        self.assertEqual(by["jclyons/zed#1"]["steps"][-1], {"label": "Released in 1.31.0-cpzed.4", "state": "done"})
        self.status("s", extra=env)
        calls = self.gh_calls()
        self.assertEqual(len(calls), 2, calls)
        self.assertIn("pr1:", calls[0])
        self.assertIn("pr2:", calls[0])
        self.assertNotIn("pr1:", calls[1])  # frozen: not asked again
        self.assertIn("pr2:", calls[1])     # the open PR still is

    def test_3_gh_timeout_returns_cache_stale_within_8s(self):
        self.set_data({"prs": {"jclyons/zed#5": pr_node(5, "cached title")}, "branches": {}})
        self.run_cli("add", "pr", "5", "--session", "s")
        self.status("s", extra={"CPZED_DELIVERABLES_TTL": "0"})  # warm the cache
        t0 = time.monotonic()
        out = self.status("s", extra={"CPZED_DELIVERABLES_TTL": "0", "FAKE_GH_MODE": "hang"})
        elapsed = time.monotonic() - t0
        self.assertLess(elapsed, 8.5, elapsed)
        self.assertTrue(out["stale"])
        it = out["items"][0]
        self.assertEqual(it["title"], "cached title")
        self.assertIn("timed out", it["error"])

    def test_4_concurrent_adds_lose_nothing(self):
        n = 12
        errs = []

        def add(i):
            p = self.run_cli("add", "pr", str(100 + i), "--session", "s", extra={"CPZED_DELIVERABLES_TEST_HOLD_MS": "150"},
                             check=False)
            if p.returncode:
                errs.append(p.stderr)

        ts = [threading.Thread(target=add, args=(i,)) for i in range(n)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(errs, [])
        m = json.loads(self.run_cli("list", "--session", "s", "--json").stdout)
        self.assertEqual(sorted(i["ref"] for i in m["items"]), sorted("jclyons/zed#%d" % (100 + i) for i in range(n)))

    def test_5_output_validates_against_schema_v1(self):
        self.set_data({"prs": {"jclyons/zed#7": pr_node(7, "t", statuses=(("reviewer", "SUCCESS"),))},
                       "branches": {"jclyons/zed:feat": pr_node(8, "branch pr", draft=True)}})
        with open(self.ledger, "w") as f:
            json.dump({"prs": [{"pr": 7, "sha": "h" * 40, "reviewer": "clean", "tester": "clean", "hold": False,
                                "user_approved": True}]}, f)
        self.run_cli("add", "pr", "7", "--session", "s", "--session-id", "abcd1234")
        self.run_cli("add", "branch", "feat", "--session", "s")
        out = self.status("abcd1234")  # resolves by session id; status() validates against the schema
        self.assertEqual(out["session"], "s")
        kinds = [(i["kind"], i["auto"]) for i in out["items"]]
        self.assertEqual(kinds, [("pr", False), ("branch", False), ("pr", True)])
        pr7 = out["items"][0]
        self.assertEqual(pr7["progress"], {"done": 4, "total": 6})  # opened, CI, reviewer (status), tester (ledger)
        self.assertTrue(pr7["ledger"]["sha_matches_head"])
        # the validator itself must reject a broken document
        bad = json.loads(json.dumps(out))
        del bad["items"][0]["progress"]
        with self.assertRaises(AssertionError):
            validate(bad, SCHEMA)

    def _merged_pair(self, deployed_commit_index, write_deployed=True):
        shas = self.make_git()
        if write_deployed:
            os.makedirs(os.path.join(self.home, ".claude", "deliverables"), exist_ok=True)
            with open(os.path.join(self.home, ".claude", "deliverables", "deployed.json"), "w") as f:
                json.dump({"commit": shas[deployed_commit_index], "version": "9.9.9"}, f)
        self.set_data({"prs": {"jclyons/zed#1": pr_node(1, "merged", state="MERGED", merge_oid=shas[2])}, "branches": {}})
        self.run_cli("add", "pr", "1", "--session", "s")
        env = {"CPZED_DELIVERABLES_TTL": "0"}
        first = self.status("s", extra=env)
        self.status("s", extra=env)
        return first, self.gh_calls()

    def test_6_merged_not_ancestor_of_deployed_is_refetched(self):
        first, calls = self._merged_pair(1)  # deployed = c1, merge commit = c2 (newer, NOT an ancestor)
        self.assertEqual(len(calls), 2, calls)
        self.assertEqual(first["items"][0]["steps"][-1], {"label": "Released", "state": "todo"})

    def test_7_merged_without_deployed_json_is_refetched(self):
        first, calls = self._merged_pair(0, write_deployed=False)
        self.assertEqual(len(calls), 2, calls)
        self.assertEqual(first["items"][0]["steps"][-1]["state"], "todo")

    def test_8_reserved_session_names_rejected(self):
        for bad in (".cache", "deployed", "cache", ".hidden"):
            p = self.run_cli("add", "pr", "1", "--session", bad, check=False)
            self.assertNotEqual(p.returncode, 0, bad)
        self.assertFalse(os.path.exists(os.path.join(self.home, ".claude", "deliverables", "deployed.json")))
        self.assertFalse(os.path.exists(os.path.join(self.home, ".claude", "deliverables", ".cache.json")))


class Extras(Base):
    def _ticket_item(self, title, ledger_ticket=None):
        self.set_data({"prs": {"jclyons/zed#9": pr_node(9, title)}, "branches": {}})
        entry = {"pr": 9, "sha": "h" * 40}
        if ledger_ticket:
            entry["ticket"] = ledger_ticket
        with open(self.ledger, "w") as f:
            json.dump({"prs": [entry]}, f)
        self.run_cli("add", "pr", "9", "--session", "s")
        return self.status("s")["items"][0]

    def test_ticket_from_ledger_beats_title(self):
        it = self._ticket_item("CPZED-TITLE: x", ledger_ticket="CPZED-30")
        self.assertEqual((it["ticket"], it["ticket_source"]), ("CPZED-30", "ledger"))

    def test_ticket_from_title_key(self):
        it = self._ticket_item("CPZED-D1: deliverables collector (PR and branch)")
        self.assertEqual((it["ticket"], it["ticket_source"]), ("CPZED-D1", "title"))


    def test_add_is_idempotent_and_rm(self):
        self.run_cli("add", "pr", "3", "--session", "s")
        self.run_cli("add", "pr", "3", "--session", "s")
        self.run_cli("add", "branch", "x", "--session", "s")
        self.assertEqual(len(json.loads(self.run_cli("list", "--session", "s", "--json").stdout)["items"]), 2)
        self.run_cli("rm", "3", "--session", "s")
        self.assertEqual([i["ref"] for i in json.loads(self.run_cli("list", "--session", "s", "--json").stdout)["items"]], ["zed:x"])

    def test_ticket_key_allows_lowercase_suffix(self):
        it = self._ticket_item("CPZED-W4b: thing")
        self.assertEqual((it["ticket"], it["ticket_source"]), ("CPZED-W4b", "title"))

    def test_load_refs_callable_without_session(self):
        import importlib.machinery, importlib.util
        self.set_data({"prs": {"jclyons/zed#11": pr_node(11, "CPZED-X: y")}, "branches": {}})
        old = dict(os.environ)
        os.environ.update(self.env)
        try:
            loader = importlib.machinery.SourceFileLoader("cpzed_deliverables_mod", BIN)
            mod = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
            loader.exec_module(mod)
            refs, errors = mod.load_refs({"jclyons/zed": {11}}, {})
            refs2, _ = mod.load_refs({"jclyons/zed": {11}}, {})
        finally:
            os.environ.clear()
            os.environ.update(old)
        self.assertEqual(errors, {})
        self.assertEqual(refs["pr:jclyons/zed#11"]["rec"]["title"], "CPZED-X: y")
        self.assertEqual(len(self.gh_calls()), 1)  # second call served from the shared cache
        self.assertIn("pr:jclyons/zed#11", refs2)

    def test_ticket_null_when_no_key(self):
        it = self._ticket_item("fix a thing: details")
        self.assertIsNone(it["ticket"])
        self.assertNotIn("ticket_source", it)

    def test_empty_manifest_status(self):
        out = self.status("nobody")
        self.assertEqual(out["items"], [])
        self.assertEqual(self.gh_calls(), [])


if __name__ == "__main__":
    unittest.main()
