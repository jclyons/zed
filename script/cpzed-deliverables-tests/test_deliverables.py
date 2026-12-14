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
TREE_SCHEMA = json.load(open(os.path.join(HERE, "tree.schema.v2.json")))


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
        self.assertEqual(by["jclyons/zed#1"]["steps"][-1], {"label": "Installed in 1.31.0-cpzed.4", "state": "done"})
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
        self.assertEqual(first["items"][0]["steps"][-1], {"label": "Installed", "state": "todo"})

    def test_7_merged_without_deployed_json_is_refetched(self):
        first, calls = self._merged_pair(0, write_deployed=False)
        self.assertEqual(len(calls), 2, calls)
        # install not tracked (D1c stopgap): the last step is unknown, not todo
        self.assertEqual(first["items"][0]["steps"][-1], {"label": "Installed ?", "state": "unknown"})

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

    def test_ticket_project_must_be_upper_case(self):
        it = self._ticket_item("cpzed-5: thing")
        self.assertIsNone(it["ticket"])
        it = self._ticket_item("Cpzed-5: thing")
        self.assertEqual(it["ticket"], None)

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


class RefactorPaths(Base):
    """Paths of the D1 load_refs refactor that only the tester's probes covered (PR #34 review) + the
    non-string ledger ticket fix."""

    def test_refresh_refetches_then_force_floor_holds(self):
        self.set_data({"prs": {"jclyons/zed#4": pr_node(4, "t")}, "branches": {}})
        self.run_cli("add", "pr", "4", "--session", "s")
        self.status("s")                      # TTL 120: one fetch
        self.status("s")                      # still fresh: none
        self.assertEqual(len(self.gh_calls()), 1)
        self.status("s", "--refresh")         # forced: refetch
        self.assertEqual(len(self.gh_calls()), 2)
        self.status("s", "--refresh")         # inside the 30 s floor: served from cache
        self.assertEqual(len(self.gh_calls()), 2)

    def test_branch_only_repo_is_fetched(self):
        self.set_data({"prs": {}, "branches": {"jclyons/zed:feat": pr_node(21, "CPZED-X: from branch")}})
        self.run_cli("add", "branch", "feat", "--session", "s")
        out = self.status("s")
        self.assertEqual([c for c in self.gh_calls() if "br0:" in c].__len__(), 1)
        self.assertEqual([(i["kind"], i["auto"]) for i in out["items"]], [("branch", False), ("pr", True)])
        self.assertEqual(out["items"][1]["ref"], "jclyons/zed#21")

    def test_status_fetches_only_its_own_refs(self):
        self.set_data({"prs": {"jclyons/zed#31": pr_node(31, "a"), "jclyons/zed#32": pr_node(32, "b")}, "branches": {}})
        self.run_cli("add", "pr", "31", "--session", "alpha")
        self.run_cli("add", "pr", "32", "--session", "beta")
        self.status("alpha")
        calls = self.gh_calls()
        self.assertEqual(len(calls), 1)
        self.assertIn("pr31:", calls[0])
        self.assertNotIn("pr32:", calls[0])

    def _ticket(self, title, ledger_ticket):
        self.set_data({"prs": {"jclyons/zed#9": pr_node(9, title)}, "branches": {}})
        with open(self.ledger, "w") as f:
            json.dump({"prs": [{"pr": 9, "sha": "h" * 40, "ticket": ledger_ticket}]}, f)
        self.run_cli("add", "pr", "9", "--session", "s")
        return self.status("s", extra={"CPZED_DELIVERABLES_TTL": "0"})["items"][0]

    def test_blank_ledger_ticket_falls_through_to_title(self):
        for blank in ("", "   "):
            it = self._ticket("CPZED-W4b: x", blank)
            self.assertEqual((it["ticket"], it["ticket_source"]), ("CPZED-W4b", "title"), repr(blank))

    def test_non_string_ledger_ticket_yields_null(self):
        for bad in (123, True, ["CPZED-1"], {"k": 1}):
            it = self._ticket("no key here", bad)  # status() validates against the schema: string|null
            self.assertIsNone(it["ticket"], repr(bad))
            self.assertNotIn("ticket_source", it)
            self.assertEqual(self._ticket("CPZED-W4b: x", bad)["ticket"], "CPZED-W4b", repr(bad))


class WorkstreamsFile(Base):
    def ws(self, *args, **kw):
        return self.run_cli("ws", *args, **kw)

    def rd(self):
        with open(self.wpath()) as f:
            return f.read()

    def wpath(self):
        return os.path.join(self.home, ".claude", "deliverables", "workstreams", "cpzed.json")

    def doc(self):
        return json.loads(self.ws("list").stdout)

    def seed(self):
        self.ws("add", "winddown", "--title", "Wind-down", "--group", "B Agent/thread API", "--state", "building")
        self.run_cli("task", "add", "w1", "--ws", "winddown", "--title", "Stop record",
                     "--key", "CPZED-W1", "--key", "CPZED-WINDDOWN W1", "--owner", "cpzed-w1")

    def task(self, doc=None):
        return (doc or self.doc())["workstreams"][0]["tasks"][0]

    def test_verbs_build_a_v2_file(self):
        self.seed()
        self.run_cli("own", "w1", "cpzed-manager")
        self.run_cli("own", "w1", "cpzed-w1")  # idempotent
        self.run_cli("key", "w1", "W1 old")
        self.run_cli("set", "w1", "--state", "done")
        self.run_cli("item", "add", "w1a", "--task", "w1", "--title", "first")
        d = self.doc()
        w = d["workstreams"][0]
        self.assertEqual((w["id"], w["group"], w["state"], w["link"], w["owners"]),
                         ("winddown", "B Agent/thread API", "building", None, []))
        t = w["tasks"][0]
        self.assertEqual((t["state"], t["owners"], t["keys"], t["link"], t["deliverables"]),
                         ("done", ["cpzed-w1", "cpzed-manager"], ["CPZED-W1", "CPZED-WINDDOWN W1", "W1 old"], None, []))
        self.assertEqual(t["items"][0]["id"], "w1a")
        self.assertEqual(d["version"], 2)
        self.run_cli("own", "w1", "cpzed-manager", "--rm")
        self.run_cli("key", "w1", "W1 old", "--rm")
        t = self.task()
        self.assertEqual((t["owners"], t["keys"]), (["cpzed-w1"], ["CPZED-W1", "CPZED-WINDDOWN W1"]))

    def test_add_is_an_upsert_and_never_duplicates(self):
        self.seed()
        self.ws("add", "winddown", "--state", "done")
        self.run_cli("task", "add", "w1", "--ws", "winddown", "--state", "review")
        d = self.doc()
        self.assertEqual(len(d["workstreams"]), 1)
        self.assertEqual(len(d["workstreams"][0]["tasks"]), 1)
        self.assertEqual((d["workstreams"][0]["state"], self.task(d)["state"]), ("done", "review"))
        self.assertEqual(d["workstreams"][0]["title"], "Wind-down")

    def test_rejects_bad_input_and_writes_nothing(self):
        self.seed()
        self.ws("add", "other", "--title", "o")
        before = self.rd()
        bad = [
            ("ws", "add", "Bad_Id", "--title", "x"),
            ("ws", "add", "x" * 41, "--title", "x"),
            ("ws", "add", "z", "--title", "x", "--state", "wip"),
            ("ws", "add", "newws"),  # a new workstream needs a title
            ("task", "add", "t9", "--ws", "nope", "--title", "x"),
            ("task", "add", "t9", "--ws", "other", "--title", "x", "--key", "CPZED-W1"),  # key owned by w1
            ("task", "add", "t9", "--ws", "other", "--title", "x", "--key", "cpzed-winddown  w1"),  # normalised clash
            ("task", "add", "w1", "--ws", "other", "--title", "x"),  # lives in another workstream
            ("task", "add", "other", "--ws", "winddown", "--title", "x"),  # id taken by a workstream
            ("task", "add", "t9", "--ws", "other", "--title", "x", "--link", "epic:CPZED-1"),  # wrong kind for a task
            ("task", "add", "t9", "--ws", "other", "--title", "x", "--link", "ticket:not a key"),
            ("item", "add", "i9", "--task", "other", "--title", "x"),  # parent is a workstream
            ("key", "nope", "k"), ("set", "nope", "--state", "done"), ("set", "w1", "--state", "wip"),
            ("own", "w1", "bad name"), ("link", "w1", "ticket", "lower-1"), ("set", "w1", "--parent", "w1"),
            ("deliverable", "add", "winddown", "7"),  # a workstream has no deliverables
        ]
        rcs = [self.run_cli(*a, check=False).returncode for a in bad]
        self.assertTrue(all(r != 0 for r in rcs), rcs)
        self.assertEqual(self.rd(), before)  # nothing written by any refused verb

    def test_duplicate_key_across_levels_writes_nothing(self):
        self.seed()
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i", "--key", "CPZED-I1")
        before = self.rd()
        for args in (("key", "i1", "CPZED-W1"), ("key", "winddown", "cpzed-i1"),
                     ("item", "add", "i2", "--task", "w1", "--title", "j", "--key", "CPZED-W1"),
                     ("link", "w1", "ticket", "CPZED-I1")):
            self.assertNotEqual(self.run_cli(*args, check=False).returncode, 0, args)
        self.assertEqual(self.rd(), before)
        # a link ref and a key share one namespace too
        self.run_cli("link", "w1", "ticket", "GLD-5")
        self.assertNotEqual(self.run_cli("key", "i1", "gld-5", check=False).returncode, 0)
        self.assertEqual(json.loads(self.run_cli("keys").stdout)["gld-5"],
                         {"id": "w1", "level": "task", "via": "link"})

    def test_pr_is_a_deliverable_of_at_most_one_node(self):
        self.seed()
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i")
        self.run_cli("deliverable", "add", "w1", "jclyons/zed#8")
        self.run_cli("deliverable", "add", "w1", "8")  # same node: idempotent
        before = self.rd()
        for args in (("deliverable", "add", "i1", "8"), ("item", "add", "i2", "--task", "w1", "--title", "j",
                                                          "--deliverable", "jclyons/zed#8")):
            self.assertNotEqual(self.run_cli(*args, check=False).returncode, 0, args)
        self.assertEqual(self.rd(), before)
        self.assertEqual(self.task()["deliverables"], [{"kind": "pr", "ref": "jclyons/zed#8"}])
        self.run_cli("deliverable", "rm", "w1", "8")
        self.run_cli("deliverable", "add", "i1", "8")  # free again
        self.assertEqual(self.task()["items"][0]["deliverables"], [{"kind": "pr", "ref": "jclyons/zed#8"}])

    def test_link_set_and_remove(self):
        self.seed()
        self.run_cli("link", "w1", "ticket", "GLD-512")
        self.run_cli("link", "winddown", "epic", "CPZED-1")
        d = self.doc()
        self.assertEqual(self.task(d)["link"], {"kind": "ticket", "ref": "GLD-512"})
        self.assertEqual(d["workstreams"][0]["link"], {"kind": "epic", "ref": "CPZED-1"})
        self.run_cli("link", "w1", "--rm")
        self.assertIsNone(self.task()["link"])

    def test_ws_rm_and_node_rm_need_force_when_not_empty(self):
        self.seed()
        self.assertNotEqual(self.ws("rm", "winddown", check=False).returncode, 0)
        self.assertNotEqual(self.run_cli("node", "rm", "winddown", check=False).returncode, 0)
        self.assertEqual(len(self.doc()["workstreams"]), 1)
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i")
        self.assertNotEqual(self.run_cli("node", "rm", "w1", check=False).returncode, 0)
        self.run_cli("node", "rm", "i1")
        self.run_cli("node", "rm", "w1")
        self.assertEqual(self.doc()["workstreams"][0]["tasks"], [])
        self.ws("rm", "winddown")
        self.assertEqual(self.doc()["workstreams"], [])

    def test_ws_rm_refuses_tasks_and_items_and_node_rm_removes_them(self):
        self.seed()
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i")
        before = self.rd()
        for ident in ("w1", "i1"):
            r = self.ws("rm", ident, "--force", check=False)
            self.assertNotEqual(r.returncode, 0, ident)
            self.assertIn("node rm", r.stderr)
        self.assertEqual(self.rd(), before)  # nothing written
        self.run_cli("node", "rm", "i1")
        self.assertEqual(self.task()["items"], [])
        self.assertEqual(self.ws("rm", "nope").returncode, 0)  # an unknown id stays a no-op

    def hand_edit(self, fn):
        d = json.loads(self.rd())
        fn(d)
        with open(self.wpath(), "w") as f:
            json.dump(d, f)

    def test_bad_hand_edited_deliverable_refs_are_refused_not_crashed(self):
        self.seed()
        for bad in ("jclyons/zed", "jclyons/zed#x", "#5", "5", "a b/c#1"):
            self.hand_edit(lambda d, bad=bad: d["workstreams"][0]["tasks"][0].__setitem__(
                "deliverables", [{"kind": "pr", "ref": bad}]))
            for args in (("tree", "--json", "--all"), ("ws", "list")):
                r = self.run_cli(*args, check=False)
                self.assertNotEqual(r.returncode, 0, (bad, args))
                self.assertNotIn("Traceback", r.stderr, (bad, args))
                self.assertIn("bad PR ref", r.stderr, (bad, args))

    def test_duplicate_keys_in_a_hand_edited_file_are_refused(self):
        self.seed()
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i", "--key", "CPZED-I1")
        for edit in (lambda d: d["workstreams"][0]["tasks"][0]["items"][0].__setitem__("keys", ["cpzed-w1"]),
                     lambda d: d["workstreams"][0]["tasks"][0]["items"][0].__setitem__("keys", ["a", "A"]) or
                     d["workstreams"][0]["tasks"][0].__setitem__("keys", ["CPZED-W1", "a"]),
                     lambda d: d["workstreams"][0]["tasks"][0].__setitem__(
                         "link", {"kind": "ticket", "ref": "cpzed-i1"})):
            self.seed_file = self.rd()
            self.hand_edit(edit)
            r = self.run_cli("tree", "--json", "--all", check=False)
            self.assertNotEqual(r.returncode, 0)
            self.assertIn("duplicate key", r.stderr)
            self.assertNotIn("Traceback", r.stderr)
            with open(self.wpath(), "w") as f:
                f.write(self.seed_file)
        self.assertEqual(self.run_cli("tree", "--json", "--all").returncode, 0)

    def test_a_nodes_own_key_and_link_may_match_and_count_once(self):
        self.seed()
        self.run_cli("key", "w1", "CPZED-99")
        self.run_cli("link", "w1", "ticket", "CPZED-99")  # same node: fine
        self.run_cli("key", "w1", "CPZED-98")
        self.run_cli("link", "w1", "ticket", "CPZED-98")
        self.assertEqual(self.task()["link"]["ref"], "CPZED-98")
        self.assertEqual(self.run_cli("tree", "--json", "--all").returncode, 0)  # the file still loads
        self.assertEqual(self.run_cli("ws", "list").returncode, 0)
        # but another node may not take either name
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i")
        for args in (("key", "i1", "CPZED-98"), ("link", "i1", "ticket", "CPZED-99")):
            self.assertNotEqual(self.run_cli(*args, check=False).returncode, 0, args)

    def load_script(self):
        import importlib.machinery, importlib.util
        loader = importlib.machinery.SourceFileLoader("cpzed_deliverables_under_test", BIN)
        spec = importlib.util.spec_from_loader(loader.name, loader)
        mod = importlib.util.module_from_spec(spec)
        loader.exec_module(mod)
        return mod

    def test_the_pre_write_check_refuses_a_document_the_loader_would_reject(self):
        self.seed()
        mod = self.load_script()
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i")
        doc = json.loads(self.rd())
        doc["workstreams"][0]["tasks"][0]["items"][0]["keys"] = ["cpzed-w1"]  # = the task's key
        own = json.loads(self.rd())
        own["workstreams"][0]["tasks"][0]["link"] = {"kind": "ticket", "ref": "cpzed-w1"}  # its OWN key: fine
        mod.check_doc(own, "x.json", writing=True)
        with self.assertRaises(SystemExit) as caught:
            mod.check_doc(doc, "x.json", writing=True)
        self.assertIn("refusing", str(caught.exception))
        self.assertIn("nothing was written", str(caught.exception))
        mod.check_doc(doc, "x.json", dup_keys=False, writing=True)  # repair mode lets it through

    def test_a_file_with_duplicate_keys_can_still_be_repaired(self):
        self.seed()
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i", "--key", "CPZED-I1")
        self.run_cli("item", "add", "i2", "--task", "w1", "--title", "j", "--key", "CPZED-I2")

        def dup(d):
            t = d["workstreams"][0]["tasks"][0]
            t["items"][0]["keys"] = ["CPZED-W1"]  # = the task's key
            t["items"][1]["link"] = {"kind": "ticket", "ref": "cpzed-w1"}
        self.hand_edit(dup)
        for args in (("tree", "--json", "--all"), ("ws", "list"), ("key", "i2", "X1")):
            r = self.run_cli(*args, check=False)
            self.assertNotEqual(r.returncode, 0, args)
            self.assertIn("duplicate key", r.stderr)
        self.run_cli("key", "i1", "CPZED-W1", "--rm")  # repair verbs load and write the file
        self.assertEqual(json.loads(self.rd())["workstreams"][0]["tasks"][0]["items"][0]["keys"], [])
        self.run_cli("link", "i2", "--rm")
        self.assertEqual(self.run_cli("tree", "--json", "--all").returncode, 0)  # fully repaired

    def test_node_rm_and_ws_rm_repair_a_file_with_duplicate_keys(self):
        self.seed()
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i")
        self.hand_edit(lambda d: d["workstreams"][0]["tasks"][0]["items"][0].__setitem__("keys", ["CPZED-W1"]))
        self.assertNotEqual(self.run_cli("tree", "--json", "--all", check=False).returncode, 0)
        self.run_cli("node", "rm", "i1")
        self.assertEqual(self.run_cli("tree", "--json", "--all").returncode, 0)
        self.hand_edit(lambda d: d["workstreams"][0]["tasks"].append(
            {"id": "w2", "keys": ["CPZED-W1"], "items": []}))
        self.assertNotEqual(self.run_cli("tree", "--json", "--all", check=False).returncode, 0)
        self.ws("rm", "winddown", "--force")
        self.assertEqual(self.doc()["workstreams"], [])

    def test_set_moves_between_parents(self):
        self.seed()
        self.ws("add", "other", "--title", "o")
        self.run_cli("task", "add", "w2", "--ws", "winddown", "--title", "w2")
        self.run_cli("item", "add", "i1", "--task", "w1", "--title", "i")
        self.run_cli("set", "w1", "--parent", "other")
        self.run_cli("set", "i1", "--parent", "w2")
        d = self.doc()
        self.assertEqual([[t["id"] for t in w["tasks"]] for w in d["workstreams"]], [["w2"], ["w1"]])
        self.assertEqual([i["id"] for i in d["workstreams"][0]["tasks"][0]["items"]], ["i1"])

    def test_projects_are_separate_files(self):
        self.ws("add", "a", "--title", "a", "--project", "other")
        self.assertEqual(self.doc()["workstreams"], [])
        self.assertEqual(json.loads(self.ws("list", "--project", "other").stdout)["workstreams"][0]["id"], "a")

    # --- corrupt / old files (tester, PR #35) ---

    def write_raw(self, text):
        os.makedirs(os.path.dirname(self.wpath()), exist_ok=True)
        with open(self.wpath(), "w") as f:
            f.write(text)

    def test_corrupt_file_refuses_every_verb_and_stays_untouched(self):
        for n, raw in enumerate(("{not json", "", "[]", '{"version": 2, "workstreams": 5}',
                                 '{"version": 9, "workstreams": []}', '{"version": 2, "workstreams": [{"title": "no id"}]}',
                                 '{"version": 2, "workstreams": [{"id": "a"}, {"id": "A"}]}',
                                 '{"version": 1, "workstreams": [{"key": "CPZED-A", "tickets": [{"title": "keyless"}]}]}',
                                 '{"workstreams": []}')):
            self.write_raw(raw)
            verbs = [("ws", "add", "y", "--title", "y"), ("ws", "rm", "y"), ("ws", "repos", "a/b"),
                     ("task", "add", "t", "--ws", "a", "--title", "t"), ("set", "a", "--state", "done"),
                     ("key", "a", "k"), ("own", "a", "s"), ("link", "a", "--rm"), ("node", "rm", "a"),
                     ("deliverable", "add", "a", "3"), ("ws", "list"), ("keys",)]
            for v in verbs:
                p = self.run_cli(*v, check=False)
                self.assertNotEqual(p.returncode, 0, (raw, v))
                self.assertIn("corrupt", p.stderr, (raw, v))
                self.assertNotIn("Traceback", p.stderr, (raw, v))  # a clear error, not a crash
            p = self.run_cli("tree", "--all", "--json", check=False)
            self.assertNotEqual(p.returncode, 0, raw)
            self.assertEqual(self.rd(), raw, "file was touched")
            self.assertEqual([f for f in os.listdir(os.path.dirname(self.wpath())) if "corrupt" in f or f.endswith(".bak")], [])

    def test_unreadable_file_is_not_treated_as_empty(self):
        self.seed()
        os.chmod(self.wpath(), 0)
        try:
            if os.access(self.wpath(), os.R_OK):
                self.skipTest("running as a user that ignores file modes")
            p = self.ws("add", "y", "--title", "y", check=False)
            self.assertNotEqual(p.returncode, 0)
        finally:
            os.chmod(self.wpath(), 0o644)
        self.assertEqual(self.doc()["workstreams"][0]["id"], "winddown")

    V1 = {"version": 1, "project": "cpzed", "repos": ["jclyons/zed"], "workstreams": [
        {"key": "CPZED-WINDDOWN", "title": "Wind-down", "group": "B", "state": "building", "doc": "", "extra": 1,
         "tickets": [{"key": "CPZED-W1", "title": "Stop record", "state": "done",
                      "aliases": ["CPZED-WINDDOWN W1"], "sessions": ["cpzed-w1"]}]}]}

    def test_v1_file_loads_and_upgrades_only_on_the_next_write(self):
        self.write_raw(json.dumps(self.V1))
        before = self.rd()
        d = self.doc()  # a read: file untouched
        self.assertEqual(self.rd(), before)
        self.assertEqual(d["version"], 2)
        w = d["workstreams"][0]
        self.assertEqual((w["id"], w["state"], w["extra"]), ("cpzed-winddown", "building", 1))
        t = w["tasks"][0]
        self.assertEqual((t["id"], t["owners"], t["keys"], t["state"], t["link"], t["deliverables"], t["items"]),
                         ("cpzed-w1", ["cpzed-w1"], ["CPZED-W1", "CPZED-WINDDOWN W1"], "done", None, [], []))
        self.set_data({"prs": {"jclyons/zed#3": pr_node(3, "CPZED-W1: x", state="MERGED")}, "branches": {},
                       "lists": {"jclyons/zed": [{"number": 3, "title": "CPZED-W1: x", "headRefName": "b3", "state": "MERGED"}]}})
        out = json.loads(self.run_cli("tree", "--all", "--json").stdout)
        validate(out, TREE_SCHEMA)
        self.assertEqual(out["workstreams"][0]["children"][0]["deliverables"][0]["ref"], "jclyons/zed#3")
        self.assertEqual(self.rd(), before)  # tree never writes it
        self.run_cli("own", "cpzed-w1", "cpzed-manager")  # the next write
        raw = json.loads(self.rd())
        self.assertEqual(raw["version"], 2)
        self.assertNotIn("tickets", raw["workstreams"][0])
        t2 = raw["workstreams"][0]["tasks"][0]
        self.assertEqual((t2["id"], t2["keys"], t2["owners"]),
                         ("cpzed-w1", ["CPZED-W1", "CPZED-WINDDOWN W1"], ["cpzed-w1", "cpzed-manager"]))

    def test_v2_file_stays_v2_and_keeps_unknown_fields(self):
        self.seed()
        raw = json.loads(self.rd())
        raw["workstreams"][0]["custom"] = {"a": 1}
        self.write_raw(json.dumps(raw))
        self.run_cli("own", "w1", "x")
        raw = json.loads(self.rd())
        self.assertEqual((raw["version"], raw["workstreams"][0]["custom"]), (2, {"a": 1}))

    def test_concurrent_writes_lose_nothing(self):
        self.ws("add", "c", "--title", "c")
        n = 12
        errs = []
        jobs = []
        for i in range(n):
            jobs.append(("task", "add", "t%d" % i, "--ws", "c", "--title", "t%d" % i))
            jobs.append(("ws", "add", "w%d" % i, "--title", "w%d" % i))

        def run(job):
            p = self.run_cli(*job, extra={"CPZED_DELIVERABLES_TEST_HOLD_MS": "120"}, check=False)
            if p.returncode:
                errs.append(p.stderr)

        ts = [threading.Thread(target=run, args=(j,)) for j in jobs]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(errs, [])
        d = self.doc()
        self.assertEqual(sorted(w["id"] for w in d["workstreams"]), sorted(["c"] + ["w%d" % i for i in range(n)]))
        c = next(w for w in d["workstreams"] if w["id"] == "c")
        self.assertEqual(sorted(t["id"] for t in c["tasks"]), sorted("t%d" % i for i in range(n)))
        jobs = [("own", "t%d" % i, "sess") for i in range(n)] + [("key", "t%d" % i, "old T%d" % i) for i in range(n)]
        ts = [threading.Thread(target=run, args=(j,)) for j in jobs]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(errs, [])
        c = next(w for w in self.doc()["workstreams"] if w["id"] == "c")
        for t in c["tasks"]:
            self.assertEqual(t["owners"], ["sess"], t)
            self.assertEqual(t["keys"], ["old T" + t["id"][1:]], t)


class Tree(Base):
    def tree(self, *args, extra=None):
        p = self.run_cli("tree", "--json", *args, extra=extra)
        out = json.loads(p.stdout)
        validate(out, TREE_SCHEMA)
        return out

    def ws(self, *a):
        return self.run_cli("ws", *a)

    def task(self, i, ws, *a):
        return self.run_cli("task", "add", i, "--ws", ws, "--title", i, *a)

    def item(self, i, task, *a):
        return self.run_cli("item", "add", i, "--task", task, "--title", i, *a)

    def set_gh(self, prs, lists=None, branches=None):
        self.set_data({"prs": {"jclyons/zed#%d" % n: node for n, node in prs.items()},
                       "branches": branches or {},
                       "lists": {"jclyons/zed": lists if lists is not None else
                                 [{"number": n, "title": node["title"], "headRefName": node["headRefName"],
                                   "state": node["state"]} for n, node in prs.items()]}})

    def set_ledger(self, *entries):
        with open(self.ledger, "w") as f:
            json.dump({"prs": list(entries)}, f)

    def pr_list_calls(self):
        return [c for c in self.gh_calls() if c.startswith("pr list")]

    def find(self, out, i):
        def rec(nodes):
            for n in nodes:
                if n["id"] == i:
                    return n
                r = rec(n["children"])
                if r:
                    return r
        r = rec(out["workstreams"])
        if not r:
            raise AssertionError("node %s not in tree" % i)
        return r

    def refs(self, node):
        return [p["ref"] for p in node["deliverables"]]

    def seed_w1(self):
        self.ws("add", "winddown", "--title", "Wind-down", "--state", "building")
        self.task("w1", "winddown", "--key", "CPZED-W1", "--key", "CPZED-WINDDOWN W1")

    # --- the D1c acceptance rows ---

    def test_a_unlinked_task_with_key_gets_the_pr_titled_with_it(self):
        self.seed_w1()
        self.set_gh({30: pr_node(30, "CPZED-W1: stop record"), 31: pr_node(31, "CPZED-W1b is not a key: x")})
        self.set_ledger({"pr": 30, "sha": "h" * 40, "ticket": "CPZED-WINDDOWN W1"},
                        {"pr": 31, "sha": "h" * 40, "ticket": "CPZED-WINDDOWN W1"})
        with open(self.data) as f:
            d = json.load(f)
        d["prs"]["jclyons/zed#32"] = pr_node(32, "CPZED-W1: follow-up")
        d["lists"]["jclyons/zed"].append({"number": 32, "title": "CPZED-W1: follow-up", "headRefName": "b32", "state": "OPEN"})
        self.set_data(d)
        out = self.tree("--all")
        t = self.find(out, "w1")
        self.assertIsNone(t["link"])
        self.assertEqual([(p["ref"], p["node"], p["source"], p["ticket_source"]) for p in t["deliverables"]],
                         [("jclyons/zed#30", "w1", "ledger", "ledger"), ("jclyons/zed#31", "w1", "ledger", "ledger"),
                          ("jclyons/zed#32", "w1", "title", "title")])
        self.assertEqual(out["unfiled"], [])
        self.assertEqual(self.find(out, "winddown")["deliverables"], [])

    def test_b_item_explicit_deliverable_beats_ledger_key(self):
        self.ws("add", "q", "--title", "q")
        self.task("cpzed-22", "q", "--key", "CPZED-22")
        self.item("22b", "cpzed-22", "--deliverable", "jclyons/zed#8")
        self.item("22c", "cpzed-22", "--deliverable", "jclyons/zed#9", "--state", "done")
        self.set_gh({6: pr_node(6, "CPZED-22: a", state="MERGED"), 8: pr_node(8, "CPZED-22b: b", state="MERGED"),
                     9: pr_node(9, "CPZED-22c: c", state="MERGED")})
        self.set_ledger(*[{"pr": n, "sha": "h" * 40, "ticket": "CPZED-22"} for n in (6, 8, 9)])
        out = self.tree("--all")
        t = self.find(out, "cpzed-22")
        self.assertEqual(self.refs(t), ["jclyons/zed#6"])
        self.assertEqual(self.refs(self.find(out, "22b")), ["jclyons/zed#8"])
        d = self.find(out, "22b")["deliverables"][0]
        self.assertEqual((d["source"], d["node"], d["ticket"], d["ticket_source"]), ("explicit", "22b", "CPZED-22", "ledger"))
        self.assertEqual(self.find(out, "22c")["deliverables"][0]["source"], "explicit")
        self.assertEqual(out["unfiled"], [])
        self.assertEqual(t["progress"], {"done": 3, "total": 3})  # own PR + two done items (install not tracked)

    def test_c_linked_ticket_without_prs_counts_from_own_state_link_never_counts(self):
        self.ws("add", "w", "--title", "w", "--state", "building")
        self.task("a", "w", "--link", "ticket:GLD-1", "--state", "done")
        self.task("b", "w", "--link", "ticket:GLD-2")
        self.task("c", "w", "--state", "done")  # no link, no PR
        self.run_cli("link", "w", "epic", "GLD-9")
        self.set_gh({})
        out = self.tree("--all")
        self.assertEqual(self.find(out, "a")["progress"], {"done": 1, "total": 1})
        self.assertEqual(self.find(out, "b")["progress"], {"done": 0, "total": 1})
        self.assertEqual(self.find(out, "c")["progress"], {"done": 1, "total": 1})
        self.assertEqual(self.find(out, "w")["progress"], {"done": 2, "total": 3})
        la = self.find(out, "a")["link"]  # D3 adds a read-only status next to kind/ref
        self.assertEqual({k: la[k] for k in ("kind", "ref")}, {"kind": "ticket", "ref": "GLD-1"})
        # adding or removing a link never changes any progress number
        snap = json.dumps([(n["id"], n["progress"]) for n in (self.find(out, x) for x in "abcw")])
        for args in (("link", "b", "ticket", "GLD-7"), ("link", "a", "--rm"), ("link", "w", "--rm")):
            self.run_cli(*args)
            o2 = self.tree("--all")
            self.assertEqual(json.dumps([(n["id"], n["progress"]) for n in (self.find(o2, x) for x in "abcw")]), snap)

    def test_d_pr_found_by_linked_ticket_key_and_added_explicitly_appears_once(self):
        self.ws("add", "w", "--title", "w")
        self.task("a", "w", "--link", "ticket:CPZED-50")
        self.set_gh({50: pr_node(50, "CPZED-50: via the linked ticket"), 51: pr_node(51, "CPZED-50: another")})
        out = self.tree("--all")
        a = self.find(out, "a")
        self.assertEqual([(p["ref"], p["source"]) for p in a["deliverables"]],
                         [("jclyons/zed#50", "title"), ("jclyons/zed#51", "title")])
        self.run_cli("deliverable", "add", "a", "50")  # the same PR, now explicit too
        out = self.tree("--all")
        a = self.find(out, "a")
        self.assertEqual([(p["ref"], p["source"]) for p in a["deliverables"]],
                         [("jclyons/zed#50", "explicit"), ("jclyons/zed#51", "title")])
        self.assertEqual(sum(1 for w in out["workstreams"] for p in w["children"][0]["deliverables"] if p["ref"].endswith("#50")), 1)
        self.assertEqual(out["unfiled"], [])
        self.assertEqual(a["progress"]["total"], 2)  # counted once

    def test_e_key_naming_only_a_workstream_is_unfiled_with_a_reason(self):
        self.ws("add", "w", "--title", "w")
        self.run_cli("link", "w", "epic", "CPZED-EP")
        self.task("a", "w", "--key", "CPZED-A")
        self.set_gh({1: pr_node(1, "CPZED-EP: epic-level"), 2: pr_node(2, "CPZED-TYPO: oops"), 3: pr_node(3, "no key"),
                     4: pr_node(4, "CPZED-A: ok")})
        out = self.tree("--all")
        self.assertEqual([(p["ref"], p["ticket"], p.get("reason")) for p in out["unfiled"]],
                         [("jclyons/zed#1", "CPZED-EP", "matches workstream w only"),
                          ("jclyons/zed#2", "CPZED-TYPO", None), ("jclyons/zed#3", None, None)])
        self.assertEqual(self.refs(self.find(out, "a")), ["jclyons/zed#4"])

    def test_f_two_sessions_on_one_pr_one_row_both_owners(self):
        self.ws("add", "deliv", "--title", "Deliverables")
        self.task("d1", "deliv", "--key", "CPZED-D1")
        self.set_gh({34: pr_node(34, "CPZED-D1: collector")})
        self.run_cli("add", "pr", "34", "--session", "cpzed-d1")
        self.run_cli("add", "pr", "34", "--session", "cpzed-manager")
        for args in (("--all",), ("--session", "cpzed-d1", "--session", "cpzed-manager"),
                     ("--session", "cpzed-manager", "--session", "cpzed-d1", "--session", "cpzed-d1")):
            t = self.find(self.tree(*args), "d1")
            self.assertEqual(len(t["deliverables"]), 1, args)
            self.assertEqual(sorted(t["deliverables"][0]["owners"]), ["cpzed-d1", "cpzed-manager"], args)
            self.assertEqual(sorted(t["owners"]), ["cpzed-d1", "cpzed-manager"], args)
        out = self.tree("--session", "cpzed-manager", "--session", "cpzed-d1")
        self.assertEqual(self.find(out, "d1")["deliverables"][0]["owners"], ["cpzed-manager", "cpzed-d1"])

    def test_g_one_pr_list_per_repo_per_ten_minutes(self):
        self.ws("repos", "jclyons/zed", "jclyons/other")
        self.set_gh({50: pr_node(50, "CPZED-X: y")})
        self.tree("--all")
        self.assertEqual(len(self.pr_list_calls()), 2, self.gh_calls())
        self.tree("--all")
        self.tree("--all", "--refresh")
        self.assertEqual(len(self.pr_list_calls()), 2, self.gh_calls())
        self.tree("--all", extra={"CPZED_DELIVERABLES_LIST_TTL": "0"})
        self.assertEqual(len(self.pr_list_calls()), 4, self.gh_calls())

    def test_h_output_validates_against_tree_schema_v2(self):
        self.seed_w1()
        self.item("i1", "w1", "--link", "sub-task:GLD-3")
        self.set_gh({60: pr_node(60, "CPZED-W1: a", statuses=(("reviewer", "SUCCESS"),)), 61: pr_node(61, "zzz")})
        self.run_cli("add", "pr", "60", "--session", "s")
        out = self.tree("--all")
        self.tree("--session", "s")
        self.assertEqual((out["version"], out["kind"], out["project"], out["install_tracking"]), (2, "tree", "cpzed", False))
        for path in (("workstreams", 0, "progress"), ("workstreams", 0, "children", 0, "children", 0, "level"),
                     ("unfiled", 0, "owners"), ("unfiled", 0, "node")):
            bad = json.loads(json.dumps(out))
            node = bad
            for k in path[:-1]:
                node = node[k]
            del node[path[-1]]
            with self.assertRaises(AssertionError, msg=path):
                validate(bad, TREE_SCHEMA)
        bad = json.loads(json.dumps(out))
        bad["version"] = 1
        with self.assertRaises(AssertionError):
            validate(bad, TREE_SCHEMA)

    # --- install stopgap, rollups, scope, robustness ---

    def test_no_deployed_json_counts_merged_and_marks_install_unknown(self):
        self.seed_w1()
        self.set_gh({1: pr_node(1, "CPZED-W1: x", state="MERGED", merge_oid="c" * 40), 2: pr_node(2, "CPZED-W1: y")})
        out = self.tree("--all")
        self.assertFalse(out["install_tracking"])
        t = self.find(out, "w1")
        self.assertEqual(t["progress"], {"done": 1, "total": 2})
        self.assertEqual(t["deliverables"][0]["steps"][-1], {"label": "Installed ?", "state": "unknown"})
        self.assertEqual(t["deliverables"][1]["steps"][-1], {"label": "Installed ?", "state": "unknown"})
        self.set_gh({1: pr_node(1, "CPZED-W1: x", state="MERGED", merge_oid="c" * 40)})
        self.ws("add", "winddown", "--state", "done")
        self.run_cli("set", "w1", "--state", "done")
        out = self.tree("--all", extra={"CPZED_DELIVERABLES_TTL": "0", "CPZED_DELIVERABLES_LIST_TTL": "0"})
        self.assertEqual(self.find(out, "w1")["progress"], {"done": 1, "total": 1})
        self.assertFalse(self.find(out, "w1")["mismatch"])

    def test_installed_prs_roll_up_strictly_once_deployed_json_exists(self):
        shas = self.make_git()
        os.makedirs(os.path.join(self.home, ".claude", "deliverables"), exist_ok=True)
        with open(os.path.join(self.home, ".claude", "deliverables", "deployed.json"), "w") as f:
            json.dump({"commit": shas[2], "version": "1.0"}, f)
        self.ws("add", "deliv", "--title", "Deliverables", "--state", "done")
        self.task("d1", "deliv", "--key", "CPZED-D1", "--state", "done")
        self.task("d2", "deliv", "--key", "CPZED-D2", "--state", "building")
        self.set_gh({1: pr_node(1, "CPZED-D1: x", state="MERGED", merge_oid=shas[1]),
                     2: pr_node(2, "CPZED-D1: y"),
                     3: pr_node(3, "CPZED-D2: z", state="MERGED", merge_oid=shas[0]),
                     4: pr_node(4, "CPZED-D2: closed", state="CLOSED")})
        out = self.tree("--all")
        self.assertTrue(out["install_tracking"])
        d1, d2 = self.find(out, "d1"), self.find(out, "d2")
        self.assertEqual(d1["progress"], {"done": 1, "total": 2})
        self.assertEqual((d1["state"], d1["mismatch"]), ("done", True))
        self.assertIn("1/2", d1["mismatch_reason"])
        self.assertEqual(d2["progress"], {"done": 1, "total": 1})
        self.assertEqual(d2["state"], "building")
        self.assertTrue(d2["mismatch"])
        self.assertEqual([p.get("counted", True) for p in d2["deliverables"]], [True, False])
        ws = self.find(out, "deliv")
        self.assertEqual(ws["progress"], {"done": 1, "total": 2})
        self.assertEqual((ws["state"], ws["mismatch"]), ("done", True))

    # --- CPZED-D2c: attach ids / names / sessionIds all match owners (temp HOME, fake jobs dirs, fake gh) ---
    def job(self, i, name=None, sid=None, raw=None):
        d = os.path.join(self.home, ".claude", "jobs", i)
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "state.json"), "w") as f:
            f.write(raw if raw is not None else json.dumps({"name": name, "sessionId": sid}))

    def d2c_setup(self):
        self.ws("add", "deliv", "--title", "Deliverables")
        self.task("d2b", "deliv", "--owner", "cpzed-d2b")

    def d2c_ids(self, out):
        return [w["id"] for w in out["workstreams"]]

    def test_d2c_attach_id_matches_name_owner(self):
        self.d2c_setup()
        self.job("b18bc714", "cpzed-d2b", "b18bc714-1111-2222-3333-444444444444")
        out = self.tree("--session", "b18bc714")
        self.assertEqual(self.d2c_ids(out), ["deliv"])
        self.assertIsNotNone(self.find(out, "d2b"))
        self.assertIn("cpzed-d2b", out["scope"]["resolved"]["b18bc714"])

    def test_d2c_name_still_works(self):
        self.d2c_setup()
        self.assertIsNotNone(self.find(self.tree("--session", "cpzed-d2b"), "d2b"))

    def test_d2c_full_session_id_works(self):
        self.d2c_setup()
        sid = "b18bc714-1111-2222-3333-444444444444"
        self.job("b18bc714", "cpzed-d2b", sid)
        self.assertIsNotNone(self.find(self.tree("--session", sid), "d2b"))

    def test_d2c_missing_or_garbled_state_matches_raw_only(self):
        self.d2c_setup()
        self.job("deadbeef", raw="{not json")
        for i in ("deadbeef", "cafef00d"):
            out = self.tree("--session", i)
            self.assertEqual(self.d2c_ids(out), [])
            self.assertEqual(out["scope"]["resolved"][i], [i])
        self.job("raw12345", raw="[]")
        self.assertEqual(self.tree("--session", "raw12345")["scope"]["resolved"]["raw12345"], ["raw12345"])

    def test_d2c_two_ids_same_name_one_row_and_case_sensitive(self):
        self.d2c_setup()
        self.job("aaaaaaaa", "cpzed-d2b", "aaaaaaaa-0")
        self.job("bbbbbbbb", "cpzed-d2b", "bbbbbbbb-0")
        out = self.tree("--session", "aaaaaaaa", "--session", "bbbbbbbb")
        self.assertEqual(self.d2c_ids(out), ["deliv"])
        self.assertEqual(len(out["workstreams"][0]["children"]), 1)
        self.assertEqual(self.d2c_ids(self.tree("--session", "CPZED-D2B")), [])

    def test_session_scope_includes_owned_nodes_and_partial_ancestors(self):
        self.ws("add", "a", "--title", "A")
        self.ws("add", "b", "--title", "B")
        self.task("a1", "a", "--key", "CPZED-A1", "--owner", "one")
        self.task("a2", "a", "--key", "CPZED-A2")
        self.task("b1", "b", "--key", "CPZED-B1")
        self.item("b1x", "b1", "--key", "CPZED-B1X")
        self.item("b1y", "b1", "--key", "CPZED-B1Y")
        self.task("b2", "b", "--key", "CPZED-B2")
        self.set_gh({1: pr_node(1, "CPZED-A1: x"), 2: pr_node(2, "CPZED-B1X: y"), 3: pr_node(3, "CPZED-B2: z"),
                     4: pr_node(4, "CPZED-A1: other pr of an owned task"), 5: pr_node(5, "CPZED-B1Y: not mine")})
        self.run_cli("add", "pr", "2", "--session", "two")  # b1x reaches `two` through its manifest only
        out = self.tree("--session", "one", "--session", "two")
        self.assertEqual([(w["id"], w["partial"], [(t["id"], t["partial"], [i["id"] for i in t["children"]])
                                                    for t in w["children"]]) for w in out["workstreams"]],
                         [("a", True, [("a1", False, [])]), ("b", True, [("b1", True, ["b1x"])])])
        self.assertEqual(self.refs(self.find(out, "a1")), ["jclyons/zed#1", "jclyons/zed#4"])
        self.assertEqual(self.refs(self.find(out, "b1x")), ["jclyons/zed#2"])
        self.assertEqual(out["scope"], {"sessions": ["one", "two"], "resolved": {"one": ["one"], "two": ["two"]}, "all": False})
        graphql = [c for c in self.gh_calls() if c.startswith("api graphql")]
        self.assertEqual(len(graphql), 1)
        for n in (3, 5):
            self.assertNotIn("pr%d:" % n, graphql[0])  # out of scope: never fetched
        self.assertEqual([w["id"] for w in self.tree("--session", "one")["workstreams"]], ["a"])
        nobody = self.tree("--session", "nobody")
        self.assertEqual((nobody["workstreams"], nobody["unfiled"]), ([], []))
        # an owned task brings all its items
        self.run_cli("own", "b1", "three")
        full = self.find(self.tree("--session", "three"), "b1")
        self.assertEqual(([i["id"] for i in full["children"]], full["partial"]), (["b1x", "b1y"], False))

    def test_session_ids_resolve_and_manifest_only_prs_are_unfiled(self):
        self.ws("add", "deliv", "--title", "Deliverables")
        self.set_gh({70: pr_node(70, "keyless")}, lists=[])
        self.run_cli("add", "pr", "70", "--session", "named", "--session-id", "abcd1234")
        out = self.tree("--session", "abcd1234")
        self.assertEqual(out["scope"]["sessions"], ["named"])
        self.assertEqual([(p["ref"], p["owners"], p["auto"]) for p in out["unfiled"]],
                         [("jclyons/zed#70", ["named"], False)])
        self.assertEqual(out["unfiled"][0]["title"], "keyless")

    def test_manifest_pr_missing_from_discovery_still_reaches_its_task(self):
        self.ws("add", "deliv", "--title", "Deliverables")
        self.task("d1", "deliv", "--key", "CPZED-D1")
        self.set_gh({75: pr_node(75, "CPZED-D1: not in the 100 newest")}, lists=[])
        self.run_cli("add", "pr", "75", "--session", "builder")
        out = self.tree("--session", "builder")
        self.assertEqual(self.refs(self.find(out, "d1")), ["jclyons/zed#75"])
        self.assertEqual(out["unfiled"], [])

    def test_explicit_deliverable_missing_from_discovery_is_fetched(self):
        self.ws("add", "deliv", "--title", "Deliverables")
        self.task("d1", "deliv", "--deliverable", "jclyons/zed#76")
        self.set_gh({76: pr_node(76, "unrelated title")}, lists=[])
        out = self.tree("--all")
        self.assertEqual(self.refs(self.find(out, "d1")), ["jclyons/zed#76"])
        self.assertEqual(self.find(out, "d1")["deliverables"][0]["title"], "unrelated title")

    def test_branch_items_attach_through_the_discovery_list(self):
        self.ws("add", "deliv", "--title", "Deliverables")
        self.task("d1", "deliv", "--key", "CPZED-D1")
        self.set_gh({80: pr_node(80, "CPZED-D1: from a branch")})
        self.run_cli("add", "branch", "b80", "--session", "builder")
        out = self.tree("--session", "builder")
        self.assertEqual(self.find(out, "d1")["deliverables"][0]["owners"], ["builder"])

    def test_discovery_failure_keeps_cached_list_and_flags_stale(self):
        self.seed_w1()
        self.set_gh({90: pr_node(90, "CPZED-W1: a")})
        self.tree("--all", extra={"CPZED_DELIVERABLES_LIST_TTL": "0"})
        out = self.tree("--all", extra={"CPZED_DELIVERABLES_LIST_TTL": "0", "FAKE_GH_MODE": "listfail"})
        self.assertTrue(out["stale"])
        self.assertIn("gh pr list failed", out["errors"]["jclyons/zed"])
        self.assertEqual(self.refs(self.find(out, "w1")), ["jclyons/zed#90"])
        fresh = self.tree("--all")
        self.assertFalse(fresh["stale"])
        self.assertNotIn("errors", fresh)

    def test_discovery_hang_returns_within_budget(self):
        self.seed_w1()
        self.set_gh({91: pr_node(91, "CPZED-W1: a")})
        t0 = time.monotonic()
        out = self.tree("--all", extra={"FAKE_GH_MODE": "hang", "CPZED_DELIVERABLES_BUDGET": "2"})
        self.assertLess(time.monotonic() - t0, 6)
        self.assertTrue(out["stale"])

    def test_tree_needs_a_scope_and_writes_nothing(self):
        p = self.run_cli("tree", "--json", check=False)
        self.assertNotEqual(p.returncode, 0)
        self.set_gh({})
        self.tree("--all")
        self.assertFalse(os.path.exists(os.path.join(self.home, ".claude", "deliverables", "workstreams", "cpzed.json")))



class DocsAndJira(Tree):
    """D3: doc deliverables (checkbox/decision counts) and read-only Jira link status. Fake acli/gh on PATH,
    temp HOME; JIRA-PENDING.md is a temp file (CPZED_JIRA_PENDING), never the real one."""

    def setUp(self):
        super().setUp()
        os.symlink(os.path.join(HERE, "fake-acli"), os.path.join(self.fakebin, "acli"))
        self.acli_log = os.path.join(self.tmp, "acli.log")
        self.acli_data = os.path.join(self.tmp, "acli-data.json")
        self.pending = os.path.join(self.tmp, "JIRA-PENDING.md")
        open(self.acli_log, "w").close()
        with open(self.pending, "w") as f:
            f.write("# pending\n1. COMMENT on CPZED-78: later (context only)\n2. create CPZED-77 (placeholder) for x\n"
                    "3. NEW Task under CPZED-1: y\n")
        self.set_acli({})
        self.env.update({"FAKE_ACLI_LOG": self.acli_log, "FAKE_ACLI_DATA": self.acli_data,
                         "CPZED_JIRA_PENDING": self.pending})
        self.set_gh({})

    def set_acli(self, d):
        with open(self.acli_data, "w") as f:
            json.dump(d, f)

    def acli_calls(self):
        return [l for l in open(self.acli_log).read().splitlines() if l]

    def write_doc(self, name, text):
        p = os.path.join(self.tmp, name)
        with open(p, "w") as f:
            f.write(text)
        return p

    def seed_task(self, *a):
        self.ws("add", "w", "--title", "w")
        self.task("t", "w", *a)

    def test_doc_3_of_5_checkboxes(self):
        p = self.write_doc("d.md", "# d\n- [x] a\n- [X] b\n* [x] c\n- [ ] d\n- [ ] e\n```\n- [x] fenced\n```\nnot - [x] a box\n")
        self.seed_task("--deliverable", "doc:" + p)
        t = self.find(self.tree("--all"), "t")
        self.assertEqual(t["progress"], {"done": 0, "total": 1})  # one deliverable, not complete
        d = t["deliverables"][0]
        self.assertEqual((d["kind"], d["ref"], d["state"], d["node"]), ("doc", p, "active", "t"))
        self.assertEqual(d["checkboxes"], {"done": 3, "total": 5})

    def test_doc_missing_is_blocked(self):
        self.seed_task("--deliverable", "doc:" + os.path.join(self.tmp, "nope.md"))
        t = self.find(self.tree("--all"), "t")
        d = t["deliverables"][0]
        self.assertEqual((d["state"], d["error"]), ("blocked", "file missing"))
        self.assertEqual(t["progress"], {"done": 0, "total": 1})

    def test_node_doc_field_and_decision_state(self):
        p = self.write_doc("d.md", "- [x] a\n- [x] b\n- Q1 needs the user’s decision: x\n* Q2 Needs the user's decision\n- plain\n")
        self.seed_task("--doc", p)
        d = self.find(self.tree("--all"), "t")["deliverables"][0]
        self.assertEqual((d["source"], d["decisions"], d["state"]), ("node", {"count": 2, "state": "pending"}, "active"))
        self.run_cli("set", "doc", p, "--decision", "answered")
        t = self.find(self.tree("--all"), "t")
        self.assertEqual(t["deliverables"][0]["decisions"]["state"], "answered")
        self.assertEqual((t["deliverables"][0]["state"], t["progress"]), ("done", {"done": 1, "total": 1}))
        self.run_cli("set", "doc", p, "--decision", "pending")
        self.assertEqual(self.find(self.tree("--all"), "t")["deliverables"][0]["decisions"]["state"], "pending")

    def test_doc_with_all_boxes_checked_but_a_decision_pending_is_not_done(self):
        p = self.write_doc("d.md", "- [x] a\n- [x] b\n- Q1 needs the user's decision: x\n")
        self.seed_task("--deliverable", "doc:" + p)
        t = self.find(self.tree("--all"), "t")
        d = t["deliverables"][0]
        self.assertEqual((d["checkboxes"], d["state"]), ({"done": 2, "total": 2}, "active"))
        self.assertEqual(t["progress"], {"done": 0, "total": 1})  # the node does not count the doc as done
        self.run_cli("set", "doc", p, "--decision", "answered")
        t = self.find(self.tree("--all"), "t")
        self.assertEqual((t["deliverables"][0]["state"], t["progress"]), ("done", {"done": 1, "total": 1}))
        # answered decisions but an unchecked box: still not done
        q = self.write_doc("e.md", "- [x] a\n- [ ] b\n")
        self.run_cli("deliverable", "add", "t", "doc:" + q)
        t = self.find(self.tree("--all"), "t")
        self.assertEqual(t["progress"], {"done": 1, "total": 2})

    def test_set_doc_unknown_path_refused(self):
        self.seed_task()
        r = self.run_cli("set", "doc", os.path.join(self.tmp, "x.md"), "--decision", "pending", check=False)
        self.assertNotEqual(r.returncode, 0)

    def alive(self, pidfile):
        pids = [int(x) for x in open(pidfile).read().split()] if os.path.exists(pidfile) else []
        out = []
        for pid in pids:
            try:
                os.kill(pid, 0)
                out.append(pid)
            except OSError:
                pass
        return out

    def test_hanging_acli_is_unknown_inside_the_panels_10s_kill_and_leaves_no_orphan(self):
        self.seed_task("--link", "ticket:CPZED-5")
        pidfile = os.path.join(self.tmp, "acli.pids")
        env = dict(self.env, FAKE_ACLI_MODE="hang", FAKE_ACLI_PIDFILE=pidfile)
        t0 = time.monotonic()
        # the panel kills the collector at 10 s (runner.rs RUN_TIMEOUT): the whole tree must finish inside that
        p = subprocess.run([sys.executable, BIN, "tree", "--all", "--json"], env=env, capture_output=True,
                           text=True, timeout=10)
        self.assertLess(time.monotonic() - t0, 9)
        out = json.loads(p.stdout)
        validate(out, TREE_SCHEMA)
        self.assertEqual(self.find(out, "t")["link"], {"kind": "ticket", "ref": "CPZED-5", "status": "unknown",
                                                       "reason": "Jira unreachable"})
        self.assertEqual(self.alive(pidfile), [], "orphaned acli")
        t1 = time.monotonic()  # backoff: a down Jira does not cost seconds on every refresh
        self.tree("--all", extra={"FAKE_ACLI_MODE": "hang"})
        self.assertLess(time.monotonic() - t1, 5)
        self.assertEqual(len(self.acli_calls()), 1)

    def test_killed_collector_still_starts_the_backoff(self):
        self.seed_task("--link", "ticket:CPZED-5")
        pidfile = os.path.join(self.tmp, "acli.pids")
        self.addCleanup(lambda: [os.kill(x, 9) for x in self.alive(pidfile)])
        env = dict(self.env, FAKE_ACLI_MODE="hang", FAKE_ACLI_PIDFILE=pidfile, CPZED_DELIVERABLES_BUDGET="60",
                   CPZED_DELIVERABLES_JIRA_TIMEOUT="60")
        with self.assertRaises(subprocess.TimeoutExpired):  # the panel's kill, before acli gave up
            subprocess.run([sys.executable, BIN, "tree", "--all", "--json"], env=env, capture_output=True,
                           text=True, timeout=2)
        t1 = time.monotonic()
        out = self.tree("--all", extra={"FAKE_ACLI_MODE": "hang"})  # attempt marker was written before acli ran
        self.assertLess(time.monotonic() - t1, 4)
        self.assertEqual(self.find(out, "t")["link"]["reason"], "Jira unreachable")
        self.assertEqual(len(self.acli_calls()), 1)

    def test_acli_missing_or_unauthorised_is_unknown(self):
        self.seed_task("--link", "ticket:CPZED-5")
        os.unlink(os.path.join(self.fakebin, "acli"))
        self.assertEqual(self.find(self.tree("--all"), "t")["link"]["reason"], "Jira unreachable")
        os.symlink(os.path.join(HERE, "fake-acli"), os.path.join(self.fakebin, "acli"))
        out = self.tree("--all", "--refresh", extra={"FAKE_ACLI_MODE": "fail"})
        self.assertEqual(self.find(out, "t")["link"]["status"], "unknown")

    def test_jira_pending_key_is_todo_queued(self):
        self.seed_task("--link", "ticket:CPZED-77")
        out = self.tree("--all")  # Jira answers nothing about it: the pending file says it is still to be created
        self.assertEqual(self.find(out, "t")["link"], {"kind": "ticket", "ref": "CPZED-77", "status": "todo",
                                                       "reason": "queued"})
        out = self.tree("--all", "--refresh", extra={"FAKE_ACLI_MODE": "fail"})  # and when Jira is down
        self.assertEqual(self.find(out, "t")["link"]["reason"], "queued")

    def test_jira_status_wins_over_queued_and_context_mentions_are_not_queued(self):
        self.ws("add", "w", "--title", "w")
        self.task("a", "w", "--link", "ticket:CPZED-77")
        self.task("b", "w", "--link", "ticket:CPZED-78")  # only a comment target in the pending file
        self.task("c", "w", "--link", "ticket:CPZED-1")   # "NEW Task under CPZED-1": a parent, not created
        self.set_acli({"CPZED-77": ["In Progress", "indeterminate"]})
        out = self.tree("--all")
        self.assertEqual(self.find(out, "a")["link"]["status"], "In Progress")
        self.assertNotIn("reason", self.find(out, "a")["link"])
        self.assertEqual(self.find(out, "b")["link"]["status"], "not found")
        self.assertEqual(self.find(out, "c")["link"]["status"], "not found")

    def test_not_found_is_cached_under_the_ttl_and_never_counts(self):
        self.ws("add", "w", "--title", "w")
        self.task("a", "w", "--link", "ticket:CPZED-404")
        self.task("b", "w")
        out = self.tree("--all")
        self.assertEqual(self.find(out, "a")["link"], {"kind": "ticket", "ref": "CPZED-404", "status": "not found",
                                                       "reason": "not found in Jira"})
        self.assertEqual(self.find(out, "a")["progress"], self.find(out, "b")["progress"])
        self.tree("--all")
        self.assertEqual(len(self.acli_calls()), 1)  # cached: not asked again within the TTL
        self.tree("--all", extra={"CPZED_DELIVERABLES_JIRA_TTL": "0"})
        self.assertEqual(len(self.acli_calls()), 2)  # expires like any other result

    def test_link_status_never_changes_progress(self):
        self.ws("add", "w", "--title", "w")
        self.task("a", "w", "--state", "queued")
        self.task("b", "w", "--state", "queued", "--link", "ticket:CPZED-9")
        self.set_acli({"CPZED-9": ["Done", "done"]})
        out = self.tree("--all")
        a, b = self.find(out, "a"), self.find(out, "b")
        self.assertEqual(b["link"]["status"], "Done")
        self.assertEqual(a["progress"], b["progress"])
        self.assertEqual(b["progress"], {"done": 0, "total": 1})

    def test_one_batched_call_cached_ttl_and_done_frozen(self):
        self.ws("add", "w", "--title", "w")
        self.task("a", "w", "--link", "ticket:CPZED-1")
        self.task("b", "w", "--link", "ticket:CPZED-2")
        self.set_acli({"CPZED-1": ["In Progress", "indeterminate"], "CPZED-2": ["Done", "done"]})
        out = self.tree("--all")
        self.assertEqual(self.find(out, "a")["link"]["status"], "In Progress")
        self.assertEqual(self.find(out, "b")["link"]["status"], "Done")
        self.assertEqual(len(self.acli_calls()), 1)
        self.assertIn("CPZED-1,CPZED-2", self.acli_calls()[0])
        self.tree("--all")
        self.assertEqual(len(self.acli_calls()), 1)  # fresh: no new call
        self.tree("--all", extra={"CPZED_DELIVERABLES_JIRA_TTL": "0"})
        calls = self.acli_calls()
        self.assertEqual(len(calls), 2)
        self.assertNotIn("CPZED-2", calls[1].split("--fields")[0])  # Done is frozen, never re-asked
        self.assertIn("CPZED-1", calls[1])

    def test_jira_pending_match_is_on_whole_keys_only(self):
        # CPZED-7 / CPZED-77 are substrings of the longer keys named in the pending file.
        with open(self.pending, "w") as f:
            f.write("1. create CPZED-770 (placeholder)\n2. create XCPZED-78 later\n3. create CPZED-79-b (new)\n"
                    "4. create CPZED-80 (placeholder)\n")
        self.ws("add", "w", "--title", "w")
        for i, key in enumerate(["CPZED-7", "CPZED-77", "CPZED-78", "CPZED-79", "CPZED-80"]):
            self.task("t%d" % i, "w", "--link", "ticket:" + key)
        out = self.tree("--all")
        reasons = [self.find(out, "t%d" % i)["link"].get("reason") for i in range(5)]
        self.assertEqual(reasons, ["not found in Jira"] * 4 + ["queued"])

    def test_four_or_more_keys_go_in_one_batched_call(self):
        self.ws("add", "w", "--title", "w")
        keys = ["CPZED-%d" % n for n in (9, 3, 12, 5, 1)]
        for i, key in enumerate(keys):
            self.task("t%d" % i, "w", "--link", "ticket:" + key)
        self.set_acli({k: ["In Progress", "indeterminate"] for k in keys})
        out = self.tree("--all")
        calls = self.acli_calls()
        self.assertEqual(len(calls), 1)
        self.assertIn("key in (%s)" % ",".join(sorted(keys)), calls[0])
        self.assertIn("--limit 5", calls[0])
        self.assertEqual([self.find(out, "t%d" % i)["link"]["status"] for i in range(5)], ["In Progress"] * 5)

    def test_failure_after_success_keeps_last_status_stale(self):
        self.seed_task("--link", "ticket:CPZED-1")
        self.set_acli({"CPZED-1": ["In Progress", "indeterminate"]})
        self.tree("--all")
        out = self.tree("--all", "--refresh", extra={"FAKE_ACLI_MODE": "fail"})
        self.assertEqual(self.find(out, "t")["link"]["status"], "In Progress")
        self.assertTrue(self.find(out, "t")["link"]["stale"])

    def test_workstream_epic_link_gets_status_too(self):
        self.ws("add", "w", "--title", "w")
        self.run_cli("link", "w", "epic", "CPZED-1")
        self.set_acli({"CPZED-1": ["To Do", "new"]})
        self.assertEqual(self.find(self.tree("--all"), "w")["link"]["status"], "To Do")


if __name__ == "__main__":
    unittest.main()
