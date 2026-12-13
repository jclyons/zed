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
TREE_SCHEMA = json.load(open(os.path.join(HERE, "tree.schema.v1.json")))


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

    def tk(self, *args, **kw):
        return self.run_cli("ticket", *args, **kw)

    def doc(self):
        return json.loads(self.ws("list").stdout)

    def seed(self):
        self.ws("add", "CPZED-WINDDOWN", "--title", "Wind-down", "--group", "B Agent/thread API", "--state", "building")
        self.tk("add", "CPZED-W1", "--ws", "CPZED-WINDDOWN", "--title", "Stop record",
                "--alias", "CPZED-WINDDOWN W1", "--session", "cpzed-w1")

    def test_ws_and_ticket_commands_build_the_file(self):
        self.seed()
        self.tk("own", "CPZED-W1", "cpzed-manager")
        self.tk("own", "CPZED-W1", "cpzed-w1")  # idempotent
        self.tk("alias", "CPZED-W1", "W1 old")
        self.tk("set", "CPZED-W1", "--state", "done")
        d = self.doc()
        w = d["workstreams"][0]
        self.assertEqual((w["key"], w["group"], w["state"]), ("CPZED-WINDDOWN", "B Agent/thread API", "building"))
        t = w["tickets"][0]
        self.assertEqual((t["state"], t["sessions"], t["aliases"]),
                         ("done", ["cpzed-w1", "cpzed-manager"], ["CPZED-WINDDOWN W1", "W1 old"]))
        self.assertEqual(d["version"], 1)
        self.assertTrue(os.path.isfile(os.path.join(self.home, ".claude", "deliverables", "workstreams", "cpzed.json")))
        self.tk("own", "CPZED-W1", "cpzed-manager", "--rm")
        self.tk("alias", "CPZED-W1", "W1 old", "--rm")
        t = self.doc()["workstreams"][0]["tickets"][0]
        self.assertEqual((t["sessions"], t["aliases"]), (["cpzed-w1"], ["CPZED-WINDDOWN W1"]))

    def test_add_is_an_upsert_and_never_duplicates(self):
        self.seed()
        self.ws("add", "CPZED-WINDDOWN", "--state", "done")
        self.tk("add", "CPZED-W1", "--ws", "CPZED-WINDDOWN", "--state", "review")
        d = self.doc()
        self.assertEqual(len(d["workstreams"]), 1)
        self.assertEqual(len(d["workstreams"][0]["tickets"]), 1)
        self.assertEqual((d["workstreams"][0]["state"], d["workstreams"][0]["tickets"][0]["state"]), ("done", "review"))
        self.assertEqual(d["workstreams"][0]["title"], "Wind-down")

    def test_rejects_bad_input_and_writes_nothing(self):
        self.seed()
        before = json.dumps(self.doc(), sort_keys=True)
        self.ws("add", "CPZED-OTHER", "--title", "o")
        bad = [
            ("ws", "add", "lowercase", "--title", "x"),
            ("ws", "add", "CPZED-Z", "--title", "x", "--state", "wip"),
            ("ws", "add", "CPZED-NEW"),  # new workstream needs a title
            ("ticket", "add", "CPZED-T9", "--ws", "NOPE-1", "--title", "x"),
            ("ticket", "add", "CPZED-T9", "--ws", "CPZED-OTHER", "--title", "x", "--alias", "CPZED-WINDDOWN W1"),
            ("ticket", "add", "CPZED-W1", "--ws", "CPZED-OTHER", "--title", "x"),  # lives in another workstream
            ("ticket", "alias", "CPZED-NOPE", "x"),
            ("ticket", "set", "CPZED-NOPE", "--state", "done"),
            ("ticket", "set", "CPZED-W1", "--state", "wip"),
            ("ticket", "own", "CPZED-W1", "bad name"),
        ]
        rcs = [self.run_cli(*a, check=False).returncode for a in bad]
        self.assertTrue(all(r != 0 for r in rcs), rcs)
        after = self.doc()
        # exactly one new workstream, the original untouched
        self.assertEqual([w["key"] for w in after["workstreams"]], ["CPZED-WINDDOWN", "CPZED-OTHER"])
        self.assertEqual(after["workstreams"][0], json.loads(before)["workstreams"][0])

    def test_alias_cannot_steal_another_tickets_key(self):
        self.seed()
        self.tk("add", "CPZED-W2", "--ws", "CPZED-WINDDOWN", "--title", "w2")
        p = self.tk("alias", "CPZED-W2", "cpzed-w1", check=False)  # case-insensitive clash with W1's key
        self.assertNotEqual(p.returncode, 0)
        self.assertEqual(self.doc()["workstreams"][0]["tickets"][1]["aliases"], [])

    def test_ws_rm_needs_force_when_it_has_tickets(self):
        self.seed()
        self.assertNotEqual(self.ws("rm", "CPZED-WINDDOWN", check=False).returncode, 0)
        self.assertEqual(len(self.doc()["workstreams"]), 1)
        self.ws("rm", "CPZED-WINDDOWN", "--force")
        self.assertEqual(self.doc()["workstreams"], [])

    def test_ticket_set_moves_between_workstreams(self):
        self.seed()
        self.ws("add", "CPZED-OTHER", "--title", "o")
        self.tk("set", "CPZED-W1", "--ws", "CPZED-OTHER")
        d = self.doc()
        self.assertEqual([len(w["tickets"]) for w in d["workstreams"]], [0, 1])

    def test_projects_are_separate_files(self):
        self.ws("add", "CPZED-A", "--title", "a", "--project", "other")
        self.assertEqual(self.doc()["workstreams"], [])
        self.assertEqual(json.loads(self.ws("list", "--project", "other").stdout)["workstreams"][0]["key"], "CPZED-A")

    def test_concurrent_ws_and_ticket_writes_lose_nothing(self):
        self.ws("add", "CPZED-C", "--title", "c")
        n = 12
        errs = []
        jobs = []
        for i in range(n):
            jobs.append(("ticket", "add", "CPZED-T%d" % i, "--ws", "CPZED-C", "--title", "t%d" % i))
            jobs.append(("ws", "add", "CPZED-W%d" % i, "--title", "w%d" % i))

        def run(job):
            p = self.run_cli(*job, extra={"CPZED_DELIVERABLES_TEST_HOLD_MS": "120"}, check=False)
            if p.returncode:
                errs.append(p.stderr)

        ts = [threading.Thread(target=run, args=(j,)) for j in jobs]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(errs, [])
        d = self.doc()
        self.assertEqual(sorted(w["key"] for w in d["workstreams"]),
                         sorted(["CPZED-C"] + ["CPZED-W%d" % i for i in range(n)]))
        c = next(w for w in d["workstreams"] if w["key"] == "CPZED-C")
        self.assertEqual(sorted(t["key"] for t in c["tickets"]), sorted("CPZED-T%d" % i for i in range(n)))
        # follow-up owner/alias writes on the same tickets, also concurrent
        jobs = [("ticket", "own", "CPZED-T%d" % i, "sess") for i in range(n)] + \
               [("ticket", "alias", "CPZED-T%d" % i, "old T%d" % i) for i in range(n)]
        ts = [threading.Thread(target=run, args=(j,)) for j in jobs]
        [t.start() for t in ts]
        [t.join() for t in ts]
        self.assertEqual(errs, [])
        c = next(w for w in self.doc()["workstreams"] if w["key"] == "CPZED-C")
        for t in c["tickets"]:
            self.assertEqual(t["sessions"], ["sess"], t)
            self.assertEqual(t["aliases"], ["old " + t["key"][len("CPZED-"):]], t)


class Tree(Base):
    def tree(self, *args, extra=None):
        p = self.run_cli("tree", "--json", *args, extra=extra)
        out = json.loads(p.stdout)
        validate(out, TREE_SCHEMA)
        return out

    def ws(self, *a):
        return self.run_cli("ws", *a)

    def tk(self, *a):
        return self.run_cli("ticket", *a)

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

    def find(self, out, tkey):
        for w in out["workstreams"]:
            for t in w["tickets"]:
                if t["key"] == tkey:
                    return t
        raise AssertionError("ticket %s not in tree" % tkey)

    def seed_w1(self):
        self.ws("add", "CPZED-WINDDOWN", "--title", "Wind-down", "--state", "building")
        self.tk("add", "CPZED-W1", "--ws", "CPZED-WINDDOWN", "--title", "Stop record", "--alias", "CPZED-WINDDOWN W1")

    # --- the D1b acceptance row ---

    def test_a_alias_lands_ledger_and_title_on_one_ticket(self):
        self.seed_w1()
        self.set_gh({30: pr_node(30, "CPZED-W1: stop record"), 31: pr_node(31, "CPZED-W1b is not a key: x")})
        self.set_ledger({"pr": 30, "sha": "h" * 40, "ticket": "CPZED-WINDDOWN W1"},
                        {"pr": 31, "sha": "h" * 40, "ticket": "CPZED-WINDDOWN W1"})
        # a third PR reaches the ticket by title only
        with open(self.data) as f:
            d = json.load(f)
        d["prs"]["jclyons/zed#32"] = pr_node(32, "CPZED-W1: follow-up")
        d["lists"]["jclyons/zed"].append({"number": 32, "title": "CPZED-W1: follow-up", "headRefName": "b32", "state": "OPEN"})
        self.set_data(d)
        out = self.tree("--all")
        t = self.find(out, "CPZED-W1")
        self.assertEqual([(p["ref"], p["ticket"], p["ticket_source"]) for p in t["prs"]],
                         [("jclyons/zed#30", "CPZED-W1", "ledger"), ("jclyons/zed#31", "CPZED-W1", "ledger"),
                          ("jclyons/zed#32", "CPZED-W1", "title")])
        self.assertEqual(out["unfiled"], [])
        self.assertEqual(len(out["workstreams"]), 1)
        self.assertEqual(len(out["workstreams"][0]["tickets"]), 1)

    def test_b_two_sessions_on_one_pr_one_row_both_owners(self):
        self.ws("add", "CPZED-DELIV", "--title", "Deliverables")
        self.tk("add", "CPZED-D1", "--ws", "CPZED-DELIV", "--title", "collector")
        self.set_gh({34: pr_node(34, "CPZED-D1: collector")})
        self.run_cli("add", "pr", "34", "--session", "cpzed-d1")
        self.run_cli("add", "pr", "34", "--session", "cpzed-manager")
        for args in (("--all",), ("--session", "cpzed-d1", "--session", "cpzed-manager"),
                     ("--session", "cpzed-manager", "--session", "cpzed-d1", "--session", "cpzed-d1")):
            out = self.tree(*args)
            t = self.find(out, "CPZED-D1")
            self.assertEqual(len(t["prs"]), 1, args)
            self.assertEqual(sorted(t["prs"][0]["owners"]), ["cpzed-d1", "cpzed-manager"], args)
            self.assertEqual(sorted(t["owners"]), ["cpzed-d1", "cpzed-manager"], args)
        # owners follow the --session order, then alphabetical
        out = self.tree("--session", "cpzed-manager", "--session", "cpzed-d1")
        self.assertEqual(self.find(out, "CPZED-D1")["prs"][0]["owners"], ["cpzed-manager", "cpzed-d1"])

    def test_c_prless_done_ticket_counts_one_of_one(self):
        self.ws("add", "CPZED-WINDDOWN", "--title", "Wind-down", "--state", "building")
        self.tk("add", "CPZED-W5", "--ws", "CPZED-WINDDOWN", "--title", "adoption", "--state", "done")
        self.tk("add", "CPZED-W6", "--ws", "CPZED-WINDDOWN", "--title", "later", "--state", "queued")
        self.set_gh({})
        out = self.tree("--all")
        self.assertEqual(self.find(out, "CPZED-W5")["progress"], {"done": 1, "total": 1})
        self.assertEqual(self.find(out, "CPZED-W6")["progress"], {"done": 0, "total": 1})
        self.assertEqual(out["workstreams"][0]["progress"], {"done": 1, "total": 2})

    def test_d_unknown_key_and_keyless_prs_are_unfiled(self):
        self.ws("add", "CPZED-DELIV", "--title", "Deliverables")
        self.tk("add", "CPZED-D1", "--ws", "CPZED-DELIV", "--title", "collector")
        self.set_gh({40: pr_node(40, "CPZED-TYPO: oops"), 41: pr_node(41, "no key at all"),
                     42: pr_node(42, "CPZED-D1: ok")})
        out = self.tree("--all")
        self.assertEqual([(p["ref"], p["ticket"]) for p in out["unfiled"]],
                         [("jclyons/zed#40", "CPZED-TYPO"), ("jclyons/zed#41", None)])
        self.assertEqual([p["ref"] for p in self.find(out, "CPZED-D1")["prs"]], ["jclyons/zed#42"])

    def test_e_one_pr_list_per_repo_per_ten_minutes(self):
        self.ws("repos", "jclyons/zed", "jclyons/other")
        self.set_gh({50: pr_node(50, "CPZED-X: y")})
        self.tree("--all")
        self.assertEqual(len(self.pr_list_calls()), 2, self.gh_calls())  # one per repo
        self.tree("--all")
        self.tree("--all", "--refresh")  # --refresh refreshes PR progress, not the discovery list
        self.assertEqual(len(self.pr_list_calls()), 2, self.gh_calls())
        self.tree("--all", extra={"CPZED_DELIVERABLES_LIST_TTL": "0"})  # list older than the TTL: asked again
        self.assertEqual(len(self.pr_list_calls()), 4, self.gh_calls())

    def test_f_output_validates_against_tree_schema(self):
        self.seed_w1()
        self.set_gh({60: pr_node(60, "CPZED-W1: a", statuses=(("reviewer", "SUCCESS"),)), 61: pr_node(61, "zzz")})
        self.run_cli("add", "pr", "60", "--session", "s")
        out = self.tree("--all")
        self.tree("--session", "s")
        bad = json.loads(json.dumps(out))
        del bad["workstreams"][0]["tickets"][0]["progress"]
        with self.assertRaises(AssertionError):
            validate(bad, TREE_SCHEMA)
        bad = json.loads(json.dumps(out))
        del bad["unfiled"][0]["owners"]
        with self.assertRaises(AssertionError):
            validate(bad, TREE_SCHEMA)
        self.assertEqual((out["version"], out["kind"], out["project"]), (1, "tree", "cpzed"))

    # --- rollups, scope, robustness ---

    def test_installed_prs_roll_up_and_manager_state_is_never_overwritten(self):
        shas = self.make_git()
        os.makedirs(os.path.join(self.home, ".claude", "deliverables"), exist_ok=True)
        with open(os.path.join(self.home, ".claude", "deliverables", "deployed.json"), "w") as f:
            json.dump({"commit": shas[2], "version": "1.0"}, f)
        self.ws("add", "CPZED-DELIV", "--title", "Deliverables", "--state", "done")
        self.tk("add", "CPZED-D1", "--ws", "CPZED-DELIV", "--title", "a", "--state", "done")
        self.tk("add", "CPZED-D2", "--ws", "CPZED-DELIV", "--title", "b", "--state", "building")
        self.set_gh({1: pr_node(1, "CPZED-D1: x", state="MERGED", merge_oid=shas[1]),
                     2: pr_node(2, "CPZED-D1: y"),
                     3: pr_node(3, "CPZED-D2: z", state="MERGED", merge_oid=shas[0]),
                     4: pr_node(4, "CPZED-D2: closed", state="CLOSED")})
        out = self.tree("--all")
        d1, d2 = self.find(out, "CPZED-D1"), self.find(out, "CPZED-D2")
        self.assertEqual(d1["progress"], {"done": 1, "total": 2})
        self.assertEqual((d1["state"], d1["mismatch"]), ("done", True))  # flagged, not rewritten
        self.assertIn("1/2", d1["mismatch_reason"])
        # a CLOSED, never-merged PR is shown but not counted
        self.assertEqual(d2["progress"], {"done": 1, "total": 1})
        self.assertEqual(d2["state"], "building")
        self.assertTrue(d2["mismatch"])  # fully delivered but the manager still says building
        self.assertEqual([p.get("counted", True) for p in d2["prs"]], [True, False])
        ws = out["workstreams"][0]
        self.assertEqual(ws["progress"], {"done": 1, "total": 2})
        self.assertEqual((ws["state"], ws["mismatch"]), ("done", True))

    def test_session_scope_is_the_union_of_owned_and_manifest_tickets(self):
        self.ws("add", "CPZED-A", "--title", "A")
        self.ws("add", "CPZED-B", "--title", "B")
        self.tk("add", "CPZED-A1", "--ws", "CPZED-A", "--title", "a1", "--session", "one")
        self.tk("add", "CPZED-A2", "--ws", "CPZED-A", "--title", "a2")
        self.tk("add", "CPZED-B1", "--ws", "CPZED-B", "--title", "b1")
        self.tk("add", "CPZED-B2", "--ws", "CPZED-B", "--title", "b2")
        self.set_gh({1: pr_node(1, "CPZED-A1: x"), 2: pr_node(2, "CPZED-B1: y"), 3: pr_node(3, "CPZED-B2: z"),
                     4: pr_node(4, "CPZED-A1: other pr of an owned ticket")})
        self.run_cli("add", "pr", "2", "--session", "two")  # B1 reaches `two` through its manifest only
        out = self.tree("--session", "one", "--session", "two")
        self.assertEqual([(w["key"], [t["key"] for t in w["tickets"]], w["partial"]) for w in out["workstreams"]],
                         [("CPZED-A", ["CPZED-A1"], True), ("CPZED-B", ["CPZED-B1"], True)])
        self.assertEqual([p["ref"] for p in self.find(out, "CPZED-A1")["prs"]], ["jclyons/zed#1", "jclyons/zed#4"])
        self.assertEqual(out["scope"], {"sessions": ["one", "two"], "all": False})
        graphql = [c for c in self.gh_calls() if c.startswith("api graphql")]
        self.assertEqual(len(graphql), 1)
        self.assertNotIn("pr3:", graphql[0])  # B2 is out of scope: never fetched
        self.assertEqual([w["key"] for w in self.tree("--session", "one")["workstreams"]], ["CPZED-A"])
        one_only = self.tree("--session", "nobody")
        self.assertEqual((one_only["workstreams"], one_only["unfiled"]), ([], []))

    def test_session_ids_resolve_and_manifest_only_prs_are_unfiled(self):
        self.ws("add", "CPZED-DELIV", "--title", "Deliverables")
        self.set_gh({70: pr_node(70, "keyless")}, lists=[])  # discovery lists nothing: title comes from the fetch
        self.run_cli("add", "pr", "70", "--session", "named", "--session-id", "abcd1234")
        out = self.tree("--session", "abcd1234")
        self.assertEqual(out["scope"]["sessions"], ["named"])
        self.assertEqual([(p["ref"], p["owners"], p["auto"]) for p in out["unfiled"]],
                         [("jclyons/zed#70", ["named"], False)])
        self.assertEqual(out["unfiled"][0]["title"], "keyless")

    def test_manifest_pr_missing_from_discovery_still_reaches_its_ticket(self):
        self.ws("add", "CPZED-DELIV", "--title", "Deliverables")
        self.tk("add", "CPZED-D1", "--ws", "CPZED-DELIV", "--title", "collector")
        self.set_gh({75: pr_node(75, "CPZED-D1: not in the 100 newest")}, lists=[])
        self.run_cli("add", "pr", "75", "--session", "builder")
        out = self.tree("--session", "builder")
        self.assertEqual([p["ref"] for p in self.find(out, "CPZED-D1")["prs"]], ["jclyons/zed#75"])
        self.assertEqual(out["unfiled"], [])

    def test_branch_items_attach_through_the_discovery_list(self):
        self.ws("add", "CPZED-DELIV", "--title", "Deliverables")
        self.tk("add", "CPZED-D1", "--ws", "CPZED-DELIV", "--title", "collector")
        self.set_gh({80: pr_node(80, "CPZED-D1: from a branch")})
        self.run_cli("add", "branch", "b80", "--session", "builder")
        out = self.tree("--session", "builder")
        self.assertEqual(self.find(out, "CPZED-D1")["prs"][0]["owners"], ["builder"])

    def test_discovery_failure_keeps_cached_list_and_flags_stale(self):
        self.seed_w1()
        self.set_gh({90: pr_node(90, "CPZED-W1: a")})
        self.tree("--all", extra={"CPZED_DELIVERABLES_LIST_TTL": "0"})  # warm the list cache
        out = self.tree("--all", extra={"CPZED_DELIVERABLES_LIST_TTL": "0", "FAKE_GH_MODE": "listfail"})
        self.assertTrue(out["stale"])
        self.assertIn("gh pr list failed", out["errors"]["jclyons/zed"])
        self.assertEqual([p["ref"] for p in self.find(out, "CPZED-W1")["prs"]], ["jclyons/zed#90"])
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


if __name__ == "__main__":
    unittest.main()
