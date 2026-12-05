# The central push for a left community: implementation notes (a19)

Written 2026-12-05 against `gpui-client` at `0836a57e`, by reading the code only (nothing was built or run).
Paths are from the repository root. This is the one change for which the owner lifted the rule "no wire or
server changes": it touches `proto/messages.proto` and central (`src/server/`).

---

## a19. A MEMBERSHIP_REMOVED push from central

**Decided.** The owner chose a push from central, the twin of `MEMBERSHIP_ADDED`, that tells the account's
devices that a membership ended (HANDOFF §6 a19, `gpui-client/HANDOFF.md:1795-1799`; PARITY 4.8). The rule "no
wire or server changes" is lifted for this change only (asked twice, his answer: "Yes, for this change only"):
`proto/messages.proto`, central, the core, the client, with central's e2e suite, both sanitizer runs and the
client's tests on the local stack. He rebuilds central on the Hetzner box; a central from before the change
never sends the push, and the client must then behave exactly as today (CLAUDE.md, "Pre-1.0: no backward
compatibility": a new client degrades against the previous servers and never acts destructively on a field an
older server omits).

**Today.**

**First, what the owner must know before he starts: central already learns of every leave, kick and ban.
Nothing new is needed for central to find out; what is missing is only the push to the account's devices.** The
leaving device sends `LEAVE_SERVER_REQ` to the **community** (`crates/decibell-core/src/api/community.rs:413-423`),
never to central. The community then tells central itself, on every leave, kick and ban, unconditionally (also for
a member who is offline): `src/community/main.cpp:3267` (leave), `:3164` (kick), `:3222` (ban) call
`SessionManager::sync_membership_revoke` (`src/community/main.cpp:7204-7221`), which queues a
`MEMBERSHIP_REVOKE_REQ {uid, server_id}` signed with the community secret on the community's one-thread,
first-in-first-out central queue (`src/community/central_sync.hpp:26-106`). Central deletes the row
(`src/server/main.cpp:1966-1981` → `AuthManager::revokeMembership`, `src/server/auth_manager.cpp:2540-2553`) and
tells nobody. So the change is: central sends `MEMBERSHIP_REMOVED` where it deletes the row, and the client acts on
it. **No change to the community server** (only its harness is rebuilt, because the proto file changes).

1. *How `MEMBERSHIP_ADDED` works (the pipeline the new packet mirrors).*
   - Wire: `MEMBERSHIP_ADDED = 170` (`proto/messages.proto:313`), payload field
     `MembershipAdded membership_added = 172` (`proto/messages.proto:536`), message
     `MembershipAdded { CommunityServerInfo server = 1; }` (`proto/messages.proto:2433-2437`).
     `CommunityServerInfo` is `proto/messages.proto:886-904` (id is `int32`, plus name, description, host_ip,
     port, member_count, picture_version, cert_fingerprint).
   - Central: on every successful community sign-in the community sends `MEMBERSHIP_REGISTER_REQ`
     (`src/community/main.cpp:1470-1474` → `sync_membership_register`, `:7243-7264`). Central's handler
     (`src/server/main.cpp:1940-1959`) calls `AuthManager::registerMembership`
     (`src/server/auth_manager.cpp:2493-2538`), which returns the community's `CommunityServerInfo` only when
     the row is new (`INSERT … ON CONFLICT DO NOTHING`, `affected_rows() == 1`), and then
     `manager_.deliver_to_user(req.uid(), added)` (`src/server/main.cpp:1957`). **The acting device is not
     excluded**: the request comes from the community, which names only the uid, so central cannot tell which
     device joined; every connection of the account gets it, the joining one included (the proto comment says
     "central→every session of the account", `proto/messages.proto:313`).
   - The handler runs on the database pool, not on the session's strand: `MEMBERSHIP_REGISTER_REQ` /
     `MEMBERSHIP_REVOKE_REQ` are not in `Session::runs_on_strand` (`src/server/main.cpp:488-501`), so
     `on_packet` posts them to `db_pool_` (`src/server/main.cpp:531-544`). `deliver_to_user` takes the
     directory's mutex only to copy the target list and posts to each session afterwards
     (`src/server/main.cpp:2782-2806`; contract in `src/server/session_manager.hpp:42-56`), so it is safe there.
     Neither type has a rate bucket (`pace_bucket`, `src/server/main.cpp:435-481`, `default: return nullptr`).
   - Core: the central router's arm `Some(packet::Payload::MembershipAdded(added))`
     (`crates/decibell-core/src/net/central.rs:831-838`) pins the certificate, records the address in
     `net::directory`, and spawns `join_added_membership` (`crates/decibell-core/src/net/central.rs:1108-1149`):
     it sleeps 3 s (`:1117`), returns if signed out, if a client for that community exists (`connected_to`,
     `:1089-1097`) or if this device left it less than 60 s ago (`left_communities`, `:1128-1135`,
     `STALE_ADDED_AFTER_LEAVING`, `:1099-1106`); otherwise it emits `membership_added`
     (`crates/decibell-core/src/events.rs:875-877`, variant at `crates/decibell-core/src/events/core_event.rs:114-115`)
     and calls `api::servers::rejoin_membership_in` (`crates/decibell-core/src/api/servers.rs:623-667`), which puts a
     `CommunityClient::pending` client in `AppState.communities` and starts the core's own connect loop.
   - Native client model: `E::MembershipAdded(p) => servers::membership_added(…)`
     (`gpui-client/crates/decibell-model/src/events/mod.rs:81`), which merges the tile and marks it pending
     (`gpui-client/crates/decibell-model/src/events/servers.rs:67-76`). The users directory's exhaustive list
     has it at `gpui-client/crates/decibell-model/src/events/users.rs:97`. The server bar draws a tile for every
     community that is connected or pending (`gpui-client/crates/decibell-shell/src/server_bar.rs:262`).

2. *Every way a membership ends, and what the other devices learn today.*
   - **The user leaves.** The community removes the member, queues the revoke for central
     (`src/community/main.cpp:3266-3267`), answers `MOD_ACTION_RES {action "leave"}` and then
     `force_disconnect(uid_, "leave", …)` (`:3275`), which sends `MEMBERSHIP_REVOKED {action "leave"}` to
     **every** live session of that uid on that community and closes them (`src/community/main.cpp:6954-6987`).
     So another device that is *connected to that community* already learns of it: the core marks the session
     terminated and calls `note_left` (`crates/decibell-core/src/net/community.rs:1283-1294`), the model drops
     it and shows the red notice, whose headline for "leave" is "You have been removed from <name>"
     (`gpui-client/crates/decibell-model/src/events/servers.rs:455-479`, `gpui-client/crates/decibell-model/src/live/mod.rs:156-163`).
     A device *not connected to it* learns nothing (the bug below).
   - **Kicked or banned.** Same shape: the community sends the revoke to central unconditionally
     (`src/community/main.cpp:3158-3168`, `:3218-3224`) and `MEMBERSHIP_REVOKED {kick|ban}` to every live
     session. A device not connected learns it only at its next connect: the community answers `not_member`
     (`src/community/main.cpp:1362-1368`, private community) or `banned` (`:1326-1331`); the core ends the client
     (`crates/decibell-core/src/net/community.rs:721-728`), the model drops the tile, toasts "Membership revoked",
     and asks central to drop the row (`request_drop_membership`, client→central `MEMBERSHIP_REVOKE_REQ` with
     the JWT: `gpui-client/crates/decibell-model/src/events/servers.rs:91-113`,
     `crates/decibell-core/src/api/servers.rs:395-431`). **A kicked member's device reconnecting to a public
     community without an invite is simply added again** (`src/community/main.cpp:1355-1377`).
   - **The community is deleted or unregistered.** No such operation exists. Central never learns that a
     community went away: it only stops listing it in the public directory after 5 minutes without a heartbeat
     (`src/server/auth_manager.cpp:1341-1350`); membership rows stay and sign-ins keep listing it. The only
     deletion of a `community_servers` row is a stale former identity at an address another community now
     heartbeats from (`src/server/auth_manager.cpp:1389-1391`); its membership rows become orphans, which
     `getUserCommunities` filters out by its `JOIN` (`src/server/auth_manager.cpp:2563-2572`; there is no foreign
     key, `:552-560`). No membership row is deleted there, so **no push** (out of scope; see Open points).
   - **The device that left is the only one online.** The push reaches only that device (harmless: it already
     has the answer). The others learn at their next sign-in: `LOGIN_RES.memberships` comes from the same table
     (`src/server/main.cpp:683`, `:707`, `:2282-2285`), so the row is gone from it, and the core connects only to
     listed communities (`crates/decibell-core/src/net/central.rs:544-557`).
   - **A device's own clean-up** (`request_drop_membership` after a `not_member` / `banned` refusal): central
     deletes the row on the JWT path (`src/server/main.cpp:1974-1976`), also without telling anyone.

3. *Why the second device re-adds the membership (the race, exactly).* The login list is not the culprit: it is
   central's table, authoritative for what a fresh sign-in connects to, and the core deliberately never drops
   a community the list omits (an older or failing central lists none, and the list is capped at 200:
   `crates/decibell-core/src/net/central.rs:531-543`, `src/server/auth_manager.hpp:526-529`,
   `getUserCommunities` returns `{}` on a database error, `src/server/auth_manager.cpp:2589-2591`). The second
   device (B) re-adds from **its own state**:
   - Through the 3-second `MEMBERSHIP_ADDED` wait: device A joins a public community; the community registers it;
     central pushes `MEMBERSHIP_ADDED` to A and B; B sleeps 3 s (`central.rs:1117`). A leaves inside those 3 s.
     B's `left_communities` is empty (only B's own leave fills it), so B connects with no invite
     (`crates/decibell-core/src/net/community.rs:607-622`), the public community adds the account again
     (`src/community/main.cpp:1370-1377`), registers it with central (`:1474`), and central pushes
     `MEMBERSHIP_ADDED` again, which A ignores for 60 s (`central.rs:1128-1135`). The account is a member again
     on the community and at central; A doesn't show it until its next sign-in.
   - Through any client it already holds: a community whose link dropped reconnects on its own
     (`crates/decibell-core/src/net/community.rs:1530-1558` → `start_reconnect`, again with no invite), as does
     a pending auto-rejoin client or a retry (`crates/decibell-core/src/api/servers.rs:680-714`). If the leave
     happens while B's link to that community is down, B reconnects and re-adds it the same way.
   - A push alone closes the first path only if B **remembers** it (a pending `join_added_membership` must see
     it), and the second only if B **stops its own connect loop** for that community. And when B's own connect
     is already on the wire (its sign-in sent, not answered) when the push arrives, the community may already
     have added the account again: dropping the connection then does not undo it. The Change below covers all
     three; what it cannot cover is listed in Open points (a device cut off from central at the moment of the
     push).

**Change.**

Central (C):
- C1. Whenever central deletes a membership row, it sends `MEMBERSHIP_REMOVED {server}` with the community's
  `CommunityServerInfo` (the same columns as `MEMBERSHIP_ADDED`; when the community's `community_servers` row no
  longer exists, `server.id` alone is set).
- C2. From the community path (shared secret): to every connection of the account (`deliver_to_user(uid)`),
  because the community names no device. From the client path (JWT clean-up): to every connection of the
  account **but the one that asked** (`deliver_to_user_except(uid_, this, …)`, as `DM_READ_SYNC` does at
  `src/server/main.cpp:1121`).
- C3. Nothing is sent when no row was deleted (a repeated revoke, a membership the account didn't have, a uid
  without an account). Nobody but the account's own connections ever receives it.
- C4. No new rate limit (a push needs a deleted row, a row is created only by a community's signed register, and
  a client can delete only its own rows); no schema change; `LOGIN_RES` unchanged.

Core (K), on receiving `MEMBERSHIP_REMOVED` for community *X* (id from the push; address from the push, else
the client found, else `net::directory::lookup`):
- K1. Unless K2 leaves the session alone (its case 1, case 2, or a core-opened session older than 10 s in case
  3), remember the address in `left_communities` with now
  (lowercased host, port): a `join_added_membership` still sleeping for *X* does not connect, and a late
  `MEMBERSHIP_ADDED` for *X* within 60 s is ignored, exactly as after a leave on this device.
- K2. The client this device holds for *X* (by id or by address, `client_for`,
  `crates/decibell-core/src/api/servers.rs:525-534`) decides, in this order:
  1. its session is already ending (`terminated`) or **this device sent a leave on it** (new flag): left alone,
     nothing emitted (its own answer, already on the way, settles it);
  2. a connection is up that **the user opened** (a Browse join or invite, `CommunityClient::connect`: `rejoin`
     false), live or awaiting its answer: left alone, nothing emitted, K1 not applied (the user joined after the
     removal, deliberately);
  3. a connection the core opened on its own (`rejoin` true) whose community **accepted it less than 10 s ago**:
     the core sends `LEAVE_SERVER_REQ` on it at once, quietly (no `mod_action_responded`); when the community
     answers, the session ends as a leave does (terminated, `note_left`) and `membership_removed` is emitted. A
     core-opened session older than 10 s is left alone. The reason: a session that existed at the removal was
     closed by the community itself with `MEMBERSHIP_REVOKED` in the same step that sent the revoke to central
     (`src/community/main.cpp:3266-3275`, `:6977-6985`), so a live session at the push's arrival was made after
     the removal (it re-added the account) and is seconds old;
  4. a connection the core opened, sign-in sent, **not answered yet**: flagged; when the answer comes, a success
     is not reported (`community_auth_responded` is not emitted) and the core leaves quietly as in 3; a refusal
     (`not_member`, `banned`, `auth`, anything) ends the client (no retry, no "Membership revoked" toast, no
     `request_drop_membership`) and emits `membership_removed`;
  5. no connection up but its connect loop running (first connect, back-off, waiting for a fresh token): flagged
     and woken (`retry_now`); the loop, at its next turn and again right before it would send its sign-in, sees
     the flag, removes its own client and emits `membership_removed`, presenting nothing;
  6. no loop (stopped on a changed certificate): removed at once, `membership_removed` emitted;
  7. no client at all: `membership_removed` emitted (the model drops a stale tile, if any).
- K3. Against a central from before the change nothing of this ever runs; the 60 s stale-echo guard stays as it
  is.

Native client model (M), on `membership_removed {server_id}`:
- M1. The tile goes (pending, reconnecting and connected cleared; its trouble too) and the voice / stream
  presence of that community is cleared, as for a leave.
- M2. If that community is on screen: no community on screen and the Home view (as `membership_revoked` does);
  its settings windows close by themselves through `follow_targets`
  (`gpui-client/crates/decibell-model/src/stores/overlays.rs:191-215`).
- M3. A toast only if the tile was showing before (pending, reconnecting, or connected for the few seconds of
  K2 case 3): info, "You're no longer a member of
  <name>." No toast when nothing showed (the 3-second window: the model never saw the tile). (Open point.)
- M4. Drafts, transfers and anything else stay as after a leave on this device today (nothing more is cleared).
  No voice session can be affected: voice needs a live session, and K2 never ends a live session the user opened.

**Where and how.**

1. **Proto** (`proto/messages.proto`). Packet types are one sequence (the last is `PASSWORD_CHANGE_RES = 178`,
   `:323`); payload field numbers are their own sequence, two ahead because of the early layout (the last is
   `password_change_res = 180`, `:544`; `reserved 15, 17`, `:333`). Add:
   - in `enum Type`, after `:323`, under a one-line comment naming a19 (the twin of `MEMBERSHIP_ADDED`,
     `:313`): `MEMBERSHIP_REMOVED = 179;   // central→every session of the account (a device's own clean-up:
     its other sessions)`;
   - in `oneof payload`, after `:544`: `MembershipRemoved membership_removed = 181;`
   - after `MembershipAdded` (`:2433-2437`):
     ```proto
     // To the account's sessions when one of its memberships ends (left, kicked, banned: the community's
     // MEMBERSHIP_REVOKE_REQ; or a device's own clean-up, then to its other sessions). A device that isn't in a
     // session with that community stops connecting to it. `server.id` always; the rest while central still
     // lists the community.
     message MembershipRemoved {
       CommunityServerInfo server = 1;
     }
     ```
   Nothing beyond regenerating is needed on either side: the C++ switches over the type have a `default`
   (`src/server/main.cpp:478`, `src/community/main.cpp:4722`), the Rust routers a wildcard
   (`crates/decibell-core/src/net/central.rs:1048-1049`, `crates/decibell-core/src/net/community.rs:1495-1497`),
   `framing.rs` names types through prost (`crates/decibell-core/src/net/framing.rs:46-54`). No existing message
   gains a field, so no existing prost struct literal breaks (the exhaustive-literal rule only bites the new
   tests). Older clients (Electron 0.9.4, earlier native release candidates) decode the packet with no payload
   and drop it at those wildcards.

2. **Regeneration on every side** (CLAUDE.md "Wire-contract rule").
   - Community: no source change. Its harness regenerates the C++ and Python pb on every run
     (`src/community/tests/setup_deps.sh:15-16`); run its build + e2e once to show the proto still builds there.
     The tracked `src/common/proto/messages.pb.*` stay as they are (stale by design, regenerated at build time);
     production builds regenerate through CMake (`CMakeLists.txt:27`). The community needs no rebuild in
     production.
   - Central: `src/server/tests/setup_deps.sh:45-46` regenerates C++ and Python pb (unconditionally); on the
     Hetzner box CMake does it.
   - Rust: `crates/decibell-core/build.rs` runs prost on the proto (`rerun-if-changed`); the native client builds
     the core by path, so its build regenerates too. The Electron addon is not kept building (CLAUDE.md) and
     needs nothing; `electron-client/src/types/index.ts` is not touched.

3. **Central: `AuthManager::revokeMembership`** (`src/server/auth_manager.hpp:521-524`,
   `src/server/auth_manager.cpp:2540-2553`). Change the return type to
   `std::optional<chatproj::CommunityServerInfo>`, mirroring `registerMembership`: in one transaction, `DELETE …
   WHERE uid = $1 AND server_id = $2`; if `affected_rows() == 1`, `SELECT` the same columns and caps as
   `registerMembership` (`:2513-2517`) for `server_id`; return the filled info, or (no `community_servers` row)
   an info with only `set_id(static_cast<int>(server_id))`; return `nullopt` when nothing was deleted or on a
   database error (keep the `[DB Error]` log). Factor the row → `CommunityServerInfo` filling, now written twice
   (`:2519-2529`, `:2577-2585`), into one **plain static function** taking a `const pqxx::row&` (CLAUDE.md's GCC
   trap: no generic lambda calling `row[i].as<T>()`). Update the header comment.

4. **Central: the `MEMBERSHIP_REVOKE_REQ` handler** (`src/server/main.cpp:1961-1981`). Keep the two origins; note
   which one it was, then:
   ```cpp
   const bool from_community = auth_manager_.verifySharedSecret(packet.auth_token());
   // … target_uid as today …
   if (auto removed = auth_manager_.revokeMembership(target_uid, req.server_id())) {
       chatproj::Packet gone;
       gone.set_type(chatproj::Packet::MEMBERSHIP_REMOVED);
       *gone.mutable_membership_removed()->mutable_server() = std::move(*removed);
       if (from_community) manager_.deliver_to_user(target_uid, gone);            // every device
       else manager_.deliver_to_user_except(target_uid, this, gone);              // not the one that asked
   }
   ```
   Threads: the handler already runs on the database pool (step "Today" 1); the database call finishes before
   `deliver_*` takes the directory's mutex, and `deliver_*` only posts to each session's strand
   (`src/server/main.cpp:2782-2827`), so no session is called into and no database work happens under the lock.
   No `run_blocking`, so `Session::runs_on_strand` (`:488-501`) is unchanged. The session touches only its own
   handler state (`uid_`, `authenticated_`), as the comment at `:503-511` allows. Abuse limits: none apply and none
   are added (C4); `abuse_limits.hpp` is untouched. Update the comment above the handler and the auth gate comment
   (`:592-599`) only if wording needs it.

5. **Core events** (`crates/decibell-core/src/events.rs`, `crates/decibell-core/src/events/core_event.rs`).
   - Name: `pub const MEMBERSHIP_REMOVED: &str = "membership_removed";` next to `MEMBERSHIP_ADDED`
     (`events.rs:250-251`).
   - Payload, styled like `MembershipRevokedPayload` (`events.rs:1135-1145`):
     `#[derive(Debug, Clone, Serialize)] #[serde(rename_all = "camelCase")] pub struct MembershipRemovedPayload { pub server_id: String }`
     (the key of the client the core dropped, else central's id as a string).
   - `pub fn emit_membership_removed(server_id: String)` beside `emit_membership_added` (`events.rs:873-877`).
   - Variant after `MembershipAdded` (`core_event.rs:114-115`):
     `/// One of the account's memberships ended while this device wasn't in a session with it (MEMBERSHIP_REMOVED): drop its tile.`
     `MembershipRemoved(MembershipRemovedPayload) => MEMBERSHIP_REMOVED;`
   - Golden tests (`crates/decibell-core/src/events/golden_tests.rs`): a sample
     `emit_membership_removed("9".into());` after `:244`; regenerate `crates/decibell-core/tests/golden/events.json`
     with `DECIBELL_BLESS_GOLDEN=1` and check the diff is exactly one new entry; add `"membership_removed"` to
     `NOT_LISTENED` (`:893-912`) with the comment "native client only (a19): Electron's renderer has no listener"
     (`renderer_listeners_match_core_events`, `:917-940`, fails otherwise). Do not add it to
     `tests/golden/renderer-listeners.txt`.

6. **Core: central's router and the handler** (`crates/decibell-core/src/net/central.rs`).
   - New arm after `:838`:
     ```rust
     Some(packet::Payload::MembershipRemoved(removed)) => {
         if let Some(info) = removed.server {
             drop_removed_membership(&state, info).await;
         }
     }
     ```
     Inline (no spawn): it never sleeps, and staying in the router keeps its order against the packets that
     follow (a later `MEMBERSHIP_ADDED` from a deliberate re-join elsewhere).
   - New `async fn drop_removed_membership(state: &Arc<Mutex<AppState>>, info: CommunityServerInfo)` after
     `join_added_membership` (`:1149`). Under the state lock: find the client with `client_for(&s.communities,
     &info.id.to_string(), &info.host_ip, info.port as u16)` (make `client_for`, `crates/decibell-core/src/api/servers.rs:525-534`,
     `pub(crate)`); ask it `client.removed_elsewhere()` (step 7) for one of `Removal::{Spared, Leave(tx), Answering,
     Woken, Drop}`; apply K1 unless `Spared`; for `Drop` remove the client (and
     `crate::e2ee::channel_keys::forget_server(&mut s, &key)`, as `disconnect_from_community` does,
     `crates/decibell-core/src/api/servers.rs:105-109`). After releasing the lock: `disconnect()` a removed
     client; for `Leave(tx)` send `build_packet(packet::Type::LeaveServerReq, packet::Payload::LeaveServerReq(LeaveServerRequest {}), None)`
     on `tx` (the way `send_for_server` does it, `crates/decibell-core/src/api/community.rs:14-37`, never holding the
     lock across the send); emit `membership_removed` for `Drop` and for no client at all. `Answering` / `Woken`
     / `Leave` emit later (step 7).
   - `join_added_membership` needs no change: K1 makes its existing check at `:1131-1135` skip.

7. **Core: the community client** (`crates/decibell-core/src/net/community.rs`).
   - `SessionFlags` (`:184-210`): add `leave_sent: AtomicBool` (this device sent `LEAVE_SERVER_REQ` on this
     session), `removed_elsewhere: AtomicBool` (central said the membership ended), and
     `signed_in_at: std::sync::Mutex<Option<std::time::Instant>>` (set where `signed_in` is set, `:730`).
   - A pure decision function for the unit test, beside `refusal` (`:226-232`):
     ```rust
     pub(crate) const REMOVED_REJOIN_GRACE: Duration = Duration::from_secs(10);
     pub(crate) fn removal(terminated: bool, leave_sent: bool, alive: bool, rejoin: bool,
                           signed_in_for: Option<Duration>, loop_running: bool) -> RemovalKind
     ```
     returning, in K2's order: `Spared` (terminated or leave_sent; or alive and !rejoin; or alive, signed in for
     `>= REMOVED_REJOIN_GRACE`), `Leave` (alive, rejoin, signed in for less), `Answering` (alive, rejoin, not
     signed in), `Woken` (not alive, loop running), `Drop` (neither). `alive` is
     `connection.as_ref().is_some_and(Connection::is_alive)`; `loop_running` is the test `is_connecting` already
     uses (`:394-399`).
   - `impl CommunityClient { pub(crate) fn removed_elsewhere(&self) -> Removal }` next to `retry_now`
     (`:403-409`): computes the kind, sets `flags.removed_elsewhere` for every kind but `Spared`, calls
     `retry_now()` for `Woken` and `Answering` (a no-op when no loop runs; it matters when the answer was read
     just before the flag and a loop is now waiting out a back-off or a fresh token, `:589-601`), and for
     `Leave` returns `connection_write_tx()`.
   - `pub(crate) fn mark_leaving(&self)` setting `leave_sent`; call it from `api::community::leave_server`
     (`crates/decibell-core/src/api/community.rs:413-423`) under the state lock before `send_for_server` (look up
     `s.communities.get(&args.server_id)`). Clear it when the leave is refused: in the `ModActionRes` arm
     (`:1203-1216`) for `action == "leave" && !success`.
   - Connect loop (`start_reconnect`, `:534-688`): right after the back-off `select!` (`:558-564`, i.e. at the
     top of every turn) and again after `connect_pinned` succeeds but before `connection.send(auth_data)`
     (`:603-622`), if `flags.removed_elsewhere` is set: under the lock remove the client only if it
     `owns(&flags)` (`:379-381`), emit `membership_removed` for that key, then drop the removed client last (its
     `Drop`, `:1592`, aborts this very task, as the read loop's end does at `:1523-1527`) and return. Drop the
     fresh connection without sending anything.
   - Router (`route_packets`, `:695`):
     - `CommunityAuthRes` (`:708-816`) when `flags.removed_elsewhere`: on success, set `signed_in`, take the
       client's write channel from the state and send `LEAVE_SERVER_REQ` (quietly: leave `removed_elsewhere`
       set), skip the re-key and **skip `emit_community_auth_responded`**; on any refusal, set `terminated`,
       emit `membership_removed` instead of `community_auth_responded` (no toast, no `request_drop_membership`
       in the model). `continue` either way.
     - `ModActionRes` (`:1203-1216`) with `action == "leave"` and `flags.removed_elsewhere`: on success set
       `terminated`, `note_left` (`:282-287`), emit `membership_removed` and **not** `mod_action_responded`
       (otherwise the model treats it as the user's leave and switches to Browse,
       `gpui-client/crates/decibell-model/src/events/servers.rs:430-450`). A refusal cannot happen in practice (a
       community refuses a leave only to its owner, `src/community/main.cpp:3260-3265`, and nothing removes an
       owner's membership); if it does, log a warning, set `terminated`, emit `membership_removed` and let the
       read loop end the session.
     - `MembershipRevoked` (`:1283-1294`) unchanged (the community's own notice of a kick or ban still shows).
     - The read loop's end (`:1501-1558`) is unchanged: `terminated` sessions are removed and not reconnected.

8. **Native client model** (`gpui-client/crates/decibell-model/src/`).
   - Router: `E::MembershipRemoved(p) => servers::membership_removed(model, &p, cx),` after `events/mod.rs:81`.
   - Users directory: add `| E::MembershipRemoved(_)` to the list that "names nobody" (`events/users.rs:84-97`,
     no wildcard there).
   - `events/servers.rs`, after `membership_added` (`:67-76`):
     ```rust
     /// One of the account's memberships ended while this device wasn't in a session with that community
     /// (MEMBERSHIP_REMOVED: left on another device, kicked or banned while away from it): the core stopped
     /// connecting. A device in a session there hears it from the community itself (`membership_revoked`).
     pub fn membership_removed(model: &Model, p: &MembershipRemovedPayload, cx: &mut App) {
         let server = ServerId::from_wire(&p.server_id);
         let shown = { let c = model.connections.read(cx); c.is_connected(server) || c.is_pending(server) };
         model.connections.update(cx, |c, cx| { c.remove_pending(server, cx); c.remove_connected(server, cx); });
         todo::m3::clear_server_presence(model, server, None, cx);
         if shown { /* info toast, M3 */ }
         if model.nav.read(cx).active_server == Some(server) { /* None, None, ActiveView::Home, as membership_revoked */ }
     }
     ```
     `remove_pending` also clears the reconnecting and failing state (`stores/connections.rs:189-194`). The toast:
     `model.toasts.update(cx, |t, cx| t.info(format!("You're no longer a member of {name}."), None, cx))`, the
     name from `model.servers.read(cx).get(server)` (as `servers.rs:107-108` does).
   - `decibell-headless` (`gpui-client/crates/decibell-model/src/bin/headless.rs`): add `wait gone <community>`
     (until it is neither connected nor pending) to `Wait` (`:132-142`), its parse (`:183-202`), `holds`
     (`:317-340`) and the usage text (`:66-68`): the self-test needs to wait for its own leave's answer, and
     `leave` returns at once (`:632-638`).

9. **After it lands: what the owner does.** Rebuild central on the Hetzner box (CMake regenerates the pb from
   the proto). No schema change (no `central_schema` bump, no migration check). Communities: nothing to rebuild.
   Versions: a new central with any client works (older clients ignore the packet); a new client with the old
   central never receives the push and behaves exactly as today (nothing in `LOGIN_RES` changes, so nothing
   new can be omitted). Deploy order is free. The client goes out in the next native release candidate
   (`native-<VER>-rc<N>`, a pre-release, never latest). Optional live check on his two machines: same account
   on both, join a public community on one and leave within 2 s; the other must not show it, and a third
   sign-in must not list it.

**Tests.**

- **Central e2e** (`src/server/tests/e2e.py`). The `MEMBERSHIP_ADDED` checks are in `test_multi_device_profile`
  (`:1845-1898`, the memberships part `:1879-1895`; the account `ozzy` is renamed `ozzy2` at `:1867`). Add after
  `:1895`, before the connections close:
  - community revoke (`community_send(pb.Packet.MEMBERSHIP_REVOKE_REQ, membership_revoke_req=pb.MembershipRevokeReq(uid=uo, server_id=sid))`):
    `a1` and `a2` each get `MEMBERSHIP_REMOVED` with `server.id == sid`, `server.port == 9123`,
    `server.name == "Multi Device"` ("an ended membership reaches every device, with the community"); `p` gets
    none (`no_packet(p, pb.Packet.MEMBERSHIP_REMOVED, 0.3)`);
  - the same revoke again: nothing on `a1` ("revoking a membership the account doesn't have says nothing");
  - register again (both get `MEMBERSHIP_ADDED`), then `a1.send(pb.Packet.MEMBERSHIP_REVOKE_REQ, membership_revoke_req=pb.MembershipRevokeReq(server_id=sid))`
    (the JWT clean-up): `a2` gets `MEMBERSHIP_REMOVED`, `a1` none;
  - a third device `User("ozzy2", device="o3")`: `sid not in [m.id for m in …login.memberships]`;
  - a revoke for a `server_id` whose `community_servers` row doesn't exist (insert a membership row with `sql(…)`
    for an unused id, revoke it): the push carries that id and an empty host.
  Run the suite three times as the README says (`src/server/tests/README.md:11-17`, `:31-45`): normal,
  ThreadSanitizer (`EXTRA_CXXFLAGS="-fsanitize=thread -g -O1"`), AddressSanitizer + UBSan (with
  `-DPROTOBUF_MESSAGE_GLOBALS_TEMPORARY_OPTOUT`, `ASAN_OPTIONS=detect_leaks=1:detect_container_overflow=0`); the
  grep at `:44` must find nothing in `$RUN/central.log`. The existing `test_memberships` (`:798-820`) and
  `test_memberships_by_uid` (`:909-927`) must still pass. `load.py` need not be rerun: nothing on the login path,
  threads, locks or per-connection memory changes (one `SELECT` only when a row is deleted).
- **Community harness** (`src/community/tests/`, the CLAUDE.md command): builds and passes unchanged (proves the
  proto change is harmless there).
- **Core unit tests** (`cd crates/decibell-core && cargo test --lib`, through `gpui-client/tools/heavy.sh`: one
  heavy build at a time):
  - `events::golden_tests::{every_event_matches_the_golden_wire_shape, every_variant_has_a_golden_sample, renderer_listeners_match_core_events}`
    pass with the new sample and `NOT_LISTENED` entry.
  - `net::community::loop_tests::a_removal_is_decided_by_who_opened_the_session`: the `removal` table, every
    row of K2 (including a core-opened live session at 9 s → `Leave` and at 11 s → `Spared`).
  - `net::community::loop_tests::a_removal_stops_the_cores_own_connect_before_it_signs_in`: a `FakeCommunity`
    refusing with `""` (retry) so the loop backs off; the removal ends it within 300 ms (not after the 1–3 s
    back-off), no further sign-in is seen, the client is gone, exactly one `MembershipRemoved` event.
  - `net::community::loop_tests::a_removal_answered_mid_sign_in_leaves_again_quietly`: `HOLD_BEFORE_STORE`
    (`:263-278`) holds the loop after it sent its sign-in; deliver the removal; release; the accepting
    stand-in sees one `LEAVE_SERVER_REQ`; no `CommunityAuthResponded` success and no `ModActionResponded` for
    that id; one `MembershipRemoved`; the client is gone; `left_communities` holds the address. Extend
    `net/test_support.rs`: `Seen.leaves: usize`, and on `LeaveServerReq` answer
    `MOD_ACTION_RES {success: true, action: "leave"}` then close (`:68-89`).
  - `net::community::loop_tests::a_removal_spares_the_users_own_session_and_a_leave_in_flight`: a live session
    from `connect_with_invite_in` stays live, nothing is sent or emitted; the same with `leave_sent` set.
  - `net::central::tests::a_membership_added_then_removed_never_connects` (`#[tokio::test(start_paused = true)]`):
    `join_added_membership` spawned on a private state, the removal delivered 1 s later; after 5 s no client
    exists and no `MembershipAdded` was emitted. The existing `a_membership_push_right_after_leaving_is_stale`
    (`:1244-1254`) stays.
  - `net::proto::tests`: a round trip of a `Packet` with `Payload::MembershipRemoved`.
  - Existing ones that must still pass: `api::tests::the_auto_rejoin_keeps_what_it_finds_and_retries_what_it_cannot_reach`
    (`crates/decibell-core/src/api/tests.rs:222`), `net::community::loop_tests::{a_refused_reconnect_waits_for_a_fresh_token_and_only_gone_ends_it, a_join_that_replaces_a_connecting_client_wins_the_race}`
    (`community.rs:1732`, `:1788`).
- **Model unit tests** (`gpui-client`, `cargo test --locked -p decibell-model`):
  - `events::tests::every_event_name_is_routed` (`gpui-client/crates/decibell-model/src/events/tests.rs:1023-1030`):
    `assert_eq!(CoreEvent::NAMES.len(), 90)` becomes **91**, with the comment naming `membership_removed` (a19).
  - New `events::tests::a_membership_removed_elsewhere_drops_the_tile`: `membership_added` for 3 → pending;
    `membership_removed {"3"}` → neither pending nor connected, one info toast with the name; again with the
    community open → `active_server` None and the Home view; for a community with no tile → nothing changes and
    no toast.
  - Must still pass: `refused_joins_revocations_and_leaving` (`:527-588`), `a_leave_settles_on_the_communitys_answer`
    (`:696`), `a_refused_reconnect_drops_the_membership_only_when_the_community_says_so` (`:1054`).
- **Self-test with two devices of one account** (local stack, `gpui-client/tools/selftest.sh --private-display …`).
  The existing two-device test `membership-added-live` runs two app children of the throwaway `stsettings`
  (`gpui-client/crates/decibell-server-settings/src/selftests_admin.rs:58-63`, `:230-254`, `:701-719`); a second
  client without a window is the `Peer` helper running `decibell-headless`
  (`gpui-client/crates/decibell-server-settings/src/selftests.rs:1261-1322`, used by `check_channel_gone`,
  `:1338-1351`). New `membership-removed-live` in `selftests_admin.rs`:
  - parent (`stack_for(DESIGN_LAB)`, Design Lab is public): `clean_up`; the app child as device B, phase
    `watch-removal` (added to `throwaway_phase`, `:721-749`): signed in, waits 3 s, not a member, touches `.ready`;
  - after `.ready`, device A is a `Peer` (`login-as stsettings <stack password>`, the stack's password,
    `selftests.rs:168`, `:194`; `wait logged-in`, `join "Design Lab"`, `wait connected "Design Lab"`,
    `leave "Design Lab"`, `wait gone "Design Lab"`, `print left`, `logout`, `wait logged-out`): the leave lands
    well inside B's 3-second wait;
  - B, from `.left` on, for 10 s: Design Lab neither connected nor pending (log whether a tile appeared at
    all), no "Membership revoked" toast; touches `.watched`;
  - a fresh `Peer` signs in as `stsettings`, `idle 3`, `dump connections`: 3 is in neither `connected` nor
    `pending` (central no longer lists it, so nothing re-added it). Add a small `Peer::dump(what)` reading the
    `DUMP <what> <json>` line;
  - a second round with the leave after B is connected (`wait` until B shows it connected first): B drops it
    within 5 s (the community's own `MEMBERSHIP_REVOKED`, unchanged) and the fresh sign-in check again;
  - skip like `check_channel_gone` when `decibell-headless` isn't built (`selftests.rs:1347-1350`).
  Must still pass: `membership-added-live`, `servers-leave-rejoin` (`gpui-client/crates/decibell-servers/src/selftests_more.rs:91-155`:
  its own leave now also gets the push, which must change nothing, and the leave-then-rejoin must stay),
  `servers-browse-join`, `servers-join-link`, `server-owner-leave`, `moderation-live`, `accounts-rejoin-refused`
  (`gpui-client/crates/decibell-shell/src/device_tests/bar.rs:36-38`: its clean-up deletes at central from the
  only device, so no push reaches anyone and its "Membership revoked" stays), `accounts-resume-communities`,
  `accounts-community-unreachable`, `voice-central-resume`, `shell-signin`.
- No audio is touched: no sample-exact test, no listening test.

**Documents.**

- `docs/FEATURES.md:76` (Memberships): after "when another device joins one (`MEMBERSHIP_ADDED`)" add: "When one
  of the account's memberships ends (left, kicked or banned, on any device), central tells every device
  (`MEMBERSHIP_REMOVED`). Native client: a device that isn't in a session with that community stops connecting
  to it and drops its tile (a toast says so when the tile was showing); one in a session there hears it from the
  community, as before. A connect the core had already made by itself is left again at once." Row `:81` (Leave):
  add "the account's other devices drop it too, connected or not (native client)".
- `gpui-client/PARITY.md:91` (4.8): remove the **Missing** sentence; list `membership-removed-live`, the new core
  and model unit tests; status `done` once they pass on the head (the central rebuild is deployment, not a check;
  if the owner wants his two-machine check, add a `d…` item and make it `needs owner`). Row `:86` (4.3) may name
  the new self-test beside `membership-added-live`.
- `gpui-client/HANDOFF.md`: §6 a19 (`:1795-1799`) becomes "Built in <commit>" with what was built and the tests;
  §5's item (`:1628-1643`) loses "Not covered, and it needs a server change" and says what closes it now and what
  remains (Open point 6); `:184-185` ("a19 alone") updated; the owner's rebuild added to the list of what he does.
- `ARCHITECTURE.md`: the packet table row (`:243`) adds `MEMBERSHIP_REMOVED` (179); §4.4 (`:337-338`) "…and how
  `MEMBERSHIP_ADDED` and `MEMBERSHIP_REMOVED` reach the account's devices"; §4.12 (`:420-423`) adds
  `MEMBERSHIP_REMOVED` to the list.
- `CLAUDE.md`, "Several devices per account" (`:363` onward): in "Whatever one device changes reaches the
  others: … `MEMBERSHIP_ADDED`." add "`MEMBERSHIP_REMOVED` (a membership that ends, by the community's revoke or a
  device's own clean-up, to every device of the account; a device not in a session with that community stops
  connecting to it)". In "the owner's answers of 2026-12-05", "One wire change is allowed …" add "(built:
  <commit>)".
- `gpui-client/docs/model.md` §6 (`:217-240`): a row for `membership_removed` (`events/servers.rs`); its heading
  ("The 87 events") is already behind the test's 90, make it 91.
- Review log `docs/reviews/2026-08-23-community-server-review.md`: a new entry at the end, "### Feature: a
  membership that ends reaches the account's other devices (`MEMBERSHIP_REMOVED`) (<date>)": the problem (the
  multi-device entry at `:4163-4164` assumed "a leave was already pushed: the community closes every session of
  the account", which misses a device not in a session with it), the wire (`MEMBERSHIP_REMOVED` 179, payload field
  181, `MembershipRemoved {server}`), central (C1–C4, no schema change), core (K1–K2 with the 10 s grace), client
  (M1–M3), what is not covered, and the verification (e2e counts under the three builds, no sanitizer report,
  unit and self-test results).

**Traps.**

- **Never abort a core connect whose sign-in may be on the wire.** The community may already have added the
  account (public community); dropping the connection leaves it a member with nobody showing it. That is why K2
  flags and lets the loop or the router act on the answer, instead of calling `disconnect()` on a connecting
  client. The loop checks the flag at the top of each turn **and** right before it sends its sign-in.
- **Don't drop communities the sign-in list omits** (`central.rs:531-543`): an older or failing central lists
  none. The push is the only new signal; the client never infers a removal from an absence.
- **Pre-1.0 limit**: everything new runs only on a packet an older central never sends; keep the 60 s
  `STALE_ADDED_AFTER_LEAVING` guard as it is.
- **`leave_sent` must be set before the leave goes out and cleared on a refused leave**, or a push overtaking
  this device's own leave answer (rare, possible) makes the core leave again and swallow the answer, and the
  model's 10 s leave timeout then says "The server didn't answer. You're still a member."
  (`gpui-client/crates/decibell-model/src/actions/servers.rs:186-198`).
- **The quiet leave must not reach the model as `mod_action_responded`** (it would switch the view to Browse as
  for the user's own leave, `events/servers.rs:430-450`) nor its success answer as `community_auth_responded`
  (a tile flash, channel fetches, a roster refetch).
- **Dropping a `CommunityClient` aborts its tasks** (`community.rs:1592`): inside its own loop, emit first and drop
  the client last, as the read loop's end does (`:1523-1527`). Never hold the `AppState` lock across a send.
- **Identify the community by id or by address**: a client opened by an invite join of an unlisted community may
  still be keyed `"host:port"` (`servers.rs:525-534`, `community.rs:744-786`); `left_communities` keys on the
  lowercased host.
- **Central threads**: database first, then `deliver_*`; never the other way round, never under the directory's
  lock. `deliver_to_user_except` only on the JWT path (`this` is the requesting session); on the community path
  no session of the account is involved.
- **Pre-existing ordering hazard, not to be fixed here**: the community sends each central notice on a fresh
  one-shot TLS connection (`src/community/main.cpp:7118-7201`), so central can in principle run a join's
  register and the following leave's revoke out of order on two database-pool threads. If the revoke runs first
  it deletes nothing (no push) and the register then re-creates the row. Rare (the second connection needs a TLS
  handshake); note it in the review entry, don't redesign.
- **K1's side effect**: like a leave on this device, it makes this device ignore a `MEMBERSHIP_ADDED` for that
  community for 60 s, so a deliberate re-join on a third device within that minute shows here only at the next
  sign-in (the existing guard's behaviour, now on more devices).
- **Resources**: nothing polls; the handler is driven by the packet, the loop check reuses its existing wake-ups
  (`retry_now`), no timer is added. **Audio**: untouched (K2 never ends a live session the user opened, so no
  voice session ends because of the push).
- **Tests run on the local stack with throwaway accounts only** (never the owner's account or the live servers);
  one heavy build at a time (`gpui-client/tools/heavy.sh`), self-tests through `gpui-client/tools/selftest.sh`.
- No Windows-specific code is involved; `gpui-client/tools/win-check.sh` must still pass as for any core change.

**Open points.**

1. **Payload**: the full `CommunityServerInfo` (recommended: it mirrors `MEMBERSHIP_ADDED`, gives the client the
   address to key `left_communities` and find an invite-joined client) or only the id (central skips one
   `SELECT`, the client falls back to its directory).
2. **Who gets it on the community path**: every device, the leaving one included (recommended; central cannot tell
   which device left, and the leaver ignores it). Excluding the leaver would need the community to put the
   session's device (`sid`) in `MembershipRevokeReq`, a community change outside his allowance.
3. **K2 cases 3 and 4 (leaving again a session the core opened seconds ago)**: recommended, it is what closes the
   race when the 3-second connect and the leave cross. Without it the push still closes the common case
   (leave inside the 3 s, or while a reconnect is backing off), and the crossing case stays as today. The 10 s
   grace is a recommendation (the push normally arrives well under a second after the removal).
4. **Toast on the device that drops it**: recommended an info toast "You're no longer a member of <name>." only
   when the tile was showing, none otherwise. Alternative: always quiet. Note that today a device reconnecting
   after a kick shows "Membership revoked" when the community refuses it; with the push it gets the neutral
   toast instead (the push carries no reason: adding one would need the community to send it).
5. **View when the dropped community is on screen**: recommended Home (as after a kick); Browse is what the
   user's own leave shows.
6. **Not covered**: a device cut off from central at the moment of the push (it never receives it) whose own
   client for that community then reconnects to a public community, re-adding the account. Closing that needs a
   community-side change (a sign-in flag "don't add me, I'm only reconnecting", which the community would answer
   with `not_member`), HANDOFF's other option, outside this decision. Recommended: accept it and record it in
   HANDOFF §5.
7. **A device connected to the community when another device leaves** gets the community's
   `MEMBERSHIP_REVOKED {leave}` and shows the red notice "You have been removed from <name>"
   (`live/mod.rs:156-163`): unchanged by a19. Recommended (small, separate, his word needed): for action
   `"leave"`, drop it quietly as `membership_removed` does.
8. **Orphaned memberships** (a community's directory row replaced by another community at its address): no row is
   deleted, so no push. Recommended: leave as is.

**Size.** Medium. Central and the proto are small (one function, one handler, one message, e2e checks); the work
is in the core, where a removal must be applied to a connection in each of its states without ever undoing a
sign-in that may already have re-added the account, plus the two-device self-test and three central suite runs.
