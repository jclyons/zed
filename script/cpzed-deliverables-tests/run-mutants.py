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
     "if led and led.get(\"ticket\"):", "if False:"),
    ("test_ticket_from_title_key", "title key not parsed",
     "if m:\n        return m.group(1), \"title\"", "if False:\n        return m.group(1), \"title\""),
    ("test_ticket_key_allows_lowercase_suffix", "regex forbids lowercase after the dash",
     "[A-Z0-9]*-[A-Za-z0-9-]+):", "[A-Z0-9]*-[A-Z0-9-]+):"),
    ("test_load_refs_callable_without_session", "load_refs never writes the shared cache",
     "    if fetched_any or force:\n        with locked(cache_lock)", "    if False:\n        with locked(cache_lock)"),
    ("test_ticket_null_when_no_key", "unmatched title yields a bogus key",
     "return None, None\n\n\ndef pr_item", "return \"UNKNOWN\", \"title\"\n\n\ndef pr_item"),
    ("test_5_output_validates_against_schema_v1", "required item field `error` dropped",
     "\"shared_with\": shared, \"error\": error}", "\"shared_with\": shared}"),
]


def run(case, binpath):
    env = dict(os.environ, CPZED_DELIVERABLES_BIN=binpath)
    r = subprocess.run([sys.executable, "-m", "unittest", "test_deliverables.%s.%s" % ("Extras" if case.startswith(("test_ticket", "test_load_refs")) else "Acceptance", case)],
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
