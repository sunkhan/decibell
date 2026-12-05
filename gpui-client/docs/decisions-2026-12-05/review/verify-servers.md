# Verification of a19's server side (head 8b96259a, worktree .worktrees/land, branch wip/land)

No source file changed, no commit. Logs: ~/.cache/decibell-dev/scratch/owner-review/verify-servers/. Deps: central-deps/, community-deps/ (same parent). All builds through heavy.sh.

## 1. Central build + e2e (plain)
setup_deps.sh exit 0; build.sh exit 0; e2e.py exit 0: **427 passed, 0 failed** (e2e-plain.log).

## 2. Sanitizers
- ThreadSanitizer (EXTRA_CXXFLAGS="-fsanitize=thread -g -O1"): build 0, e2e exit 0, **427 passed, 0 failed**. grep of central.log for WARNING: ThreadSanitizer / ERROR: AddressSanitizer / LeakSanitizer / runtime error / SUMMARY: nothing.
- ASan+UBSan (README flags, ASAN_OPTIONS=detect_leaks=1:detect_container_overflow=0): build 0. The sanitizer grep found nothing in all three runs (leak check on). The suite itself: run 1 **426 passed, 1 failed**, run 2 **427 passed, 0 failed**, run 3 **426 passed, 1 failed**.
  The failing check, identical in runs 1 and 3 (not interpreted away, a flaky failure that I did not reproduce under the plain or TSan build, and did not investigate further):
  `FAIL a status burst past the bucket ends on its last value, in order  ([1, 2])`
  (e2e.py ~1992, "status / subscription / key-fetch pacing (B13)"). The printed `seen` list [1,2] is exactly the expected AWAY, DND; so the failing half of the check is the DB read (`users.presence_status == DND`) taken right after the last delta arrives. It looks like a timing race in the test or in delta-before-commit ordering, slower under ASan. It is not in code a19 touched as far as the diff shows (9e86190c's main.cpp/auth_manager changes concern membership revoke), but I did not verify against the pre-a19 binary under ASan, so I cannot say it is pre-existing. Logs: e2e-asan-run1.log, e2e-asan-run2.log (pass), e2e-asan-run3.log.

## 3. Schema / migration
9e86190c does not change the schema: `git show 9e86190c -- src/server` has no `central_schema` bump, CREATE or ALTER; the only SQL change is a DELETE in revokeMembership (now checks affected_rows and returns the community info). Highest migration in auth_manager.cpp is unchanged. Migration check (DECIBELL_E2E_SERVER_OLD from 41e640aa) therefore not run.

## 4. Community server
Ports 8082/8085 on 127.0.0.11-13 were held by the local stack's community_server processes (PIDs 154947/154954/154961, not mine, left alone), so the first e2e attempt failed at startup ("server did not start", exit 1, nothing to do with the code). I re-ran inside a private network namespace (`unshare -Urn`, own loopback, no sudo, no network beyond it): setup_deps.sh 0, build.sh 0, e2e.py exit 0: **780 passed, 0 failed**. (DECIBELL_E2E_SERVER_OLD unset, so the v15 migration check was skipped; no community schema change was part of this.) Community ASan run: not run (not requested by the brief; a19 didn't touch the community server).

## 5. Checks 9e86190c added (test_multi_device_profile in src/server/tests/e2e.py)
All eight appear as `ok` in the plain, TSan and ASan-run-2 logs (and in the other ASan runs, which passed everything else):
1. "an ended membership reaches every device, with the community": a community MEMBERSHIP_REVOKE_REQ pushes MEMBERSHIP_REMOVED to both devices with server id, port 9123, name "Multi Device".
2. "... and nobody else (removed)": a third connected account gets none.
3. "revoking a membership the account doesn't have says nothing": repeat revoke pushes nothing.
4. "re-registering after revoke reaches both devices": MEMBERSHIP_ADDED to a1 and a2.
5. "a device's own membership clean-up reaches the other device": device JWT revoke -> MEMBERSHIP_REMOVED to a2 with id/port.
6. "... not the device that cleaned it up": a1 gets none.
7. "a fresh sign-in no longer lists the revoked membership": new device's login memberships exclude it.
8. "revoking an orphaned membership pushes the id with an empty host": row for server 999999 -> push with id and host_ip "" to both devices.

## Not run
Schema migration check (no schema change), load.py (not asked), community ASan run (not asked), Electron/Rust parts.

## ASan flake: before and after a19

Pre-a19 central built from 41e640aa (own detached worktree, since removed; own deps central-deps-pre/), same ASan+UBSan flags, run with 41e640aa's own e2e.py and the same ASAN_OPTIONS. Logs: verify-servers/flake-pre-N.log, flake-head-N.log.

| run | pre-a19 (41e640aa) | head (8b96259a) |
|---|---|---|
| 1 | 418 passed, 1 failed | 426 passed, 1 failed |
| 2 | 418 passed, 1 failed | 427 passed, 0 failed |
| 3 | 418 passed, 1 failed | 426 passed, 1 failed |
| 4 | 418 passed, 1 failed | 426 passed, 1 failed |
| 5 | 418 passed, 1 failed | 426 passed, 1 failed |

Every failure is the same check: "a status burst past the bucket ends on its last value, in order". The pre-a19 binary fails it 5 of 5, the head 4 of 5. No ASan/UBSan/LSan report in any run's central.log (pre-a19 runs grepped: 0 each). So the flake is not new with a19 (it is in fact more reliable before it); a19 is not implicated.

The race: the test (e2e.py ~1992) waits until the watcher's PRESENCE_DELTA shows DND and then immediately reads `users.presence_status` with sql(). In the SET_STATUS_REQ handler (main.cpp ~1810) `SessionManager::update_presence` posts the delta to watchers first, and runs the `save` callback (`AuthManager::setPresenceStatus`, a Postgres UPDATE on a leased connection plus commit) afterwards, outside the lock. The test never waits for that save, so when the delta overtakes the commit, the read still sees the previous status. The seen list ([1, 2]) was correct in each failure; only the DB half lost the race, which ASan's slowdown makes likely. Nothing was changed.
