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
    # D1b
    ("test_a_alias_lands_ledger_and_title_on_one_ticket", "aliases ignored",
     "amap.setdefault(norm_key(a), (w, t))", "pass"),
    ("test_a_alias_lands_ledger_and_title_on_one_ticket", "ledger key never falls back / is not tried",
     "for raw, src in c:\n            hit", "for raw, src in c[:0]:\n            hit"),
    ("test_b_two_sessions_on_one_pr_one_row_both_owners", "owners truncated to one",
     "item[\"owners\"] = order(owners.get(k, ()))", "item[\"owners\"] = order(sorted(owners.get(k, ()))[:1])"),
    ("test_c_prless_done_ticket_counts_one_of_one", "PR-less done ticket counts 0/1",
     "done, total = (1 if t.get(\"state\") == \"done\" else 0), 1", "done, total = 0, 1"),
    ("test_d_unknown_key_and_keyless_prs_are_unfiled", "unfiled PRs dropped",
     "if t is None:\n            unfiled.append(item)", "if t is None:\n            pass"),
    ("test_e_one_pr_list_per_repo_per_ten_minutes", "discovery list never cached",
     "if e and now - e.get(\"fetched_at\", 0) < list_ttl():", "if False:"),
    ("test_e_one_pr_list_per_repo_per_ten_minutes", "discovery list never refetched",
     "if e and now - e.get(\"fetched_at\", 0) < list_ttl():", "if e:"),
    ("test_f_output_validates_against_tree_schema", "ticket row drops `progress`",
     "\"aliases\": list(t[\"aliases\"]), \"owners\": order(own), \"progress\": prog,", "\"aliases\": list(t[\"aliases\"]), \"owners\": order(own),"),
    ("test_installed_prs_roll_up_and_manager_state_is_never_overwritten", "closed PRs counted",
     "counted = [p for p in prs if p.get(\"counted\", True)]", "counted = prs"),
    ("test_installed_prs_roll_up_and_manager_state_is_never_overwritten", "state-vs-progress mismatch never flagged",
     "if state == \"done\" and not complete and total:", "if False:"),
    ("test_session_scope_is_the_union_of_owned_and_manifest_tickets", "every ticket in scope",
     "if set(t[\"sessions\"]) & set(scope)}", "if True}"),
    ("test_discovery_failure_keeps_cached_list_and_flags_stale", "discovery error not reported",
     "errors[repo] = \"gh pr list failed: %s\" % ex", "pass"),
    ("test_discovery_failure_keeps_cached_list_and_flags_stale", "no fallback to the cached list",
     "            if e:\n                out[repo] = e[\"prs\"]\n                stamps.append(e[\"fetched_at\"])\n            else:", "            if False:\n                out[repo] = e[\"prs\"]\n                stamps.append(e[\"fetched_at\"])\n            else:"),
    ("test_concurrent_ws_and_ticket_writes_lose_nothing", "workstreams flock removed",
     "with locked(ws_lock(project)):", "if True:"),
    ("test_ws_rm_needs_force_when_it_has_tickets", "ws rm drops tickets silently",
     "if w[\"tickets\"] and not args.force:", "if False:"),
    ("test_alias_cannot_steal_another_tickets_key", "alias uniqueness not enforced",
     "if norm_key(n) in taken:", "if False:"),
    ("test_manifest_pr_missing_from_discovery_still_reaches_its_ticket", "own PRs with unknown title never fetched",
     "if need_title:", "if False:"),
    ("test_tree_needs_a_scope_and_writes_nothing", "tree without a scope allowed",
     "if not args.all and not args.session:", "if False:"),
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
