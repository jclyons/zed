#!/usr/bin/env python3
"""Mutation check: each acceptance case must PASS on the real script and FAIL on its mutant, 3 of 3 runs.
Runs in a temp dir; mutants are copies of the script, the real script is never modified.
Usage: python3 run-mutants.py [repeats=3]"""
import os, subprocess, sys, tempfile, shutil

HERE = os.path.dirname(os.path.abspath(__file__))
SRC = os.path.join(HERE, "..", "cpzed-deliverables")
MUTANTS = [
    ("test_1_shared_pr_one_fetch", "cache never fresh (every session refetches)",
     "return (not force) and now - e.get(\"fetched_at\", 0) < t", "return False"),
    ("test_2_merged_released_never_refetched", "frozen() ignores released items",
     "return bool(is_released(rec))", "return False"),
    ("test_3_gh_timeout_returns_cache_stale_within_8s", "stale flag not set on fetch error",
     "stale = bool(errors)", "stale = False"),
    ("test_4_concurrent_adds_lose_nothing", "manifest flock removed",
     "fcntl.flock(fd, fcntl.LOCK_EX)", "pass"),
    ("test_6_merged_not_ancestor_of_deployed_is_refetched", "is_released ignores the merge-base result",
     "return d if r.returncode == 0 else None", "return d"),
    ("test_6_merged_not_ancestor_of_deployed_is_refetched", "frozen() freezes every merged item once deployed.json exists",
     "return bool(is_released(rec))", "return rec.get(\"state\") == \"MERGED\" and deployed() is not None"),
    ("test_7_merged_without_deployed_json_is_refetched", "frozen() freezes every merged item",
     "return bool(is_released(rec))", "return rec.get(\"state\") == \"MERGED\""),
    ("test_8_reserved_session_names_rejected", "reserved session names allowed",
     "or name in RESERVED_SESSIONS", ""),
    ("test_ticket_from_ledger_beats_title", "ledger ticket ignored",
     "if isinstance(t, str) and t.strip():", "if False:"),
    ("test_ticket_from_title_key", "title key not parsed",
     "if m:\n        out.append((m.group(1), \"title\"))", "if False:\n        out.append((m.group(1), \"title\"))"),
    ("test_ticket_key_allows_lowercase_suffix", "regex forbids lowercase after the dash",
     "[A-Z0-9]*-[A-Za-z0-9-]+):", "[A-Z0-9]*-[A-Z0-9-]+):"),
    ("test_load_refs_callable_without_session", "load_refs never writes the shared cache",
     "    if fetched_any or force:\n        with locked(cache_lock)", "    if False:\n        with locked(cache_lock)"),
    ("test_ticket_null_when_no_key", "unmatched title yields a bogus key",
     "return c[0] if c else (None, None)", "return c[0] if c else (\"UNKNOWN\", \"title\")"),
    ("test_5_output_validates_against_schema_v1", "required item field `error` dropped",
     "\"shared_with\": shared, \"error\": error}", "\"shared_with\": shared}"),
    # D1 refactor paths (PR #34 tester review) + non-string ledger ticket
    ("test_refresh_refetches_then_force_floor_holds", "force ignored (--refresh never refetches)",
     "return (not force) and now - e.get(\"fetched_at\", 0) < t", "return now - e.get(\"fetched_at\", 0) < t"),
    ("test_refresh_refetches_then_force_floor_holds", "force floor off (every --refresh refetches)",
     "if force and now - meta.get(\"last_forced\", 0) < FORCE_FLOOR_S:", "if False:"),
    ("test_branch_only_repo_is_fetched", "repos that only have branches are skipped",
     "for repo in sorted(set(want_pr) | set(want_br)):", "for repo in sorted(set(want_pr)):"),
    ("test_status_fetches_only_its_own_refs", "status loads every session's refs",
     "    mine_pr, mine_br = {}, {}\n    for i in manifest[\"items\"]:", "    mine_pr, mine_br = {}, {}\n    for i in [x for m in mans for x in m[\"items\"]]:"),
    ("test_blank_ledger_ticket_falls_through_to_title", "blank ledger ticket wins",
     "if isinstance(t, str) and t.strip():", "if isinstance(t, str):"),
    ("test_non_string_ledger_ticket_yields_null", "non-string ledger ticket emitted as is",
     "if isinstance(t, str) and t.strip():\n        out.append((t.strip(), \"ledger\"))", "if t:\n        out.append((t, \"ledger\"))"),
    # D1c (independent hierarchy v2)
    ("test_a_unlinked_task_with_key_gets_the_pr_titled_with_it", "keys never indexed",
     "kmap.setdefault(norm_key(x), (lv, n))", "pass"),
    ("test_a_unlinked_task_with_key_gets_the_pr_titled_with_it", "ledger key not tried",
     "for raw, src in c:\n            hit", "for raw, src in c[:0]:\n            hit"),
    ("test_b_item_explicit_deliverable_beats_ledger_key", "explicit deliverable ignored",
     "if k in explicit:\n            return", "if False:\n            return"),
    ("test_c_linked_ticket_without_prs_counts_from_own_state_link_never_counts", "PR-less done node counts 0/1",
     "done, total = (1 if n.get(\"state\") == \"done\" else 0), 1", "done, total = 0, 1"),
    ("test_d_pr_found_by_linked_ticket_key_and_added_explicitly_appears_once", "link ref not an implicit key",
     "    out = list(n[\"keys\"])\n    if n.get(\"link\"):\n        out.append(n[\"link\"][\"ref\"])", "    out = list(n[\"keys\"])"),
    ("test_e_key_naming_only_a_workstream_is_unfiled_with_a_reason", "workstream key files the PR",
     "if hit and hit[0] != \"workstream\":", "if hit:"),
    ("test_f_two_sessions_on_one_pr_one_row_both_owners", "owners truncated to one",
     "item[\"owners\"] = order(owners.get(k, ()))", "item[\"owners\"] = order(sorted(owners.get(k, ()))[:1])"),
    ("test_g_one_pr_list_per_repo_per_ten_minutes", "discovery list never cached",
     "if e and now - e.get(\"fetched_at\", 0) < list_ttl():", "if False:"),
    ("test_g_one_pr_list_per_repo_per_ten_minutes", "discovery list never refetched",
     "if e and now - e.get(\"fetched_at\", 0) < list_ttl():", "if e:"),
    ("test_h_output_validates_against_tree_schema_v2", "node drops `progress`",
     "\"owners\": order(own), \"link\": n[\"link\"], \"keys\": list(n[\"keys\"]), \"progress\": prog,",
     "\"owners\": order(own), \"link\": n[\"link\"], \"keys\": list(n[\"keys\"]),"),
    ("test_no_deployed_json_counts_merged_and_marks_install_unknown", "stopgap off: last step decides",
     "if tracking else steps[-2]", "if True else steps[-2]"),
    ("test_installed_prs_roll_up_strictly_once_deployed_json_exists", "closed PRs counted",
     "counted = [p for p in prs if p.get(\"counted\", True)]", "counted = prs"),
    ("test_installed_prs_roll_up_strictly_once_deployed_json_exists", "state-vs-progress mismatch never flagged",
     "if state == \"done\" and not complete and total:", "if False:"),
    ("test_session_scope_includes_owned_nodes_and_partial_ancestors", "every node in scope",
     "return bool(set(n[\"owners\"]) & set(scope)) or", "return True or"),
    ("test_discovery_failure_keeps_cached_list_and_flags_stale", "discovery error not reported",
     "errors[repo] = \"gh pr list failed: %s\" % ex", "pass"),
    ("test_concurrent_writes_lose_nothing", "workstreams flock removed",
     "with locked(ws_lock(project)):", "if True:"),
    ("test_ws_rm_and_node_rm_need_force_when_not_empty", "rm drops children silently",
     "if kids and not force:", "if False:"),
    ("test_duplicate_key_across_levels_writes_nothing", "key uniqueness not enforced",
     "if norm_key(x) in taken:", "if False:"),
    ("test_pr_is_a_deliverable_of_at_most_one_node", "a PR may be a deliverable of two nodes",
     "        if h is not None and h is not n:\n            raise SystemExit(\"%s is already a deliverable of %s\" % (ref, h[\"id\"]))",
     "        pass"),
    ("test_manifest_pr_missing_from_discovery_still_reaches_its_task", "own PRs with unknown title never fetched",
     "if need_title:", "if False:"),
    ("test_tree_needs_a_scope_and_writes_nothing", "tree without a scope allowed",
     "if not args.all and not args.session:", "if False:"),
    # tester PR #35 must-fix: corrupt / old files
    ("test_corrupt_file_refuses_every_verb_and_stays_untouched", "corrupt file treated as empty",
     "    except (OSError, ValueError) as e:\n        corrupt(path, str(e))", "    except (OSError, ValueError) as e:\n        return fill_defaults({}, project)"),
    ("test_corrupt_file_refuses_every_verb_and_stays_untouched", "keyless entries dropped instead of refused",
     "need(isinstance(i, str) and ID_RE.fullmatch(i), \"%s has no valid id\" % where)", "pass"),
    ("test_v1_file_loads_and_upgrades_only_on_the_next_write", "v1 file not upgraded in memory",
     "    if v == 1:\n        raw = v1_to_v2(raw, path)", "    if v == 1:\n        pass"),
    ("test_v2_file_stays_v2_and_keeps_unknown_fields", "write keeps the old version",
     "    doc[\"version\"] = WS_VERSION\n", "    doc.setdefault(\"version\", 1)\n"),
]



def case_class(case):
    import re
    src = open(os.path.join(HERE, "test_deliverables.py")).read()
    pos = src.index("    def %s(" % case)
    return re.findall(r"^class (\w+)", src[:pos], re.M)[-1]


def run(case, binpath):
    env = dict(os.environ, CPZED_DELIVERABLES_BIN=binpath)
    r = subprocess.run([sys.executable, "-m", "unittest", "test_deliverables.%s.%s" % (case_class(case), case)],
                       cwd=HERE, env=env, capture_output=True, text=True)
    return r.returncode == 0


def main():
    reps = int(sys.argv[1]) if len(sys.argv) > 1 else 3
    src = open(SRC).read()
    tmp = tempfile.mkdtemp(prefix="cpzed-mutants-")
    bad = 0
    try:
        for case, desc, old, new in MUTANTS:
            assert src.count(old) == 1, (desc, src.count(old))
            mp = os.path.join(tmp, case + ".py")
            open(mp, "w").write(src.replace(old, new))
            base = sum(run(case, os.path.abspath(SRC)) for _ in range(reps))
            killed = sum(not run(case, mp) for _ in range(reps))
            print("%-52s baseline pass %d/%d  mutant killed %d/%d  (%s)" % (case, base, reps, killed, reps, desc))
            bad += (base != reps) + (killed != reps)
    finally:
        shutil.rmtree(tmp, True)
    sys.exit(1 if bad else 0)


main()
